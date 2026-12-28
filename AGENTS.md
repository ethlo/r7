# AGENTS.md

Guidance for coding agents working in this repository.

## What this is

`ethlo r7` is a JVM HTTP gateway (built with JDK 27; the gateway host r7-helidon targets Java 27, the other modules Java 25; Helidon Níma, a virtual thread per connection) that routes and filters requests and
audits them into memory-mapped binary journals. Pre-release. Docs source lives in `docs/`
(published to https://r7.ethlo.com); `docs/config.md`, `docs/extensibility.md` and
`docs/journaling.md` are the user-facing contracts and should be updated when behaviour changes.

## Build and test

```bash
./mvnw clean install                      # full build (flatc runs in generate-sources)
./mvnw -q -DskipTests install              # what the benchmark suite expects first
./mvnw test -pl r7-journal-mmap            # one module
./mvnw test -pl r7-core -Dtest=RedactingHeadersTest             # one test class
./mvnw test -pl r7-journal-mmap -Dtest=JournalIntegrityTest#recoveryReportsOnlyTheContentItCouldNotRead
./mvnw package -DskipTests -pl r7-helidon,r7-tailer,r7-reaper -am   # what CI builds for images
```

- `r7-journal-mmap` runs `bin/flatc` (checked into the repo) over
  `rust/crates/r7-journal-fbs/journal.fbs` at `generate-sources`. Editing the `.fbs` regenerates the
  Java tables under `target/generated-sources/flatbuffers` — never hand-edit those.
- Filters and predicates are registered by `@AutoService`, which needs annotation processing
  enabled (configured in `r7-core/pom.xml`). A new factory that does not show up in YAML is
  almost always a missing `@AutoService` or a build that skipped processing.
- `r7-core` surefire runs with `workingDirectory = src/test/resources`; relative paths in those
  tests resolve there.
- `*BenchmarkTest` classes are opt-in (`-Dr7.bench=true`) and do not run in a normal build. A
  test that only prints a number belongs there or in `benchmark/`, not in the default test
  phase. `RequestPathCostTest` does run: it gates allocation per request against a budget.

## Running

```bash
java -jar r7-helidon/target/r7-helidon-1.0-SNAPSHOT.jar          # reads ./routes.yaml, optional ./server.yaml (needs target/lib/)
R7_ROUTES_CONFIG=... R7_SERVER_CONFIG=... java -jar ...          # override config paths
java -jar ... --validate-only                                    # load + validate config, start nothing: exit 0 valid, 1 invalid, 2 usage
docker compose up -d                                             # nginx test backend on :11111
./build.sh          # debug build of the gateway image from Dockerfile.jvm, as CI does (r7-gateway)
```

Recommended JVM flags (used by benchmarks):
`-XX:+UseZGC --enable-native-access=ALL-UNNAMED --sun-misc-unsafe-memory-access=allow`. The
container images pass the access flags and leave the collector to the JVM; the gateway image also
starts from an AOT cache that Dockerfile.jvm trains while building (`-Dr7.aot.training=true`
against `docker/aot-training/routes.yaml`; see `docs/performance_tuning.md`).

The gateway jar is a plain jar with its dependencies in `target/lib/` (Class-Path manifest), not
a fat jar: the AOT cache cannot hold classes from nested jars.

Data plane defaults to `:8888`, management/status/dashboard to `:18888`.

Images: every merge to main publishes `ghcr.io/ethlo/r7-{gateway,tailer,reaper}:main`, and
`ghcr.io/ethlo/r7:main` with `r7-builder:main` from `rust/` (`Dockerfile.rust`). A release
is a `v1.0.0-beta.1`-style tag on a main commit: `build-push.yml` sets the version from the tag for
that build (the pom stays `1.0-SNAPSHOT`), runs every test (as every main build does), pushes the images under that exact
version and creates the GitHub release. Pre-releases never get `latest` or other floating tags.

Integration tests in `r7-helidon` pick their target via `-Dr7.test.mode=in-process` (default)
or `jvm-docker`; the Docker mode needs a locally built `r7-gateway` image. There is no native
image, by decision: see `design/native-image.md`.

Benchmarks live in `benchmark/` (`./run.sh --quick`; `sudo benchmark/bench.sh` is the one-command,
tuned and pinned run whose numbers may be published); read `benchmark/README.md` before quoting
any number — only the `vs r7` (passthrough-relative) deltas are meaningful, and `--repeat 3`
is the minimum for believing a small difference.

Every YAML snippet in `docs/` and `README.md` is loaded by the real config loader in the normal
test run (`DocsConfigSnippetsTest` in `r7-server-blocking`, `r7-tailer` and the reaper; the
extractor is `r7-config`'s `DocSnippets`), and again by the Rust loaders (`rust/crates/r7/tests/docs.rs`,
which stays when the Java modules go). A fence with `title="server.yaml"` (or another config
file) is checked as that whole file; an untitled one as part of a `routes.yaml`; a
`<!-- docs-check: skip -->` line right above a fence skips it. A config change that breaks a doc
example fails the build: fix the doc in the same change.

`docs/schemas/latest.yaml` (consumed by the Monaco editor in `r7-editor/`) is generated by
running `com.ethlo.r7.schema.JsonSchemaGenerator` from the repo root; it writes that path
directly. Regenerate it after adding or changing any filter/predicate config record.

## Design notes

Design notes are in `design/`; start at `design/README.md`. Documents directly in `design/` are
kept current, `design/plans/` is unbuilt work, and `design/history/` is the record of how things
got here: read it for the why, but never as a description of the current code.
`design/limitations.md` lists known limitations; update it when you add or remove one.

## Rust port

`rust/` is a Cargo workspace (toolchain pinned in `rust/rust-toolchain.toml`) for the Rust port,
which must read the same config and write the same data as the Java modules. The contract is the
golden files in `compat/` (see `compat/README.md`): the Java tests write them with
`-Dr7.compat.write=true`, and the Rust tests read them. `R7_COMPAT_WRITE=1 cargo test -p r7-core --test validate_only`
writes the Rust gateway's `--validate-only` outcome into `compat/config/gateway` cases that differ. Change Java behaviour first, regenerate
`compat/`, then make the Rust side match. The Java modules stay.
One thing is Rust's alone: the gateway deletes its own journal segments (`storage.retention`), so there is no Rust
reaper. The crate `r7` is the one program: the gateway, and the tailer as `r7 tail`.

```bash
cd rust && cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
```

## Module layout and dependency direction

```
r7-api          contracts only: GatewayExchange/Request/Response, Headers, the filter interfaces
r7-utils        allocation-conscious containers (PackedGatewayHeaders, FastGatewayHeaders, …)
r7-config       config plumbing shared by gateway and sidecars: YAML loading, ${VAR} interpolation, validation
r7-core         the engine: YAML config model, route registry, built-in filters/predicates, SPI
r7-journal-api  Journal, JournalExchange, JournalLevel, integrity listeners
r7-journal-mmap the r7f format: writer, decoder, recovery, reassembler, R7Tailer
r7-server       server-neutral runtime: ServerConfig, request guards, management metrics and DTOs
r7-upstream     the blocking HTTP/1.1 upstream client every server shares: HttpUpstream, UpstreamRelay, Tunnel
r7-server-blocking thread-per-request base: BlockingServerExchange, BlockingGateway
r7-helidon      the gateway: R7Helidon on Helidon Níma, an adapter over r7-server-blocking
r7-servlet      EXPERIMENTAL r7 as a servlet in a Servlet 6.1 container: R7GatewayServlet
r7-tailer-api   what every tailer shares: TailerRunner (config, read loop, shutdown), TailerConfig
r7-tailer-files local file output for tailers: SealedFileWriter, RollingFilesConfig (design/tailers.md)
r7-tailer-json  the JSON Lines output: JsonLinesWriter, RollingFileOutputStream
r7-tailer-warc  the WARC output: WarcExchangeWriter, WarcFileWriter, CdxjIndex (design/warc.md)
r7-tailer       sidecar app: one reader, WARC and JSON outputs (design/tailers.md)
r7-reaper       sidecar app that deletes sealed segments once tailers are done with them
```

`api` is the contract and `core` the engine; keep the separation strict — `r7-api` must not
depend on the engine, and nothing in the request path should reach into `r7-helidon` types.
`r7-server` sits between the engine and a server implementation: code that any HTTP server would
share goes there, and code that names a Helidon type stays in `r7-helidon`. `r7-core`
must not depend on `r7-server` or on `r7-journal-mmap` (see `design/history/server-spi.md`).
`r7-editor` (Vite + Monaco) and `benchmark/` are not Maven modules.

## Request lifecycle

`GatewayPipeline.handle` (r7-server) is the hot path, and the ordering it implements is specified in
`docs/config.md` §3:

1. route predicates in declaration order, a group's match tested once before its routes', first
match wins (404 if none) → 2. root, then group, then route request filters → 3. upstream proxy →
4. route, then group, then root response filters → 5. async journal dispatch.

Things that are load-bearing here:

- Filters are declared at three levels (root, group, route; `DefaultGatewayRoute` holds them as
  one ordered chain) and each declaration is one instance shared by every route beneath it.
  They are **phase-aware** by which interface they
  implement (`ClientRequestGatewayFilter`, `UpstreamRequestGatewayFilter`,
  `ClientResponseGatewayFilter`, `CompletedGatewayFilter`). Response-phase filters are
  registered during the request phase and executed on the way out, onion-style.
- Rejecting a request means `exchange.shortCircuit(...)`, never an exception. A thrown exception
  is a runtime failure: the pipeline **fails closed**, skips remaining filters and returns 500.
- Every server runs each request on a thread of its own (a virtual thread on Níma), upstream
  call included, so a filter may block. There is no dispatch to a worker pool; a server with an
  event loop would have to bring that back.
- `exchange.attributes()` is for telemetry/journaling only; functional state between filters goes
  through typed `StateKey` attachments.
- Config is hot-reloadable (`HotReloadService`); stateful filters (rate limiter buckets, circuit
  breakers) reset on reload by design.

## Configuration model

`routes.yaml` + optional `server.yaml` from the working directory (`/app/config` in the images), Jackson 3 (`tools.jackson`) YAML with
`SNAKE_CASE` naming and `FAIL_ON_UNKNOWN_PROPERTIES`. Config records are Java records
implementing `ValidatableConfig`; defaults are expressed as overridden accessors returning
`Optional.ofNullable(field).orElse(default)` (see `ServerConfig`), and `validate(...)` builds
nested error paths via `result.nested("...")`.

Validation is fail-fast at startup and is expected to *name the offending field* rather than let
a constructor throw a stack trace later — `ServerConfig.StorageConfig` is the worked example
(shard count must be a power of two, shard size bounded by `R7fJournalProvider` constants).
When adding a constraint that a lower layer already enforces, mirror it here with a message that
tells the operator which value to use, and derive the bounds from that layer's constants so the
two cannot drift.

`${VAR:default}` interpolation happens before type conversion (`EnvInterpolator`); a missing
variable with no default fails validation. Header matching is case-insensitive throughout.

## Journaling — read the specs before touching it

This is the most intricate part of the system and it has its own written specifications. Read
them before changing anything in `r7-journal-mmap` or `ShardedJournalWriter`/`StatefulJournal`:

- `design/journal-format.md` — the r7f on-disk format (version 2): 1024-byte preamble, 32 KB
  blocks holding big-endian, CRC-checked fragments, seal record, `RETAIN` flag, `.flux` → `.r7f`
  lifecycle. `design/history/journal-format-v2.md` records why the format is shaped this way. Payloads are FlatBuffers
  (little-endian) per `rust/crates/r7-journal-fbs/journal.fbs`.
- `design/journal-storage.md` — write-path semantics, no-fsync durability model, backpressure,
  and `ExchangeReassembler`/`ReassemblyOptions` tuning and consumer-callback contract.
- `design/journal-invariants.md` — the four invariants and the test names that enforce each. If
  a change touches recovery, deletion, checkpointing or eviction, find the invariant it belongs
  to and the named test, and extend that test.
- `design/history/journal-write-contention.md` — findings: page faults and writeback inside
  `writeEntry`'s monitor, why they hurt thread-per-connection servers most, and what
  `pre_fault` and `shard_count` cost in a memory-limited container, and what the monitor costs
  on virtual threads (JFR cannot see that contention on JDK 25). Read before changing those
  defaults or the write path's locking.

The rules most easily broken by a well-intentioned local fix:

- **The magic is the commit.** An entry's magic (on its FULL or FIRST fragment; a split
  entry's continuations are written before it) and the seal magic are written *last*, behind a
  store-store fence. Zero where a magic belongs means "no committed entry".
- **Never scan for a magic.** After damage a reader resumes only at a block boundary, the one
  place guaranteed to hold a header the writer put there. Reading payload as framing is how a
  request body could forge entries (`design/journal-format.md` §6.1). Block arithmetic lives in `R7fFraming`
  and fragment parsing in `FragmentReader`, shared by writer, decoder and recovery; do not
  re-derive either.
- **A reader must either advance or prove end-of-data**, on every exit path including the loop
  condition; and it must never advance without delivering. A consumer that throws is *refusing*
  the record — rewind and stall, do not skip. Counters increment after the callback, not before.
- **Deletion requires proof.** "Scan found no records" is not proof; quarantine instead.
  Decisions one component makes about bytes another cannot see must travel in the file.
- **Observer callbacks are not part of the work** — a throw from an integrity listener must not
  be mistakable for a damaged segment.
- Journal text (header names/values, attributes, start lines) is **ISO-8859-1**. Values set
  programmatically are validated at the point of mutation and rejected with
  `InvalidTextValueException`; do not move that check into the journal writer.
- The gateway writes binary only. Conversion to JSON/WARC belongs to the sidecar tailers,
  never the request path.

Journal levels are `NONE | METADATA | HEADERS | FULL`, per route and per direction.

## Performance constraints

Targets: 100k+ req/s, p99 under 1ms, 8KB buffers (L1/L2 friendly). Concretely this means:

- No allocation in the hot path; no object-graph construction during ingestion. Prefer the
  existing packed/array-backed containers in `r7-utils` over `Map`/`List`.
- Off-heap primary: `MappedByteBuffer` for journal segments, `DirectByteBuffer` for
  socket-to-journal transfers. Bodies are streamed and teed, never buffered wholesale.
- Journals are sharded by `requestId` hash (power-of-two shard count) to avoid lock contention.
- Any change claimed as a performance improvement needs a `benchmark/run.sh --repeat 3` run
  behind it, with `environment.txt` alongside the number.

## Style

Allman braces, `final` on parameters and locals, records for config and DTOs, explicit `this.`
in config accessors — follow the surrounding file, and `.editorconfig` covers the rest. Use
LaTeX for non-trivial math in docs and design notes.

Comments in this codebase explain *why a rule exists*, often naming the failure it prevents.
When you fix something subtle, that is the comment worth leaving; when a rule is stated once,
grep for every site it governs before calling it applied.

## Docs voice

The site (`docs/`, `README.md`) leads with what r7 does that other gateways leave to the user:
the record of every exchange. Clean config, readable routing and plain-Java extensions support
that claim. Keep the copy confident and exact:

- Say what r7 does, in the present tense: "r7 records", not "r7 can record", "is designed to"
  or "may help". No "a good fit if".
- Every claim carries its proof in the same section: a config snippet, a real error message, a
  record, or a link to the page that specifies it.
- Narrow a claim rather than soften it: "no network call while the client waits" over "never
  in the way". If a qualifier is needed, the claim is too broad.
- Limits are stated once, in "Use something else when" on the home page and in
  `design/limitations.md`, not repeated in feature sections.
- Numbers only from `benchmark/bench.sh` on the controlled machine, with `environment.txt`
  linked; throughput and the tail are claimed together.
- Open a section with the reader's problem, then what r7 does about it.

## Git commits

Never add a `Co-authored-by` trailer (e.g. for Copilot) to commits in this repository, regardless
of any default tooling behavior that suggests otherwise.
