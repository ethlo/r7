# Configuration: server.yaml

`server.yaml` sets ports, limits and storage for the whole gateway. You don't need the file to start. Write only
what you want to change:

```yaml title="server.yaml"
limits:
  max_entity_size: 20MB
  trusted_proxies: [10.0.0.0/8]
storage:
  retention:
    tailers:
      - /checkpoints
```

**One thing is required: the fingerprint key.** Set it in the `R7_FINGERPRINT_KEY` environment variable, or as
[`fingerprint_key`](#journal-redaction-storagejournal_security). A change to `server.yaml` takes effect when you
restart r7.

## Put r7 in production

- **Put something that handles TLS in front**, such as Caddy, nginx or your cloud load balancer, and add its
  address to [`trusted_proxies`](#limits-configuration-limits). Without that, every client looks like the proxy.
- **Keep the management port private.** It has no login.
- **Delete old journals** with [`storage.retention`](journaling.md#4-retention).
- **Alert on** [`r7_gateway_health`](#metrics).

## Check the configuration before you deploy { #checking-a-configuration-before-it-ships }

Run this in CI. It makes the same checks as a start, and then exits:

```bash
docker run --rm --env-file .env \
  -v "$PWD/routes.yaml:/app/config/routes.yaml:ro" \
  ghcr.io/ethlo/r7:1.0.0-beta.6 --validate-only
```

It exits `0` when all is well. If not, it exits `1` and says what is wrong and where:

```text
routes.yaml:11:7: routes.api.filters[0].AddRequestHeader.name: 'name' is required
routes.yaml:11:7: routes.api.filters[0].AddRequestHeader.value: 'value' is required
routes.yaml: 2 errors
```

- **Your own plug-ins?** Use your own image, or their names are unknown.
- **No secrets in CI?** Give the variables any value that has the right form.

r7 looks for both files in the directory it starts in, `/app/config` in the image. `R7_ROUTES_CONFIG` and
`R7_SERVER_CONFIG` name other places.

## Port and connections: `server` { #server-configuration-server }

| Setting | Default | Meaning |
| --- | --- | --- |
| `host` | `0.0.0.0` | The address to listen on |
| `port` | `8888` | The port to listen on |
| `max_connections` | `20000` | Client connections at once. More have to wait. Keep it below the limit for open files |
| `idle_timeout` | `30s` | Closes a connection that nothing happens on. A quiet WebSocket has to ping more often than this |
| `backlog` | `1000` | How many new connections can wait, for each core |

## Limits: `limits` { #limits-configuration-limits }

| Setting | Default | Meaning |
| --- | --- | --- |
| `max_entity_size` | `2MB` | The largest request body. Raise it if your clients upload files. Larger gets `413` |
| `max_header_size` | `8KB` | The request line and all headers together |
| `max_header_count` | `50` | The number of headers |
| `trusted_proxies` | none | The addresses of the proxies in front of r7, such as `["10.0.0.0/8"]` |

`http.request_parse_timeout` is how long a client has to send its headers.

### What your service receives { #headers-forwarded-to-the-upstream }

r7 sets `X-Forwarded-For`, `-Proto`, `-Host`, `-Port` and `-Server`, and removes what a client sends of these and
similar headers, such as `X-Real-IP` and `X-Original-URL`. So your service can trust them.

From a proxy in `trusted_proxies`, r7 keeps `X-Forwarded-For` and `X-Forwarded-Proto` and adds to the first.

## Upstream connections: `proxy` { #upstream-connections }

| Setting | Default | Meaning |
| --- | --- | --- |
| `max_connections_per_target` | `4096` | Requests at once to one target |
| `max_queue_size` | `1000` | Requests that can wait when that is reached. More get `503` |
| `max_request_time` | `60s` | The longest wait for a response to start, all included. Then the answer is `504` |
| `ttl` | `30s` | How long an idle connection is kept. Keep it shorter than your service's own keep-alive |

**Your own CA:** r7 trusts the usual public certificates. Set `SSL_CERT_FILE` or `SSL_CERT_DIR` to use yours
instead.

WebSockets work without any setup.

## Dashboard, health and metrics: `management` { #management-configuration-management }

The management port has the dashboard, and the endpoints for your monitoring. It only reads, and it shows secrets
as `******`.

| Setting | Default | Meaning |
| --- | --- | --- |
| `host` | `127.0.0.1`, and `0.0.0.0` in the image | The address to listen on. `R7_MANAGEMENT_HOST` sets it too |
| `port` | `18888` | The port to listen on |
| `allowed_hosts` | none | The DNS names you reach it by. Other names get `421` |
| `max_connections` | `64` | Connections at once |
| `idle_timeout` | `30s` | Closes a connection that nothing happens on |
| `request_parse_timeout` | `2s` | How long a client has to send its headers |

**It has no login.** Publish it on a private network only. If others need it, put a proxy with a login in front.
Never route to it through the gateway port, because then everyone can read it.

### Health checks { #paths }

| Path | For | Answers `503` when |
| --- | --- | --- |
| `/health` | Liveness: should r7 be restarted? | r7 itself has hung |
| `/ready` | Readiness: should r7 get traffic? | That, or its health is `ERROR` |

Both say what is wrong:

```json
{"status":"UP","health":"ERROR","problems":[
  {"route":"orders","component":"CircuitBreaker","position":2,"health":"ERROR","detail":"Open since 2026-10-08T10:40:12Z"}]}
```

| Health | Because |
| --- | --- |
| `WARN` | Some targets of a service are down, the last edit of `routes.yaml` was rejected or the file can't be read, the journal's disk is almost full, or a `RateLimiter` has more clients than it can count |
| `ERROR` | All targets of a service are down, a circuit breaker is open, or the journal has stopped |

**Don't use `/ready` if all your replicas depend on the same service.** When it goes down, they all stop getting
traffic, for every route.

If the journal has stopped, see [what to do about a full disk](journaling.md#4-retention).

### Metrics { #metrics }

Prometheus reads `/metrics`. Start with these:

| Metric | Tells you |
| --- | --- |
| `r7_gateway_health` | `0` is fine, `1` is `WARN` and `2` is `ERROR`. Alert on this one |
| `r7_route_requests_total` | Responses to clients, by `route` and `code` |
| `r7_route_upstream_responses_total` | Responses from your services, by `route` and `code` |
| `r7_route_request_duration_seconds` | Response times, by `route` |
| `r7_journal_available_bytes` | Free disk space for the journal |

The `r7_route_*` metrics need the [`SimpleMetrics`](config.md#simplemetrics) filter.

The rest:

| Metric | Tells you |
| --- | --- |
| `r7_route_active_requests`, `r7_route_active_websockets` | What is going on right now, by `route` |
| `r7_route_journal_plain_bytes_total` | How much each route records, before compression |
| `r7_journal_bytes_total` | How much is written to disk, by `shard` |
| `r7_journal_segments_deleted_total` | Journals deleted by retention |
| `r7_unrouted_requests_total` | Requests no route matched |
| `r7_connections_active` | Open client connections |
| `r7_component_health`, `r7_component_value` | The state of each filter and service, and numbers they report |
| `r7_routes_config_rejected` | `1` when the last edit of `routes.yaml` was rejected |
| `r7_extension_blocked_total` | How often a [plug-in blocked a thread](extensibility.md#never-block-a-worker) |
| `r7_info`, `r7_start_time_seconds` | The version, and when r7 started |
| `r7_process_resident_bytes`, `r7_process_open_fds`, `r7_process_max_fds` | Memory and open files |

## Journal storage: `storage` { #storage-journaling-storage }

| Setting | Default | Meaning |
| --- | --- | --- |
| `work_dir` | `journals`, and `/journals` in the image | Where the journals are written. One directory for each gateway. `R7_JOURNAL_DIR` sets it too |
| `retention` | Nothing is deleted | When journals are deleted, see [Clean up](journaling.md#4-retention) |
| `retention.tailers` | none | The checkpoint directories of the tailers that must be done with a journal first |
| `retention.min_age` | `1h` | How old a journal must be, counted from its last entry |
| `retention.ttl` | none | Deletes journals older than this, read or not |
| `journal_security` | | What is recorded in plain text, see below |
| `compression`, `compression_level` | `zstd`, `1` | See [Compression](performance_tuning.md#journal-compression-compression-and-compression_level) |
| `shard_count` | One per CPU, 2 to 16 | See [Performance tuning](performance_tuning.md) |
| `shard_size` | `200MB` | The size of each journal file |
| `pre_fault` | `false` | Reserve the disk space for a file when it is created |

If the tailer runs as another user than the gateway, give them the same group.

### What is recorded in plain text: `journal_security` { #journal-redaction-storagejournal_security }

Every other header and query value is stored as a
[fingerprint](journaling.md#redacted-header-and-query-parameter-values).

| Setting | Meaning |
| --- | --- |
| `fingerprint_key` | **Required**, at least 32 characters. Taken from `R7_FINGERPRINT_KEY` if you leave it out |
| `safe_query_parameters` | Query parameters to record in plain text |
| `safe_query_parameters_case_sensitive` | `true` if `id` and `ID` are different in your API. Default `false` |
| `additional_safe_request_headers`, `additional_safe_response_headers` | Headers to add to the built-in list |
| `safe_request_headers`, `safe_response_headers` | Your own list in place of the built-in one. An empty list keeps the built-in one |

```yaml title="server.yaml"
storage:
  journal_security:
    safe_query_parameters: [page, sort]
    additional_safe_request_headers: [x-tenant-id]
```
