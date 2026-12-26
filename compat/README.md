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

Without the property the same tests compare and fail on any difference, naming the file and
showing both versions. Regenerate when the change is intended, and review the diff as part of
the change: it is the user-visible part of it.

| Directory | Written by |
| --- | --- |
| `config/gateway/` | `GatewayConfigCompatTest` (r7-server-blocking) |
| `config/tailer/` | `TailerConfigCompatTest` (r7-tailer) |
| `config/reaper/` | `ReaperConfigCompatTest` (r7-reaper) |
| `config/environment.json` | `GatewayConfigCompatTest` |
| `vectors/` | `CompatVectorsTest` (r7-server-blocking); `yaml-trees.json`: `YamlTreeVectorsTest` (r7-config); `yaml-binding.json`: `YamlBindingVectorsTest` (r7-server-blocking) |
| `journal/` | `JournalCompatTest` (r7-tailer) |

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
| `yaml-binding.json` | Each of a set of YAML values (`v: <value>`) bound to each kind of setting r7 has: `Boolean`, `boolean`, `Integer`, `int`, `Long`, `Double`, `String`, `Duration`, `DataSize`, enums, `HttpStatus`, lists, maps and a record. Holds the bound value (durations and sizes as config files write them, enums by name) or the error. A whole number is a number or text holding one, in range; a boolean is `true` or `false`, or text saying one of them in any case; an enum is its name as written, never a number; an empty value is refused where it is not text |
| `human-units.json` | Durations (to milliseconds) and data sizes (to bytes) as config files write them |
| `cidr-ranges.json` | Parsing a `trusted_proxies` or `RemoteAddr` range, and whether it contains an address |
| `request-paths.json` | Percent-decoding a request path, the path guard's verdict (`DOT_SEGMENT`, `BACKSLASH`, ...), and re-encoding the path for the upstream; encoding a query value |
| `safe-headers.json` | The built-in safe lists: headers whose values the journal keeps in plain text |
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
regenerated too).

## Known Java-isms

Configuration errors are one line each, `file:line:column: path: message`, then a line counting
them; the messages name YAML shapes and r7's own terms, never a Java type.

The corpus still records Java as it is in a few places a second implementation should not have
to imitate: Java `toString()` forms in the management view (`destination`,
the upstream node's `summary`) and ISO-8601 durations such as `PT30S`. These are fixed in Java first, so that the message becomes the contract, and the files here are regenerated with the fix.
