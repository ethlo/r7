# r7 gateway benchmarks

A reproducible suite for answering one question honestly: **what does it cost to
put r7 in the request path?**

Every cost this suite reports is relative: either to a baseline run in which the load
generator talks straight to the backend (the total cost of the hop, an upper bound), or to the
`passthrough` run (what a filter or a journal level adds; see "Two delta columns" below). An
absolute "r7 does N req/s" figure is close to meaningless: it describes the hardware, the
backend and the load generator as much as the gateway.

## Quick start

Numbers you intend to publish come from one command, on an x86_64 Linux host with systemd,
Docker and `build-essential libssl-dev`:

```bash
benchmark/bench.sh --check        # show the core layout and host state, change nothing
sudo benchmark/bench.sh --quick   # the whole pipeline with short runs
sudo benchmark/bench.sh           # the publishable profile (about 50 minutes)
sudo benchmark/bench.sh --local   # build and measure this checkout instead of the image
sudo benchmark/bench.sh --rust    # r7 against the Rust port (about 20 minutes)
```

`bench.sh` makes the run repeatable on any host:

1. **The published gateway.** By default it measures `ghcr.io/ethlo/r7-gateway:main`
   (`--image` picks another), resolved to its digest and recorded, so a later run can pull
   the same image even after the tag has moved. The image runs as shipped: its own JVM,
   flags and AOT cache, and the collector the JVM picks for the gateway's cores and memory
   (`--gc zgc` for ZGC), with host networking and the memory limit in
   `docker-compose.bench.yaml`. The collector each JVM ran is read from the running process
   and recorded as `gc_gateway` (and `gc_peer_cloud-gateway`) in `environment.txt`;
   cloud-gateway is given r7's collector by name, and the verdict fails if the two differ.
2. **A pinned toolchain.** wrk and wrk2 are built from pinned commits and the nginx backend
   image is pinned by digest, all in `benchmark/.cache/`; the host's own `wrk` is never used.
3. **A tuned host.** SMT and turbo off, `performance` governor, the sysctls below, and
   every other process on the host confined to housekeeping cores through systemd
   (`AllowedCPUs` on every top-level slice and `init.scope`; a process in any other
   top-level cgroup, before or at any point sampled during the run, makes the run
   unpublishable). Every change is a
   runtime one: the script restores the original values when it exits, `--restore` does
   it after a run that was killed, and a reboot does it too.
4. **Separate cores.** nginx, the gateway and the load generator each run on cores of
   their own, one logical CPU per physical core. On a hybrid Intel CPU the efficiency
   cores do the housekeeping and the performance cores run the benchmark. The layout is in
   `host.txt`.
5. **A fixed profile.** All scenarios on the three published workloads, one gateway JVM per configuration
   (warmed 30s, and 15s more on each workload switch). wrk runs 3 × 15s, since its spread
   is the noise floor every cost is read against; wrk2 runs once for 30s at the fixed rate.
   The sweep climbs the api-get workload at 50, 75, 90 and 100% of its saturation
   throughput, once per point.

`--rust` swaps the fixed profile for a comparison of r7 with the Rust port
(`ghcr.io/ethlo/r7:main`, resolved to its digest like the gateway; `--rust-image` picks
another, and with `--local` both are built from the checkout, the Rust one by
`Dockerfile.rust` with its profile-guided build). Both run on the same cores and memory limit (with `--local`, the JVM on the host gets
`-XX:MaxRAM=990m`, so its heap and collector are sized for the container's limit),
with the journal off and at `METADATA`, on api-get and browser, with the warmups and repeats
above; then each is started five times. The report opens with a "Java and Rust" table:
saturation throughput, p50, p99 and CPU per request at the fixed rate, peak memory, startup to
first answer and idle memory.

`--local` measures a change before it is released. It downloads Temurin JDK 27 (what the
image runs and CI builds with), checked against a SHA-256 sum in the script, builds the
checkout, trains its AOT cache the way `Dockerfile.jvm` does, and runs the jar on the host
with the image's JVM flags.

The report starts with a verdict. It says **PUBLISHABLE** only when the gateway was a
pulled image (or a `--local` build), the working tree was clean, every tuning step applied,
every planned run produced a valid result, every wrk2 run reported its p99 and p99.9 and,
outside the sweep, reached 95% of its target rate unless its configuration saturates below
that rate (marked `capacity`), the backend cleared every r7 row by 10% (a peer at the
backend's limit is marked `backend`, see "The backend"), and every throughput configuration
ran three times; otherwise it lists why not. How far the repeats agree is not part of the
verdict: every row carries its spread (`±`), so the reader sees the noise next to the number.
Alongside the usual results it writes `host.txt` (CPU, kernel, tuning, layout, image
digest or JDK builds, tool commits, git SHA), `host-before.txt` (the settings it changed and
their original values) and `results/bench-<id>-<timestamp>.tar.gz` with everything in one
file.

`isolcpus` on the kernel command line isolates the benchmark cores from kernel threads as
well, at the cost of a reboot; `bench.sh` records it when present but does not require it.

`run.sh` underneath is the engine, for experiments where you choose the options:

```bash
./mvnw -q -DskipTests install

cd benchmark
./run.sh --quick          # ~3 minutes, sanity check
./run.sh                  # full suite, ~25 minutes
./run.sh --backend-cpus 1 --gateway-cpus 2-3 --load-cpus 4-5   # pinned, as bench.sh does
```

Results land in `benchmark/results/<timestamp>/`:

```
environment.txt   host, JVM, wrk versions, git SHA — quote this with any number
plan.tsv          every run the profile asked for, checked by the verdict
REPORT.md         the comparison table
summary.tsv       same, machine-readable
raw/              unmodified wrk/wrk2 output, including warmups
*.json            parsed per-run stats
gateway-*.log     gateway stdout/stderr per journal level
```

`profile.sh` answers why rather than how fast: one pinned gateway JVM under a fixed load, its
CPU per request, and optionally a CPU profile with kernel stacks, an allocation profile,
syscall counts and the JIT's inlining decisions and code sizes (`--profile
cpu,alloc,syscalls,jit`). Its header comment explains the method;
`design/history/get-path-profile.md` is what it found the first time.

## What it measures

| Scenario | What it isolates |
| --- | --- |
| `baseline` | The floor. wrk → nginx directly, no gateway. |
| `passthrough` | r7 in the path, no filters, journaling off. The irreducible cost of proxying — **and the denominator for everything below**. |
| `filtered` | Same route shape, through `AddCorrelationId` + request/response header rewrites. The cost of the filter chain. |
| `journal` | `METADATA` → `HEADERS` → `FULL`, fresh JVM per level. The real cost of the mmap journal. `NONE` is deliberately absent: it is identical to `passthrough`, so selecting `journal` implies `passthrough` and reuses that run. |
| `peers` | Other gateways in r7's place, measured the way `passthrough` is: same port, same cores, same memory limit, same backend, same workloads. `nginx` is nginx as a reverse proxy with upstream keep-alive and no access log (`peers/nginx-proxy.conf`); `cloud-gateway` is [ethlo cloud-gateway](https://github.com/ethlo/cloud-gateway), Spring Cloud Gateway on WebFlux, with capture off (`peers/cloud-gateway.yaml`). Both images are pinned by digest. `r7-rust` is the Rust port with the journal off, and `r7-rust-METADATA` (or `-HEADERS`, `-FULL`) the same at that level, whose `journal` column then names it, to compare with r7's `journal` row. `--peers` picks them; `vs r7` compares them with `passthrough`. Opt-in; `bench.sh` runs it. |
| `startup` | Each gateway started `--startup-runs` times (default 5), journal off, with a fresh journal directory: r7, then every peer in `--peers` (the journal-level variants left out). The time runs from the gateway's exec, which `lib/startup.py` sees in `/proc` (so container setup is not counted), to the first 2xx through a route, asked every millisecond. Opt-in; `bench.sh --rust` runs it. |
| `sweep` | wrk2 at a ladder of fixed rates against `NONE` and `FULL`: by default 50, 75, 90, 100 and 110% of the wrk throughput this host measured for that level and workload (`passthrough` for `NONE`; `journal` for `FULL` when that scenario ran, otherwise `passthrough`), so the ladder brackets the knee on any core count. `--sweep-percent` changes the ladder, `--sweep-workload` limits the workloads it climbs, and `--sweep-rates` takes a fixed list instead. p99 versus offered load — the curve that actually characterises a gateway. Opt-in; not in the default suite. |

Every gateway run also records its memory, as `mem_<scenario>_<level>` in `environment.txt`
and in the report's Memory table: resident and held memory of the process tree 5 s after it is
ready (idle), and the peaks of one-second samples over its runs (`lib/mem.py`). Held memory is
anonymous plus shared memory (`RssAnon` + `RssShmem`, since ZGC maps the Java heap as shared
memory): what the process cannot give back. RSS also counts the journal's mapped pages, which
the kernel can drop.

### Two delta columns, and only one of them is trustworthy

`vs base` compares throughput to the no-gateway baseline. When the load generator
shares a host with the gateway — which it does unless you went out of your way —
adding r7 means three processes competing for the same cores, so this number
overstates the cost. Treat it as an upper bound.

`vs r7` compares to the `passthrough` run: same topology, same co-location, same
contention. The noise cancels. **This is the number to quote for filter and
journal cost**, and it is why `passthrough` is mandatory rather than optional.

Each scenario runs across three workloads, each a request a gateway really sees, answered
with a response of matching shape:

| Workload | Request | Response |
| --- | --- | --- |
| `browser` | GET, a Chrome navigation behind a load balancer: 16 browser headers plus X-Forwarded-For, X-Forwarded-Proto and traceparent | 200, 8 KB HTML, with Cache-Control, Vary, Set-Cookie and ETag |
| `api-get` | GET, 10 headers with Host: bearer token, traceparent, X-Request-ID, forwarding headers | 200, 2 KB JSON |
| `api-post` | POST, the api-get headers plus a ~1 KB JSON body. Targets body teeing and `BODY` markers, a path GET benchmarks never touch. Size overridable via `BENCH_BODY_BYTES` | 201, ~130 bytes of JSON and a Location header |

`headers` (GET, 38 headers with Host: CDN, WAF, mesh, B3 and W3C tracing; response `OK`) is a
profiling workload for header storage and the `HEADERS` journal encoder. No real service
sends that many, so it is not in the default set: run it with `--workload headers`.

And across two tools, because they answer different questions:

- **wrk** — open the taps, find the saturation throughput. Its latency figures
  suffer from coordinated omission and understate the tail. Use it for req/s.
- **wrk2** — hold a fixed rate (`--rate`, default 20000) and record latency
  against a proper HdrHistogram. **These are the latency numbers to quote**,
  especially p99 and p99.9.

## The backend

`backend/nginx.conf`: fixed responses per workload, `access_log off`, `reuseport`,
and effectively unlimited keep-alive. The two GET bodies are files in `backend/www/`,
read from the page cache with their descriptors cached; the POST answer is an inline
`return`. No disk I/O, no application runtime.

This is deliberately the cheapest credible HTTP responder available. Anything
richer (an echo server, a Node or Python app) becomes the bottleneck long before
r7 does, and the benchmark then measures the backend. If the baseline row's
throughput is not comfortably above every r7 row, the backend is limiting
you and the run should be discarded; the verdict fails it under 10%. A peer
that comes within 10% of the baseline is marked `backend` in the report
instead: nginx proxies as fast as nginx answers, so its throughput is the
backend's limit by design, and its own is at least that. A fixed-rate run of a
configuration that saturates below that rate is marked `capacity`, since its
latency is a queue.

## Methodology notes

**Warmup is not optional.** A cold JVM is 3–10× slower than a warm one, and C2
needs tens of thousands of iterations to settle. Every configuration is preceded
by a discarded warmup (default 20s) whose output is kept in `raw/*.warmup.txt` so
you can confirm the JIT actually settled. A JVM that moves on to another workload
is already hot and only compiles the new request shape, so `--rewarm` can be shorter.

**One run is not a measurement.** `--repeat N` runs each configuration N times and
reports the median plus a `±` column: the peak-to-peak spread of throughput as a
percentage of the median. That column is your noise floor, and **a difference
smaller than it is not a finding**. Use `--repeat 3` minimum before believing any
delta under a few percent; the report nags you if you didn't. `--repeat` applies to the
wrk runs against the gateway, the throughput every cost is quoted from;
`--latency-repeat` sets the wrk2 runs and the baseline apart, since a fixed-rate run's
percentiles come from its own histogram rather than from agreement between runs.

**wrk2 calibrates first.** wrk2 discards the first 10s (plus 5ms per connection per
thread) of every run while it calibrates, so a run must be well above that to record
anything: `--latency-duration` sets it apart from `--duration`.

By default repeats run back-to-back against one already-hot JVM, which bounds
run-to-run noise but not JIT or JVM-to-JVM variance. `--restart-per-repeat` gives
each repeat a fresh JVM and a fresh warmup — slower, but it is the only way to
catch the case where two supposedly identical configurations disagree because
they compiled differently.

**Rate sweeps find the knee; a single rate does not.** If every wrk2 row reports
back your `--rate` almost exactly, the rate is the binding constraint and you have
measured latency at idle, not capacity. Run `--scenario sweep` and read p99 against
offered load.

**Fresh JVM per journal level.** The journal matrix restarts the gateway between
levels rather than hot-reloading, so no profile pollution or already-faulted
mmap pages carry across.

**Validity gates.** The parser marks a run `INVALID` and refuses to let it be
quoted cleanly if it saw >0.1% non-2xx responses, any socket errors, or any
timeouts. This catches the classic failure where a rate limiter or an auth
filter turns the run into a 429 benchmark and the throughput looks great.

**Config is deliberately bare.** `config/routes.yaml.tmpl` has no
root `filters`. Metrics, CORS and size limits are real costs, but they are
*feature* costs — measure them by adding a scenario, not by baking them into the
number you call "gateway overhead".

**Co-located load generator.** `run.sh` warns about this unless the processes are
pinned, and it matters: unpinned, wrk and the gateway compete for the same cores. Pinned
to separate cores (as `bench.sh` does) they still share cache and memory bandwidth.
Results are valid for comparing runs
against each other on the same host. For absolute capacity figures, run the load
generator on a separate machine over a link that is not itself the bottleneck.

## Host tuning

`bench.sh` applies these for the duration of a run. `run.sh` only checks them and warns.

```bash
ulimit -n 65535
sudo sysctl -w net.ipv4.ip_local_port_range="1024 65535"
sudo sysctl -w net.ipv4.tcp_tw_reuse=1
sudo cpupower frequency-set -g performance    # or your distro's equivalent
```

Without these you will hit a wall well below the gateway's actual limit and
conclude the wrong thing.

## Modes

```bash
./run.sh --mode jvm-local     # default: java -jar on the host
./run.sh --mode docker        # the shipped ghcr.io/ethlo/r7-gateway image
```

`jvm-local` gives the cleanest numbers — no container, no cgroup accounting.
`docker` measures what users actually deploy. Both use host networking for the
backend, so neither pays Docker's NAT cost.

To measure the effect of a container memory limit:

```bash
R7_BENCH_MEM=200M ./run.sh --mode docker --scenario passthrough --tool wrk2
```

## Common options

```bash
./run.sh --scenario journal                  # just the journaling matrix
./run.sh --workload api-post --tool wrk2     # just POST latency
./run.sh --rate 50000 --duration 60s         # push the fixed-rate test harder
./run.sh --connections 1000 --threads 16     # connection-heavy
./run.sh --keep-running                      # leave the stack up to poke at
./run.sh --help
```

## Installing wrk and wrk2

`bench.sh` builds both from pinned commits. For `run.sh` on its own: neither is packaged on
most distros, and both build in under a minute:

```bash
git clone https://github.com/wg/wrk       && make -C wrk       -j && sudo install wrk/wrk   /usr/local/bin/wrk
git clone https://github.com/giltene/wrk2 && make -C wrk2      -j && sudo install wrk2/wrk  /usr/local/bin/wrk2
```

Note that wrk2's binary is also called `wrk`; install it as `wrk2` as shown, or
`run.sh` will silently run the wrong tool.

## Reporting results

Paste `REPORT.md` together with `environment.txt`. A latency figure without the
host, JVM version, connection count and request rate that produced it is not a
result, it is a claim.
