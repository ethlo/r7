---
hide:
  - navigation
---

# r7: the gateway that remembers every request { .r7-hero }

When someone asks what a client actually sent you, you look it up. r7 is an HTTP gateway that routes
traffic to your services and keeps a record of every exchange. All of it is set up in one file.

- **[Every exchange on record.](journaling.md)** The essentials, the headers or the full bodies. You
  choose per route.
- **[Fast, with a short tail.](benchmarks.md#against-other-gateways)** p99 within 0.3 ms of nginx
  at 20,000 requests per second, on two cores.
- **[Config errors stop at startup.](config.md)** Not in production, at the first request that hits
  them.
- **[Extensions in plain Rust.](extensibility.md)** Write the filter you are missing, and use it like
  the built-in ones.

[Get started in five minutes](quickstart.md){ .md-button .md-button--primary }
[Try the config editor](editor.md){ .md-button }

---

## Look it up, don't guess

A client says that your API rejected a valid order. Your access log has a `422` and a path. r7 has what
they sent, and what they got back:

```http
POST /orders HTTP/1.1
host: api.example.com
content-type: application/json
authorization: fp:EORdk-q6SCw

{"item":"A-17","quantity":"two"}
```

```http
HTTP/1.1 422 Unprocessable Content
content-type: application/json

{"error":"quantity must be a number"}
```

The token is stored as a fingerprint. You can follow it from request to request, but nobody can read
it. Bodies are recorded as sent, and only on the routes where you ask for them.

The record comes out as JSON lines for the log tools you already have, and as an archive you can keep
for years.

[Turn on journaling](journaling.md) · [Use it with your tools](where-r7-fits.md)

## Your first gateway

This is a complete `routes.yaml`. It sends `/api` to a service on port 3000 and records the headers in
both directions:

```yaml title="routes.yaml"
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

Create a key for the fingerprints, once, and start r7:

```bash
(umask 077; set -C; echo "R7_FINGERPRINT_KEY=$(openssl rand -base64 32)" > .env)   # keep it, and keep it private
docker run --rm -p 8888:8888 -p 127.0.0.1:18888:18888 \
  --add-host=host.docker.internal:host-gateway \
  --env-file .env \
  -v "$PWD/routes.yaml:/app/config/routes.yaml:ro" \
  -v r7-journals:/journals \
  ghcr.io/ethlo/r7:1.0.0-beta.5
```

That's the whole setup. The dashboard on `http://localhost:18888` shows your routes, their traffic and
their health:

![The r7 dashboard](assets/overview.png)

## Mistakes stop at startup

A typo in a gateway config often shows up as a request that went to the wrong place. r7 refuses to
start, and tells you where the typo is:

```text
routes.yaml:14:9: routes.api.filters[0].AddResponseHeadr: unknown filter: 'AddResponseHeadr'. Did you mean 'AddResponseHeader'? Available filters are: …
```

Save a bad edit while r7 is running, and it keeps serving the routes it had. Run the same check in CI
with [`--validate-only`](config.md#checking-a-configuration-before-it-ships).

## Most routes need no code

r7 comes with 34 filters and 16 predicates: JWT and basic auth, rate limits, circuit breaking, CORS,
rewrites, redirects, static files and more. Routes are tried in the order you wrote them, so anyone on
the team can read the file and tell what happens to a request.

[Configuration reference](config.md)

## Write the filter you are missing

This is what it takes to turn away a blocked token:

```rust
async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
    match exchange.request().header(&self.0.token_header) {
        Some(token) if token == self.0.blocked_token => Err(Answer::text(403, "Access Denied")),
        _ => Ok(()),
    }
}
```

One command gives you a working project with tests. You need Docker, not a Rust toolchain.

[Write a filter](extensibility.md)

## Fast, with the record on

p99 for an API GET at 20,000 req/s, on the same two cores:

| Gateway | p99 |
| --- | --- |
| nginx as a reverse proxy | 2.4 ms |
| r7, journal off | 2.5 ms |
| r7, recording every exchange | 2.6 ms |

r7 starts in about 50 ms and holds under 60 MB of memory at full load.

[Benchmarks, and how to repeat them](benchmarks.md)

## Use something else when

- **You want the gateway to handle TLS and certificates.** r7 leaves that to Caddy, nginx or your cloud
  load balancer in front of it.
- **You need HTTP/2 or HTTP/3 all the way to the gateway, or mTLS to your services.** r7 speaks
  HTTP/1.1 on both sides.
- **You want scripting or a plugin marketplace.** Envoy, Kong and nginx with Lua have that.

[Known limitations](https://github.com/ethlo/r7/blob/main/design/limitations.md) · [Licensing](licensing.md)
