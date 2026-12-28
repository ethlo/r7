# Performance tuning

r7's defaults aim for high throughput, a short tail and a small footprint at the same time. Most
deployments never need to change them. There is nothing to set for threads, memory or start-up:
the gateway runs one worker thread for each CPU it is given (its cpuset or container limit, not
the host's), and each worker serves many connections. What is left to tune is the journal: each
setting below trades one resource for another, and the right side of that trade depends on
where r7 runs.

Measure before and after with `benchmark/run.sh` (see [Benchmarks](benchmarks.md)); only the
passthrough-relative deltas carry over to other hardware.

---

## Journal storage: `shard_count`, `pre_fault` and where segments live

### How the journal writes

The journal is split into `shard_count` shards (by default one per CPU, rounded down to a power
of two, from 2 to 16). Each request goes to one shard, chosen by its request id. Each shard
writes into one segment file at a time, `shard_size` bytes (200 MB by default), with ordinary
positioned writes through the page cache: segments are not memory-mapped, so a write never
waits on a page fault. Encoding happens on the request's worker. With compression (the
default), the shard's own writer thread compresses and places each batch; with
`compression: none`, the request's worker places its entry itself.

What can still hold a shard up is the disk. On a disk, once enough journal pages are dirty, the
kernel makes the writing thread wait for the disk to catch up. That builds up as dirty pages
accumulate, so a journal that outruns its disk shows as a slowdown that grows over a run. With
`compression: none` the thread that waits is a request worker, and every connection on it waits
too. When two full
stages wait for the writer, the shard holds new entries back until it catches up (see
[Journal compression](#journal-compression-compression-and-compression_level)).

### The settings

| Setting | Effect | Cost |
|---|---|---|
| `storage.shard_count` | With compression, more writer threads, so more of the compression and writing runs in parallel. Must be a power of two. | More segment files open at once, and with compression one writer thread per shard. |
| `storage.pre_fault` | Allocates each segment's disk blocks when it is created, off the request path, so a full disk shows when a segment is made rather than halfway through one. | Each segment takes its full `shard_size` on disk at once rather than as it is written. |
| `storage.shard_size` | Larger segments rotate less often. | A segment is deleted whole, so retention frees disk in steps of this size. |
| Journal medium | Where `work_dir` lives: a disk-backed volume or tmpfs. | tmpfs is memory that cannot be reclaimed. See below. |

### Recommendations

- **Keep the default of one shard per CPU.** Each shard's batches are compressed by its one
  writer thread, so the count has to grow with the cores doing the writing. Past 16 CPUs the
  default stops at 16; set `shard_count` explicitly to go higher.
- **Leave `pre_fault` off** unless you want a full disk to show at a segment's creation.
- **Give a container headroom for page cache.** The journal is written through the page cache,
  which counts toward the container's memory limit. Up to the limit, that cache is
  reclaimable. How much stays dirty depends on how fast the disk and your tailer keep up.

**Never put journals on tmpfs** (`emptyDir: {medium: Memory}`, `--tmpfs`, `/dev/shm`) unless
something deletes sealed segments as fast as they are written. tmpfs pages cannot be reclaimed
and count fully against the container's limit, and [retention](journaling.md#4-retention) looks
once a minute, which does not keep up with full load.

### Reading the numbers in a container

The kernel's per-container memory counters (cgroup v2 `memory.stat`) break the usage down:

- **`file` and `file_dirty`:** journal segments in the page cache, and the part of them not yet
  written to disk. If `file_dirty` stays high, the disk is the bottleneck, not r7.
- **`anon`:** the gateway's own memory: buffers, connections, the compression stages.
- **`shmem`:** journals on tmpfs. It should be close to zero.

A working set near the limit is normal under journaling load and is mostly page cache. An OOM
kill is not: check `shmem` for journals on tmpfs.

### How to check yours

```bash
benchmark/run.sh --scenario journal --journal-levels HEADERS,FULL --workload browser --repeat 3
```

Run it once with your current `storage` settings and once with the change, against the same
backend. Compare the `vs r7` column, and the p99 at the rate you actually serve, not only
saturation throughput. In a container, also watch `memory.stat` while it runs.

---

## Journal compression: `compression` and `compression_level`

### What it does

With `compression: zstd`, the default, the request does not wait for compression. Its entry is
copied into its shard's stage, a 32 KB buffer, and the shard's writer thread compresses the
stage as one zstd frame and places it in the segment as one batch: when the stage is full, or
10 ms after its first entry. A whole batch compresses far better than any entry would on its
own, because the entries in it repeat each other's headers and bodies, and it costs a fraction
of the CPU of compressing them one at a time.

### What it costs

- **A tailer sees an entry when its batch is placed:** at low traffic, 10 ms after the write
  plus the time to compress and place the batch; sooner as traffic fills the stage.
- **A crash loses what is staged,** usually up to about 128 KB of entries per shard: the stage
  being filled and up to two full ones waiting for the writer. An entry larger than a stage, and
  the records that end an exchange, are not held back by that limit, so a writer stalled on its
  disk can have more waiting. At low traffic it is the last 10 ms of entries. A graceful
  shutdown places them first.
- **Damage costs a batch,** about 32 KB of entries before compression, where uncompressed it
  costs the rest of a 32 KB block.
- **One writer thread per shard,** busy in proportion to the bytes journaled. It also
  compresses an entry larger than a stage, as a batch of its own.
- **A full disk stops the shard** until the gateway restarts, rather than failing the requests
  whose entries were staged; gateway health shows it as `ERROR` (see the [management paths](config.md#paths)).

What it saves is everything downstream of the write: most of the disk, of the page cache
charged to a container's memory limit, of the writeback, and of what a tailer reads.

### Recommendations

- **Leave it on.** At any load a real deployment sees, the cost does not show, and the
  journal is a fraction of the size.
- **Turn it off (`compression: none`) only where an entry must be on disk the moment its
  request completes,** or where disk and page cache are cheap and every core is busy.
- **Leave `compression_level` at 1.**
