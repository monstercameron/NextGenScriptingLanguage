#!/usr/bin/env python3
"""Starter JSON-lines worker applet (protocol v1 and v2).

Uses the standard-library SDK in examples/desktop/workers.py. Copy this
directory, rename the manifest and handler, and update cases.json.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

_SDK_PATH = Path(__file__).resolve().parent.parent / "desktop" / "workers.py"
_spec = importlib.util.spec_from_file_location("ngsl_workers_sdk", _SDK_PATH)
assert _spec is not None and _spec.loader is not None
_sdk = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = _sdk
_spec.loader.exec_module(_sdk)

MAX_FRAME_BYTES = 1_048_576  # Keep in sync with manifest.json max_frame_bytes.


def handle_echo(arguments: dict[str, object]) -> dict[str, object]:
    """Validate parameters and echo the message with its character count."""
    message = arguments.get("message")
    if not isinstance(message, str):
        raise _sdk.WorkerRequestError("message must be a string")
    uppercase = arguments.get("uppercase", False)
    if not isinstance(uppercase, bool):
        raise _sdk.WorkerRequestError("uppercase must be a boolean")
    output = message.upper() if uppercase else message
    return {"message": output, "length": len(output)}


def main() -> int:
    return _sdk.serve(
        handle_echo,
        sys.stdin.buffer,
        sys.stdout.buffer,
        max_frame_bytes=MAX_FRAME_BYTES,
        install_signal_handlers=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())
