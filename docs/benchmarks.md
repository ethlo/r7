# Benchmarks

The question is what putting r7 in the request path costs. Against the no-gateway baseline the
suite shows the total cost of the proxy hop. Against the passthrough run (r7 in the path, no
filters, no journal) it shows what a journal level adds: same topology, same contention, so the
noise cancels. Throughput and tail latency are reported together.

## Method

- **One command.** `sudo benchmark/bench.sh` produces the numbers in under an hour. It measures
  the published image `ghcr.io/ethlo/r7`, resolved to its digest.
- **Pinned toolchain.** wrk and wrk2 are built from pinned commits, and the nginx backend image
  is pinned by digest.
- **Tuned host.** SMT and turbo off, the `performance` governor, network sysctls, and every
  other process confined to housekeeping cores through systemd.
- **Separate cores.** nginx, the gateway and the load generator each run on cores of their own.
- **Scenarios.** `baseline` (no gateway), `passthrough` (r7, no filters, no journal), `filtered`
  (header filters), `journal` at `METADATA`, `HEADERS` and `FULL`, `peers` (an nginx reverse
  proxy and Spring Cloud Gateway in r7's place), `startup`, and a `sweep` of fixed offered rates
  that shows p99 against load. The scenarios run over three requests a gateway sees, each
  answered with a response of matching shape: a browser page GET (20 headers, 8 KB of HTML back),
  an API GET (10 headers, 2 KB of JSON back) and an API POST (a 1 KB JSON body, a 201 with a small
  JSON body back).
- **Repeats.** One gateway process per configuration, warmed for 30 s and for 15 s more on each workload
  switch. wrk runs three times for 15 s, and the spread between those runs is printed next to every
  throughput figure. wrk2 runs once for 30 s.
- **Tools.** wrk finds saturation throughput. wrk2 holds a fixed rate and records latency in an
  HdrHistogram, so its p99 and p99.9 are free of coordinated omission.
- **Verdict.** Each report opens with PUBLISHABLE or NOT PUBLISHABLE: a pulled image with a
  registry digest, clean tree, every tuning step applied, every planned run present and valid,
  and the backend faster than every r7 row by 10%. The spread is not part of the verdict; each row
  carries its own. A peer that reaches the backend's limit, and a fixed-rate run above what its
  configuration saturates at, are marked in the report as results rather than failing the run.

The full methodology is in [`benchmark/README.md`](https://github.com/ethlo/r7/blob/main/benchmark/README.md).

## Hardware

Two runs of `sudo benchmark/bench.sh` on the same 12th Gen Intel Core i5-12500 (six performance
cores, SMT and turbo off, `performance` governor, 62 GiB RAM), with the same core layout, memory
limit, nginx backend image, workloads and wrk `a211dd5` / wrk2 `44a94c1`:

- **r7**, on 2026-12-28 (Linux 7.0.0-56): the image
  `ghcr.io/ethlo/r7@sha256:198d5afd175cd9d2993cb7ac1945c2eb87cdc1e4b9f8de144839a1f6e2030286`.
  The verdict says PUBLISHABLE. Its [report](assets/benchmarks/20261228-110527/REPORT.md),
  [`environment.txt`](assets/benchmarks/20261228-110527/environment.txt) and
  [`host.txt`](assets/benchmarks/20261228-110527/host.txt) are published as they came out of it;
  r7's rows there are the ones named `peer-r7-rust`.
- **nginx as a reverse proxy and cloud-gateway**, on 2026-10-11 (Linux 6.8.0-142), with the same
  peer images: [report](assets/benchmarks/20261011-093954/REPORT.txt),
  [`environment.txt`](assets/benchmarks/20261011-093954/environment.txt),
  [`host.txt`](assets/benchmarks/20261011-093954/host.txt) and the
  [current verdict over its files](assets/benchmarks/20261011-093954/verdict-current.txt).

The December run measured the API GET and the browser page, with the journal off and at
`METADATA`. The API POST, the header filters, `HEADERS`, `FULL` and the sweep are not in it, so
they are not on this page yet. Each run carries its own no-gateway baseline, and the comparison
with the other gateways is read against it: between the two runs the backend direct moved by
under 5% in throughput and up to 0.35 ms at p99.

The six cores are split four ways: nginx on one, **the gateway on two**, the load generator on two,
the OS on one. Everything the gateway does, including the journal, shares those two cores, under
a 990 MB memory limit. The absolute throughput below reflects that allocation: read it per core,
and compare scenarios with each other.

## Results

These figures give an indication of the cost, not a measurement to the decimal. Every gateway
throughput figure carries the spread of its three repeats. Those repeats run against one gateway
process, one after another, so the spread is the noise within a run, not between runs. A
difference smaller than that spread is not a finding.

### Latency at a fixed 20,000 req/s

wrk2 holds the rate and corrects for coordinated omission, so these are the figures to read for
latency. All runs use 200 connections. 20,000 req/s is at most 34% of what r7 passthrough saturates at
on two cores for the API GET and 30% for the browser page; with `METADATA`, 36% and 35%. Milliseconds, p50 / p99 / p99.9:

| Scenario | Browser page GET | API GET |
| --- | --- | --- |
| No gateway (nginx direct) | 0.99 / 2.32 / 2.63 | 1.08 / 2.46 / 2.79 |
| r7 passthrough | 1.46 / 2.84 / 3.17 | 1.20 / 2.46 / 2.85 |
| Journal `METADATA` | 1.65 / 3.03 / 3.44 | 1.27 / 2.64 / 3.05 |

On the API GET, r7 adds nothing measurable at p99 over nginx direct, and 0.5 ms on the browser
page, which returns 8 KB per request. `METADATA` records every exchange and adds 0.2 ms at p99 on
both. The gateway's own CPU per request at this rate is 27 µs on the API GET and 33 µs on the
browser page, 31 and 38 µs with `METADATA`.

### Saturation throughput

wrk opens every connection and measures the most the gateway sustains. Its latency figures
understate the tail, so use the table above for latency. Requests per second, each value followed
by the spread of its three repeats:

| Scenario | Browser page GET | API GET |
| --- | --- | --- |
| No gateway (nginx direct) | 81,600 | 63,700 |
| r7 passthrough | 65,600 (±2.8%) | 58,250 (±1.6%), the backend's limit |
| Journal `METADATA` | −14% (±0.9%) | −5% (±9.6%) |

On the API GET r7 is within 10% of the backend answering directly, so its own ceiling is higher
than that figure. `METADATA` costs 5% on the API GET, within that run's spread, and 14% on the
browser page.

### Against other gateways

nginx as a reverse proxy and cloud-gateway ran in r7's place, each as configured in
[`benchmark/peers/`](https://github.com/ethlo/r7/tree/main/benchmark/peers): same port, same two
cores, same 990 MB memory limit, same backend and workloads. nginx has upstream keep-alive and no
access log. [cloud-gateway](https://github.com/ethlo/cloud-gateway) is Spring Cloud Gateway on
WebFlux with one route and its own capture off, on G1. These figures are from the October run;
the configurations are the same in `benchmark/peers/` today. Saturation in requests per second:

| Gateway | Browser page GET | API GET |
| --- | --- | --- |
| nginx reverse proxy | 85,700 (±0.9%), the backend's limit | 60,300 (±8.9%), the backend's limit |
| r7 passthrough | 65,600 (±2.8%) | 58,250 (±1.6%), the backend's limit |
| cloud-gateway | 13,950 (±8.1%) | 18,600 (±7.0%) |

nginx and r7 on the API GET both proxy as fast as the backend answers on its one core. r7 sustains
4.7 times cloud-gateway's throughput on the browser page and at least 3.1 times on the API GET.
At a fixed 20,000 req/s, milliseconds, p50 / p99 / p99.9, with each run's own baseline:

| Gateway | Browser page GET | API GET |
| --- | --- | --- |
| nginx direct, October | 1.0 / 2.2 / 2.6 | 1.0 / 2.1 / 2.4 |
| nginx reverse proxy | 1.3 / 2.6 / 2.9 | 1.2 / 2.4 / 2.8 |
| cloud-gateway | above capacity | above capacity |
| nginx direct, December | 0.99 / 2.32 / 2.63 | 1.08 / 2.46 / 2.79 |
| r7 passthrough | 1.46 / 2.84 / 3.17 | 1.20 / 2.46 / 2.85 |

Over its own run's baseline, the nginx proxy adds 0.4 and 0.3 ms at p99 and r7 adds 0.5 and
0.0 ms. cloud-gateway saturates below 20,000 req/s on both requests, so at that rate its latency
is a queue of seconds rather than its latency at that load.

### Startup and memory

From the gateway's exec to its first 2xx answer through a route, five starts, each with a fresh
journal directory: median 49 ms, from 33 to 53 ms. Container setup is not counted.

| | Held MB | RSS MB |
| --- | --- | --- |
| Idle, 5 s after ready | 11 | 19 |
| Peak under load, journal off | 40 | 48 |
| Peak under load, `METADATA` | 54 | 62 |

Held is anonymous plus shared memory, which the process cannot give back; RSS is the process's
resident memory. Neither counts the journal's page cache: r7 writes its segments rather than
mapping them, and that cache counts against a container's memory limit apart from both (see
[Performance tuning](performance_tuning.md#reading-the-numbers-in-a-container)). Peak is the highest one-second sample over the
scenario's runs, at 200 connections.

## Reproduce

On an x86_64 Linux host with systemd, Docker and `build-essential libssl-dev`:

```bash
git clone https://github.com/ethlo/r7 && cd r7
sudo benchmark/bench.sh
```

The report and a tarball of everything it measured, including `host.txt` with the image
digest, CPU, kernel and tuning, land in `benchmark/results/`. The tuning is restored when the
script exits.
