//! The decode of one original into its two copies (ADR 0161 R-COVER-2 and R-COVER-6).
//!
//! The functions here run inside the decode process. They keep at most one decoded
//! frame in memory at a time.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::{self, FilterType};
use image::metadata::{LoopCount, Orientation};
use image::{
    AnimationDecoder, DynamicImage, Frames, GenericImageView, ImageBuffer, ImageDecoder,
    ImageError, ImageFormat, ImageReader, Limits, Pixel, RgbaImage,
};
use moxcms::{ColorProfile, Layout, Transform8BitExecutor, TransformOptions};
use serde::{Deserialize, Serialize};
use zenwebp::mux::{AnimationConfig, AnimationEncoder};
use zenwebp::{EncodeRequest, EncoderConfig, LossyConfig, PixelLayout};

/// The sides of the two copies, in pixels (R-COVER-1 item 4).
pub const SIDES: [u32; 2] = [192, 512];

/// The most frames of an animated copy (R-COVER-2 item 4).
const MAX_FRAMES: u32 = 150;

/// The quality and the method of the encoder (R-COVER-2 items 2 and 8).
const QUALITY: f32 = 80.0;
const METHOD: u8 = 4;

/// The most times that the frame step doubles before a still copy (R-COVER-2 item 6).
const MAX_STEP_DOUBLES: u32 = 2;

/// The default size limits of an animated copy, in the order of `SIDES` (R-COVER-2 item 4).
pub const DEFAULT_BYTE_LIMITS: [u64; 2] = [1024 * 1024, 4 * 1024 * 1024];

/// The version of the rules that make a copy.
///
/// Increase it when a rule change can give an animated copy where the rules before gave a
/// still copy. The runner then makes these copies again (R-COVER-5 item 9).
pub const COPY_RULES: u32 = 2;

/// The kind of a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Still,
    Animated,
}

/// The result for one side, as the decode command writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideResult {
    pub side: u32,
    pub kind: Kind,
    pub frames: u32,
    pub bytes: u64,
}

/// One finished copy: its result line and its file content.
#[derive(Debug)]
pub struct SideCopy {
    pub result: SideResult,
    pub bytes: Vec<u8>,
}

/// The limits of one decode.
#[derive(Debug, Clone, Copy)]
pub struct DecodeOptions {
    pub max_pixels: u64,
    pub max_address_space: u64,
    /// The size limits of an animated copy, in the order of `SIDES`.
    pub byte_limits: [u64; 2],
    /// A try with fewer frames starts only before this time of the decode (R-COVER-6 item 3).
    pub further_try_time: Duration,
}

/// The copies of one original.
#[derive(Debug)]
pub struct Decoded {
    /// The count of the frames of the original. A still original has one frame.
    pub original_frames: u32,
    /// The two copies, in the order of `SIDES`.
    pub copies: Vec<SideCopy>,
}

/// Why a decode gave no copy.
#[derive(Debug)]
pub enum DecodeError {
    /// The original goes over a limit or has bad data.
    Refused(String),
    /// The decoder does not read the format of the original (R-COVER-2 item 10).
    Unsupported(String),
    /// A fault that is not a property of the original, for example a read error.
    Failed(String),
}

fn refuse(error: &ImageError) -> DecodeError {
    DecodeError::Refused(format!("bad data: {error}"))
}

/// The orientation and the color change that apply to each small square (R-COVER-2 item 7).
struct Finish {
    orientation: Orientation,
    transform: Option<Arc<Transform8BitExecutor>>,
}

impl Finish {
    fn new(orientation: Option<Orientation>, icc: Option<Vec<u8>>) -> Self {
        // A profile that moxcms cannot read or convert leaves the pixels as they are.
        let transform = icc
            .and_then(|bytes| ColorProfile::new_from_slice(&bytes).ok())
            .and_then(|profile| {
                profile
                    .create_transform_8bit(
                        Layout::Rgba,
                        &ColorProfile::new_srgb(),
                        Layout::Rgba,
                        TransformOptions::default(),
                    )
                    .ok()
            });
        Self {
            orientation: orientation.unwrap_or(Orientation::NoTransforms),
            transform,
        }
    }
}

/// A small square of one side.
struct Square {
    image: RgbaImage,
    opaque: bool,
}

/// Makes the centered square of a typed buffer, resized when it is larger than `target`.
fn crop_resize<P>(
    buffer: &ImageBuffer<P, Vec<u8>>,
    x: u32,
    y: u32,
    square: u32,
    target: u32,
) -> ImageBuffer<P, Vec<u8>>
where
    P: Pixel<Subpixel = u8> + 'static,
{
    let view = imageops::crop_imm(buffer, x, y, square, square);
    if square == target {
        view.to_image()
    } else {
        imageops::resize(&*view, target, target, FilterType::Lanczos3)
    }
}

/// Makes the centered square for one side, with no copy of the whole original.
fn centered_square(image: &DynamicImage, side: u32) -> RgbaImage {
    let (width, height) = image.dimensions();
    let square = width.min(height);
    let (x, y) = ((width - square) / 2, (height - square) / 2);
    let target = square.min(side);
    match image {
        DynamicImage::ImageRgba8(buffer) => crop_resize(buffer, x, y, square, target),
        DynamicImage::ImageRgb8(buffer) => {
            DynamicImage::ImageRgb8(crop_resize(buffer, x, y, square, target)).into_rgba8()
        }
        other => {
            let view = imageops::crop_imm(other, x, y, square, square);
            if square == target {
                view.to_image()
            } else {
                imageops::resize(&*view, target, target, FilterType::Lanczos3)
            }
        }
    }
}

/// Makes the small square for one side: crop, resize, rotation, color change.
fn make_square(image: &DynamicImage, side: u32, finish: &Finish) -> Square {
    let mut small = DynamicImage::ImageRgba8(centered_square(image, side));
    small.apply_orientation(finish.orientation);
    let mut rgba = small.into_rgba8();
    if let Some(transform) = &finish.transform {
        let mut converted = vec![0u8; rgba.as_raw().len()];
        if transform.transform(rgba.as_raw(), &mut converted).is_ok() {
            let (width, height) = rgba.dimensions();
            if let Some(buffer) = RgbaImage::from_raw(width, height, converted) {
                rgba = buffer;
            }
        }
    }
    let opaque = rgba.pixels().all(|pixel| pixel[3] == 255);
    Square {
        image: rgba,
        opaque,
    }
}

fn lossy_config() -> LossyConfig {
    LossyConfig::new().with_quality(QUALITY).with_method(METHOD)
}

/// Encodes a still copy, with no metadata.
fn encode_still(square: &Square) -> Result<Vec<u8>, DecodeError> {
    let (width, height) = square.image.dimensions();
    let config = lossy_config();
    let result = if square.opaque {
        let rgb: Vec<u8> = square
            .image
            .pixels()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        EncodeRequest::lossy(&config, &rgb, PixelLayout::Rgb8, width, height).encode()
    } else {
        EncodeRequest::lossy(
            &config,
            square.image.as_raw(),
            PixelLayout::Rgba8,
            width,
            height,
        )
        .encode()
    };
    result.map_err(|error| DecodeError::Failed(format!("cannot encode a still copy: {error}")))
}

fn still_copy(square: &Square, side: u32) -> Result<SideCopy, DecodeError> {
    let bytes = encode_still(square)?;
    Ok(SideCopy {
        result: SideResult {
            side,
            kind: Kind::Still,
            frames: 1,
            bytes: bytes.len() as u64,
        },
        bytes,
    })
}

fn check_pixels(width: u32, height: u32, options: &DecodeOptions) -> Result<(), DecodeError> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 {
        return Err(DecodeError::Refused(
            "the original has no pixels".to_owned(),
        ));
    }
    if pixels > options.max_pixels {
        return Err(DecodeError::Refused(format!(
            "the original has {pixels} pixels, the limit is {}",
            options.max_pixels
        )));
    }
    Ok(())
}

fn limits(options: &DecodeOptions) -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(options.max_address_space / 2);
    limits
}

fn reader_at_start(input: &File) -> Result<BufReader<File>, DecodeError> {
    let mut file = input.try_clone().map_err(|error| {
        DecodeError::Failed(format!(
            "The decoder could not duplicate the input descriptor. {error}"
        ))
    })?;
    file.rewind().map_err(|error| {
        DecodeError::Failed(format!(
            "The decoder could not rewind the original. {error}"
        ))
    })?;
    Ok(BufReader::new(file))
}

/// The end byte of a GIF file.
const GIF_END: &[u8] = b";";
/// The last chunk of a PNG file.
const PNG_END: &[u8] = b"\0\0\0\0IEND\xaeB`\x82";

/// An original with the end of its format after the last byte of the file.
///
/// Some files have all their frames but no end. The decoder does not read the added end when
/// the file has its own end. A file that stops in its image data is still bad data.
struct Original {
    file: BufReader<File>,
    file_len: u64,
    end: &'static [u8],
    position: u64,
}

impl Original {
    fn open(input: &File, format: ImageFormat) -> Result<Self, DecodeError> {
        let mut file = reader_at_start(input)?;
        let file_len = file
            .seek(SeekFrom::End(0))
            .and_then(|len| file.rewind().map(|()| len))
            .map_err(|error| {
                DecodeError::Failed(format!(
                    "The decoder could not get the size of the original. {error}"
                ))
            })?;
        let end = match format {
            ImageFormat::Gif => GIF_END,
            ImageFormat::Png => PNG_END,
            _ => &[],
        };
        Ok(Self {
            file,
            file_len,
            end,
            position: 0,
        })
    }
}

impl BufRead for Original {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.position < self.file_len {
            return self.file.fill_buf();
        }
        let offset = usize::try_from(self.position - self.file_len).unwrap_or(usize::MAX);
        Ok(self.end.get(offset..).unwrap_or_default())
    }

    fn consume(&mut self, count: usize) {
        if self.position < self.file_len {
            self.file.consume(count);
        }
        self.position += count as u64;
    }
}

impl Read for Original {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut available = self.fill_buf()?;
        let count = available.read(out)?;
        self.consume(count);
        Ok(count)
    }
}

impl Seek for Original {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => {
                (self.file_len + self.end.len() as u64).checked_add_signed(offset)
            }
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.file
            .seek(SeekFrom::Start(position.min(self.file_len)))?;
        self.position = position;
        Ok(position)
    }
}

fn detect_format(input: &File) -> Result<ImageFormat, DecodeError> {
    let reader = ImageReader::new(reader_at_start(input)?)
        .with_guessed_format()
        .map_err(|error| {
            DecodeError::Failed(format!("The decoder could not read the original. {error}"))
        })?;
    match reader.format() {
        Some(
            format @ (ImageFormat::Gif | ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP),
        ) => Ok(format),
        Some(other) => Err(DecodeError::Unsupported(format!(
            "the format {other:?} is not supported"
        ))),
        None => Err(DecodeError::Unsupported(
            "the format is not known".to_owned(),
        )),
    }
}

/// An animated original that is open for reading.
struct Anim {
    frames: Frames<'static>,
    loop_count: LoopCount,
    finish: Finish,
}

/// Opens the frames of a GIF, an animated PNG or an animated WebP.
/// Gives `None` when the file has only one image.
fn open_anim(
    input: &File,
    format: ImageFormat,
    options: &DecodeOptions,
) -> Result<Option<Anim>, DecodeError> {
    let reader = Original::open(input, format)?;
    let limits = limits(options);
    match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(reader).map_err(|e| refuse(&e))?;
            let (width, height) = decoder.dimensions();
            check_pixels(width, height, options)?;
            decoder.set_limits(limits).map_err(|e| refuse(&e))?;
            let loop_count = decoder.loop_count();
            Ok(Some(Anim {
                frames: decoder.into_frames(),
                loop_count,
                finish: Finish::new(None, None),
            }))
        }
        ImageFormat::Png => {
            let mut decoder = PngDecoder::with_limits(reader, limits).map_err(|e| refuse(&e))?;
            let (width, height) = decoder.dimensions();
            check_pixels(width, height, options)?;
            if !decoder.is_apng().map_err(|e| refuse(&e))? {
                return Ok(None);
            }
            let finish = Finish::new(
                decoder.orientation().ok(),
                decoder.icc_profile().ok().flatten(),
            );
            let apng = decoder.apng().map_err(|e| refuse(&e))?;
            let loop_count = apng.loop_count();
            Ok(Some(Anim {
                frames: apng.into_frames(),
                loop_count,
                finish,
            }))
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(reader).map_err(|e| refuse(&e))?;
            let (width, height) = decoder.dimensions();
            check_pixels(width, height, options)?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            decoder.set_limits(limits).map_err(|e| refuse(&e))?;
            let finish = Finish::new(
                decoder.orientation().ok(),
                decoder.icc_profile().ok().flatten(),
            );
            let loop_count = decoder.loop_count();
            Ok(Some(Anim {
                frames: decoder.into_frames(),
                loop_count,
                finish,
            }))
        }
        _ => Ok(None),
    }
}

fn zen_loop_count(count: LoopCount) -> zenwebp::decoder::LoopCount {
    match count {
        LoopCount::Infinite => zenwebp::decoder::LoopCount::Forever,
        LoopCount::Finite(times) => {
            let clamped = u16::try_from(times.get()).unwrap_or(u16::MAX);
            std::num::NonZeroU16::new(clamped).map_or(
                zenwebp::decoder::LoopCount::Forever,
                zenwebp::decoder::LoopCount::Times,
            )
        }
    }
}

/// The time of a frame in milliseconds, rounded to the nearest.
fn delay_ms(frame: &image::Frame) -> u64 {
    let (numerator, denominator) = frame.delay().numer_denom_ms();
    let denominator = u64::from(denominator.max(1));
    (u64::from(numerator) + denominator / 2) / denominator
}

/// The state of one side while the frames arrive.
struct SideState {
    side: u32,
    encoder: Option<AnimationEncoder>,
    first: Option<Square>,
}

/// The result of one encode pass for one side.
struct PassSide {
    side: u32,
    /// The square of the first frame, for a still copy.
    first: Square,
    /// The count of the frames that the pass kept.
    kept: u32,
    /// The animated file. `None` when the pass kept only one frame.
    animation: Option<Vec<u8>>,
}

/// Reads the frames, keeps every `step`-th frame and encodes the kept frames for each side
/// of `targets`.
fn encode_pass(
    anim: Anim,
    step: u32,
    targets: &[u32],
    options: &DecodeOptions,
) -> Result<Vec<PassSide>, DecodeError> {
    let Anim {
        frames,
        loop_count,
        finish,
    } = anim;
    let frame_config = EncoderConfig::Lossy(lossy_config());
    let animation_config = AnimationConfig {
        loop_count: zen_loop_count(loop_count),
        ..AnimationConfig::default()
    };
    let mut sides: Vec<SideState> = targets
        .iter()
        .map(|&side| SideState {
            side,
            encoder: None,
            first: None,
        })
        .collect();
    // The timeline of the original, in milliseconds. A kept frame lasts until the next kept frame.
    let mut time: u64 = 0;
    let mut last_kept_time: u64 = 0;
    let mut kept: u32 = 0;
    for (index, item) in (0_u32..).zip(frames) {
        let frame = item.map_err(|e| refuse(&e))?;
        let (width, height) = frame.buffer().dimensions();
        check_pixels(width, height, options)?;
        let delay = delay_ms(&frame);
        if index.is_multiple_of(step) {
            let image = DynamicImage::ImageRgba8(frame.into_buffer());
            let timestamp = u32::try_from(time).unwrap_or(u32::MAX);
            for state in &mut sides {
                let square = make_square(&image, state.side, &finish);
                let (w, h) = square.image.dimensions();
                if state.encoder.is_none() {
                    state.encoder = Some(
                        AnimationEncoder::new(w, h, animation_config.clone())
                            .map_err(|e| DecodeError::Failed(format!("animation encoder: {e}")))?,
                    );
                }
                if let Some(encoder) = state.encoder.as_mut() {
                    encoder
                        .add_frame(
                            square.image.as_raw(),
                            PixelLayout::Rgba8,
                            timestamp,
                            &frame_config,
                        )
                        .map_err(|e| DecodeError::Failed(format!("cannot encode a frame: {e}")))?;
                }
                if state.first.is_none() {
                    state.first = Some(square);
                }
            }
            last_kept_time = time;
            kept += 1;
        }
        time += delay;
    }
    if kept == 0 {
        return Err(DecodeError::Refused(
            "the original has no frames".to_owned(),
        ));
    }
    let last_duration = u32::try_from(time - last_kept_time).unwrap_or(u32::MAX);
    let mut results = Vec::new();
    for state in sides {
        let Some(first) = state.first else {
            return Err(DecodeError::Failed("no first frame".to_owned()));
        };
        // One kept frame gives no animation (R-COVER-2 item 3).
        let animation =
            if kept == 1 {
                None
            } else {
                let Some(encoder) = state.encoder else {
                    return Err(DecodeError::Failed("no encoder".to_owned()));
                };
                Some(encoder.finalize(last_duration).map_err(|e| {
                    DecodeError::Failed(format!("cannot finish the animation: {e}"))
                })?)
            };
        results.push(PassSide {
            side: state.side,
            first,
            kept,
            animation,
        });
    }
    Ok(results)
}

/// The first pass of an animated original: it decodes the frames and counts them, with no encode.
fn count_frames(anim: Anim, options: &DecodeOptions) -> Result<u32, DecodeError> {
    let mut count: u32 = 0;
    for item in anim.frames {
        let frame = item.map_err(|e| refuse(&e))?;
        let (width, height) = frame.buffer().dimensions();
        check_pixels(width, height, options)?;
        count = count.saturating_add(1);
    }
    Ok(count)
}

/// The size limit of an animated copy for a side.
fn byte_limit(side: u32, options: &DecodeOptions) -> u64 {
    SIDES
        .iter()
        .zip(options.byte_limits)
        .find_map(|(&known, limit)| (known == side).then_some(limit))
        .unwrap_or(0)
}

fn animated(
    input: &File,
    format: ImageFormat,
    first: Anim,
    options: &DecodeOptions,
    start: Instant,
) -> Result<Decoded, DecodeError> {
    // The count pass decodes only. An encode is much slower than a decode, so the frames
    // that the copy does not keep are never encoded (R-COVER-6 item 3).
    let count = count_frames(first, options)?;
    let mut step = count.div_ceil(MAX_FRAMES).max(1);
    let mut targets = SIDES.to_vec();
    let mut copies = Vec::new();
    for doubles in 0..=MAX_STEP_DOUBLES {
        let anim = open_anim(input, format, options)?.ok_or_else(|| {
            DecodeError::Failed("the original changed during the decode".to_owned())
        })?;
        let mut over_limit = Vec::new();
        for result in encode_pass(anim, step, &targets, options)? {
            let side = result.side;
            match result.animation {
                Some(bytes) if bytes.len() as u64 <= byte_limit(side, options) => {
                    copies.push(SideCopy {
                        result: SideResult {
                            side,
                            kind: Kind::Animated,
                            frames: result.kept,
                            bytes: bytes.len() as u64,
                        },
                        bytes,
                    })
                }
                // A copy over its limit gets a pass with the step doubled, each side
                // separately. A pass that can keep only one frame does not run. A pass
                // also does not start late in the time limit (R-COVER-6 item 3).
                Some(_)
                    if doubles < MAX_STEP_DOUBLES
                        && result.kept > 2
                        && start.elapsed() < options.further_try_time =>
                {
                    over_limit.push(side);
                }
                // The last pass was over the limit, only one frame stays, or the time for
                // a further pass is over: a still copy of the first frame (R-COVER-2 item 6).
                _ => copies.push(still_copy(&result.first, side)?),
            }
        }
        if over_limit.is_empty() {
            break;
        }
        targets = over_limit;
        step = step.saturating_mul(2);
    }
    // The copies are in the order of `SIDES`.
    copies.sort_by_key(|copy| copy.result.side);
    Ok(Decoded {
        original_frames: count,
        copies,
    })
}

fn still(
    input: &File,
    format: ImageFormat,
    options: &DecodeOptions,
) -> Result<Decoded, DecodeError> {
    let mut reader = ImageReader::with_format(Original::open(input, format)?, format);
    reader.limits(limits(options));
    let mut decoder = reader.into_decoder().map_err(|e| refuse(&e))?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height, options)?;
    let finish = Finish::new(
        decoder.orientation().ok(),
        decoder.icc_profile().ok().flatten(),
    );
    let image = DynamicImage::from_decoder(decoder).map_err(|e| refuse(&e))?;
    let copies = SIDES
        .iter()
        .map(|&side| still_copy(&make_square(&image, side, &finish), side))
        .collect::<Result<_, _>>()?;
    Ok(Decoded {
        original_frames: 1,
        copies,
    })
}

/// Makes the two copies of one original, in the order of `SIDES`.
///
/// The pixel check reads only the headers, before the decode (R-COVER-6 item 2).
/// The function calls `on_animated` when the original has an animation, before it reads
/// the frames. A GIF counts as an animation here, also when it has only one frame.
/// The decoder reads one pass at a time because the file descriptors share a position.
///
/// # Errors
/// Returns an error if the original is invalid, exceeds a limit, or cannot be read or encoded.
pub fn decode_file(
    input: &File,
    options: &DecodeOptions,
    on_animated: impl FnOnce(),
) -> Result<Decoded, DecodeError> {
    let start = Instant::now();
    let format = detect_format(input)?;
    if let Some(anim) = open_anim(input, format, options)? {
        on_animated();
        return animated(input, format, anim, options, start);
    }
    still(input, format, options)
}
