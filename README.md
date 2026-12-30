![Status](https://img.shields.io/badge/status-pre--release-orange)

# r7: the gateway that remembers every request

When someone asks what a client actually sent you, r7 has the answer. It is an HTTP gateway that routes
traffic to your services and writes every exchange to local disk, headers or full bodies. Secrets in headers
and query strings are stored as fingerprints. All of it is set up in one `routes.yaml`.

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

That's a running gateway. Every request to `/api` is recorded, and the dashboard is on
`http://localhost:18888`.

## Why r7

- **It remembers every request.** Record the essentials, the headers or the full bodies per route, and let a
  rule record more when a response fails. It goes to files on local disk, with no network call while the
  client waits. A tailer turns them into JSON lines, a WARC archive, or both.
- **Config errors stop at startup.** Unknown keys, misspelled filters, bad regular expressions and missing
  variables stop r7 with a message that says where. A bad edit to a running gateway is rejected, and the old
  routes keep serving.
- **Routing you can read top to bottom.** Routes match in the order you wrote them, and the first match wins.
  Each filter does one job.
- **Extensions in plain Rust.** Each stage of a request has its own method, and it only gets what may change
  at that point. The builder image compiles your plug-in into a gateway of your own, so you don't need a Rust
  toolchain.
- **One small program.** The gateway, the tailer and retention are one binary in one image. It starts in
  milliseconds and holds tens of megabytes under load.

r7 does not terminate TLS, and has no scripting language: see
[where r7 fits, and where it does not](https://r7.ethlo.com/#use-something-else-when).

## Learn more

- [Quickstart](https://r7.ethlo.com/quickstart/)
- [Configuration reference](https://r7.ethlo.com/config/)
- [Journaling](https://r7.ethlo.com/journaling/)
- [Licensing](https://r7.ethlo.com/licensing/): Apache 2.0

r7 is pre-release, written in Rust. The earlier Java version is archived on the
[`java` branch](https://github.com/ethlo/r7/tree/java).
