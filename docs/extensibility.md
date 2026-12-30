# Custom Filters and Predicates

A predicate or filter of your own is a Rust crate: a settings struct and the methods of the stages
it works in. The builder image compiles it into a gateway of your own, without a Rust toolchain
on your machine, and its name works in `routes.yaml` like a built-in one, with the same
validation at startup. A program in Rust loads no code at run time, so nothing is dropped on a
classpath or loaded from a directory: what runs is what was compiled.

## How a request runs

The gateway runs one worker thread per core, and a connection stays on the worker that accepted
it: each of its requests runs there start to finish, the upstream call included. Every stage is
a method of the filter, and each stage hands it only what may change at that point, so no filter
can change the request as the client sent it, and the journal's record of it is what arrived.
Bodies are streamed through and are not changed by filters. When each stage runs, and in which
order root, group and route filters run in it, is in
[Execution Semantics](config.md#3-execution-semantics).

## Writing a plug-in

Start in an empty folder: the builder image writes a plug-in crate with a filter and its tests,
`plugins.toml`, a Dockerfile, a route to try it on, and an `AGENTS.md` with the rules below for you
and your coding agent.

```bash
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/plugins" ghcr.io/ethlo/r7-builder:1.0.0-beta.5 r7-build new tenant-gate
docker build --target test --output type=cacheonly .    # its tests
docker build -t my-r7 .          # the image
```

Every type and method is in the [reference of the `r7` crate](https://r7.ethlo.com/rust/api/r7/),
built from the source on each change. A filter implements `Filter`, and of its stages those it works in:

| Stage | Method | Can change |
| --- | --- | --- |
| Client request | `async fn on_client_request(&self, &mut ClientRequest)` | nothing on the request; it can answer the client itself (`Err(Answer)`), cap the body size, or say who the client is |
| Upstream request | `async fn on_upstream_request(&self, &mut UpstreamRequest)` | path, query, headers and cookies of the request r7 sends; or answer the client itself |
| Client response | `fn on_client_response(&self, &mut ClientResponse)` | the status and headers the client gets |
| Completed | `fn on_completed(&self, &Completed)` | nothing |

```rust title="src/lib.rs"
use r7::{Answer, ClientRequest, Filter, Gateway};
use serde::Deserialize;

/// What the builder calls: everything this crate adds
pub fn register(gateway: &mut Gateway) {
    gateway.filter::<BlockToken>();
}

pub struct BlockToken(BlockTokenConfig);

#[derive(Deserialize)]
pub struct BlockTokenConfig {
    token_header: String,
    blocked_token: String,
}

impl Filter for BlockToken {
    const NAME: &'static str = "BlockToken";
    type Config = BlockTokenConfig;

    fn new(config: BlockTokenConfig) -> Result<Self, String> {
        if config.blocked_token.is_empty() {
            return Err("blocked_token must not be empty".to_owned());
        }
        Ok(Self(config))
    }

    async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
        match exchange.request().header(&self.0.token_header) {
            Some(token) if token == self.0.blocked_token => Err(Answer::text(403, "Access Denied")),
            _ => Ok(()),
        }
    }
}
```

The settings are a struct that derives `Deserialize`. A missing setting that is not an `Option`,
one the struct does not have, and an `Err` from `new` refuse the configuration with the line in
the file. Declare the crate's dependency on r7 as `r7 = { git = "https://github.com/ethlo/r7" }`;
the builder uses its own version of r7 for it, whatever the branch or tag.

`register` only names what the crate adds. It runs at every start of the program, `r7 tail` and
`--validate-only` included, so anything that needs a setting or a file belongs in `new`.

`exchange.request().path()` is decoded, without the query, and has passed the
[ambiguous path](config.md#ambiguous-paths) check: a request with a `..` segment, `//`, `%2e%2e` or an
encoded slash is refused with 400 before any route or filter sees it. In `on_upstream_request`,
`exchange.path()` is the path r7 will send, percent-encoded, with the changes of the filters before
it, such as `StripPathPrefix`. That stage runs on a route without `targets` too, so a filter that
answers from it serves the rewritten path. An `Answer` to `HEAD` carries the body it would give
`GET`: r7 sends its `Content-Length` and no body.

A condition implements `Predicate`, or `ResponsePredicate` for the journal's `on_response` rules,
and is registered with `gateway.predicate::<HasHeader>()` or `gateway.response_predicate::<…>()`.
A filter that sets a header the upstream trusts, such as the tenant or the user it found, first
calls `exchange.remove_header_in_every_spelling("X-Tenant")`: many backends read `X_Tenant` as
`X-Tenant`, so removing one spelling lets a client send the other. Values go from one stage or filter to the next in `exchange.attachments()`, by their type. A filter
declares where it may be used in `LEVELS` and reports its health in `status()`.

A filter that panics costs that one
request, which is answered with 500 and journaled. A predicate that panics while a route is sought
does the same, under the `unrouted` section with the reason `failed`; in a journal rule it only
keeps that rule from firing.

## Never block a worker

The gateway runs one worker thread per core, and each serves many connections at once. Every stage
and every predicate runs on that thread, so a call that blocks stalls every connection on it, not
only its own request.

These block: `std::fs` and `std::net`, `std::thread::sleep`, a synchronous HTTP or database
client (`reqwest::blocking`, `postgres`), a `std::sync::Mutex` held across slow work, and work
that keeps a core busy, such as hashing a password. Waiting at an `.await` does not block: the
worker serves other connections until the answer is there.

- `await` an async client, and `tokio::fs` for files;
- put what has no async form, and long computations, in `tokio::task::spawn_blocking` and `await` it.

`r7` does not re-export tokio: add `tokio = { version = "1", features = ["rt"] }` (and `"fs"` for
`tokio::fs`) to the crate's dependencies, and the builder compiles it against the gateway's own.

```rust
let matches = tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
    .await
    .unwrap_or(false);
```

r7 times each call into an extension, each `poll` of an `async` stage on its own. A call that
holds its thread 10 ms or longer is logged with the extension's name and stage:

```text
2026-12-28T06:40:00.123Z  WARN r7_server::held: BlockToken held thread r7-worker-2 for 48 ms in on_client_request: work that blocks belongs in tokio::task::spawn_blocking
```

After that, the same extension and stage gets at most one line a minute, counting the calls since
and the longest. A call that has held its thread for a second and still does is reported while it
lasts, and again when it ends. Each such call is counted in `r7_extension_blocked_total`, by
`extension` and `stage`. r7's own filters are not timed.

The dashboard lists the names of an extension's settings and never their values, since only its
author knows which are secrets. `summary()` is the line to show there instead.

Log with `r7::tracing::warn!("…")`. `R7_LOG` sets what is logged: `info` unless set, or by crate as
in `info,block_token=debug`.

## Testing a plug-in

`r7::testing` runs the gateway in the test's process, with your filters registered and a
`routes.yaml` given as text, and sends it requests over HTTP. A test sees what a client gets,
through the same checks, filter order and journal as production. Add it under
`[dev-dependencies]`:

```toml title="Cargo.toml"
[dev-dependencies]
r7 = { git = "https://github.com/ethlo/r7", features = ["testing"] }
```

```rust title="tests/block_token.rs"
use r7::testing::TestGateway;

#[test]
fn the_blocked_token_is_refused() {
    let routes = format!(
        "routes:\n  - id: api\n    match:\n      - PathPrefix:\n          prefix: /\n    filters:\n      - BlockToken:\n          token_header: X-Key\n          blocked_token: stolen\n    upstream:\n      targets:\n        - url: {}\n",
        TestGateway::upstream()
    );
    let gateway = TestGateway::new().filter::<my_plugin::BlockToken>().start(&routes).expect("routes.yaml");
    let request = r7::http::Request::get("/").header("Host", "app.example.com").header("X-Key", "stolen").body(Vec::new()).unwrap();
    assert_eq!(gateway.request(request).status(), 403);
}
```

`start` returns what `--validate-only` would print when the routes are refused, so a test can
check an `Err` from `new` with its line. `TestGateway::upstream()` answers with the request head it
got, which shows what `on_upstream_request` changed, and `journal()` stops the gateway and returns
its record as the tailer's JSON lines. A test binary registers one set of filters and predicates,
as the gateway does. Run the tests against the r7 the builder compiles with a `test` stage, as the
example's Dockerfile has it: `docker build --target test --output type=cacheonly .` runs `r7-build test`, which tests each
plug-in that `plugins.toml` lists by `path`. Each joins r7's workspace for its run, so a plug-in
there is one crate, without a `[workspace]` of its own.

## Building the image

List the crates in `plugins.toml`, each as Cargo's `[dependencies]` names one:

```toml title="plugins.toml"
block-token = { path = "block-token" }
geo = { git = "https://github.com/you/r7-geo", tag = "1.2.0" }
```

Beside it, a Dockerfile that builds them into r7 and puts the result in the published
image:

```dockerfile title="Dockerfile"
FROM ghcr.io/ethlo/r7-builder:1.0.0-beta.5 AS build
COPY . /plugins
RUN r7-build

FROM ghcr.io/ethlo/r7:1.0.0-beta.5
COPY --from=build /out/r7 /app/r7
```

`docker build -t my-r7 .` makes an image that runs as the published one does, `tail` included, with the names
`BlockToken` and whatever `geo` registers known to `routes.yaml`. Check a `routes.yaml` with it as with the published
image; without a `server.yaml`, r7 needs [`R7_FINGERPRINT_KEY`](config.md#journal-redaction-storagejournal_security)
for that too:

```bash
docker run --rm -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY my-r7 --validate-only
```

An error names the file and line, also for a setting your plug-in's `new` refused. Use one version for both images. A
complete example is in
[`rust/crates/example-plugin`](https://github.com/ethlo/r7/tree/main/rust/crates/example-plugin).
