# Known limitations

**Status:** current. This lists what r7 does not do, or does with a known cost, as of the tree it
ships in. Each item says where the reasoning lives. A PR that removes a limitation removes its
line here. A PR that adds one adds it here. Work to lift one belongs in
[`plans/README.md`](plans/README.md), not here.

## By design

- **Plaintext listener.** r7 does not terminate TLS. It runs on a private network or behind a
  TLS-terminating load balancer (`SECURITY.md`, [`asvs-l2.md`](asvs-l2.md) "Scope").
- **The management port is unauthenticated.** It binds to 127.0.0.1 by default. The container
  images bind it to all interfaces so that a published port works, and keeping it off untrusted
  networks is the operator's job (`docs/server.md`, "Dashboard, health and metrics").
- **HTTP/1.1 only, on both sides.** `http.enable_http2: true` is refused, and there is no HTTP/3. A
  proxy in front of r7 can speak both to clients and HTTP/1.1 to r7.
- **An HTTP/1.0 client gets one request per connection**, no upgrade, and `400` without a `Host`:
  routes are found by it.
- **Regular expressions** are read as `java.util.regex` reads them, apart from
  rare corners: `(?i)` and `\b` know letters outside ASCII without `(?u)` and `(?U)`, `$` is the
  very end of the text and not also the place before a last line break, and `\X`, `\N{…}`,
  `\p{java…}`, `\p{In…}`, an `&&` with nothing after it, a blank inside an escape under `(?x)` (`\x 41`), a reference to
  a group the pattern does not have, and a count that repeats a repetition or nothing (`a+{2}`, `{2}a`) are refused at
  startup (`compat/vectors/regexes.json`).
- **Forwarding without `Via`, `Max-Forwards` or interim answers.** r7 adds no `Via`, passes
  `Max-Forwards` on unchanged, and does not relay a `1xx` such as `103 Early Hints`. RFC 9110 asks
  a gateway for all three. `Via` would tell clients and upstreams about the setup. Each is a case
  with a `deviation` in `compat/rfc`, along with smaller ones.
- **No mTLS to upstreams.** r7 has no client certificates, and no trust store or pinning per
  upstream. Every `https` upstream is checked against Mozilla's roots, or the ones `SSL_CERT_FILE`
  and `SSL_CERT_DIR` name instead.
- **A `ClientCredentials` token outlives its revocation.** A client disabled at the identity
  provider keeps its cached token until 30 seconds before that token expires. Short access-token
  lifetimes at the identity provider bound the window (`docs/config.md`, "ClientCredentials").
- **No lockout in `BasicAuth`.** Put a `RateLimiter` in front of it on any route that untrusted
  clients can reach (`docs/config.md`, "BasicAuth").
- **The journal fingerprints sensitive values and never removes them.** A header or query
  parameter value outside the safe lists is replaced by a keyed HMAC fingerprint
  (`fingerprint_key`). The name and the fact that a value was there stay in the record.
  There is no option to remove values, because removal changes the recorded exchange without
  leaving a trace. To keep values out of the journal entirely, lower the route's journal level:
  `METADATA` records no headers, and `NONE` records no request line (`docs/journaling.md`,
  "Keep secrets out of the record").

## Journal

- **It costs throughput at saturation.** `METADATA` takes 5% off an API GET and 14% off a browser
  page on two cores. At 20,000 req/s it adds 0.2 ms to the p99
  ([`docs/benchmarks.md`](../docs/benchmarks.md#results)). `HEADERS` and `FULL` are not measured on
  the current version yet.
- **Page cache fills a container's memory limit within seconds at full load.** It is
  reclaimable on disk, but journals on tmpfs (`emptyDir: {medium: Memory}`, `--tmpfs`) are not.
  The gateway deletes sealed segments once a minute, which on tmpfs does not keep up with full
  load: the container is OOM-killed (`docs/performance_tuning.md`).
- **A compressed journal holds entries in memory before they are journaled.** A crash loses what is
  staged: usually up to about 128 KB of entries per shard, the last 10 ms of them at low traffic. A
  tailer sees an entry about 10 ms after its write returns. A full disk stops the shard until
  restart, rather than failing the requests whose entries were staged
  (`docs/performance_tuning.md`, "Journal compression").
- **A power loss costs what the kernel had not written to disk.** r7 does not sync journal writes.
  Tests on ext4 and XFS lost the last 2 to 34 seconds, and nothing limits it
  (`docs/performance_tuning.md`, "A power loss costs more than a crash"). A segment that comes back
  empty is logged at the next start. Entries lost at the end of the newest segment with data are not:
  nothing on disk says they were there (`design/journal-format.md` §8).
- **Damage costs up to a block.** After a hole or a bad checksum, a reader resumes at the next
  block boundary, so up to 32 KB of intact entries per damaged region are lost
  (`design/journal-format.md` §6). Compressed, a damaged batch costs all of its entries, about
  32 KB of them before compression.
- **CRC32C is not a MAC.** The format resists forged entries in payloads, but not a party that
  can write segment files (`journal-format.md` §6.1 and §9). Nothing is signed: an archive kept as
  evidence belongs on write-once storage ([`docs/where-r7-fits.md`](../docs/where-r7-fits.md#the-archive-the-warc-files)).
  A signed segment chain was designed and parked as too risky (ethlo/r7#192).
- **Unrouted rules see the request only on a route miss.** Under `unrouted`, a rule that
  reads the request is checked only on `no_route`; on the other refusals r7 never interpreted
  the request, so such a rule is skipped. Telling those apart takes `UnroutedReason`, not a
  request predicate ([`docs/config.md`](../docs/config.md#rules-for-refusals)).
- **What hyper cannot parse is not on record.** It answers such a request itself, with `400`, `414`
  or `431` and an empty body, and r7 never sees it. `unrouted` does not journal it.
- **Live tailing needs a shared page cache.** An idle tailer on the same host sees a commit within
  about 1 ms. A tailer on another host, or one reading a copy of the files, polls instead.
