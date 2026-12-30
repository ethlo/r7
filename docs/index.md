---
hide:
  - navigation
---

# r7: the gateway that remembers every request { .r7-hero }

When someone asks what a client actually sent you, you look it up. r7 is an HTTP gateway that routes
traffic to your services and keeps a record of every exchange. All of it is set up in one file.

- **[Every exchange on record.](journaling.md)** You choose per route: the essentials, the
  headers, or the full bodies too. Secrets are stored as fingerprints.
- **[Fast, with a short tail.](benchmarks.md#against-other-gateways)** p99 within 0.3 ms of nginx
  at 20,000 requests per second, on two cores.
- **[Config errors stop at startup.](config.md)** The message gives the line and what is wrong. A
  bad edit to a running gateway is rejected, and the old routes keep serving.
- **[Extensions in plain Rust.](extensibility.md)** Write the filter you are missing, and use it like
  the built-in ones.

[Get started in five minutes](quickstart.md){ .md-button .md-button--primary }
[Try the config editor](editor.md){ .md-button }

---

## Your first gateway

This is a complete `routes.yaml`. It sends `/api` to a service on port 3000 and records the
headers in both directions:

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

`http://localhost:8888/api/...` now reaches your service, and every request is written to the
`r7-journals` volume. The dashboard on `http://localhost:18888` shows your routes and their health.

That's the whole setup. Ports, limits and journal storage have safe defaults. Add a `server.yaml`
when you want to change them.

![The r7 dashboard](assets/overview.png)

---

## What r7 does that other gateways leave to you

### Every request, on the record

An access log has the method, path, status and timing. That's not enough when a client disputes
what it sent, or when you need the payload that broke something. The usual answer is a mirror, a tap
or a script that somebody has to maintain.

r7 records the exchange itself. You set the level per route, and a rule can raise it for the
exchanges that fail:

```yaml
journal:
  response:
    level: METADATA
  on_response:
    - match:
        - Status:
            include: [5xx]
      response: { level: FULL }   # keep the whole response whenever one fails
```

Your clients won't notice. Recording every exchange adds
[0.1 ms at p99](#fast-with-the-record-on).

The record fits the tools you have. It comes out as JSON lines, which Vector, Fluent Bit and the
OpenTelemetry Collector read as they are, and as WARC, the open format web archives use.

Secrets stay secret. r7 stores a fingerprint of every header and query value it can't tell is safe, so
you can follow a token from request to request, but nobody can read it. Bodies are recorded as sent,
and only on the routes where you ask for them.

[How journaling works](journaling.md) · [Where r7 fits in your stack](where-r7-fits.md)

### A config that is checked before it serves

A typo in a gateway config often shows up as a request that went to the wrong place. r7 refuses
to start, and tells you where the typo is:

```text
routes.yaml:14:9: routes.api.filters[0].AddResponseHeadr: unknown filter: 'AddResponseHeadr'. Did you mean 'AddResponseHeader'? Available filters are: …
routes.yaml: 1 error
```

It also catches unknown keys, invalid regular expressions, duplicate route ids, fallback loops and
missing environment variables.

r7 reloads `routes.yaml` when you save it. If the new version has an error, it is rejected and the
routes you had keep serving. In CI, `--validate-only` runs the same checks and exits `1` on an
error ([checking a configuration](config.md#checking-a-configuration-before-it-ships)). The
[config editor](editor.md) checks as you type.

### Routing you can read top to bottom

Routes are tried in the order you wrote them, and the first match wins. There are no priorities to
work out, and no rule about regex against prefix to remember. Each filter does one job, and filters
run in the order they are listed.

r7 refuses paths that your service could read differently than the gateway does, such as
`/public/../admin` or an encoded slash. That's how people get past a route that is supposed to
protect something.

[Configuration reference](config.md)

### Batteries included

Most routes need no code. r7 has 34 filters and 16 predicates, all configured in YAML:

- **Matching:** path, prefix and regex paths, host, method, client address, headers, query
  parameters, cookies, or a random share of the traffic. Combine them with `and`, `or` and `not`.
- **Rewriting:** add, set and remove headers, cookies and query parameters; strip a prefix,
  rewrite a path, redirect, add a correlation id.
- **Guarding:** required headers, parameters and cookies, JWT and basic auth, Basic
  credentials exchanged for an access token, CORS and request size limits.
- **Traffic:** rate limiting, circuit breaking and upstream fallback.
- **Answering directly:** a fixed response or static files, without an upstream.

[Every filter and predicate](config.md#5-predicates)

### Extensions in plain Rust

When the built-in filters are not enough, write your own. This is a whole filter, and it turns away a
blocked token:

```rust
pub struct BlockToken(BlockTokenConfig);

// The settings, read from the route's YAML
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

Two commands give you a working project and a gateway with your filter in it. You need Docker, not a
Rust toolchain:

```bash
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/plugins" ghcr.io/ethlo/r7-builder:1.0.0-beta.5 r7-build new tenant-gate
docker build -t my-r7 .
```

Your filter gets the same treatment as the built-in ones. A mistake in its settings stops r7 at
startup, with the line in `routes.yaml`. The project comes with tests that run it in a real gateway.

And you can trust the record whatever you write: no filter can change what the client sent.

[Write a filter or predicate](extensibility.md)

---

## Fast, with the record on

p99 for an API GET at 20,000 req/s, on the same two cores:

| Gateway | p99 |
| --- | --- |
| nginx as a reverse proxy | 2.4 ms |
| r7, journal off | 2.5 ms |
| r7, recording every exchange | 2.6 ms |

r7 starts in about 50 ms and holds under 60 MB of memory at full load. All the result files are
published. Run `sudo benchmark/bench.sh` to repeat it on your own hardware.

[Benchmarks and method](benchmarks.md)

---

## Easy to run

- **One program, one image.** The gateway, the export of the record and the cleanup of old journals
  come together, so there is one version to keep track of.
- **Large uploads are no problem.** Bodies go straight through to your service, so a big file does
  not cost you a lot of memory.
- **The record survives a crash.** What was written before it is still there, and still readable.
- **You can see how it is doing.** The dashboard, health checks and Prometheus metrics are built in.

[Performance tuning](performance_tuning.md) · [Licensing](licensing.md)

---

## Choose r7 when

- You have to show what was sent and returned: a dispute with an API client, an audit, an incident.
- You want that record from the gateway, not from a mirror or a script you maintain.
- Anyone on the team should be able to read one file and tell what the gateway does.
- You want to extend it in a compiled language, not in a scripting runtime.

## Use something else when

- **You want the gateway to handle TLS and certificates.** r7 does not terminate TLS. Put Caddy,
  nginx or your cloud load balancer in front of it.
- **You want scripting or a plugin marketplace.** Use Envoy, Kong or nginx with Lua. In r7, custom
  behaviour is a Rust filter that you compile in.
- **You need HTTP/2 or HTTP/3 all the way to the gateway, or mTLS to your upstreams.** r7 speaks
  HTTP/1.1 on both sides and has no client certificates. The proxy in front can speak HTTP/2 and
  HTTP/3 to your clients.

The full list is in [Known limitations](https://github.com/ethlo/r7/blob/main/design/limitations.md).
