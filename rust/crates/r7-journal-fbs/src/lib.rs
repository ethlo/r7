//! The journal's FlatBuffers tables, as `bin/flatc --rust` generates them from
//! `journal.fbs` beside this crate, the journal's schema.
//!
//! `journal_generated.rs` is checked in and never edited: regenerate it with
//! `bin/flatc --rust -o rust/crates/r7-journal-fbs/src rust/crates/r7-journal-fbs/journal.fbs`.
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
