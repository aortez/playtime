//! Async effect driver and terminal-client adapters for the shared chat harness.
//! No alternate agent loop or compaction policy lives here.
pub mod contract;
pub mod devbot;
pub mod environment;
pub mod helper;
pub mod host;
pub mod inplace;
pub mod lead;
pub mod mouse;
pub mod native;
pub mod output;
pub mod pmttm;
pub mod prompt;
pub mod runtime;
pub mod sessions;
pub mod spacewars;
pub mod terminal;
pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
pub mod worker;

pub mod native_project;
pub mod readonly;
pub mod scratchpad;
