# Custom filters and predicates

A filter or predicate of your own is a Rust crate: a struct for the settings, and a method for each
stage it works in. The builder image compiles it into a gateway of your own, so you don't need a Rust
toolchain on your machine. After that it works like a built-in one: you use its name in `routes.yaml`,
and its settings are checked at startup.

Nothing is loaded at run time. What runs is what was compiled.

## How a request runs

Each stage of a request is a method on the filter, and the method only gets what may change at that
point. No filter can change the request as the client sent it, so the journal has what actually
arrived. Bodies are streamed through, and filters don't change them.

There is one worker thread per core. A connection stays on the worker that accepted it, and its
requests run there start to finish, the upstream call included. That is why a filter
[must never block](#never-block-a-worker).

When each stage runs, and in which order the root's, the group's and the route's filters run, is in
[Execution Semantics](config.md#3-execution-semantics).

## Writing a plug-in

Start in an empty folder. The builder image writes a crate with a filter and its tests,
`plugins.toml`, a Dockerfile, a route to try it on, and an `AGENTS.md` with the rules below for you and
your coding agent:

```bash
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/plugins" ghcr.io/ethlo/r7-builder:1.0.0-beta.5 r7-build new tenant-gate
docker build --target test --output type=cacheonly .    # its tests
docker build -t my-r7 .          # the image
```

Every type and method is in the [reference of the `r7` crate](https://r7.ethlo.com/rust/api/r7/). A
filter implements `Filter`, and only the stages it needs:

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

The settings are a struct that derives `Deserialize`. r7 refuses the configuration, with the line in
the file, when:

- a setting is missing and is not an `Option`
- a setting is there that the struct doesn't have
- `new` returns an `Err`

Declare the dependency as `r7 = { git = "https://github.com/ethlo/r7" }`. The builder replaces it with
its own version of r7, whatever branch or tag you name.

`register` only names what the crate adds. It runs every time the program starts, also for `r7 tail`
and `--validate-only`. Anything that needs a setting or a file belongs in `new`.

### Paths

`exchange.request().path()` is decoded and has no query. It has passed the
[ambiguous path](config.md#ambiguous-paths) check: r7 answers 400 to a `..` segment, `//`, `%2e%2e` or
an encoded slash before any route or filter sees the request.

In `on_upstream_request`, `exchange.path()` is the path r7 will send. It is percent-encoded and has the
changes of the filters before it, such as `StripPathPrefix`. The stage runs on a route without
`targets` too, so a filter that answers from it can serve the rewritten path.

### Answers

An `Answer` to a `HEAD` request carries the body it would give a `GET`. r7 sends its `Content-Length`
and no body.

### Headers the upstream trusts

Does your filter set a header that the upstream trusts, such as the tenant or the user? Then call
`exchange.remove_header_in_every_spelling("X-Tenant")` first. Many backends read `X_Tenant` as
`X-Tenant`, so if you only remove one spelling, a client can send the other.

### Predicates, attachments, levels and status

- A condition implements `Predicate`, and is registered with `gateway.predicate::<HasHeader>()`. For the
  journal's `on_response` rules it is `ResponsePredicate` and `gateway.response_predicate::<…>()`.
- `exchange.attachments()` carries values from one stage or filter to the next, by their type.
- `LEVELS` declares where a filter may be used, and `status()` reports its health.

### When it panics

A filter that panics costs that one request, which is answered with 500 and journaled. A predicate that
panics while r7 looks for a route does the same, and is journaled under `unrouted` with the reason
`failed`. In a journal rule, a panic only stops that rule.

## Never block a worker

Every stage and every predicate runs on the worker thread, and each worker serves many connections. A
call that blocks stalls all of them, not only its own request.

These block:

- `std::fs`, `std::net` and `std::thread::sleep`
- a synchronous HTTP or database client (`reqwest::blocking`, `postgres`)
- a `std::sync::Mutex` that is held across slow work
- anything that keeps a core busy, such as hashing a password

Waiting at an `.await` does not block, because the worker serves other connections in the meantime.
So:

- `await` an async client, and use `tokio::fs` for files
- put everything else that is slow in `tokio::task::spawn_blocking`, and `await` that

`r7` does not re-export tokio: add `tokio = { version = "1", features = ["rt"] }` (and `"fs"` for
`tokio::fs`) to the crate's dependencies, and the builder compiles it against the gateway's own.

```rust
let matches = tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
    .await
    .unwrap_or(false);
```

r7 times each call into an extension, and each `poll` of an `async` stage on its own. If one holds its
thread for 10 ms or longer, you get its name and stage in the log:

```text
2026-12-28T06:40:00.123Z  WARN r7_server::held: BlockToken held thread r7-worker-2 for 48 ms in on_client_request: work that blocks belongs in tokio::task::spawn_blocking
```

After that, the same extension and stage gets at most one line a minute, with the number of calls since
the last one and the longest of them. A call that is still holding its thread after a second is reported
while it lasts, and again when it ends. All of them are counted in `r7_extension_blocked_total`, by
`extension` and `stage`. r7's own filters are not timed.

## The dashboard and the log

The dashboard lists the names of your settings and never the values, because only you know which are
secret. Return what you want to show there from `summary()`.

Log with `r7::tracing::warn!("…")`. `R7_LOG` sets what is logged: `info` by default, or by crate as in
`info,block_token=debug`.

## Testing a plug-in

`r7::testing` runs the gateway in the test's process with your filter and a `routes.yaml`, and sends it
requests over HTTP. The test sees what a client would get, with the same checks, filter order and
journal as in production. Add it under `[dev-dependencies]`:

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

- **`start`** returns what `--validate-only` would print when the routes are refused. Use it to test an
  `Err` from `new`, with its line.
- **`TestGateway::upstream()`** answers with the request head it got, so you see what
  `on_upstream_request` changed.
- **`journal()`** stops the gateway and returns its record as the tailer's JSON lines.

A test binary registers one set of filters and predicates, as the gateway does.

Run the tests against the version of r7 that the builder compiles with
`docker build --target test --output type=cacheonly .`. The `test` stage is in the example's Dockerfile.
It runs `r7-build test`, which tests each plug-in that `plugins.toml` lists by `path`. Each one joins
r7's workspace for the run, so it has to be a single crate without a `[workspace]` of its own.

## Building the image

List the crates in `plugins.toml`, written as in Cargo's `[dependencies]`:

```toml title="plugins.toml"
block-token = { path = "block-token" }
geo = { git = "https://github.com/you/r7-geo", tag = "1.2.0" }
```

The Dockerfile beside it compiles them into r7 and puts the result in the published image. Use the same
version for both images:

```dockerfile title="Dockerfile"
FROM ghcr.io/ethlo/r7-builder:1.0.0-beta.5 AS build
COPY . /plugins
RUN r7-build

FROM ghcr.io/ethlo/r7:1.0.0-beta.5
COPY --from=build /out/r7 /app/r7
```

`docker build -t my-r7 .` gives you an image that runs like the published one, `tail` included, and
knows `BlockToken` and whatever `geo` registers. It is a distroless image, so there is no shell in it. Check a `routes.yaml` with it before you deploy. r7
needs the [`R7_FINGERPRINT_KEY`](config.md#journal-redaction-storagejournal_security) for that too,
unless it is in your `server.yaml`:

```bash
docker run --rm -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY my-r7 --validate-only
```

An error names the file and line, also when your own `new` refused the setting. There is a complete
example in [`rust/crates/example-plugin`](https://github.com/ethlo/r7/tree/main/rust/crates/example-plugin).
