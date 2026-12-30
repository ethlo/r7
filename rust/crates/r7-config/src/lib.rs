//! r7's configuration, read the way the Java implementation reads it: the same files, the same
//! defaults, the same values accepted and refused, and the same messages for what is refused.
//! `compat/` at the repository root holds the expected results both implementations are held to.

pub mod bind;
pub mod cidr;
pub mod human_units;
pub mod interpolate;
pub mod load;
mod log_queue;
pub mod logging;
pub mod paced;
pub mod percent;
pub mod problem;
pub mod safe_headers;
pub mod server;
pub mod source;
pub mod tailer;
pub mod text;
pub mod validation;
pub mod yaml;

pub use problem::{ConfigError, ConfigProblem, Position};
