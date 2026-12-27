# The Rust images

r7 exists as a program for the JVM and as one written in Rust. Both read the same `routes.yaml`, `server.yaml`,
`tailer.yaml` and `reaper.yaml`, write the same journal, and give clients and upstreams the same
answers and requests. A shared corpus of configurations, raw requests and journals holds them to that in CI.

The Rust images start faster, use a fraction of the memory, and need no JVM settings.

| Image | Rust | JVM |
|---|---|---|
| Gateway | `ghcr.io/ethlo/r7-gateway:main-rust` | `ghcr.io/ethlo/r7-gateway:main` |
| Tailer | `ghcr.io/ethlo/r7-tailer:main-rust` | `ghcr.io/ethlo/r7-tailer:main` |
| Reaper | `ghcr.io/ethlo/r7-reaper:main-rust` | `ghcr.io/ethlo/r7-reaper:main` |
| [Builder, for plug-ins](extensibility.md#building-the-image) | `ghcr.io/ethlo/r7-builder:main-rust` | |

A release has the same tag with `-rust` after the version. The images are for amd64 and arm64.

## Switching

1. Check your configuration against the Rust gateway:

    ```bash
    docker run --rm -v "$PWD/config:/app/config:ro" \
      -e R7_FINGERPRINT_KEY \
      ghcr.io/ethlo/r7-gateway:main-rust --validate-only
    ```

2. Go through [what is different](#what-is-different).
3. Change the image's tag. Mounts, ports, environment variables, the user the image runs as (UID 65532) and the
   signals it stops on stay as they are.

Switch back the same way. A journal written by one is read by the other, and the tailers keep their progress
in the same checkpoint file, so each carries on where the other stopped. The gateway, the tailer and the
reaper can be switched one at a time, in any order.

**Stop one gateway before you start the other on the same journal directory.** Two gateways never share a
`work_dir`. The Rust gateway refuses to start where another Rust gateway is running, but neither notices one of the
other kind.

## What is different

### Logging

The log goes to standard error, one line a message, with the time in UTC, the level, and the part of r7 it comes
from. `logback.xml` is not read. The environment variable `R7_LOG` says what is logged, for the gateway, the
tailer and the reaper:

| `R7_LOG` | Logs |
|---|---|
| not set | `info` and above |
| `warn` | Warnings and errors only |
| `r7_server=warn` | The same for the gateway's request handling; the rest stays at `info` |
| `warn,my_plugin=debug` | Warnings and errors, and everything down to `debug` from the plug-in crate `my-plugin` |

The levels are `error`, `warn`, `info`, `debug` and `trace`. r7 itself uses the first three.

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

Header names are recorded in lower case, and the values of a repeated header stand together, in the order they came.
Names in HTTP are case-insensitive, but a query on the tailer's output that compares them exactly needs a look.

### Metrics

There is no `r7_jvm_*`. `r7_process_resident_bytes` is the memory the gateway holds. All other
[metrics](config.md#metrics) have the same names and labels.

### Regular expressions

Patterns are written as before, look-around and back-references included. A pattern without those two runs in time
linear in its input, whatever the input. Use them only where nothing else does the job.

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
- **[Journal compression](performance_tuning.md#journal-compression-compression-and-compression_level)**: holds as it is.
- **Pollers, start-up and garbage collection**: do not apply.
