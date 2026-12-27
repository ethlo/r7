//! The r7 gateway as r7 publishes it, with nothing but its own filters and predicates.

use std::process::ExitCode;

fn main() -> ExitCode {
    r7::Gateway::new().run()
}
