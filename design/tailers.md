# The tailer

**Status:** current. The code is `rust/crates/r7-tailer`; `r7 tail` runs it. How it reads the journal,
and what a restart costs, is in [`journal-storage.md`](journal-storage.md) §11.

The tailer reads the gateway's journal and writes it as something others can read. There is one, with
two outputs: WARC files and JSON lines.

## How it is put together

| Module | What it does |
|---|---|
| `tailer.rs` | Follows the segments, keeps the checkpoints |
| `reassembly.rs` | Puts exchanges together from their records |
| `outputs.rs` | Hands each exchange to the outputs, as one unit |
| `warc.rs`, `cdxj.rs` | WARC files and their index |
| `json.rs`, `stdout.rs` | JSON lines, to files or standard output |
| `bodies.rs` | Bodies in files of their own |
| `rolling.rs` | Files that are rolled, finished and recovered: under all of the above but standard output |

Reading knows nothing of the outputs. It offers an exchange to a listener (`ExchangeListener`), which
takes it or refuses it.

The settings for reading are at the top of `tailer.yaml`, and each output has a block of its own
(`warc:`, `json:`), as both have file settings with the same names.

## Rules for every output

- **A failed write is tried again.** The exchange is offered again at the next pass, from the same place
  in the journal. The tailer logs it and never ends over it.
- **A failed write is cut off, and nothing else is.** What came before it in the file was delivered and
  is not coming back, so it stays. If the file cannot be cut, that is done before anything else is
  written to it.
- **Outputs are synced before the checkpoint.** The checkpoint is synced, so without this a power
  loss leaves it saying "delivered" about records the disk never got. If the sync fails, no
  checkpoint is written. Standard output has nothing to sync.
- **Files are rolled between exchanges**, never inside one. The size limit is one a file crosses.
- **A file that holds only its header is not kept**, so a quiet tailer leaves no empty files.
- **Age counts when nothing happens too.** Files are looked at after every pass, also an empty one, and
  before every write. Reading a large backlog can take longer than `max_file_age`.
- **A finished file is on disk before it gets its name**, and has the journal's permissions, since it
  holds the same data.

## One tailer, two outputs

**Decided 2026-10-03.** One process reads the journals once and writes each exchange to the
enabled outputs: WARC files (the archive) and JSON lines (the log). With a tailer for each, retention
would have to wait for both, and all reading would be done twice.

- **A body is stored once.** With WARC on, a JSON line carries a `warc` pointer (sealed file
  name, offset of the exchange's first Zstandard frame, compressed length of its records)
  instead of the bodies. A body the WARC output does not store goes where `json.bodies` says:
  nowhere (`none`), into the line (`inline`), or into body files (`files`, below). `warc.bodies: false` writes
  headers-only records with `WARC-Truncated` and the payload digest, the shape already used for
  the upstream legs, so the archive keeps metadata and headers while the bodies go to the lines;
  it is unusual, not invalid. With `warc.bodies: false` and `json.bodies: none`, no body is
  stored anywhere.
- **Defaults: WARC on with `exchanges: with_body`, JSON on with `bodies: none`.** Out of the
  box the archive holds the bodies and the log holds every exchange without them.
- **Which exchanges get WARC records** is one setting, `exchanges`: `with_body` (a captured
  request or response body), or `all`. Under `with_body`, a line without a pointer is explained
  by the line itself: no captured body, which its `level` and `body_bytes` show.
- **Headers are written in full on every line**, not as a delta like the binary journal: the
  lines are for jq, ClickHouse and log shippers, and a delta would make each of them rebuild
  state.
- **One exchange is one unit across both outputs.** WARC first, since the line needs its
  location; then the line. If the line fails, the WARC records are cut back before the reader hears
  of it and offers the exchange again; otherwise every retry would archive it once more. The dedup index learns an exchange's
  payloads only once both are written, so a `revisit` never points at records taken back.
- **Unless the line may have got out.** Standard output can deliver a whole line and then fail;
  cutting back would let later records overwrite what that line's `warc` pointer names. Only an
  output that writes a line whole or not at all (`LineOutput::is_atomic`, the rolling JSON files)
  gets the cut-back. Otherwise the records are committed and kept, and the retry of the same exchange reuses them instead of
  archiving it again, so a stdout that stays broken does not grow the archive. Body files
  follow the same rule.
- **A crash between the two** leaves the WARC records without their line. The exchange was not
  checkpointed, so it is written again in full on the next start: the archive can hold it
  twice, which is the at-least-once delivery every output already has across a crash.
- **A take-back that fails stalls the tailer.** What it takes back is complete, so recovery
  would keep it: the WARC file stays current, and every later write or seal retries the
  cut-back first and fails until it succeeds.
- **Fixed outputs, no plugins.** No per-route selection, field projection or access-log
  pattern: the gateway's per-route journal level already decides what is captured, and shaping
  a line is a downstream job (`jq`). Header obfuscation stays in the gateway. A sink that
  talks to the network belongs downstream of a file this process wrote, not inside it.

## Body files

**Decided 2026-11-19.** `json.bodies: files` stores bodies for the JSON output in their own
files, and the line points at each with a per-leg `body_ref` (`file`, `offset`, `length`). It
came from a staging prototype where WARC cost about 2 KB per exchange for 1 KB bodies at any
zstd level: record headers of 630 to 1000 B raw, per-record compression of only 1.6x, and
revisit records larger than the request records. The JSON lines there already carried every
header and timing, so the WARC headers were paid for twice.

- **A way for the JSON output to store bodies, not a third output.** The pointer lives only in
  the line, so body files cannot exist without it. It sits beside WARC; the store-once rule
  holds, so `files` with a WARC output that stores bodies is refused at startup, and
  headers-only WARC plus body files is valid.
- **One zstd frame per body, level 3** (`BodyFiles`). Measured on 20,000
  synthetic JSON bodies of about 1 KB: about 520 B per body, against about 2,000 B per exchange
  in WARC. Level 9 saved 1% at three times the CPU. A trained dictionary was rejected: it
  matches multi-body frames only while traffic looks like its training set (an unseen shape
  came out 12% larger than without one), and it must be trained, versioned and shipped to every
  reader. Multi-body frames would reach about 320 B, but a frame's length is known only when it
  closes, so lines would wait for it and one exchange would stop being one unit for take-back.
  Deferred until staging shows body storage still hurts; `body_ref` can gain an in-frame offset
  then without changing what a frame is.
- **Deduplication by SHA-256, scoped to the current file.** A repeated body writes nothing, and
  its line carries the earlier pointer: no revisit record, no flag, no reader logic. The digests
  are forgotten on every roll, so a pointer never leaves its file, which keeps age-based
  deletion of whole files safe. SHA-256, not CRC32C, because bodies are attacker-chosen and a
  collision would point one caller's line at another caller's body. A body is remembered only
  after its line is written, so a pointer never targets bytes that were taken back. Truncated
  bodies take part: identical bytes are identical, and the line's `body_truncated` says what
  they are.
- **Files are finished like the others** (`RollingFiles`). `.bodies.zst.open`, fsync, rename on roll;
  recovery cuts to the last frame that decodes. Per exchange, the bodies are appended first and
  then the line. A failed line cuts the bodies back only when the JSON output is atomic per line
  (`output: file`); standard output can deliver a line and then
  fail, and cutting back would let later bodies overwrite what that line points at, so there the
  bodies stay, are remembered, and the retry points at them. A reader may read `.open` at a delivered
  pointer, since a frame a line points at is never rewritten.
- **No retention in the tailer yet.** Deleting old body files is left to the deployment for
  now.

There is one tailer with these outputs, by choice. Whoever wants something else can read the JSON lines
or the WARC files, whose formats are documented, or build on the `r7-tailer` crate.

The earlier proposal is in [`history/tailer-plugins.md`](history/tailer-plugins.md); its
pattern and projection languages were ruled out by the 2026-10-02 product focus (no scripting).
