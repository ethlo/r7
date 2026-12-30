# Why WARC, and what r7 puts in it

**Status:** current. The contract for whoever reads the files is [`docs/warc.md`](../docs/warc.md), and
running the tailer is in `docs/journaling.md`. How the WARC output shares the tailer with the JSON
lines is in [`tailers.md`](tailers.md). The longer argument, with what was considered on the way, is in
[`history/warc.md`](history/warc.md).

## Why not keep the journal

The journal is made to be written fast and read within minutes, by r7 itself, on the same machine. Its
framing and schema change with r7. A file that somebody opens in five years, perhaps without r7, must
not depend on either.

WARC is an ISO standard for storing HTTP exchanges as they were, and the tools exist. Its head is
text, so `zstdcat file.warc.zst | grep` answers "did we get this request?" at three in the morning.

It also takes the hard part away from whoever reads the archive. A reader of the journal must put
exchanges together, handle those that never end, and never lose one it was offered. A WARC file has
finished exchanges only.

Others were considered. HAR is one JSON document, which cannot be appended to. PCAP has packets, which
would have to be made into HTTP again. The journal's own segments, compressed, would be smaller, and
would tie the archive to r7.

## Four records for an exchange

| # | `WARC-Type` | Message | Body |
| - | ----------- | ------- | ---- |
| 1 | `request`   | client to gateway   | stored |
| 2 | `request`   | gateway to upstream | not stored |
| 3 | `response`  | upstream to gateway | not stored |
| 4 | `response`  | gateway to client   | stored |

What the client sent and what the gateway made of it is what one wants to see when something went
wrong. Two records would have to leave one of them out.

**A body is stored once,** since r7 does not change bodies. Records 2 and 3 say that theirs is left out
(`WARC-Truncated`) and which it is (`WARC-Payload-Digest`). `WARC-Concurrent-To` ties the records
together, so a reader finds the body without knowing r7.

**Record 3 is there only if the upstream answered.** When it did not, record 4 is r7's own `502`, `503`
or `504`. Writing that as the upstream's answer too would be to make evidence up.

`WARC-Refers-To` would seem the field for "the body is over there", but the standard does not allow it
on these types. `revisit` for records 2 and 3 would mean that the same address was fetched again later,
which is something else.

## What the files have to hold up to

- **A crash in the middle of an exchange.** The last record of each exchange has
  `WARC-R7-Group-End: true`. At the next start the file is cut back to the last one, and the exchange
  is written again from the journal. Which records an exchange has depends on its journal levels, so
  the end cannot be guessed.
- **A reader that is too early.** A file is called `.open` until it is finished. It is synced before it
  is renamed. The journal cannot afford that, but the tailer is not in anyone's way.
- **Lost bytes in the middle.** Records are numbered within a file (`WARC-R7-Sequence`), so a gap shows.
  Without it the file would read as a shorter one with nothing wrong.
- **A quiet night.** Files are finished by size or by age, whichever comes first. By size alone, a quiet
  gateway would have one unfinished file for weeks.
- **A large exchange.** It is never split over two files. The size limit is one a file crosses.

## Compression

Each record is a Zstandard frame of its own. A single record can be read with its offset and length,
and `zstd -d` still gives a plain WARC file. Compressing the whole file would be smaller, and to read
one record would then take all of it.

There is no shared dictionary, though it might halve the size again. Every reader, at any time, would
need the right version of it. An archive should not depend on another file to be readable.

## The index

`cdxj_index: true` writes a CDXJ file beside each WARC file, as pywb and OutbackCDX read. It is made by
reading the finished file, never from what the writer remembers. A file that was finished after a crash
gets the same index as any other.

It has one line for each exchange, for the client's response, which is what a replay should show. Keys
follow the Python `surt` module, because pywb looks pages up with it. Request bodies are left out of
the keys. An index is copied to more places than the archive is.

## Not r7's job

Searching belongs in a database. The JSON line has the WARC file, the offset and the length, so a row
in ClickHouse leads to its evidence. The archive stays the only thing that must not be lost: the rest
can be loaded again from it. Loaders and search tools on top are for whoever needs them.
