# Journaling

r7 records exchanges in binary files on local disk, called journals. Recording is off until you turn it
on, and the journal level of each route says how much is kept. r7 doesn't format logs or call another
service while the client waits, and that's why recording costs so little. A separate
process, the **tailer**, reads the journals and turns them into JSON lines and WARC files. It is the
same program, started as `r7 tail` in a container of its own.

```mermaid
graph LR
    Client -->|HTTP| R7[r7 gateway Container]
    R7 -->|Binary Write| Vol[(Shared Volume: /journals)]
    Vol -->|Binary Read| Tailer[r7 Tailer Container]
    Tailer -->|JSON / Batch Insert| Ops[Observability Stack]

```

## Quick start

This is the setup most people want: everything is recorded, the headers and timings come out as JSON
lines on standard output, and the bodies go to WARC files. The tailer does this without any
configuration.

**1. Journal the route in full.** In `routes.yaml`:

```yaml
routes:
  - id: my-route
    match:
      - PathPrefix:
          prefix: /api
    upstream:
      targets:
        - url: http://backend:8080
    journal:
      request:
        level: FULL
      response:
        level: FULL
```

**2. Run the gateway and the tailer on the same volume.** Add these two services to the compose file
that runs your upstream (`backend` in the route above):

```yaml title="docker-compose.yaml"
services:
  r7-api:
    image: ghcr.io/ethlo/r7:1.0.0-beta.5
    ports:
      - "8888:8888"
    environment:
      # Required: the key for the fingerprints that replace redacted values
      R7_FINGERPRINT_KEY: ${R7_FINGERPRINT_KEY:?set it in .env}
    volumes:
      - ./config:/app/config:ro
      - r7-journals:/journals:rw

  r7-tailer:
    image: ghcr.io/ethlo/r7:1.0.0-beta.5
    command: ["tail"]
    volumes:
      - r7-journals:/journals:ro
      - r7-warc:/warc:rw
      - r7-tailer-checkpoints:/checkpoints:rw

volumes:
  r7-journals:
  r7-warc:
  r7-tailer-checkpoints:
```

Create the [fingerprint key](#redacted-header-and-query-parameter-values) once, in the same
directory, and keep the file. Only the gateway needs it. If you set `fingerprint_key` in
`config/server.yaml` instead, drop the `environment` block.

```bash
(umask 077; set -C; echo "R7_FINGERPRINT_KEY=$(openssl rand -base64 32)" > .env)
```

**3. Read the result.** Each exchange is one JSON line on the tailer's standard output, where
Promtail, Fluent Bit, Vector or your Docker logging driver picks it up. It has the timing, status,
sizes and headers of every leg, and a `warc` pointer to the full record in `/warc` when the exchange
is complete and the journal has a body for it. This one is shortened and formatted; [the JSON line](#the-json-line) lists every field:

```json
{
  "request_id": "1pFJWFSJz5Wnj7NL",
  "route_id": "items",
  "start": "2026-10-01T12:00:00.000120Z",
  "duration": 0.004290,
  "client_request": {"method": "POST", "path": "/items", "headers": {"host": ["api.example.com"]}, "body_bytes": 212},
  "client_response": {"status": 201, "headers": {"content-type": ["application/json"]}, "body_bytes": 1274},
  "warc": {"file": "r7-1759320000000-6f1c….warc.zst", "offset": 48211, "length": 1873}
}
```

**4. Set up [retention](#4-retention)** before you use this for real. Until you do, nothing deletes
the journals, and they grow until the disk is full.

The rest of this page is reference: levels, redaction, every tailer setting, other outputs and
retention.

## 1. Journal levels and redaction

The tailer can only pass on what the gateway has recorded. Set the level per route, per group or for
the whole file in `routes.yaml`, and use rules to change it for some exchanges:

```yaml
routes:
  - id: my-route
    match:
      - PathPrefix:
          prefix: /api
    upstream:
      targets:
        - url: http://backend:8080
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
          response: { level: HEADERS }   # more detail when things break
```

What each level records, and how the rules are resolved, is in
[Configuration §7](config.md#7-journaling-storage). Where the journals are written is set in the
[`storage` block](config.md#storage-journaling-storage).

Each rule that fires is recorded in the `gateway.journal.rule` attribute, by its id or its path. A
rule that could not be evaluated is in `gateway.journal.rule_error`, and the management view counts
it in `rule_errors` whether or not the exchange was journaled.

Requests that r7 refuses before any route matches, such as an ambiguous path or no route at all, are
journaled only if you ask for it: see
[Unrouted Requests](config.md#unrouted-requests-routesyaml-unrouted).

### Capping bodies

At `FULL` the journal keeps the whole body. Request bodies are limited by `limits.max_entity_size`,
but nothing limits a response: a route that serves a 2 GB download writes 2 GB to the journal, and
the tailer holds all of it in memory until the exchange ends. Set `truncate_body_at` to keep only the
first bytes. The traffic itself is not affected:

```yaml
journal:
  request:  { level: METADATA, truncate_body_at: 64KB }
  response: { level: METADATA, truncate_body_at: 64KB }
  on_response:
    - id: failures
      match:
        - Status:
            include: [5xx]
      response: { level: FULL }      # the first 64KB of each failure's body
```

A capped body is marked, so nobody takes it for the whole:

- the JSON line has `body_truncated: true` on that leg
- the WARC record says `WARC-Truncated: length`, with the digest of the part that was kept
- the checksum covers the part that was kept

A body of exactly `truncate_body_at` bytes is kept whole and not marked. How the cap is inherited,
and which rules may set it, is in [Configuration §7](config.md#body-cap-truncate_body_at).

### Route ids and targets

The end of an exchange records its route id and the upstream URLs that were tried (`route_id` and
`upstream_request.targets` in the JSON line, `gateway.route.id` and `gateway.target` in the journal).
A route in a [group](config.md#root-groups-and-routes) also has the group's id, as
`gateway.route.group` in `attributes`. If the end is missing from the journal, so are these.

The journal stores ISO-8859-1 text only. A route id, group id or target URL with any other character
is refused at startup, and the message names the field.

### Redacted header and query parameter values

Headers and query strings carry secrets, and you don't want those in a log. r7 stores a fingerprint
in place of every value it can't tell is safe. The name is kept, so you can see that it was there. The exception is a query
parameter without a value, where [the name is fingerprinted too](#names-without-a-value).

**Bodies are recorded as sent.** Redaction covers headers and the query only. Use `FULL` only on
routes where you are allowed to keep the payloads.

**Headers.** At `HEADERS` and `FULL`, a value is written as sent only when its name is on the safe
list for that direction, request or response. The built-in lists have names such as `host`,
`user-agent`, `content-type`, `etag`, `x-forwarded-for` and `sec-fetch-mode`. Everything else is
fingerprinted, such as `authorization`, `cookie`, `set-cookie` or an API key header of your own.

**Query parameters.** The query is part of the request line, so every level records it, `METADATA`
included. A value is written as sent only when its name is on `safe_query_parameters`. There is no
built-in list, because no parameter name is safe everywhere. Until you set one, every value is
fingerprinted:

```
GET /search?page=2&api_key=s3cret&q=shoes HTTP/1.1                       # as sent
GET /search?page=2&api_key=fp:R5XU2m_VAik&q=fp:0uCr61zmqQQ HTTP/1.1      # journaled, with page safe
```

- **Case.** `safe_query_parameters` ignores case, as header names do. If your upstreams tell `id` from
  `ID`, set `safe_query_parameters_case_sensitive: true`.
- **Encoding.** Names and values are compared after percent-decoding, as the upstream reads them.
  `p%61ge` and `page` are the same parameter, and `q=a+b` and `q=a%20b` get the same fingerprint.
- **Repeats.** Each occurrence of a repeated parameter is redacted on its own.
- <span id="names-without-a-value"></span>**Parameters without a value.** For `?s3cret-token` and `?s3cret-token=` the name itself is
  fingerprinted unless it is safe, because the name may be the secret: Base64 ends in `=`. If you
  often send an empty parameter (`?q=`), put its name on the safe list to see it.

Both request lines are redacted, the one the client sent and the one r7 sent upstream. Set the safe
lists in `storage.journal_security`: see
[Journal Redaction](config.md#journal-redaction-storagejournal_security). Redaction only applies to
the journal. The client and the upstream always get the real values.

**Fingerprints.** A fingerprint is `fp:` and 11 base64url characters, for example `fp:R5XU2m_VAik`.
It is the first 64 bits of an HMAC-SHA-256 of the value, keyed with
`storage.journal_security.fingerprint_key`.

The same value always gives the same fingerprint under the same key. So you can see that two requests
carried the same token, also across replicas and restarts. Without the key, nobody can guess a value
and check it. That matters for the weak ones: `Authorization: Basic` with a known user name and a
common password, a short API key, or a `role=admin` cookie. All the characters are URL-safe, so a
fingerprint fits in a query string, a JSON string or a WARC header without escaping.

**The key.** r7 refuses to start without it. Set the `R7_FINGERPRINT_KEY` environment variable, or
set the key in `server.yaml`:

```yaml title="server.yaml"
storage:
  journal_security:
    fingerprint_key: ${R7_FINGERPRINT_KEY}   # at least 32 characters, e.g. `openssl rand -base64 32`
```

- **Keep it away from anyone who reads the journal.** With the key, a guess can be checked.
- **Use the same key on every replica**, or their fingerprints won't match each other.
- **To rotate it, change it.** Old records keep the fingerprints they have, and values from before and
  after no longer match each other. Nothing reads a fingerprint back, so you don't need the old key.

Journals from earlier versions keep the forms they were written with, `id:sha256:` (an unkeyed,
truncated SHA-256) and `id:hmac:`. Nothing rewrites them.

## 2. Mount the shared volume

The gateway writes to `journal_dir`, and the tailer only reads from it.

!!! warning "Mount `journal_dir` read-only on the tailer"
    The tailer never deletes a segment. That's the gateway's job, once the tailers are done with it
    ([§4](#4-retention)). The tailer keeps its progress in its own `checkpoint_dir`, and the gateway
    reads that to know what it can delete.

---

## 3. The tailer

**Image:** `ghcr.io/ethlo/r7:1.0.0-beta.5`, started with the argument `tail`

The tailer reads the journals once and writes to one or both of two outputs:

- **WARC files, the archive.** [WARC 1.1](https://iipc.github.io/warc-specifications/specifications/warc-format/warc-1.1/)
  is the format the Internet Archive and national libraries use. Use it for compliance, incident forensics, or
  replaying traffic against a new backend. The files rotate and are named `.warc.zst`. Each record is
  its own Zstandard frame. A tool without Zstandard support, such as
  [pywb](https://github.com/webrecorder/pywb), can't open them as they are: `zstd -d` gives you plain
  WARC for it.
- **JSON lines, the log.** One JSON object per exchange, to standard output or to rotating files.

With both on, a body is stored once, in the WARC file, and the JSON line points at it. Sometimes the
WARC output doesn't store a body, because the exchange is incomplete or you set `warc.bodies: false`.
Then `json.bodies` decides where it goes: nowhere (`none`), into the line (`inline`), or into
[body files](#body-files) that the line points at (`files`). With `warc.bodies: false` and
`json.bodies: none` no body is stored anywhere, but the size and checksums still show that there was
one.

If writing the JSON line fails, the tailer takes back the WARC records and bodies before it tries
again, so nothing is stored twice. Standard output is the exception, because it can deliver a whole
line and still report a failure. There the records are kept, because the line that got out may
point at them. The retry normally points at the same records, but it can write a second copy. A line
never points at bytes that were overwritten.

**Configuration.** The tailer reads `tailer.yaml` from the working directory (`/app/config` in the
image), or the file that the `TAILER_CONFIG` environment variable names, which must then exist. It
has the same `${VAR:default}` interpolation as `routes.yaml`. Without a file you get the defaults: it
reads `/journals`, writes JSON lines without bodies to standard output, and archives the
complete exchanges with a captured body under `/warc`.

| Field            | Default        | Meaning |
|------------------|----------------|---------|
| `journal_dir`    | `/journals`    | Directory the tailer reads binary journals from |
| `checkpoint_dir` | `/checkpoints` | Directory `.r7_checkpoints` is read from and written to; a volume of its own, outside `journal_dir` (mounted `:ro`) and the outputs, since the gateway reads it |
| `poll_interval`  | `1s`           | The longest the tailer waits between reads. It wakes as soon as the gateway commits an entry (the gateway bumps a counter in `shard-<id>.ctl` beside the segments), so on the same host an exchange is read within microseconds to about a millisecond; this interval only matters where that file is not shared, such as across hosts. Supports `ms`, `s`, `m`, `h`, `d` |
| `warc`           |                | The WARC output; see below |
| `json`           |                | The JSON output; see below |

At least one output must be enabled.

**`warc`**

| Field                 | Default  | Meaning |
|-----------------------|----------|---------|
| `enabled`             | `true`   | Write WARC files |
| `exchanges`           | `with_body` | Which exchanges get records. `with_body` archives only exchanges with a captured request or response body; `all` archives every exchange, so every JSON line points into the WARC files. Whether the records hold the bodies is `bodies` |
| `output_dir`          | `/warc`  | Directory the files are written to. How files are named, sealed and recovered after a crash is in [the WARC profile](warc.md#files) |
| `file_prefix`         | `r7`     | Filename prefix |
| `max_file_size`       | `1gb`    | Roll to a new file once the current one reaches this size (at least `64kb`). Supports `b`, `kb`, `mb`, `gb` |
| `max_file_age`        | `15m`    | Roll to a new file once the current one is this old, even with little traffic. Supports `ms`, `s`, `m`, `h`, `d` |
| `zstd_level`          | `9`      | Zstandard compression level (1-22), applied per record |
| `dedup_cache_entries` | `100000` | How many payload digests are remembered for deduplicating identical payloads across exchanges |
| `cdxj_index`          | `false`  | Also write a sorted [CDXJ](https://specs.webrecorder.net/cdxj/0.1.0/) index next to each file; see below |
| `bodies`              | `true`   | Store captured bodies in the records. `false` writes the headers with `WARC-Truncated: unspecified` and the body's `WARC-Payload-Digest`, and leaves the body to the JSON output's `bodies` setting; with `none` the body is not stored |

[The WARC profile](warc.md) specifies the records, the `WARC-R7-*` fields and what a reader can rely
on. [`design/warc.md`](https://github.com/ethlo/r7/blob/main/design/warc.md) explains why it looks
the way it does.

**CDXJ index.** Set `cdxj_index: true` to find an exchange by URL and time without scanning the
archive. Every sealed `r7-….warc.zst` gets an `r7-….cdxj` beside it, in the format pywb and OutbackCDX
read. It has one line per client response, sorted by SURT key and timestamp, with the URL, status, mime type,
payload digest, and the file name, offset and length of the response record.

- The index is in place before the WARC file is renamed, so a sealed `.warc.zst` always has its index.
  A file sealed after a crash is indexed on the next start.
- If the archive has no client response for an exchange, the line has the upstream's response instead, and
  its status. If there is no response at all, or the client response has no valid status line, the
  exchange is in the archive but not in the index.
- The offsets are those of the `.warc.zst`. If you decompress the file, build a new index for it.
- Requests other than `GET` have `__wb_method=<method>` in their key, as pywb does it.
- Request bodies are never copied into the index.

**`json`**

| Field               | Default  | Meaning |
|---------------------|----------|---------|
| `enabled`           | `true`   | Write JSON lines |
| `output`            | `stdout` | `stdout`, or `file` for rotating files. Each file is written as `<file_prefix>-<millis>-<uuid>.jsonl.open` and renamed to `.jsonl` once finished, so a shipper that picks up `*.jsonl` never reads one still being written. A file left `.open` by a crash is sealed on the next start, minus a torn last line, whose record is written again |
| `output_dir`        | `/json`  | With `output: file`: directory the files are written to |
| `file_prefix`       | `r7`     | With `output: file`: filename prefix |
| `max_file_size`     | `256mb`  | With `output: file`: roll to a new file once the current one reaches this size (at least `64kb`). Supports `b`, `kb`, `mb`, `gb` |
| `max_file_age`      | `15m`    | With `output: file`: roll to a new file once the current one is this old, even with little traffic. Supports `ms`, `s`, `m`, `h`, `d` |
| `bodies`            | `none`   | Where a captured body goes when no WARC record stores it. `none`: nowhere, payloads stay out of the log, and `body_bytes` and the checksums still show there was a body. `inline`: into the line, base64 encoded. `files`: into [body files](#body-files), with a `body_ref` on the line |
| `body_files`        |          | With `bodies: files`: where the bodies go; see below |

#### Body files

Use body files when the JSON lines already go to a store such as ClickHouse. The line has every header
and timing, so the body is all that's left to keep, and this is the compact way to do it.

Each body is one Zstandard frame, appended to rotating `<file_prefix>-<millis>-<uuid>.bodies.zst`
files. The JSON line is the index: `body_ref` on each client leg has the file, the offset and the
length. Read `length` bytes at `offset`, decompress them with `zstd -d`, and compare the result with
the leg's `checksum`. `zstd -d` on a whole file gives you every body in it, back to back.

- **A body is stored once per file.** If the file already has a body with the same SHA-256, the line
  points at that copy. A new file starts fresh, so a pointer never leads to an older file.
- **A failed line leaves no stray bodies in files.** Bodies are written before the line. If the line fails with
  `output: file`, they are taken back first. On standard output they stay, for
  the same reason as [above](#3-the-tailer), and the retry points at them if it writes to the same
  file.
- **Files are sealed like the other outputs.** A file is written as `.bodies.zst.open`, then
  fsync'd and renamed on roll by size or age. A line names the file by its sealed name while it
  may still be open, for up to `max_file_age`; a reader that does not find the file may read
  `<name>.open` at the same offset, since a frame a delivered line points at is never rewritten.
  After a crash the open file is cut back to its last whole frame and sealed on the next start.
- **It can't be combined with WARC files that store bodies**, because every body would already be
  there. `json.bodies: files` with `warc.enabled: true` and `warc.bodies: true` is refused at startup.
  WARC with `bodies: false` works.

The tailer does not delete body files. Use a scheduled job, or the lifecycle rule of the bucket you
ship them to, and expire the JSON rows that point into them at the same age.

**`json.body_files`**

| Field                 | Default   | Meaning |
|-----------------------|-----------|---------|
| `output_dir`          | `/bodies` | Directory the files are written to |
| `file_prefix`         | `r7`      | Filename prefix |
| `max_file_size`       | `1gb`     | Roll to a new file once the current one reaches this size (at least `64kb`). Supports `b`, `kb`, `mb`, `gb` |
| `max_file_age`        | `15m`     | Roll to a new file once the current one is this old, even with little traffic. Supports `ms`, `s`, `m`, `h`, `d` |
| `zstd_level`          | `3`       | Zstandard compression level (1-22), applied per body. For one body at a time a higher level gains little |
| `dedup_cache_entries` | `100000`  | How many body digests of the current file are remembered for storing a repeated body once |

### The JSON line

The output is [JSON Lines](https://jsonlines.org/): one compact JSON object per exchange, one per
line, in UTF-8. This is a proxied `GET` with its headers journaled and `exchanges: all`, formatted for
reading:

```json
{
  "request_id": "1pFJWFSJz5Wnj7NL",
  "route_id": "items",
  "start": "2026-10-01T12:00:00.000120Z",
  "end": "2026-10-01T12:00:00.004410Z",
  "duration": 0.004290,
  "remote_address": "10.0.0.7",
  "remote_address_source": "SOCKET",
  "client_request": {
    "level": "HEADERS", "method": "GET", "path": "/items", "query": "page=fp:b9ZtS0R2qzY", "protocol": "HTTP/1.1",
    "headers": {"host": ["api.example.com"]}, "header_bytes": 142, "body_bytes": 0
  },
  "upstream_request": {
    "level": "HEADERS", "method": "GET", "path": "/v1/items", "query": "page=fp:b9ZtS0R2qzY", "protocol": "HTTP/1.1",
    "targets": ["http://backend:8080"], "headers": {"host": ["backend:8080"]}
  },
  "upstream_response": {
    "level": "HEADERS", "protocol": "HTTP/1.1", "status": 200, "reason": "OK",
    "headers": {"content-type": ["application/json"]},
    "start": "2026-10-01T12:00:00.000300Z", "first_byte": "2026-10-01T12:00:00.004100Z",
    "end": "2026-10-01T12:00:00.004380Z", "duration": 0.004080
  },
  "client_response": {
    "level": "HEADERS", "protocol": "HTTP/1.1", "status": 200, "reason": "OK",
    "headers": {"content-type": ["application/json"]}, "header_bytes": 98, "body_bytes": 1274
  },
  "warc": {"file": "r7-1759320000000-6f1c….warc.zst", "offset": 48211, "length": 1873}
}
```

The rules every field follows:

- A field with no value is left out, never written as `null`. Without an end event
  (`incomplete` is `TIMED_OUT`, `CAPACITY_EVICTED` or `SHUTDOWN`), timing, status and sizes are
  unknown, and are left out rather than written as zero.
- Timestamps are RFC 3339 in UTC with microseconds. Durations are seconds, as a number with six
  decimals.
- Header and attribute values are always arrays of strings, in the order they were sent or set,
  so a header sent once and one sent twice have the same type. The names come in the order they
  were first sent or set. Values outside the
  [safe lists](#redacted-header-and-query-parameter-values) are fingerprints.
- Enumerated values are upper case.
- IPv6 addresses are in their canonical form ([RFC 5952](https://www.rfc-editor.org/rfc/rfc5952)):
  `2001:db8::1`, never `2001:db8:0:0:0:0:0:1`. So are those r7 adds to `X-Forwarded-For` and
  writes in WARC records.

Fields of the exchange:

| Field | Type | Present |
|---|---|---|
| `request_id` | string | Always |
| `incomplete` | string | Only when the record is not a complete exchange: `NO_START_EVENT`, `NO_STATUS`, `TIMED_OUT`, `CAPACITY_EVICTED` or `SHUTDOWN` |
| `route_id` | string | With an end event, when the exchange matched a route; unrouted requests that are journaled have `<unrouted>` |
| `start` | timestamp | With an end event: when the gateway received the request |
| `end` | timestamp | With an end event: when the response to the client finished |
| `duration` | number | With an end event: `end` minus `start`, in seconds |
| `remote_address` | string | When known: the client address |
| `remote_address_source` | string | Where it came from: `SOCKET`, `X_FORWARDED_FOR` or `X_REAL_IP`; `UNKNOWN`, without `remote_address`, when a [trusted proxy](config.md#limits-configuration-limits) names an address r7 cannot read |
| `identity` | object | When an auth filter verified the caller: who they are, in plain text; see [The caller's identity](#the-callers-identity) |
| `identity.scheme` | string | `basic` for [`BasicAuth`](config.md#basicauth), `jwt` for [`JwtAuth`](config.md#jwtauth), `client_credentials` for [`ClientCredentials`](config.md#clientcredentials), or the scheme a plugin sets |
| `identity.issuer` | string | When the scheme has one: a token's `iss`. In Keycloak, the realm is its last path segment |
| `identity.subject` | string | The `BasicAuth` username, or a token's `sub` |
| `identity.username` | string | When known: the `BasicAuth` username, the token's `username_claim`, or for `ClientCredentials` the token's `client_id`, else `azp`, else the Basic client id |
| `client_request` | object | Always: the request from the client |
| `upstream_request` | object | When the request was proxied: the request head r7 built for the last target tried, with the target's path, `Host`, the `X-Forwarded-*` headers and framing r7 set. When no connection to that target could be made, it is the head r7 would have sent, and `upstream_response` has no status line |
| `upstream_response` | object | When the request was proxied: the upstream's response, and the round trip's timing. When no upstream sent a response head (a refused connect, a timeout or a protocol error before one), it holds only the timing, at level `NONE`: r7's own `502`, `503` or `504` is recorded in `client_response`, never as the upstream's |
| `client_response` | object | Always: the response to the client |
| `attributes` | object of string arrays | With an end event, when the gateway recorded attributes other than the route and targets, such as `gateway.fallback.id`, `gateway.unrouted.reason`, `gateway.shortcircuit.name` and `gateway.journal.rule` |
| `warc` | object | When a WARC file holds the exchange |
| `warc.file` | string | The sealed WARC file's name |
| `warc.offset` | number | Byte offset of the exchange's first record in that file |
| `warc.length` | number | Compressed length of all the exchange's records: read `length` bytes at `offset` and decompress them with `zstd -d` |

Fields of the four leg objects (`client_request`, `upstream_request`, `upstream_response`, `client_response`):

| Field | Type | Legs | Present |
|---|---|---|---|
| `level` | string | all | Always: the journal level of that leg, `NONE`, `METADATA`, `HEADERS` or `FULL`. `NONE` also with `head_missing` |
| `head_missing` | boolean | all but `client_request` | Only when the gateway journaled this head and the tailer did not find it, as after a power loss. If both response heads are gone and there was no body at `FULL`, nothing says they were journaled, and neither has this. A lost request from the client is `incomplete` instead |
| `method` | string | requests | When the request line was journaled |
| `path` | string | requests | When the request line was journaled; a malformed request line is kept whole here |
| `query` | string | requests | When the request line has a query string |
| `protocol` | string | all | When the start line was journaled |
| `status` | number | responses | `client_response`: with an end event, at every level. `upstream_response`: when the status line was journaled |
| `reason` | string | responses | When the status has a registered reason phrase. r7 writes the phrase registered for the code, not the one the upstream sent, and none for an unregistered code |
| `targets` | array of strings | `upstream_request` | With an end event: the upstream URLs tried, in order. When the last one answered, its response is the one in `upstream_response`; when none did, `upstream_response` has no status line and `client_response` holds r7's own `502`, `503` or `504` |
| `headers` | object of string arrays | all | At `HEADERS` and `FULL`, when there are any |
| `header_bytes` | number | client legs | With an end event: bytes of the head on the wire |
| `body_bytes` | number | client legs | With an end event: bytes of the body on the wire, whether or not it was capped |
| `body_truncated` | boolean | client legs | Only when the journal kept just the body's first [`truncate_body_at`](#capping-bodies) bytes: `body` and `checksum` cover that prefix |
| `body` | string | client legs | With `bodies: inline`, at `FULL`, when there is a body and no WARC record stores it: base64 |
| `body_ref` | object | client legs | With `bodies: files`, at `FULL`, when there is a body and no WARC record stores it: where its [body file](#body-files) holds it |
| `body_ref.file` | string | client legs | The sealed body file's name |
| `body_ref.offset` | number | client legs | Byte offset of the body's Zstandard frame in that file |
| `body_ref.length` | number | client legs | Compressed length of the frame: read `length` bytes at `offset` and decompress them with `zstd -d` |
| `checksum` | string | client legs | At `FULL`, when there is a body: the CRC32C the gateway recorded over the bytes it journaled, as `crc32c:` and eight hex digits |
| `observed_checksum` | string | client legs | Only when the body read back does not match `checksum`: a part of it is lost or damaged |
| `body_missing` | boolean | client legs | Only when there is a `checksum` and none of the body was found |
| `start` | timestamp | `upstream_response` | With an end event: when the request to the upstream started |
| `first_byte` | timestamp | `upstream_response` | With an end event, when the upstream answered: when its response head had been read |
| `end` | timestamp | `upstream_response` | With an end event, when the upstream's response was read to its end; not for a failed relay or a WebSocket tunnel |
| `duration` | number | `upstream_response` | With `end`: `end` minus `start`, in seconds |

Ignore fields you don't know. New ones will come.

#### The caller's identity

When an auth filter verified the caller, the line carries who they are, in plain text:

```json
"identity": {"scheme": "jwt", "issuer": "https://auth.example.com/realms/acme",
             "subject": "6f1c2b8e-4d3a-4f0e-9a51-2c7d8e9f0a1b", "username": "alice"}
```

Who made the request is the first question you ask an audit record. So the identity is recorded as it
is, like the client address, and not as a fingerprint. The credentials are not: the value of the
`Authorization` header is fingerprinted. That holds as long as you don't put it on the safe list, so
keep every header that carries credentials off it. If two filters on a route set the identity,
the last one wins.

### Other layouts

Each of these is a complete `tailer.yaml`. What it leaves out keeps its default.

Archive every exchange, with a CDXJ index, so that every complete exchange's JSON line has a `warc`
pointer:

```yaml title="tailer.yaml"
warc:
  exchanges: all
  cdxj_index: true
```

Write the JSON to rotating files instead of standard output:

```yaml title="tailer.yaml"
json:
  output: file
  output_dir: /json
  max_file_age: 5m
```

JSON lines only, with the bodies in them:

```yaml title="tailer.yaml"
warc:
  enabled: false
json:
  bodies: inline
```

JSON lines to files, bodies to body files, no WARC archive:

```yaml title="tailer.yaml"
warc:
  enabled: false
json:
  output: file
  bodies: files
  body_files:
    output_dir: /bodies
```

## 4. Retention

The gateway deletes its own journals. It keeps a segment until every tailer you list has read it,
however long that takes, unless you also set a `ttl`:

```yaml title="server.yaml"
storage:
  retention:
    tailers:
      - /checkpoints
```

| Setting | Default | Meaning |
|---|---|---|
| `tailers` | none | The checkpoint directories of the tailers that must all be done with a segment before it is deleted. A segment is done for a tailer when its checkpoint file says it was read to the end and everything in it delivered, and the tailer does not need it to rebuild an exchange still open. The gateway mounts them read-only and writes nothing there. |
| `min_age` | `1h` | How old a segment must be before it is deleted because the tailers are done with it. A tailer counts a segment as done once its output reached the OS, not the disk; keep this above the tailers' `max_file_age` (15 minutes by default), after which their output files are fsync'd, so a power loss cannot take both copies. |
| `ttl` | none | Deletes a segment once it is older than this, **read or not**. Only with this set does the gateway delete what a tailer has not read, or what recovery quarantined (`*.corrupt`). With `tailers` listed, the log has a warning for each one deleted unread. |

If you set neither `tailers` nor `ttl`, nothing is deleted, and the gateway logs a warning about it
when it starts.

**When a tailer stops**, its segments are kept until it runs again or `ttl` deletes them. Without a
`ttl` the disk fills up:

1. The gateway's health turns to `WARN` when the disk has less room than two more segments per shard.
   You see it in `/health`, `/metrics`, the dashboard and the log.
2. When the disk is full, the gateway fails the exchanges it can't record. The client gets a `503`
   before the upstream is asked, or a `500` when only the response was to be journaled
   ([Paths](config.md#paths)). This lasts until the gateway restarts with room again.

Alert on `r7_gateway_health`, and size the disk for the longest time a tailer may be down.

The gateway looks for segments to delete every minute, or more often if `ttl` is shorter than that.
It also looks at startup, before it opens the journal, so a restart makes room on a full disk if there
are segments it may delete. If a tailer has not read them and you have no `ttl`, there are none, and you
have to free or add space before you restart. The dashboard shows how many segments it has deleted and when it last looked. If something stops it, such
as a checkpoint it can't read, the reason is in the log and in `journaling.retention.problem` of the
status JSON.

**Example Docker Compose integration:**

```yaml title="docker-compose.yaml"
services:
  r7-api:
    image: ghcr.io/ethlo/r7:1.0.0-beta.5
    environment:
      R7_FINGERPRINT_KEY: ${R7_FINGERPRINT_KEY:?set it in .env}
    volumes:
      - ./config:/app/config:ro                 # routes.yaml, and server.yaml with storage.retention
      - r7-journals:/journals:rw                # the only container that writes or deletes there
      - r7-tailer-checkpoints:/checkpoints:ro   # read to learn what the tailer is done with

  r7-tailer:
    image: ghcr.io/ethlo/r7:1.0.0-beta.5
    command: ["tail"]
    volumes:
      - ./config/tailer.yaml:/app/config/tailer.yaml:ro
      - r7-journals:/journals:ro                # reads only
      - r7-warc:/warc:rw
      - r7-tailer-checkpoints:/checkpoints:rw   # its own progress

volumes:
  r7-journals:
  r7-warc:
  r7-tailer-checkpoints:
```

**Who writes what.** Each component writes only its own files, and the mounts enforce it:

| | `r7-journals` | a tailer's checkpoints | a tailer's output |
| --- | --- | --- | --- |
| gateway | writes and deletes (segments, `.seq`, `.ctl`, `gateway.lock`) | reads | — |
| tailer | reads | writes its own | writes its own |

The gateway only reads the tailer's checkpoints to see what is done. Anything short of "done" there
leaves the segment in place, until `ttl` if you set one.

## 5. Where the data goes next

The JSON lines go to any log shipper and on to ClickHouse, Loki or an OpenTelemetry backend; the
WARC files go to any WARC reader. [Where r7 fits](where-r7-fits.md) shows how, with a minimal
configuration for each.
