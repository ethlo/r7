# OWASP ASVS 5.0 Level 2 self-assessment: the Rust gateway

[`asvs-l2.md`](asvs-l2.md) assesses the Java gateway against all 253 requirements of OWASP ASVS 5.0.0, Levels 1 and 2. This file does the same for the Rust gateway and tailer in [`rust/`](../rust), which are one program and one image. Scope, assumptions and the meaning of each status are the same, and are not repeated.

Every row was gone through again for Rust. Those below have evidence of their own. A row that is not here holds as it stands in `asvs-l2.md`, because it rests on what both share: the documentation, the configuration format, the dashboard page, `SECURITY.md`, or r7 having no such feature.

What a client sees is compared between the two in CI: the scripts in [`compat/http`](../compat/http) are raw requests with the answer and the upstream request the Java gateway gives. "Script" below is one of those, run against the Rust gateway by `rust/crates/r7-server/tests/http_compat.rs`. Other tests are named by their function.

## Summary

| | Met | Partial | Gap | Accepted | Operator | N/A |
|---|---:|---:|---:|---:|---:|---:|
| Java | 74 | 16 | 0 | 9 | 41 | 113 |
| Rust | 76 | 14 | 0 | 9 | 41 | 113 |

V1.4.1 and V1.4.2 are Met in Rust and Partial in Java. The Partial rows both have are the documentation of gap 7, the bcrypt cost floor of gap 11, the redirect of a key URL to another host (V13.2.4 and V13.2.5), and the SBOM and the scan of the base images on the roadmap.

## What the change of language changes

- **Memory safety.** `unsafe` is forbidden in the workspace by the compiler, except in `r7-journal-fbs`, which holds the code `flatc` generates. What is left of it is in dependencies: the libraries of the Rust project and hyper, tokio, rustls, zstd and the like.
- **The HTTP parser is hyper's**, not Helidon's. The six scripts where they read a request differently, each within RFC 9112, are listed with the reason in [`hyper-divergences.txt`](../compat/http/hyper-divergences.txt), and the build fails when that list stops being true. r7 frames every upstream request itself, so none of the six reaches an upstream as anything but one canonical request.
- **TLS and cryptography are rustls and aws-lc-rs**, not the JDK's.
- **Trust for `https` is the Mozilla root set** that ships in the program, or what `SSL_CERT_FILE` and `SSL_CERT_DIR` name in its place, and not a JVM trust store.
- **One thread serves many connections.** What blocks or keeps a core busy would hold up the others, so bcrypt and file reads run on threads of their own, and a regular expression is given up on after a set number of steps back.
- **Plug-ins are compiled in**, not loaded from a directory while the gateway starts. As in Java, they run with all of its rights.

## V1 Encoding and Sanitization

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V1.1.1 | 2 | Decode input to canonical form once, before validation | Met | `paths::decode` decodes once, and `paths::check` refuses what could be read in two ways, before routing (`guard_refuses_ambiguous_paths`, the vectors of `request-paths.json`, scripts `dot-segments`, `double-slash`, `double-encoded`, `encoded-slash`). A path a filter changed is checked again before it is sent. |
| V1.1.2 | 2 | Encode output as the final step, for its interpreter | Met | A rewritten path is encoded where it is set (`encoders_keep_what_java_keeps`), and the head of an upstream request is written by hyper from checked header values. |
| V1.2.1 | 1 | Context-aware output encoding (HTML, headers) | Met | A header name or value that HTTP does not allow cannot be represented in hyper's types, so it cannot be sent. Values from the configuration are refused while it loads, values from a request answer with 400 (script `filter-rewrite-value-control`), and those of a plug-in with 500 (`a_panic_is_a_500_that_is_on_record`). |
| V1.2.2 | 1 | Encode untrusted data in built URLs; safe URL schemes only | Met | `TemplateRedirect` keeps to its template's origin and encodes captured text for the component it lands in (scripts `filter-redirect`, `filter-redirect-away`). |
| V1.2.3 | 1 | Encode when building JavaScript/JSON | Met | All JSON is written by serde_json. The dashboard page is the same file. |
| V1.2.9 | 2 | Escape regex metacharacters in untrusted input | Met | Patterns come only from configuration. One without look-around, back-references and atomic or possessive groups runs in time linear in its input. Any other is given up on once a match has stepped back 250,000 times, and the request is refused (`a_match_that_backtracks_without_end_is_given_up_on`). |
| V1.3.2 | 1 | No eval or dynamic code execution | Met | No scripting and no loading of code. Filters and predicates, a plug-in's included, are compiled into the program. |
| V1.3.3 | 2 | Sanitise data before dangerous contexts | Met | V1.1.1 and V1.2.1. |
| V1.3.6 | 2 | SSRF protection | Met | Upstream targets come only from configuration. Absolute-form requests naming another host are refused (script `absolute-form-other-host`). Forwarded addresses are parsed as literals (vectors of `remote-addresses.json`). |
| V1.3.7 | 2 | Template injection | Met | Request data fills the placeholders of a template that was parsed when the configuration was loaded (`interpolation_fills_values_and_places_a_missing_variable_at_its_path`, script `filter-redirect`). |
| V1.3.10 | 2 | Format string safety | Met | Format strings are literals the compiler checks. |
| V1.4.1 | 2 | Memory-safe buffers | Met | `unsafe_code = "forbid"` for the workspace; the generated FlatBuffers code verifies a buffer before it reads one. The journal is read and written with `pread` and `pwrite`, not a mapping. Raw requests, tokens, paths, configuration and journal segments are fuzzed with AddressSanitizer on every pull request that touches `rust/`, and for longer every night (`fuzz.yml`). |
| V1.4.2 | 2 | Prevent integer overflow | Met | Sizes and counts are 64 bits and bounded where the configuration is read. The fuzz targets, the journal's length fields among them, run with overflow checks, where an overflow is a failure; so does every test. The times in a token are the exception: they stop at the furthest there is, so that none wraps around (`refused_tokens`). |
| V1.4.3 | 2 | Release resources, no dangling references | Met | Connections, files and tasks are owned and closed as their owner goes, with an exchange that is cut off half-way too (`an_exchange_cut_off_in_a_filter_is_recorded_by_the_response_rules`). |
| V1.5.1 | 1 | XML parsers without external entities | N/A | No XML. YAML is read without aliases, and with a limit on its size and depth. |
| V1.5.2 | 2 | Safe deserialisation | Met | serde maps the configuration onto fixed structs and refuses unknown fields. |

## V2 Validation and Business Logic

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V2.2.1 | 1 | Positive input validation | Met | Framing is validated by hyper and again by r7 (V4.2.1), paths and header text as in V1; the configuration by `r7 --validate-only` and every start, against the same corpus as Java (`compat/config`). |
| V2.3.2 | 2 | Business logic limits implemented | Met | `RateLimiter` and `RequestSizeLimit` (scripts `filter-rate-limit`, `chunked-over-route-limit`; `past_the_limit_a_new_client_replaces_the_bucket_used_longest_ago`). |
| V2.4.1 | 2 | Anti-automation controls | Operator | `RateLimiter` per client address, IPv6 by /64, on the routes the operator chooses. bcrypt runs at most half as many checks at once as there are cores. |

## V3 Web Frontend Security

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V3.2.1 | 1 | Prevent rendering in the wrong context | Met | `nosniff` and `text/plain; charset=utf-8` on what r7 writes itself, and the same headers as Java on the management port (`the_port_answers_as_java_s`). |
| V3.3.2 | 2 | SameSite set per cookie purpose | Operator | The same defaults and refusals (script `filter-status-and-cookies`, `compat/config`). |
| V3.4.2 | 1 | CORS allow-origin fixed or allowlisted | Operator | The `Cors` filter, scripts `filter-cors-*`. |
| V3.4.3 | 2 | Content-Security-Policy | Operator | The same policy on the dashboard, its hash computed from the page (`the_policy_allows_the_page_s_script_and_no_other`). |
| V3.5.3 | 1 | Sensitive functions do not use safe methods | Met | The management port answers GET and HEAD only and changes nothing. It also answers only to names that are its own, which keeps a page elsewhere from reading it through DNS rebinding (`only_names_that_are_this_port_s_are_answered`). |

## V4 API and Web Service

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V4.1.1 | 1 | Content-Type with charset on every body | Operator | As in Java (`the_port_answers_as_java_s`, scripts `no-route`, `static-files-lookup`). |
| V4.1.3 | 2 | Intermediary-set headers cannot be overridden by clients | Met | `sanitize` takes forwarding headers off a request from an untrusted peer (`strips_what_java_strips`, scripts `forwarded-header`, `xff-spoofed-prefix`, `identity-header-spellings`). |
| V4.2.1 | 2 | Message boundaries (request smuggling) | Met | hyper frames requests by RFC 9112. r7 refuses a transfer coding other than `chunked` and conflicting lengths, never forwards the client's framing headers, and writes its own (scripts `cl-*`, `te-*`, `chunk-*`, `space-before-colon`). A chunked body that breaks off is never completed towards the upstream. HTTP/2 does not run at all. Raw requests and raw upstream answers are fuzzed, and what each side is then sent is held to RFC 9112 (`rust/fuzz`, `exchange`). |
| V4.4.2 | 2 | WebSocket Origin checked | Operator | As in Java; scripts `websocket-upgrade`, `websocket-bad-version`. |

## V5 File Handling

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V5.2.1 | 1 | Only file sizes that can be processed | Met | Scripts `body-over-server-limit`, `body-over-route-limit`, `chunked-over-route-limit`. |
| V5.3.2 | 1 | File paths from trusted data | Met | `StaticContent` opens a file one directory at a time from its base, and follows no symbolic link unless told to, so a link swapped in between is not followed either (`resolve_stays_under_the_base`, `a_link_swapped_in_after_resolving_is_not_opened_unless_links_may_be_followed`, `hidden_segments_but_not_well_known`). |

## V6 Authentication

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V6.2.8 | 1 | Password verified exactly as received | Accepted | As in Java: bcrypt reads the first 72 bytes. |
| V6.3.1 | 1 | Credential stuffing and brute-force controls | Operator | The same limits and the same dummy hash for unknown users (`credentials_are_checked_and_remembered`, script `filter-basic-auth`), with the `RateLimiter` the documentation asks for. |
| V6.3.4 | 2 | No undocumented authentication pathways | Met | A fallback route runs its own filters (script `fallback-chain`). |
| V6.8.1 | 2 | Identity not spoofable across IdPs | Met | `an_unlisted_issuer_or_hmac_token_is_refused_without_fetching_keys`; keys are held by issuer. |
| V6.8.2 | 2 | Assertion signatures validated | Met | V9.1.1. |

## V8 Authorization

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V8.2.1 | 1 | Function-level access needs explicit permission | Operator | As in Java. Scripts `fallback-chain` and `fallback-when-down` hold the fallback's filters to it; no match is 404 (`no-route`). |
| V8.3.1 | 1 | Authorisation at a trusted layer | Met | V4.1.3. |

## V9 Self-contained Tokens

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V9.1.1 | 1 | Token signature validated | Met | aws-lc-rs verifies it before any claim but `iss` is used (`refused_tokens`, `a_valid_token_sets_the_subject_and_username`). Tokens and key sets are fuzzed. |
| V9.1.2 | 1 | Algorithm allowlist | Met | RS, PS and ES, 256 to 512 bits (`Alg::of`); a key is used only with the algorithms of its own type and curve. |
| V9.1.3 | 1 | Trusted key sources | Met | The configured `jwks_url` only. A token's `jku`, `x5u` and `jwk` are never read. |
| V9.2.1 | 1 | Validity window checked | Met | `exp` is required, and compared with the time after any fetch of keys (`refused_tokens`, `registered_claims_must_have_their_types`). |
| V9.2.3 | 2 | Audience checked | Met | `claims_pass`, `refused_tokens`. |

## V11 Cryptography

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V11.1.2 | 2 | Cryptographic inventory | Partial | bcrypt (the `bcrypt` crate); SHA-256 (`sha2`) for `BasicAuth` cache keys, the dashboard's script hash and WARC digests; HMAC-SHA-256 for fingerprints and RSA and ECDSA verification of JWTs (aws-lc-rs); CRC32C against corruption only; TLS (rustls on aws-lc-rs). Gap 7 is where this list belongs. |
| V11.2.1 | 2 | Industry-validated implementations | Met | aws-lc-rs and rustls, and the RustCrypto project's SHA-2 and Blowfish. Nothing hand-rolled. |
| V11.2.3 | 2 | At least 128-bit security | Accepted | rustls' default suites, all of 128 bits or more. RSA keys of 2,048 bits, about 112, are accepted for the reason in Java's row, and smaller ones refused. |
| V11.3.2 | 1 | Approved ciphers and modes | Met | rustls has AES-GCM and ChaCha20-Poly1305 only. |
| V11.4.2 | 2 | Password hashing KDF | Partial | Costs 4 to 31, checked while the configuration loads. Gap 11 is the same. |
| V11.6.1 | 2 | Approved key generation and signatures | Met | r7 signs nothing. `es512_and_ps256_verify`, `keys_as_java_writes_them`. |

## V12 Secure Communication

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V12.1.1 | 1 | Only TLS 1.2 and 1.3 | Operator | The listener is plaintext by design. Towards upstreams, rustls has no older version to fall back to. |
| V12.3.2 | 2 | TLS clients validate certificates | Met | The chain and the host's name (`a_certificate_outside_the_trust_store_is_refused`, `a_certificate_for_another_host_is_refused`). There is no setting to turn it off. |
| V12.3.4 | 2 | Trusted certificates between internal services | Operator | `SSL_CERT_FILE` and `SSL_CERT_DIR` name the authorities to trust in place of the public ones. A file named there that cannot be read stops the start (`authorities_are_read_from_a_file_and_directories`). There is no trust store for one upstream alone. |

## V13 Configuration

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V13.2.2 | 2 | Least-privilege accounts for backend communication | Operator | UID 65532 on a distroless image without a shell; journals are 0640 in a 0750 directory (`segment.rs`). |
| V13.3.2 | 2 | Least privilege for secrets | Operator | Secrets are masked on the management port as in Java, and so are all settings of a plug-in's filter, by name shown and by value not (`the_management_port_shows_its_summary_and_stages`). They are left out of debug output (`a_snapshot_never_shows_a_secret_in_debug_output`, `the_fingerprint_key_never_shows_in_debug_output`) and configuration errors (`a_sensitive_value_is_never_repeated`). |
| V13.4.1 | 1 | No source control metadata served | Operator | `hidden_segments_but_not_well_known`. |
| V13.4.2 | 2 | Debug modes off | Met | No debug endpoints. The log is at `info` unless `R7_LOG` says otherwise, and no level of r7's own holds a header, a query or a body. |
| V13.4.3 | 2 | No directory listings | Met | Script `static-files-lookup`. |
| V13.4.4 | 2 | TRACE not supported | Met | Script `trace`. |
| V13.4.5 | 2 | Documentation and monitoring endpoints not exposed | Operator | 127.0.0.1 unless `management.host` or `R7_MANAGEMENT_HOST` says otherwise, which the image does. |

## V14 Data Protection

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V14.1.1 | 2 | Sensitive data identified and classified | Partial | The same safe lists (vectors of `safe-headers.json`), and gap 7. |
| V14.2.1 | 1 | No sensitive data in URLs | Met | Query values are fingerprinted at every level (`query_values_are_redacted_in_both_request_lines_at_every_level`, vectors of `redacted-queries.json`). Log lines carry the request's id, and neither its path nor its query. |
| V14.2.2 | 2 | Sensitive data not cached in server components | Accepted | The same cache of 1,024 SHA-256 digests in each `BasicAuth`, for 15 minutes after last use. |
| V14.2.4 | 2 | Controls for sensitive data (retention, logging) | Met | As in Java, with `storage.retention` in place of the reaper: a segment goes once every tailer listed has read it, or after `ttl`, where one is set, whether it was read or not. With neither, the gateway warns at start that nothing is deleted. |

## V15 Secure Coding and Architecture

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V15.1.2 | 2 | SBOM and trusted component sources | Partial | `Cargo.lock` names every crate with its version and checksum, all from crates.io, and every build uses it as it is. Base images are pinned by digest. No SBOM is published with an image yet (roadmap). |
| V15.1.3 | 2 | Documented resource-demanding functionality | Partial | As in Java (gap 7). |
| V15.2.1 | 1 | No components past remediation time frames | Partial | OSV-Scanner reads `Cargo.lock` in CI and weekly, and fails on any advisory not accepted; Dependabot proposes updates. The packages of the base images are not scanned (roadmap); they are few, glibc and the certificates among them. |
| V15.2.2 | 2 | Defences against resource exhaustion | Partial | Limits on connections, on the time and size of a request's head, on bodies, on upstream connections and queues, on bcrypt and on regular expressions; a journal that cannot keep up holds back the requests it records, and one that has failed refuses them. Gap 7 is their documentation. |
| V15.2.3 | 2 | No extraneous functionality in production | Met | The image holds one program and the C library. The gateway's process carries the tailer's code, which only the argument `tail` runs. |
| V15.3.2 | 2 | Outbound calls do not follow redirects | Met | The proxy never does. The fetch of an identity provider's keys follows at most 5, from `https` to `https` (`redirects_resolve_relative_references_and_stay_on_https`). |
| V15.3.3 | 2 | Mass assignment | Met | V1.5.2. |
| V15.3.4 | 2 | Original client IP transferred through trusted fields | Met | `walks_the_chain_from_a_trusted_peer`, scripts `xff-*`. |
| V15.3.5 | 2 | Strict types and comparisons | Met | Rust. |
| V15.3.7 | 2 | HTTP parameter pollution | Met | `repeated_values_must_all_agree`, `query_values_must_agree`, scripts `pred-header-repeated`, `pred-cookie-repeated-disagree`. |

## V16 Security Logging and Error Handling

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V16.2.1 | 2 | Who/what/when/where metadata | Met | The same journal: the Java tailer reads the Rust gateway's segments in CI and gets what the Java gateway's give (`ForeignHttpJournalTest`). |
| V16.2.2 | 2 | Synchronised time, UTC or explicit offset | Operator | Log lines are ISO-8601 in UTC, with milliseconds. The clock is the host's. |
| V16.2.3 | 2 | Logs only to documented destinations | Partial | The journal goes to `work_dir` and the log to standard error. Gap 7. |
| V16.2.4 | 2 | Logs readable by the log processor | Met | The tailer writes the same files as Java's (`compat/outputs`). |
| V16.2.5 | 2 | Sensitive data logged by protection level | Met | V13.4.2 and V14.2.1. |
| V16.3.1 | 2 | All authentication operations logged | Operator | As in Java, through the journal. |
| V16.3.3 | 2 | Security control bypass attempts logged | Operator | As in Java. A predicate of a plug-in that fails while a route is sought is journaled under `unrouted` too, with the reason `failed`. |
| V16.3.4 | 2 | Unexpected errors and control failures logged | Met | A failed request to an upstream is logged with its id, the target and the cause, a target that goes down or comes back, a pattern over its budget, and a panic. Failures of a target, and patterns over their budget, come at most once a second for each, with the number left out, so that an outage does not drown the log (`one_line_a_second_counts_those_left_out`). An unexpected failure or a panic is a defect in r7 or a plug-in, and is logged each time. |
| V16.4.1 | 2 | Log injection prevented | Met | The journal is binary, with lengths. In the log, what follows a line break inside a message is indented and other control characters are written out (`a_message_cannot_pass_for_another_line`). |
| V16.4.2 | 2 | Logs protected from access and modification | Operator | V13.2.2 for the journal, and a lock that keeps a second gateway out of its directory (`a_directory_another_gateway_journals_to_is_refused`). The gateway alone writes the journal and deletes its sealed segments, by `storage.retention` (`rust/crates/r7-server/tests/retention.rs`); the tailer mounts it read-only. |
| V16.5.1 | 2 | Generic error messages | Met | The same bodies as Java; `a_panic_is_a_500_that_is_on_record` holds a panic to it. |
| V16.5.2 | 2 | Secure operation when dependencies fail | Met | Scripts `filter-circuit-breaker`, `fallback-when-down`, `upstream-refused`; `keys_that_cannot_be_had_are_503`. |
| V16.5.3 | 2 | Fail securely, never open | Met | A panic or a pattern over its budget while a request is handled answers 500, and nothing goes upstream. A panic while a response is handled answers 500 in place of what the upstream sent. A completed filter runs once the client has its answer, so its panic is logged and changes nothing. A journal that has stopped answers 503 to what it was to record (`a_stopped_journal_refuses_what_it_cannot_record`). A journal rule that fails decides nothing: the exchange is recorded as the other rules and the route's levels say, with the failure on record under `gateway.journal.rule_error`. |
