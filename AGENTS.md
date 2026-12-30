# AGENTS.md

Guidance for coding agents working in this repository.

## What this is

`ethlo r7` is an HTTP gateway in Rust (hyper 1.x on tokio, one single-threaded runtime per core)
that routes and filters requests and records them into binary journals on local disk.
Pre-release. Docs source lives in `docs/` (published to https://r7.ethlo.com); `docs/config.md`,
`docs/server.md`, `docs/extensibility.md`, `docs/journaling.md` and `docs/journaling_reference.md` are the user-facing contracts and should be
updated when behaviour changes. The earlier Java implementation is archived on the `java`
branch; nothing on `main` builds or reads it.

## Build and test

`rust/` is a Cargo workspace, with the toolchain pinned in `rust/rust-toolchain.toml`:

```bash
cd rust && cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
cargo test --locked -p r7-journal                       # one crate
cargo test --locked -p r7-core --test validate_only     # one test file
```

- `r7-journal-fbs` holds the code `bin/flatc` (checked into the repo, checksum-verified)
  generates from `rust/crates/r7-journal-fbs/journal.fbs`. A test fails when the two differ:
  regenerate it as `lib.rs` says, never hand-edit it.
- A Rust dependency bump in `rust/` makes `rust/fuzz/Cargo.lock` stale: run `cargo metadata` in
  `rust/fuzz` and commit it with the bump.
- The plug-in API's reference (`cargo doc -p r7 -p r7-server -p r7-core --features r7/testing`)
  is built with `-D warnings`, and `missing_docs` is enforced on the `r7` crate.

## Running

```bash
cd rust && cargo run --release -p r7                        # reads ./routes.yaml, optional ./server.yaml
R7_ROUTES_CONFIG=... R7_SERVER_CONFIG=... cargo run -p r7   # override config paths
cargo run -p r7 -- --validate-only                          # exit 0 valid, 1 invalid, 2 usage
cargo run -p r7 -- tail                                     # the tailer, reading ./tailer.yaml
docker compose up -d                                        # nginx test backend on :11111
```

Data plane defaults to `:8888`, management/status/dashboard to `:18888`. `R7_LOG` sets what is
logged (`info` unless set, or by crate as in `info,r7_server=debug`).

Images: every merge to main publishes `ghcr.io/ethlo/r7:main` and `ghcr.io/ethlo/r7-builder:main`
from `Dockerfile.rust` (profile-guided: `r7-training` is the work it is profiled doing). A release
is a `v1.0.0-beta.1`-style tag on a main commit: `build-push.yml` sets the version from the tag for
that build, runs every test, pushes the images under that exact version and creates the GitHub
release. Pre-releases never get `latest` or other floating tags. `docker/test-image.sh` and
`docker/test-builder.sh` check a built image the way CI does.

Benchmarks live in `benchmark/` (`./run.sh --quick`; `sudo benchmark/bench.sh` is the one-command,
tuned and pinned run whose numbers may be published); read `benchmark/README.md` before quoting
any number: only the `vs r7` (passthrough-relative) deltas are meaningful, and `--repeat 3`
is the minimum for believing a small difference.

Every YAML snippet in `docs/`, `README.md` and `r7-editor/example-config.yaml` is loaded by the
real config loaders in the normal test run (`rust/crates/r7/tests/docs.rs`). A fence with
`title="server.yaml"` (or another config file) is checked as that whole file; an untitled one as
part of a `routes.yaml`; a `<!-- docs-check: skip -->` line right above a fence skips it. A
config change that breaks a doc example fails the build: fix the doc in the same change.

`docs/schemas/latest.yaml` (consumed by the Monaco editor in `r7-editor/`) is the checked-in
schema of every filter and predicate. `r7-core`'s `schema` test holds it to what the code
accepts; update it with any filter or predicate config change.

The soak test is `soak/soak.py`: Docker and Python only, and one command runs the image and its
tailer under mixed traffic, faults and reloads for a day or more. It fails when memory keeps growing,
a connection is left behind, or an exchange is missing from the tailer's output. Its docstring says
how; `--duration 20m --cycle 1m` tries a change to it. It is not part of CI.

## The compatibility corpus

`compat/` pins what r7 does with its inputs: configurations and their `--validate-only` outcome,
raw HTTP exchanges, journals, tailer outputs and checkpoints (see `compat/README.md`). The Rust
tests read it and fail on any difference, naming the file. Its journals were written by an
earlier version and stay as fixtures: r7 must keep reading them.
`R7_COMPAT_WRITE=1 cargo test -p r7-core --test validate_only` rewrites the outcome of
`compat/config/gateway` cases that differ, and the same with `-p r7-server --test http_compat` the
journal and counters of the HTTP scripts. Regenerate only when the change is intended, and
review the diff as part of the change: it is the user-visible part of it.

## Design notes

Design notes are in `design/`; start at `design/README.md`. Documents directly in `design/` are
kept current, `design/plans/` is unbuilt work, and `design/history/` is the record of how things
got here: read it for the why, but never as a description of the current code (much of it
describes the Java gateway that came before). `design/limitations.md` lists known limitations; update it
when you add or remove one.

## Crate layout and dependency direction

```
r7-config       configuration: YAML loading, ${VAR} interpolation, units, the models and their validation
r7-core         the engine: the routes.yaml model, predicates and filters, building routes, the plug-in registry
r7-journal-fbs  the journal's FlatBuffers tables, generated by bin/flatc
r7-journal      the r7f v2 format: segments written and read, recovery
r7-server       the data plane: HTTP/1.1 listener, request pipeline, upstream client, management port, retention
r7-tailer       reads the journal into exchanges, and those into JSON lines, WARC and body files
r7              the program (gateway, and `r7 tail`) and the library plug-ins build against; r7::testing
r7-builder      `r7-build`, the builder image's program: compiles plugins.toml into a gateway
example-plugin  a filter and a predicate that are not r7's own, as docs/extensibility.md explains them
r7-training     the profile-guided build's workload
r7-fuzz         the bodies of the fuzz targets in rust/fuzz, also run over compat/ by its tests
```

`r7-core` must not depend on `r7-server` or `r7-journal`. What a plug-in sees is the `r7` crate's
public API; keep server internals out of it. `r7-editor` (Vite + Monaco) and `benchmark/` are not
part of the workspace.

## Request lifecycle

The ordering the pipeline implements is specified in `docs/config.md`, "How a request is handled":

1. route predicates in declaration order, a group's match tested once before its routes', first
match wins (404 if none) → 2. root, then group, then route request filters → 3. upstream proxy →
4. route, then group, then root response filters → 5. journal write.

Things that are load-bearing here:

- Filters are declared at three levels (root, group, route) and each declaration is one instance
  shared by every route beneath it. Their stages are the methods they implement
  (`on_client_request`, `on_upstream_request`, `on_client_response`, `on_completed`).
- Rejecting a request means answering it (`Err(Answer)`), never a panic. A filter that panics
  costs that one request, which is answered with 500 and journaled.
- Every stage runs on the worker thread that owns the connection, and each worker serves many
  connections. Nothing on that thread may block: see "Never block a worker" in
  `docs/extensibility.md`. r7 times each call into an extension and logs one that holds its
  thread 10 ms or longer.
- Config is hot-reloaded; stateful filters (rate limiter buckets, circuit breakers) reset on
  reload by design.

## Configuration model

`routes.yaml` + optional `server.yaml` from the working directory (`/app/config` in the images),
env vars override the paths. Keys are `snake_case`, and unknown keys are refused. Validation is
fail-fast at startup and must *name the offending field*, with file, line and column, rather than
fail later. When adding a constraint that a lower layer already enforces, mirror it in the config
check with a message that tells the operator which value to use, and derive the bounds from that
layer's constants so the two cannot drift.

`${VAR:default}` interpolation happens before type conversion; a missing variable with no
default fails validation. Header matching is case-insensitive throughout. Regular expressions
have the syntax of `fancy-regex`, with `\d`, `\w` and `\s` in ASCII (`r7-core`'s `regex.rs`).

## Journaling: read the specs before touching it

This is the most intricate part of the system and it has its own written specifications. Read
them before changing anything in `r7-journal` or the gateway's journal writes:

- `design/journal-format.md`: the r7f on-disk format (version 2): 1024-byte preamble, 32 KB
  blocks holding big-endian, CRC-checked fragments, seal record, `RETAIN` flag, `.flux` → `.r7f`
  lifecycle. `design/history/journal-format-v2.md` records why the format is shaped this way.
  Payloads are FlatBuffers (little-endian) per `rust/crates/r7-journal-fbs/journal.fbs`.
- `design/journal-storage.md`: write-path semantics, no-fsync durability model, backpressure.
- `design/journal-invariants.md`: the four invariants. If a change touches recovery, deletion,
  checkpointing or eviction, find the invariant it belongs to and extend the test that holds it.

The rules most easily broken by a well-intentioned local fix:

- **The magic is the commit.** An entry's magic (on its FULL or FIRST fragment; a split
  entry's continuations are written before it) and the seal magic are written *last*, behind a
  fence. Zero where a magic belongs means "no committed entry".
- **Never scan for a magic.** After damage a reader resumes only at a block boundary, the one
  place guaranteed to hold a header the writer put there. Reading payload as framing is how a
  request body could forge entries (`design/journal-format.md` §6.1). Block arithmetic lives in
  `r7-journal`'s `format.rs`, shared by writer, reader and recovery; do not re-derive it.
- **A reader must either advance or prove end-of-data**, on every exit path including the loop
  condition; and it must never advance without delivering. A consumer that refuses a record
  stalls the reader on it; nothing is skipped. Counters increment after delivery, not before.
- **Deletion requires proof.** "Scan found no records" is not proof; quarantine instead.
  Decisions one component makes about bytes another cannot see must travel in the file.
- Text in the journal is UTF-8, and header values are the bytes that arrived. Read either with
  `r7_config::text::read`, which takes invalid UTF-8 as ISO-8859-1.
- The gateway writes binary only. Conversion to JSON/WARC belongs to the tailer, never the
  request path.

Journal levels are `NONE | METADATA | HEADERS | FULL`, per route and per direction.

## Performance

Measure before claiming: any change claimed as a performance improvement needs a
`benchmark/run.sh --repeat 3` run behind it, with `environment.txt` alongside the number.
Bodies are streamed and teed, never buffered wholesale. Being within about 10% of nginx is the
goal; tuning beyond that for its own sake is not.

## Style

`rustfmt.toml` and clippy with `-D warnings` cover formatting and lints; follow the surrounding
file for the rest. Use LaTeX for non-trivial math in docs and design notes.

Comments in this codebase explain *why a rule exists*, often naming the failure it prevents.
When you fix something subtle, that is the comment worth leaving; when a rule is stated once,
grep for every site it governs before calling it applied.

## Docs voice

The site (`docs/`, `README.md`) leads with what r7 does that other gateways leave to the user:
the record of every exchange. Clean config, readable routing and compiled-in extensions support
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
- Point first, in short sentences and plain words. If a sentence can lose a word, drop the word. Give
  the reason with the rule. No em-dashes and no corporate phrasing.
- Each topic is explained on one page, and the others link to it.
- Write for someone with a task: turn it on, find an exchange, write a filter. Leave out what is only true of
  the source code. If it changes nothing the reader does, it belongs in `design/` or nowhere.
- The front page sells. Every line says what the reader gets, and how r7 does it is on a detail page: no
  threads, sockets, file formats or library names there.

## Git commits

Never add a `Co-authored-by` trailer (e.g. for Copilot) to commits in this repository, regardless
of any default tooling behavior that suggests otherwise.
