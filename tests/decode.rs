//! Tests of the decode command (ADR 0161 R-COVER-2 and R-COVER-6).
//!
//! These tests use generated images to examine the decode process and its copies.

use std::fs;
use std::io::Cursor;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use image::codecs::gif::{GifEncoder, Repeat};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{Delay, Frame, ImageEncoder, Rgba, RgbaImage};
use moxcms::{ColorProfile, Layout, TransformOptions};
use musicindex_covers::{
    DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, DecodeLimits, DecodeOutcome, Kind, SideResult,
    output_dir, run_decode_with_exe,
};
use zenwebp::mux::{AnimationConfig, AnimationDecoder, AnimationEncoder};
use zenwebp::{EncoderConfig, PixelLayout};

const EXE: &str = env!("CARGO_BIN_EXE_musicindex-covers");
const LIMIT: Duration = Duration::from_secs(60);

#[test]
fn the_filter_stops_each_forbidden_action() {
    let dir = TempDir::new("forbidden");
    let input = dir.file("original", b"test");
    for action in ["open", "write", "socket", "process", "thread"] {
        let status = Command::new(EXE)
            .args(["decode", "--input"])
            .arg(&input)
            .arg("--out")
            .arg(output_dir(&input))
            .args(["--test-action", action])
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(31), "{action}: {status}");
        assert!(!status.core_dumped(), "{action}: {status}");
    }
    assert!(!output_dir(&input).join("test-action").exists());
}

#[test]
fn the_filter_permits_the_process_to_exit() {
    let dir = TempDir::new("allowed");
    let input = dir.file("original", b"test");
    let status = Command::new(EXE)
        .args(["decode", "--input"])
        .arg(&input)
        .arg("--out")
        .arg(output_dir(&input))
        .args(["--test-action", "none"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn the_decode_process_has_no_parent_environment() {
    const VARIABLE: &str = "COVERS_TEST_PARENT_ENV";
    if std::env::var_os(VARIABLE).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_decode_process_has_no_parent_environment"])
            .env(VARIABLE, "present")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }

    let dir = TempDir::new("environment");
    let input = dir.file("original", b"test");
    // A committed file, because a process that starts at the same time can keep a new file
    // open for writing. The start of the program then fails.
    let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs/print-variable.sh");
    let outcome = run_decode_with_exe(&exe, &input, &DecodeLimits::default(), None);
    assert_eq!(
        outcome,
        DecodeOutcome::Stopped("exit code 1: absent".into())
    );
}

#[test]
fn the_included_originals_give_two_copies() {
    let dir = TempDir::new("self-test");
    for (name, bytes) in [
        (
            "check.gif",
            include_bytes!("../src/self_test/check.gif").as_slice(),
        ),
        (
            "check.jpg",
            include_bytes!("../src/self_test/check.jpg").as_slice(),
        ),
        (
            "check.png",
            include_bytes!("../src/self_test/check.png").as_slice(),
        ),
        (
            "check.webp",
            include_bytes!("../src/self_test/check.webp").as_slice(),
        ),
    ] {
        assert!(bytes.len() <= 2048, "{name}");
        let input = dir.file(name, bytes);
        let (sides, files) = decode(&input);
        assert_eq!(sides.len(), 2, "{name}");
        assert!(files.iter().all(|file| !file.is_empty()), "{name}");
    }
}

/// A folder under `target/` that the test removes at its end.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        let dir = root.join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("make the test folder");
        Self(dir)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).expect("write the original");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(path: &Path, address_space: u64, pixels: u64, limit: Duration) -> DecodeOutcome {
    let limits = DecodeLimits {
        max_address_space: address_space,
        max_pixels: pixels,
        still_time: limit,
        animated_time: limit,
        ..DecodeLimits::default()
    };
    run_decode_with_exe(Path::new(EXE), path, &limits, None)
}

/// Runs the decode and gives the two results and the two files.
fn decode(path: &Path) -> (Vec<SideResult>, [Vec<u8>; 2]) {
    decode_with_byte_limits(path, DecodeLimits::default().byte_limits)
}

/// Runs the decode with size limits that the test sets for the two animated copies.
fn decode_with_byte_limits(path: &Path, byte_limits: [u64; 2]) -> (Vec<SideResult>, [Vec<u8>; 2]) {
    let limits = DecodeLimits {
        still_time: LIMIT,
        animated_time: LIMIT,
        byte_limits,
        ..DecodeLimits::default()
    };
    let (_, sides, files) = decode_with_limits(path, &limits);
    (sides, files)
}

/// Runs the decode and gives the frame count of the original, the two results and the two files.
fn decode_with_limits(path: &Path, limits: &DecodeLimits) -> (u32, Vec<SideResult>, [Vec<u8>; 2]) {
    match run_decode_with_exe(Path::new(EXE), path, limits, None) {
        DecodeOutcome::Done {
            original_frames,
            sides,
        } => {
            let out = output_dir(path);
            let a = fs::read(out.join("192.webp")).expect("copy 192");
            let b = fs::read(out.join("512.webp")).expect("copy 512");
            (original_frames, sides, [a, b])
        }
        other => panic!("the decode gave {other:?}"),
    }
}

fn still_pixels(bytes: &[u8]) -> (Vec<u8>, u32, u32) {
    zenwebp::oneshot::decode_rgba(bytes).expect("decode the copy")
}

fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * width + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]]
}

fn near(actual: [u8; 3], expected: [u8; 3], tolerance: i32) -> bool {
    actual
        .iter()
        .zip(expected)
        .all(|(a, e)| (i32::from(*a) - i32::from(e)).abs() <= tolerance)
}

/// An image with a red left half and a blue right half.
fn red_blue(width: u32, height: u32) -> RgbaImage {
    RgbaImage::from_fn(width, height, |x, _| {
        if x < width / 2 {
            Rgba([220, 20, 20, 255])
        } else {
            Rgba([20, 20, 220, 255])
        }
    })
}

fn png_bytes(image: &RgbaImage, icc: Option<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = PngEncoder::new(&mut out);
    if let Some(icc) = icc {
        encoder.set_icc_profile(icc).expect("set the profile");
    }
    encoder
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode the PNG");
    out
}

/// A JPEG with an EXIF segment that holds only the orientation.
fn jpeg_with_orientation(image: &RgbaImage, orientation: u8) -> Vec<u8> {
    let rgb = image::DynamicImage::ImageRgba8(image.clone()).into_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 95)
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .expect("encode the JPEG");
    let mut exif = b"Exif\0\0MM\0\x2a\0\0\0\x08".to_vec();
    exif.extend_from_slice(&[
        0,
        1,
        0x01,
        0x12,
        0,
        3,
        0,
        0,
        0,
        1,
        0,
        orientation,
        0,
        0,
        0,
        0,
        0,
        0,
    ]);
    let length = u16::try_from(exif.len() + 2).expect("short segment");
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xff, 0xe1]);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&exif);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// A frame with a moving block of noise on a gradient. Small enough to make a small copy.
fn moving_frame(size: u32, index: u32) -> RgbaImage {
    let mut seed = index.wrapping_mul(2_654_435_761).wrapping_add(12345);
    let block = size / 4;
    let bx = (index * 3) % (size - block);
    let by = (index * 5) % (size - block);
    RgbaImage::from_fn(size, size, |x, y| {
        if x >= bx && x < bx + block && y >= by && y < by + block {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = (seed >> 24) as u8;
            Rgba([v, 255 - v, 128, 255])
        } else {
            Rgba([(x * 255 / size) as u8, (y * 255 / size) as u8, 90, 255])
        }
    })
}

/// A frame time that differs from frame to frame, a multiple of 10 ms.
fn delay_of(index: u32) -> u32 {
    10 * (1 + index % 7)
}

fn gif_bytes(frames: &[(RgbaImage, u32)], repeat: Repeat) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut out, 30);
        encoder.set_repeat(repeat).expect("set the repeat");
        for (image, ms) in frames {
            let frame = Frame::from_parts(image.clone(), 0, 0, Delay::from_numer_denom_ms(*ms, 1));
            encoder.encode_frame(frame).expect("encode a GIF frame");
        }
    }
    out
}

fn apng_bytes(frames: &[(RgbaImage, u32)], plays: u32) -> Vec<u8> {
    let (width, height) = frames[0].0.dimensions();
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(Cursor::new(&mut out), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .set_animated(u32::try_from(frames.len()).expect("frame count"), plays)
            .expect("set the animation");
        let mut writer = encoder.write_header().expect("write the header");
        for (image, ms) in frames {
            writer
                .set_frame_delay(u16::try_from(*ms).expect("short time"), 1000)
                .expect("set the frame time");
            writer
                .write_image_data(image.as_raw())
                .expect("write a frame");
        }
        writer.finish().expect("finish the PNG");
    }
    out
}

fn webp_bytes(frames: &[(RgbaImage, u32)], loops: zenwebp::decoder::LoopCount) -> Vec<u8> {
    let (width, height) = frames[0].0.dimensions();
    let config = AnimationConfig {
        loop_count: loops,
        ..AnimationConfig::default()
    };
    let mut encoder = AnimationEncoder::new(width, height, config).expect("make the encoder");
    let frame_config = EncoderConfig::new_lossless();
    let mut time = 0;
    for (image, ms) in frames {
        encoder
            .add_frame(image.as_raw(), PixelLayout::Rgba8, time, &frame_config)
            .expect("add a frame");
        time += ms;
    }
    let last = frames.last().map_or(0, |f| f.1);
    encoder.finalize(last).expect("finish the WebP")
}

/// The frame times and the loop count of an animated copy.
fn animation_of(bytes: &[u8]) -> (Vec<u32>, zenwebp::decoder::LoopCount, u32) {
    let mut decoder = AnimationDecoder::new(bytes).expect("open the animated copy");
    let info = decoder.info();
    let mut times = Vec::new();
    while let Some(frame) = decoder.next_frame().expect("decode a frame") {
        times.push(frame.duration_ms);
    }
    (times, info.loop_count, info.canvas_width)
}

fn small_frames(count: u32, size: u32) -> Vec<(RgbaImage, u32)> {
    (0..count)
        .map(|i| (moving_frame(size, i), delay_of(i)))
        .collect()
}

// Item 9: still originals

#[test]
fn wide_original_gives_centered_squares() {
    let dir = TempDir::new("wide");
    // The original is 400 x 200. The square is the middle 200 x 200.
    let path = dir.file("wide.png", &png_bytes(&red_blue(400, 200), None));
    let (sides, files) = decode(&path);
    assert_eq!(sides.len(), 2);
    assert!(sides.iter().all(|s| s.kind == Kind::Still && s.frames == 1));
    let (px, w, h) = still_pixels(&files[0]);
    assert_eq!((w, h), (192, 192));
    // The middle of the original is the border of red and blue, so each half is half of the square.
    assert!(near(pixel(&px, w, 10, 96), [220, 20, 20], 40));
    assert!(near(pixel(&px, w, 180, 96), [20, 20, 220], 40));
    let (_, w, h) = still_pixels(&files[1]);
    assert_eq!(
        (w, h),
        (200, 200),
        "a square smaller than 512 keeps its size"
    );
    assert_eq!(sides[0].bytes as usize, files[0].len());
}

#[test]
fn small_original_is_not_made_larger() {
    let dir = TempDir::new("small");
    let path = dir.file("small.png", &png_bytes(&red_blue(100, 100), None));
    let (_, files) = decode(&path);
    for file in &files {
        let (_, w, h) = still_pixels(file);
        assert_eq!((w, h), (100, 100));
    }
}

#[test]
fn exif_rotation_is_applied() {
    let dir = TempDir::new("exif");
    // Orientation 6: the display turns the stored image 90 degrees clockwise.
    // The stored left side (red) becomes the top.
    let path = dir.file("turned.jpg", &jpeg_with_orientation(&red_blue(200, 100), 6));
    let (_, files) = decode(&path);
    let (px, w, h) = still_pixels(&files[1]);
    assert_eq!((w, h), (100, 100));
    assert!(near(pixel(&px, w, 50, 10), [220, 20, 20], 45), "top is red");
    assert!(
        near(pixel(&px, w, 50, 90), [20, 20, 220], 45),
        "bottom is blue"
    );
}

#[test]
fn color_profile_is_changed_to_srgb() {
    let dir = TempDir::new("icc");
    let input = [200u8, 100, 100];
    let flat = RgbaImage::from_pixel(300, 300, Rgba([input[0], input[1], input[2], 255]));
    let p3 = ColorProfile::new_display_p3()
        .encode()
        .expect("encode the profile");
    let path = dir.file("p3.png", &png_bytes(&flat, Some(p3)));
    let (_, files) = decode(&path);
    let (px, w, _) = still_pixels(&files[0]);
    let actual = pixel(&px, w, 96, 96);
    // The expected value comes from the converter itself on one pixel.
    let transform = ColorProfile::new_display_p3()
        .create_transform_8bit(
            Layout::Rgba,
            &ColorProfile::new_srgb(),
            Layout::Rgba,
            TransformOptions::default(),
        )
        .expect("make the transform");
    let mut converted = [0u8; 4];
    moxcms::TransformExecutor::transform(
        &*transform,
        &[input[0], input[1], input[2], 255],
        &mut converted,
    )
    .expect("convert");
    let expected = [converted[0], converted[1], converted[2]];
    assert!(
        near(actual, expected, 8),
        "actual {actual:?}, expected {expected:?}"
    );
    assert!(
        !near(actual, input, 4),
        "the color changed from {input:?}, now {actual:?}"
    );
}

// Item 10: animated originals

fn check_animated_copy(
    sides: &[SideResult],
    files: &[Vec<u8>; 2],
    times: &[u32],
    loops: zenwebp::decoder::LoopCount,
) {
    for (side, file) in sides.iter().zip(files) {
        assert_eq!(side.kind, Kind::Animated, "side {}", side.side);
        let (copy_times, copy_loops, _) = animation_of(file);
        assert_eq!(copy_times, times);
        assert_eq!(copy_loops, loops);
        assert_eq!(side.frames as usize, times.len());
    }
}

#[test]
fn animated_gif_gives_animated_copies() {
    let dir = TempDir::new("gif");
    let frames = small_frames(4, 64);
    let times: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let path = dir.file("a.gif", &gif_bytes(&frames, Repeat::Finite(3)));
    let (sides, files) = decode(&path);
    let three = zenwebp::decoder::LoopCount::Times(3.try_into().unwrap());
    check_animated_copy(&sides, &files, &times, three);
    // The loop count Forever is kept too.
    let path = dir.file("b.gif", &gif_bytes(&frames, Repeat::Infinite));
    let (sides, files) = decode(&path);
    check_animated_copy(&sides, &files, &times, zenwebp::decoder::LoopCount::Forever);
}

#[test]
fn animated_png_gives_animated_copies() {
    let dir = TempDir::new("apng");
    let frames = small_frames(5, 64);
    let times: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let path = dir.file("a.png", &apng_bytes(&frames, 2));
    let (sides, files) = decode(&path);
    let two = zenwebp::decoder::LoopCount::Times(2.try_into().unwrap());
    check_animated_copy(&sides, &files, &times, two);
}

#[test]
fn animated_webp_gives_animated_copies() {
    let dir = TempDir::new("awebp");
    let frames = small_frames(6, 64);
    let times: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let loops = zenwebp::decoder::LoopCount::Times(4.try_into().unwrap());
    let path = dir.file("a.webp", &webp_bytes(&frames, loops));
    let (sides, files) = decode(&path);
    check_animated_copy(&sides, &files, &times, loops);
}

// Item 11 and 12: the frame limit

/// The time of each kept frame for a step: its own time and the time of the frames up to the next kept frame.
fn stepped_times(all: &[u32], step: usize) -> Vec<u32> {
    all.chunks(step).map(|chunk| chunk.iter().sum()).collect()
}

#[test]
fn original_of_720_frames_runs_through_the_limits() {
    let dir = TempDir::new("f720");
    let frames = small_frames(720, 64);
    let all: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let path = dir.file("long.gif", &gif_bytes(&frames, Repeat::Infinite));
    let start = Instant::now();
    // The limits are the defaults of R-COVER-6: 256 MiB, and 120 s for an animated original.
    let outcome = run_decode_with_exe(Path::new(EXE), &path, &DecodeLimits::default(), None);
    eprintln!("720 frames: {:?}", start.elapsed());
    let DecodeOutcome::Done {
        original_frames,
        sides,
    } = outcome
    else {
        panic!("the decode gave {outcome:?}");
    };
    assert_eq!(original_frames, 720);
    let expected = stepped_times(&all, 5);
    assert_eq!(expected.len(), 144);
    for side in &sides {
        assert_eq!(side.kind, Kind::Animated, "side {}", side.side);
        assert_eq!(side.frames, 144);
        let bytes = fs::read(output_dir(&path).join(format!("{}.webp", side.side))).unwrap();
        let (times, _, _) = animation_of(&bytes);
        assert_eq!(times, expected);
        assert_eq!(times.iter().sum::<u32>(), all.iter().sum::<u32>());
    }
}

#[test]
fn original_of_720_frames_over_its_limit_has_72_or_36_frames() {
    let dir = TempDir::new("f720-tries");
    let frames = small_frames(720, 64);
    let all: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let path = dir.file("long.gif", &gif_bytes(&frames, Repeat::Infinite));
    // The first try keeps each fifth frame. Each further try doubles that step.
    let (first, _) = decode_with_byte_limits(&path, [u64::MAX; 2]);
    assert_eq!(first[0].frames, 144);
    let mut limit = first[0].bytes - 1;
    for (step, count) in [(10, 72), (20, 36)] {
        let (sides, files) = decode_with_byte_limits(&path, [limit; 2]);
        let expected = stepped_times(&all, step);
        assert_eq!(expected.len(), count);
        check_animated_copy(
            &sides,
            &files,
            &expected,
            zenwebp::decoder::LoopCount::Forever,
        );
        assert_eq!(expected.iter().sum::<u32>(), all.iter().sum::<u32>());
        limit = sides[0].bytes - 1;
    }
}

#[test]
fn original_of_151_frames_keeps_every_second_frame() {
    let dir = TempDir::new("f151");
    let frames = small_frames(151, 64);
    let all: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let path = dir.file("l.gif", &gif_bytes(&frames, Repeat::Infinite));
    let (sides, files) = decode(&path);
    let expected = stepped_times(&all, 2);
    assert_eq!(expected.len(), 76);
    check_animated_copy(
        &sides,
        &files,
        &expected,
        zenwebp::decoder::LoopCount::Forever,
    );
}

#[test]
fn original_of_150_frames_keeps_each_frame() {
    let dir = TempDir::new("f150");
    let frames = small_frames(150, 64);
    let all: Vec<u32> = frames.iter().map(|f| f.1).collect();
    let path = dir.file("l.gif", &gif_bytes(&frames, Repeat::Infinite));
    let (sides, files) = decode(&path);
    check_animated_copy(&sides, &files, &all, zenwebp::decoder::LoopCount::Forever);
}

// The tries with fewer frames (R-COVER-2 item 6). The tests set the size limits.

/// An original of 16 frames. Its two copies are the same, because it is smaller than 192 pixels.
fn sixteen_frames(dir: &TempDir) -> (PathBuf, Vec<u32>) {
    let frames = small_frames(16, 64);
    let all = frames.iter().map(|f| f.1).collect();
    let path = dir.file("tries.gif", &gif_bytes(&frames, Repeat::Infinite));
    (path, all)
}

/// The size of the animated copy of each try: all frames, a half and a quarter.
fn try_sizes(path: &Path) -> [u64; 3] {
    let (full, _) = decode_with_byte_limits(path, [u64::MAX; 2]);
    assert_eq!(full[0].frames, 16);
    let (half, _) = decode_with_byte_limits(path, [full[0].bytes - 1; 2]);
    assert_eq!(half[0].frames, 8, "{half:?}");
    let (quarter, _) = decode_with_byte_limits(path, [half[0].bytes - 1; 2]);
    assert_eq!(quarter[0].frames, 4, "{quarter:?}");
    assert!(quarter[0].bytes < half[0].bytes && half[0].bytes < full[0].bytes);
    [full[0].bytes, half[0].bytes, quarter[0].bytes]
}

#[test]
fn copy_over_its_limit_at_the_first_try_has_a_half_of_the_frames() {
    let dir = TempDir::new("half");
    let (path, all) = sixteen_frames(&dir);
    let [full, _, _] = try_sizes(&path);
    let (sides, files) = decode_with_byte_limits(&path, [full - 1; 2]);
    let expected = stepped_times(&all, 2);
    assert_eq!(expected.len(), 8);
    check_animated_copy(
        &sides,
        &files,
        &expected,
        zenwebp::decoder::LoopCount::Forever,
    );
    assert_eq!(expected.iter().sum::<u32>(), all.iter().sum::<u32>());
}

#[test]
fn copy_over_its_limit_at_two_tries_has_a_quarter_of_the_frames() {
    let dir = TempDir::new("quarter");
    let (path, all) = sixteen_frames(&dir);
    let [_, half, _] = try_sizes(&path);
    let (sides, files) = decode_with_byte_limits(&path, [half - 1; 2]);
    let expected = stepped_times(&all, 4);
    assert_eq!(expected.len(), 4);
    check_animated_copy(
        &sides,
        &files,
        &expected,
        zenwebp::decoder::LoopCount::Forever,
    );
    assert_eq!(expected.iter().sum::<u32>(), all.iter().sum::<u32>());
}

/// Proves that each copy is a still copy of the first frame of `first`.
fn check_still_copy_of(sides: &[SideResult], files: &[Vec<u8>; 2], first: &RgbaImage) {
    for (side, file) in sides.iter().zip(files) {
        assert_eq!(side.kind, Kind::Still, "side {}", side.side);
        assert_eq!(side.frames, 1);
        let (px, w, h) = still_pixels(file);
        assert_eq!((w, h), first.dimensions());
        // A point of the gradient, far from the block of noise of the first frame.
        let expected = first.get_pixel(60, 60);
        assert!(near(
            pixel(&px, w, 60, 60),
            [expected[0], expected[1], expected[2]],
            30
        ));
    }
}

#[test]
fn copy_over_its_limit_at_three_tries_is_a_still_copy_of_the_first_frame() {
    let dir = TempDir::new("still3");
    let (path, _) = sixteen_frames(&dir);
    let [_, _, quarter] = try_sizes(&path);
    let (sides, files) = decode_with_byte_limits(&path, [quarter - 1; 2]);
    check_still_copy_of(&sides, &files, &moving_frame(64, 0));
}

#[test]
fn copy_over_its_limit_after_the_time_for_a_further_try_is_a_still_copy() {
    let dir = TempDir::new("late");
    let (path, _) = sixteen_frames(&dir);
    let [full, _, _] = try_sizes(&path);
    // With the default time, these size limits give a copy with a half of the frames.
    // Here the time for a further try is over when the first try ends (R-COVER-6 item 3).
    let limits = DecodeLimits {
        still_time: LIMIT,
        animated_time: LIMIT,
        further_try_time: Duration::ZERO,
        byte_limits: [full - 1; 2],
        ..DecodeLimits::default()
    };
    let (original_frames, sides, files) = decode_with_limits(&path, &limits);
    assert_eq!(original_frames, 16);
    check_still_copy_of(&sides, &files, &moving_frame(64, 0));
}

#[test]
fn original_of_two_frames_over_its_limit_gives_a_still_copy() {
    let dir = TempDir::new("two");
    let frames = small_frames(2, 64);
    let path = dir.file("two.gif", &gif_bytes(&frames, Repeat::Infinite));
    let (sides, files) = decode_with_byte_limits(&path, [1; 2]);
    check_still_copy_of(&sides, &files, &moving_frame(64, 0));
}

#[test]
fn sides_are_separate_when_only_one_copy_is_over_its_limit() {
    let dir = TempDir::new("sep");
    let (path, all) = sixteen_frames(&dir);
    let (sides, files) = decode_with_byte_limits(&path, [u64::MAX, 1]);
    assert_eq!(sides[0].kind, Kind::Animated, "{sides:?}");
    assert_eq!(sides[0].frames, 16);
    assert_eq!(animation_of(&files[0]).0, all);
    assert_eq!(sides[1].kind, Kind::Still, "{sides:?}");
    assert_eq!(sides[1].side, 512);
}

// Item 13: the limits

#[test]
fn too_many_pixels_is_refused() {
    let dir = TempDir::new("pixels");
    let path = dir.file("a.png", &png_bytes(&red_blue(200, 100), None));
    match run(&path, DEFAULT_MAX_ADDRESS_SPACE, 10_000, LIMIT) {
        DecodeOutcome::Refused(reason) => assert!(reason.contains("pixels"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(!output_dir(&path).exists(), "no copy is left");
}

#[test]
fn unknown_format_and_bad_data_are_refused() {
    let dir = TempDir::new("bad");
    for (name, bytes) in [
        (
            "a.svg",
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".as_slice(),
        ),
        ("a.avif", b"\0\0\0\x20ftypavif\0\0\0\0avifmif1miafMA1B"),
    ] {
        let outcome = run(
            &dir.file(name, bytes),
            DEFAULT_MAX_ADDRESS_SPACE,
            DEFAULT_MAX_PIXELS,
            LIMIT,
        );
        assert!(
            matches!(outcome, DecodeOutcome::Unsupported(_)),
            "{outcome:?}"
        );
    }
    let mut cut = png_bytes(&red_blue(200, 200), None);
    cut.truncate(cut.len() / 2);
    let path = dir.file("cut.png", &cut);
    assert!(matches!(
        run(&path, DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, LIMIT),
        DecodeOutcome::Refused(_)
    ));
}

/// A PNG with a correct data chunk that holds only the first half of the image data, and with no
/// end. A file has this form when it stops between two data chunks.
fn png_with_half_of_its_data(png: &[u8]) -> Vec<u8> {
    let (start, _) = png_chunks(png)
        .into_iter()
        .find(|(_, name)| name == b"IDAT")
        .unwrap();
    let size = u32::from_be_bytes(png[start..start + 4].try_into().unwrap()) / 2;
    let content = &png[start + 4..start + 8 + size as usize];
    let mut crc = u32::MAX;
    for byte in content {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 * (crc & 1));
        }
    }
    let mut out = png[..start].to_vec();
    out.extend(size.to_be_bytes());
    out.extend(content);
    out.extend((!crc).to_be_bytes());
    out
}

/// The start of each chunk of a PNG file with its type.
fn png_chunks(png: &[u8]) -> Vec<(usize, [u8; 4])> {
    let mut chunks = Vec::new();
    let mut start = 8;
    while start < png.len() {
        let size = u32::from_be_bytes(png[start..start + 4].try_into().unwrap()) as usize;
        chunks.push((start, png[start + 4..start + 8].try_into().unwrap()));
        start += size + 12;
    }
    chunks
}

#[test]
fn a_file_with_no_end_gives_the_same_copies() {
    let dir = TempDir::new("no-end");
    let frames = small_frames(3, 64);
    for (name, bytes, end) in [
        ("a.gif", gif_bytes(&frames, Repeat::Infinite), 1),
        ("still.png", png_bytes(&red_blue(200, 100), None), 12),
        ("a.png", apng_bytes(&frames, 0), 12),
    ] {
        let complete = decode(&dir.file(name, &bytes));
        let cut = decode(&dir.file(name, &bytes[..bytes.len() - end]));
        assert_eq!(cut, complete, "{name}");
    }
}

#[test]
fn a_file_that_stops_in_its_image_data_is_refused() {
    let dir = TempDir::new("cut");
    let frames = small_frames(3, 64);
    let gif = gif_bytes(&frames, Repeat::Infinite);
    let png = png_bytes(&red_blue(200, 200), None);
    let half = png_with_half_of_its_data(&png);
    let apng = apng_bytes(&frames, 0);
    let last_frame = png_chunks(&apng)
        .into_iter()
        .rfind(|(_, name)| name == b"fcTL")
        .unwrap();
    for (name, bytes) in [
        ("a.gif", &gif[..gif.len() - 4]),
        ("in-chunk.png", &png[..png.len() / 2]),
        ("between-chunks.png", &half),
        ("a.png", &apng[..last_frame.0]),
    ] {
        let outcome = run(
            &dir.file(name, bytes),
            DEFAULT_MAX_ADDRESS_SPACE,
            DEFAULT_MAX_PIXELS,
            LIMIT,
        );
        assert!(
            matches!(outcome, DecodeOutcome::Refused(_)),
            "{name}: {outcome:?}"
        );
    }
}

/// A gray progressive JPEG with three full-size components and only a DC scan. The decoder keeps
/// the coefficients of the full image for each progressive JPEG.
fn progressive_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut jpeg = vec![0xff, 0xd8];
    jpeg.extend([0xff, 0xdb, 0, 67, 0]);
    jpeg.extend([1; 64]);
    jpeg.extend([0xff, 0xc2, 0, 17, 8]);
    jpeg.extend(height.to_be_bytes());
    jpeg.extend(width.to_be_bytes());
    jpeg.extend([3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
    // One Huffman code: the bit 0 is a DC difference of 0.
    jpeg.extend([0xff, 0xc4, 0, 20, 0, 1]);
    jpeg.extend([0; 16]);
    jpeg.extend([0xff, 0xda, 0, 12, 3, 1, 0, 2, 0, 3, 0, 0, 0, 0]);
    let blocks = usize::from(width).div_ceil(8) * usize::from(height).div_ceil(8);
    jpeg.resize(jpeg.len() + (blocks * 3).div_ceil(8), 0);
    jpeg.extend([0xff, 0xd9]);
    jpeg
}

#[test]
fn a_large_progressive_jpeg_stays_in_the_address_space_limit() {
    // The released image uses musl. The memory functions of glibc reserve more address space, so
    // glibc cannot decode 24 megapixels with 256 MiB.
    let (width, height) = if cfg!(target_env = "musl") {
        (6000, 4000)
    } else {
        (4000, 4000)
    };
    let dir = TempDir::new("progressive");
    let path = dir.file("a.jpg", &progressive_jpeg(width, height));
    let outcome = run(&path, DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, LIMIT);
    assert!(matches!(outcome, DecodeOutcome::Done { .. }), "{outcome:?}");
}

#[test]
fn too_little_address_space_is_a_stop() {
    let dir = TempDir::new("memory");
    let path = dir.file("large.png", &png_bytes(&red_blue(2000, 2000), None));
    let outcome = run(&path, 16 * 1024 * 1024, DEFAULT_MAX_PIXELS, LIMIT);
    assert!(matches!(outcome, DecodeOutcome::Stopped(_)), "{outcome:?}");
    assert!(!output_dir(&path).exists());
}

#[test]
fn a_decode_that_does_not_end_is_a_stop_after_the_time_limit() {
    let dir = TempDir::new("sleep");
    let path = dir.file("a.png", &png_bytes(&red_blue(64, 64), None));
    let start = Instant::now();
    // The parent stops the process at the time limit of an animated original.
    let limits = DecodeLimits {
        still_time: LIMIT,
        animated_time: Duration::from_millis(300),
        ..DecodeLimits::default()
    };
    let outcome = run_decode_with_exe(Path::new(EXE), &path, &limits, Some(30));
    assert!(
        matches!(&outcome, DecodeOutcome::Stopped(r) if r.contains("time limit")),
        "{outcome:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_still_decode_that_does_not_end_is_a_stop_after_its_shorter_time_limit() {
    let dir = TempDir::new("sleep-still");
    let path = dir.file("a.png", &png_bytes(&red_blue(64, 64), None));
    let start = Instant::now();
    // The process did not find an animation, so it stops itself at the time limit of a still original.
    let limits = DecodeLimits {
        still_time: Duration::from_millis(300),
        animated_time: LIMIT,
        ..DecodeLimits::default()
    };
    let outcome = run_decode_with_exe(Path::new(EXE), &path, &limits, Some(30));
    assert!(
        matches!(&outcome, DecodeOutcome::Stopped(r) if r.contains("time limit of 300 ms for a still original")),
        "{outcome:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(!output_dir(&path).exists());
}
