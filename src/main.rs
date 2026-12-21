//! Runs the cover service and its decode command.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use musicindex_covers::{
    DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, DecodeError, DecodeOptions, GuardedOriginals,
    LibCoverKeys, ProcessDecoder, Report, RunInputs, RunOptions, RunReport, SIDES, State,
    available_space, cover_user_agent, decode_file, run,
};
use musicindex_runner_common::{fetch::GuardAdapter, settings::setting};

const USAGE: &str = "usage: musicindex-covers [--once]\n       \
musicindex-covers decode --input FILE --out DIR \
[--max-pixels N] [--max-address-space BYTES]";
const RUN_INTERVAL: Duration = Duration::from_secs(3_600);
const MAX_INDEX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// The arguments of the decode command.
struct Args {
    input: PathBuf,
    out: PathBuf,
    max_pixels: u64,
    max_address_space: u64,
    test_sleep: Option<u64>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    if args.first().map(String::as_str) != Some("decode") {
        return Err(USAGE.to_owned());
    }
    let mut input = None;
    let mut out = None;
    let mut max_pixels = DEFAULT_MAX_PIXELS;
    let mut max_address_space = DEFAULT_MAX_ADDRESS_SPACE;
    let mut test_sleep = None;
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
            // Hidden argument for the tests: the process waits and does nothing else.
            "--test-sleep" => test_sleep = Some(number(value)?),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    Ok(Args {
        input: input.ok_or("missing --input")?,
        out: out.ok_or("missing --out")?,
        max_pixels,
        max_address_space,
        test_sleep,
    })
}

fn print_report(report: &Report) {
    match serde_json::to_string(report) {
        Ok(line) => println!("{line}"),
        Err(error) => eprintln!("cannot write the report: {error}"),
    }
}

fn run_decode_command(args: &Args) -> ExitCode {
    // The limit comes first, before the process opens the file (R-COVER-6 item 2).
    if let Err(error) = rlimit::setrlimit(
        rlimit::Resource::AS,
        args.max_address_space,
        args.max_address_space,
    ) {
        eprintln!("cannot set the address space limit: {error}");
        return ExitCode::from(1);
    }
    if let Some(seconds) = args.test_sleep {
        std::thread::sleep(Duration::from_secs(seconds));
        return ExitCode::SUCCESS;
    }
    let options = DecodeOptions {
        max_pixels: args.max_pixels,
        max_address_space: args.max_address_space,
    };
    match decode_file(&args.input, &options) {
        Ok(copies) => {
            if let Err(error) = fs::create_dir_all(&args.out) {
                eprintln!("cannot make the output folder: {error}");
                return ExitCode::from(1);
            }
            let mut sides = Vec::new();
            for (copy, side) in copies.into_iter().zip(SIDES) {
                let path = args.out.join(format!("{side}.webp"));
                if let Err(error) = fs::write(&path, &copy.bytes) {
                    eprintln!("cannot write {}: {error}", path.display());
                    return ExitCode::from(1);
                }
                sides.push(copy.result);
            }
            print_report(&Report::Done { sides });
            ExitCode::SUCCESS
        }
        Err(DecodeError::Refused(reason)) => {
            print_report(&Report::Refused { reason });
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
    Ok(run(
        RunInputs {
            keys: &LibCoverKeys,
            originals: &mut originals,
            decoder: &ProcessDecoder,
            state: &mut state,
            copies_dir: &copies_dir,
            now,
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
            "{} lists_complete={} index_throttled={} track_reads={} downloads={} published={} removed={} issues={}{}",
            now.to_rfc3339(),
            report.lists_complete,
            report.index_throttled,
            report.track_reads,
            report.downloads,
            report.published,
            report.removed,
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
