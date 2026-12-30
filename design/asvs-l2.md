# OWASP ASVS 5.0 Level 2 self-assessment

This file is r7's evidence for the claim *self-assessed against OWASP ASVS 5.0.0, Level 2*. It lists every Level 1 and Level 2 requirement, 253 in total. Each row gives the requirement's status and its evidence: the control that meets it, the reason it does not apply, or what still has to happen before it is met.

The point is transparency, not a clean sheet: an Accepted row is a legitimate outcome when its reason is written down. This is a working document, not yet a claim. It becomes one when every **Gap** and **Partial** row is closed or turned into a recorded decision, and someone outside the project has reviewed the evidence. Keep it current: a PR that removes a control, or adds a feature that brings a chapter into scope, updates the rows it touches.

"Script" below is one in [`compat/http`](../compat/http): a raw request, with the answer and what the upstream was sent, run by `rust/crates/r7-server/tests/http_compat.rs`. Other tests are named by their function.

## Scope and assumptions

- **r7 is the edge of an application, not the application.** Requirements about user accounts, sessions, business logic and payload content belong to the upstream services and are marked N/A here. r7's own contribution is routing, request hygiene, route-level access control, limits and the audit journal.
- **The data-plane listener is plaintext by design.** r7 runs on a private network or behind a TLS-terminating load balancer, and still expects hostile traffic on that network. TLS requirements for the listener are Accepted or Operator, never Met.
- **The management port is unauthenticated, so it must stay private.** It binds to 127.0.0.1 by default. The container image sets `R7_MANAGEMENT_HOST=0.0.0.0` so that a published status port works; in a container deployment, keeping that port off untrusted networks is the operator's job.
- **Operators write the routes.** Where r7 provides a control but the configuration decides whether it is used (CORS, rate limits, response headers, journal levels), the row is **Operator** and the evidence names the control.
- **`unsafe` is forbidden in the workspace** by the compiler, except in `r7-journal-fbs`, which holds the code `flatc` generates. What is left is in dependencies: the libraries of the Rust project and hyper, tokio, rustls, zstd and the like.
- **Plug-ins are compiled in** and run with all of r7's rights. Whoever builds with one vouches for it.

## Status legend

| Status | Meaning |
|---|---|
| Met | r7 satisfies it; the evidence names the code, PR or test. |
| Partial | Satisfied in part. The row names what is missing: a numbered gap, a roadmap item, or a recorded decision (Accepted, with its row). |
| Gap | Not satisfied yet; a numbered gap below tracks the fix. |
| Accepted | Deliberately not satisfied, with the reason recorded. |
| Operator | r7 provides the means; whether it holds depends on deployment or configuration. |
| N/A | r7 has no such feature; where one exists, it belongs to the upstream. |

## Summary

| Chapter | Met | Partial | Gap | Accepted | Operator | N/A |
|---|---:|---:|---:|---:|---:|---:|
| V1 Encoding and Sanitization | 15 |  |  |  |  | 12 |
| V2 Validation and Business Logic | 4 | 1 |  |  | 1 | 5 |
| V3 Web Frontend Security | 5 |  |  |  | 13 | 1 |
| V4 API and Web Service | 2 |  |  | 1 | 2 | 5 |
| V5 File Handling | 3 |  |  |  |  | 6 |
| V6 Authentication | 6 |  |  | 2 | 2 | 25 |
| V7 Session Management |  |  |  |  |  | 18 |
| V8 Authorization | 2 |  |  |  | 1 | 4 |
| V9 Self-contained Tokens | 6 |  |  |  | 1 |  |
| V10 OAuth and OIDC | 3 |  |  |  | 2 | 24 |
| V11 Cryptography | 5 | 2 |  | 2 | 1 | 4 |
| V12 Secure Communication | 1 |  |  | 2 | 5 | 1 |
| V13 Configuration | 3 | 3 |  | 1 | 6 |  |
| V14 Data Protection | 4 | 2 |  | 1 | 1 | 1 |
| V15 Secure Coding and Architecture | 9 | 4 |  |  |  |  |
| V16 Security Logging and Error Handling | 8 | 2 |  |  | 6 |  |
| V17 WebRTC |  |  |  |  |  | 7 |
| **Total** | **76** | **14** | **0** | **9** | **41** | **113** |

## Gaps

The Partial rows refer to these by number. The numbers left out are closed.

7. **Security documentation** (V2.1.3, V11.1.2, V13.1.1, V14.1.x, V15.1.3, V15.2.2, V16.1.1, V16.2.3). `SECURITY.md` is done. Still to write: one page with the classes of data, every connection r7 makes, the cryptography it uses, what is in the log and the journal, what is expensive, and every limit.
11. **bcrypt cost floor** (V11.4.2). Any cost from 4 to 31 is accepted. Refuse, or warn at load about, a cost below 10.
12. **Short-lived credentials towards upstreams** (V13.2.1). Accepted: the private network is the trust boundary.

Also recorded:

- **Accepted:** the listener is plaintext and `BasicAuth` is single-factor (V12.2.1, V12.3.1, V4.4.1, V6.3.3); see Scope.
- **Accepted:** each `BasicAuth` filter instance caches SHA-256 digests of verified credentials in memory, up to 1,024 per instance, to avoid a bcrypt round per request (V14.2.2).
- **Accepted:** only static credentials towards upstreams (V13.2.1), and bcrypt's 72-byte password limit (V6.2.8).
- **Accepted:** 2,048-bit RSA keys, about 112 bits of security, from identity providers and in certificates (V11.2.3).
- **Roadmap:** publishing an SBOM with each image moves V15.1.2 to Met, and scanning the container base images moves V15.2.1 to Met.

## V1 Encoding and Sanitization

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V1.1.1 | 2 | Decode input to canonical form once, before validation | Met | `paths::decode` decodes once, and `paths::check` refuses what could be read in two ways, before routing (`guard_refuses_ambiguous_paths`, the vectors of `request-paths.json`, scripts `dot-segments`, `double-slash`, `double-encoded`, `encoded-slash`). A path a filter changed is checked again before it is sent. |
| V1.1.2 | 2 | Encode output as the final step, for its interpreter | Met | A rewritten path is encoded where it is set (`encoders_keep_what_needs_no_escape`), and the head of an upstream request is written by hyper from checked header values. |
| V1.2.1 | 1 | Context-aware output encoding (HTML, headers) | Met | A header name or value that HTTP does not allow cannot be represented in hyper's types, so it cannot be sent. Values from the configuration are refused while it loads, values from a request answer with 400 (script `filter-rewrite-value-control`), and those of a plug-in with 500 (`a_panic_is_a_500_that_is_on_record`). |
| V1.2.2 | 1 | Encode untrusted data in built URLs; safe URL schemes only | Met | `TemplateRedirect` keeps to its template's origin and encodes captured text for the component it lands in (scripts `filter-redirect`, `filter-redirect-away`). |
| V1.2.3 | 1 | Encode when building JavaScript/JSON | Met | All JSON is written by serde_json. The dashboard escapes every value from the configuration and has no inline handlers. |
| V1.2.4 | 1 | Parameterised database queries | N/A | r7 has no database and builds no SQL; the tailers write JSON and WARC files, not queries. |
| V1.2.5 | 1 | OS command injection | N/A | r7 never starts processes. |
| V1.2.6 | 2 | LDAP injection | N/A | No LDAP. |
| V1.2.7 | 2 | XPath injection | N/A | No XPath. |
| V1.2.8 | 2 | LaTeX injection | N/A | No LaTeX. |
| V1.2.9 | 2 | Escape regex metacharacters in untrusted input | Met | Patterns come only from configuration. One without look-around, back-references and atomic or possessive groups runs in time linear in its input. Any other is given up on once a match has stepped back 250,000 times, and the request is refused (`a_match_that_backtracks_without_end_is_given_up_on`). |
| V1.3.1 | 1 | Sanitise WYSIWYG HTML | N/A | r7 accepts no HTML content. |
| V1.3.2 | 1 | No eval or dynamic code execution | Met | No scripting and no loading of code. Filters and predicates, a plug-in's included, are compiled into the program. |
| V1.3.3 | 2 | Sanitise data before dangerous contexts | Met | V1.1.1 and V1.2.1. |
| V1.3.4 | 2 | Sanitise user-supplied SVG | N/A | r7 accepts no uploads to serve back. |
| V1.3.5 | 2 | Sanitise template/markup languages | N/A | No user-supplied markup is rendered. |
| V1.3.6 | 2 | SSRF protection | Met | Upstream targets come only from configuration. Absolute-form requests naming another host are refused (script `absolute-form-other-host`). Forwarded addresses are parsed as literals (vectors of `remote-addresses.json`). |
| V1.3.7 | 2 | Template injection | Met | Request data fills the placeholders of a template that was parsed when the configuration was loaded (`interpolation_fills_values_and_places_a_missing_variable_at_its_path`, script `filter-redirect`). |
| V1.3.8 | 2 | JNDI injection | N/A | No JNDI, and no lookups in log messages. |
| V1.3.9 | 2 | Memcache injection | N/A | No memcache. |
| V1.3.10 | 2 | Format string safety | Met | Format strings are literals the compiler checks. |
| V1.3.11 | 2 | SMTP/IMAP injection | N/A | No mail. |
| V1.4.1 | 2 | Memory-safe buffers | Met | `unsafe_code = "forbid"` for the workspace; the generated FlatBuffers code verifies a buffer before it reads one. The journal is read and written with `pread` and `pwrite`, not a mapping. Raw requests, tokens, paths, configuration and journal segments are fuzzed with AddressSanitizer on every pull request that touches `rust/`, and for longer every night (`fuzz.yml`). |
| V1.4.2 | 2 | Prevent integer overflow | Met | Sizes and counts are 64 bits and bounded where the configuration is read. The fuzz targets, the journal's length fields among them, run with overflow checks, where an overflow is a failure; so does every test. The times in a token are the exception: they stop at the furthest there is, so that none wraps around (`refused_tokens`). |
| V1.4.3 | 2 | Release resources, no dangling references | Met | Connections, files and tasks are owned and closed as their owner goes, with an exchange that is cut off half-way too (`an_exchange_cut_off_in_a_filter_is_recorded_by_the_response_rules`). |
| V1.5.1 | 1 | XML parsers without external entities | N/A | No XML. YAML is read without aliases, and with a limit on its size and depth. |
| V1.5.2 | 2 | Safe deserialisation | Met | serde maps the configuration onto fixed structs and refuses unknown fields. |

## V2 Validation and Business Logic

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V2.1.1 | 1 | Documented input validation rules | Met | `docs/config.md` says which paths are refused and what each `Require*` and `Match*` filter checks. `docs/server.md` has the listener's limits. |
| V2.1.2 | 2 | Documented cross-field consistency rules | N/A | r7 does not interpret business data. |
| V2.1.3 | 2 | Documented business logic limits | Partial | Rate and size limits and the limit on regular expressions are documented with their settings. No page lists every limit (gap 7). |
| V2.2.1 | 1 | Positive input validation | Met | Framing is validated by hyper and again by r7 (V4.2.1), paths and header text as in V1; the configuration by `r7 --validate-only` and every start (`compat/config`). |
| V2.2.2 | 1 | Validation at a trusted service layer | Met | All checks run in the gateway. |
| V2.2.3 | 2 | Combinations of related data items are reasonable | N/A | No business data. |
| V2.3.1 | 1 | Business flows in sequence | N/A | No business flows. |
| V2.3.2 | 2 | Business logic limits implemented | Met | `RateLimiter` and `RequestSizeLimit` (scripts `filter-rate-limit`, `chunked-over-route-limit`; `past_the_limit_a_new_client_replaces_the_bucket_used_longest_ago`). |
| V2.3.3 | 2 | Transactions | N/A | No business transactions. |
| V2.3.4 | 2 | Locking for limited resources | N/A | No bookable resources. |
| V2.4.1 | 2 | Anti-automation controls | Operator | `RateLimiter` per client address, IPv6 by /64, on the routes the operator chooses. bcrypt runs at most half as many checks at once as there are cores. |

## V3 Web Frontend Security

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V3.2.1 | 1 | Prevent rendering in the wrong context | Met | `nosniff` and `text/plain; charset=utf-8` on what r7 writes itself, and `X-Frame-Options: DENY`, `no-store` and a policy on the management port (`the_port_answers`). |
| V3.2.2 | 1 | Render text with safe DOM functions | Met | Dashboard values are escaped, and one delegated listener reads `data-` attributes. |
| V3.3.1 | 1 | Cookies Secure, with a `__Host-`/`__Secure-` prefix | Operator | `SetResponseCookie` sets `Secure` unless configured `secure: false`; the cookie name, and so the prefix, is the operator's. Behind TLS termination the browser sees HTTPS, so `Secure` holds. |
| V3.3.2 | 2 | SameSite set per cookie purpose | Operator | Only the operator knows a cookie's purpose. r7 defaults to `SameSite=Lax` and refuses `None` without `secure` (script `filter-status-and-cookies`, `compat/config`). |
| V3.3.3 | 2 | `__Host-` prefix | Operator | The cookie name is the operator's. |
| V3.3.4 | 2 | HttpOnly for cookies scripts must not read | Operator | Only the operator knows whether script needs a cookie. r7 sets `HttpOnly` unless configured `http_only: false`. |
| V3.4.1 | 1 | HSTS | Operator | Needs TLS, which r7's listener does not terminate. Set it at the TLS terminator, or with `SetResponseHeader` behind one. |
| V3.4.2 | 1 | CORS allow-origin fixed or allowlisted | Operator | Where configured, `Cors` echoes only the origins listed, adds `Vary: Origin` and overrules what the upstream grants (scripts `filter-cors-*`). Which routes have it is the operator's decision. |
| V3.4.3 | 2 | Content-Security-Policy | Operator | The dashboard has `default-src 'none'` and its one script by hash, computed from the page (`the_policy_allows_the_page_s_script_and_no_other`). Proxied responses keep the upstream's headers unless `SetResponseHeader` adds one. |
| V3.4.4 | 2 | `X-Content-Type-Options: nosniff` on all responses | Operator | Everything r7 writes itself carries `nosniff`: error and refusal responses, short-circuits, static content and the management port. Proxied responses keep the upstream's headers unless the operator adds it with a global `SetResponseHeader`. |
| V3.4.5 | 2 | Referrer-Policy | Operator | Management sends `no-referrer`. Data-plane pages are the upstream's; `SetResponseHeader` can add one. |
| V3.4.6 | 2 | CSP `frame-ancestors` | Operator | Management sends `frame-ancestors 'none'` and `X-Frame-Options: DENY`. Proxied responses keep the upstream's headers, so on the data plane it holds only where the upstream sends one or the operator adds one with `SetResponseHeader`. |
| V3.5.1 | 1 | Cross-origin requests validated without preflight | Operator | The upstream's CSRF defence. r7 can require an origin header with `RequireMatchRequestHeader`. |
| V3.5.2 | 1 | Sensitive calls cannot avoid preflight | Operator | As V3.5.1. |
| V3.5.3 | 1 | Sensitive functions do not use safe methods | Met | The management port answers GET and HEAD only and changes nothing. It also answers only to names that are its own, which keeps a page elsewhere from reading it through DNS rebinding (`only_names_that_are_this_port_s_are_answered`). |
| V3.5.4 | 2 | Separate applications on separate hostnames | Operator | The `Host` predicate supports it; the deployment decides. |
| V3.5.5 | 2 | postMessage origin checks | N/A | The dashboard uses no postMessage. |
| V3.7.1 | 2 | Supported client-side technologies only | Met | The dashboard is plain HTML and JavaScript. |
| V3.7.2 | 2 | Redirects to other domains only from an allowlist | Met | `TemplateRedirect` refuses locations that leave the template's origin. Upstream `Location` headers pass through unchanged, as the upstream's decision. |

## V4 API and Web Service

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V4.1.1 | 1 | Content-Type with charset on every body | Operator | What r7 writes itself says UTF-8, on the management port too (`the_port_answers`, scripts `no-route`, `static-files-lookup`). `StaticContent` types files by extension without a charset, because only the operator knows how they are encoded. |
| V4.1.2 | 2 | HTTP-to-HTTPS redirects only on user-facing endpoints | N/A | r7 does not redirect to HTTPS. TLS is in front of it. |
| V4.1.3 | 2 | Intermediary-set headers cannot be overridden by clients | Met | `sanitize` takes forwarding headers off a request from an untrusted peer (`strips_what_must_not_reach_an_upstream`, scripts `forwarded-header`, `xff-spoofed-prefix`, `identity-header-spellings`). |
| V4.2.1 | 2 | Message boundaries (request smuggling) | Met | hyper frames requests by RFC 9112. r7 refuses a transfer coding other than `chunked` and conflicting lengths, never forwards the client's framing headers, and writes its own (scripts `cl-*`, `te-*`, `chunk-*`, `space-before-colon`). A chunked body that breaks off is never completed towards the upstream. HTTP/2 does not run at all. Raw requests and raw upstream answers are fuzzed, and what each side is then sent is held to RFC 9112 (`rust/fuzz`, `exchange`). |
| V4.3.1 | 2 | GraphQL cost limits | N/A | No GraphQL. |
| V4.3.2 | 2 | GraphQL introspection | N/A | No GraphQL. |
| V4.4.1 | 1 | WSS only | Accepted | The listener is plaintext by design (see Scope). WebSocket upgrades are proxied as-is. |
| V4.4.2 | 2 | WebSocket Origin checked | Operator | `RequireMatchRequestHeader` on `Origin` keeps an upgrade to the origins listed. There is no control of its own. Scripts `websocket-upgrade`, `websocket-bad-version`. |
| V4.4.3 | 2 | Dedicated WebSocket tokens | N/A | r7 has no sessions; the upstream's. |
| V4.4.4 | 2 | WebSocket tokens from the HTTPS session | N/A | As V4.4.3. |

## V5 File Handling

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V5.1.1 | 2 | Documented upload types and sizes | N/A | r7 stores no uploads. Proxied bodies are bounded by `max_entity_size` and `RequestSizeLimit`. |
| V5.2.1 | 1 | Only file sizes that can be processed | Met | Scripts `body-over-server-limit`, `body-over-route-limit`, `chunked-over-route-limit`. |
| V5.2.2 | 1 | File extension and content validated | N/A | No uploads. |
| V5.2.3 | 2 | Archive size and count limits | N/A | r7 does not decompress. |
| V5.3.1 | 1 | Uploaded files never executed | Met | `StaticContent` serves files as bytes; nothing is executed. |
| V5.3.2 | 1 | File paths from trusted data | Met | `StaticContent` opens a file one directory at a time from its base, and follows no symbolic link unless told to, so a link swapped in between is not followed either (`resolve_stays_under_the_base`, `a_link_swapped_in_after_resolving_is_not_opened_unless_links_may_be_followed`, `hidden_segments_but_not_well_known`). |
| V5.4.1 | 2 | Ignore user filenames, set Content-Disposition | N/A | No downloads generated from user filenames. |
| V5.4.2 | 2 | Served filenames encoded | N/A | As V5.4.1. |
| V5.4.3 | 2 | Antivirus scanning of untrusted files | N/A | r7 does not accept files to serve. |

## V6 Authentication

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V6.1.1 | 1 | Documented anti-brute-force controls | Met | `docs/config.md` says `BasicAuth` has no lockout, and shows a `RateLimiter` before it and journaling of failed logins with an `on_response` rule on `Status`. It also says that a `503` means too many password checks at once. |
| V6.1.2 | 2 | Context-specific password blocklist | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.1.3 | 2 | All authentication pathways documented | Met | `BasicAuth`, `JwtAuth` and `ClientCredentials` are the only authenticators, all in `docs/config.md`. |
| V6.2.1 | 1 | Password length at least 8 | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.2 | 1 | Users can change passwords | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.3 | 1 | Password change needs the current password | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.4 | 1 | Check against top 3000 passwords | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.5 | 1 | No composition rules | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.6 | 1 | Password fields masked | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.7 | 1 | Paste and password managers allowed | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.8 | 1 | Password verified exactly as received | Accepted | The password reaches bcrypt as it was sent, but bcrypt reads only its first 72 bytes. Accepted as bcrypt's documented limit: `BasicAuth` is for machines, whose passwords are far shorter. |
| V6.2.9 | 2 | 64-character passwords allowed | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.10 | 2 | No forced rotation | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.11 | 2 | Context-word blocklist applied | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.2.12 | 2 | Breached-password check | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.3.1 | 1 | Credential stuffing and brute-force controls | Operator | bcrypt runs at most half as many checks at once as there are cores. An unknown user costs a check against a dummy hash of the highest configured cost, so with the same cost for every user, as the documentation asks, the time does not say which users exist (`credentials_are_checked_and_remembered`, script `filter-basic-auth`). Guesses are limited by the `RateLimiter` that the documentation asks for on exposed routes. |
| V6.3.2 | 1 | No default accounts | Met | No users exist until configured. |
| V6.3.3 | 2 | MFA for access | Accepted | `BasicAuth` is single-factor, meant for machine clients and internal tools. User-facing authentication with MFA belongs to the upstream or an identity provider in front. |
| V6.3.4 | 2 | No undocumented authentication pathways | Met | A fallback route runs its own filters (script `fallback-chain`). |
| V6.4.1 | 1 | Initial passwords random and short-lived | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.4.2 | 1 | No password hints | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.4.3 | 2 | Secure password reset | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.4.4 | 2 | MFA recovery with identity proofing | N/A | `BasicAuth` checks configured bcrypt hashes; there is no user store, registration, password change or recovery. Credential policy belongs to whoever generates the hashes. |
| V6.5.1 | 2 | OTPs single use | N/A | r7 has no OTP or out-of-band factors. |
| V6.5.2 | 2 | Lookup secrets hashed | N/A | r7 has no OTP or out-of-band factors. |
| V6.5.3 | 2 | OTP secrets from a CSPRNG | N/A | r7 has no OTP or out-of-band factors. |
| V6.5.4 | 2 | OTP entropy | N/A | r7 has no OTP or out-of-band factors. |
| V6.5.5 | 2 | OTP lifetime | N/A | r7 has no OTP or out-of-band factors. |
| V6.6.1 | 2 | PSTN OTP restrictions | N/A | r7 has no OTP or out-of-band factors. |
| V6.6.2 | 2 | Out-of-band codes bound to the request | N/A | r7 has no OTP or out-of-band factors. |
| V6.6.3 | 2 | Out-of-band code brute force | N/A | r7 has no OTP or out-of-band factors. |
| V6.8.1 | 2 | Identity not spoofable across IdPs | Met | `an_unlisted_issuer_or_hmac_token_is_refused_without_fetching_keys`; keys are held by issuer. |
| V6.8.2 | 2 | Assertion signatures validated | Met | V9.1.1. |
| V6.8.3 | 2 | SAML assertions used once | N/A | No SAML. |
| V6.8.4 | 2 | Authentication strength from the IdP verified | Operator | `JwtAuth` does not judge how a user signed in. `forward_claims_as_headers` can hand a claim such as `acr` to the upstream that needs to know. |

## V7 Session Management

Not applicable: r7 is stateless: no sessions or session tokens. `BasicAuth` verifies every request.

<details><summary>18 requirements</summary>

| ID | L | Requirement |
|---|---|---|
| V7.1.1 | 2 | Session timeouts documented |
| V7.1.2 | 2 | Concurrent sessions documented |
| V7.1.3 | 2 | Federated session systems documented |
| V7.2.1 | 1 | Session tokens verified by a backend |
| V7.2.2 | 1 | Dynamic session tokens |
| V7.2.3 | 1 | Reference tokens from a CSPRNG |
| V7.2.4 | 1 | New token on authentication |
| V7.3.1 | 2 | Inactivity timeout |
| V7.3.2 | 2 | Absolute session lifetime |
| V7.4.1 | 1 | Termination prevents reuse |
| V7.4.2 | 1 | Sessions end when accounts are disabled |
| V7.4.3 | 2 | Terminate other sessions after factor change |
| V7.4.4 | 2 | Visible logout |
| V7.4.5 | 2 | Admins can terminate sessions |
| V7.5.1 | 2 | Re-authentication before sensitive changes |
| V7.5.2 | 2 | Users can view and end sessions |
| V7.6.1 | 2 | RP/IdP session lifetimes |
| V7.6.2 | 2 | Session creation needs user action |

</details>

## V8 Authorization

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V8.1.1 | 1 | Documented function- and data-level authorisation rules | Met | Route predicates and filters are the function-level rules, declared in `routes.yaml`, with first-match semantics specified in `docs/config.md`. Data-level rules are the upstream's. |
| V8.1.2 | 2 | Documented field-level rules | N/A | r7 does not inspect payloads. |
| V8.2.1 | 1 | Function-level access needs explicit permission | Operator | A route is public unless the operator puts an authenticating or a `Require*` filter on it. The check then holds: ambiguous paths are refused, a fallback runs its own filters (scripts `fallback-chain`, `fallback-when-down`), and no match is 404 (`no-route`). |
| V8.2.2 | 1 | Data-specific access (IDOR) | N/A | The upstream's. |
| V8.2.3 | 2 | Field-level access | N/A | The upstream's. |
| V8.3.1 | 1 | Authorisation at a trusted layer | Met | V4.1.3. |
| V8.4.1 | 2 | Cross-tenant controls | N/A | r7 is single-tenant. |

## V9 Self-contained Tokens

`JwtAuth` verifies access tokens. r7 issues none.

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V9.1.1 | 1 | Token signature validated | Met | aws-lc-rs verifies it before any claim but `iss` is used (`refused_tokens`, `a_valid_token_sets_the_subject_and_username`). Tokens and key sets are fuzzed. |
| V9.1.2 | 1 | Algorithm allowlist | Met | RS, PS and ES, 256 to 512 bits (`Alg::of`); a key is used only with the algorithms of its own type and curve. |
| V9.1.3 | 1 | Trusted key sources | Met | The configured `jwks_url` only. A token's `jku`, `x5u` and `jwk` are never read. |
| V9.2.1 | 1 | Validity window checked | Met | `exp` is required, and compared with the time after any fetch of keys (`refused_tokens`, `registered_claims_must_have_their_types`). |
| V9.2.2 | 2 | Token type checked | Operator | The type must be `JWT`, `at+jwt` or absent. Many identity providers mark ID tokens `JWT` too, so what tells an access token apart is an `audience` that only access tokens carry, which is the operator's to choose. |
| V9.2.3 | 2 | Audience checked | Met | `claims_pass`, `refused_tokens`. |
| V9.2.4 | 2 | Audience restriction per issuer key | Met | A token without an audience is refused. The docs say why: an identity provider signs the tokens of all its clients with the same keys. |

## V10 OAuth and OIDC

With `JwtAuth`, r7 is a resource server's front door. It is not an OAuth client or an authorisation server.

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V10.1.1 | 2 | Tokens only to components that need them | Met | `JwtAuth` takes the verified token off the request; `forward_credentials` passes it on where an upstream needs it. |
| V10.3.1 | 2 | Resource server audience check | Met | V9.2.3. |
| V10.3.2 | 2 | Delegated authorisation from claims | Operator | r7 does not decide by scope. The upstream does, from the claims forwarded to it. |
| V10.3.3 | 2 | Unique user from token | Met | The journal identifies a caller by issuer and subject; the username beside them is for the reader. |
| V10.3.4 | 2 | Authentication strength from token | Operator | As V6.8.4. |

Not applicable: the requirements for clients and authorisation servers.

<details><summary>24 requirements</summary>

| ID | L | Requirement |
|---|---|---|
| V10.1.2 | 2 | Values bound to the authorisation flow |
| V10.2.1 | 2 | OAuth client CSRF protection |
| V10.2.2 | 2 | Mix-up defence |
| V10.4.1 | 1 | Redirect URI allowlist |
| V10.4.2 | 1 | Authorisation code single use |
| V10.4.3 | 1 | Authorisation code lifetime |
| V10.4.4 | 1 | Only the grants a client needs |
| V10.4.5 | 1 | Refresh token replay |
| V10.4.6 | 2 | PKCE |
| V10.4.7 | 2 | Dynamic client registration |
| V10.4.8 | 2 | Refresh token absolute expiry |
| V10.4.9 | 2 | Token revocation |
| V10.4.10 | 2 | Confidential client authentication |
| V10.4.11 | 2 | Minimal scopes |
| V10.5.1 | 2 | ID token replay |
| V10.5.2 | 2 | User from `sub` |
| V10.5.3 | 2 | AS metadata impersonation |
| V10.5.4 | 2 | ID token audience |
| V10.5.5 | 2 | Back-channel logout |
| V10.6.1 | 2 | OP response modes |
| V10.6.2 | 2 | Forced logout |
| V10.7.1 | 2 | Consent per request |
| V10.7.2 | 2 | Clear consent information |
| V10.7.3 | 2 | Consent review and revocation |

</details>

## V11 Cryptography

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V11.1.1 | 2 | Key management policy | Operator | r7 makes no keys. The one it is given is the journal's `fingerprint_key`: `docs/journaling.md` says what it protects, who may have it and what changing it costs, and keeping and replacing it is the operator's. The public keys of identity providers are fetched and replaced as those rotate them. |
| V11.1.2 | 2 | Cryptographic inventory | Partial | bcrypt (the `bcrypt` crate); SHA-256 (`sha2`) for `BasicAuth` cache keys, the dashboard's script hash and WARC digests; HMAC-SHA-256 for fingerprints and RSA and ECDSA verification of JWTs (aws-lc-rs); CRC32C against corruption only; TLS (rustls on aws-lc-rs). Gap 7 is where this list belongs. |
| V11.2.1 | 2 | Industry-validated implementations | Met | aws-lc-rs and rustls, and the RustCrypto project's SHA-2 and Blowfish. Nothing hand-rolled. |
| V11.2.2 | 2 | Crypto agility | Accepted | SHA-256 is fixed where changing it needs no migration: keys of caches in memory, and a hash computed at start. Where a digest is stored, it says what it is: WARC digests name their algorithm (`sha256:`), fingerprints their scheme (`fp:`), and bcrypt hashes their scheme and cost. TLS follows rustls. |
| V11.2.3 | 2 | At least 128-bit security | Accepted | rustls' default suites, all of 128 bits or more. RSA keys of 2,048 bits, about 112, are accepted from identity providers and in certificates, because most have them. Smaller ones are refused. |
| V11.3.1 | 1 | No ECB or weak padding | N/A | r7 encrypts nothing itself. |
| V11.3.2 | 1 | Approved ciphers and modes | Met | rustls has AES-GCM and ChaCha20-Poly1305 only. |
| V11.3.3 | 2 | Authenticated encryption | N/A | No application-level encryption. |
| V11.4.1 | 1 | Approved hash functions | Met | SHA-256 for binary verification. CRC32C detects corruption and is not a security control. |
| V11.4.2 | 2 | Password hashing KDF | Partial | bcrypt, at a cost of 4 to 31, checked while the configuration loads. The documentation recommends at least 10, and lower is still accepted (gap 11). |
| V11.4.3 | 2 | Collision-resistant integrity hashes | Met | SHA-256. Protecting the journal from tampering is out of scope: file permissions do that. |
| V11.4.4 | 2 | KDF for keys derived from passwords | N/A | No keys derived from passwords. |
| V11.5.1 | 2 | CSPRNG, 128 bits for unguessable values | N/A | r7 generates no secrets. Request IDs are correlation identifiers, not capabilities. |
| V11.6.1 | 2 | Approved key generation and signatures | Met | r7 signs nothing. `es512_and_ps256_verify`, `signed_tokens_of_wycheproof`. |

## V12 Secure Communication

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V12.1.1 | 1 | Only TLS 1.2 and 1.3 | Operator | The listener is plaintext by design. Towards upstreams, rustls has no older version to fall back to. |
| V12.1.2 | 2 | Recommended cipher suites | Operator | The listener is plaintext by design: r7 is deployed on private networks or behind a TLS-terminating load balancer (see Scope). |
| V12.1.3 | 2 | mTLS client certificates validated | N/A | No mTLS. |
| V12.2.1 | 1 | TLS for external-facing services | Accepted | The listener is plaintext by design: r7 is deployed on private networks or behind a TLS-terminating load balancer (see Scope). |
| V12.2.2 | 1 | Publicly trusted certificates | Operator | The listener is plaintext by design: r7 is deployed on private networks or behind a TLS-terminating load balancer (see Scope). |
| V12.3.1 | 2 | Encryption for all inbound and outbound connections | Accepted | The listener is plaintext by design: r7 is deployed on private networks or behind a TLS-terminating load balancer (see Scope). Upstream connections use TLS when the target URL is `https`. The management port binds to 127.0.0.1 by default. |
| V12.3.2 | 2 | TLS clients validate certificates | Met | The chain and the host's name (`a_certificate_outside_the_trust_store_is_refused`, `a_certificate_for_another_host_is_refused`). There is no setting to turn it off. |
| V12.3.3 | 2 | TLS between internal services | Operator | Per upstream, by using `https` target URLs. The certificate is validated and the hostname verified (V12.3.2). |
| V12.3.4 | 2 | Trusted certificates between internal services | Operator | `SSL_CERT_FILE` and `SSL_CERT_DIR` name the authorities to trust in place of the public ones. A file named there that cannot be read stops the start (`authorities_are_read_from_a_file_and_directories`). There is no trust store for one upstream alone. |

## V13 Configuration

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V13.1.1 | 2 | Communication needs documented | Partial | Upstreams are listed in `routes.yaml` and the ports in `server.yaml` (`docs/server.md`); no single page yet names every connection (data plane, management, upstreams, identity providers' keys, tailers' sinks). Gap 7. |
| V13.2.1 | 2 | Backend communication authenticated | Accepted | r7's own credentials towards an upstream are fixed ones (`InjectBasicAuth`, or a header), which ASVS 5.0 does not accept here, and there are no client certificates. Accepted where the private network is the trust boundary (see Scope). For a client that logs in with Basic, `ClientCredentials` gives the upstream a token that expires in its place. |
| V13.2.2 | 2 | Least-privilege accounts for backend communication | Operator | UID 65532 on a distroless image without a shell; journals are 0640 in a 0750 directory (`segment.rs`). |
| V13.2.3 | 2 | No default credentials for backend services | Operator | r7 ships none, but it cannot tell whether an operator's `InjectBasicAuth` or header credential is a default one. |
| V13.2.4 | 2 | Allowlist of external resources | Partial | Upstream targets and identity providers' key URLs are explicit in the configuration; requests cannot choose one (V1.3.6). A provider may redirect the fetch of its keys to another host, over `https` only: r7 does not hold that host to a list, and only the deployment's egress rules can. |
| V13.2.5 | 2 | Server-side allowlist for outbound requests | Partial | As V13.2.4. |
| V13.3.1 | 2 | Secrets management solution | Operator | `${VAR}` interpolation lets secrets come from the environment or a mounted secret rather than the YAML; the vault is the deployment's. |
| V13.3.2 | 2 | Least privilege for secrets | Operator | Access to the YAML, the environment and mounted secrets is the deployment's. r7 keeps secrets out of what it shows: they are masked on the management port, and so are all settings of a plug-in's filter, by name shown and by value not (`the_management_port_shows_its_summary_and_stages`), and they are left out of debug output (`a_snapshot_never_shows_a_secret_in_debug_output`, `the_fingerprint_key_never_shows_in_debug_output`) and configuration errors (`a_sensitive_value_is_never_repeated`). |
| V13.4.1 | 1 | No source control metadata served | Operator | `hidden_segments_but_not_well_known`. |
| V13.4.2 | 2 | Debug modes off | Met | No debug endpoints. The log is at `info` unless `R7_LOG` says otherwise, and no level of r7's own holds a header, a query or a body. |
| V13.4.3 | 2 | No directory listings | Met | Script `static-files-lookup`. |
| V13.4.4 | 2 | TRACE not supported | Met | Script `trace`. |
| V13.4.5 | 2 | Documentation and monitoring endpoints not exposed | Operator | 127.0.0.1 unless `management.host` or `R7_MANAGEMENT_HOST` says otherwise, which the image does. |

## V14 Data Protection

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V14.1.1 | 2 | Sensitive data identified and classified | Partial | The headers and query parameters that are journaled as sent are a list, and all else is a fingerprint (vectors of `safe-headers.json`). It is not written down as a classification (gap 7). |
| V14.1.2 | 2 | Protection requirements per level | Partial | As V14.1.1. |
| V14.2.1 | 1 | No sensitive data in URLs | Met | Query values are fingerprinted at every level (`query_values_are_redacted_in_both_request_lines_at_every_level`, vectors of `redacted-queries.json`). Log lines carry the request's id, and neither its path nor its query. |
| V14.2.2 | 2 | Sensitive data not cached in server components | Accepted | There is no response cache, and bodies are streamed. Each `BasicAuth` keeps the SHA-256 digests of up to 1,024 `Authorization` values it has verified, for 15 minutes after last use, so that bcrypt does not run for every request. They are in memory only. The risk accepted: a memory dump would let someone guess those passwords at the speed of SHA-256. |
| V14.2.3 | 2 | No sensitive data to untrusted parties | Met | r7 sends data only to configured upstreams and local journals; the dashboard loads no third-party resources. |
| V14.2.4 | 2 | Controls for sensitive data (retention, logging) | Met | Journal levels for each route and direction, lists of what is journaled as sent, and `storage.retention`: a segment goes once every tailer listed has read it, or after `ttl`, whether it was read or not. With neither, the gateway warns at start that nothing is deleted. |
| V14.3.1 | 1 | Client storage cleared on logout | N/A | No sessions. |
| V14.3.2 | 2 | Anti-caching headers for sensitive data | Operator | The management port sends `Cache-Control: no-store`. Data-plane responses keep the upstream's caching headers; only the operator knows which carry sensitive data, and can add `Cache-Control: no-store` to them with `SetResponseHeader`. |
| V14.3.3 | 2 | No sensitive data in browser storage | Met | The dashboard stores nothing. |

## V15 Secure Coding and Architecture

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V15.1.1 | 1 | Documented remediation time frames | Met | `SECURITY.md` sets fix deadlines by severity (Critical 7 days, High 30, Medium 90, Low next release) for r7 and its reachable dependencies. |
| V15.1.2 | 2 | SBOM and trusted component sources | Partial | `Cargo.lock` names every crate with its version and checksum, all from crates.io, and every build uses it as it is. Base images are pinned by digest. No SBOM is published with an image yet (roadmap). |
| V15.1.3 | 2 | Documented resource-demanding functionality | Partial | bcrypt, regular expressions, journaling bodies in full and static files cost the most. Each is bounded, but no page lists them together (gap 7). |
| V15.2.1 | 1 | No components past remediation time frames | Partial | OSV-Scanner reads `Cargo.lock` in CI and weekly, and fails on any advisory not accepted; Dependabot proposes updates. The packages of the base images are not scanned (roadmap); they are few, glibc and the certificates among them. |
| V15.2.2 | 2 | Defences against resource exhaustion | Partial | Limits on connections, on the time and size of a request's head, on bodies, on upstream connections and queues, on bcrypt and on regular expressions; a journal that cannot keep up holds back the requests it records, and one that has failed refuses them. Gap 7 is their documentation. |
| V15.2.3 | 2 | No extraneous functionality in production | Met | The image holds one program and the C library. The gateway's process carries the tailer's code, which only the argument `tail` runs. |
| V15.3.1 | 1 | Only the required fields returned | Met | Management answers mask secrets. |
| V15.3.2 | 2 | Outbound calls do not follow redirects | Met | The proxy never does. The fetch of an identity provider's keys follows at most 5, from `https` to `https` (`redirects_resolve_relative_references_and_stay_on_https`). |
| V15.3.3 | 2 | Mass assignment | Met | V1.5.2. |
| V15.3.4 | 2 | Original client IP transferred through trusted fields | Met | `walks_the_chain_from_a_trusted_peer`, scripts `xff-*`. |
| V15.3.5 | 2 | Strict types and comparisons | Met | Rust. |
| V15.3.6 | 2 | No prototype pollution | Met | The dashboard does not merge untrusted objects. |
| V15.3.7 | 2 | HTTP parameter pollution | Met | `repeated_values_must_all_agree`, `query_values_must_agree`, scripts `pred-header-repeated`, `pred-cookie-repeated-disagree`. |

## V16 Security Logging and Error Handling

| ID | L | Requirement | Status | Evidence |
|---|---|---|---|---|
| V16.1.1 | 2 | Logging inventory | Partial | `docs/journaling.md` covers the journal. What r7 writes to its log is not listed (gap 7). |
| V16.2.1 | 2 | Who/what/when/where metadata | Met | Every journaled exchange has its request id, the client's address and where it came from, the start lines, the status and the times (`journal.fbs`, `an_exchange_reads_back_as_it_was_journaled`). |
| V16.2.2 | 2 | Synchronised time, UTC or explicit offset | Operator | Log lines are ISO-8601 in UTC, with milliseconds. The clock is the host's. |
| V16.2.3 | 2 | Logs only to documented destinations | Partial | The journal goes to `work_dir` and the log to standard error. Gap 7. |
| V16.2.4 | 2 | Logs readable by the log processor | Met | JSON lines and WARC, both documented (`docs/journaling_reference.md`, `docs/warc.md`) and held to byte for byte (`compat/outputs`). |
| V16.2.5 | 2 | Sensitive data logged by protection level | Met | V13.4.2 and V14.2.1. |
| V16.3.1 | 2 | All authentication operations logged | Operator | The journal has them with who and the result, on routes that are journaled, or by an `on_response` rule on `Status`. |
| V16.3.2 | 2 | Failed authorisation logged | Operator | As V16.3.1: `Require*` refusals are journaled with their status when route journaling or a matching `on_response` rule covers it. |
| V16.3.3 | 2 | Security control bypass attempts logged | Operator | `unrouted` journals what is refused before a route is found, with the reason: a malformed request, one that is too large, an ambiguous path (`a_request_refused_before_routing_is_on_record`). A plug-in's predicate that fails is there too, as `failed`. The operator turns it on. |
| V16.3.4 | 2 | Unexpected errors and control failures logged | Met | A failed request to an upstream is logged with its id, the target and the cause, a target that goes down or comes back, a pattern over its budget, and a panic. Failures of a target, and patterns over their budget, come at most once a second for each, with the number left out, so that an outage does not drown the log (`one_line_a_second_counts_those_left_out`). An unexpected failure or a panic is a defect in r7 or a plug-in, and is logged each time. |
| V16.4.1 | 2 | Log injection prevented | Met | The journal is binary, with lengths. In the log, what follows a line break inside a message is indented and other control characters are written out (`a_message_cannot_pass_for_another_line`). |
| V16.4.2 | 2 | Logs protected from access and modification | Operator | V13.2.2 for the journal, and a lock that keeps a second gateway out of its directory (`a_directory_another_gateway_journals_to_is_refused`). The gateway alone writes the journal and deletes its sealed segments, by `storage.retention` (`rust/crates/r7-server/tests/retention.rs`); the tailer mounts it read-only. |
| V16.4.3 | 2 | Logs shipped to a separate system | Operator | The tailer writes the journal as JSON lines or WARC. Taking them elsewhere is the deployment's. |
| V16.5.1 | 2 | Generic error messages | Met | A refusal says what kind it is and nothing of the route, the upstream or the cause, which are in the log (`a_panic_is_a_500_that_is_on_record`). |
| V16.5.2 | 2 | Secure operation when dependencies fail | Met | Scripts `filter-circuit-breaker`, `fallback-when-down`, `upstream-refused`; `keys_that_cannot_be_had_are_503`. |
| V16.5.3 | 2 | Fail securely, never open | Met | A panic or a pattern over its budget while a request is handled answers 500, and nothing goes upstream. A panic while a response is handled answers 500 in place of what the upstream sent. A completed filter runs once the client has its answer, so its panic is logged and changes nothing. A journal that has stopped answers 503 to what it was to record (`a_stopped_journal_refuses_what_it_cannot_record`). A journal rule that fails decides nothing: the exchange is recorded as the other rules and the route's levels say, with the failure on record under `gateway.journal.rule_error`. |

## V17 WebRTC

Not applicable: No WebRTC.

<details><summary>7 requirements</summary>

| ID | L | Requirement |
|---|---|---|
| V17.1.1 | 2 | TURN reserved-address restriction |
| V17.2.1 | 2 | DTLS key management |
| V17.2.2 | 2 | DTLS cipher suites |
| V17.2.3 | 2 | SRTP authentication |
| V17.2.4 | 2 | Malformed SRTP resilience |
| V17.3.1 | 2 | Signalling flood resilience |
| V17.3.2 | 2 | Malformed signalling resilience |

</details>

---

Requirement IDs and levels are from the [OWASP Application Security Verification Standard 5.0.0](https://github.com/OWASP/ASVS/tree/v5.0.0_release) (CC BY-SA 4.0). The Requirement column paraphrases each requirement; the standard's own wording is authoritative.
