# Performance tuning

You probably don't need this page. r7 sizes its threads and memory from the CPUs it is given, and the
defaults are fast. Come here when journaling slows down or the container uses more memory than you
expected.

## Requests slow down while journaling { #journal-storage-shard_count-pre_fault-and-where-segments-live }

The disk is usually the reason. When it can't keep up with the journal, requests have to wait.

1. **Look at the disk first.** In the container's `memory.stat`, a `file_dirty` that stays high means that
   data is waiting to be written. Use a faster disk, or [record less](journaling.md#choose-how-much-to-record).
2. **More than 16 CPUs?** r7 stops at 16 journal shards by itself. Set `storage.shard_count` to the next
   power of two.
3. **Measure the change** with the setting on and off, against the same backend:

    ```bash
    benchmark/run.sh --scenario journal --journal-levels HEADERS,FULL --workload browser --repeat 3
    ```

    Compare the p99 at the rate you serve, not only the highest throughput.

Leave `storage.pre_fault` off. It only makes a full disk show a little earlier.

## The container uses a lot of memory { #reading-the-numbers-in-a-container }

That is normal when you journal under load. Most of it is the system's file cache, which counts against the
container's limit but is given back when something needs it. r7's own memory is `anon` in `memory.stat`.

**Never put journals on tmpfs** (`emptyDir: {medium: Memory}`, `/dev/shm`). They count as memory that can't
be given back, and r7 is killed when it runs out.

## Compression { #journal-compression-compression-and-compression_level }

Leave it on, at level 1. The requests don't wait for it, and the journal is a fraction of the size.

It has one cost you should know about: entries are written in batches, so a crash can lose the last few,
usually about 10 ms of traffic. A normal shutdown writes everything. If every entry has to be written the
moment its request completes, set `compression: none` and give the journal more disk.

## A power loss costs more than a crash { #power-loss }

r7 leaves it to the kernel to write the journal to disk, with compression or without. A power loss takes what
was not written yet: the last 2 to 34 seconds in r7's own tests, and more on a slow disk. A lower
`vm.dirty_expire_centisecs` on the host makes the kernel start earlier, at the cost of more disk writes. It is
not a limit on what can be lost.
