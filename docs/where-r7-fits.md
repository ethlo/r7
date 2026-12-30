# Where r7 fits

r7 adds a record of the exchanges you choose to journal to your stack, and you keep the tools you have. What comes out of
it is WARC, JSON lines and Prometheus metrics, and they already read those.

```mermaid
flowchart LR
    client([Clients]) --> gw[r7 gateway]
    gw --> up([Your services])
    gw -- journal --> tailer[r7 tailer]
    tailer --> warc[(WARC files)]
    tailer --> json[(JSON lines)]
    warc --> replay[pywb, OutbackCDX,<br>any WARC reader]
    json --> ship[OpenTelemetry Collector,<br>Vector, Fluent Bit, Promtail]
    ship --> store[(ClickHouse, Loki,<br>any OTLP backend)]
    store --> grafana[Grafana]
    prom[Prometheus] -- scrapes /metrics --> gw
    prom --> grafana
```

| What | Format | Specified in | For |
| --- | --- | --- | --- |
| Every exchange, as evidence | WARC 1.1, one Zstandard frame per record | [The WARC profile](warc.md) | Archiving, forensics, replay |
| Every exchange, as a log line | JSON Lines | [The JSON line](journaling_reference.md#the-json-line) | Search, dashboards, alerting |
| The gateway's own health | Prometheus text, `/health`, `/ready` | [Metrics](config.md#metrics) | Monitoring, liveness probes |

The JSON line and the WARC records have the same request id. When a WARC file has the exchange, the
JSON line also has the file, offset and length, so a hit in any of the tools below takes you straight
to the archived exchange. [`warc.exchanges`](journaling_reference.md#warc) decides which exchanges are
archived.

The snippets on this page are the smallest configuration that works with each tool, with the version
they were written against. For the rest, read the tool's own documentation.

## Logs: the JSON lines

The tailer writes one JSON object per exchange, to standard output or to rotating files
(`json.output: file`). A file is named `.jsonl.open` until it is finished, so a shipper that reads
`*.jsonl` never sees half a file.

Get two settings right, whichever shipper you use:

- **Keep the read position on persistent storage.** Otherwise a restart reads the files again and you
  get every exchange twice.
- **Set the line limit high enough for a whole exchange.** Shippers split or drop a longer line, and a
  split line is no longer JSON. With `json.bodies: inline` both bodies can be in one line, base64
  encoded, which makes them a third larger. The headers, timings and JSON escaping come on top. Measure
  your longest line and leave headroom above it.

### OpenTelemetry Collector

The [`filelog`](https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/main/receiver/filelogreceiver)
receiver reads the files and sends the exchanges as OTLP logs to any backend that takes them. Written
against `otelcol-contrib` 0.162:

<!-- docs-check: skip -->
```yaml
extensions:
  file_storage:
    directory: /var/lib/otelcol/storage   # a persistent volume
    create_directory: true

receivers:
  filelog:
    include: [/json/*.jsonl]
    start_at: beginning
    storage: file_storage
    max_log_size: 16MiB
    operators:
      - type: json_parser
        timestamp:
          parse_from: attributes.start
          layout_type: gotime
          layout: "2006-01-02T15:04:05.999999Z07:00"

exporters:
  otlphttp:
    endpoint: http://your-backend:4318

service:
  extensions: [file_storage]
  pipelines:
    logs:
      receivers: [filelog]
      exporters: [otlphttp]
```

### Vector into ClickHouse

[Vector](https://vector.dev/docs/) reads the files and posts the lines to ClickHouse as they are.
Don't parse the JSON in Vector: it is most of the CPU per line, and ClickHouse does it anyway
(`FORMAT JSONEachRow`).

Vector's `data_dir` has the read positions, so it must be persistent. With acknowledgements on, a
position only moves when ClickHouse has taken the batch. A restart then reads again from the files,
and a memory buffer is enough. Written against Vector 0.59:

<!-- docs-check: skip -->
```yaml
sources:
  r7:
    type: file
    include: [/json/*.jsonl]
    read_from: beginning
    max_line_bytes: 16777216

sinks:
  clickhouse:
    type: http
    inputs: [r7]
    uri: "http://clickhouse:8123/?database=default&query=INSERT+INTO+r7_exchanges+FORMAT+JSONEachRow&input_format_skip_unknown_fields=1&date_time_input_format=best_effort&input_format_allow_errors_num=100"
    encoding:
      codec: text          # the line exactly as the tailer wrote it
    framing:
      method: newline_delimited
    batch:
      timeout_secs: 5
    buffer:
      type: memory
      when_full: block
    acknowledgements:
      enabled: true
```

`input_format_allow_errors_num` stops one bad line from failing its whole batch. The tailer only writes
whole lines, so it should never be needed.

This is a table for it, written against ClickHouse 26.8. Each leg goes in a `JSON` column, so you query
a field such as `client_response.status` by its path. An exchange that is not whole has
`incomplete`, so filter on that. If the journal has no end for it, it also lacks `start`, `duration` and
`route_id`, and those columns stay empty rather than look like a real zero:

```sql
CREATE TABLE r7_exchanges
(
    request_id        String,
    incomplete        LowCardinality(Nullable(String)),
    route_id          LowCardinality(String),
    start             Nullable(DateTime64(6, 'UTC')),
    duration          Nullable(Float64),
    remote_address    String,
    client_request    JSON,
    upstream_request  JSON,
    upstream_response JSON,
    client_response   JSON,
    warc              JSON
)
ENGINE = MergeTree
ORDER BY (route_id, ifNull(start, toDateTime64(0, 6, 'UTC')));
```

ClickHouse is the copy you query, and the WARC files are the archive. Keep the sealed `.jsonl` files for
as long as you may want to load a table again, because some fields are only in the JSON line, such as
`route_id` and `duration`.

If your current gateway already logs to a ClickHouse table, a materialized view can write the lines in
that table's shape, and your queries and dashboards keep working.
[`migrations/cloud-gateway`](https://github.com/ethlo/r7/tree/main/migrations/cloud-gateway) does it
for the `log` table of [cloud-gateway](https://github.com/ethlo/cloud-gateway).

### Loki and other shippers

Promtail, Fluent Bit and Docker's logging drivers read the tailer's standard output or the `.jsonl`
files like any other JSON log. In Grafana, LogQL's `json` parser turns the fields into labels:
`client_response.status` becomes `client_response_status`.

## The archive: the WARC files

The WARC files are for keeping and replaying exchanges. [The WARC profile](warc.md) describes what is
in them.

Set `cdxj_index: true` to find an exchange by URL and time without scanning the archive. The
index is in the format that [pywb](https://pywb.readthedocs.io/) and
[OutbackCDX](https://github.com/nla/outbackcdx) read. The offsets point into
the `.warc.zst` file as it is written, one Zstandard frame per record. So replay from
the index needs a reader with Zstandard support. For one without it, such as pywb, decompress the file
with `zstd -d` and build a new index.

r7 does not sign its records. If the archive has to hold up as evidence, put it on storage that nobody
can change afterwards, such as
[S3 Object Lock](https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html) in compliance
mode or another WORM store.

Copy a file when its `.warc.zst` appears. That rename is the seal: the `.cdxj` is already there, and
neither file is written again. Never copy a `.open` file, or a `.cdxj` without its `.warc.zst`, because
a restart rebuilds it.

## Monitoring: Prometheus

The management port has metrics for the gateway itself: responses per route and status code, latency
histograms (for routes with the `SimpleMetrics` filter), connections, journal space and component
status. The details of the traffic stay in the journal. Written against Prometheus 3.x:

<!-- docs-check: skip -->
```yaml
scrape_configs:
  - job_name: r7
    static_configs:
      - targets: ["r7:18888"]
```

The management port only answers a `Host` it knows. To scrape it by a DNS name such as `r7`, add the
name to `allowed_hosts`. The container images listen on every interface. If you run the binary
yourself, it listens on `127.0.0.1` until you set `management.host` or `R7_MANAGEMENT_HOST`:

```yaml title="server.yaml"
management:
  allowed_hosts: [r7]
```

In Kubernetes, use `/health` on the same port as the liveness probe. It turns `503` only when the
gateway's own housekeeping has stopped, never because an upstream is down. The JSON body has
the state in `health`: `OK`, `WARN` or `ERROR`. The `r7_gateway_health` metric has the same as a number:
`0`, `1` or `2`.
