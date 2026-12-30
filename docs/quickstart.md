# Quickstart

Run r7 in front of a small echo server with Docker Compose, send it a request, and read back what
it recorded. It takes about five minutes.

## The files

Create a directory with two files:

```text
r7-quickstart/
├── docker-compose.yaml
└── routes.yaml
```

`docker-compose.yaml`:

```yaml title="docker-compose.yaml"
services:
  r7:
    image: ghcr.io/ethlo/r7:1.0.0-beta.5
    ports:
      - "9999:8888"              # the gateway
      - "127.0.0.1:19999:18888"  # the dashboard, on this machine only
    environment:
      # The key for the fingerprints r7 records in place of secrets
      R7_FINGERPRINT_KEY: ${R7_FINGERPRINT_KEY:?set it in .env}
    volumes:
      - ./routes.yaml:/app/config/routes.yaml:ro
      - r7-journals:/journals
    depends_on:
      - echo-server

  # Reads the journals and prints one JSON line per exchange; bodies go to WARC files.
  r7-tailer:
    image: ghcr.io/ethlo/r7:1.0.0-beta.5
    command: ["tail"]
    volumes:
      - r7-journals:/journals:ro
      - r7-warc:/warc:rw
      - r7-tailer-checkpoints:/checkpoints:rw

  echo-server:
    image: ealen/echo-server:latest
    environment:
      - PORT=8080

volumes:
  r7-journals:
  r7-warc:
  r7-tailer-checkpoints:
```

`routes.yaml` sends everything to the echo server and records every request and response in full:

```yaml title="routes.yaml"
filters:
  - AddCorrelationId
  - SimpleMetrics
routes:
  - id: quickstart-echo-route
    upstream:
      targets:
        - url: http://echo-server:8080
    match:
      - PathPrefix:
          prefix: /
    filters:
      - AddResponseHeader:
          name: X-Proxied-By
          value: Ethlo R7
    journal:
      request:
        level: FULL
      response:
        level: FULL
```

Then create the fingerprint key, once:

```bash
(umask 077; set -C; echo "R7_FINGERPRINT_KEY=$(openssl rand -base64 32)" > .env)
```

r7 puts [fingerprints](journaling.md#redacted-header-and-query-parameter-values) in the record in place of
values that may be secret, and it needs this key to make them. Keep the file, and keep it out of version
control.

## Send a request

```bash
docker compose up -d
curl -i http://localhost:9999/api/test
```

The echo server answers with the request it got, and r7 has added two headers to the response:

```http
HTTP/1.1 200 OK
content-type: application/json; charset=utf-8
content-length: 661
x-proxied-by: Ethlo R7
x-correlation-id: 1pFJWnCitjsM6hq6
```

The body shows what the upstream received. This is the `headers` part of it:

```json
{
  "host": "echo-server:8080",
  "user-agent": "curl/8.5.0",
  "accept": "*/*",
  "x-correlation-id": "1pFJWnCitjsM6hq6",
  "x-forwarded-for": "172.21.0.1",
  "x-forwarded-host": "localhost:9999",
  "x-forwarded-proto": "http"
}
```

The correlation id is also the `request_id` in the record, so a client can quote it to you. Open [http://localhost:19999](http://localhost:19999) to see the route, its traffic and its response
times.

## See what r7 recorded

Send a request with a secret in it:

```bash
curl -s -o /dev/null http://localhost:9999/api/orders -H "Cookie: session=my-secret-session"
```

The tailer prints one JSON line per exchange. Get the last one:

```bash
docker compose logs --no-log-prefix r7-tailer | grep '"request_id"' | tail -n 1
```

Shortened and formatted, it looks like this:

```json
{
  "request_id": "1pFJWFSJz5Wnj7NL",
  "route_id": "quickstart-echo-route",
  "duration": 0.002352,
  "client_request": {"method": "GET", "path": "/api/orders",
                     "headers": {"host": ["localhost:9999"], "cookie": ["fp:R5XU2m_VAik"]}},
  "client_response": {"status": 200, "headers": {"content-type": ["application/json; charset=utf-8"]}},
  "warc": {"file": "r7-1759320000000-6f1c….warc.zst", "offset": 48211, "length": 1873}
}
```

The cookie is stored as a fingerprint. The same value always gives the same one, so you can see which
requests carried it. `warc` says where the full record is, response body included. How to open it is in
[Find an exchange](journaling.md#find-an-exchange).

**Bodies are recorded as sent.** The echo server copies your headers into its response, so the session
value is in that body in plain text. On your own routes, use `FULL` only where you are allowed to keep the
payloads.

## Next steps

- **Set up journaling for real**, with old journals deleted: [Journaling](journaling.md).
- **Add your own routes and filters:** [Configuration](config.md).
- **Send the record to ClickHouse, Loki or OpenTelemetry:** [Where r7 fits](where-r7-fits.md).

Nothing in this setup deletes the journals, and the dashboard has no login. That is why the Compose file
publishes the dashboard on `127.0.0.1` only. Read
[Management Configuration](server.md#management-configuration-management) before you open it to others.
