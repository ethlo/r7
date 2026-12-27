//! The filters as they run on a request (Java's filter factories' `GF` classes). Each takes part
//! in the phases its Java class implements: the client request, the upstream request, and the
//! client response before it is committed.

use serde::Deserialize;

use r7_config::bind::{DataSize, HttpStatus, bind_value};
use r7_core::filters::Filter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtFilter {
    StripPathPrefix {
        parts: usize,
    },
    AddRequestHeader {
        name: String,
        value: String,
    },
    SetRequestHeader {
        name: String,
        value: String,
    },
    RemoveRequestHeader {
        name: String,
    },
    AddResponseHeader {
        name: String,
        value: String,
    },
    SetResponseHeader {
        name: String,
        value: String,
    },
    RemoveResponseHeader {
        name: String,
    },
    RequestSizeLimit {
        max: u64,
    },
    ReturnResponse {
        status: u16,
        content_type: String,
        body: Vec<u8>,
    },
}

#[derive(Deserialize)]
struct HeaderValue {
    name: String,
    value: String,
}

#[derive(Deserialize)]
struct NameOnly {
    name: String,
}

#[derive(Deserialize)]
struct StripPathPrefix {
    parts: i32,
}

#[derive(Deserialize)]
struct RequestSizeLimit {
    max_size: DataSize,
}

#[derive(Deserialize)]
struct ReturnResponse {
    status: HttpStatus,
    content_type: Option<String>,
    body: String,
}

pub const TEXT_PLAIN_UTF8: &str = "text/plain; charset=utf-8";

impl RtFilter {
    /// The running form of a built filter; `Err` names a filter this gateway cannot run yet.
    pub fn build(filter: &Filter) -> Result<Self, String> {
        fn bind<T: serde::de::DeserializeOwned>(filter: &Filter) -> Result<T, String> {
            bind_value(&filter.args, None).map_err(|p| format!("{}: {}", filter.name, p.message))
        }
        Ok(match filter.name.as_str() {
            "StripPathPrefix" => RtFilter::StripPathPrefix {
                parts: bind::<StripPathPrefix>(filter)?.parts.max(1) as usize,
            },
            "AddRequestHeader" => {
                let c = bind::<HeaderValue>(filter)?;
                RtFilter::AddRequestHeader {
                    name: c.name,
                    value: c.value,
                }
            }
            "SetRequestHeader" => {
                let c = bind::<HeaderValue>(filter)?;
                RtFilter::SetRequestHeader {
                    name: c.name,
                    value: c.value,
                }
            }
            "RemoveRequestHeader" => RtFilter::RemoveRequestHeader {
                name: bind::<NameOnly>(filter)?.name,
            },
            "AddResponseHeader" => {
                let c = bind::<HeaderValue>(filter)?;
                RtFilter::AddResponseHeader {
                    name: c.name,
                    value: c.value,
                }
            }
            "SetResponseHeader" => {
                let c = bind::<HeaderValue>(filter)?;
                RtFilter::SetResponseHeader {
                    name: c.name,
                    value: c.value,
                }
            }
            "RemoveResponseHeader" => RtFilter::RemoveResponseHeader {
                name: bind::<NameOnly>(filter)?.name,
            },
            "RequestSizeLimit" => RtFilter::RequestSizeLimit {
                max: bind::<RequestSizeLimit>(filter)?.max_size.0,
            },
            "ReturnResponse" => {
                let c = bind::<ReturnResponse>(filter)?;
                RtFilter::ReturnResponse {
                    status: c.status.0,
                    content_type: c.content_type.unwrap_or_else(|| TEXT_PLAIN_UTF8.to_owned()),
                    body: c.body.into_bytes(),
                }
            }
            other => return Err(format!("the {other} filter does not run in the Rust gateway yet")),
        })
    }

    /// Runs on the client request (`ClientRequestGatewayFilter`).
    pub fn on_client_request(&self) -> bool {
        matches!(
            self,
            RtFilter::RequestSizeLimit { .. } | RtFilter::ReturnResponse { .. }
        )
    }

    /// Runs on the upstream request (`UpstreamRequestGatewayFilter`).
    pub fn on_upstream_request(&self) -> bool {
        matches!(
            self,
            RtFilter::StripPathPrefix { .. }
                | RtFilter::AddRequestHeader { .. }
                | RtFilter::SetRequestHeader { .. }
                | RtFilter::RemoveRequestHeader { .. }
        )
    }

    /// Runs on the client response before it is committed (`ClientResponseGatewayFilter`).
    pub fn on_response(&self) -> bool {
        matches!(
            self,
            RtFilter::AddResponseHeader { .. }
                | RtFilter::SetResponseHeader { .. }
                | RtFilter::RemoveResponseHeader { .. }
        )
    }
}
