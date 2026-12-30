# How the journal is stored

**Status:** current. What the bytes are is in [`journal-format.md`](journal-format.md), and what may
never break in [`journal-invariants.md`](journal-invariants.md). This is how the gateway writes them,
what a crash costs, and how the tailer reads them back. The code is `rust/crates/r7-journal` and
`rust/crates/r7-tailer`.

## 1. In short

The journal is append-only files on local disk, written through the operating system's page cache and
never synced on the request path. A record outlives a crash of the gateway. A power loss can take the
last seconds. That is the price of journaling every request without making it wait for a disk.

## 2. Shards and segments

An exchange's records all go to one shard, picked by its request id. Each shard has one active
segment (`.flux`), which only it writes. When a record does not fit the rest of it, the segment is
sealed, renamed to `.r7f` and never touched again, and the next one takes over.

A segment has its full size and is all zeros from the start. A thread per shard makes the next one ahead
of need, so a rotation does not wait for a disk. `pre_fault` also has its blocks allocated then, so a
full disk shows when the segment is made and not halfway through it.

## 3. Writing

**Positioned writes, not a memory mapping.** A record goes to the page cache with one `pwrite` for all
of it but its magic, and a second for the magic. A tailer sees a record when the magic is there. A full
disk is then an error from a write. With a mapping it would be a `SIGBUS` that ends the process.

**No sync on the way.** The kernel writes the pages back when it sees fit. Only two things are synced:
the number of each new segment, since a number used twice makes a tailer skip or resume at the wrong
place, and the last segment on a graceful stop.

## 4. Commit

### 4.0 Compression

`storage.compression: zstd`, the default, writes entries in batches (`journal-format.md` §4.4). A
request adds its entry to its shard's stage and goes on. The shard's writer thread takes a stage when
it is full (32 KB) or 10 ms after its first entry, numbers the entries, compresses them as one frame
and writes the frame with one magic.

- **The request does not compress.** zstd's cost is mostly for each call, so one call for a batch
  costs a fraction of one for each entry, and the result is a fraction of the size.
- **An entry can be read once its batch is written**, so up to 10 ms later when traffic is low.
- **What is staged is lost in a crash** (§8.1).
- An entry larger than a stage is a batch of its own.

With `compression: none` there is nothing to wait for. The request's own thread writes the entry, and it
is committed when the call returns.

### 4.1 Committed is not durable

An entry is committed when its magic is in the page cache: every reader sees it, and a crash of the
gateway does not undo it. It is durable when the kernel has written it to disk, which r7 does not wait
for and does not claim.

## 5. When the disk is slow

One thread serves many exchanges, so it must never wait for the disk. With compression on, adding an
entry never does. Instead, each exchange asks if the writer keeps up before its first record and before each piece of a
body. When two full stages are waiting, the exchange waits and the thread serves others. The client
sees a slower answer, and memory stays bounded.

The records that end an exchange are always taken. Holding them back would keep finished exchanges in
memory and free nothing.

With `compression: none` there is no writer in between. The thread that serves the request writes the
entry itself, and a slow disk holds up every other exchange on that thread.

## 6. When the disk is full

A write that fails stops its shard. What is on disk after a failed write is unknown, so nothing more
is written there. The shard logs how many staged entries it could not write, and refuses the rest.

A request that has to be journaled is then answered `503` before its upstream is asked. `/ready`
returns `503` and the journal is an `ERROR` in the gateway's health, until the gateway is restarted.
Nothing is dropped in silence, and nothing already written is overwritten to make room. The gateway
warns ahead of it, when less than two more segments for each shard are free.

## 7. Deleting

The gateway alone deletes segments, by `storage.retention`: when every tailer listed has read one, or
at a `ttl` where one is set. Without either, nothing is deleted. A tailer mounts the directory
read-only.

## 8. What can be lost

### 8.1 The gateway crashes or is killed

What is committed stays, since the page cache is the kernel's. With compression, what was staged is
gone: the last 10 ms when traffic is low. Behind a slow disk it is up to four stages for each shard,
of 32 KB each, and the records that ended exchanges in the meantime. A graceful stop writes it all
first.

### 8.2 The machine loses power

Pages the kernel had not written are gone, anywhere in the last segments and not only at their end.
The reader reports each hole, and reads on after it.

### 8.3 Bytes are damaged

Every fragment has a CRC32C. A reader skips what does not match and goes on at the next 32 KB block, so
damage costs the rest of its block. Fragments never cross a block, so a header is only ever looked for
where the writer puts them. A body made to look like records is never read as one
(`journal-format.md` §6.1).

A CRC32C shows damage, not tampering. For an archive nobody can change, put the tailer's files on
write-once storage.

## 9. Starting again

Before it takes traffic, the gateway goes through each segment that was left active:

1. It reads from the start, skips damaged blocks, and seals the segment after the last whole record. A
   record without its magic at the end is the ordinary trace of a crash, not damage.
2. One that was sealed but not yet renamed keeps its seal, and gets its name.
3. One that was never written to is deleted. That takes proof: every byte is zero.
4. Anything it cannot read, another format version included, is set aside as `.corrupt` and kept.

It is reported in the log, and nothing is repaired by guesswork.

## 10. What it does not do

- Promise that a record survives a power loss.
- Replicate to another machine. Ship the tailer's output instead.
- Order exchanges across shards or gateways. Each record has its times.

## 11. Reading it back

The tailer puts exchanges together from their records in memory, and hands each one over when its end
is read. Its limits are fixed, not settings.

### 11.1 Exchanges that never end

An exchange whose end does not come within five minutes of its first record being read is given up on,
and written as incomplete (`TIMED_OUT`). The time is the tailer's, so it is not a limit on requests as
such: it runs from when the tailer read the start. A request that takes longer than that has a line
that says it is incomplete, and its end is later reported as belonging to nothing.

At 250,000 open exchanges all of them are given up on (`CAPACITY_EVICTED`), rather than run out of
memory.

Fields of an incomplete exchange that are not known are left out, never written as zero. A record that
says `0` for what it does not know is worse than none.

### 11.2 An output that fails

An exchange the outputs refuse is offered again at the next pass. Nothing after it in that segment is
read until it is taken, and the segment is not marked as read. A sink that is down costs time and no
records. While it waits, the exchange is outside the five minutes, however long that lasts.

An exchange given up on is the exception. There is no record to go back to, so if its line fails, that
is logged and it is not tried again.

### 11.3 Restarts

The checkpoint file (`.r7_checkpoints`, JSON) has how far each segment was read. It also has, for each
shard, where its oldest open exchange began and the ids of those open. It is written when a segment
starts or finishes, on a graceful stop, and otherwise at most once a second.

- **Open exchanges are put together again.** The tailer reads from where the oldest began, for those
  ids only, and then goes on from the checkpoint.
- **Delivery is at least once.** After a hard kill, what was delivered in the last second may come
  again.
- **The segments have to be there.** If the one an exchange began in has been deleted, the tailer says
  how many exchanges it could not rebuild. `storage.retention` with the
  tailer listed keeps them, unless a `ttl` is set too: that deletes a segment by its age, read or not.
- **A checkpoint file it cannot read stops the tailer.** Starting over would deliver everything again.
  Taking a segment for finished would have it deleted.

## 12. Text

A header name, a header value, a start line and an attribute are bytes in the journal.

What came from the network is stored as it arrived. What r7 or a filter wrote (route ids, header
values, attributes) is stored as UTF-8, which is also how it goes out on the wire.

A reader takes the bytes as UTF-8. When they are not valid UTF-8, it reads one character for each
byte (ISO-8859-1), so an old client's `caf\xE9` is still `café` and no byte turns into U+FFFD. r7,
its filters and the tailer all read text with the same function, `r7_config::text::read`.
