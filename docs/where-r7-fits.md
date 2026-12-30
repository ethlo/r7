# Where r7 fits

r7 gives your stack a record of the traffic, and you keep the tools you have. This page has a small working
setup for each.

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

| You want to | Use | Format |
| --- | --- | --- |
| Search, build dashboards, get alerts | The JSON lines | [The JSON line](journaling_reference.md#the-json-line) |
| Keep evidence, replay traffic | The archive | [WARC](warc.md) |
| Know that the gateway is well | Prometheus, `/health`, `/ready` | [Metrics](config.md#metrics) |

A JSON line says where the full exchange is in the archive, so a hit in any of the tools below takes you
[straight to it](journaling.md#find-an-exchange).

## Logs: the JSON lines

The setups below read files, so set `json.output: file` in
[`tailer.yaml`](journaling.md#send-it-to-your-own-tools). Whichever tool you use:

- **Keep its read position on a persistent volume.** Otherwise you get every exchange twice after a
  restart.
- **Raise its limit for the length of a line.** Tools split or drop a line that is too long. If you put
  bodies in the line, a large body makes a very long one.

### OpenTelemetry Collector

This sends the exchanges as OTLP logs to any backend that takes them. Written for `otelcol-contrib` 0.162:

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

Vector posts the lines to ClickHouse as they are. Don't parse them in Vector: ClickHouse does it anyway, for
less CPU. Written for Vector 0.59, with its `data_dir` on a persistent volume:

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

And a table for it, written for ClickHouse 26.8. You query a field such as `client_response.status` by its
path:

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

Rows with `incomplete` set are exchanges that r7 only has part of, so filter them out of your statistics.

If you come from [cloud-gateway](https://github.com/ethlo/cloud-gateway), a
[ready-made view](https://github.com/ethlo/r7/tree/main/migrations/cloud-gateway) fills its `log` table, so
your queries and dashboards keep working.

### Loki and other shippers

Promtail, Fluent Bit and Docker's logging drivers read the tailer's standard output or the files like any
other JSON log. In Grafana, `client_response.status` becomes the label `client_response_status`.

## The archive: the WARC files

Copy a file to long-term storage when its name ends in `.warc.zst`. It is finished then, and never changes
again. Leave the `.open` files alone.

If the archive has to hold up as evidence, put it on storage that nobody can change afterwards, such as
[S3 Object Lock](https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html) in compliance
mode. r7 does not sign its records.

To find an exchange by URL and time, or to replay traffic with a tool such as
[pywb](https://pywb.readthedocs.io/), turn on the
[CDXJ index](journaling_reference.md#warc).

## Monitoring: Prometheus

r7 has metrics for responses per route and status, latency (on routes with the `SimpleMetrics` filter),
connections and journal space. Written for Prometheus 3.x:

<!-- docs-check: skip -->
```yaml
scrape_configs:
  - job_name: r7
    static_configs:
      - targets: ["r7:18888"]
```

The management port only answers names it knows, so add the one Prometheus uses:

```yaml title="server.yaml"
management:
  allowed_hosts: [r7]
```

Alert on `r7_gateway_health`: `0` is fine, `1` is a warning and `2` is an error.

In Kubernetes, use `/health` as the liveness probe and `/ready` as the readiness probe, on the same port.
`/health` stays `200` when one of your services is down, so r7 is not restarted for that.
