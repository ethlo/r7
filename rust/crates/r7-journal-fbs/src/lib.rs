//! The journal's FlatBuffers tables, as `bin/flatc --rust` generates them from
//! `r7-journal-mmap/src/main/flatbuffers/journal.fbs`, the schema the Java journal is built from.
//!
//! `journal_generated.rs` is checked in and never edited: regenerate it with
//! `bin/flatc --rust -o rust/crates/r7-journal-fbs/src r7-journal-mmap/src/main/flatbuffers/journal.fbs`.
//! A test fails when it no longer matches the schema.

#[allow(
    unused_imports,
    clippy::all,
    clippy::pedantic,
    unsafe_op_in_unsafe_fn,
    non_camel_case_types,
    mismatched_lifetime_syntaxes
)]
#[rustfmt::skip]
mod journal_generated;

pub use flatbuffers;
pub use journal_generated::com::ethlo::r_7::r_7f::fbs::*;
