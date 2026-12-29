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
  networks is the operator's job (`docs/config.md`, "Management configuration").
- **No HTTP/2 in the Rust gateway.** `http.enable_http2: true` is refused.
- **Regular expressions in the Rust gateway** are read as `java.util.regex` reads them, apart from
  rare corners: `(?i)` and `\b` know letters outside ASCII without `(?u)` and `(?U)`, `$` is the
  very end of the text and not also the place before a last line break, and `\X`, `\N{…}`,
  `\p{java…}`, `\p{In…}`, an `&&` with nothing after it, a blank inside an escape under `(?x)` (`\x 41`), a reference to
  a group the pattern does not have, and a count that repeats a repetition or nothing (`a+{2}`, `{2}a`) are refused at
  startup (`compat/vectors/regexes.json`).
- **Forwarding without `Via`, `Max-Forwards` or interim answers.** r7 adds no `Via`, passes
  `Max-Forwards` on unchanged, and does not relay a `1xx` such as `103 Early Hints`. RFC 9110 asks
  a gateway for all three. `Via` would tell clients and upstreams about the setup. Each is a case
  with a `deviation` in `compat/rfc`, along with smaller ones.
- **HTTP/1.1 to upstreams.** Clients may use h2c, but the upstream hop is always HTTP/1.1.
  There is no HTTP/3, because neither Níma nor the JDK has an HTTP/3 server
  ([`upstream.md`](upstream.md)).
- **Static credentials towards upstreams.** There is no mTLS or token exchange, and no
  per-upstream trust store or pinning. The JVM trust store decides which certificates are
  trusted ([`asvs-l2.md`](asvs-l2.md), V12.3.4 and V13.2.1); the Rust gateway has Mozilla's roots,
  or the ones `SSL_CERT_FILE` and `SSL_CERT_DIR` name.
- **A `ClientCredentials` token outlives its revocation.** A client disabled at the identity
  provider keeps its cached token until 30 seconds before that token expires. Short access-token
  lifetimes at the identity provider bound the window (`docs/config.md`, "ClientCredentials").
- **No lockout in `BasicAuth`.** Put a `RateLimiter` in front of it on any route that untrusted
  clients can reach (`docs/config.md`, "Password guessing").
- **The journal fingerprints sensitive values and never removes them.** A header or query
  parameter value outside the safe lists is replaced by a keyed HMAC fingerprint
  (`fingerprint_key`). The name and the fact that a value was there stay in the record.
  There is no option to remove values, because removal changes the recorded exchange without
  leaving a trace. To keep values out of the journal entirely, lower the route's journal level:
  `METADATA` records no headers, and `NONE` records no request line (`docs/config.md`,
  "Journal Redaction").

## Journal

- **It costs throughput at saturation.** On one laptop measurement (two shards, `HEADERS` both
  ways), the gateway did 157k req/s without the journal, 77k with zstd and 88k uncompressed.
  Below saturation the cost is in the tail: request p99.9 of about 18 to 24 ms against 7 ms
  with the journal off ([`history/journal-write-contention.md`](history/journal-write-contention.md),
  "The lock on Níma").
- **Page cache fills a container's memory limit within seconds at full load.** It is
  reclaimable on disk, but journals on tmpfs (`emptyDir: {medium: Memory}`, `--tmpfs`) are not.
  The reaper, and the Rust gateway for itself, delete sealed segments once a minute, which on
  tmpfs does not keep up with full load: the container is OOM-killed. `pre_fault` loses 30 to 40% of
  throughput under a memory limit, which is why it is off by default
  (`docs/performance_tuning.md`).
- **Fault-ahead needs Linux 5.14 or later.** Elsewhere the writer takes its page faults while
  holding the shard's monitor, as before fault-ahead.
- **A compressed journal holds entries in memory before they are journaled.** Entries are
  staged and placed a batch at a time, so a crash loses what is staged: at most 64 KB of plain
  entries per shard, the last 10 ms of them at low traffic. A tailer sees an entry about 10 ms
  after its write returns: the flush interval plus the time to place its batch. A full disk stops the shard until restart rather than failing the
  requests whose entries were staged (`design/journal-storage.md` §4.0 and §8).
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
- **Live tailing needs a shared page cache.** A tailer on another host, or reading a copy of
  the files, falls back to polling. An idle tailer wakes within about 1 ms of a commit, because
  that is where its park is capped ([`history/live-tailing.md`](history/live-tailing.md)).

## On Níma

- **The poller mode is an undocumented JDK setting.** `R7Helidon.main` sets the internal
  `jdk.pollerMode` (platform-thread pollers by default, `R7_POLLER_MODE` to choose), which a
  future JDK may change or drop. An embedder that does not start through `R7Helidon.main` must
  set it itself. On the JDK's default pollers, new connections wait seconds at saturation
  ([`docs/performance_tuning.md`](../docs/performance_tuning.md#latency-at-saturation-the-jdks-io-pollers)).
- **Static files contend on a global lock.** Every file served opens a `FileChannel`, which
  registers with the JDK's `Cleaner` under one lock. At saturation the worst case measured was
  255 ms with per-carrier pollers (`jdk.pollerMode=3`) and 4 s with the JDK's
  default; platform-thread pollers, now the default, are not measured on it yet.
- **HTTP/1.0 is refused.** Helidon's HTTP/1 parser serves HTTP/1.1 only and answers an
  HTTP/1.0 request with `505 HTTP Version Not Supported`. A client that speaks only HTTP/1.0,
  such as ApacheBench (`ab`), gets that answer.
- **Chunk extensions in a request body are refused.** Helidon's chunk decoder reads the size
  line as a bare hex number, so `5;name=value` fails it, and r7 answers `400` as for any chunked
  body it cannot decode. RFC 9112 asks a recipient to ignore extensions it does not know. Clients
  rarely send them. The servlet host accepts them.

## Experimental: `r7-servlet`

- The servlet host is not a supported deployment. Its listener counters read 0, because a
  servlet container's connections are its own.
