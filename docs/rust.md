# The Rust image

r7 exists as a program for the JVM and as one written in Rust. Both read the same `routes.yaml`, `server.yaml` and
`tailer.yaml`, write the same journal, and give clients and upstreams the same answers and requests. A shared
corpus of configurations, raw requests and journals holds them to that in CI.

The Rust one starts faster, uses a fraction of the memory, and needs no JVM settings. It is one image, `ghcr.io/ethlo/r7`:

| | Rust | JVM |
|---|---|---|
| Gateway | `ghcr.io/ethlo/r7:main` | `ghcr.io/ethlo/r7-gateway:main` |
| Tailer | The same image, with the argument `tail` | `ghcr.io/ethlo/r7-tailer:main` |
| Retention | The gateway, by [`storage.retention`](journaling.md#in-the-rust-gateway) | `ghcr.io/ethlo/r7-reaper:main` |
| [Builder, for plug-ins](extensibility.md#building-the-image) | `ghcr.io/ethlo/r7-builder:main` | |

A release has the same version as tag on all of them. The images are for amd64 and arm64.

<!-- docs-check: skip -->
```yaml title="config/server.yaml"
storage:
  retention:
    tailers: [/checkpoints]   # a segment is deleted once the tailer has read it
```

```yaml title="docker-compose.yaml"
services:
  r7:
    image: ghcr.io/ethlo/r7:main
    environment:
      R7_FINGERPRINT_KEY: ${R7_FINGERPRINT_KEY}
    ports:
      - "8888:8888"
      - "127.0.0.1:18888:18888"
    volumes:
      - ./config:/app/config:ro
      - r7-journals:/journals
      - r7-checkpoints:/checkpoints:ro   # what the tailer is done with, for storage.retention.tailers

  r7-tailer:
    image: ghcr.io/ethlo/r7:main
    command: ["tail"]
    volumes:
      - ./config:/app/config:ro
      - r7-journals:/journals:ro
      - r7-checkpoints:/checkpoints
      - r7-warc:/warc

volumes:
  r7-journals:
  r7-checkpoints:
  r7-warc:
```

## Switching

1. **Move `tailers` and `min_age` from `reaper.yaml` to [`storage.retention`](journaling.md#in-the-rust-gateway) in
   `server.yaml`**, and take the reaper out. Its `journal_dir` and `poll_interval` have no place there. The gateway has no
   `ttl` unless you set one: it keeps a segment until the tailers have read it, where the reaper deletes it after 7 days.
   Move `ttl` too if you want segments deleted unread.
2. Check your configuration:

    ```bash
    docker run --rm -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY ghcr.io/ethlo/r7:main --validate-only
    docker run --rm -v "$PWD/config:/app/config:ro" ghcr.io/ethlo/r7:main tail --validate-only
    ```

3. Go through [what is different](#what-is-different).
4. Change the images, and give the tailer the command `tail`. If you list `tailers`, mount their checkpoint directories
   read-only on the gateway, as they were on the reaper. Other mounts, ports, environment variables, the user the image runs
   as (UID 65532) and the signals it stops on stay as they are.
   The image declares no volumes of its own, as the JVM ones do: whatever you had not mounted by name, such as the tailer's
   `/checkpoints` and `/warc`, needs a mount now, with what the old volume holds copied into it.
   It sets `R7_JOURNAL_DIR=/journals`, for the tailer too: a `tailer.yaml` that reads this variable no longer gets its own
   fallback.

To switch back, move the settings in `storage.retention` to `reaper.yaml` again, since the JVM gateway refuses them. **The
reaper deletes after 7 days, read or not, unless told otherwise**: if the journal has older segments that no tailer has read, set
a longer `ttl` before you start it. Then change the images and start the reaper.
A journal written by one is read by the other, and the tailers keep their progress in the same
checkpoint file, so each carries on where the other stopped. The gateway and the tailer can be switched one at a
time, in any order.

**Stop one gateway before you start the other on the same journal directory.** Two gateways never share a
[`work_dir`](config.md#storage-journaling-storage): the second one refuses to start, whichever kind each of them is.

## What is different

### Logging

The log goes to standard error, one line a message, with the time in UTC, the level, and the part of r7 it comes
from. `logback.xml` is not read. The environment variable `R7_LOG` says what is logged, for the gateway and
the tailer:

| `R7_LOG` | Logs |
|---|---|
| not set | `info` and above |
| `warn` | Warnings and errors only |
| `r7_server=warn` | The same for the gateway's request handling; the rest stays at `info` |
| `warn,my_plugin=debug` | Warnings and errors, and everything down to `debug` from the plug-in crate `my-plugin` |

The levels are `error`, `warn`, `info`, `debug` and `trace`. r7 itself uses the first three.

Nothing waits for the log to be written: if standard error is stuck, up to 1024 messages wait, the next are left
out, and a line says how many once it takes them again. The journal is not affected.

### Certificates of `https` upstreams

The gateway trusts the public authorities in Mozilla's list, which is part of the program. If your upstreams have
certificates from an authority of your own, name it:

| Variable | Value |
|---|---|
| `SSL_CERT_FILE` | A PEM file with one or more certificates |
| `SSL_CERT_DIR` | A directory of PEM files, or several separated by `:` |

What they name is trusted **in place of** the public list. To trust both, put both in the file. A JVM trust store
(`javax.net.ssl.trustStore`) is not read. The gateway does not start if a file named here cannot be read or holds no
certificate.

### HTTP/2

The Rust gateway speaks HTTP/1.1 to clients. A `server.yaml` with `http.enable_http2: true` is refused.

### Plug-ins

Jars are not loaded. A filter or predicate of your own is written in Rust and compiled into the gateway with the builder
image, which needs no Rust toolchain on your machine: see
[The Rust Gateway](extensibility.md#5-the-rust-gateway).

### The journal

The names of headers that clients and upstreams send are recorded in lower case, and those that the gateway or a filter
adds as they are written, such as `X-Correlation-Id`. The values of a repeated header stand together, in the order they
came. Names in HTTP are case-insensitive, but a query on the tailer's output that compares them exactly needs a look.

### Metrics

There is no `r7_jvm_*`. `r7_process_resident_bytes` is the memory the gateway holds. All other
[metrics](config.md#metrics) have the same names and labels.

### Regular expressions

Patterns are written as before, look-around, back-references and atomic or possessive groups included. A pattern without
those runs in time linear in its input, whatever the input. Use them only where nothing else does the job.

They mean what they mean to the JVM gateway, apart from rare corners: `(?i)` and `\b` know letters outside ASCII without
`(?u)` and `(?U)`, `$` is the very end of the text and not also the place before a last line break, and `\X`, `\N{…}`,
`\p{java…}`, `\p{In…}`, an `&&` with nothing after it, a blank inside an escape under `(?x)` (`\x 41`) and a reference to
a group the pattern does not have are refused at startup.

### Request parsing

HTTP is read by [hyper](https://hyper.rs), the HTTP library most Rust servers are built on. It differs from the JVM
gateway in a few requests that ordinary clients never send, each within what RFC 9112 allows:

| Request | JVM | Rust |
|---|---|---|
| `Content-Length` together with `Transfer-Encoding` | Refused | Framed by its chunks; the upstream never gets both |
| `Content-Length` twice with one value | Refused | Read as one |
| Chunk extensions and trailers | Refused | Read, and not forwarded |
| A bare line feed at the end of a line | Refused | Read as the end of the line |
| A fragment (`#…`) in the request target | Refused | Dropped |

What goes upstream is written anew by r7 in either gateway, so an upstream sees one canonical request whatever
the client sent.

## Tuning

The gateway runs one worker thread for each CPU it is given, and each serves many connections. There is nothing to set for
memory, garbage collection or start-up: `JAVA_TOOL_OPTIONS`, `R7_POLLER_MODE` and the AOT cache belong to the
JVM image.

Of [Performance tuning](performance_tuning.md):

- **[Journal storage](performance_tuning.md#journal-storage-shard_count-pre_fault-and-where-segments-live)**: the settings
  and the advice hold, including where to keep the journal and room for page cache in a container's memory limit.
  There is no fault-ahead thread, because the Rust gateway writes segments with ordinary writes and does not map them,
  so leave `pre_fault` off.
- **[Journal compression](performance_tuning.md#journal-compression-compression-and-compression_level)**: the settings and
  the advice hold. A crash while the disk holds the writer up loses about 128 KB of entries for each shard, not 64 KB, since
  up to two full stages wait for the writer. The writer also compresses the entries larger than a stage.
- **Pollers, start-up and garbage collection**: do not apply.
