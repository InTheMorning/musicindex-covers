//! The command line of the cover runner. Task 002 has only the decode command.

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use musicindex_covers::{
    DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, DecodeError, DecodeOptions, Report, SIDES,
    decode_file,
};

const USAGE: &str = "usage: musicindex-covers decode --input FILE --out DIR \
[--max-pixels N] [--max-address-space BYTES]";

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

fn run(args: &Args) -> ExitCode {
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(parsed) => run(&parsed),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(64)
        }
    }
}
