//! r7's configuration: reading the files, their defaults, what is accepted and refused, and the
//! messages for what is refused. `compat/` at the repository root holds the expected results.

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
