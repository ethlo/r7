# Performance tuning

You probably don't need this page. The defaults give high throughput and a short tail, and there is
nothing to set for threads, memory or startup. The gateway runs one worker thread for each CPU it is
given, by its cpuset or container limit and not the host's.

What is left to tune is the journal. Each setting below trades one resource for another, and which side
you want depends on where r7 runs. Measure before and after with `benchmark/run.sh` (see
[Benchmarks](benchmarks.md)). Only the deltas relative to passthrough carry over to other hardware.

---

## Journal storage: `shard_count`, `pre_fault` and where segments live

### How the journal writes

The journal is split into shards, by default one per CPU, rounded down to a power of two, from 2 to 16.
The request id decides which shard a request goes to. Each shard writes to one segment file at a time
(200 MB by default), with ordinary positioned writes through the page cache. Segments are not
memory-mapped, so a write never waits on a page fault.

The request's worker encodes the entry. With compression, the default, the shard's own writer thread
compresses and writes it in batches. With `compression: none` the request's worker writes it.

What can still hold up a shard is the disk. When enough journal pages are dirty, the kernel makes the
writing thread wait for the disk to catch up. So a journal that outruns its disk shows as a slowdown
that grows over a run. With `compression: none` the thread that waits is a request worker, and every
connection on it waits too. With compression, the shard holds back new entries when two full stages are
waiting for the writer.

### The settings

| Setting | Effect | Cost |
|---|---|---|
| `storage.shard_count` | With compression, more writer threads, so more of the compression and writing runs in parallel. Must be a power of two. | More segment files open at once, and with compression one writer thread per shard. |
| `storage.pre_fault` | Allocates each segment's disk blocks when it is created, off the request path, so a full disk shows when a segment is made rather than halfway through one. | Each segment takes its full `shard_size` on disk at once rather than as it is written. |
| `storage.shard_size` | Larger segments rotate less often. | A segment is deleted whole, so retention frees disk in steps of this size. |
| Journal medium | Where `work_dir` lives: a disk-backed volume or tmpfs. | tmpfs is memory that cannot be reclaimed. See below. |

### Recommendations

- **Keep the default of one shard per CPU.** Each shard has one thread that compresses, so the count has
  to grow with the cores. The default stops at 16. If you have more CPUs than that, set `shard_count`
  yourself.
- **Leave `pre_fault` off**, unless you want to find out that the disk is full when a segment is created.
- **Give the container headroom for page cache.** The journal goes through it, and it counts against the
  memory limit. It can be reclaimed, but how much is dirty depends on how fast the disk and your tailer
  are.

**Never put journals on tmpfs** (`emptyDir: {medium: Memory}`, `--tmpfs`, `/dev/shm`) unless something
deletes sealed segments as fast as they are written. tmpfs can't be reclaimed and counts fully against
the container's limit. [Retention](journaling.md#4-retention) only looks once a minute, and that is too
slow at full load.

### Reading the numbers in a container

The kernel's memory counters for the container (cgroup v2 `memory.stat`) show where the memory goes:

- **`file` and `file_dirty`:** journal segments in the page cache, and the part of them not yet
  written to disk. If `file_dirty` stays high, the disk is the bottleneck, not r7.
- **`anon`:** the gateway's own memory: buffers, connections, the compression stages.
- **`shmem`:** journals on tmpfs. It should be close to zero.

A working set near the limit is normal when you journal under load. It is mostly page cache. An OOM kill
is not normal: check `shmem` for journals on tmpfs.

### How to check yours

```bash
benchmark/run.sh --scenario journal --journal-levels HEADERS,FULL --workload browser --repeat 3
```

Run it once with your current `storage` settings and once with the change, against the same backend.
Compare the `vs r7` column, and the p99 at the rate you actually serve, not only the throughput at
saturation. In a container, watch `memory.stat` while it runs.

---

## Journal compression: `compression` and `compression_level`

### What it does

The request does not wait for compression. With `compression: zstd`, the default, its entry is copied
into a stage, a 32 KB buffer that each shard has. The shard's writer thread compresses the stage as one
zstd frame and writes it as one batch, when it is full or 10 ms after its first entry.

A batch compresses far better than single entries, because the entries repeat each other's headers and
bodies. It also takes a fraction of the CPU.

### What it costs

- **The tailer sees an entry a little later.** At low traffic it is 10 ms plus the time to compress and
  write the batch. The more traffic, the sooner a stage fills.
- **A crash loses what is staged**, usually up to about 128 KB of entries per shard: the stage being
  filled, up to two full ones waiting, and the one being written. At low traffic it is the last 10 ms.
  Entries larger than a stage, and the records that end an exchange, are not held back by that limit, so
  more can be waiting when the disk stalls. A graceful shutdown writes everything first.
- **A power loss costs more, compressed or not.** r7 leaves it to the kernel to write the journal to disk,
  so it takes everything not written yet. Linux starts on data 30 seconds old by default, and a slow disk
  adds to that: power losses in r7's own tests took the last 2 to 34 seconds. A lower
  `vm.dirty_expire_centisecs` on the host makes it start earlier, at the cost of more disk writes. It is not
  a limit on what can be lost.
- **Damage costs a batch**, about 32 KB of entries before compression. Uncompressed, it costs the rest of
  a 32 KB block.
- **One writer thread per shard**, busy in proportion to the bytes journaled.
- **A full disk stops the shard** until the gateway restarts. The requests whose entries were staged have
  already completed, so they can't be failed. Gateway health shows it as `ERROR` (see the
  [management paths](config.md#paths)).

What you save is everything after the write: most of the disk, the page cache, the writeback, and what a
tailer has to read.

### Recommendations

- **Leave it on.** You won't notice the cost at any normal load, and the journal is a fraction of the
  size.
- **Use `compression: none` only when an entry must be written the moment its request completes**, or
  when disk and page cache are cheap and every core is busy.
- **Leave `compression_level` at 1.**
