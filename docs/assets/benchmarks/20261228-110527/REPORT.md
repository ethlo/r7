**PUBLISHABLE** — ghcr.io/ethlo/r7-gateway@sha256:0db2924610e65d44dd6d3affde6de12b883a4b4dce4aa82707b69393699b5c0f, 12th Gen Intel(R) Core(TM) i5-12500, G1

### Java and Rust

| workload | journal  | r7   | max req/s | vs Java | p50 ms | p99 ms | cpu µs/req | peak held MB | note |
|----------|----------|------|-----------|---------|--------|--------|------------|--------------|------|
| api-get  | NONE     | Java | 48169     | -       | 2.06   | 5.00   | 40.4       | 270          | ok   |
| api-get  | NONE     | Rust | ≥ 58250   | +20.9%  | 1.20   | 2.46   | 27.0       | 40           | ok   |
| api-get  | METADATA | Java | 44990     | -       | 1.88   | 4.09   | 47.1       | 304          | ok   |
| api-get  | METADATA | Rust | 55067     | +22.4%  | 1.27   | 2.64   | 30.8       | 54           | ok   |
| browser  | NONE     | Java | 33048     | -       | 1.55   | 4.12   | 54.3       | 270          | ok   |
| browser  | NONE     | Rust | 65640     | +98.6%  | 1.46   | 2.84   | 32.5       | 40           | ok   |
| browser  | METADATA | Java | 32983     | -       | 1.65   | 4.26   | 59.9       | 304          | ok   |
| browser  | METADATA | Rust | 56754     | +72.1%  | 1.65   | 3.03   | 37.6       | 54           | ok   |

`max req/s` is wrk's saturation throughput (median of repeats), `≥` where it reached
the backend's limit; p50, p99 and CPU per request are wrk2's at a fixed 20000 req/s, the
same load for both. Peak held is the highest held memory over the scenario (see Memory).
`note` carries the detail table's `bad` for the fixed-rate run: `capacity` (above what
that configuration saturates at, so its latency is a queue) or `INVALID`; quote
neither.

|                                    | Java     | Rust    |
|------------------------------------|----------|---------|
| startup to first answer, median ms | 706.6    | 49.2    |
| idle memory, held / RSS MB         | 99 / 150 | 11 / 19 |

| scenario              | workload | tool | journal  | n | req/s | ±     | vs base | vs r7  | cpu µs/req | p50   | p99     | p99.9 | max    | bad     |
|-----------------------|----------|------|----------|---|-------|-------|---------|--------|------------|-------|---------|-------|--------|---------|
| baseline              | api-get  | wrk  | -        | 1 | 63710 | -     | -       | -      | -          | 3.120 | 3.450   | -     | 4.18   | ok      |
| baseline              | api-get  | wrk2 | -        | 1 | 19836 | -     | -       | -      | -          | 1.080 | 2.460   | 2.790 | 3.28   | ok      |
| baseline              | browser  | wrk  | -        | 1 | 81633 | -     | -       | -      | -          | 2.380 | 4.110   | -     | 10.06  | ok      |
| baseline              | browser  | wrk2 | -        | 1 | 19837 | -     | -       | -      | -          | 0.990 | 2.320   | 2.630 | 2.98   | ok      |
| journal               | api-get  | wrk  | METADATA | 3 | 44990 | 3.1%  | -29.4%  | -6.6%  | 43.8       | 4.880 | 105.510 | -     | 303.24 | ok      |
| journal               | api-get  | wrk2 | METADATA | 1 | 19836 | -     | +0.0%   | +0.0%  | 47.1       | 1.880 | 4.090   | 5.430 | 7.66   | ok      |
| journal               | browser  | wrk  | METADATA | 3 | 32983 | 5.1%  | -59.6%  | -0.2%  | 59.9       | 5.390 | 372.420 | -     | 841.05 | ok      |
| journal               | browser  | wrk2 | METADATA | 1 | 19836 | -     | -0.0%   | +0.0%  | 59.9       | 1.650 | 4.260   | 9.990 | 33.44  | ok      |
| passthrough           | api-get  | wrk  | NONE     | 3 | 48169 | 10.0% | -24.4%  | -      | 38.7       | 3.840 | 8.120   | -     | 30.03  | ok      |
| passthrough           | api-get  | wrk2 | NONE     | 1 | 19836 | -     | -0.0%   | -      | 40.4       | 2.060 | 5.000   | 6.080 | 9.91   | ok      |
| passthrough           | browser  | wrk  | NONE     | 3 | 33048 | 3.6%  | -59.5%  | -      | 57.6       | 6.410 | 12.570  | -     | 22.48  | ok      |
| passthrough           | browser  | wrk2 | NONE     | 1 | 19835 | -     | -0.0%   | -      | 54.3       | 1.550 | 4.120   | 8.500 | 16.29  | ok      |
| peer-r7-rust          | api-get  | wrk  | -        | 3 | 58250 | 1.6%  | -8.6%   | +20.9% | 27.9       | 3.390 | 5.560   | -     | 9.63   | backend |
| peer-r7-rust          | api-get  | wrk2 | -        | 1 | 19836 | -     | -0.0%   | +0.0%  | 27.0       | 1.200 | 2.460   | 2.850 | 3.23   | ok      |
| peer-r7-rust          | browser  | wrk  | -        | 3 | 65640 | 2.8%  | -19.6%  | +98.6% | 30.5       | 3.000 | 5.160   | -     | 13.98  | ok      |
| peer-r7-rust          | browser  | wrk2 | -        | 1 | 19836 | -     | -0.0%   | +0.0%  | 32.5       | 1.460 | 2.840   | 3.170 | 4.05   | ok      |
| peer-r7-rust-METADATA | api-get  | wrk  | METADATA | 3 | 55067 | 9.6%  | -13.6%  | +14.3% | 30.9       | 3.310 | 6.380   | -     | 23.22  | ok      |
| peer-r7-rust-METADATA | api-get  | wrk2 | METADATA | 1 | 19836 | -     | -0.0%   | +0.0%  | 30.8       | 1.270 | 2.640   | 3.050 | 3.89   | ok      |
| peer-r7-rust-METADATA | browser  | wrk  | METADATA | 3 | 56754 | 0.9%  | -30.5%  | +71.7% | 34.9       | 3.460 | 6.870   | -     | 22.89  | ok      |
| peer-r7-rust-METADATA | browser  | wrk2 | METADATA | 1 | 19836 | -     | -0.0%   | +0.0%  | 37.6       | 1.650 | 3.030   | 3.440 | 4.78   | ok      |

### Startup

| gateway | starts | median ms | min   | max   |
|---------|--------|-----------|-------|-------|
| r7      | 5      | 706.6     | 648.4 | 765.2 |
| r7-rust | 5      | 49.2      | 32.8  | 52.7  |

From the gateway's exec (container setup not counted) to its first 2xx through a
route, journal off, fresh journal directory per start.

### Memory

| gateway          | scenario              | journal  | idle held MB | idle RSS MB | peak held MB | peak RSS MB |
|------------------|-----------------------|----------|--------------|-------------|--------------|-------------|
| r7               | journal               | METADATA | 99           | 151         | 304          | 701         |
| r7               | passthrough           | NONE     | 99           | 150         | 270          | 321         |
| r7-rust          | peer-r7-rust          | -        | 11           | 19          | 40           | 48          |
| r7-rust-METADATA | peer-r7-rust-METADATA | METADATA | 13           | 21          | 54           | 62          |

Idle is 5 s after the gateway is ready, before any load; peak is the highest
sample (every second) over the scenario's runs, at 200 connections. Held is
anonymous plus shared memory (heap, ZGC's included, stacks and buffers), which the
process cannot give back; RSS also counts mapped journal pages, which the kernel
can drop.

Latencies in milliseconds, medians across `n` repeats. `±` is the
peak-to-peak spread of throughput as a percentage of the median: your
noise floor. A difference smaller than `±` is not a finding.

`vs base` is throughput against the no-gateway baseline. It is inflated
whenever the load generator shares a host with the gateway, so treat it
as an upper bound on cost, not a measurement.

`vs r7` is throughput against the `passthrough` run - same topology, same
co-location, so the co-location noise cancels. **This is the number to
quote for filter and journal cost.**

`cpu µs/req` is the gateway's own CPU (user + system, its whole process tree)
over the measured run, divided by the requests it served. On wrk2 rows, where
every gateway serves the same rate, it is the cost to compare; at saturation it
also counts the gateway's own overload.

wrk2 rows are rate-limited and correct for coordinated omission, so their
latency figures are the ones to quote. wrk rows show saturation
throughput; their latency figures understate the tail.

`backend` in `bad`: a peer within 10% of the baseline, so its throughput is the
backend's limit and the peer's own is at least that.
