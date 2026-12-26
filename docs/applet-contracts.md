# Applet contracts

Versioned applet contracts describe the values, outcomes, streams, execution
backend and declared effects at a named applet boundary. They add a checked
interface to the existing manifest call syntax; they do not generate wrapper
source or make an applet safe by themselves. These are current-source features
and require a source build. Published 0.9.0-rc.4 and the retained 0.8.0 binary
do not include them.

## Inspect the catalog

```sh
execute applets list
execute applets list --names
execute applets list --signatures
execute applets search "sort a list" --limit 5
execute applets search "list files" --json
execute applets inspect printf
execute applets inspect "count lines"
execute applets inspect "text.replace" --json=compact
execute applets inspect "text.replace" --json=compact --verbose
execute applets list --manifest-dir ./my-applets
execute applets list --manifest-catalog ./my-applets.catalog
```

`--manifest-dir` retains its directory or single-manifest JSON file behavior.
`--manifest-catalog` explicitly selects one packed catalog file; the selectors
are mutually exclusive. No catalog is merged or selected automatically.

Without an explicit selector, the default manifest directory is the first of
these that exists: `manifests` beside the executable's `bin` directory, then
`share/execute/manifests` there (the native package layout), then the
development source `manifests` folder in debug builds. Its applets are served
from the bundled index compiled into the binary, which records each manifest's
name, phrases, byte size and SHA-256 digest. The directory must contain exactly
the bundled `.json` file names. An extra, missing or non-regular `.json` entry
is refused with an error that names `--manifest-dir`, and other files in the
directory are ignored. A manifest's on-disk size and content digest are checked
when that applet is first used, so an edit that keeps the byte size is detected.
A changed manifest fails closed with this error:

    manifest awk.json in <directory> differs from the bundled copy; pass --manifest-dir <directory> to load edited manifests as files

The registry never switches to the file's content after handing out manifests.
`check` verifies every bundled entry at load time and reports the same
diagnostic. To run an intentionally edited manifest, pass its directory with
`--manifest-dir` (or a packed file with `--manifest-catalog`). An explicit
directory or catalog always gets full validation and is not compared with the
index. Editing a system-wide directory needs root in any case.

`list` without a mode returns protocol `execute.applets/1` with applets sorted by
canonical name. `--names` prints only one canonical name per line. `--signatures`
prints one callable signature and a description summary of at most 30 UTF-8 bytes
per line, derived from the validated parameter and output schemas. Summaries end
at word boundaries and use an ellipsis when truncated. Full descriptions and
examples remain available in the JSON list, inspect, and search results. Text
output visibly escapes terminal controls and line separators so manifest text
stays on one line.
`search` ranks name, phrase, description, and parameter matches using token
overlap and edit distance; it does not execute
applets. `--json` returns protocol `execute.applet-search/1` with scores,
signatures, and descriptions. The default result limit is 10; `--limit` accepts
1 through 100. `inspect` returns `execute.applet/1`; canonical names and phrases
resolve to the same validated manifest. An unmatched inspect query includes up
to three ranked suggestions. `--json=compact` omits the argv template for
in-process applets because it is implementation detail; `--verbose` restores it.
Discovery validates manifest data without locating or launching executables.
Native availability is deliberately reported as not checked: a binary may be
missing, resolve differently from another cwd or PATH, require credentials, or
reject its argv. Direct quoted commands remain available separately from catalog
discovery.

Each inspected applet includes its canonical name and aliases, resolved
parameter schema, ordered argv template, stdin/stdout contract and execution
metadata. A `cacheable` declaration does not prove purity, and an
`uncertain_on_failure` declaration guides recovery without guaranteeing exactly
once effects. Use this view to inspect the declared interface, then use the
versioned fields below for typed values and backend behavior.

A manifest may declare `replayable_stream: true` when the applet's output
starts again from its first byte on every start, as a reader of a growing file
does. A checkpointed listener records the producer's byte offset with each
admitted record; for a replayable stream it skips the committed bytes after a
restart and refuses a producer that ends before that offset. Without the
declaration, which is right for live event sources, a restarted listener reads
from the producer's first byte and nothing is skipped or refused.

Shipped manifests describe what each applet returns and put a `description` on
each in-process parameter. In-process manifests also include one or two
`examples`, each with a `.program` source string and its JSON `expected_output`.
The catalog test parses and checks each example, executes the applet, and
compares its returned value with the declared output; filesystem examples use
an isolated temporary working directory.

Two other declarations have runtime consequences. For an in-process applet, the
declared `effects` decide checkpoint [retry safety](language.md#retry-safety): reads or
no effects are retry-safe, anything else is uncertain after a crash. A manifest may also
declare `build_feature` (`remote` or `desktop`); in a lean build its inspected contract
shows `requires_full_build` and the applet refuses to run with a message that says to use
the full build.

## Alternative parameters

A manifest may declare `parameter_alternatives` when an invocation accepts
several combinations of inputs. Each rule has a single-line `message` and an
`any_of` list of branches; each branch is a nonempty list of predicates that
must all match. For example:

```json
{
  "parameter_alternatives": [{
  "message": "choose a literal or a file",
  "any_of": [
    [{"test": "present", "parameter": "literal"},
     {"test": "absent", "parameter": "file"}],
    [{"test": "absent", "parameter": "literal"},
     {"test": "nonempty", "parameter": "file"}]
  ]
  }]
}
```

Each predicate names one `parameter` and has a `test` field. `src/manifest.rs`
accepts exactly the eleven tests below and refuses unknown tests and unknown
fields.

| Test | Extra fields | Matches when |
| --- | --- | --- |
| `present` | none | The parameter is supplied. |
| `absent` | none | The parameter is not supplied. |
| `nonempty` | none | The parameter is a string or path with at least one byte. Type must be `string` or `path`. |
| `positive_integer` | none | The parameter is an exact JSON integer greater than zero. Type must be `integer` or `unsigned_integer`. |
| `nonnegative_integer` | none | The parameter is an exact JSON integer zero or greater. Type must be `integer` or `unsigned_integer`. |
| `nonzero_integer` | none | The parameter is an exact JSON integer other than zero. Type must be `integer` or `unsigned_integer`. |
| `negative_integer` | none | The parameter is an exact JSON integer less than zero. Type must be `integer`. |
| `boolean` | `value` (boolean) | The parameter is the JSON boolean `value`. Type must be `boolean`. |
| `string_not_equals` | `value` (string) | The parameter is absent, or it is a string other than `value`. Type must be `string` or `path`. |
| `number_range` | `minimum`, `maximum` (integers) | The parameter is a number within the inclusive bounds. Type must be `integer`, `unsigned_integer`, `number` or `json`. |
| `number_range_by_representation` | `based_on` (string), `representation` (`integer` or `float`), `minimum`, `maximum` (integers) | The parameter is a number within the inclusive bounds, and the `based_on` value has the stated representation. Type must be `integer`, `number` or `json`. |

A value predicate does not match when its parameter is absent, except that
`string_not_equals` matches an absent parameter. Apart from `present` and
`absent`, a predicate whose parameter is a reference is checked after the
reference resolves. `number_range` and `number_range_by_representation` bounds
must fit within ±2^53 so integer-to-binary64 conversion is exact. The integer
predicates match exact signed or unsigned JSON integers without converting
through floating point. For `number_range_by_representation`, `based_on` must
name a different parameter declared as `json`. Its value has the `integer`
representation when it is a JSON integer such as `2`, and the `float`
representation for any other JSON number such as `2.0` or `2.5`. A `based_on`
value that is not a number does not match.

For example, this rule refuses the value `stdout` for a string parameter named
`output`:

```json
{
  "message": "output must not be stdout",
  "any_of": [[{"test": "string_not_equals", "parameter": "output", "value": "stdout"}]]
}
```

The shipped `number.round` manifest (`manifests/core.number_round.json`) uses
`number_range_by_representation` to bound `digits` by the form of `value`: -38
through 38 for integer values and -308 through 308 for fractional values. Its
rule also has an `absent` branch, so omitting `digits` is accepted.

A manifest is refused if a rule names an undeclared parameter, has the wrong
parameter type, has an empty or oversized message, or exceeds 32 rules, 32
branches per rule or 32 predicates per branch. Checking rejects a call only when
every branch is known to fail; values supplied by references are checked after
resolution before execution.

Inspection shows the raw rules under `parameter_alternatives` and a JSON Schema
projection under `parameters_schema.allOf`. Each rule becomes an `anyOf` over its
branches, and each branch becomes an `allOf` over its predicate schemas. Most
predicates use standard keywords: `present` requires the name, `absent` forbids
it, `nonempty` uses `minLength` 1, the integer predicates use `type` `integer`
with `exclusiveMinimum`, `exclusiveMaximum` or `not` and `const` for zero,
`boolean` uses `const`, `string_not_equals` uses `not` and `const`, and
`number_range` uses `type` `number` with `minimum` and `maximum`. A standard
validator can check these projections against a literal document with two
exceptions:

- `number_range_by_representation` projects only `required` entries for the
  parameter and `based_on`, plus the Execute extension
  `x-number-range-by-representation`, which records the parameter, `based_on`,
  representation and bounds. Standard JSON Schema cannot distinguish the JSON
  integer `2` from `2.0` as a representation, and it ignores unknown `x-`
  keywords. A standard validator therefore enforces only that both parameters
  are present. Execute enforces the range itself, and a validator must
  understand the extension to enforce it.
- The integer predicates project to `type` `integer`. Draft 6 and later JSON
  Schema accept `1.0` as an integer, but Execute's integer predicates match only
  exact JSON integers, so a standard validator can accept a value that Execute
  refuses.

Projections cannot evaluate references, which are resolved only at runtime.
Use the projection for external checks as a partial check, not as a
replacement for Execute's checks. Helper invocations bypass manifests, so
applet implementations must continue to validate their own inputs.

Applet parameter types `integer` and `unsigned_integer` accept exact signed
64-bit and nonnegative platform-sized integer values respectively. Workflow
`accept ... as integer` inputs remain signed 64-bit values; references to them
can supply an unsigned parameter only when their resolved value fits its
declared domain.

## A manifest with typed output

A manifest can keep the ordinary named-applet parameter and argv mapping while
declaring its output schema. This `text.matches` adapter uses the bundled
`execute-applet` command and sends the declared parameters as one compact JSON
argument:

```json
{
  "name": "text.matches",
  "binary": "execute-applet",
  "parameters": {
    "text": { "type": "string", "required": true },
    "needle": { "type": "string", "required": true }
  },
  "arguments": [
    { "literal": "text.matches" },
    { "literal": "--args" },
    { "json_arguments": true }
  ],
  "contract": {
    "version": 1,
    "backend": "command",
    "output": {
      "type": "record",
      "encoding": "json",
      "fields": {
        "matches": { "type": "boolean" },
        "count": { "type": "integer" },
        "byte_offsets": { "type": "json" }
      },
      "required": ["matches", "count", "byte_offsets"]
    }
  }
}
```

Set `backend` to `in_process` and `binary` to `@execute-applet` to run one of
the bundled generic operations inside the interpreter. For a persistent helper,
use `backend: "json_lines_worker"`, `binary: "execute-applet"`, and
`lifecycle: {"kind":"json_lines"}`. The same `.program` invocation works for
all three backends:

```text
accept text as text
accept needle as text
run text.matches with text text and needle needle as result
take boolean at "/matches" from result as found
if found is true
  run "printf" with arguments ["found\n"]
otherwise
  run "printf" with arguments ["not found\n"]
```

The output schema is checked when the applet result is bound to `result`.
Selection then supplies an ordinary typed boolean to the program's condition.
Without `as result`, the applet's raw output bytes remain the pipeline value;
typed decoding does not rewrite stdout or a later native pipe. JSON- and
record-valued parameters use the explicit `json_parameter` mapping for one
parameter or `json_arguments` to encode the entire argument map. They cannot
be passed through ordinary scalar `parameter` or `spread` nodes.

Native pipes carry the producer's stdout bytes directly. Preflight checks both
the declared value schemas and wire encodings: raw text cannot feed JSON stdin,
while JSON-encoded text can feed a JSON stdin port. Semantic widening such as
Number to JSON applies to typed values and does not rewrite raw pipe bytes.
Output normalization such as `trim_final_lf` also runs only during decoding.
Bind that value before passing it as a typed parameter; direct pipes into typed
stdin reject this normalization mismatch. Bytes stdin still accepts the raw bytes.

## Input and output types

Legacy manifests that omit `contract` remain command applets with one-shot
lifecycle and raw output. A v1 contract defaults to `backend: "command"` and
the one-shot lifecycle. Unknown contract keys and unsupported versions are
errors during catalog validation.

Manifest parameters may use `"type":"number"` for any JSON number, including
fractional values, `"type":"integer"` for signed 64-bit integers, or
`"type":"unsigned_integer"` for nonnegative platform-sized integers. These
numeric parameter types may declare inclusive `minimum` and `maximum` bounds;
they appear in the parameter JSON Schema and are checked again after dynamic
references resolve. Numeric bounds on other parameter types are rejected.

| Contract type | Wire form and validation |
| --- | --- |
| `bytes` | Raw bytes only. It has no typed binding. |
| `text` | UTF-8 text, either raw bytes or a JSON string. Empty text is valid. |
| `path` | A contract-only semantic string. Raw form must be UTF-8; JSON form must be a JSON string. It must be nonempty and contain no NUL. A path parameter accepts a string literal or text result reference and emits exactly one argv item. Path output uses the existing text binding type. A leading `~/` (or `~` alone) in a path parameter's value expands to the home directory before the applet sees it, for command applets and in-process `fs.*` applets alike; `~user` is not expanded. Argv text that is not a path parameter, and every string parameter, stay literal. |
| `integer` | JSON signed 64-bit integer. |
| `unsigned_integer` | Nonnegative JSON unsigned 64-bit integer. This domain stays distinct from `integer` and `usize` when checking typed port compatibility. |
| `usize` | Nonnegative JSON integer in the current platform's `usize` domain. This is the port type for parameters declared `unsigned_integer`; compatibility checks account for 32-bit and 64-bit bounds. |
| `number` | Any finite JSON number, including integers and fractional values. |
| `boolean` | JSON boolean. |
| `json` | Any complete JSON value. |
| `record` | JSON object checked against recursively declared fields and required names. Undeclared fields and byte fields are rejected. A field of type `json` accepts any JSON value, including arrays and nested objects. |
| `list` | JSON array checked item by item against its recursive `items` schema. Lists cannot contain raw-byte values; a top-level list output uses JSON encoding. |

An output schema requires an explicit `encoding`. Text and path accept `raw` or
`json`; integer, unsigned_integer, usize, number, boolean, json, record and
list require `json`; bytes require `raw`.
`trim_final_lf: true` is permitted only for raw text or path, and removes one
final LF only. It does not trim spaces, remove CR, or normalize line endings.
There is no nominal Path value in the `.program` AST: path semantics are checked
at the manifest boundary, while program bindings remain text.

Recursive `ValueSchema` values support scalars, records and lists. Records may
declare `fields` and `required`; lists declare `items`. Records stay closed by
default. A record can accept arbitrary property names with
`additionalProperties`, whose value is a recursive schema; `min_properties` and
`max_properties` constrain the number of keys. For example, an open string map
uses `{"type":"record","fields":{},"additionalProperties":{"type":"text"}}`.
The parameter form uses `additional_properties` with a parameter field schema.
`scalar_only: true` on a JSON value schema restricts it to text, number or
boolean values, and `nonempty: true` on text rejects empty, whitespace-only or
NUL-containing strings. Those structural fields are rejected on other schema
kinds. `nullable: true` explicitly permits JSON
`null` in addition to the declared type, including for nested record fields and
list items. Bytes cannot be nullable or embedded in a JSON record/list.
For typed connections, every field a producer may emit must be accepted by
the consumer, and every consumer-required field must be guaranteed by the
producer. A consumer may declare additional optional fields.

Text schemas may restrict values with a nonempty `enum` array:

```json
{"type":"text","enum":["json","yaml"]}
```

An enum validates literals and runtime values at the typed boundary. For a
port connection, every value allowed by the producer must be accepted by the
consumer: an enum containing only `json` can feed one containing `json` and
`yaml`, while unconstrained text or an enum containing `xml` cannot. Graph
preflight uses a declared allowed value when it validates a parameter binding.

Input text schemas may also set `single_line: true` to reject carriage returns
and line feeds. The empty string remains valid. Literal values are checked
statically; references are checked when their values are resolved.

## Named applet ports

The optional `contract.ports` object describes typed `inputs`, `outputs` and
`events` by identifier. An input port maps to a manifest parameter of the same
name. The special `stdin` input is available only when the manifest accepts
stdin and must declare an encoding. Bytes use `raw`; text and path accept `raw`
or `json`; integer, number, boolean, JSON, record and list values use `json`. Ordinary
named parameters are already typed values and do not take a per-port encoding.
When a parameter is declared as generic JSON but its input port is `number`, the
contract refines it to a finite JSON number and rejects other JSON values during
canonical invocation validation.

An output port is selected from the contract's canonical decoded output. Its
optional `pointer` is an RFC 6901 JSON Pointer; multiple fields from one record
must use explicit pointers. If `result_envelope` is enabled, pointers address
the envelope fields, including `/value`, `/outcome`, `/kind`,
`/effect_certainty` and `/status`; the
declared success value becomes nullable because non-success envelopes carry
`null`. Output ports use the top-level output encoding and cannot override it.
`delivery` describes `single`, `records` or `events` delivery. A `records`
output can select a list and declare the item's schema as the port schema.
Event namespace entries must use `events` delivery and carry payload metadata;
they do not add a local stdout transport. `sensitivity` classifies a port as
`public`, `internal`, `confidential`, `secret` or `unknown` (the default).
Unknown is retained as a distinct conservative label for graph/security policy
decisions; the label alone does not sanitize a payload or create an OS sandbox.

For example, a helper that accepts one path parameter and returns its contents
could declare:

```json
{
  "contract": {
    "version": 1,
    "output": { "type": "record", "encoding": "json", "fields": {
      "content": { "type": "text" },
      "snapshot": { "type": "text" }
    }, "required": ["content", "snapshot"] },
    "ports": {
      "inputs": {
        "path": { "schema": { "type": "path" }, "delivery": "single", "sensitivity": "internal" }
      },
      "outputs": {
        "content": { "schema": { "type": "text" }, "delivery": "single", "pointer": "/content", "sensitivity": "confidential" },
        "snapshot": { "schema": { "type": "text" }, "delivery": "single", "pointer": "/snapshot", "sensitivity": "internal" }
      },
      "events": {
        "changed": { "schema": { "type": "json" }, "delivery": "events", "sensitivity": "unknown" }
      }
    }
  }
}
```

Remote applet descriptors use these ports to validate request values, outputs
and event payloads. Port declarations do not change the call syntax or raw
pipeline bytes of a local command applet.

## Per-applet environment

An optional `contract.environment` declares environment changes for command and
JSON-lines-worker applets:

```json
"environment": {
  "set": { "LC_ALL": "C" },
  "unset": ["LANG"]
}
```

Names must be portable environment identifiers, values cannot contain NUL, and
the same name cannot appear in both `set` and `unset`. At launch, removals are
applied to the inherited environment first, then explicit values override it.
A worker receives the resolved environment when it starts, and that snapshot is
part of its reuse identity. With a capability policy, each name in `set` must
also be in that applet grant's environment allowlist; an `unset` name may be
removed without being granted. Other backends reject this field until they
support its semantics. Discovery and Debug output reveal the set/unset names,
not the values; the values remain part of manifest/runtime identity. Keep
credentials in an explicit secret source rather than embedding them in a
manifest.

## Outcomes and explicit routing

With no `outcomes` table, status zero is `success` and every other status is a
failure. A contract can name statuses as `success`, `absence`, `failure` or
`retryable`. Statuses and names must be unique. Only a `success` outcome is
implicitly accepted. An absence or error does not silently become an empty value,
false condition or skipped result.

Each declared status may also set `effect_certainty` to `not_started`,
`known_response` or `uncertain`. If omitted, success and absence default to
`known_response`, while failure and retryable default to `uncertain`. This
describes whether the host knows that an applet effect started or completed; it
does not make a retry safe. Signals, spawn failures, timeouts, cancellation and
transport failures do not receive fabricated applet outcome classifications.

`and keep status as name` explicitly captures the native-style status for a
single applet call outside a native pipe group. A captured non-success can then
continue into program control flow. Use `result_envelope: true` when the typed
success value and its classified outcome should travel together:

```json
{
  "name": "file.snapshot",
  "binary": "execute-applet",
  "parameters": { "path": { "type": "path", "required": true } },
  "arguments": [
    { "literal": "fs.read" },
    { "literal": "--args" },
    { "json_arguments": true }
  ],
  "contract": {
    "version": 1,
    "backend": "command",
    "output": { "type": "json", "encoding": "json" },
    "outcomes": [
      { "status": 0, "name": "present", "kind": "success", "effect_certainty": "known_response" },
      { "status": 1, "name": "absence", "kind": "absence", "effect_certainty": "known_response" },
      { "status": 2, "name": "invalid", "kind": "failure", "effect_certainty": "uncertain" },
      { "status": 75, "name": "retryable", "kind": "retryable", "effect_certainty": "uncertain" }
    ],
    "result_envelope": true
  }
}
```

```text
accept path as text
run file.snapshot with path path as reply and keep status as code
take text at "/outcome" from reply as outcome
take text at "/effect_certainty" from reply as certainty
take integer at "/status" from reply as reported_status
if certainty is "uncertain"
  run "printf" with arguments ["inspect before retry (status %s)\n", reported_status]
otherwise
  if outcome is "absence"
    run "printf" with arguments ["missing (status %s)\n", reported_status]
  otherwise
    take text at "/value/content" from reply as contents
    run "printf" with arguments ["%s", contents]
```

The envelope has `{value, outcome, kind, effect_certainty, status}`. On success,
`value` is decoded by the declared output schema. For a declared non-success,
`value` is null and the other fields preserve the classified outcome, effect
certainty and actual status. The envelope's canonical value schema is exposed
as `execution.result_envelope_schema` in discovery and by
`AppletContract::result_envelope_schema()` in Rust. On an outcomes table,
certainty uses the per-status declaration or the defaults above; without a
table, status-zero success is `known_response` and other statuses are
`uncertain`.
An envelope does not itself authorize continuation: capture status explicitly
as shown. Unlisted nonzero statuses remain failures. Signals, spawn failures,
timeouts, cancellation and transport errors remain runtime errors rather than
fabricated applet outcomes. Status-bound calls cannot be cached or placed in a
native pipe group.

Legacy cache entries continue to contain the original raw stdout bytes. A v1
contract cache entry preserves the native status alongside raw stdout, so a
cache hit is classified and decoded through the same outcome and type checks as
a fresh call. The typed result envelope therefore keeps the actual recorded
status. Non-success results are not cached: they fail unless status is
explicitly captured, and status-bound calls are excluded from caching.

## Execution backends and lifetimes

| Backend | Behavior and limits |
| --- | --- |
| `command` | Launches the manifest executable once per invocation with literal argv. It uses the native process supervisor and can join native `pipe to` groups. |
| `in_process` | Calls a bundled generic operation in the interpreter process. It does not launch an applet process and cannot join a native pipe group. Selected bounded CPU loops cooperatively check workflow cancellation, the per-call `--command-timeout-ms` budget and the parent total deadline. A synchronous OS call or library routine without checkpoints can still return after the budget; an interrupted started applet has uncertain effect certainty. Since the operation runs with the host interpreter, it is not eligible for the OS command sandbox. |
| `json_lines_worker` | Sends framed requests to a persistent helper process. It cannot join a native pipe group or use the applet cache. The worker is shared by registry clones, serializes requests per worker, and is reaped when its registry pool is dropped. Sensitivity labels are retained with each live worker and included in the preflight floor of workflows that invoke that applet; a concurrent request rechecks the retained labels after acquiring the worker slot. The history is discarded when the worker process is destroyed. The pool defaults to 16 identities and can be configured from 1 through 1024; a full pool rejects a new identity without spawning or evicting a healthy worker. This backend is supported on Unix and native Windows x64/ARM64. Windows workers join an owned Job Object before running and use the same frame, timeout and cancellation limits. |
| `program_module` | Interface 1 executes a prevalidated finite export in a private scope. Interface 2 declares a scheduled or native-listener `.program` service whose lifetime belongs to a graph node and whose handler emits one typed event. Both use preloaded local source, package dependencies, the caller's runtime and normal supervision; details are in the [program module guide](program-modules.md). |
| `remote` | Calls a host-managed endpoint using the typed named ports. The remote request is not replayed after an uncertain transport failure; origins, credentials, descriptor pins, event framing and limits are in the [remote applet guide](../examples/remote/README.md). |

`lifecycle: {"kind":"program_service"}` is valid only for
`backend: "program_module"` with `program.interface_version: 2`. Interface 1
continues to pair with `oneshot`; other backends keep their existing lifecycle
contracts. Interface 2 is intentionally explicit so an older runtime rejects
it instead of treating a persistent source as a finite entry. A service applet
cannot be called as an ordinary finite result-producing applet: in a graph,
the runtime starts it as a persistent node and binds its declared typed startup
inputs once. It exposes one event port and no stdout output ports. Each
completed handler's full decoded result becomes one event, with bounded graph
queue and cancellation behavior described in the [graph guide](graph.md).

The worker protocol uses one newline-delimited JSON object per request. The
default `protocol_version` is `1`, which preserves the original worker wire
format. A helper that implements the compact v2 protocol opts in with
`lifecycle: {"kind":"json_lines","protocol_version":2}`; Execute confirms
support with a handshake before sending any applet invocation.

Version 1 request and response frames use JSON arrays of byte values:

```json
{"id":1,"arguments":["text.matches","--args","{\"needle\":\"TODO\",\"text\":\"TODO\"}"],"input":[]}
```

The response is `{"id":1,"status":0,"output":[123, ...]}` with optional
`stderr`. Responses must match the outstanding request id. Version 2 starts
with this handshake:

```json
{"type":"handshake","protocol":"ngsl.json-lines-worker","versions":[2]}
```

The helper acknowledges with
`{"type":"handshake","protocol":"ngsl.json-lines-worker","version":2}`.
Version 2 invocation frames add `version: 2`, encode `input` as padded
standard-base64 `input_base64`, and include `json_output` to select the output
shape. Byte output uses padded standard-base64 `output_base64`; JSON output
uses a typed JSON `value` field. When present, the request's `value` is an object
whose keys are the parameter names selected by the manifest's `json_parameter`
and `json_arguments` argument nodes; those values are omitted from textual
`arguments`. Other argument nodes keep their usual argv representation. For
example, `{"version":2,"id":1,"arguments":["fixture.echo","--args"],"input_base64":"","value":{"payload":{"count":7}},"json_output":true}` carries `payload` as a JSON value instead of stringifying it into argv.
The runtime rejects duplicate object keys in negotiated v2 frames, validates
typed JSON output against the declared output schema, and retains it for
following steps without parsing serialized output bytes. It also reconstructs
the worker's stdout representation by compact-serializing that value as JSON
followed by LF. Typed output can use the no-reparse path through 64 nested
object or array levels. Deeper values use the existing strict byte decoder to
preserve its recursion-limit behavior. The built-in `execute-applet --worker`
helper accepts lines up to 64 MiB, matching the maximum lifecycle frame size.
A 1 MiB byte input or output occupies about 1.34 MiB of base64 text plus a
small frame envelope.

Responses must match the outstanding request id. A malformed, truncated,
oversized or mismatched frame, worker crash, timeout or cancellation kills and
reaps that worker; Execute does not retry a transmitted request because its
effects may be uncertain. The next explicit call may start another worker.
Default lifecycle limits are a 30-second worker timeout, 8 MiB request/response
frame and 64 KiB retained stderr; maxima are 300 seconds, 64 MiB and 1 MiB.
The registry pool defaults to 16 worker identities and accepts a configured
capacity from 1 through 1024. It keys reuse on the canonical applet name,
executable path and content digest, working directory, full environment,
startup arguments and capability-policy fingerprint. At capacity, a new
identity is rejected without spawning a process or evicting a healthy worker.

The `command`, `in_process` and `json_lines_worker` backends use the same applet
call syntax and parameter validation. Program modules and remote applets also
resolve as named applets but use their package or port descriptors. A native
pipeline uses direct OS pipes, so preflight rejects a buffered in-process,
worker, module or remote applet anywhere in that pipeline before earlier
effects can run. Worker framing is separate from the native `stdio` contract.
The in-process call budget begins at applet dispatch and uses the earlier of
`--command-timeout-ms` and the absolute parent total deadline. Input capture
from stdin uses the remaining call budget; the same deadline is passed to
cooperative CPU checkpoints.

An optional manifest-level `stdio` object sets `stdout` and/or `stderr` to
`capture`, `discard` or `inherit`. Omitted streams keep the host's previous
defaults: terminal stdout is captured, while stderr is captured only when the
runtime is collecting diagnostics and otherwise inherited. Discard attaches
the OS null device, so discarded output is not buffered by Rust and does not
count against the interpreter's output-capture limit. Intermediate stdout in a
native pipe is always sent directly to the next process; only the final stage
uses its declared stdout mode. A non-captured final stdout cannot supply a
result binding, save, downstream consumer or stream listener.

These contracts do not make multi-applet or multi-file updates transactional.
The generic filesystem helpers atomically replace one file at a time.
In-process filesystem, hash and JSONC applets additionally poll the call
budget at cooperative checkpoints: at dispatch, between targets, in 64 KiB
file-I/O and hashing chunks, and every 5 ms while waiting on an advisory
lock. An exceeded `--command-timeout-ms` or parent deadline surfaces as
`timeout` (workflow cancellation as `cancelled`) with effects possibly
incomplete. Cancelled file, symlink and directory writes remove their
half-written temporaries instead of leaving them behind. A checkpoint cannot
interrupt a thread already blocked inside one
operating-system call (a stalled read, write, sync or rename, for example on
NFS) or a library routine without checkpoints, so such a call can still return
after the budget. The interpreter's output limits are not universal bounds on
a command's reads, writes, memory, filesystem effects or data sent through
inherited descriptors.

## Bundled generic operations

`execute-applet` supplies generic transformations. Its one-shot command form is
`execute-applet OPERATION --args JSON_OBJECT`; it reads optional bytes from
stdin and writes one compact JSON value plus LF. The same implementation is
available to `in_process` manifests. The distributable helper is installed next
to `execute`; build both from the same source revision. `@execute-applet` is a
reserved in-process marker, while command and worker manifests name the actual
helper executable.

| Operation | Behavior |
| --- | --- |
| `path.dirname`, `path.basename`, `path.remove_suffix` | Small path-string transformations; they do not access the filesystem. |
| `text.trim_final_lf`, `text.normalize` | Return supplied `args.text` or UTF-8 stdin with one final LF removed. `text.normalize` is currently the same operation; neither trims other whitespace nor normalizes line endings. |

| `text.concat`, `text.matches` | Join a string list with an optional separator; or return match presence, count and UTF-8 byte offsets for a literal needle. |
| `number.add`, `number.subtract`, `number.multiply`, `number.divide`, `number.compare` | Operate on finite JSON numbers and declare Number input/output ports (compare returns an integer). Integral add/subtract/multiply use checked integer arithmetic; division and fractional arithmetic use IEEE-754 binary64, so decimal results are not guaranteed to be exact. Division by zero fails; compare returns -1, 0 or 1. |
| `number.to_text` | Accepts a Number and returns its deterministic, locale-independent JSON numeric representation as text. It does not coerce strings or promise exact-decimal formatting. |
| `number.parse_integer` | Parse UTF-8 decimal or explicitly based input in radix 2 through 36, with optional ASCII-whitespace trimming and signed 64-bit range checks. |
| `color.rgb_to_hex`, `color.parse_rgb` | Convert three channels from 0 through 255 into `#rrggbb`, or parse a strict RGB triple with an explicit fallback color. |
| `json.parse`, `json.stringify` | Parse strict UTF-8 JSON (up to 16 MiB and 128 nesting levels) or emit compact escaped JSON. Malformed or oversized input fails with status 2. |
| `csv.parse`, `csv.stringify` | Parse UTF-8 RFC 4180-style CSV into a typed `{headers, rows}` string table or emit its deterministic CRLF form. Headers are optional; duplicate headers, ragged rows, malformed quoting, invalid UTF-8 and non-string cells fail. These are bounded finite transforms, not streaming operations. |
| `json.get`, `json.set` | Select or replace a value using RFC 6901 JSON Pointer. `get` reports a missing target with status 1; `set` can add an object member, replace an array item or append at the array end, but does not create missing parents. |
| `json.map`, `json.filter` | Project one JSON Pointer from each selected array item, or keep items matching up to 32 ANDed predicates, including `exists`, `equals`, `not_equals` and `type`. A missing projection or selected target reports absence; malformed pointers, predicates and wrong value types fail validation. |
| `json.has`, `json.delete` | Test a JSON Pointer or remove its target. `json.has` defaults an omitted path to the root. `json.delete` requires a path and refuses the root. |
| `json.sort_by`, `json.unique_by`, `json.group_by` | Sort, deduplicate, or group array items by a JSON Pointer key. An omitted `pointer` defaults to the empty pointer, selecting each item itself; explicit non-string or malformed pointers fail. |
| `fs.read`, `fs.snapshot` | Read a regular UTF-8 file up to 16 MiB and return `{content,content_hash,snapshot,symlink,mode}`. The content hash is SHA-256 of file bytes; the snapshot also binds path, link/target identity and metadata. Missing files have the explicit absence outcome. |
| `fs.stat` | Describe `path` as `{type,size,mode,read_only,mtime_ns}`. `type` is `absent`, `file`, `directory`, `symlink` or `other`; a trailing link is described itself unless `follow` is true. An absent path answers `type` `absent` with null fields rather than an error. |
| `fs.realpath` | Return `{realpath}`, the canonical absolute form of an existing path with symbolic links resolved. An absent path is the explicit absence outcome. |
| `exec.which` | Look up one `name`, or a `names` list, on `path` (default: the process PATH) without starting a process. Returns `{found,path,all}`; `path` is the first match or null. Names may not contain path separators. Declares `filesystem.read`. |
| `sys.facts` | Return one record of DMI identity, CPU identity and flags, battery and lid state, and PCI display devices, read from files under the optional absolute `root` (default `/`). Missing files give null or empty fields. Declares `filesystem.read`. |
| `system.restart_required` | Return `{reboot_required,restart_required,reasons,truncated}` from distro reboot markers, the running kernel against installed module trees, and processes running replaced binaries, read under the optional absolute `root` (default `/`). Declares `filesystem.read`. |
| `fs.copy` | Copies one regular file. A symbolic-link source needs `follow`, an existing destination needs `overwrite` (which replaces it atomically), and a directory or symbolic-link destination or the source itself is refused. Returns `{from,to,bytes_copied,replaced}`. Declares `filesystem.read` and `filesystem.write`. |
| `fs.move` | Moves one regular file: a single rename on one filesystem, and across filesystems a verified copy followed by removal of the source. A symbolic-link source, an existing destination without `overwrite`, and a directory or symbolic-link destination are refused. Returns `{from,to,bytes,replaced,method}`. Declares `filesystem.read` and `filesystem.write`. |
| `conf.ensure_line_near`, `conf.remove_matching` | Make one whole line present beside the first line equal to a literal anchor, or remove every line equal to (or, with `match` `prefix`, starting with) a literal text. Lines inside a managed block are never edited. Return `{changed,path}`. Declare `filesystem.write`. |
| `record.make`, `record.set`, `list.make`, `list.append` | Build a record or list from values that pass through unchanged, so text stays text whatever it contains. Record keys come back sorted. Pure: no effects. |
| `conf.ensure_block`, `conf.remove_block` | Keep or remove one named block of lines between marker lines in a config file, changing nothing outside the block. A marker without its partner, a duplicate or a nested block is an error. Return `{changed,path}`. Declare `filesystem.write`. |
| `state.flag_is_set`, `state.value_load` | Read the named state under the execute state directory (`%LOCALAPPDATA%\execute` on Windows, otherwise `$XDG_STATE_HOME/execute`). `state.flag_is_set` returns a boolean; `state.value_load` returns `{found,value}`. Both declare `filesystem.read`. |
| `state.flag_set`, `state.flag_clear`, `state.toggle`, `state.value_store`, `state.debounce` | Change the named state. `state.flag_set` returns `{set: true}` and `state.flag_clear` returns `{set: false}`; `state.toggle` and `state.debounce` return a boolean (the new flag state, or whether the event is allowed within `window_ms`); `state.value_store` returns `{written: true}`. Names are slash-separated segments of ASCII letters, digits, `-`, `_` and `.`. Declare `filesystem.write`. |
| `fs.write_atomic` | Require the expected SHA-256 or `"missing"`, then atomically replace one file. It requires explicit `preserve`, `reject` or `replace` symlink policy and `preserve`, `private` or `exact` permission policy; an optional stable advisory lock path has a 30-second default and 300-second maximum timeout. |
| `fs.transaction` | Apply a bounded journaled batch of expected-hash writes or removals to existing regular files. It is a command applet with explicit recovery, not a multi-file atomic-visibility guarantee. |
| `fs.transaction.recover` | Complete or roll back a retained transaction journal if every target still matches its recorded before or after state, including a requested absent state. A third state is a manual-recovery conflict. |
| `jsonc.set`, `jsonc.remove` | Apply a root-property update to JSONC with line/block comments and trailing commas, with at most 256 levels of nesting. `set` replaces the last active duplicate or inserts the key; `remove` removes every active duplicate. Keys in comments and nested objects are ignored. Both return a typed receipt with path, content hash, snapshot and whether content changed. Malformed input fails before mutation. |
| `i18n.t` | Look up `key` (or `plural_key` with `count`) in the `<locale>.json` catalogs under `catalog_dir`, following `language`, its base language, `en`, then the key itself; `context` separates identical ids and `values` fills `{name}` placeholders. Reads only regular files named by a locale tag plus `.json`, each bounded to the catalog size limit, and returns text. |
| `desktop.entry_get` | Read `key` from the `Desktop Entry` group of `text` (the file content) and return its unescaped value, or null. `locale` tries `Key[lang_COUNTRY@MODIFIER]`, `Key[lang_COUNTRY]`, `Key[lang@MODIFIER]`, `Key[lang]`, then the plain key. Any other `group` is refused. Pure text; the caller reads and writes the file with `fs.read` and `fs.write_atomic`. |
| `desktop.entry_set` | Set `key` to `value` in the `Desktop Entry` group of `text` and return `{changed,text}`. Only that key's lines change; `changed` is false and `text` is unchanged when the value already matches. Pure text. |
| `desktop.exec_argv` | Parse an unescaped `Exec` value (as `desktop.entry_get` returns it) into its argument vector, expanding `%f`/`%u` from the `files`/`urls` lists and `%F`/`%U` one argument per item. `%i`, `%c` and `%k` expand to nothing, since no icon, name or desktop-file path is taken. Pure text. |
| `lua.encode`, `lua.decode` | Write a JSON `value` as one Lua literal, or read one literal back into JSON. The subset is `nil`, booleans, integers and floats, strings, lists as `{ ... }` and records as `{ ["key"] = ... }`; anything else is refused with a path (encode) or line and column (decode). Nothing is executed and no file is touched. |
| `jsonc.edit_content` | Apply the same bounded root-property set/remove logic to supplied JSONC text or UTF-8 stdin and return updated text. It is a pure transformation and never writes a file. |

JSON applets whose manifests do not accept stdin require `document` in workflows.
The in-process applet API can still read a document from its input bytes when
`document` is omitted. Stdin-capable manifests accept a piped document.

Every text parser strips one leading UTF-8 BOM. Duplicate JSON object keys are
refused everywhere. `json.filter` compares numeric values by value (so `1`,
`1.0` and `1e0` match). For JSON Pointer array selection, a nonnumeric index is
an absent value. YAML and TOML stringification refuses nesting beyond the
parser's depth limit.

`fs.ensure_line` matches lines after ignoring one leading BOM and preserves that
BOM in the file. When appending, it uses CRLF if the file's first line ending is
CRLF. `path.dirname` and `path.basename` use POSIX-style slash-separated
paths on every host. For an empty path, `path.dirname` returns `.` and
`path.basename` returns an empty string, regardless of its optional suffix.
Slash-only paths return `/` for both applets, including repeated slashes.

The filesystem write helper locks one path, checks the expected content,
writes a same-directory temporary file, syncs the file and (on Unix) its parent,
rechecks the snapshot, then renames. Lock files are deliberately retained so
participants keep locking the same inode. Advisory locking coordinates only
processes that use the same lock. The path recheck and rename are not an atomic
compare-and-swap against arbitrary writers; keep parent directories trusted.
On Unix, `preserve` copies permission mode bits, not ownership, ACLs, extended
attributes or timestamps. On non-Unix platforms, `private` and `exact` are
rejected and `preserve` uses platform inheritance. Select symlink and
permission policy explicitly.

`reject` refuses any final symlink. `replace` replaces the final symlink itself,
including a dangling link (which must have expected content `"missing"`).
`preserve` follows the final link only after canonical resolution, a no-follow
open and identity recheck. The read helpers return UTF-8 text; binary files and
text exceeding the 16 MiB limit fail rather than being truncated.

`fs.transaction` and `fs.transaction.recover` are version-1 command applet
contracts exposed through `execute-applet`; they are not direct host-language
filesystem primitives. A transaction accepts a required `journal`
directory and `operations` with `{path, expected_content_hash, action, content?}`.
`action` is `write` or `remove`; writes require string `content` and removals
forbid it. The journal directory must not exist, its parent must exist, and the
private journal is retained as a recovery/audit record. Targets must be
distinct existing regular files; symlinks are rejected. The default target-lock
timeout is 30 seconds (maximum 300 seconds). A batch is limited to 32 targets
and 16 MiB of combined before-and-after contents, with each file also capped
at 16 MiB; serialized journal metadata is separately limited to 1 MiB.

The success receipt contains status, journal and entries. Each entry contains
path, before_hash, after_hash, before_mode, after_exists and state. Every
target existed at staging. For a write, after_exists is true and after_hash
hashes the replacement bytes. For a removal, after_exists is false and
after_hash is the empty-byte SHA-256, with the boolean distinguishing absence
from an empty file. before_mode is the original Unix permission bits or null
on non-Unix systems. Rolling back a removal restores those mode bits on Unix,
but ownership, ACLs, extended attributes and timestamps are not preserved;
the recreated file belongs to the current user.

The journal retains before_mode and applies the captured permission bits to
replacement writes and recovery where the platform supports it. It does not
preserve ownership or ACLs; Windows restoration follows the helper's platform
behavior.
Recovery takes that journal and `decision:"complete"` or `"rollback"`, then
returns `status:"committed"` or `"rolled_back"` with the journal and entries.
An expected-hash mismatch or other pre-staging conflict fails with `conflict`
before file mutation. Failures are nonzero with stable codes
`transaction_rolled_back` (compensation completed), `manual_recovery` (a target
is in a third state or a required target is missing during restoration) or
`uncertain_effect`; diagnostics identify the journal to retain and recover.
On Windows, the prepared journal is published before its journal and target
locks are acquired. Apply verifies the same prepared intent under the journal
lock and rechecks target contents under the target locks before writing.
A conflict or lock failure in this phase can leave a `prepared` journal;
the diagnostic names it for inspection and explicit recovery. Retrying with
the same journal path requires settling that retained journal first.

### Transaction journal durability and platform limits

Staged blobs (`*.before`, `*.after`) and each `journal.json` temporary are
synced (`sync_all`) before publication or replacement. Journal directory
publication and journal progress updates then flush the parent directory,
reporting `uncertain_effect` (exit status 76) rather than a clean failure or
durable success whenever a rename may already have landed without a completed
directory flush. A published-but-unsynced journal is kept in place for
explicit inspection and recovery with `fs.transaction.recover`.

- **Windows:** Journal directory publication and journal progress replacements
  use the pinned-parent publish backend (`FILE_RENAME_FLAG_POSIX_SEMANTICS` fast
  path, or `MoveFileExW` with `MOVEFILE_WRITE_THROUGH` fallback), followed by
  `FlushFileBuffers` on a parent directory handle opened before the rename with
  `GENERIC_READ | GENERIC_WRITE` and
  `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`. A trailing
  reparse point (checked via `FILE_ATTRIBUTE_REPARSE_POINT`) is refused.
  Volumes or redirectors that reject directory flushes (FAT/exFAT and some
  network mounts returning `ERROR_INVALID_FUNCTION`, `ERROR_NOT_SUPPORTED`, or
  `ERROR_INVALID_PARAMETER`) fail closed with `uncertain_effect` naming the
  local NTFS requirement; there is no silent degraded mode. Residual limits:
  the handle pin covers the post-rename flush, not the path-based rename
  itself; only the trailing directory component is checked for reparse points
  (intermediate junctions in ancestor paths are still followed);
  `MOVEFILE_WRITE_THROUGH` is documented for copy-and-delete moves rather than
  same-volume renames; and a successful flush proves the OS accepted the call,
  not that the entry survives abrupt power loss.
- **Unix:** Journal directory publication and journal progress updates rename
  via path-based `std::fs::rename` and then sync the parent directory with
  `File::open(parent)?.sync_all()`. A sync failure after publication or a
  progress update returns `uncertain_effect` and retains the journal for
  explicit recovery. Residual limits: both the rename and parent directory sync
  are path-based rather than descriptor-pinned (`renameat`/`dirfd`), so a
  concurrent parent swap is not excluded by `fs.transaction`; metadata ordering
  and durability depend on the underlying filesystem (for example, local
  journaling filesystems versus network mounts such as NFS or FUSE filesystems
  that may defer or ignore `fsync`).
- **Hardware and testing limits:** On both Windows and Unix, software flush
  calls cannot guarantee survival across power loss on storage devices or
  virtual disks with volatile write-back caches that ignore flush/FUA barriers.
  Builds compiled with `--features failpoints` expose journal sync fault
  seams via `EXECUTE_FAILPOINT` (`transaction.journal.stage.file_sync`,
  `transaction.journal.stage.sync`, `transaction.journal.publish.sync`, and
  `transaction.journal.progress.sync`). Those fault-injection tests verify
  ordering, `uncertain_effect` reporting, and recovery consistency; they do
  not substitute for hard power-loss testing.

The transaction locks targets in sorted order, records checksummed private
before/after state and durable intent/progress, then atomically replaces files
one by one. On an error it attempts reverse compensation using hash checks.
Recovery proceeds only while each target still matches its recorded before or
after state, including absence for a removal; a third-state change requires
manual resolution. Other processes
can observe a partially applied batch, and a crash can leave that state for
recovery. The journal coordinates only these file updates: it does not include
external commands or their effects. It is not a transaction for arbitrary
filesystem writers, and the journal directory must remain available until
recovery is no longer needed. The journal contains before-and-after recovery
data for affected files, so protect it like the files it records. Its locks are
advisory and coordinate only participants that use the same lock.
There is no transaction cleanup applet; keep the journal until its recovery and
audit record is no longer needed, then remove it deliberately.

Advisory target and journal locks wait with 5 ms polls that recheck the call
budget, so cancellation or an exceeded `--command-timeout-ms`/parent deadline
preempts the wait instead of serving the full lock timeout; a wait that
outlived its deadline reports the deadline rather than `lock_timeout`. Target
reads, blob writes and journal updates move in 64 KiB chunks with a budget
check per chunk. A budget failure partway through leaves the retained journal
in its last persisted state for explicit recovery with
`fs.transaction.recover`. A budget failure while writing a journal temporary
or a private blob removes that half-written file, and a failure before
publication removes the staging directory; a published journal is always
retained for explicit recovery. As elsewhere, a thread blocked inside a single
operating-system call can still return after the budget, and the interpreter's
output limits are not universal bounds on a command's reads, writes, memory,
filesystem effects or data sent through inherited descriptors.

The applet catalog and failure codes are source-defined contracts, not an
application policy layer. Workflow code chooses which generic operation to call,
the order of calls, and whether to handle an absence or retryable result.

## Capability metadata and operating-system sandboxing

`capabilities` records declared permission identifiers; `effects` records the
effects an applet says it may perform, and each effect must also appear in
`capabilities`. Identifiers are exact-match namespaced strings so a host can
extend the vocabulary. Declarations alone do not constrain an applet. Without
an explicit policy, native commands retain the caller's environment and
privileges.

When a policy is present, it is a strict version-1 allowlist: each invoked
applet must have a canonical grant and a v1 contract, and direct quoted commands
are denied. Only listed environment names are passed through; a binary SHA-256
pin is optional. A manifest may also carry a `binary_sha256` pin, verified at launch with or without a policy; when both a manifest pin and a policy pin are present, both must match, and both are checked against the same canonical manifest-anchored file the launch executes. The hash narrows but does not eliminate a read-then-`exec` replacement race: swapping the target file (or a parent directory) between hashing and launch still runs the replacement, because nothing pins the inode or open file description through `exec` — there is no `O_NOFOLLOW` open-then-`fexec` handoff, preflight and launch resolve the executable separately, and the sandbox preflight canonicalizes separately from `exec`. A `/`-bearing binary resolves at its manifest's directory (never the runtime working directory), `..` elements that would leave that directory are refused lexically and symlinks resolving outside it — final-component or intermediate — are refused canonically (use an absolute path or keep the target inside the catalog), relative or empty `PATH` entries are ignored for bare names, and a catalog-relative binary in a manifest with no recorded origin is refused. Bare-name `PATH` launches and absolute binaries skip canonical confinement. Catalogs that relied on cwd-relative tools or `./bin:` entries must move those tools into the catalog directory or switch to absolute paths. `sandbox_required: false` checks declarations and host file
paths but does not isolate the child process. `sandbox_required: true` opts in
to platform OS enforcement for command and worker processes; an unsupported or
unavailable backend fails before workflow effects. In-process operations cannot
use that OS sandbox. Each applet grant may also set `resource_limits` with any
of `cpu_secs`, `address_space_mb` (Linux only), `file_size_mb`,
`max_processes` and `open_files`; absent knobs take finite untrusted-mode
defaults and stay unbounded in trusted mode, and zero is rejected. A bound
that cannot be installed refuses the spawn instead of running unbounded.
CPU and file-size kills surface as the typed `resource_exhaust` result.
See [security boundaries](../SECURITY.md#applet-contracts-and-optional-capability-policy)
for path rules, platform details and the limits of each mechanism.

### Privileged steps: `deny_privileged` (best effort)

`execute explain` marks a step as privileged when its executable is a known
privilege elevator (`sudo`, `sudo-rs`, `pkexec`, `doas`, `run0`, `su`, `runuser`,
`systemd-run`, `machinectl`, `gsudo`, `please`, `runas`, `sg`, `newgrp`). It also
marks a command launcher or shell whose arguments can name another program
(`env`, `nice`, `nohup`, `timeout`, `stdbuf`, `setsid`, `xargs`, `busybox`, `flock`,
`chroot`, `unshare`, `nsenter`, `ionice`, `chrt`, `taskset`, `time`, `watch`,
`script`, `start-stop-daemon`, `setpriv`, container-host escape and container CLIs
`flatpak-spawn`, `host-spawn`, `distrobox`, `distrobox-host-exec`, `toolbox`,
`docker`, `podman`, `kubectl`, schedulers `at`, `batch`, `crontab`, D-Bus launchers
`dbus-send`, `gdbus`, `busctl`, desktop launchers `xdg-open`, `gio`, and the shells
`sh`, `bash`, `dash`, `zsh`, `fish`, `ksh`, `mksh`, `ash`, `csh`, `tcsh`, `yash`,
`posh`, `cmd`, `powershell`, `pwsh`). Names match after the directory and any
`.exe` suffix are removed, in any case, ignoring a trailing version
(`python3.12`, `bash5`). The executable that would actually run is checked too, by
its canonical path, so an absolute path or alias that keeps the listed file
name, and a symlink whose canonical target keeps the listed file name, are
still classified the same way. A renamed copy or hardlink with an unlisted file
name is not recognised because classification is by name, not content, and
hyphenated same-family variants that are not listed (for example
`docker-compose`, `dbus-run-session`, `atq`) are also not recognised. An alias
that fails to resolve at review time falls back to its written name, so runtime
enforcement remains authoritative.

A capability policy with `"deny_privileged": true` refuses those steps before any
process starts. Elevators are always refused. Launchers and shells are refused
whatever their arguments, because their arguments can name a program the program
text never mentions (including `flatpak-spawn --host`, an `at` job, a D-Bus call to
`org.freedesktop.systemd1` or `org.freedesktop.Flatpak`, a `.desktop` activation,
or `gio open`); a launcher can be permitted by exact normalized name with
`"allow_wrappers": ["env"]` (a versioned spelling needs its own entry, for
example `"allow_wrappers": ["docker-27"]` for `docker-27`). The check runs in
the static preflight and again at
every command launch, so finite runs, resumed runs, task groups, parallel loops,
spawned jobs, command conditions and called programs are all covered.

This is a best-effort deny-list of known elevators and launchers. It recognises
names, not behavior: a renamed or unlisted tool is not recognised, and the list is
a review aid, not a sandbox or a complete confinement boundary. Fail-closed
enforcement is the strict capability policy itself (an explicit allowlist of
granted applets and executables) with OS confinement in untrusted mode. A policy
without a grant for an applet refuses it, and direct quoted commands are refused
outright. An applet that is granted still runs whatever binary its manifest names,
so grant only manifests whose binaries you have reviewed. Do not rely on
`deny_privileged` as the only control.

## File tests, globs and line lists

These in-process operations answer `if` conditions and feed `for each` without
a helper process. Each one is a `core.*` manifest and needs no grammar.

```text
accept target as text
run fs.test with path target and kind "directory" as is_dir
if is_dir is true
  run "printf" with arguments ["%s is a directory\n", target]
```

`fs.test` takes `path` and a `kind` from `exists`, `file`, `directory`,
`symlink`, `readable`, `writable`, `executable` and `empty`, and returns a
boolean. The `kind` port is a text enum, so a misspelled kind fails at
validation before any effect. An absent path answers `false`. A dangling
symbolic link does not `exist`. Every kind except `symlink` follows links to
their targets; `symlink` inspects the entry itself. `empty` means a zero-byte
regular file or a directory with no entries. On Unix, `readable`, `writable`
and `executable` call `access(2)` with the real user ID, as `test -r`, `-w` and
`-x` do. On Windows the approximation is: `readable` opens the file (or lists the
directory), `writable` checks the read-only attribute, and `executable` checks
for an `.exe`, `.com`, `.bat` or `.cmd` extension on a regular file. Windows ACLs
are not evaluated. Other stat failures, such as permission denied while
searching a parent, are errors rather than `false`.

`fs.glob` takes `pattern` and an optional boolean `include_hidden`, and returns a
list of text:

```text
accept pattern as text
run fs.glob with pattern pattern as files
for each f in files
  run "cat" with arguments [f]
```

Syntax applies one path component at a time. `*` and `?` match within a
component. `[...]` matches a set, with ranges and `!` or `^` negation, and `]`
first in a set is literal. An unterminated set is an error. A component that is
exactly `**` matches zero or more directory levels, does not follow symbolic
links, and cannot be the last component. Any other character is literal, so
there is no escape syntax. Wildcards skip names beginning with `.` unless
`include_hidden` is true or the component starts with a literal dot. `.` and
`..` are never produced by a wildcard. A leading `~` followed by a separator or
the end of the pattern expands to `HOME` (`USERPROFILE` on Windows when `HOME`
is unset); `~user` is not expanded. A pattern ending in a separator matches only
directories, and each result keeps that trailing separator. Relative patterns
resolve against the program's working directory and return paths as written.
Results are unique and sorted by UTF-8 bytes, not by locale. An empty match is an
empty list, and a missing directory on the path is also an empty match. Other
directory read errors fail. A result over 100,000 paths, over 1,000,000 examined
directory entries, a non-UTF-8 name in a scanned directory, or recursion deeper
than 256 levels fails with an explicit error. Output uses the platform's native
separator. Under a strict capability policy these two operations are denied, as
`fs.read` is, because they read the host filesystem.

`text.lines` takes `text` or stdin and returns a list of text split on LF. One
final LF is a terminator and adds no empty item, and one CR before each LF (or
at the end of an unterminated final line) is removed. Empty input gives an
empty list. Lists over 100,000 items fail.

`text.split` takes `text` or stdin and exactly one of `separator` (a nonempty
text) or `nul: true`, which splits on NUL for `find -print0` style output. One
final separator terminates the last item, as with `text.lines`. Empty input gives
an empty list.

A loop keeps only its final iteration's output, as described in the language
reference. To collect every item, append to a text binding inside the loop with
`text.concat`, then print once:

```text
accept listing as text
accept summary as text with default ""
run text.lines with text listing as items
for each item in items
  run text.concat with parts [summary, "[", item, "]"] as summary
run "printf" with arguments ["items: %s\n", summary]
```

The example programs `examples/stdlib/file-tests.program`,
`glob-files.program` and `lines-to-list.program` use these forms. The
operations are covered by `tests/lane_a_applets.rs` and `tests/lane_a_cli.rs`.

## Text and path builders

These in-process operations build strings without spawning `jq` or `printf`.
Every one takes named text arguments and returns one text value.

| Applet | Arguments | Behavior |
| --- | --- | --- |
| `text.default_if_empty` | `text`, `default` | Returns `default` only when `text` has zero bytes; spaces are not empty. |
| `text.replace` | `text`, `old`, `new` | Replaces every non-overlapping literal `old` (nonempty) left to right. No pattern syntax. |
| `text.strip_prefix`, `text.strip_suffix` | `text` and `prefix` or `suffix` | Removes one matching end; otherwise returns `text` unchanged. |
| `text.lower`, `text.upper` | `text` | Unicode default case mapping, independent of locale. `straße` upper-cases to `STRASSE`. |
| `text.join` | `parts`, optional `separator` | Same operation as `text.concat`, named for string building. |
| `path.join` | `parts` | Joins segments with the platform separator via `Path::push`. Empty segments are skipped and an absolute segment replaces the path so far. Nothing is normalized. |

These results are JSON string values on the in-process path, as the other text
applets are. Writing them as raw bytes at a pipe or terminal boundary needs a
runtime change (issue #45). Typed `as name` bindings already receive the exact
text.

The example `examples/stdlib/text-builders.program` shows the forms together.
Coverage is in `tests/lane_a_text_path.rs`.

## Template rendering

`text.render` substitutes `{{ name }}` placeholders from a JSON object. It takes
exactly one of `template` (text) or `template_path` (a path read relative to the
program directory, at most 16 MiB and UTF-8), plus `values` (a JSON object):

```text
run text.render with template_path "alacritty.toml.tpl" and values values as rendered
```

A placeholder is `{{` and `}}` with optional spaces or tabs inside. Its name is
one to 128 ASCII letters, digits, `_`, `-` or `.`, looked up as an exact key. A
missing key, a value that is null, an array or an object, an invalid or
unterminated placeholder, or a non-object `values` fails. Strings are inserted
verbatim. Numbers and booleans use their JSON text (`42`, `0.5`, `true`). Extra
keys are ignored. Substituted text is never scanned again. `{{{{` produces a
literal `{{`, and a `}}` outside a placeholder is literal. There are no
conditions, loops or expressions, and the output keeps every other byte, with no
added or removed trailing newline. It is not on the strict capability policy's
in-process allowlist, so a strict policy denies it for both forms; a policy-aware
template form would need its own reviewed entry.

The example `examples/stdlib/render-template.program` reads a JSON object with
`json.parse`. Coverage is in `tests/lane_a_render.rs`. That test uses a fixture
of the `{{ name }}` form rather than an Omarchy file.

## Strict YAML, TOML and INI subsets

`yaml.parse`, `toml.parse` and `ini.parse` read `text` (or stdin) and return the
document as a JSON value. `yaml.stringify`, `toml.stringify` and `ini.stringify`
take `value` (a JSON value) and return text. Each format is a small strict
subset implemented in the interpreter, so no parser crate is added. Anything
outside the subset fails with the format name and a line number. Duplicate keys
fail, nesting is limited to 64 levels, input is limited to 16 MiB, and a document
may hold at most 1,000,000 values. Output keys are sorted. Comments are not
preserved, so these operations do not edit a file in place.

## Environment files without `source`

`env.load` parses `KEY=VALUE` shell environment files, such as `/etc/os-release` or a
theme file, and returns a JSON object of text values. It never runs the file. A line
may begin with `export`; blank and `#` comment lines are skipped. A value is unquoted,
single-quoted (literal), or double-quoted with the escapes `\\`, `\"`, `\$` and
``\` ``. A value that a shell would expand, run, or split is refused with its line
number: `$`, backquotes, and other shell metacharacters outside single quotes, an
unquoted value with spaces, and a name set twice. Errors name a line, never a value.

The optional `secret` parameter marks loaded values for redaction and Secret-label
handling. Use `secret true` to mark every value, or `secret ["TOKEN", "PASSWORD"]`
to mark selected names. A selected name must exist in the file and may appear only
once. With no `secret` parameter, values remain ordinary text. A checkpointed run
that marks loaded values secret is refused before effects because its journal could
retain the values or data derived from them.

The file is read by an ordinary `read` step, so the read is a host read that the
capability policy authorizes as any other read is. `env.load` takes that text as its
pipeline input:

```program
read "/etc/os-release"
then env.load
```

Its result is a JSON value, so `take json at "/ID"` reads one name. The applet has no
effects and runs under a strict policy. Values are ordinary text unless selected by
the `secret` parameter.

YAML supports block mappings and sequences indented with spaces, plain, single-
and double-quoted scalars, one-line flow collections, literal (`|`) and folded
(`>`) block scalars with clip, strip and keep chomping, comments, and a single
leading `---`. A plain scalar resolves to null (`null`, `~`, empty), a boolean
(`true` or `false` in common capitalizations), an integer or a decimal float.
Other plain text is a string, so `0x1F` and `1_000` stay strings. Anchors,
aliases, tags, directives, multiple documents, complex keys, merge keys, tabs in
indentation, and multi-line plain or quoted scalars fail. Infinite and NaN values
fail because JSON cannot represent them.

TOML supports bare, quoted and dotted keys, basic, literal and multi-line strings
with the TOML escapes, integers in decimal, `0x`, `0o` and `0b` forms with
underscores, decimal floats, booleans, arrays that may span lines with a trailing
comma, inline tables, `[table]` headers and `[[array]]` headers. Dates, times,
`inf` and `nan` fail. A header may not repeat a table, and a header may not
extend a value created by a dotted key or an inline table. `toml.stringify`
rejects null, because TOML has no null value.

INI supports `[section]` headers, `key = value` and `key: value` entries, and
comment lines starting with `;` or `#`. Values are the raw text after trimming,
so every INI value is a string and quotes are not interpreted. Continuation lines,
duplicate keys or sections, and a section that shares a name with a top-level key
fail. `ini.stringify` accepts top-level scalars and one level of sections, and it
rejects text that would change on the next read.

For YAML and TOML, `parse` after `stringify` returns the same JSON value for the
supported shapes. INI values always come back as text. Coverage is in
`tests/lane_a_config.rs`.

## Idempotent filesystem ensures

These in-process operations converge a path on a desired state and report whether
they had to change it. Each returns a record whose `changed` boolean can feed a
condition after `take boolean at "/changed" from result as name`. When the path
already matches, nothing is written and no lock file is created. A changed file
write takes the same sibling advisory lock as `fs.write_atomic` and replaces the
file with its compare-and-swap, so a concurrent edit makes the call fail with a
conflict rather than losing that edit.

- `fs.ensure_file` takes `path`, `content` (text) and an optional `mode`. It
  returns `changed`, `path` and `mode_applied`.
- `fs.ensure_line` takes `path`, `line` (text without CR or LF; empty text is
  valid) and
  `state` of `"present"` (the default) or `"absent"`. Matching ignores a trailing
  CR, and other bytes are kept exactly. A missing file is created only for
  `present`. It returns `changed` and `path`. With `preview` set to true it writes
  nothing and also returns `preview` and `diff`, a unified diff of the change it
  would make (empty when there is none).
- `conf.set` takes `path`, `key`, `value` (one line, no CR, LF or NUL) and the
  optional style fields `separator` (`"="` by default, `":"` or `" "`), `comment`
  (`"#"` by default, `";"`, `"//"` or `"--"`), `spaced` (write `key = value` when
  appending; default false) and `uncomment` (rewrite a commented `key` line in place
  when no live line exists; default false). Only the line for `key` changes; comments,
  other lines and line endings keep their bytes, and an absent file is created. It
  returns `changed` and `path`, and it follows the same locking and conflict rules as
  `fs.ensure_line`.
- `fs.ensure_symlink` takes `path` (the link) and `target`. It creates the link,
  keeps it when it already points at `target`, and replaces an existing link. It
  refuses to replace a regular file or directory, and it takes no advisory lock.
  It returns `changed`, `path` and `target`.
- `fs.ensure_dir` takes `path` and an optional `mode`, creates missing parents
  (like `mkdir -p`), and refuses an existing non-directory. It returns `changed`,
  `path` and `mode_applied`.

`mode` is octal text such as `"0644"` or `"600"`, so it reads like `chmod`. It is
enforced on Unix. On other platforms it is validated, `mode_applied` is `false`,
and the file mode is left alone. `fs.ensure_file` and `fs.ensure_line` follow an
existing symbolic link to its target, as `tee` does. Both read at most 16 MiB,
and `fs.ensure_line` requires UTF-8 text. These operations write host files, so a strict
capability policy denies them, as it denies `fs.write_atomic`.

```text
accept root as text
run fs.ensure_dir with path root as made_dir
take boolean at "/changed" from made_dir as dir_changed
```

The example `examples/stdlib/ensure-config.program` combines these with
`path.join`. Coverage is in `tests/lane_a_ensure.rs`.

## Checking programs in CI

`execute check FILE` validates a program without running its applets or effects.
`--json` prints the full diagnostic record. `--format github` prints one GitHub
Actions workflow command per diagnostic, so a pull request shows the problem on the
line it names: `::error file=...,line=...,col=...,title=CODE::message`. Warnings
become `::warning`, and hints become `::notice`. The file name is relative to the
working directory with forward slashes. The exit status is unchanged, so a failing
check still fails the job. `--format` accepts only `github` or `json`.

The repository's composite action builds the CLI and adds it to `PATH`:

```yaml
# .github/workflows/programs.yml
name: check programs
on: [push, pull_request]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: ./.github/actions/setup-execute
      - name: Check every program
        run: |
          status=0
          for file in examples/*.program; do
            execute check "$file" --format github --manifest-dir manifests || status=1
          done
          exit "$status"
```

Programs that declare required inputs need `--input NAME=VALUE` in the check, or
they report the missing input. GitLab does not render workflow commands, so its
example stores the JSON record as an artifact and fails the job on the same exit
status:

```yaml
# .gitlab-ci.yml
check-programs:
  image: rust:latest
  script:
    - cargo build --locked --release --bin execute
    - status=0
    - for file in examples/*.program; do ./target/release/execute check "$file" --json --manifest-dir manifests > "$(basename "$file").check.json" || status=1; done
    - exit "$status"
  artifacts:
    when: always
    paths:
      - "*.check.json"
```

## Theme switching

`examples/desktop/theme-switch.program` composes the applets above into a theme
switch. It renders each `*.tpl` template into a new theme directory with
`text.render`, points the current-theme link at that directory with
`fs.ensure_symlink`, and reloads the compositor. If the reload fails, it points the
link back at the previous target and fails.

Ordering matters more than atomicity. Rendering finishes before the link changes,
so a render failure leaves the current theme untouched. The link swap is the commit
point. The rollback is a second link update, not a transaction: `fs.transaction`
handles regular files and rejects symbolic links, so it cannot swap the link.
`fs.ensure_symlink` reports the previous target in `previous` so the rollback knows
where to point. A first switch needs an existing link, because a previous target
of `""` cannot be restored. A glob that matches no templates renders nothing and
the switch proceeds; the example does not count matches.

Typed editing of hyprlang, TOML and INI configuration files is intentionally out of
scope for applets. Templates are rendered as text, and the program writes them. No
applet parses or rewrites those formats in place. The one line-oriented exception is
`conf.set`, which sets a single `key` in a key/value file and leaves every other
line byte-identical. It does not understand sections, quoting or nested syntax, so it
does not make those formats typed.

Coverage: `tests/lane_a_theme.rs`. The portable test checks the program. The Unix
tests create real links and a fake `hyprctl`.

## Desktop wrappers

These are ordinary command manifests that wrap installed desktop tools. Each one
declares its argv shape, an outcome table, and its declared effects. Choices are
port enums, so a bad value fails at `check`. Switch-style options use a
`flags` list, because a boolean parameter would still count as present when
`false`. Outcome names replace bare exit codes where the tool's codes are known.
Menus and status queries use `result_envelope`, so a program can read the outcome
name from `take text at "/outcome" from reply` after `and keep status as code`.
Without that status capture, a non-success exit stops the program.

- Notifications and OSD: `notify.send` (summary, body, urgency, icon, expire_ms,
  app_name, replace_id, up to three actions, flags). With an action, `--wait`
  makes stdout the selected action key. `notify.dismiss` and `notify.restore`
  wrap `makoctl`. `osd.volume`, `osd.brightness` and `osd.caps` wrap
  `swayosd-client`.
- Menus: `menu.walker` and `menu.fuzzel` run in `--dmenu` mode and read items from
  stdin. `menu.gum_choose`, `menu.gum_input` and `menu.gum_confirm` wrap `gum`.
  Exit 1 from walker or fuzzel, and exit 130 from gum, both map to `cancelled`.
  The exit-code meanings were taken from upstream documentation and need checking
  against the installed versions.
- systemd: `systemd.user.is_active` maps 0 to `active`, 3 to `inactive` and 4 to
  `unknown`. `start`, `stop`, `restart`, `enable` and `disable` are effectful
  and `uncertain_on_failure`.
- D-Bus: `dbus.monitor_user` and `dbus.monitor_system` run `busctl monitor
  --json=short` as listener producers, with an optional `match` rule.
- Packages: `package.query` maps `pacman -Qi` to `installed` or `not_installed`.
  `package.install` (pacman, `--needed --noconfirm`) and `package.install_aur`
  (yay, `--needed`) are effectful and `uncertain_on_failure`. Installing requires
  privileges the wrapper does not provide. `package.check_updates` maps
  `checkupdates` exit 0 to `updates` and exit 2 to `up_to_date`.
- Hyprland: `hypr.clients`, `hypr.monitors` and `hypr.workspaces` return a list of
  JSON values. Items are typed as `json` because the record schema rejects
  undeclared fields and Hyprland's objects contain many. `hypr.activewindow`
  returns one JSON value. `hypr.dispatch` takes a list of dispatcher arguments
  and is effectful. `hypr.socket2` is a `socat` listener producer.

Environment inputs. The Hyprland wrappers read `HYPRLAND_INSTANCE_SIGNATURE` from
the environment, which the tool inherits. The socket for `hypr.socket2` is
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock`, passed as the
`socket_path` input. The manifest adds the `UNIX-CONNECT:` prefix itself. The path must
be absolute and free of `,`, `:`, `!`, whitespace, control characters and `..`
components, so socat's address language (`EXEC:`, `SYSTEM:`, `OPEN:`) cannot be
reached. The check runs before socat starts. A listener must follow its input
declarations directly, so the caller composes the path; `examples/desktop/hyprland-events.program`
shows the command. Listener handlers receive each record as their pipeline input,
so `then "cat"` forwards it unchanged.

`hypr.dispatch` is an allowlist. Its first argument must be exactly one of a fixed
set of non-spawning dispatchers (`workspace`, `movefocus`, `killactive`, and so on;
see the manifest). The whole first item is compared, case-insensitively. A blank
item, an item starting with `-` (which hyprctl would read as its own option, so
`-j exec` cannot hide a dispatcher), and any unknown name are refused before
hyprctl starts. `exec` and `execr` are not in the list. `hypr.dispatch_exec` accepts
only those two dispatchers and declares `process.spawn`, so capability policy can
tell the two apart. Both are effectful. hyprctl's `--` end-of-options marker is not
used, because its support is not confirmed from documentation.

Both dispatch manifests also set `forbid_option_items`, which applies to every item,
not only the first. An item starting with `-` is refused unless it is a plain number
such as `-10` or `-10%`, and an item containing `;`, a newline, a carriage return or
a NUL is refused. A later `--batch` therefore cannot run a `;`-separated command
batch. The rule runs on literal values at check time and on resolved values before
argv is built.
The notification action keys, the menu prompts and the D-Bus match rule are not
interpreted as commands: notify-send only reports the selected key, gum and the
menus only read input, and busctl only filters messages, so those manifests do
not refuse input.

Prefixed arguments (`{"prefix": ..., "parameter": ...}`) are the general form for
a path appended to a tool's own address syntax. They validate the same way.

Examples live in `examples/desktop/`. The portable checks are in
`tests/lane_a_desktop.rs`: they inspect each manifest, assert the argv shapes
with `execute explain`, and run `execute check` on the examples. Tests that run
the tools use owned shell fakes on Unix only, so the real tools are not required.

## Benchmark boundary

The [applet boundary harness](../benchmarks/applet_boundaries.py) compares one
identical operation through the one-shot helper, in-process and persistent
worker paths. It validates exact output, status and typed binding before timing,
then retains interleaved raw samples, launch counts, serialization costs,
hashes, warmups and environment. Run it only against the final release build,
with builds and tests stopped; the wrapper requires explicit final-build and
idle-window confirmations. A result file is evidence for its exact source,
executables and host; it cannot establish a universal speed advantage. Omarchy
happy-path timings are reported separately from correctness improvements.
The [paired Omarchy harness](../benchmarks/omarchy_success.py) reuses its
owned Bash-differential fixtures and has no result until the final-build gate.

## Canonical forms

Where two spellings do the same job, this table names the one to write. Nothing
here is removed: the alternative still checks, and `check` does not yet warn
about it. Each reason was verified against the shipped manifests in `manifests/`
and the bundled index. The test `tests/issue_498_canonical_forms.rs` reads this
table and fails if a `run NAME` applet named in it is not in the bundled index,
and `tests/issue_498_calling_conventions.rs` cross-checks the same rules against
`src/format.rs` and `manifests/*.json`.

| Operation | Canonical | Alternative | Reason |
| --- | --- | --- | --- |
| Uppercase text | `run text.upper with text X` | `run upper` | `text.upper` runs in process with Unicode uppercase mappings; `upper` (`manifests/upper.json`) launches `tr [:lower:] [:upper:]`. |
| Join text parts | `run text.concat with parts P` | `run text.join with parts P` | Both are identical in-process `text.transform` applets taking `parts` and optional `separator` (`manifests/core.text_concat.json`, `manifests/core.text_join.json`); `text.concat` is the established form in docs and examples. |
| Count lines of stdin | `run count.lines` | `run wc with flags ["-l"]`, or the phrase `count lines` | `count.lines` (`manifests/count.lines.json`) is the fixed wrapper of `wc -l` and takes no flags to get wrong; `wc` (`manifests/wc.json`) takes free flags and declares `filesystem.read`. |
| Count list items or group lines by field | `run list.count with items L` (items) or `run text.count_lines_by with delimiter D` (grouped lines) | `run count.lines` | These are distinct operations, not aliases: `list.count` (`manifests/core.list_count.json`) counts top-level list elements (or stdin lines when omitted) and returns an integer; `text.count_lines_by` (`manifests/core.text_count_lines_by.json`) groups lines by a zero-based field into `{key, count}` records. |
| Read a file | `read "path"` statement | `run fs.read with path P` | The statement reads without starting a process (`docs/language.md`). `fs.read` (`manifests/core.fs_read.json`) also returns a hash, snapshot, symlink target and mode, so use it only for those. |
| Change working directory | `use folder "path"` | `run cd with path "path"` | `use folder` scopes the change to the statements that follow (`docs/language.md`); `manifests/cd.json` is a legacy `"builtin": "cd"` manifest, while `run "cd"` would try an external executable. |
| Remove a suffix from a path | `run path.remove_suffix with path P and suffix S` | `run text.strip_suffix with text P and suffix S` | Both remove one exact suffix (`manifests/core.path_remove_suffix.json`, `manifests/core.text_strip_suffix.json`); the path form names path strings and requires a nonempty suffix, while `text.strip_suffix` handles general text or stdin. |
| Run a native tool that has a shipped manifest | `run sort with flags ["-u"]` | `run "sort" with arguments ["-u"]` | The named manifest types its parameters and declares effects (`manifests/sort.json`: filesystem read and write). Some manifests, such as `jq`, `grep`, `tr`, `cat`, and `tail`, also insert `--`. Quoted direct calls are for tools without a manifest, such as `test` or `curl`. |
| Transform JSON vs parse process lists with jq | `run jq with filter F` (general JSON) or `run jq.ps with limit N` (`ps` rows) | Treating `jq.ps` as an alias for `jq` | `jq` (`manifests/jq.json`) runs an arbitrary filter with `--` insertion and declares `filesystem.read`; `jq.ps` (`manifests/jq.ps.json`) embeds a fixed `ps`-row parser bounded to `0..=256` rows with no declared effects. |
| Parse a color | `run color.parse_rgb with default_hex H and text T` | `run color.parse_rgb.result with default_hex H and text T` | The base form returns the fallback and is the one to write when a default is acceptable. Use `.result` (`manifests/core.color_parse_rgb_result.json`), which sets `result_envelope: true` and returns a structured failure record, only when the program must branch on a failed parse. |
| Parse an integer | `run number.parse_integer with text T` | `run number.parse_integer.result with text T` | The base form returns the value and is the one to write by default. Use `.result` (`manifests/core.number_parse_integer_result.json`), which sets `result_envelope: true` and returns a typed success or failure record, only when the program must branch on a failed parse. |

### Calling convention rules

Choose one calling style per target so generated and human-authored `.program`
files stay consistent (`flow::format::preferred_calling_convention`):

- **Language statement:** Prefer `read "path"` over `run fs.read` when only
  file contents are needed, and prefer `use folder "path"` over `run cd`.
- **In-process applet:** Prefer pure `in_process` catalog applets (for example
  `text.upper`, `text.concat`, `path.remove_suffix`) over command wrappers
  such as `upper` that spawn an external binary for the same transform.
- **Named manifest:** Prefer the named manifest form (`run <name> ...`) whenever
  a native tool has a shipped manifest (`sort`, `jq`, `grep`, `tr`, `uniq`,
  `cat`, `wc`, `head`, `tail`, `printf`, `count.lines`). Named manifests enforce
  parameter types, preserve declared `capabilities` and `effects`, and insert
  `--` option terminators where declared.
- **Quoted direct call:** Use `run "tool" with arguments [...]` only for
  external executables that do not have a shipped manifest (for example `curl`
  or `test`).

`src/format.rs` exposes the machine-readable table (`CANONICAL_APPLET_RULES`),
lookup helpers (`canonical_applet_rule`, `canonical_applet_name`), and
invocation formatters (`format_canonical_invocation`,
`format_calling_convention_hint`) matching these rules. Only unconditional
aliases are rewritten by `canonical_applet_name`; contextual defaults such as
`wc`, `fs.read`, `cd`, `text.strip_suffix`, and `*.result` variants are left
unchanged so callers never lose required flags, metadata, or result envelopes.

### Applet naming disambiguation

- **Dotted namespace vs bare name:** Bare names (`awk`, `cat`, `grep`, `head`,
  `jq`, `ls`, `mkdir`, `paste`, `printf`, `ps`, `pwd`, `sed`, `sort`, `tail`,
  `tr`, `uniq`, `wc`) wrap standard Unix tools. Dotted names belong to typed
  domain operations (`text.*`, `path.*`, `fs.*`, `json.*`, `number.*`,
  `color.*`, `state.*`, `systemd.*`, `hypr.*`). When both a bare wrapper and an
  in-process dotted applet perform the same transform (such as `upper` vs
  `text.upper`), prefer the dotted in-process applet.
- **Specialized dotted sub-wrappers:** A dotted suffix on a tool name does not
  imply an alias. For example, `jq.ps` parses `ps` rows into sorted JSON with a
  fixed filter rather than exposing `jq`'s general filter interface, and
  `tail.follow` fixes `-n 0 -F --` for stream following rather than replacing
  `tail`.
- **`.result` outcome-envelope variants:** A `<name>.result` manifest mirrors
  its base `<name>` manifest's backend and parameters while enabling
  `result_envelope: true` and an explicit `outcomes` table so callers can
  capture and branch on parse failures. Write the base name unless the program
  explicitly inspects `/outcome` or `/value`.
- **Catalog phrases:** Manifest `phrases` (such as `"count lines"` for
  `count.lines` or `"uppercase"` for `upper`) exist for discovery and natural
  reading. In written `.program` source, use the canonical applet name rather
  than a phrase.

## Authoring an applet: a worked example

For the standalone authoring guide—covering backend selection, naming
conventions, manifest and port-parity checklists, capabilities/effects, v1 and
v2 worker framing, testing, and conformance verification—see
[writing applets](writing-applets.md). For a runnable starter template, copy
[`examples/applet-template/`](../examples/applet-template/).

This section walks through one complete applet, from manifest to tested call.
The manifest fields named here are read by the manifest parser in
`src/manifest.rs` (`RawManifest` and `RawParameter`, then `parse_manifest`).
The worker protocol is implemented by the standard-library Python SDK in
`examples/desktop/workers.py` (supporting both protocol v1 and v2).

Choose a backend first. `command` launches an executable for each call, which
suits an existing CLI. `json_lines_worker` keeps a helper process alive across
calls, which suits an interpreter that is slow to start. `in_process` runs one
of the bundled generic operations and is not a route for new third-party code.
The backend table in [execution backends](#execution-backends-and-lifetimes)
lists their limits. The example below uses `json_lines_worker`.

### The manifest

The applet formats a number of seconds since midnight UTC. Save the following
as `my-applets/example.clock_format.json`. The file name follows the shipped
convention `<name>.json` seen in `manifests/`; the loader does not check it
against the `name` field.

```json
{
  "name": "example.clock_format",
  "description": "Formats a number of seconds since midnight UTC as HH:MM:SS UTC.",
  "phrases": ["format clock seconds"],
  "binary": "python3",
  "accepts_stdin": false,
  "parameters": {
    "seconds": {
      "type": "integer",
      "required": true,
      "description": "Seconds since midnight UTC. Values are reduced modulo one day."
    }
  },
  "arguments": [
    { "json_arguments": true }
  ],
  "contract": {
    "version": 1,
    "backend": "json_lines_worker",
    "lifecycle": {
      "kind": "json_lines",
      "startup_arguments": ["-u", "examples/desktop/workers.py", "--worker", "clock_format"],
      "timeout_ms": 3000,
      "max_frame_bytes": 1048576,
      "max_stderr_bytes": 8192
    },
    "output": {
      "type": "record",
      "encoding": "json",
      "fields": { "text": { "type": "text" } },
      "required": ["text"]
    },
    "capabilities": ["time.format"],
    "effects": [],
    "ports": {
      "inputs": {
        "seconds": { "schema": { "type": "integer" }, "delivery": "records" }
      },
      "outputs": {
        "value": {
          "schema": {
            "type": "record",
            "fields": { "text": { "type": "text" } },
            "required": ["text"]
          },
          "delivery": "records"
        }
      }
    }
  }
}
```

Field by field:

- `name` and `binary` are required and must be nonempty. `phrases` are optional
  alternative names; each must be nonempty, unique within the manifest and
  different from `name`. `description`, when present, must be one line
  (`parse_manifest` in `src/manifest.rs`). The parser does not require a
  description. `binary` is the program that is launched; for this backend it is
  the interpreter.
- `accepts_stdin` defaults to `false` (`RawManifest` in `src/manifest.rs`). The
  applet call's stdin is not used by the worker, which reads its requests from
  its own framed input, so the value stays `false`.
- `parameters` maps each parameter name to a `type` and a `required` flag.
  `description` is accepted on a parameter (`RawParameter` in `src/manifest.rs`).
  Integer parameters are exact signed 64-bit values (see "Applet parameter
  types" earlier in this document).
- `arguments` is the argv template. `[{"json_arguments": true}]` passes every
  parameter as one JSON object in a single argument (`RawArgument::JsonArguments`
  and `json_arguments_to_string` in `src/manifest.rs`). The worker reads that
  object from the last element of `arguments` (`arguments_for` in
  `examples/desktop/workers.py`).
- `contract.version` must be `1` (`validate_interface` in `src/contracts.rs`).
- `contract.backend` selects `json_lines_worker`, which requires
  `lifecycle.kind` to be `json_lines` (`AppletContract::validate` in
  `src/contracts.rs`).
- `lifecycle.startup_arguments` is passed to the worker process unchanged. The
  worker starts in the invocation's working directory (`worker_launch_for_call`
  in `src/runtime.rs` passes `cwd` through), so the relative path above resolves
  only when `execute` runs from the repository root. Use an absolute path for a
  manifest kept elsewhere. `timeout_ms` must be 1 through 300000,
  `max_frame_bytes` 1 through 67108864 and `max_stderr_bytes` 1 through 1048576
  (`Lifecycle::validate` in `src/contracts.rs`). The values above are inside
  those bounds.
- `contract.output` declares a `record` decoded from `json`. The worker writes
  the JSON text as the response `output` bytes, and the runtime decodes it
  against this schema when the result is bound.
- `contract.capabilities` are namespaced identifiers that the host matches
  exactly against its grant policy (the `Capability` comment in
  `src/contracts.rs`). `contract.effects` must be a subset of `capabilities`
  (`validate_interface` in `src/contracts.rs`). This applet declares no effects
  because it only formats its input.
- `contract.ports` is optional (`AppletContract` in `src/contracts.rs`). The
  shipped worker manifest `manifests/desktop.clock_format.json` declares ports in
  the same form as above.

### Worker request and response

Each request is one line of JSON. The default `protocol_version` is 1, which
uses byte arrays (see the worker protocol paragraphs earlier in this document).
For this applet the last argument element is the JSON object built from the
parameters. The worker in `examples/desktop/workers.py` returns the formatted
text as a JSON object in `output`. The response decodes to
`{"text":"01:02:05 UTC"}`:

```text
request:  {"id":1,"arguments":["example.clock_format","--args","{\"seconds\":3725}"],"input":[]}
response: {"id":1,"status":0,"output":[123,34,116,101,120,116,34,58,34,48,49,58,48,50,58,48,53,32,85,84,67,34,125]}
```

A failure returns a nonzero `status` with a `stderr` string, as the `except`
branch in `examples/desktop/workers.py` does. Responses must match the
outstanding request id. A malformed, truncated or mismatched frame, or a worker
crash, kills and reaps that worker, and Execute does not retry the request
(the response parsing in `src/runtime/worker_backend.rs`, and the
"Execution backends and lifetimes" section).

### Discovery

Pass a directory with `--manifest-dir` (`src/cli/parse.rs`). The loader reads
every `.json` file in that directory and ignores other files (`Registry::load`
in `src/manifest.rs`). Two manifests with the same name or phrase are refused
(`insert_source` in `src/manifest.rs`). An explicit directory gets full
validation and is not compared with the bundled index (see
[the catalog section](#inspect-the-catalog)). Inspect the applet:

```sh
execute applets inspect example.clock_format --manifest-dir my-applets --json=compact
```

### Calling the applet from a program

Save this as `clock.program`. It uses the same call syntax as the examples in
[typed output](#a-manifest-with-typed-output):

```text
accept seconds as integer
run example.clock_format with seconds seconds as clock
take text at "/text" from clock as label
run "printf" with arguments ["%s\n", label]
```

Run it from the repository root, so that the relative `startup_arguments` path
resolves. `--input` supplies the program input:

```sh
execute --manifest-dir my-applets --input seconds=3725 clock.program
```

The expected standard output is `01:02:05 UTC` followed by a newline. The
`printf` step is a native command and must be on `PATH`.

### Testing against fixtures

`execute test` runs each `*.test.program` in a fresh working directory, with an
optional JSON sidecar that gives inputs and expected stdout (`docs/guide.md`,
"Testing programs"). A sidecar for the program above would be:

```text
{ "inputs": { "seconds": 3725 }, "expect": { "status": 0, "stdout": "01:02:05 UTC\n" } }
```

This applet cannot yet run under `execute test` as written. Each test runs in a
temporary directory, so the relative `startup_arguments` path does not resolve
there, and the manifest has no way to name a fixture location. A worker test
needs an absolute startup path or a fixture-relative one, which Execute does not
provide today.

The file `tests/issue_428_applet_guide.rs` parses every ` ```json ` block in
this section with the manifest parser, so an edit that breaks a manifest fails
the test run.

### Trust gate for a manifest directory

`Registry::load` applies the trust gate before it reads any manifest
(`src/manifest.rs`):

- The directory is canonicalized and checked with `verify_trusted_input_dir`
  (`src/security.rs`). On Windows it must not be a reparse point, must be owned
  by the current user, SYSTEM, Administrators or TrustedInstaller, and must grant
  no write access to any other principal. On Linux no POSIX ACL may be present on
  the path or its ancestors. Otherwise the directory is refused.
- Each `.json` file must be a regular file. A symbolic link or reparse point is
  refused, and each file is checked with `verify_trusted_input_file` before it
  is read.
- For a directory, the canonical directory becomes the module root, which
  `program_module` applets use.
- A `binary_sha256` field, when present, is checked against the resolved
  executable at launch (`binary_sha256` in `src/manifest.rs`). It is optional and
  the worked example does not use it.

The gate narrows check-then-use races but does not remove them (the comment on
the trusted-input checks in `src/security.rs`).

### SDK, template, and what is not yet provided

The Python worker SDK in [`examples/desktop/workers.py`](../examples/desktop/workers.py)
implements JSON-lines worker protocol v1 and v2 with strict JSON parsing,
standard base64 payloads, frame-size cap enforcement, bounded stderr truncation,
and graceful shutdown. A runnable v2 starter template lives in
[`examples/applet-template/`](../examples/applet-template/), and the standalone
authoring guide is in [writing applets](writing-applets.md).

A Rust worker SDK crate and the `execute applets conformance` CLI subcommand
are not yet provided in this source tree; use `tools/test_workers_sdk.py`,
`execute applets inspect`, `execute check`, and `tests/issue_428_applet_guide.rs`
in the meantime.
