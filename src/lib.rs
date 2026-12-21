//! The cover runner: one command that makes the two copies of one original.
//!
//! ADR 0137 R-COVER-2 gives the copy. R-COVER-6 gives the decode process. The
//! decode runs in a child process of this same binary, with limits.

pub mod decode;
pub mod process;

pub use decode::{DecodeError, DecodeOptions, Kind, SIDES, SideResult, decode_file};
pub use process::{
    DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, DEFAULT_TIME_LIMIT, DecodeOutcome, Report,
    output_dir, run_decode, run_decode_with_exe,
};
