# The WARC profile

This page is for you who write a program that reads r7's archive. To look up a single exchange, see
[Find an exchange](journaling.md#find-an-exchange).

The files are standard [WARC 1.1](https://iipc.github.io/warc-specifications/specifications/warc-format/warc-1.1/),
compressed with Zstandard. If your tool doesn't read Zstandard, run `zstd -d` on the file first.

## Files

- **Name:** `<file_prefix>-<millis>-<uuid>.warc.zst`, where `<millis>` is when the file was opened.
- **Finished or not:** a file is named `.open` at the end until it is finished. Don't read it before that. A
  finished file never changes.
- **Compression:** every record is a Zstandard frame of its own, so you can decompress one record without
  the rest.
- **Whole exchanges:** the records of an exchange are always in the same file.

Each file starts with a `warcinfo` record that has `r7-profile: 1`. That is the version of this page. If your
reader doesn't know the version, let it stop rather than guess.

## The records of an exchange

An exchange has up to four records, in this order:

| # | `WARC-Type` | Message | Has the body |
| - | --- | --- | --- |
| 1 | `request` | client to r7 | yes |
| 2 | `request` | r7 to your service | no, it is the one in record 1 |
| 3 | `response` | your service to r7 | no, it is the one in record 4 |
| 4 | `response` | r7 to the client | yes |

- They share a `WARC-R7-Request-Id`, and each names the others in `WARC-Concurrent-To`.
- Records 2 and 3 are missing when r7 answered without asking your service. Record 3 is missing when your
  service never answered.
- A message that the [journal level](journaling.md#choose-how-much-to-record) left out has no record.
- An exchange that is not complete has no records. Its JSON line says what is known.

Each record holds the message as HTTP: the start line, the headers and the body. Secrets are
[fingerprints](journaling.md#redacted-header-and-query-parameter-values).

## Finding the body

Look at record 1 for the request's body and record 4 for the response's:

| The record has | Then |
| --- | --- |
| No `WARC-Truncated` | It has the whole body. Without a `WARC-Payload-Digest`, there was none |
| `WARC-Type: revisit` | The same body is in an earlier record. `WARC-Refers-To` says which. Ignore `WARC-Truncated` here |
| `WARC-Truncated: length` | Only the first [`truncate_body_at`](journaling.md#capping-bodies) bytes were recorded |
| `WARC-Truncated: unspecified` | The archive doesn't have it: it was not recorded, or `warc.bodies` is `false` |
| `WARC-R7-Checksum-Mismatch: true` | The body was damaged on disk, and is left out |

A body cut by `truncate_body_at` is left out too when `warc.bodies` is `false`.

`WARC-Payload-Digest` is the SHA-256 of the recorded body in base32, also on a record that doesn't hold it.
r7 doesn't change bodies on the way through, so records 1 and 2 have the same one, and so have 3 and 4. The
exception is a response that r7 refused to pass on: record 4 then has r7's own error, and record 3 has no digest.

## Fields

| Field | On | Meaning |
| --- | --- | --- |
| `WARC-Date` | every record | When r7 saw the message, not when the file was written. Both responses have the time your service started to answer |
| `WARC-Target-URI` | every exchange record | The URL, always with `http://`, since r7 doesn't handle TLS. Without a `Host` header it is `urn:r7:request:<request id>` |
| `WARC-R7-Request-Id` | every exchange record | The `request_id` of the JSON line |
| `WARC-R7-Client-IP` | records 1 and 4 | The client's address |
| `WARC-R7-Sequence` | every record | The record's number in the file, from 0 and without gaps |
| `WARC-R7-Group-End` | the last record of an exchange | `true`. The next record belongs to another exchange |
| `WARC-R7-Checksum-Mismatch` | a record with a damaged body | `true` |

## What a reader can rely on

- **A gap in `WARC-R7-Sequence` means that records are missing.** Check it if completeness matters.
- **An exchange can be in the archive twice** after a crash or a failed write. If you count exchanges,
  deduplicate on `WARC-R7-Request-Id`.
- **The JSON line points here.** It has the file, the offset and the length of the exchange's records.
