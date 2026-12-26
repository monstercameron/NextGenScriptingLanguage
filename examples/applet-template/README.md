# Applet Template (`example.template_echo`)

A minimal, runnable starter template for a third-party Execute applet backed by
a persistent Python worker speaking JSON-lines protocol v1 and v2 via the SDK in
[`examples/desktop/workers.py`](../desktop/workers.py).

## Files

- `manifest.json` — Checked v1 applet contract declaring `json_lines_worker`,
  `protocol_version: 2`, typed parameters, output schema, capabilities/effects,
  and matching input/output ports.
- `worker.py` — Persistent worker using `serve()` from
  `examples/desktop/workers.py`.
- `cases.json` — Conformance test cases covering valid calls and typed
  rejections across protocol versions 1 and 2.
- `README.md` — This quickstart.

## Using this template

1. Copy this directory into your own applet folder (for example,
   `my-applets/example.my_tool/`).
2. Rename `manifest.json` to `<name>.json` and update `name`, `description`,
   `phrases`, `parameters`, `contract.output`, `contract.ports`,
   `contract.capabilities`, `contract.effects`, and
   `contract.lifecycle.startup_arguments`.
3. Update `worker.py` with your handler logic. Keep `MAX_FRAME_BYTES` aligned
   with `contract.lifecycle.max_frame_bytes`.
4. Update `cases.json` with happy-path and rejection cases.
5. Note on working directory: `startup_arguments` uses a path relative to the
   repository root (`examples/applet-template/worker.py`). For a manifest kept
   outside the repository root, use an absolute path to `worker.py`.

## Running checks

```sh
# Validate JSON syntax
python3 -m json.tool examples/applet-template/manifest.json > /dev/null
python3 -m json.tool examples/applet-template/cases.json > /dev/null

# Exercise v1 and v2 frames, oversized frame rejection, and template cases
python3 -m unittest -v tools/test_workers_sdk.py

# Inspect the manifest with Execute (from the repository root)
execute applets inspect example.template_echo --manifest-dir examples/applet-template --json=compact
```

See [`docs/writing-applets.md`](../../docs/writing-applets.md) for the full
authoring guide and [`docs/applet-contracts.md`](../../docs/applet-contracts.md)
for the complete contract reference.
