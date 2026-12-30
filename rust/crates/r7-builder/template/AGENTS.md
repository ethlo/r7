# AGENTS.md

This folder builds an r7 gateway with plug-ins of your own: filters and predicates in Rust,
compiled into the published image by the builder image. You need Docker, not a Rust toolchain.

## Where to read

- The guide: section 5 of https://github.com/ethlo/r7/blob/main/docs/extensibility.md
- Every type and method: https://r7.ethlo.com/rust/api/r7/
- What a route can say (match, filters, upstream, journal): https://github.com/ethlo/r7/blob/main/docs/config.md
- Check the built-in filters in config.md before writing one: r7 may already do it.
- What a record holds (identity, fingerprinted headers): https://github.com/ethlo/r7/blob/main/docs/journaling.md

## Layout

- `plugins.toml` lists the plug-in crates, as Cargo's `[dependencies]` names them.
- `{{name}}/` is a plug-in crate: `src/lib.rs` has `register`, which names what it adds.
- `config/routes.yaml` is a route that uses it, for a first run and `--validate-only`.

## Rules

- **Never block a worker thread.** The gateway serves many requests on each thread. `await` a
  call to another service; put file access and CPU-heavy work in `tokio::task::spawn_blocking`.
  r7 warns in its log when a plug-in call holds a thread for 10 ms or more.
- **Pick the stage by what it must see.** `on_client_request` sees the request as the client sent
  it, decoded and past r7's ambiguous-path check. `on_upstream_request` sees the request r7 will
  send, with earlier filters' changes such as `StripPathPrefix`; its `path()` is percent-encoded.
  Either can answer the client with `Err(Answer)`.
- **Check settings in `new`.** The settings are a struct that derives `Deserialize`. Anything that
  needs a file, another setting or a value range is checked in `new`, so a bad routes.yaml is
  refused at startup with its line, and on reload the running routes stay.
- **Never put a secret in `summary()` or a log line.** The management port shows the summary.
- **Strip what a client could forge.** Before setting a header the upstream trusts, call
  `exchange.remove_header_in_every_spelling("X-Tenant")`: it removes the client's `X-Tenant`,
  `x-tenant` and `X_Tenant`, which many backends read as one. `remove_header` alone leaves
  `X_Tenant` behind.
- **Headers you add are journaled as fingerprints** (`fp:…`) unless the operator lists them in
  `storage.journal_security.additional_safe_request_headers` (server.md). Say so in your README.
- Other crates are fine: add them to `Cargo.toml`, and the build fetches them, which needs network
  access at build time.
- **Use example names only** in code, tests and docs: `app.example.com`, `tenant-a`.
- Panics answer that one request with 500; return an `Answer` for anything you expect.

## Test and check

```sh
docker build --target test --output type=cacheonly .   # the plug-ins' tests (tests/*.rs)
docker build --target test --output type=cacheonly --build-arg 'TEST_ARGS=-- --nocapture' .
docker build -t my-r7 .              # the image
docker run --rm -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY=only-for-local-checks-and-long-enough my-r7 --validate-only
docker run --rm -p 8888:8888 -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY=only-for-local-checks-and-long-enough my-r7
curl -i http://localhost:8888/
```

The route in `config/routes.yaml` ends in `ReturnResponse`, so curl cannot show what your filter
sends upstream. A test can: `TestGateway::upstream()` answers with the request head it got.

Tests use `r7::testing::TestGateway`: the real gateway in the test's process, a `routes.yaml`
given as text, and HTTP requests to it; `journal()` returns the records. A test binary registers
one set of filters and predicates; put another set in another file under `tests/`.

A local run logs a warning that nothing deletes the journal's segments: that is expected without
`storage.retention` in a `server.yaml`.
