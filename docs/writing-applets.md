# Writing applets

This guide walks through writing, testing, and verifying an Execute applet
without reading the runtime source. For the full field-by-field contract
reference, see [applet contracts](applet-contracts.md). For a minimal runnable
starter, copy [`examples/applet-template/`](../examples/applet-template/).

## Choosing a backend

Pick the simplest backend that fits how your tool runs:

| Backend | When to use | Key limits |
| --- | --- | --- |
| `command` | Wrapping an existing CLI binary that runs once per call. | Joins native `pipe to` groups; uses the OS command sandbox when enabled. |
| `json_lines_worker` | Keeping a helper process alive (e.g., Python, Node, or a slow-starting tool) across calls. | Cannot join native `pipe to` groups or use the applet cache. Supports protocol v1 (byte arrays) and v2 (handshake, base64 bytes, typed JSON). |
| `in_process` | Bundled generic operations built into Execute itself (`@execute-applet`). | Not a route for third-party code; not eligible for the OS command sandbox. |
| `program_module` | Reusable `.program` modules or interface-2 services. | See [program modules](program-modules.md). |
| `remote` | Host-managed HTTP/RPC endpoints using typed named ports. | See [remote applets](../examples/remote/README.md). |

Most third-party applets use `command` or `json_lines_worker`.

## Naming conventions

The shipped catalog under [`manifests/`](../manifests) uses lowercase
dotted names with a namespace prefix (`<namespace>.<operation>`):

- `core.*` — bundled generic operations (`core.fs_read.json`, `core.text_upper.json`).
- `desktop.*` — desktop integration workers (`desktop.clock_format.json`).
- `omarchy.*` — Omarchy-specific wrappers.
- `git.*`, `gh.*`, `jq.*` — tool-specific wrappers.
- `example.*` — documentation and template applets (`example.template_echo`, `example.clock_format`).
- Bare names (`awk`, `jq`, `printf`, `sort`, `tr`, `wc`) — legacy wrappers for standard Unix utilities.

For new applets:

- **Canonical name**: use lowercase `<namespace>.<operation>` (e.g., `systemd.user.is_active`, `example.template_echo`). Avoid bare names unless wrapping a standard POSIX utility with no collision risk.
- **File name**: save the manifest as `<name>.json`. The loader reads every `.json` file in a `--manifest-dir` directory and does not check the filename against `name`, but matching them keeps catalogs predictable.
- **Phrases**: optional human-friendly aliases. Each phrase must be nonempty, unique within the manifest and catalog, and distinct from `name`.
- **Outcome names**: lowercase identifiers matching `^[a-z][a-z0-9_-]*$` (`valid_outcome_name` in `src/contracts.rs`).
- **Capability and effect IDs**: lowercase namespaced identifiers containing at least one `.` segment separator, with segments of `[a-z0-9_-]+` (e.g., `filesystem.read`, `text.transform`, `time.format`; `valid_capability_id` in `src/contracts.rs`).

## Manifest checklist

The manifest parser (`src/manifest.rs`) rejects unknown fields at every level.
Verify every item before loading:

- [ ] `name`: nonempty string following the naming convention above.
- [ ] `description`: single-line nonempty string (no `\n` or `\r`). Optional in the parser, expected for catalog quality and `execute applets list --signatures`.
- [ ] `phrases`: optional list of unique, nonempty aliases distinct from `name`.
- [ ] `binary`: nonempty executable name or path with no NUL bytes. For `json_lines_worker`, this is the interpreter (e.g., `"python3"`). A `/`-bearing binary resolves relative to the manifest directory, never cwd.
- [ ] `binary_sha256`: optional 64-character hex digest pinned at launch.
- [ ] `accepts_stdin`: defaults to `false`. Keep `false` for `json_lines_worker` applets (workers read framed requests from their own stdin pipe).
- [ ] `parameters`: object mapping nonempty parameter names to `{ "type", "required", "description", ... }`. Use `json_arguments` or `json_parameter` in `arguments` for `json`/`record` parameters and lists of `json`/`record`.
- [ ] `arguments`: ordered argv template array. For workers using the Python SDK, `[{ "json_arguments": true }]` passes the full argument map.
- [ ] `contract.version`: must be `1`.
- [ ] `contract.backend`: `"command"`, `"json_lines_worker"`, `"in_process"`, `"program_module"`, or `"remote"`.
- [ ] `contract.lifecycle`: required `{"kind": "json_lines", ...}` for `json_lines_worker`. Defaults: `protocol_version: 1`, `timeout_ms: 30000`, `max_frame_bytes: 8388608` (8 MiB), `max_stderr_bytes: 65536` (64 KiB). Maxima: `timeout_ms <= 300000`, `max_frame_bytes <= 67108864` (64 MiB), `max_stderr_bytes <= 1048576` (1 MiB).
- [ ] `contract.output`: explicit `encoding` (`"raw"` or `"json"`). `bytes` requires `"raw"`; `text`/`path` allow `"raw"` or `"json"`; structured/numeric/boolean types require `"json"`.
- [ ] `contract.outcomes`: optional table of unique exit statuses mapped to `{ "status", "name", "kind", "effect_certainty" }` where `kind` is `success`, `absence`, `failure`, or `retryable`.
- [ ] `contract.result_envelope`: set `true` only with a typed non-`bytes` output schema when callers should receive `{ value, outcome, kind, effect_certainty, status }`.

## Parameter and port parity

`contract.ports` is optional, but when present the manifest parser enforces
strict parity (`validate_manifest_ports` in `src/manifest.rs`):

- [ ] **Exact input parity**: `ports.inputs` keys must match `parameters` keys exactly, plus the optional special `"stdin"` port when `accepts_stdin` is `true`.
- [ ] **No `"stdin"` collision**: if `accepts_stdin` is `true`, you cannot declare a parameter named `"stdin"`. If `accepts_stdin` is `false`, a `"stdin"` port is rejected.
- [ ] **No `encoding` on parameter ports**: only the special `"stdin"` input port takes an `encoding` field. Named parameter ports carry typed values.
- [ ] **Assignable input schemas**: each input port's `schema` must be assignable to the corresponding parameter's schema (e.g., parameter `"string"` matches port `"text"`; `"boolean"` matches `"boolean"`; `"integer"` matches `"integer"`).
- [ ] **Output pointers**: with one output port, `pointer` is optional (defaults to `""`, the root output). With two or more output ports, every output port must declare an explicit RFC 6901 `pointer`.
- [ ] **Delivery modes**: output ports use `"single"` or `"records"` (never `"events"`; event streams live under `ports.events`). With `"records"` on a `list` schema, the port's `schema` is the list's `items` schema.
- [ ] **Envelope pointers**: when `result_envelope: true`, output port pointers address the envelope (`/value`, `/outcome`, `/kind`, `/effect_certainty`, `/status`).
- [ ] **Sensitivity labels**: classify ports as `"public"`, `"internal"`, `"confidential"`, `"secret"`, or `"unknown"` (the conservative default). Labels flow into workflow taint checks and worker reuse isolation.

## Effects and capabilities checklist

Declarations do not sandbox an applet by themselves, but they govern capability
policy allowlists, checkpoint retry safety, and review:

- [ ] Every capability in `contract.capabilities` is a unique namespaced lowercase ID (`namespace.name`).
- [ ] Every effect in `contract.effects` is a unique namespaced lowercase ID **and** appears in `contract.capabilities`.
- [ ] Pure transformations declare `"effects": []` (retry-safe for checkpoints).
- [ ] Read-only applets declare read effects such as `"filesystem.read"` or `"clock.read"`.
- [ ] Mutating applets declare their write effects (e.g., `"filesystem.write"`, `"process.spawn"`) and are treated as uncertain after a crash unless recovered or compensated.
- [ ] Optional `contract.reversibility` entries only reference effects declared in `contract.effects`.
- [ ] Optional `contract.environment` only uses portable environment variable names, no NUL bytes in values, and no name in both `set` and `unset`. Never embed credentials in a manifest.
- [ ] Trust gate: `Registry::load` rejects symlinks, POSIX ACLs on Linux, or group/other-writable directories on Windows inside `--manifest-dir`. Keep manifest directories private and free of symlinks.

## Worker protocol v1 and v2

Persistent workers communicate over stdin/stdout with one UTF-8 JSON object
terminated by `\n` per message. Nothing else may be written to stdout. Log
diagnostics to stderr (or in the response `stderr` field).

### Protocol v1 (default)

When `lifecycle.protocol_version` is omitted or `1`:

```json
{"id": 1, "arguments": ["example.clock_format", "--args", "{\"seconds\":3725}"], "input": []}
```

Response:

```json
{"id": 1, "status": 0, "output": [123, 34, 116, 101, 120, 116, 34, 58, 34, 48, 49, 58, 48, 50, 58, 48, 53, 32, 85, 84, 67, 34, 125]}
```

`input` and `output` are arrays of unsigned byte values (`0..=255`).

### Protocol v2 (recommended for new workers)

Opt in with `"protocol_version": 2` under `contract.lifecycle`. Before sending
any invocation, Execute negotiates the version with a startup handshake:

```json
{"type": "handshake", "protocol": "ngsl.json-lines-worker", "versions": [2]}
```

The worker replies:

```json
{"type": "handshake", "protocol": "ngsl.json-lines-worker", "version": 2}
```

Once negotiated:

- **Strict JSON**: duplicate object keys and unknown fields are rejected on both sides. Do not emit `NaN` or `Infinity`.
- **Request frame**: `version` (`2`), `id` (unsigned integer), `arguments` (list of strings), `input_base64` (standard padded ASCII base64), optional `value` (JSON object holding `json_parameter`/`json_arguments` parameters), and `json_output` (boolean).
- **JSON response (`json_output: true`)**: include `"value"` and omit `"output_base64"`. On error, set `"value": null`, nonzero `"status"`, and `"stderr"`.
- **Byte response (`json_output: false`)**: include `"output_base64"` (standard padded ASCII base64) and omit `"value"`. On error, set `"output_base64": ""`, nonzero `"status"`, and `"stderr"`.
- **Frame-size cap**: every frame including its trailing `\n` must fit within `max_frame_bytes` (default 8 MiB, max 64 MiB). An oversized response should be replaced with a bounded status-2 `output_too_large` frame.
- **No retries on transmitted requests**: malformed, truncated, oversized, or mismatched-ID responses cause Execute to kill and reap the worker without retrying.
- **Graceful shutdown**: stop cleanly with exit status `0` on stdin EOF, `BrokenPipeError`, `SIGINT`, or `SIGTERM`, flushing any in-flight response first.

### Python SDK (`examples/desktop/workers.py`)

The standard-library SDK in [`examples/desktop/workers.py`](../examples/desktop/workers.py)
implements both protocol v1 and v2, strict JSON parsing, base64 encoding/decoding,
frame-size enforcement, bounded stderr truncation, and graceful shutdown:

- `serve(handler, sys.stdin.buffer, sys.stdout.buffer, max_frame_bytes=..., install_signal_handlers=True)` — runs an argument-map handler `dict -> object` over v1 and v2.
- Pass `raw_handler=fn` where `fn(request: WorkerRequest) -> object` when you need raw `request.input_bytes` or want to return raw `bytes` via `output_base64`.
- Raise `WorkerRequestError("reason", status=2)` (or `ValueError`) to reject a single request without stopping the worker.
- Pass `on_shutdown=cleanup` to run idempotent teardown logic on EOF, broken pipe, or termination signal.
- `WorkerSession` exposes `handle_line()` and `encode_frame()` for custom event loops and unit tests.

## Starting from the template

[`examples/applet-template/`](../examples/applet-template/) contains a complete
working v2 worker applet:

- `manifest.json` — valid v1 contract (`example.template_echo`) with `protocol_version: 2`, typed parameters, output schema, capabilities, and matching ports.
- `worker.py` — persistent worker importing the SDK from `examples/desktop/workers.py`.
- `cases.json` — declarative test cases covering valid calls and typed rejections over both v1 and v2.
- `README.md` — quickstart instructions.

Copy the folder, rename the manifest and handler, and update `cases.json`.
Remember that `startup_arguments` resolves relative to the invocation's working
directory; use an absolute path for manifests stored outside the repository root.

## Testing with `execute test`

Program tests use `*.test.program` files with an optional JSON sidecar
(`*.test.json`). See [testing programs](guide.md#testing-programs) for the
full sidecar schema.

```text
my-applets/
  example.my_tool.json
  tests/
    my_tool.test.program
    my_tool.test.json
    fixtures/
      bin/                  # fake tools prepended to PATH (Unix shell scripts or Windows .exe)
```

Example sidecar:

```json
{
  "inputs": { "message": "hello" },
  "expect": { "status": 0, "stdout": "hello\n" }
}
```

Run tests against your manifest directory:

```sh
execute test --manifest-dir my-applets my-applets/tests
```

> **Caveat for worker applets:** `execute test` runs each test in a fresh
> temporary working directory. A worker manifest whose `startup_arguments`
> contains a relative path (like `examples/applet-template/worker.py`) will
> not resolve there. Use an absolute path in `startup_arguments` during local
> `execute test` runs, or exercise the worker directly over stdin/stdout as
> `tools/test_workers_sdk.py` does.

## Conformance verification

An `execute applets conformance` CLI subcommand is not yet implemented. Until
it lands, verify a new applet with the following checks:

1. **JSON syntax**:
   ```sh
   python3 -m json.tool examples/applet-template/manifest.json > /dev/null
   python3 -m json.tool examples/applet-template/cases.json > /dev/null
   ```
2. **Worker SDK and template execution (v1 + v2 + oversized frames)**:
   ```sh
   python3 -m unittest -v tools/test_workers_sdk.py
   ```
3. **Manifest parsing, port parity, and discovery**:
   ```sh
   execute applets inspect example.template_echo --manifest-dir examples/applet-template --json=compact
   ```
4. **Program type and contract check**:
   ```sh
   execute check path/to/program.program --manifest-dir path/to/my-applets
   ```
5. **Rust manifest-loading regression tests** (for applets shipped in this repo):
   `tests/issue_428_applet_guide.rs` verifies that the worked-example manifest
   in `docs/applet-contracts.md` and `examples/applet-template/manifest.json`
   load cleanly through `Registry::from_sources` and `Registry::load`.

## Contribution checklist

Before opening a pull request adding an applet:

- [ ] Name follows the `<namespace>.<operation>` convention and file is `<name>.json`.
- [ ] `description` is a clear single line; each parameter has a `description`.
- [ ] `phrases` are unique, natural, and do not collide with existing manifests.
- [ ] `contract.ports` (if declared) matches `parameters` and `output` exactly.
- [ ] `contract.capabilities` and `contract.effects` are accurate and minimal.
- [ ] Worker applets speak protocol v2 via `examples/desktop/workers.py` (or a tested equivalent), enforce `max_frame_bytes`, reject duplicate keys, and shut down cleanly on EOF/SIGTERM.
- [ ] Happy-path and rejection cases pass in `tools/test_workers_sdk.py` (for workers) or `execute test` (for command/fixture applets).
- [ ] Documentation links and JSON examples are verified.
