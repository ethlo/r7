//! The request and response headers whose values the journal records as they are, and the
//! management view shows: Java's `JournalSecurity` lists, widened or replaced by server.yaml.

use std::collections::HashSet;

/// Java's `JournalSecurity.SAFE_REQUEST_HEADERS`, lower case.
pub const SAFE_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-charset",
    "accept-encoding",
    "accept-language",
    "access-control-request-headers",
    "access-control-request-method",
    "b3",
    "cache-control",
    "connection",
    "content-encoding",
    "content-language",
    "content-length",
    "content-type",
    "date",
    "dnt",
    "early-data",
    "expect",
    "forwarded",
    "host",
    "if-match",
    "if-modified-since",
    "if-none-match",
    "if-range",
    "if-unmodified-since",
    "keep-alive",
    "max-forwards",
    "origin",
    "pragma",
    "priority",
    "purpose",
    "range",
    "save-data",
    "sec-ch-prefers-color-scheme",
    "sec-ch-prefers-reduced-motion",
    "sec-ch-ua",
    "sec-ch-ua-arch",
    "sec-ch-ua-bitness",
    "sec-ch-ua-full-version",
    "sec-ch-ua-full-version-list",
    "sec-ch-ua-mobile",
    "sec-ch-ua-model",
    "sec-ch-ua-platform",
    "sec-ch-ua-platform-version",
    "sec-ch-ua-wow64",
    "sec-fetch-dest",
    "sec-fetch-mode",
    "sec-fetch-site",
    "sec-fetch-user",
    "sec-purpose",
    "sec-websocket-extensions",
    "sec-websocket-version",
    "te",
    "traceparent",
    "tracestate",
    "transfer-encoding",
    "upgrade",
    "upgrade-insecure-requests",
    "user-agent",
    "via",
    "x-b3-flags",
    "x-b3-parentspanid",
    "x-b3-sampled",
    "x-b3-spanid",
    "x-b3-traceid",
    "x-correlation-id",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-proto",
    "x-real-ip",
    "x-request-id",
];

/// Java's `JournalSecurity.SAFE_RESPONSE_HEADERS`, lower case.
pub const SAFE_RESPONSE_HEADERS: &[&str] = &[
    "accept-patch",
    "accept-post",
    "accept-ranges",
    "access-control-allow-credentials",
    "access-control-allow-headers",
    "access-control-allow-methods",
    "access-control-allow-origin",
    "access-control-expose-headers",
    "access-control-max-age",
    "age",
    "allow",
    "alt-svc",
    "b3",
    "cache-control",
    "connection",
    "content-disposition",
    "content-encoding",
    "content-language",
    "content-length",
    "content-range",
    "content-type",
    "cross-origin-embedder-policy",
    "cross-origin-opener-policy",
    "cross-origin-resource-policy",
    "date",
    "etag",
    "expires",
    "keep-alive",
    "last-modified",
    "origin-agent-cluster",
    "permissions-policy",
    "pragma",
    "priority",
    "referrer-policy",
    "retry-after",
    "sec-websocket-extensions",
    "sec-websocket-version",
    "server",
    "strict-transport-security",
    "te",
    "timing-allow-origin",
    "traceparent",
    "tracestate",
    "transfer-encoding",
    "upgrade",
    "vary",
    "x-b3-flags",
    "x-b3-parentspanid",
    "x-b3-sampled",
    "x-b3-spanid",
    "x-b3-traceid",
    "x-content-type-options",
    "x-correlation-id",
    "x-dns-prefetch-control",
    "x-download-options",
    "x-frame-options",
    "x-permitted-cross-domain-policies",
    "x-powered-by",
    "x-ratelimit-limit",
    "x-ratelimit-remaining",
    "x-request-id",
    "x-xss-protection",
];

/// Header names, compared without regard to ASCII case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderNameSet(HashSet<String>);

impl HeaderNameSet {
    pub fn contains(&self, name: &str) -> bool {
        if name.bytes().any(|b| b.is_ascii_uppercase()) {
            return self.0.contains(&name.to_ascii_lowercase());
        }
        self.0.contains(name)
    }

    /// Java's `JournalSecurity.resolve`: `overrides` when any, otherwise `base` and `additional`.
    pub fn resolve<'a>(
        base: &[&str],
        additional: impl IntoIterator<Item = &'a str>,
        overrides: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let overrides: HashSet<String> = overrides.into_iter().map(str::to_ascii_lowercase).collect();
        if !overrides.is_empty() {
            return Self(overrides);
        }
        let mut names: HashSet<String> = base.iter().map(|n| n.to_ascii_lowercase()).collect();
        names.extend(additional.into_iter().map(str::to_ascii_lowercase));
        Self(names)
    }
}
