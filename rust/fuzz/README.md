# Fuzz targets

libFuzzer targets for the Rust gateway, run with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
on nightly. The bodies live in `crates/r7-fuzz`, whose tests run each one over its seeds on
stable, so a target that stops building or breaks on a seed fails the normal Rust build.

| Target       | Input                                                                                          |
|--------------|------------------------------------------------------------------------------------------------|
| `config`     | `routes.yaml` or `server.yaml` (first byte picks), through the whole build                     |
| `request`    | raw bytes on a connection to a gateway serving `compat/http`'s routes                          |
| `exchange`   | raw bytes from a client, and raw bytes an upstream answers with                                |
| `management` | raw bytes on a connection to the gateway, then raw bytes on one to its management port         |
| `jwt`        | JWKS documents, signed tokens with a fuzzed header and payload, or raw `Authorization`         |
| `paths`      | request targets: decoding, the ambiguous-path guard, query strings                             |
| `regex`      | a pattern as the config takes it, and a text to match                                          |
| `values`     | the parser of a single value (first byte picks): units, addresses, cookies, dates, checkpoints |
| `journal`    | a segment, sealed or active, or the entries of one, through the tailer to lines or files       |

```sh
cd rust/fuzz
cargo run --manifest-path ../Cargo.toml -p r7-fuzz --bin r7-fuzz-seeds -- corpus
cargo +nightly fuzz run -O request -- -max_total_time=300
```

The `request` target aborts on a panic in any gateway thread (Tokio would otherwise catch it and
only drop the connection), on an answer that is not HTTP/1, and on a connection the gateway keeps
open after the client has sent everything and shut its side.

`exchange` reads both sides with an HTTP/1.1 parser of its own that is stricter than r7's. The upstream
must be sent well-formed requests only, without hop-by-hop fields, forwarding claims of the client's or a path
that leaves the target's. Every request must get one well-formed answer, and the journal must say what
both sides saw. After each input another client asks for something else, and must get its own answer.
Run it with `ASAN_OPTIONS=detect_leaks=0`: memory its threads hold is not a leak.

`management` checks that a name that is not the port's is refused, that every answer has the security
headers, and that the status is JSON and the metrics are Prometheus text whatever the traffic was.

`-dict=http.dict` helps the three that speak HTTP.

The Fuzz workflow runs every target for a minute on pull requests that touch `rust/` and for a
quarter of an hour each night, and for up to five hours when started by hand; a failing input is kept as a
workflow artifact.
