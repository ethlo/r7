//! r7's data plane: the HTTP/1.1 listener, the request pipeline and the upstream client, held
//! to the Java gateway's wire behaviour by the scripts in `compat/http`.

pub mod basic_auth;
pub mod body;
pub mod breaker;
pub mod client_credentials;
pub mod completion;
pub mod filters;
pub mod headers;
pub mod health;
pub mod held;
pub mod ids;
pub mod journaling;
pub mod jwt;
pub mod management;
pub mod matching;
pub mod metrics;
pub mod params;
pub mod paths;
pub mod pipeline;
pub mod ratelimit;
pub mod recording;
pub mod reload;
pub mod remote;
pub mod report;
pub mod retention;
pub mod rules;
pub mod runtime;
pub mod sanitize;
pub mod server;
pub mod static_files;
pub mod stats;
pub mod status;
pub mod tls;
pub mod upstream;
pub mod watch;
pub mod workers;

pub use pipeline::extension;
