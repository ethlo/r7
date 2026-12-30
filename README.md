![Status](https://img.shields.io/badge/status-pre--release-orange)

# r7: the gateway that remembers every request

When someone asks what a client actually sent you, r7 has the answer. It routes traffic to your
services and records every exchange, with its headers or its full bodies, to local disk, with
secret header and query values stored as fingerprints. A tailer ships the record as WARC and JSON lines into the tools
you already run. One `routes.yaml`, checked before it serves a single request.

```yaml title="routes.yaml"
# routes.yaml
routes:
  - id: api
    match:
      - PathPrefix:
          prefix: /api
    upstream:
      targets:
        - url: http://host.docker.internal:3000
    journal:
      request:
        level: HEADERS
      response:
        level: HEADERS
```

```bash
(umask 077; set -C; echo "R7_FINGERPRINT_KEY=$(openssl rand -base64 32)" > .env)   # once: keep it, and keep it private
docker run --rm -p 8888:8888 -p 127.0.0.1:18888:18888 \
  --add-host=host.docker.internal:host-gateway \
  --env-file .env \
  -v "$PWD/routes.yaml:/app/config/routes.yaml:ro" \
  -v r7-journals:/journals \
  ghcr.io/ethlo/r7:1.0.0-beta.5
```

That's a running gateway, with every request to `/api` journaled and a live dashboard on
`http://localhost:18888`.

## Why r7

- **It remembers every request.** Record metadata, headers or full bodies per route, and turn up
  the detail on its own when a response fails. Entries go to files on local disk,
  with no network call while the client waits, and a tailer ships them as JSON lines, a WARC
  archive, or both.
- **Your configuration is checked before it runs.** Unknown keys, misspelled filters, bad regular
  expressions and missing variables stop r7 at startup with a precise message, not a silent
  misroute in production. A bad edit to a running gateway is rejected and the old routes keep
  serving.
- **Routing you can read top to bottom.** Routes match in the order you wrote them and the first
  match wins. Each filter does one job. No scripting language, no hidden precedence rules.
- **Extensions in plain Rust.** Each request stage has its own filter method that hands over
  only what may change there. The builder image compiles your plug-in into a gateway of your own,
  with no Rust toolchain on your machine.
- **One small program.** The gateway, the tailer and journal retention are one native binary in
  one image: it starts in milliseconds and holds tens of megabytes under load.

r7 does not terminate TLS, and has no scripting language: see
[where r7 fits, and where it does not](https://r7.ethlo.com/#use-something-else-when).

## Learn more

- [Quickstart](https://r7.ethlo.com/quickstart/)
- [Configuration reference](https://r7.ethlo.com/config/)
- [Journaling](https://r7.ethlo.com/journaling/)
- [Licensing](https://r7.ethlo.com/licensing/): Apache 2.0

r7 is pre-release, written in Rust. The earlier Java version is archived on the
[`java` branch](https://github.com/ethlo/r7/tree/java).
