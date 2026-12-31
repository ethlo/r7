# Custom filters and predicates

When the built-in filters are not enough, write your own in Rust. You get an r7 image with your filter in it,
and you use it in `routes.yaml` like any other. You need Docker, not a Rust toolchain.

## Create the project

Start in an empty folder:

```bash
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/plugins" ghcr.io/ethlo/r7-builder:1.0.0-beta.6 r7-build new tenant-gate
```

You get a filter that works, its tests, a Dockerfile and a route to try it on. There is an `AGENTS.md` too,
so your coding agent knows the rules on this page.

## Write the filter { #writing-a-plug-in }

This one turns away a blocked token:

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

The settings are an ordinary struct. If one is missing or misspelled, or `new` returns an `Err`, r7 stops at
startup and points at the line in `routes.yaml`.

`register` names what your crate adds, and nothing more. Open files and check settings in `new`.

### Pick the right stage

A filter implements only the stages it needs:

| Stage | Method | Can change |
| --- | --- | --- |
| Client request | `async fn on_client_request(&self, &mut ClientRequest)` | nothing on the request; it can answer the client itself (`Err(Answer)`), cap the body size, or say who the client is |
| Upstream request | `async fn on_upstream_request(&self, &mut UpstreamRequest)` | path, query, headers and cookies of the request r7 sends; or answer the client itself |
| Client response | `fn on_client_response(&self, &mut ClientResponse)` | the status and headers the client gets |
| Completed | `fn on_completed(&self, &Completed)` | nothing |

The request as the client sent it can't be changed, so the journal always has what arrived. Every type and
method is in the [reference of the `r7` crate](https://r7.ethlo.com/rust/api/r7/).

### Good to know

- **Setting a header your service trusts**, such as the tenant? Call
  `exchange.remove_header_in_every_spelling("X-Tenant")` first. Many backends read `X_Tenant` as `X-Tenant`,
  so a client could send that one.
- **Passing a value to a later stage or filter?** Put it in `exchange.attachments()`.
- **Writing a condition for `match`?** Implement `Predicate`, and register it with
  `gateway.predicate::<…>()`. For the journal's `on_response` rules it is `ResponsePredicate` and
  `gateway.response_predicate::<…>()`.
- **Showing something on the dashboard?** Return it from `summary()`, and the filter's health from `status()`.
  Your settings are listed by name only, because r7 can't know which are secret.
- **Logging?** Use `r7::tracing::warn!("…")`, and set the level with `R7_LOG`, as in
  `info,block_token=debug`.
- **If your filter panics**, that request gets a `500` and is journaled. The others carry on.

## Never block a worker

Many connections share a thread. If your filter blocks it, all of them wait.

- For files and network calls, `await` an async client: `tokio::fs`, not `std::fs`, and never
  `reqwest::blocking` or `std::thread::sleep`.
- Put slow computations, such as hashing a password, in `spawn_blocking`:

```rust
let matches = tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
    .await
    .unwrap_or(false);
```

Add `tokio = { version = "1", features = ["rt"] }` to your dependencies for this, and `"fs"` for `tokio::fs`.

If you forget, r7 tells you. A call that holds the thread for 10 ms or longer is in the log with the filter
and the stage, and counts in the `r7_extension_blocked_total` metric:

```text
WARN r7_server::held: BlockToken held thread r7-worker-2 for 48 ms in on_client_request: work that blocks belongs in tokio::task::spawn_blocking
```

## Test it

`r7::testing` starts a real gateway with your filter and a `routes.yaml`, and sends it requests:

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

- **To test bad settings,** look at what `start` returns: the same error as at startup.
- **To see what your filter changed on the way out,** use `TestGateway::upstream()`. It answers with the
  request it got.
- **To see what was recorded,** call `journal()`.

Run the tests in Docker:

```bash
docker build --target test --output type=cacheonly .
```

## Ship it

`plugins.toml` lists the crates to build in, written as in Cargo's `[dependencies]`:

```toml title="plugins.toml"
block-token = { path = "block-token" }
geo = { git = "https://github.com/you/r7-geo", tag = "1.2.0" }
```

The project's Dockerfile puts them in the published image. Use the same version for both images:

```dockerfile title="Dockerfile"
FROM ghcr.io/ethlo/r7-builder:1.0.0-beta.6 AS build
COPY . /plugins
RUN r7-build

FROM ghcr.io/ethlo/r7:1.0.0-beta.6
COPY --from=build /out/r7 /app/r7
```

Build it, and check your configuration with it before you deploy:

```bash
docker build -t my-r7 .
docker run --rm -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY my-r7 --validate-only
```

The image runs like the published one. There is a complete example in
[`rust/crates/example-plugin`](https://github.com/ethlo/r7/tree/main/rust/crates/example-plugin).
