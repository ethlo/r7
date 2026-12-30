# Benchmarks

What does it cost to put r7 in front of your service, and what does the record add? On two CPU cores at
20,000 requests per second, r7 adds up to 0.5 ms at p99, and recording every exchange adds 0.2 ms more.

## Results

### Latency at 20,000 requests per second { #latency }

Milliseconds, p50 / p99 / p99.9:

| Scenario | Browser page GET | API GET |
| --- | --- | --- |
| No gateway (nginx direct) | 0.99 / 2.32 / 2.63 | 1.08 / 2.46 / 2.79 |
| r7, journal off | 1.46 / 2.84 / 3.17 | 1.20 / 2.46 / 2.85 |
| r7, recording every exchange | 1.65 / 3.03 / 3.44 | 1.27 / 2.64 / 3.05 |

### Against other gateways

The most each one can sustain on the same two cores, in requests per second:

| Gateway | Browser page GET | API GET |
| --- | --- | --- |
| nginx reverse proxy | 85,700 (±0.9%), the backend's limit | 60,300 (±8.9%), the backend's limit |
| r7, journal off | 65,600 (±2.8%) | 58,250 (±1.6%), the backend's limit |
| cloud-gateway | 13,950 (±8.1%) | 18,600 (±7.0%) |

And p99 at 20,000 requests per second, in milliseconds:

| Gateway | Browser page GET | API GET |
| --- | --- | --- |
| nginx reverse proxy | 2.6 | 2.4 |
| r7, journal off | 2.84 | 2.46 |
| cloud-gateway | can't keep up | can't keep up |

nginx has no access log here, and [cloud-gateway](https://github.com/ethlo/cloud-gateway), built on Spring
Cloud Gateway, has its own recording off. "The backend's limit" means that the service behind the gateway
was the bottleneck.

### What the record costs in throughput

Recording every exchange at `METADATA` takes 14% off the highest throughput for the browser page. For the
API GET it is 5%, but those runs vary by almost 10%, so read it as too small to measure here.

### Startup and memory

r7 answers its first request about 50 ms after it starts.

| | Held by r7, MB | Resident, MB |
| --- | --- | --- |
| Idle, 5 s after ready | 11 | 19 |
| Peak under load, journal off | 40 | 48 |
| Peak under load, recording every exchange | 54 | 62 |

The file cache for the journal comes on top, see
[Performance tuning](performance_tuning.md#reading-the-numbers-in-a-container).

## How it was measured

- **The machine:** an Intel Core i5-12500 with turbo and SMT off. The gateway has two cores and 990 MB of
  memory. The load generator and the backend have cores of their own.
- **The requests:** an API GET that returns 2 KB of JSON, and a browser page GET with 20 headers that
  returns 8 KB of HTML, over 200 connections.
- **The tools:** wrk2 for latency at a fixed rate, and wrk for the highest throughput.
- **The runs:** r7 is from 2026-12-28, and nginx and cloud-gateway are from 2026-10-11, on the same machine
  and setup. The run without a gateway moved by up to 0.35 ms at p99 between the two, so don't read
  smaller differences as a win for either.
- **Not measured yet:** `HEADERS`, `FULL`, POST requests and filters.

Everything is published as it came out:
[r7's report](assets/benchmarks/20261228-110527/REPORT.md) and
[environment](assets/benchmarks/20261228-110527/environment.txt), and the
[report](assets/benchmarks/20261011-093954/REPORT.txt),
[environment](assets/benchmarks/20261011-093954/environment.txt) and
[verdict](assets/benchmarks/20261011-093954/verdict-current.txt) for the other gateways. r7's rows are named
`peer-r7-rust`. The full method is in
[`benchmark/README.md`](https://github.com/ethlo/r7/blob/main/benchmark/README.md).

## Run it yourself { #reproduce }

On an x86_64 Linux host with systemd, Docker and `build-essential libssl-dev`:

```bash
git clone https://github.com/ethlo/r7 && cd r7
sudo benchmark/bench.sh
```

It takes under an hour. The report lands in `benchmark/results/`, and your machine's settings are put back
when it is done.
