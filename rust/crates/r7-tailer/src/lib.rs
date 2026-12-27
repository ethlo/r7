//! Reads the gateway's journal and hands over whole exchanges: [`tailer::Tailer`] follows the
//! directory, and an [`exchange::ExchangeListener`] takes what it puts together.

pub mod app;
pub mod bodies;
pub mod cdxj;
pub mod event;
pub mod exchange;
pub mod frames;
pub mod integrity;
pub mod json;
pub mod outputs;
pub mod pass;
pub mod reassembly;
pub mod rolling;
pub mod stdout;
pub mod tailer;
pub mod warc;
