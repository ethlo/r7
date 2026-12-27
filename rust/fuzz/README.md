# Fuzz targets

libFuzzer targets for the Rust gateway, run with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
on nightly. The bodies live in `crates/r7-fuzz`, whose tests run each one over its seeds on
stable, so a target that stops building or breaks on a seed fails the normal Rust build.

| Target    | Input                                                                                   |
|-----------|-----------------------------------------------------------------------------------------|
| `config`  | `routes.yaml` or `server.yaml` (first byte picks), through the whole build              |
| `request` | raw bytes on a connection to a gateway serving `compat/http`'s routes                   |
| `jwt`     | JWKS documents, signed tokens with a fuzzed header and payload, or raw `Authorization`   |
| `paths`   | request targets: decoding, the ambiguous-path guard, query strings                      |
| `journal` | a segment, sealed or active, or the entries of one, through the tailer to lines or files |

```sh
cd rust/fuzz
cargo run --manifest-path ../Cargo.toml -p r7-fuzz --bin r7-fuzz-seeds -- corpus
cargo +nightly fuzz run -O request -- -max_total_time=300
```

The `request` target aborts on a panic in any gateway thread (Tokio would otherwise catch it and
only drop the connection), on an answer that is not HTTP/1, and on a connection the gateway keeps
open after the client has sent everything and shut its side.

The Fuzz workflow runs every target for a minute on pull requests that touch `rust/` and for a
quarter of an hour each night; a failing input is kept as a workflow artifact.
