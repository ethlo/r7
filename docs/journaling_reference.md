# Tailer and record reference

Look up a `tailer.yaml` setting or a field of the record here. How to turn journaling on, choose what to
record and find an exchange is in [Journaling](journaling.md).

## `tailer.yaml` { #tailer }

The tailer reads `tailer.yaml` from the directory it starts in, `/app/config` in the image, or the file named in the `R7_TAILER_CONFIG` environment
variable. Without one it uses the defaults below. Sizes take `kb`, `mb` and `gb`, and times take `ms`,
`s`, `m`, `h` and `d`. `${VAR:default}` works as in `routes.yaml`.

| Setting | Default | Meaning |
|---|---|---|
| `journal_dir` | `/journals` | Where the gateway's journals are. Mount it read-only |
| `checkpoint_dir` | `/checkpoints` | Where the tailer keeps its progress. Give it a volume of its own, and let the gateway read it |
| `poll_interval` | `1s` | How often to look for new entries when the journals are on another host. On the same host the tailer sees them at once |

You can turn off one of the two outputs, but not both.

### `warc`: the archive { #warc }

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Write WARC files |
| `exchanges` | `with_body` | `with_body` archives complete exchanges with a recorded body, `all` every complete exchange |
| `bodies` | `true` | Store the bodies. With `false` you get the headers only, and `json.bodies` decides where the bodies go |
| `output_dir` | `/warc` | Where the files go |
| `file_prefix` | `r7` | What file names start with |
| `max_file_size` | `1gb` | Start a new file at this size |
| `max_file_age` | `15m` | Start a new file at this age |
| `zstd_level` | `9` | Compression, 1 to 22 |
| `dedup_cache_entries` | `100000` | How many bodies to remember, so that a repeated body is stored once |
| `cdxj_index` | `false` | Write an index next to each file, see below |

What is in the files is in [The WARC profile](warc.md).

With `cdxj_index: true` you can find an exchange by URL and time without reading the whole archive. Each
finished `.warc.zst` gets a `.cdxj` file in the format [pywb](https://github.com/webrecorder/pywb) and
OutbackCDX read. An exchange without a response is not in the index. The positions are those of the
compressed file, so if your reader needs plain WARC, decompress the file with `zstd -d` and build a new
index.

### `json`: the JSON lines { #json }

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Write JSON lines |
| `output` | `stdout` | `stdout` or `file`. A file is named `.jsonl.open` until it is finished, and then `.jsonl` |
| `output_dir` | `/json` | Where the files go |
| `file_prefix` | `r7` | What file names start with |
| `max_file_size` | `256mb` | Start a new file at this size |
| `max_file_age` | `15m` | Start a new file at this age |
| `bodies` | `none` | Where a body goes when it is not in the archive: `none` drops it, `inline` puts it in the line as base64, `files` puts it in body files |
| `body_files` | | Settings for `bodies: files`, see below |

If you set `warc.bodies: false` and leave `json.bodies` at `none`, no body is stored anywhere.

Count on the JSON lines at least once: after a crash or a failed write you can get the same exchange
twice. Deduplicate on `request_id`.

### Body files { #body-files }

Use body files when the JSON lines go to a database such as ClickHouse, and you want the bodies stored
compactly beside it. They replace the archive's bodies, so set `warc.enabled` or `warc.bodies` to `false`.

```yaml title="tailer.yaml"
warc:
  enabled: false
json:
  output: file
  bodies: files
  body_files:
    output_dir: /bodies
```

The line's `body_ref` says where the body is. Read `length` bytes at `offset` and decompress them with
`zstd -d`. If you don't find the file, look for the same name with `.open` at the end.

| Setting | Default | Meaning |
|---|---|---|
| `output_dir` | `/bodies` | Where the files go |
| `file_prefix` | `r7` | What file names start with |
| `max_file_size` | `1gb` | Start a new file at this size |
| `max_file_age` | `15m` | Start a new file at this age |
| `zstd_level` | `3` | Compression, 1 to 22 |
| `dedup_cache_entries` | `100000` | How many bodies to remember, so that a repeated body is stored once per file |

The tailer never deletes body files. Expire them together with the JSON lines that point to them.

## The JSON line { #the-json-line }

One JSON object per exchange, one per line. This is a proxied `GET` recorded at `HEADERS`, formatted for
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

- A field without a value is left out. It is never `null`.
- Times are UTC, and durations are in seconds.
- Header values are always lists, also when the header was sent once. `Vary` and `vary` are one
  header.
- A header value that isn't valid UTF-8 is read as ISO-8859-1.
- Values that may be secrets are [fingerprints](journaling.md#redacted-header-and-query-parameter-values).
- New fields will come, so ignore the ones you don't know.

The exchange:

| Field | Type | Meaning |
|---|---|---|
| `request_id` | string | The id of the exchange, the same as in the archive |
| `incomplete` | string | Only when part of the exchange is missing, for instance because the gateway was stopped halfway: `NO_START_EVENT`, `NO_STATUS`, `TIMED_OUT`, `CAPACITY_EVICTED` or `SHUTDOWN`. Times, status and sizes may be missing then |
| `route_id` | string | The route that matched, or `<unrouted>` |
| `start`, `end` | timestamp | When r7 received the request, and when the client had the whole response |
| `duration` | number | The time between them |
| `remote_address` | string | The client's address |
| `remote_address_source` | string | Where the address came from: `SOCKET`, `X_FORWARDED_FOR`, `X_REAL_IP`, or `UNKNOWN` when a [trusted proxy](server.md#limits-configuration-limits) sent one r7 can't read |
| `identity` | object | Who the caller is, see below |
| `client_request` | object | The request from the client |
| `upstream_request` | object | The request r7 made for your service, if there was one to ask. If no connection could be made, it was never sent |
| `upstream_response` | object | What your service answered. If it never answered, this has no `status`, and the `502`, `503` or `504` in `client_response` is r7's own |
| `client_response` | object | The response to the client |
| `attributes` | object of string lists | What else r7 noted, such as the journal rule that applied (`gateway.journal.rule`), the fallback used (`gateway.fallback.id`) or why no route was chosen (`gateway.unrouted.reason`) |
| `warc` | object | Where the exchange is in the archive: `file`, `offset` and `length`. See [Find an exchange](journaling.md#find-an-exchange) |

The two requests and the two responses:

| Field | Type | In | Meaning |
|---|---|---|---|
| `level` | string | all | How much was recorded: `NONE`, `METADATA`, `HEADERS` or `FULL`. Also `NONE` with `head_missing` |
| `head_missing` | boolean | all but `client_request` | Only when this was recorded and is lost, as after a power loss. If both responses are lost and no response body was recorded, neither has it. A lost `client_request` makes the line `incomplete` instead |
| `method`, `path`, `query` | string | requests | The request line |
| `protocol` | string | all | Such as `HTTP/1.1` |
| `status` | number | responses | The status code |
| `reason` | string | responses | The standard phrase for the code, not the one your service sent |
| `targets` | list of strings | `upstream_request` | The upstream URLs r7 tried, in order |
| `headers` | object of string lists | all | At `HEADERS` and `FULL` |
| `header_bytes`, `body_bytes` | number | client | Size on the wire |
| `body_truncated` | boolean | client | Only the first [`truncate_body_at`](journaling.md#capping-bodies) bytes were kept |
| `body` | string | client | With `bodies: inline`: the body in base64 |
| `body_ref` | object | client | With `bodies: files`: `file`, `offset` and `length` of the body |
| `checksum` | string | client | At `FULL`: the CRC32C of the recorded body |
| `observed_checksum` | string | client | Only when the body was damaged on disk, and no longer matches `checksum` |
| `body_missing` | boolean | client | Only when there is a `checksum` and none of the body was found |
| `start`, `first_byte`, `end` | timestamp | `upstream_response` | When r7 started the call, when the response head was in, and when the body was |
| `duration` | number | `upstream_response` | The time from `start` to `end` |

"Client" is `client_request` and `client_response`.

### The caller's identity { #the-callers-identity }

When an auth filter has verified the caller, the line says who it is:

```json
"identity": {"scheme": "jwt", "issuer": "https://auth.example.com/realms/acme",
             "subject": "6f1c2b8e-4d3a-4f0e-9a51-2c7d8e9f0a1b", "username": "alice"}
```

It is in plain text, because who made the request is the first thing you ask of an audit record. The
credentials are fingerprinted.

| Field | Meaning |
|---|---|
| `scheme` | `basic`, `jwt` or `client_credentials`, or what your own filter sets |
| `issuer` | The token's `iss` |
| `subject` | The token's `sub`, or the `BasicAuth` user name |
| `username` | The token's [`username_claim`](config.md#jwtauth), the `BasicAuth` user name, or the client id |
