# Journaling

Turn on journaling and r7 keeps a record of your traffic, so you can look up what a client sent and what
it got back. This page shows how to turn it on, how much to record, how to find an exchange and how to
clean up. Every setting and field is in [Tailer and record reference](journaling_reference.md).

Two processes share the work. The gateway writes what it sees to disk. The **tailer** reads that and
writes the record you use: JSON lines for searching, and an archive with the bodies.

```mermaid
graph LR
    Client[Clients] --> R7[r7 gateway]
    R7 --> Vol[(Journals)]
    Vol --> Tailer[Tailer]
    Tailer --> Json[JSON lines, for your log tools]
    Tailer --> Warc[WARC files, the archive]
```

## Turn it on

You need three files. This `routes.yaml` records everything, bodies included:

```yaml title="routes.yaml"
routes:
  - id: orders
    match:
      - PathPrefix:
          prefix: /orders
    upstream:
      targets:
        - url: http://backend:8080
    journal:
      request:
        level: FULL
      response:
        level: FULL
```

This `server.yaml` deletes the journals once the tailer has read them. Without it nothing deletes them,
and they grow until the disk is full:

```yaml title="server.yaml"
storage:
  retention:
    tailers:
      - /checkpoints
```

Put both in a `config` directory, next to this Compose file. Your backend goes in the same file:

```yaml title="docker-compose.yaml"
services:
  r7:
    image: ghcr.io/ethlo/r7:1.0.0-beta.6
    ports:
      - "8888:8888"
    environment:
      R7_FINGERPRINT_KEY: ${R7_FINGERPRINT_KEY:?set it in .env}
    volumes:
      - ./config:/app/config:ro
      - r7-journals:/journals
      - r7-checkpoints:/checkpoints:ro

  r7-tailer:
    image: ghcr.io/ethlo/r7:1.0.0-beta.6
    command: ["tail"]
    volumes:
      - r7-journals:/journals:ro
      - r7-checkpoints:/checkpoints
      - r7-warc:/warc

volumes:
  r7-journals:
  r7-checkpoints:
  r7-warc:
```

Create the [fingerprint key](#redacted-header-and-query-parameter-values) once, and start it:

```bash
(umask 077; set -C; echo "R7_FINGERPRINT_KEY=$(openssl rand -base64 32)" > .env)
docker compose up -d
```

## Choose how much to record

Set a level for the request and one for the response, on a route, on a group or for the whole file:

| Level | You get |
| --- | --- |
| `NONE` | Nothing. This is the default |
| `METADATA` | Who called, the path, the status and the timing |
| `HEADERS` | The same, and the headers |
| `FULL` | The same, and the bodies |

Most teams don't need the body of every `200`. This records the essentials, and the whole response when
something fails:

```yaml
journal:
  request:
    level: METADATA
  response:
    level: METADATA
  on_response:
    - id: failures
      match:
        - Status:
            include: [5xx]
      response: { level: FULL }
```

The request body has already passed when a response fails. If you want that one too, set the request to
`FULL`. How rules combine is in
[Journal rules](config.md#journal-rules-on_request-on_response).

### Large bodies { #capping-bodies }

Set a cap on routes that serve or receive large files. Without one, a 2 GB download is 2 GB in the
journal, and the tailer holds all of it in memory:

```yaml
journal:
  request:  { level: FULL, truncate_body_at: 64KB }
  response: { level: FULL, truncate_body_at: 64KB }
```

Your clients still get the whole body. The record keeps the first 64 KB and says that it was cut.

## Keep secrets out of the record { #redacted-header-and-query-parameter-values }

r7 stores a fingerprint in place of every header and query value it can't tell is safe:

```text
GET /search?page=2&api_key=s3cret                 what the client sent
GET /search?page=2&api_key=fp:R5XU2m_VAik         what the record has, with page on the safe list
```

The same value always gives the same fingerprint, so you can follow a token or a session from request to
request without seeing it.

**Bodies are recorded as sent.** Use `FULL` only on routes where you are allowed to keep the payloads.

Common headers such as `host`, `user-agent` and `content-type` are on the safe list from the start. No
query parameter is. Add the ones you want to read:

```yaml title="server.yaml"
storage:
  journal_security:
    safe_query_parameters: [page, sort]
    additional_safe_request_headers: [x-tenant-id]
```

Never add a header that carries credentials. Everything on the list is stored in plain text.

r7 doesn't start without the fingerprint key. Three things to know about it:

- **Keep it away from people who read the record.** With the key, they can guess a value and check it.
- **Use the same key on every replica.** Otherwise their fingerprints don't match.
- **You can change it at any time.** Fingerprints from before and after won't match each other.

A query parameter without a value, such as `?s3cret-token`, has its name fingerprinted, because the name
may be the secret. A value with a `;` in it is fingerprinted even when its name is on the safe list,
because some servers read what follows as another parameter.

## Find an exchange

The tailer writes one JSON line per exchange to its standard output. Find the calls that failed:

```bash
docker compose logs --no-log-prefix r7-tailer \
  | jq -Rc 'fromjson? | select(.client_response.status >= 400)
      | {request_id, start, path: .client_request.path, status: .client_response.status, warc}'
```

```json
{"request_id":"1pFJnzKxBKTatu26","start":"2026-12-30T08:21:37.639257Z","path":"/orders","status":422,"warc":{"file":"r7-1798618897655-fa93….warc.zst","offset":358,"length":2368}}
```

`warc` is where the full exchange is. Copy the archive out, and cut out those bytes. `tail` counts from
1, so add one to the offset. For an exchange from the last 15 minutes, the file name may still have
`.open` at the end, so add that too:

```bash
docker compose cp r7-tailer:/warc ./warc
tail -c +359 warc/r7-1798618897655-fa93….warc.zst | head -c 2368 | zstd -d
```

You get the request and the response as they were on the wire, with a WARC header above each:

```http
POST /orders HTTP/1.1
host: api.example.com
content-type: application/json
authorization: fp:EORdk-q6SCw
content-length: 32

{"item":"A-17","quantity":"two"}
```

```http
HTTP/1.1 422 Unprocessable Content
content-type: application/json
content-length: 37

{"error":"quantity must be a number"}
```

If a body is missing and the header says `WARC-Type: revisit`, r7 has stored the same body before.
[Finding the body](warc.md#finding-the-body) says where to look.

**Give clients an id to quote.** Add the [`AddCorrelationId`](config.md#addcorrelationid) filter, and
every response has an `x-correlation-id` header with the `request_id` in it.

**See who called.** Behind `BasicAuth`, `JwtAuth` or `ClientCredentials`, the line also has the
[caller's identity](journaling_reference.md#the-callers-identity).

## Send it to your own tools

Any log shipper can read the JSON lines. [Where r7 fits](where-r7-fits.md) has working setups for the
OpenTelemetry Collector, ClickHouse and Loki.

What the tailer writes is set in a `tailer.yaml`, mounted at `/app/config/tailer.yaml`. Each of these is
a whole file.

JSON lines in files, for a shipper that reads files:

```yaml title="tailer.yaml"
json:
  output: file
  output_dir: /json
```

No archive, and the bodies in the JSON line:

```yaml title="tailer.yaml"
warc:
  enabled: false
json:
  bodies: inline
```

Every exchange in the archive, not only those with a recorded body, and an index to find them by URL and
time:

```yaml title="tailer.yaml"
warc:
  exchanges: all
  cdxj_index: true
```

The archive is [WARC](warc.md), the format that web archives use. Keep it for audits and disputes. The
tailer never deletes what it writes, so set the lifetime where you store it.

## Clean up, and plan for a full disk { #4-retention }

With `tailers` set, as [above](#turn-it-on), the gateway deletes a journal when it is an hour old and
the tailer is done with it. If the tailer stops, the journals wait for it. The tailer syncs its files to
disk before it is done with a journal, so a power loss can't take both. That does not hold for JSON lines on
standard output: write them to files if they must survive a power loss.

That means the disk can fill up, and then **r7 answers `500` or `503` on the routes it
records, rather than let traffic through without a record**. Requests that finished just before the disk
filled up can still be missing from the journal. So:

- Size the disk for the longest time the tailer may be down.
- Alert on `r7_gateway_health`. It goes above `0` before the disk is full.
- To get going again, free or add space and restart the gateway.

If serving traffic matters more to you than a complete record, add a `ttl`. Journals older than that are
deleted, read or not:

```yaml title="server.yaml"
storage:
  retention:
    tailers:
      - /checkpoints
    ttl: 3d
```
