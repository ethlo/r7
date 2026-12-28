# Compatibility corpus

The files here pin what r7 does with its inputs, as the Java implementation does it today. A
second implementation of r7 (the Rust port) is compatible when it reproduces every expected
result in this directory. The Java build checks the same files on every run, so a change of
behaviour in Java shows up as a diff here and is reviewed as one.

Nothing under `expected.json` is written by hand. Inputs are hand-written under `cases/`, and
generated everywhere else.

## Regenerating

```bash
./mvnw test -Dr7.compat.write=true                       # everything
./mvnw test -pl r7-server-blocking -Dtest=GatewayConfigCompatTest -Dr7.compat.write=true
```

The Rust gateway's `--validate-only` outcome (`exit`, `stdout` and `stderr` of the
`config/gateway/` cases) is written the same way from the Rust side, leaving `effective` as it is:

```bash
cd rust && R7_COMPAT_WRITE=1 cargo test -p r7-core --test validate_only
```

Without the property the same tests compare and fail on any difference, naming the file and
showing both versions. Regenerate when the change is intended, and review the diff as part of
the change: it is the user-visible part of it.

| Directory | Written by |
| --- | --- |
| `config/gateway/` | `GatewayConfigCompatTest` (r7-server-blocking) |
| `config/tailer/` | `TailerConfigCompatTest` (r7-tailer) |
| `config/reaper/` | `ReaperConfigCompatTest` (r7-reaper); Java only: the Rust gateway deletes its own segments, by `storage.retention` in `server.yaml`, which Java refuses |
| `config/environment.json` | `GatewayConfigCompatTest` |
| `vectors/` | `CompatVectorsTest` (r7-server-blocking); `yaml-trees.json`: `YamlTreeVectorsTest` (r7-config); `yaml-binding.json`: `YamlBindingVectorsTest` (r7-server-blocking); `url-keys.json`: `OutputsCompatTest` (r7-tailer) |
| `journal/` | `JournalCompatTest` (r7-tailer) |
| `outputs/` | `OutputsCompatTest` (r7-tailer) |
| `checkpoints/` | `CheckpointCompatTest` (r7-tailer) |
| `http/` | `HttpCompatTest` (r7-helidon) |
| `management/` | `ManagementCompatTest` (r7-helidon) |

## Configuration (`config/`)

Each case is a directory holding its input files and `expected.json`.

| Kind | Inputs |
| --- | --- |
| `docs/` | Every YAML snippet of the docs (`docs/`, `README.md`) and the editor's example, as the docs tests load them: an untitled snippet completed into a whole `routes.yaml`, a `server.yaml` snippet beside a placeholder `routes.yaml`. Named after the page and the snippet's place on it |
| `schema/` | Gateway only. For every filter and predicate in `docs/schemas/latest.yaml`: an empty config, one with an unknown property, and one per property with a value of the wrong shape (a list for a scalar or mapping, a mapping for a list). Response-only predicates are tested under `journal.on_response`, and `UnroutedReason` under `unrouted.journal.on_request`; each once more in a route's `match`, where it is refused |
| `cases/` | Hand-written. Add one for any behaviour the other two do not reach |

### Running a case

Run each case as a fresh process would, with:

- the variables in `config/environment.json` set, and `COMPAT_CASE_DIR` set to the case's
  absolute directory. Inputs name directories the case carries as `${COMPAT_CASE_DIR}/...`
  (an empty `.keep` file keeps each one in git);
- `R7_JOURNAL_DIR`, `R7_MANAGEMENT_HOST` and `R7_PLUGINS_DIR` unset;
- for the gateway, `R7_ROUTES_CONFIG` set to the case's `routes.yaml` and `R7_SERVER_CONFIG` to
  its `server.yaml` when it has one. Without one, the working directory must not hold a
  `server.yaml`, and the output names the default `server.yaml`;
- for a sidecar, its file read from the case directory, or the defaults when the case has none.

Then replace the case's absolute directory with `<case>` in everything the run produced.

### `expected.json`

Gateway, from `--validate-only`:

| Field | Holds |
| --- | --- |
| `exit` | `0` valid, `1` invalid |
| `stdout`, `stderr` | Exactly what the check prints, line ends included |
| `effective` | Only when valid: the configuration as the management port's JSON shows it. `configuration` is `server.yaml` with every default filled in (the status JSON's `system.configuration`); `route_version`, `route_source_digest`, `unrouted_journal` and `route_configs` are the status JSON's fields of those names, built before any traffic, so no upstream health and no filter status is in them |

Sidecars:

| Field | Holds |
| --- | --- |
| `valid` | Whether the sidecar starts with the file |
| `error` | Only when not: the message it stops with |
| `effective` | Only when valid: the configuration with every default filled in |

`stdout`, `stderr` and `error` compare as exact strings. `effective` compares as JSON: the same
members with the same values, in any order. A `shard_count` that the files leave to the CPU
count reads `<default for the CPU count>`: one per CPU, rounded down to a power of two, from 2
to 16.

## Vectors (`vectors/`)

Input and output pairs of the pure functions behind r7's behaviour. Each file says what it holds;
a value that fails holds `error`, the message, instead of a result.

| File | Function |
| --- | --- |
| `fingerprints.json` | The journal's `fp:` fingerprint of a value under a key |
| `yaml-trees.json` | YAML text as the config loader reads it before binding: each node with its type (`int`, `long`, `bigint`, `bool`, `null`, `str`, `map`, `seq`), where each value and key was written (`line:column` by JSON Pointer), or the error and its position. Scalars resolve by YAML 1.2's JSON schema (`True`, `yes`, `~` and `0x1F` are text), except that a float stays the text it was written as (`1.10`, `1e3`); aliases, second documents and tags other than `!!str` and `!` are refused. Where a syntax error is reported and how it is worded after `invalid YAML: ` are the Java parser's own: another implementation must refuse the same texts, and place an alias or a second document where Java does |
| `yaml-binding.json` | Each of a set of YAML values (`v: <value>`) bound to each kind of setting r7 has: `Boolean`, `boolean`, `Integer`, `int`, `Long`, `Double`, `String`, `Duration`, `DataSize`, enums, `HttpStatus`, lists, maps and a record. Holds the bound value (durations and sizes as config files write them, enums by name) or the error. A whole number is a number or text holding one, in range; a boolean is `true` or `false`, or text saying one of them in any ASCII case; an enum is its name as written (spaces around it are dropped), never a number; an empty value is refused where it is not text |
| `human-units.json` | Durations (to milliseconds) and data sizes (to bytes) as config files write them |
| `cidr-ranges.json` | Parsing a `trusted_proxies` or `RemoteAddr` range, and whether it contains an address |
| `request-paths.json` | Percent-decoding a request path, the path guard's verdict (`DOT_SEGMENT`, `BACKSLASH`, ...), and re-encoding the path for the upstream; encoding a query value |
| `safe-headers.json` | The built-in safe lists: headers whose values the journal keeps in plain text |
| `regexes.json` | What `java.util.regex` means by the syntax that other engines read differently (`\h`, `\p{Alnum}`, `.`, hyphens in a class): the characters each pattern matches, and whether it is found in a text. Left out are a case-insensitive match and `\b` beside letters outside ASCII, which the Rust gateway reads by Unicode, and what a newer Unicode version adds |
| `redacted-queries.json` | A query string as the journal records it, with `page` and `q` safe, case-insensitive and case-sensitive |
| `remote-addresses.json` | The client address r7 resolves from the peer, `X-Forwarded-For` and `X-Real-IP`, with `10.0.0.0/8` and `::1/128` trusted |

## Journals (`journal/`)

Each case is a journal directory in `segments/`, as the Java writer left it (`.r7f` segments only;
the writer's own `.seq` and `.ctl` files are not part of the format), and what a tailer that has
never seen the directory makes of it in one pass.

| Case | Segments |
| --- | --- |
| `codec0` | 48 exchanges uncompressed (Codec 0), METADATA, HEADERS and FULL in turn, bodies in one chunk and in three, bodies larger than a block (split entries), a refused upstream head, attributes, a truncation flag, and one exchange that never ends. Two sealed segments |
| `codec2` | The same exchanges as zstd batches (Codec 2), in one sealed segment |
| `damaged-crc` | `codec0` with one byte flipped in the first fragment's payload |
| `damaged-zeroed-block` | `codec0` with the second block of the first segment zeroed |
| `damaged-no-seal` | `codec0` with the first segment's seal magic zeroed: renamed without being sealed |
| `damaged-truncated` | `codec0` with the first segment cut to 40 KB: its seal record declares data past the end |

| File | Holds |
| --- | --- |
| `expected.jsonl` | The JSON lines the tailer writes without bodies (`json.bodies: none`), in order |
| `expected-with-bodies.jsonl` | The same with bodies inline (`json.bodies: inline`) |
| `expected-report.json` | What the tailer reported besides the lines, in order: under `incomplete`, exchanges it ended incomplete or abandoned (with the reason), ends and bodies with no start (orphaned), and body checksum mismatches; under `integrity`, the damage it found (kind, segment, offset, sizes, reason) |

The JSON lines compare byte for byte. The segments carry the time they were written, so they are
inputs: `-Dr7.compat.journal.generate=true` writes new ones (and then the expected files must be
regenerated too). The Rust tailer does the same in `rust/crates/r7-tailer/tests/corpus.rs`.

Journals another writer makes of the same entries are read the same way. The Rust writer writes
the entries of `codec0` and `codec2` again (`cargo run -p r7-journal --example rewrite_corpus --
../compat/journal <dir>`, uncompressed and in zstd batches), and
`-Dr7.compat.journal.foreign=<dir>` has `JournalCompatTest` read each case there and expect
exactly the lines and the report of the Java-written case of its name. CI runs this as the job
"Java tailer reads Rust journals".

## Tailer outputs (`outputs/`)

The files the tailer writes of the journal in `segments/`, whose exchanges repeat bodies, carry
addresses the index has to normalise, and have media types and heads that are missing or
malformed. Two configurations:

| Case | Outputs |
| --- | --- |
| `archive` | WARC files with bodies, of every exchange; lines that point at their records |
| `bodies-apart` | WARC files without bodies, of the exchanges that had one; the bodies in body files; lines that point at both |

| File | Holds |
| --- | --- |
| `*.warc`, `*.bodies`, `*.jsonl` | The file, decompressed |
| `*.cdxj` | The index beside the WARC file |

What differs from run to run is replaced by the tests that compare: record ids, the names of the
files, the time a file was opened, and the offsets and lengths of compressed frames. That those
point at the right frames is checked before they are replaced. The Rust tailer does the same in
`rust/crates/r7-tailer/tests/outputs.rs`.

`-Dr7.compat.outputs.generate=true` writes a new segment; the expected files must then be
regenerated too.

## Checkpoints (`checkpoints/`)

Either tailer can carry on where the other stopped, so each must leave the same checkpoint file
and read it. The cases are one journal uncompressed (`codec0`) and as zstd batches (`codec2`), of
two sealed segments. A first run sees only the first segment, and its consumer refuses the
exchange `refused`; a second run starts from the file and sees both.

| File | Holds |
| --- | --- |
| `checkpoints.properties` | What the first run leaves in `.r7_checkpoints`, in order and without the time. Where two exchanges began in one batch, the last number of `open.0` may be the sequence of either |
| `expected-before.txt`, `expected-after.txt` | The exchanges each run delivers, with their request bodies |

The segments are inputs: `-Dr7.compat.checkpoints.generate=true` writes new ones. The Rust tailer
does the same in `rust/crates/r7-tailer/tests/checkpoints.rs`.

## HTTP scripts (`http/`)

Raw requests sent to the gateway in front of a recording upstream, and the bytes each side saw.
Every script runs against one gateway started from `http/routes.yaml` and `http/server.yaml`,
one script after another. The Rust gateway runs the same scripts the same way in
`rust/crates/r7-server/tests/http_compat.rs`.

| File | Holds |
| --- | --- |
| `request.txt` | The bytes the client sends, as one write |
| `upstream.txt` | Optional: the upstream's answer to every request of this script. Without it, `200 OK` with `Content-Type: text/plain`, `Content-Length: 2` and `ok`. An empty file closes the connection without an answer |
| `expected-upstream.txt` | Every request the upstream received, in order, on whichever connection |
| `expected-response.txt` | What the client received |
| `expected-journal.json` | The exchanges the gateway journaled, as the JSON tailer writes them with bodies inline, in the order they began. Request ids, times, durations and ports are tokens |
| `expected-metrics.json` | What the script added to the counters of the management port's status: each by its path, `listener.` for `connector_statistics`, the others by route id. Times, latencies and journal sizes are left out |

The files hold bytes in a text form: every byte as itself, except `\r`, `\n`, `\t`, `\\` and
`\xHH` for any other byte outside printable ASCII. Line breaks in a file are only for reading and
are not part of the bytes; written files break the line after each `\n`.

A runner provides:

| Variable | Value |
| --- | --- |
| `COMPAT_GATEWAY_PORT`, `COMPAT_MANAGEMENT_PORT` | Free ports for the gateway's two listeners on 127.0.0.1 |
| `COMPAT_UPSTREAM_PORT` | The recording upstream's port on 127.0.0.1 |
| `COMPAT_DEAD_PORT` | A port nothing listens on |
| `COMPAT_WORK_DIR` | An empty directory for the journal |

The client connects from 127.0.0.1, which `server.yaml` trusts as a proxy. It sends the request
and reads until the gateway closes the connection, or sends nothing for 1 s. Then it waits 200 ms,
and after that until no request is still arriving at the upstream (at most 1.5 s more).

The upstream keeps every connection open while it is idle between requests. It reads one request
at a time: the head, then a body by its `Content-Length`, or chunks up to the last chunk and the
trailers' empty line. Once a request has begun, 500 ms of silence, the end of the connection or a
framing it cannot read on (a chunk size that is not hex) ends it as incomplete: it records what
arrived and closes the connection. It answers each complete request with the script's answer,
and closes the connection after an answer that is a `101` or says `Connection: close`. A request
that began during an earlier script is neither recorded nor answered.

Before comparing, both sides are normalised: in each message's head, the value of `Date` becomes
`<date>`, and of `X-Request-Id`, and of an `X-Correlation-Id` that is a request id r7 made up
(16 base58 characters), becomes `<request-id>` (bodies are framed as HTTP frames them, so
their bytes are never touched), and the gateway's and upstream's port numbers become
`<gateway-port>` and `<upstream-port>`. The files hold what the Java gateway sent, byte for byte
after that.

What is compared is what a client or an upstream can rely on, not how the bytes were laid out:

- The status code and reason, the header fields and their values, and the body's bytes.
- Header names compare in any case, and the fields in any order, except that the values of one
  name keep theirs. `Date` is not compared.
- A body compares by its data, framed by a length or by chunks: `Content-Length` and
  `Transfer-Encoding` are not compared, and chunk sizes, extensions and trailers are left out. A
  body shorter than its framing promised still counts as cut short, on both sides.
- An answer the HTTP layer gives on its own, a 4xx or 5xx with no body and no `Content-Type`
  that closes the connection, compares by its status code only: the reason is that layer's
  wording, the other side may say why in a body, and it answers an HTTP/1.0 request in HTTP/1.0.
- A request the upstream received only part of, because the gateway gave up on it, does not
  count: the upstream never had a whole request.

The journals are compared by the Java tailer reading both: `R7_COMPAT_JOURNALS=<empty dir>` has the
Rust runner keep its gateway's journal there, with the time each script began, and
`-Dr7.compat.http.journals=<dir>` has `ForeignHttpJournalTest` (r7-helidon) read it and expect
`expected-journal.json` of each script, down to:

- Header names in any case, with the values of a repeated name together, as hyper gives them.
- A request Helidon refuses before the Java gateway sees it is in no Java journal. Where hyper lets
  it through, r7 refuses it itself and has it on record as unrouted.
- The scripts in `hyper-divergences.txt`.

The counters are compared for every script not in `hyper-divergences.txt`, apart from two of the
listener's: a request Helidon refuses before the Java gateway sees it, and hyper lets through, is
counted by the Rust one; and a body read from the upstream but not sent (a filter made the answer a
`204` or `205`) is in Java's `bytes_sent` and not in Rust's.

`hyper-divergences.txt` lists the scripts the Rust gateway answers differently because hyper
reads HTTP/1.1 differently from Helidon, each with the reason. The Rust runner checks they still
differ, so the list stays true.

## Management port (`management/`)

The management port of a gateway started from `management/routes.yaml` and
`management/server.yaml`, with the variables of the HTTP scripts and an upstream that answers every
request with `200 OK` and `ok`. The runner waits until the health checks have found the dead
targets, then sends each line of `requests.txt` on a connection of its own, with
`Host: api.example.com`, `Content-Length: 0` and `Connection: close`. The Rust gateway runs the
same in `rust/crates/r7-server/tests/management.rs`.

| File | Holds |
| --- | --- |
| `expected-status.json` | The status JSON after the requests. Times, durations, sizes that depend on compression or the machine, ports and directories are tokens, and each list of a sparkline is its length |
| `expected-metrics.txt` | `/metrics` after the requests, with the same values as tokens |
| `asks.json`, `expected-answers.json` | Requests to the management port, and what it answers: the status, the headers with the hash of the page's script as a token, and whether there is a body |

Everything compares as it is, the order of fields and series included, but for what only one of the
two has: the `r7_jvm_` series and the fields of `system.memory` are the JVM's, and the Rust gateway
has `r7_process_resident_bytes` and `resident` instead.

## Java-isms fixed before the port

Java behaviour a second implementation should not have to imitate is fixed in Java first, so that
the fixed form becomes the contract, and the files here are regenerated with the fix:

- Configuration errors are one line each, `file:line:column: path: message`, then a line
  counting them; the messages name YAML shapes and r7's own terms, never a Java type.
- The effective configuration, like the management view it copies, writes durations and sizes as
  a config file does, in the largest unit that holds the value exactly: `d`, `h`, `m`, `s`, `ms`,
  else `ns` for a duration (`60s` is written `1m`); `gb`, `mb`, `kb`, else `b` for a size,
  journal body caps included (`65536` is written `64kb`). Zero is `0ms` and `0b`, and a negative
  duration is written in `ns`. Node summaries name values the same way (`RequestSizeLimit (10mb)`,
  the upstream's target URLs). A filter's `args` are the exception: they are shown as the file
  wrote them, sensitive values masked, so `refill_period: 60s` stays `60s` there.
- Addresses must be written in full (`10.0.0.0/8`, never `10.0.0/8` or an IPv4-mapped IPv6
  form), plainly (no `[::1]` brackets or `%eth0` zone), with ASCII digits, and a path whose
  escapes are not UTF-8 is refused with `400`.
- Numbers r7 reads from text, such as an HTTP status, are ASCII digits: `Integer.parseInt` also
  read `２００` as 200.
- A list that holds an empty entry is refused (`holds an empty entry: give an origin, or remove
  the entry`) rather than handing the filter a null: a null Cors origin crashed startup, and a null
  Cors method was sent as `GET,null`.
- A `routes.yaml` entry is read as written or refused, never half-read: a `filters` entry naming
  two filters is refused rather than keeping the first, an empty entry (`-` alone) in `routes`,
  `filters` or `upstream.targets` is refused at its line, and the predicates of one `match` entry
  are built, shown and reported in the order they are written.
- Messages name values as a config file writes them: `received 2`, `Sample: 0.0000001` (not Java's
  `2.0` and `1.0E-7`), and a `leg` written as a list is `received a list`, not its `toString()`. A
  character outside ISO-8859-1 is named by its code point and counted in characters as written
  (`U+1F600 at index 4`), not as UTF-16 halves.
- YAML limits are refused in r7's words at their place: mappings and lists nested more than 100
  levels deep (Jackson's own limit was 500, named its constraint class and had no position), and a
  `%YAML` directive other than `1.x` (`invalid YAML: %YAML 2.0 is a version r7 does not read`).
- Filter messages name settings and durations as the file writes them: `same_site` (not
  `sameSite`), `must be at least 1m` (not `PT1M`), a RateLimiter refill problem under
  `refill_period` (not a path `refill_tokens/refill_period` no line can be found for), and a
  BasicAuth realm's characters by code point. A JwtAuth URL that is not a URL says so without
  `java.net.URI`'s own text (`Illegal character in authority at index 12: ...`, `unknown protocol`).
- A config file over 3,145,728 characters (the YAML parser's per-document limit, counted here
  over the whole file, so a few characters stricter than the parser past a leading `---`) is
  refused before it is parsed: `a config file holds at most 3145728 characters; this one has N`,
  not the parser's `The incoming YAML document exceeds the limit` at wherever it had read to. Not a vector: the
  input would be 3 MiB; `YamlSizeLimitTest` and the Rust loader's test assert the same line.

## Where the port does not follow Java's libraries

The contract is the configuration, the journal and r7's own answers. How a Java library behaves
inside is not part of it: where a standard or a maintained crate covers the job, the Rust gateway
follows that, and the difference is listed here.

- `RateLimiter` runs on `governor`'s GCRA (one token every `refill_period / refill_tokens`, up to
  `capacity`), not a Bucket4j port. A bucket that has refilled is dropped, and past `max_buckets`
  a new client's bucket replaces the one used longest ago. `max_bucket_ttl` was removed from the
  configuration in both: the right TTL follows from the refill, so the setting only ever made
  the limit weaker.
- `JwtAuth` keys follow RFC 7517: a key that is not understood, is missing a member or is out of
  range is left out and the rest of the set used (nimbus refused the whole set over one bad key).
  A key fetch gets 2 s to connect and 5 s in all, reads at most 512 KiB, follows at most 5
  redirects within one scheme and is not retried; keys are refreshed in the background in the
  last tenth of `jwks_cache_duration`. The documented rules hold: `503` with `Retry-After: 5` when
  keys cannot be had, and an unknown key id fetches again at most twice per 30 seconds, else `401`.
- Reason phrases are RFC 9110's on every answer of r7, so `413 Content Too Large`,
  `414 URI Too Long` and `416 Range Not Satisfiable`: the client is sent what the journal records
  (Helidon's older phrases went out, and r7's were journaled).
- A filter that fails with an exception nobody expects, and a route that neither answers nor has
  an upstream, are answered with r7's own `500 Internal Server Error`, journaled and completed
  like any other exchange. They were the server's `500`, and left no journal record.
- `RewritePath` refuses a query value with a control character in it with `400`; it failed with
  the `500` above.
- The index key of an address (`url-keys.json`) follows the Python `surt` module, which pywb looks
  pages up with. Where jwarc differs from it the corpus has no value: an escape in a host is
  decoded before the host is lowercased and split at its dots (`http://%45xample.com/` is
  `com,example)/`; jwarc gives `com,Example)/`).
