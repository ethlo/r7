//! Reads the gateway's journal and hands over whole exchanges: [`tailer::Tailer`] follows the
//! directory, and an [`exchange::ExchangeListener`] takes what it puts together.

pub mod event;
pub mod exchange;
pub mod integrity;
pub mod json;
pub mod pass;
pub mod reassembly;
pub mod tailer;
