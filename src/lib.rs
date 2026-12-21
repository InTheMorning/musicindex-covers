//! The cover runner makes and maintains copies of indexed cover images.
//!
//! ADR 0137 R-COVER-2 gives the copy. R-COVER-6 gives the decode process. The
//! decode runs in a child process of this same binary, with limits.

mod catalog;
pub mod decode;
mod originals;
pub mod process;
mod runner;
mod state;

pub use decode::{DecodeError, DecodeOptions, Kind, SIDES, SideResult, decode_file};
pub use originals::{GuardedOriginals, LibCoverKeys, cover_user_agent};
pub use process::{
    DEFAULT_MAX_ADDRESS_SPACE, DEFAULT_MAX_PIXELS, DEFAULT_TIME_LIMIT, DecodeOutcome, Report,
    output_dir, run_decode, run_decode_with_exe,
};

pub use runner::{
    CoverKeys, Decoder, DiskLimit, OriginalOutcome, Originals, ProcessDecoder, RunInputs,
    RunOptions, RunReport, Validators, available_space, run,
};
pub use state::State;
