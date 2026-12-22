//! The parent side of the decode: it starts the decode process and stops it at the time limit.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::decode::{DEFAULT_BYTE_LIMITS, SideResult};

/// The default pixel limit of each frame (R-COVER-6 item 2).
pub const DEFAULT_MAX_PIXELS: u64 = 24_000_000;
/// The default address space limit, 256 MiB (R-COVER-6 item 2).
pub const DEFAULT_MAX_ADDRESS_SPACE: u64 = 268_435_456;
/// The default time limit of a still original (R-COVER-6 item 2).
pub const DEFAULT_STILL_TIME_LIMIT: Duration = Duration::from_secs(30);
/// The default time limit of an animated original, for all passes together (R-COVER-6 items 2 and 3).
pub const DEFAULT_ANIMATED_TIME_LIMIT: Duration = Duration::from_secs(120);
/// The default time for the start of a try with fewer frames: the first half of the time
/// limit of an animated original (R-COVER-6 item 3).
pub const DEFAULT_FURTHER_TRY_TIME: Duration = Duration::from_secs(60);

/// The limits of one decode process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    pub max_address_space: u64,
    pub max_pixels: u64,
    /// The decode process stops itself after this time when the original is still.
    pub still_time: Duration,
    /// The parent stops the decode process after this time.
    pub animated_time: Duration,
    /// The decode process starts a try with fewer frames only before this time.
    pub further_try_time: Duration,
    /// The size limits of an animated copy, in the order of `SIDES`.
    pub byte_limits: [u64; 2],
}

impl Default for DecodeLimits {
    /// The limits of ADR 0161 R-COVER-2 item 4 and R-COVER-6 item 2.
    fn default() -> Self {
        Self {
            max_address_space: DEFAULT_MAX_ADDRESS_SPACE,
            max_pixels: DEFAULT_MAX_PIXELS,
            still_time: DEFAULT_STILL_TIME_LIMIT,
            animated_time: DEFAULT_ANIMATED_TIME_LIMIT,
            further_try_time: DEFAULT_FURTHER_TRY_TIME,
            byte_limits: DEFAULT_BYTE_LIMITS,
        }
    }
}

/// The JSON line that the decode command writes on standard output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum Report {
    Done {
        original_frames: u32,
        sides: Vec<SideResult>,
    },
    Refused {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
}

/// The result of one decode process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeOutcome {
    /// Both copies are in `output_dir(input)`.
    Done {
        /// The count of the frames of the original. A still original has one frame.
        original_frames: u32,
        sides: Vec<SideResult>,
    },
    /// The original goes over a limit or is not readable. No copy exists.
    Refused(String),
    /// The decoder does not read the format of the original. No copy exists.
    Unsupported(String),
    /// The process stopped with no report: memory limit, panic, signal or time limit.
    Stopped(String),
}

/// The output folder of a decode: a new folder beside the input file.
#[must_use]
pub fn output_dir(input: &Path) -> PathBuf {
    let mut name = input.file_name().unwrap_or_default().to_os_string();
    name.push(".copies");
    input.with_file_name(name)
}

/// Reads at most `cap` bytes of a stream and drops the rest, so the child never blocks on a pipe.
fn drain<R: Read + Send + 'static>(mut stream: R, cap: u64) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut kept = Vec::new();
        let _ = (&mut stream).take(cap).read_to_end(&mut kept);
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
        kept
    })
}

/// Starts the decode process with the binary of the running program.
///
/// Use `run_decode_with_exe` when the running program is not the cover runner binary.
#[must_use]
pub fn run_decode(path: &Path, limits: &DecodeLimits) -> DecodeOutcome {
    match std::env::current_exe() {
        Ok(exe) => run_decode_with_exe(&exe, path, limits, None),
        Err(error) => DecodeOutcome::Stopped(format!("cannot find the own binary: {error}")),
    }
}

/// Starts the decode process with the binary `exe` and stops it after `limits.animated_time`.
///
/// `test_sleep` is for the tests: the process waits for that many seconds.
#[must_use]
pub fn run_decode_with_exe(
    exe: &Path,
    path: &Path,
    limits: &DecodeLimits,
    test_sleep: Option<u64>,
) -> DecodeOutcome {
    let out = output_dir(path);
    let _ = fs::remove_dir_all(&out);
    let outcome = spawn_and_wait(exe, path, &out, limits, test_sleep);
    if !matches!(outcome, DecodeOutcome::Done { .. }) {
        let _ = fs::remove_dir_all(&out);
    }
    outcome
}

fn spawn_and_wait(
    exe: &Path,
    path: &Path,
    out: &Path,
    limits: &DecodeLimits,
    test_sleep: Option<u64>,
) -> DecodeOutcome {
    let limit = limits.animated_time;
    let mut command = Command::new(exe);
    command
        .arg("decode")
        .arg("--input")
        .arg(path)
        .arg("--out")
        .arg(out)
        .arg("--max-pixels")
        .arg(limits.max_pixels.to_string())
        .arg("--max-address-space")
        .arg(limits.max_address_space.to_string())
        .arg("--max-bytes-192")
        .arg(limits.byte_limits[0].to_string())
        .arg("--max-bytes-512")
        .arg(limits.byte_limits[1].to_string())
        .arg("--still-time-limit-ms")
        .arg(limits.still_time.as_millis().to_string())
        .arg("--further-try-limit-ms")
        .arg(limits.further_try_time.as_millis().to_string());
    if let Some(seconds) = test_sleep {
        command.arg("--test-sleep").arg(seconds.to_string());
    }
    let mut child = match command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return DecodeOutcome::Stopped(format!("cannot start the process: {error}")),
    };
    let stdout = child.stdout.take().map(|s| drain(s, 1 << 20));
    let stderr = child.stderr.take().map(|s| drain(s, 1 << 16));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if start.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!(
                    "the time limit of {} ms ended the process",
                    limit.as_millis()
                ));
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("cannot wait for the process: {error}"));
            }
        }
    };
    let stdout = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    let status = match status {
        Ok(status) => status,
        Err(reason) => return DecodeOutcome::Stopped(reason),
    };
    let report = String::from_utf8_lossy(&stdout)
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Report>(line).ok());
    match (status.code(), report) {
        (
            Some(0),
            Some(Report::Done {
                original_frames,
                sides,
            }),
        ) => DecodeOutcome::Done {
            original_frames,
            sides,
        },
        (Some(2), Some(Report::Refused { reason })) => DecodeOutcome::Refused(reason),
        (Some(2), Some(Report::Unsupported { reason })) => DecodeOutcome::Unsupported(reason),
        _ => {
            let tail = String::from_utf8_lossy(&stderr);
            let tail = tail.trim();
            let how = match status.code() {
                Some(code) => format!("exit code {code}"),
                None => {
                    use std::os::unix::process::ExitStatusExt;
                    format!("signal {}", status.signal().unwrap_or(0))
                }
            };
            DecodeOutcome::Stopped(if tail.is_empty() {
                how
            } else {
                format!("{how}: {tail}")
            })
        }
    }
}
