//! Runs the cover service and its decode command.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use musicindex_covers::{
    DEFAULT_BYTE_LIMITS, DEFAULT_FURTHER_TRY_TIME, DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS,
    DEFAULT_STILL_TIME_LIMIT, DecodeError, DecodeOptions, GuardedOriginals, LibCoverKeys,
    ProcessDecoder, Report, RunInputs, RunOptions, RunReport, SIDES, State, available_space,
    cover_user_agent, decode_file, restrict_decode, run,
};
use musicindex_runner_common::{fetch::GuardAdapter, settings::setting};

const USAGE: &str = "usage: musicindex-covers [--once]\n       \
musicindex-covers decode --input FILE --out DIR \
[--max-pixels N] [--max-address-space BYTES] \
[--max-bytes-192 BYTES] [--max-bytes-512 BYTES] [--still-time-limit-ms MS] \
[--further-try-limit-ms MS]";
const RUN_INTERVAL: Duration = Duration::from_secs(3_600);
const MAX_INDEX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// The arguments of the decode command.
struct Args {
    input: PathBuf,
    out: PathBuf,
    max_pixels: u64,
    max_address_space: u64,
    byte_limits: [u64; 2],
    still_time_limit: Duration,
    further_try_time: Duration,
    test_sleep: Option<u64>,
    test_action: Option<TestAction>,
}

#[derive(Clone, Copy)]
enum TestAction {
    Open,
    Write,
    Socket,
    Process,
    Thread,
    None,
}

impl TestAction {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "open" => Ok(Self::Open),
            "write" => Ok(Self::Write),
            "socket" => Ok(Self::Socket),
            "process" => Ok(Self::Process),
            "thread" => Ok(Self::Thread),
            "none" => Ok(Self::None),
            _ => Err(format!("unknown test action {value}")),
        }
    }

    fn run(self, args: &Args) {
        match self {
            Self::Open => {
                let _ = File::open(&args.input);
            }
            Self::Write => {
                let _ = fs::write(args.out.join("test-action"), b"test");
            }
            Self::Socket => {
                let _ = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            }
            Self::Process => {
                let _ = Command::new("/bin/true").status();
            }
            Self::Thread => {
                let _ = thread::Builder::new().spawn(|| ());
            }
            Self::None => {}
        }
    }
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    if args.first().map(String::as_str) != Some("decode") {
        return Err(USAGE.to_owned());
    }
    let mut input = None;
    let mut out = None;
    let mut max_pixels = DEFAULT_MAX_PIXELS;
    let mut max_address_space = DEFAULT_MAX_ADDRESS_SPACE;
    let mut byte_limits = DEFAULT_BYTE_LIMITS;
    let mut still_time_limit = DEFAULT_STILL_TIME_LIMIT;
    let mut further_try_time = DEFAULT_FURTHER_TRY_TIME;
    let mut test_sleep = None;
    let mut test_action = None;
    let mut rest = args[1..].iter();
    while let Some(name) = rest.next() {
        let value = rest
            .next()
            .ok_or_else(|| format!("missing value for {name}"))?;
        let number = |v: &str| {
            v.parse::<u64>()
                .map_err(|_| format!("bad number for {name}: {v}"))
        };
        match name.as_str() {
            "--input" => input = Some(PathBuf::from(value)),
            "--out" => out = Some(PathBuf::from(value)),
            "--max-pixels" => max_pixels = number(value)?,
            "--max-address-space" => max_address_space = number(value)?,
            "--max-bytes-192" => byte_limits[0] = number(value)?,
            "--max-bytes-512" => byte_limits[1] = number(value)?,
            "--still-time-limit-ms" => still_time_limit = Duration::from_millis(number(value)?),
            "--further-try-limit-ms" => further_try_time = Duration::from_millis(number(value)?),
            // Hidden argument for the tests: the process waits and does nothing else.
            "--test-sleep" => test_sleep = Some(number(value)?),
            "--test-action" => test_action = Some(TestAction::parse(value)?),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    Ok(Args {
        input: input.ok_or("missing --input")?,
        out: out.ok_or("missing --out")?,
        max_pixels,
        max_address_space,
        byte_limits,
        still_time_limit,
        further_try_time,
        test_sleep,
        test_action,
    })
}

fn print_report(report: &Report) {
    match serde_json::to_string(report) {
        Ok(line) => println!("{line}"),
        Err(error) => eprintln!("cannot write the report: {error}"),
    }
}

/// Stops the process after `limit` when the original is not animated (R-COVER-6 item 2).
///
/// The parent process applies the longer time limit of an animated original.
fn start_still_time_limit(limit: Duration, animated: Arc<AtomicBool>) -> Result<()> {
    let (started, ready) = mpsc::channel();
    thread::Builder::new()
        // The thread does almost nothing, so it takes little of the address space limit.
        .stack_size(64 * 1024)
        .spawn(move || {
            if started.send(()).is_err() {
                return;
            }
            thread::sleep(limit);
            if !animated.load(Ordering::Relaxed) {
                eprintln!(
                    "the time limit of {} ms for a still original ended the process",
                    limit.as_millis()
                );
                std::process::exit(3);
            }
        })?;
    // Wait for the thread to start before the filter disables thread creation.
    ready.recv()?;
    Ok(())
}

fn prepare_decode(args: &Args, animated: Arc<AtomicBool>) -> Result<(File, [File; 2])> {
    rlimit::setrlimit(
        rlimit::Resource::AS,
        args.max_address_space,
        args.max_address_space,
    )
    .context("The process could not set the address space limit.")?;
    rlimit::setrlimit(rlimit::Resource::FSIZE, 8 * 1024 * 1024, 8 * 1024 * 1024)
        .context("The process could not set the file size limit.")?;
    // The kernel ignores the limit 0 when it sends a core dump to a program (core(5)). It treats
    // the limit 1 as a special case and starts no program. The tests examine this.
    rlimit::setrlimit(rlimit::Resource::CORE, 1, 1)
        .context("The process could not set the core dump limit.")?;
    let input = File::open(&args.input)
        .with_context(|| format!("The process could not open {}.", args.input.display()))?;
    fs::create_dir_all(&args.out).context("The process could not create the output folder.")?;
    let open_output = |side| {
        let path = args.out.join(format!("{side}.webp"));
        File::create(&path)
            .with_context(|| format!("The process could not open {}.", path.display()))
    };
    let [small, large] = SIDES;
    let outputs = [open_output(small)?, open_output(large)?];
    start_still_time_limit(args.still_time_limit, animated)
        .context("The process could not start the time limit for a still original.")?;
    restrict_decode().context("The process could not install the system call filter.")?;
    Ok((input, outputs))
}

fn run_decode_command(args: &Args) -> ExitCode {
    let animated = Arc::new(AtomicBool::new(false));
    let (input, outputs) = match prepare_decode(args, Arc::clone(&animated)) {
        Ok(files) => files,
        Err(error) => {
            eprintln!("{error:#}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(action) = args.test_action {
        action.run(args);
        return ExitCode::SUCCESS;
    }
    if let Some(seconds) = args.test_sleep {
        std::thread::sleep(Duration::from_secs(seconds));
        return ExitCode::SUCCESS;
    }
    let options = DecodeOptions {
        max_pixels: args.max_pixels,
        max_address_space: args.max_address_space,
        byte_limits: args.byte_limits,
        further_try_time: args.further_try_time,
    };
    match decode_file(&input, &options, || {
        animated.store(true, Ordering::Relaxed);
    }) {
        Ok(decoded) => {
            let mut sides = Vec::new();
            for (copy, mut output) in decoded.copies.into_iter().zip(outputs) {
                if let Err(error) = output.write_all(&copy.bytes) {
                    eprintln!(
                        "The process could not write {}.webp. {error}",
                        copy.result.side
                    );
                    return ExitCode::FAILURE;
                }
                sides.push(copy.result);
            }
            print_report(&Report::Done {
                original_frames: decoded.original_frames,
                sides,
            });
            ExitCode::SUCCESS
        }
        Err(DecodeError::Refused(reason)) => {
            print_report(&Report::Refused { reason });
            ExitCode::from(2)
        }
        Err(DecodeError::Unsupported(reason)) => {
            print_report(&Report::Unsupported { reason });
            ExitCode::from(2)
        }
        Err(DecodeError::Failed(message)) => {
            eprintln!("{message}");
            ExitCode::from(1)
        }
    }
}

fn decode_command(args: &[String]) -> ExitCode {
    match parse_args(args) {
        Ok(parsed) => run_decode_command(&parsed),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(64)
        }
    }
}

fn one_run(now: DateTime<Utc>) -> Result<RunReport> {
    let copies_dir = PathBuf::from(setting("COVERS_OUT", "/art"));
    let index = setting("COVERS_INDEX", "https://api.musicindex.org")
        .parse()
        .context("COVERS_INDEX must contain a valid URL.")?;
    let options = RunOptions::new(index);
    let mut state = State::from_env().context("The runner could not open the cover state.")?;
    let contact_url = setting("COVERS_CONTACT_URL", "https://musicindex.org");
    let user_agent = cover_user_agent(&contact_url);
    let mut originals =
        GuardedOriginals::new(&user_agent).context("The download runtime could not start.")?;
    let adapter = GuardAdapter::new(&user_agent, MAX_INDEX_BODY_BYTES)
        .context("The index runtime could not start.")?;
    let started = Instant::now();
    Ok(run(
        RunInputs {
            keys: &LibCoverKeys,
            originals: &mut originals,
            decoder: &ProcessDecoder,
            state: &mut state,
            copies_dir: &copies_dir,
            now,
            elapsed: &|| started.elapsed(),
            options: &options,
        },
        |url| adapter.request(url),
        available_space,
    ))
}

fn next_run_delay(started: Instant, now: Instant) -> Duration {
    RUN_INTERVAL.saturating_sub(now.saturating_duration_since(started))
}

fn run_service(once: bool) -> ExitCode {
    loop {
        let started = Instant::now();
        let now = DateTime::<Utc>::from(SystemTime::now());
        let report = one_run(now).unwrap_or_else(|error| RunReport {
            error: Some(error),
            ..RunReport::default()
        });
        let error = report.error.as_ref().map_or_else(String::new, |error| {
            format!(" error={:?}", format!("{error:#}"))
        });
        eprintln!(
            "{} lists_complete={} index_throttled={} track_reads={} downloads={} published={} removed={} skipped_for_time={} skipped_for_feed_limit={} issues={}{}",
            now.to_rfc3339(),
            report.lists_complete,
            report.index_throttled,
            report.track_reads,
            report.downloads,
            report.published,
            report.removed,
            report.skipped_for_time,
            report.skipped_for_feed_limit,
            report.issues.len(),
            error,
        );
        if once {
            return if report.error.is_some() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
        thread::sleep(next_run_delay(started, Instant::now()));
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [] => run_service(false),
        [arg] if arg == "--once" => run_service(true),
        [arg, ..] if arg == "decode" => decode_command(&args),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_run_starts_one_hour_after_the_last_start() {
        let started = Instant::now();
        let elapsed = Duration::from_secs(900);
        assert_eq!(next_run_delay(started, started), RUN_INTERVAL);
        assert_eq!(
            next_run_delay(started, started + elapsed),
            RUN_INTERVAL - elapsed
        );
        assert_eq!(
            next_run_delay(started, started + RUN_INTERVAL),
            Duration::ZERO
        );
        assert_eq!(
            next_run_delay(started, started + RUN_INTERVAL + elapsed),
            Duration::ZERO
        );
    }
}
