#!/usr/bin/env python3
"""Worker SDK for JSON-lines applet workers (protocol v1 and v2).

Standard library only. Supports both wire versions defined by Execute:

Protocol v1 (default, one JSON object per line on stdin and stdout):

    request:  {"id": <int>, "arguments": [<str>, ...], "input": [<byte>, ...]}
    response: {"id": <int>, "status": <int>, "output": [<byte>, ...], "stderr": <str, optional>}

Protocol v2 (negotiated via handshake, strict JSON with no duplicate keys):

    handshake req:  {"type": "handshake", "protocol": "ngsl.json-lines-worker", "versions": [2]}
    handshake resp: {"type": "handshake", "protocol": "ngsl.json-lines-worker", "version": 2}
    request:  {"version": 2, "id": <int>, "arguments": [<str>, ...],
               "input_base64": <str>, "value": <obj, optional>, "json_output": <bool>}
    response (json_output=true):  {"version": 2, "id": <int>, "status": <int>,
                                   "value": <json>, "stderr": <str, optional>}
    response (json_output=false): {"version": 2, "id": <int>, "status": <int>,
                                   "output_base64": <str>, "stderr": <str, optional>}

In v1 the host passes the applet argument map as a JSON object string in the last
element of `arguments`. In v2 it may instead pass the decoded parameter map in the
top-level `value` object; if `value` is omitted, the SDK falls back to decoding
`arguments[-1]`.

To write a simple argument-map worker, define `handler(arguments: dict) -> object`
and call `serve(handler, sys.stdin.buffer, sys.stdout.buffer)`. For raw binary
input/output (`input_base64` / `output_base64` in v2, byte arrays in v1), pass
`raw_handler=fn` where `fn` accepts a `WorkerRequest`. Raise `ValueError` or
`WorkerRequestError` to reject a request with a bounded stderr message.

When run directly (`workers.py --worker MODE`), this file also provides the
`clock_local` and `clock_format` desktop renderer demonstration workers.
"""

from __future__ import annotations

import base64
import binascii
import json
import signal
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass
from typing import BinaryIO

PROTOCOL_NAME = "ngsl.json-lines-worker"
SUPPORTED_VERSIONS = (1, 2)

STATUS_OK = 0
STATUS_REJECTED = 2

DEFAULT_MAX_FRAME_BYTES = 8 * 1_048_576  # 8 MiB (contract default)
MAX_FRAME_BYTES = 64 * 1_048_576  # 64 MiB (contract maximum)
MAX_STDERR_BYTES = 1024

_V2_REQUEST_FIELDS = frozenset(
    {"version", "id", "arguments", "input_base64", "value", "json_output"}
)
_DRAIN_CHUNK_BYTES = 65_536

Handler = Callable[[dict[str, object]], object]


@dataclass(frozen=True)
class WorkerRequest:
    """Decoded request passed to a `raw_handler`."""

    protocol_version: int
    request_id: int
    arguments: dict[str, object]
    raw_arguments: list[str]
    input_bytes: bytes
    json_output: bool


RequestHandler = Callable[[WorkerRequest], object]


class WorkerRequestError(ValueError):
    """The request is well framed but cannot be served.

    Sent as a response with `status` (default 2) and the exception message in `stderr`.
    """

    def __init__(self, message: str, *, status: int = STATUS_REJECTED) -> None:
        super().__init__(message)
        self.status = status


class WorkerProtocolError(Exception):
    """A request line is not a valid frame."""


class WorkerFrameTooLargeError(WorkerProtocolError):
    """A request or response line exceeded the configured frame-size cap."""


def _is_int(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_nonneg_int(value: object) -> bool:
    return _is_int(value) and int(value) >= 0  # type: ignore[arg-type]


def _truncate_stderr(message: str, limit: int = MAX_STDERR_BYTES) -> str:
    return message.encode("utf-8")[:limit].decode("utf-8", "ignore")


def _encode_json_bytes(value: object) -> bytes:
    return json.dumps(value, separators=(",", ":"), allow_nan=False).encode("utf-8")


def _no_duplicate_keys(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise WorkerProtocolError(f"duplicate object key: {key!r}")
        result[key] = value
    return result


def _reject_constant(token: str) -> object:
    raise WorkerProtocolError(f"invalid JSON constant: {token!r}")


def load_json_strict(data: bytes | str) -> object:
    """Parse JSON while rejecting duplicate object keys and NaN/Infinity constants."""
    if isinstance(data, bytes):
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError as error:
            raise WorkerProtocolError(f"frame is not valid UTF-8: {error}") from None
    else:
        text = data
    try:
        return json.loads(
            text,
            object_pairs_hook=_no_duplicate_keys,
            parse_constant=_reject_constant,
        )
    except WorkerProtocolError:
        raise
    except ValueError as error:
        raise WorkerProtocolError(f"invalid JSON: {error}") from None


def decode_base64_strict(encoded: str) -> bytes:
    """Decode standard padded base64, rejecting invalid characters or padding."""
    if not isinstance(encoded, str):
        raise WorkerProtocolError("base64 field must be a string")
    if encoded == "":
        return b""
    try:
        return base64.b64decode(encoded.encode("ascii"), validate=True)
    except (UnicodeEncodeError, binascii.Error, ValueError) as error:
        raise WorkerProtocolError(f"invalid base64 payload: {error}") from None


def encode_base64(data: bytes | bytearray | memoryview) -> str:
    """Encode bytes as standard padded ASCII base64."""
    return base64.b64encode(bytes(data)).decode("ascii")


def _validate_max_frame_bytes(max_frame_bytes: int) -> None:
    if not _is_int(max_frame_bytes) or max_frame_bytes < 1 or max_frame_bytes > MAX_FRAME_BYTES:
        raise ValueError(f"max_frame_bytes must be between 1 and {MAX_FRAME_BYTES}")


def _drain_until_newline(reader: BinaryIO) -> None:
    while True:
        chunk = reader.readline(_DRAIN_CHUNK_BYTES)
        if not chunk or chunk.endswith(b"\n"):
            return


def read_bounded_line(
    reader: BinaryIO, max_frame_bytes: int = MAX_FRAME_BYTES
) -> bytes | None:
    """Read one newline-terminated frame up to `max_frame_bytes` (including LF).

    Returns `None` on clean EOF before any bytes are read.
    Raises `WorkerFrameTooLargeError` after draining the oversized line.
    Raises `WorkerProtocolError` if EOF arrives mid-frame without a trailing LF.
    """
    _validate_max_frame_bytes(max_frame_bytes)
    line = reader.readline(max_frame_bytes + 1)
    if not line:
        return None
    if not line.endswith(b"\n"):
        if len(line) > max_frame_bytes:
            _drain_until_newline(reader)
            raise WorkerFrameTooLargeError(
                f"request frame exceeds {max_frame_bytes} bytes"
            )
        raise WorkerProtocolError("worker frame is missing its final newline")
    if len(line) > max_frame_bytes:
        raise WorkerFrameTooLargeError(f"request frame exceeds {max_frame_bytes} bytes")
    return line


def _strip_line_ending(line: bytes) -> bytes:
    if line.endswith(b"\n"):
        line = line[:-1]
    if line.endswith(b"\r"):
        line = line[:-1]
    return line


def decode_arguments(request: dict[str, object]) -> dict[str, object]:
    """Decode the v1 applet argument map from the last entry in `arguments`."""
    arguments = request.get("arguments")
    if not isinstance(arguments, list) or not arguments:
        raise WorkerRequestError("request must carry at least one argument")
    encoded = arguments[-1]
    if not isinstance(encoded, str):
        raise WorkerRequestError("expected the applet JSON argument map")
    try:
        value = json.loads(encoded)
    except ValueError as error:
        raise WorkerRequestError(f"applet arguments are not JSON: {error}") from None
    if not isinstance(value, dict):
        raise WorkerRequestError("applet arguments must be an object")
    return value


def decode_arguments_v2(request: dict[str, object]) -> dict[str, object]:
    """Decode the v2 applet argument map from `value`, falling back to `arguments[-1]`."""
    arguments = request.get("arguments")
    if not isinstance(arguments, list) or not all(isinstance(item, str) for item in arguments):
        raise WorkerRequestError("request arguments must be a list of strings")
    if "value" in request and request["value"] is not None:
        value = request["value"]
        if not isinstance(value, dict):
            raise WorkerRequestError("v2 typed JSON value must be an object")
        return value
    return decode_arguments(request)


def decode_input_bytes(request: dict[str, object], protocol_version: int) -> bytes:
    """Decode request input bytes for either protocol v1 or v2."""
    if protocol_version == 2:
        encoded = request.get("input_base64")
        if not isinstance(encoded, str):
            raise WorkerProtocolError("v2 request input_base64 must be a string")
        return decode_base64_strict(encoded)
    raw = request.get("input", [])
    if not isinstance(raw, list):
        raise WorkerProtocolError("v1 request input must be a list of byte values")
    for item in raw:
        if not _is_int(item) or item < 0 or item > 255:  # type: ignore[operator]
            raise WorkerProtocolError("v1 request input entries must be integers in 0..=255")
    return bytes(raw)  # type: ignore[arg-type]


def _encode_response_v2_ok(
    request_id: int, json_output: bool, result: object
) -> dict[str, object]:
    if json_output:
        if isinstance(result, (bytes, bytearray, memoryview)):
            raise WorkerRequestError(
                "worker returned raw bytes for a request expecting json_output"
            )
        return {
            "version": 2,
            "id": request_id,
            "status": STATUS_OK,
            "value": result,
        }
    if isinstance(result, (bytes, bytearray, memoryview)):
        payload = bytes(result)
    else:
        payload = _encode_json_bytes(result) + b"\n"
    return {
        "version": 2,
        "id": request_id,
        "status": STATUS_OK,
        "output_base64": encode_base64(payload),
    }


def _encode_response_v2_error(
    request_id: int,
    json_output: bool,
    message: str,
    *,
    status: int = STATUS_REJECTED,
) -> dict[str, object]:
    response: dict[str, object] = {
        "version": 2,
        "id": request_id,
        "status": status,
        "stderr": _truncate_stderr(message),
    }
    if json_output:
        response["value"] = None
    else:
        response["output_base64"] = ""
    return response


def _is_handshake_object(value: object) -> bool:
    return (
        isinstance(value, dict)
        and value.get("type") == "handshake"
        and value.get("protocol") == PROTOCOL_NAME
        and isinstance(value.get("versions"), list)
        and "id" not in value
        and "arguments" not in value
    )


def _error_status(error: Exception) -> int:
    if isinstance(error, WorkerRequestError):
        return error.status
    return STATUS_REJECTED


def answer(line: bytes, handler: Handler) -> dict[str, object]:
    """Return the v1 response object for one request line. Never raises."""
    request_id: object = None
    try:
        request = json.loads(line)
        if not isinstance(request, dict) or "id" not in request:
            raise WorkerProtocolError("request frame must be an object with an id")
        request_id = request["id"]
        result = handler(decode_arguments(request))
        if isinstance(result, (bytes, bytearray, memoryview)):
            output = list(bytes(result))
        else:
            output = list(_encode_json_bytes(result))
        return {"id": request_id, "status": STATUS_OK, "output": output}
    except Exception as error:  # Reject this request only; the worker keeps serving.
        return {
            "id": request_id,
            "status": _error_status(error),
            "output": list(b"{}"),
            "stderr": _truncate_stderr(str(error)),
        }


class WorkerSession:
    """Stateful JSON-lines worker session supporting protocol v1 and v2 negotiation."""

    def __init__(
        self,
        handler: Handler,
        *,
        max_frame_bytes: int = MAX_FRAME_BYTES,
        raw_handler: RequestHandler | None = None,
        on_shutdown: Callable[[], None] | None = None,
    ) -> None:
        _validate_max_frame_bytes(max_frame_bytes)
        self._handler = handler
        self._raw_handler = raw_handler
        self._max_frame_bytes = max_frame_bytes
        self._on_shutdown = on_shutdown
        self._v2_negotiated = False
        self._closed = False

    @property
    def protocol_version(self) -> int:
        return 2 if self._v2_negotiated else 1

    @property
    def max_frame_bytes(self) -> int:
        return self._max_frame_bytes

    @property
    def closed(self) -> bool:
        return self._closed

    def close(self) -> None:
        """Run the shutdown hook once, idempotently."""
        if self._closed:
            return
        self._closed = True
        if self._on_shutdown is not None:
            self._on_shutdown()

    def _invoke(self, req: WorkerRequest) -> object:
        if self._raw_handler is not None:
            return self._raw_handler(req)
        return self._handler(req.arguments)

    def _handle_handshake(self, raw_line: bytes, parsed: dict[str, object]) -> dict[str, object]:
        if self._v2_negotiated:
            return {
                "type": "handshake",
                "protocol": PROTOCOL_NAME,
                "error": "protocol version cannot be renegotiated",
            }
        try:
            strict = load_json_strict(raw_line)
        except WorkerProtocolError:
            return {"type": "handshake", "version": 1}
        if not isinstance(strict, dict):
            return {"type": "handshake", "version": 1}
        versions = parsed.get("versions")
        supports_v2 = isinstance(versions, list) and any(
            _is_int(item) and item == 2 for item in versions
        )
        if supports_v2:
            self._v2_negotiated = True
            return {
                "type": "handshake",
                "protocol": PROTOCOL_NAME,
                "version": 2,
            }
        return {"type": "handshake", "version": 1}

    def _handle_v2_request(self, raw_line: bytes) -> dict[str, object]:
        request_id = 0
        json_output = False
        try:
            parsed = load_json_strict(raw_line)
            if not isinstance(parsed, dict):
                raise WorkerProtocolError("v2 request frame must be a JSON object")
            if _is_handshake_object(parsed):
                return self._handle_handshake(raw_line, parsed)
            raw_id = parsed.get("id")
            if _is_nonneg_int(raw_id):
                request_id = int(raw_id)  # type: ignore[arg-type]
            raw_json_output = parsed.get("json_output")
            if isinstance(raw_json_output, bool):
                json_output = raw_json_output
            version = parsed.get("version")
            if not _is_int(version) or version != 2:
                raise WorkerProtocolError(
                    "frame version is missing or unsupported after v2 handshake"
                )
            unknown = set(parsed.keys()) - _V2_REQUEST_FIELDS
            if unknown:
                names = ", ".join(sorted(unknown))
                raise WorkerProtocolError(f"v2 request contains unknown field(s): {names}")
            if not _is_nonneg_int(raw_id):
                raise WorkerProtocolError("v2 request id must be a non-negative integer")
            if not isinstance(raw_json_output, bool):
                raise WorkerProtocolError("v2 request json_output must be a boolean")
            if "input_base64" not in parsed:
                raise WorkerProtocolError("v2 request is missing input_base64")
            raw_args = parsed.get("arguments")
            if not isinstance(raw_args, list) or not all(
                isinstance(item, str) for item in raw_args
            ):
                raise WorkerRequestError("request arguments must be a list of strings")
            input_bytes = decode_input_bytes(parsed, 2)
            arguments = decode_arguments_v2(parsed)
            req = WorkerRequest(
                protocol_version=2,
                request_id=request_id,
                arguments=arguments,
                raw_arguments=raw_args,
                input_bytes=input_bytes,
                json_output=json_output,
            )
            result = self._invoke(req)
            return _encode_response_v2_ok(request_id, json_output, result)
        except Exception as error:
            return _encode_response_v2_error(
                request_id, json_output, str(error), status=_error_status(error)
            )

    def _handle_v1_request(self, raw_line: bytes) -> dict[str, object]:
        request_id: object = None
        try:
            parsed = json.loads(raw_line)
            if not isinstance(parsed, dict) or "id" not in parsed:
                raise WorkerProtocolError("request frame must be an object with an id")
            request_id = parsed["id"]
            if self._raw_handler is None:
                return answer(raw_line, self._handler)
            raw_args = parsed.get("arguments")
            if not isinstance(raw_args, list) or not all(
                isinstance(item, str) for item in raw_args
            ):
                raise WorkerRequestError("request arguments must be a list of strings")
            arguments = decode_arguments(parsed)
            input_bytes = decode_input_bytes(parsed, 1)
            req = WorkerRequest(
                protocol_version=1,
                request_id=request_id,  # type: ignore[arg-type]
                arguments=arguments,
                raw_arguments=raw_args,
                input_bytes=input_bytes,
                json_output=False,
            )
            result = self._raw_handler(req)
            if isinstance(result, (bytes, bytearray, memoryview)):
                output = list(bytes(result))
            else:
                output = list(_encode_json_bytes(result))
            return {"id": request_id, "status": STATUS_OK, "output": output}
        except Exception as error:
            return {
                "id": request_id,
                "status": _error_status(error),
                "output": list(b"{}"),
                "stderr": _truncate_stderr(str(error)),
            }

    def oversized_request_response(self, message: str) -> dict[str, object]:
        """Build a bounded status-2 error response matching the active wire version."""
        if self._v2_negotiated:
            return _encode_response_v2_error(0, False, message)
        return {
            "id": None,
            "status": STATUS_REJECTED,
            "output": list(b"{}"),
            "stderr": _truncate_stderr(message),
        }

    def handle_line(self, line: bytes) -> dict[str, object]:
        """Process one request or handshake line and return the response object.

        Never raises for malformed, oversized, or failing requests.
        """
        if len(line) > self._max_frame_bytes:
            return self.oversized_request_response(
                f"request frame exceeds {self._max_frame_bytes} bytes"
            )
        stripped = _strip_line_ending(line)
        if self._v2_negotiated:
            return self._handle_v2_request(stripped)
        try:
            probe = json.loads(stripped)
        except ValueError:
            return self._handle_v1_request(stripped)
        if _is_handshake_object(probe):
            return self._handle_handshake(stripped, probe)
        return self._handle_v1_request(stripped)

    def encode_frame(self, response: dict[str, object]) -> bytes:
        """Serialize a response object to one LF-terminated UTF-8 frame.

        If the serialized frame exceeds `max_frame_bytes`, returns a bounded
        `output_too_large` status-2 fallback frame instead.
        """
        try:
            encoded = _encode_json_bytes(response) + b"\n"
        except (TypeError, ValueError) as error:
            if self._v2_negotiated:
                req_id = response.get("id")
                safe_id = int(req_id) if _is_nonneg_int(req_id) else 0  # type: ignore[arg-type]
                json_out = "value" in response
                fallback = _encode_response_v2_error(
                    safe_id, json_out, f"response is not valid JSON: {error}"
                )
            else:
                fallback = {
                    "id": response.get("id"),
                    "status": STATUS_REJECTED,
                    "output": list(b"{}"),
                    "stderr": _truncate_stderr(f"response is not valid JSON: {error}"),
                }
            encoded = _encode_json_bytes(fallback) + b"\n"

        if len(encoded) <= self._max_frame_bytes:
            return encoded

        message = f"output_too_large: response exceeds {self._max_frame_bytes} bytes"
        if self._v2_negotiated:
            req_id = response.get("id")
            safe_id = int(req_id) if _is_nonneg_int(req_id) else 0  # type: ignore[arg-type]
            json_out = "value" in response
            fallback = _encode_response_v2_error(safe_id, json_out, message)
        else:
            fallback = {
                "id": response.get("id"),
                "status": STATUS_REJECTED,
                "output": [],
                "stderr": _truncate_stderr(message),
            }
        fallback_encoded = _encode_json_bytes(fallback) + b"\n"
        if len(fallback_encoded) > self._max_frame_bytes:
            raise WorkerFrameTooLargeError(
                f"error response frame exceeds {self._max_frame_bytes} bytes"
            )
        return fallback_encoded


def answer_v2(
    line: bytes,
    handler: Handler,
    *,
    max_frame_bytes: int = MAX_FRAME_BYTES,
    raw_handler: RequestHandler | None = None,
) -> dict[str, object]:
    """Answer one protocol-v2 request line (assuming handshake already completed)."""
    session = WorkerSession(
        handler, max_frame_bytes=max_frame_bytes, raw_handler=raw_handler
    )
    session._v2_negotiated = True
    return session.handle_line(line)


def serve(
    handler: Handler,
    reader: BinaryIO,
    writer: BinaryIO,
    *,
    max_frame_bytes: int = MAX_FRAME_BYTES,
    raw_handler: RequestHandler | None = None,
    on_shutdown: Callable[[], None] | None = None,
    install_signal_handlers: bool = False,
) -> int:
    """Serve JSON-lines requests (v1 and v2) until EOF, broken pipe, or shutdown signal."""
    session = WorkerSession(
        handler,
        max_frame_bytes=max_frame_bytes,
        raw_handler=raw_handler,
        on_shutdown=on_shutdown,
    )
    shutdown_requested = False
    previous_handlers: dict[int, object] = {}

    if install_signal_handlers:
        def _request_shutdown(_signum: int, _frame: object) -> None:
            nonlocal shutdown_requested
            shutdown_requested = True

        for sig in (signal.SIGTERM, signal.SIGINT):
            try:
                previous_handlers[sig] = signal.getsignal(sig)
                signal.signal(sig, _request_shutdown)
            except (ValueError, OSError):
                # Not running on the main thread; fall back to EOF/BrokenPipeError.
                pass

    try:
        while not shutdown_requested:
            try:
                line = read_bounded_line(reader, max_frame_bytes)
            except WorkerFrameTooLargeError as error:
                response = session.oversized_request_response(str(error))
            except WorkerProtocolError as error:
                response = session.oversized_request_response(str(error))
                frame = session.encode_frame(response)
                writer.write(frame)
                writer.flush()
                return 0
            else:
                if line is None:
                    return 0
                response = session.handle_line(line)

            frame = session.encode_frame(response)
            writer.write(frame)
            writer.flush()
        return 0
    except (BrokenPipeError, KeyboardInterrupt):
        return 0
    finally:
        for sig, prev in previous_handlers.items():
            try:
                signal.signal(sig, prev)  # type: ignore[arg-type]
            except (ValueError, OSError):
                pass
        session.close()


def evaluate(mode: str, arguments: dict[str, object]) -> object:
    if mode == "clock_local":
        if not isinstance(arguments.get("pulse"), int) or isinstance(
            arguments.get("pulse"), bool
        ):
            raise ValueError("pulse must be an integer")
        return int(time.time())
    if mode == "clock_format":
        seconds = arguments.get("seconds")
        if not isinstance(seconds, int) or isinstance(seconds, bool):
            raise ValueError("seconds must be an integer")
        day_seconds = seconds % 86_400
        hours, remainder = divmod(day_seconds, 3_600)
        minutes, second = divmod(remainder, 60)
        return {"text": f"{hours:02d}:{minutes:02d}:{second:02d} UTC"}
    raise ValueError(f"unsupported worker mode {mode!r}")


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    max_frame_bytes = MAX_FRAME_BYTES
    if len(args) == 4 and args[0] == "--worker" and args[2] == "--max-frame-bytes":
        try:
            max_frame_bytes = int(args[3])
            _validate_max_frame_bytes(max_frame_bytes)
        except ValueError as error:
            print(f"invalid --max-frame-bytes: {error}", file=sys.stderr)
            return 2
        mode = args[1]
    elif len(args) == 2 and args[0] == "--worker":
        mode = args[1]
    else:
        print("expected --worker MODE [--max-frame-bytes N]", file=sys.stderr)
        return 2
    return serve(
        lambda arguments: evaluate(mode, arguments),
        sys.stdin.buffer,
        sys.stdout.buffer,
        max_frame_bytes=max_frame_bytes,
        install_signal_handlers=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())
