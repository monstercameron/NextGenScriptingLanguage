#!/usr/bin/env python3
"""Checks for the worker SDK in examples/desktop/workers.py and the starter template.

Standard library only.
Run with: python3 -m unittest -v tools/test_workers_sdk.py
"""

from __future__ import annotations

import base64
import importlib.util
import io
import json
import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKERS = ROOT / "examples" / "desktop" / "workers.py"
TEMPLATE_DIR = ROOT / "examples" / "applet-template"
TEMPLATE_WORKER = TEMPLATE_DIR / "worker.py"
TEMPLATE_CASES = TEMPLATE_DIR / "cases.json"

_spec = importlib.util.spec_from_file_location("desktop_workers", WORKERS)
assert _spec is not None and _spec.loader is not None
workers = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = workers
_spec.loader.exec_module(workers)


def request_line(request_id: object, arguments: object) -> bytes:
    frame = {"id": request_id, "arguments": arguments, "input": []}
    return json.dumps(frame).encode("utf-8") + b"\n"


def v2_handshake_line(versions: list[object] | None = None) -> bytes:
    frame = {
        "type": "handshake",
        "protocol": workers.PROTOCOL_NAME,
        "versions": [2] if versions is None else versions,
    }
    return json.dumps(frame).encode("utf-8") + b"\n"


def v2_request_line(
    request_id: int,
    arguments: list[str],
    *,
    value: object = None,
    include_value: bool = False,
    input_bytes: bytes = b"",
    input_base64: str | None = None,
    json_output: bool = True,
    extra: dict[str, object] | None = None,
) -> bytes:
    frame: dict[str, object] = {
        "version": 2,
        "id": request_id,
        "arguments": arguments,
        "input_base64": (
            base64.b64encode(input_bytes).decode("ascii")
            if input_base64 is None
            else input_base64
        ),
        "json_output": json_output,
    }
    if include_value or value is not None:
        frame["value"] = value
    if extra:
        frame.update(extra)
    return json.dumps(frame, separators=(",", ":")).encode("utf-8") + b"\n"


def decoded_output(response: dict[str, object]) -> object:
    return json.loads(bytes(response["output"]).decode("utf-8"))  # type: ignore[arg-type]


def echo_handler(arguments: dict[str, object]) -> object:
    if "fail" in arguments:
        raise ValueError(str(arguments["fail"]))
    if "status_fail" in arguments:
        raise workers.WorkerRequestError("custom absence", status=1)
    return {"echo": arguments}


def binary_echo_handler(request: workers.WorkerRequest) -> object:
    if request.arguments.get("mode") == "raw":
        return request.input_bytes[::-1]
    return {"len": len(request.input_bytes), "args": request.arguments}


class AnswerTests(unittest.TestCase):
    def test_success_is_typed_status_zero_with_json_output(self) -> None:
        line = request_line(7, ['{"x": 1}'])
        response = workers.answer(line, echo_handler)
        self.assertEqual(response["id"], 7)
        self.assertEqual(response["status"], workers.STATUS_OK)
        self.assertEqual(decoded_output(response), {"echo": {"x": 1}})

    def test_bad_arguments_are_typed_status_two_with_message(self) -> None:
        for arguments in ([], ["not json"], ["[1, 2]"], [5]):
            with self.subTest(arguments=arguments):
                response = workers.answer(request_line(9, arguments), echo_handler)
                self.assertEqual(response["id"], 9)
                self.assertEqual(response["status"], workers.STATUS_REJECTED)
                self.assertEqual(decoded_output(response), {})
                self.assertIsInstance(response["stderr"], str)
                self.assertTrue(response["stderr"])

    def test_handler_rejection_keeps_the_request_id(self) -> None:
        response = workers.answer(request_line(3, ['{"fail": "no pulse"}']), echo_handler)
        self.assertEqual(response["id"], 3)
        self.assertEqual(response["status"], workers.STATUS_REJECTED)
        self.assertEqual(response["stderr"], "no pulse")

    def test_custom_worker_request_error_status_is_preserved(self) -> None:
        response = workers.answer(
            request_line(8, ['{"status_fail": true}']), echo_handler
        )
        self.assertEqual(response["id"], 8)
        self.assertEqual(response["status"], 1)
        self.assertEqual(response["stderr"], "custom absence")

    def test_malformed_line_answers_with_null_id(self) -> None:
        for line in (b"not json\n", b"[1, 2]\n", b'{"arguments": []}\n'):
            with self.subTest(line=line):
                response = workers.answer(line, echo_handler)
                self.assertIsNone(response["id"])
                self.assertEqual(response["status"], workers.STATUS_REJECTED)

    def test_stderr_is_bounded_to_the_protocol_limit(self) -> None:
        def loud(arguments: dict[str, object]) -> object:
            raise ValueError("é" * 5000)

        response = workers.answer(request_line(1, ["{}"]), loud)
        self.assertLessEqual(
            len(response["stderr"].encode("utf-8")), workers.MAX_STDERR_BYTES  # type: ignore[union-attr]
        )


class ProtocolV2Tests(unittest.TestCase):
    def test_handshake_negotiates_v2_and_rejects_renegotiation(self) -> None:
        session = workers.WorkerSession(echo_handler)
        self.assertEqual(session.protocol_version, 1)

        ack = session.handle_line(v2_handshake_line([2]))
        self.assertEqual(
            ack,
            {
                "type": "handshake",
                "protocol": workers.PROTOCOL_NAME,
                "version": 2,
            },
        )
        self.assertEqual(session.protocol_version, 2)

        again = session.handle_line(v2_handshake_line([2]))
        self.assertEqual(again["type"], "handshake")
        self.assertEqual(again["protocol"], workers.PROTOCOL_NAME)
        self.assertIn("error", again)

    def test_handshake_without_v2_falls_back_to_v1(self) -> None:
        session = workers.WorkerSession(echo_handler)
        ack = session.handle_line(v2_handshake_line([1]))
        self.assertEqual(ack, {"type": "handshake", "version": 1})
        self.assertEqual(session.protocol_version, 1)

    def test_handshake_with_duplicate_keys_falls_back_to_v1(self) -> None:
        raw = (
            b'{"type":"handshake","protocol":"ngsl.json-lines-worker",'
            b'"versions":[2],"versions":[2]}\n'
        )
        session = workers.WorkerSession(echo_handler)
        ack = session.handle_line(raw)
        self.assertEqual(ack, {"type": "handshake", "version": 1})
        self.assertEqual(session.protocol_version, 1)

    def test_v2_typed_json_output_and_value_payload(self) -> None:
        line = v2_request_line(
            10,
            ["fixture.echo", "--args"],
            value={"payload": {"count": 7}},
            json_output=True,
        )
        response = workers.answer_v2(line, echo_handler)
        self.assertEqual(response["version"], 2)
        self.assertEqual(response["id"], 10)
        self.assertEqual(response["status"], workers.STATUS_OK)
        self.assertEqual(response["value"], {"echo": {"payload": {"count": 7}}})
        self.assertNotIn("output_base64", response)

    def test_v2_value_omitted_falls_back_to_arguments_last(self) -> None:
        line = v2_request_line(11, ['{"fallback": true}'], json_output=True)
        response = workers.answer_v2(line, echo_handler)
        self.assertEqual(response["status"], workers.STATUS_OK)
        self.assertEqual(response["value"], {"echo": {"fallback": True}})

    def test_v2_base64_json_byte_output(self) -> None:
        line = v2_request_line(12, ["--args"], value={"a": 1}, json_output=False)
        response = workers.answer_v2(line, echo_handler)
        self.assertEqual(response["version"], 2)
        self.assertEqual(response["id"], 12)
        self.assertEqual(response["status"], workers.STATUS_OK)
        self.assertNotIn("value", response)
        raw = base64.b64decode(response["output_base64"], validate=True)  # type: ignore[arg-type]
        self.assertTrue(raw.endswith(b"\n"))
        self.assertEqual(json.loads(raw), {"echo": {"a": 1}})

    def test_v2_binary_input_and_output_roundtrip(self) -> None:
        payload = bytes(range(256))
        line = v2_request_line(
            13,
            ["--args"],
            value={"mode": "raw"},
            input_bytes=payload,
            json_output=False,
        )
        response = workers.answer_v2(
            line, echo_handler, raw_handler=binary_echo_handler
        )
        self.assertEqual(response["status"], workers.STATUS_OK)
        self.assertNotIn("value", response)
        decoded = base64.b64decode(response["output_base64"], validate=True)  # type: ignore[arg-type]
        self.assertEqual(decoded, payload[::-1])

    def test_v2_raw_bytes_rejected_when_json_output_requested(self) -> None:
        line = v2_request_line(
            14,
            ["--args"],
            value={"mode": "raw"},
            input_bytes=b"\x00\xff",
            json_output=True,
        )
        response = workers.answer_v2(
            line, echo_handler, raw_handler=binary_echo_handler
        )
        self.assertEqual(response["status"], workers.STATUS_REJECTED)
        self.assertIsNone(response["value"])
        self.assertNotIn("output_base64", response)

    def test_v2_rejects_duplicate_keys_unknown_fields_and_bad_base64(self) -> None:
        dup_line = (
            b'{"version":2,"id":15,"arguments":["--args"],"input_base64":"",'
            b'"value":{"x":1,"x":2},"json_output":true}\n'
        )
        dup_resp = workers.answer_v2(dup_line, echo_handler)
        self.assertEqual(dup_resp["status"], workers.STATUS_REJECTED)
        self.assertIn("duplicate object key", dup_resp["stderr"])

        unknown_line = v2_request_line(
            16, ["--args"], value={"x": 1}, json_output=True, extra={"bogus": 1}
        )
        unknown_resp = workers.answer_v2(unknown_line, echo_handler)
        self.assertEqual(unknown_resp["status"], workers.STATUS_REJECTED)
        self.assertIn("unknown field", unknown_resp["stderr"])

        b64_line = v2_request_line(
            17, ["--args"], value={"x": 1}, input_base64="!!!not-base64!!!", json_output=False
        )
        b64_resp = workers.answer_v2(b64_line, echo_handler)
        self.assertEqual(b64_resp["status"], workers.STATUS_REJECTED)
        self.assertEqual(b64_resp["output_base64"], "")
        self.assertNotIn("value", b64_resp)
        self.assertIn("base64", b64_resp["stderr"])

    def test_v2_rejects_missing_or_wrong_version_and_nan(self) -> None:
        no_ver = b'{"id":18,"arguments":["{}"],"input_base64":"","json_output":true}\n'
        resp = workers.answer_v2(no_ver, echo_handler)
        self.assertEqual(resp["id"], 18)
        self.assertEqual(resp["status"], workers.STATUS_REJECTED)
        self.assertIsNone(resp["value"])

        nan_line = (
            b'{"version":2,"id":19,"arguments":["--args"],"input_base64":"",'
            b'"value":{"x":NaN},"json_output":true}\n'
        )
        nan_resp = workers.answer_v2(nan_line, echo_handler)
        self.assertEqual(nan_resp["status"], workers.STATUS_REJECTED)
        self.assertIn("NaN", nan_resp["stderr"])

    def test_v2_error_shape_and_nan_handler_return(self) -> None:
        def returns_nan(arguments: dict[str, object]) -> object:
            return {"bad": float("nan")}

        session = workers.WorkerSession(returns_nan)
        session.handle_line(v2_handshake_line([2]))
        response = session.handle_line(
            v2_request_line(20, ["--args"], value={}, json_output=True)
        )
        encoded = session.encode_frame(response)
        decoded = json.loads(encoded)
        self.assertEqual(decoded["version"], 2)
        self.assertEqual(decoded["id"], 20)
        self.assertEqual(decoded["status"], workers.STATUS_REJECTED)
        self.assertIsNone(decoded["value"])
        self.assertNotIn("output_base64", decoded)

    def test_v2_stderr_is_bounded(self) -> None:
        def loud(arguments: dict[str, object]) -> object:
            raise ValueError("é" * 5000)

        line = v2_request_line(21, ["--args"], value={}, json_output=True)
        response = workers.answer_v2(line, loud)
        self.assertLessEqual(
            len(response["stderr"].encode("utf-8")), workers.MAX_STDERR_BYTES  # type: ignore[union-attr]
        )


class FrameLimitAndShutdownTests(unittest.TestCase):
    def test_read_bounded_line_exact_limit_and_oversized_drain(self) -> None:
        exact = b"12345\n"
        reader = io.BytesIO(exact + b"123456\n" + b"ok\n")
        self.assertEqual(workers.read_bounded_line(reader, 6), exact)
        with self.assertRaises(workers.WorkerFrameTooLargeError):
            workers.read_bounded_line(reader, 6)
        self.assertEqual(workers.read_bounded_line(reader, 6), b"ok\n")
        self.assertIsNone(workers.read_bounded_line(reader, 6))

    def test_read_bounded_line_rejects_missing_trailing_newline(self) -> None:
        with self.assertRaises(workers.WorkerProtocolError):
            workers.read_bounded_line(io.BytesIO(b"partial"), 64)

    def test_serve_rejects_oversized_v2_request_and_keeps_serving(self) -> None:
        limit = 160
        oversized = v2_request_line(
            1, ["--args"], value={"big": "x" * 400}, json_output=True
        )
        valid = v2_request_line(2, ["--args"], value={"ok": True}, json_output=True)
        reader = io.BytesIO(v2_handshake_line([2]) + oversized + valid)
        writer = io.BytesIO()
        self.assertEqual(
            workers.serve(echo_handler, reader, writer, max_frame_bytes=limit), 0
        )
        responses = [json.loads(line) for line in writer.getvalue().splitlines()]
        self.assertEqual(responses[0]["version"], 2)
        self.assertEqual(responses[1]["status"], workers.STATUS_REJECTED)
        self.assertIn("exceeds", responses[1]["stderr"])
        self.assertEqual(responses[2]["id"], 2)
        self.assertEqual(responses[2]["status"], workers.STATUS_OK)
        self.assertEqual(responses[2]["value"], {"echo": {"ok": True}})

    def test_serve_rejects_oversized_response_with_fallback(self) -> None:
        def bulky(arguments: dict[str, object]) -> object:
            return {"data": "y" * 500}

        reader = io.BytesIO(
            v2_handshake_line([2])
            + v2_request_line(3, ["--args"], value={}, json_output=True)
            + v2_request_line(4, ["--args"], value={}, json_output=False)
        )
        writer = io.BytesIO()
        self.assertEqual(
            workers.serve(bulky, reader, writer, max_frame_bytes=200), 0
        )
        responses = [json.loads(line) for line in writer.getvalue().splitlines()]
        self.assertEqual(responses[1]["id"], 3)
        self.assertEqual(responses[1]["status"], workers.STATUS_REJECTED)
        self.assertIsNone(responses[1]["value"])
        self.assertIn("output_too_large", responses[1]["stderr"])
        self.assertEqual(responses[2]["id"], 4)
        self.assertEqual(responses[2]["status"], workers.STATUS_REJECTED)
        self.assertEqual(responses[2]["output_base64"], "")
        self.assertIn("output_too_large", responses[2]["stderr"])

    def test_invalid_max_frame_bytes_rejected(self) -> None:
        for bad in (0, -1, True, workers.MAX_FRAME_BYTES + 1):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    workers.WorkerSession(echo_handler, max_frame_bytes=bad)  # type: ignore[arg-type]

    def test_shutdown_hook_called_once_on_eof_and_broken_pipe(self) -> None:
        calls = 0

        def on_shutdown() -> None:
            nonlocal calls
            calls += 1

        writer = io.BytesIO()
        self.assertEqual(
            workers.serve(echo_handler, io.BytesIO(b""), writer, on_shutdown=on_shutdown),
            0,
        )
        self.assertEqual(calls, 1)

        class BrokenWriter(io.BytesIO):
            def write(self, data: bytes) -> int:  # type: ignore[override]
                raise BrokenPipeError("peer closed")

        self.assertEqual(
            workers.serve(
                echo_handler,
                io.BytesIO(request_line(1, ["{}"])),
                BrokenWriter(),
                on_shutdown=on_shutdown,
            ),
            0,
        )
        self.assertEqual(calls, 2)


class ServeTests(unittest.TestCase):
    def test_in_process_pipe_answers_each_line_in_order(self) -> None:
        reader = io.BytesIO(
            request_line(1, ['{"x": 1}'])
            + b"garbage\n"
            + request_line(2, ['{"fail": "bad"}'])
        )
        writer = io.BytesIO()
        self.assertEqual(workers.serve(echo_handler, reader, writer), 0)
        responses = [json.loads(line) for line in writer.getvalue().splitlines()]
        self.assertEqual([r["id"] for r in responses], [1, None, 2])
        self.assertEqual([r["status"] for r in responses], [0, 2, 2])


class FixtureWorkerTests(unittest.TestCase):
    """Drive the demo worker as a real child process, the way the host runs it."""

    def run_worker(self, mode: str, lines: bytes) -> list[dict[str, object]]:
        completed = subprocess.run(
            [sys.executable, str(WORKERS), "--worker", mode],
            input=lines,
            capture_output=True,
            timeout=60,
            check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        return [json.loads(line) for line in completed.stdout.splitlines()]

    def test_clock_format_answers_typed_success_and_typed_rejection(self) -> None:
        responses = self.run_worker(
            "clock_format",
            request_line(11, ['{"seconds": 3661}'])
            + request_line(12, ['{"seconds": "soon"}']),
        )
        self.assertEqual(responses[0]["id"], 11)
        self.assertEqual(responses[0]["status"], workers.STATUS_OK)
        self.assertEqual(decoded_output(responses[0]), {"text": "01:01:01 UTC"})
        self.assertEqual(responses[1]["id"], 12)
        self.assertEqual(responses[1]["status"], workers.STATUS_REJECTED)
        self.assertIn("seconds must be an integer", responses[1]["stderr"])

    def test_clock_format_v2_subprocess_roundtrip(self) -> None:
        lines = (
            v2_handshake_line([2])
            + v2_request_line(
                21, ["desktop.clock_format"], value={"seconds": 3725}, json_output=True
            )
            + v2_request_line(
                22, ["desktop.clock_format"], value={"seconds": True}, json_output=True
            )
            + v2_request_line(
                23, ["desktop.clock_format"], value={"seconds": 0}, json_output=False
            )
        )
        responses = self.run_worker("clock_format", lines)
        self.assertEqual(
            responses[0],
            {"type": "handshake", "protocol": workers.PROTOCOL_NAME, "version": 2},
        )
        self.assertEqual(responses[1]["status"], workers.STATUS_OK)
        self.assertEqual(responses[1]["value"], {"text": "01:02:05 UTC"})
        self.assertNotIn("output_base64", responses[1])
        self.assertEqual(responses[2]["status"], workers.STATUS_REJECTED)
        self.assertIsNone(responses[2]["value"])
        self.assertIn("seconds must be an integer", responses[2]["stderr"])
        self.assertEqual(responses[3]["status"], workers.STATUS_OK)
        self.assertEqual(
            json.loads(base64.b64decode(responses[3]["output_base64"], validate=True)),  # type: ignore[arg-type]
            {"text": "00:00:00 UTC"},
        )

    def test_clock_local_returns_an_integer_for_a_valid_pulse(self) -> None:
        responses = self.run_worker("clock_local", request_line(4, ['{"pulse": 1}']))
        self.assertEqual(responses[0]["status"], workers.STATUS_OK)
        self.assertIsInstance(decoded_output(responses[0]), int)

    def test_unknown_mode_is_rejected_per_request(self) -> None:
        responses = self.run_worker("no_such_mode", request_line(5, ["{}"]))
        self.assertEqual(responses[0]["id"], 5)
        self.assertEqual(responses[0]["status"], workers.STATUS_REJECTED)
        self.assertIn("unsupported worker mode", responses[0]["stderr"])


class TemplateWorkerTests(unittest.TestCase):
    """Execute examples/applet-template/worker.py against cases.json over v1 and v2."""

    def _load_cases(self) -> list[dict[str, object]]:
        data = json.loads(TEMPLATE_CASES.read_text(encoding="utf-8"))
        self.assertEqual(data["applet"], "example.template_echo")
        return list(data["cases"])

    def _run_template(self, lines: bytes) -> list[dict[str, object]]:
        completed = subprocess.run(
            [sys.executable, "-u", str(TEMPLATE_WORKER)],
            input=lines,
            capture_output=True,
            timeout=60,
            check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        return [json.loads(line) for line in completed.stdout.splitlines()]

    def test_template_worker_v1_cases(self) -> None:
        cases = self._load_cases()
        payload = b"".join(
            request_line(idx, [json.dumps(case["arguments"])])
            for idx, case in enumerate(cases, start=1)
        )
        responses = self._run_template(payload)
        self.assertEqual(len(responses), len(cases))
        for idx, (case, response) in enumerate(zip(cases, responses), start=1):
            with self.subTest(case=case["name"]):
                expect = case["expect"]
                self.assertEqual(response["id"], idx)
                self.assertEqual(response["status"], expect["status"])  # type: ignore[index]
                if expect["status"] == 0:  # type: ignore[index]
                    self.assertEqual(decoded_output(response), expect["output"])  # type: ignore[index]
                else:
                    self.assertIn(expect["stderr_contains"], response["stderr"])  # type: ignore[index]

    def test_template_worker_v2_cases(self) -> None:
        cases = self._load_cases()
        payload = v2_handshake_line([2]) + b"".join(
            v2_request_line(
                idx,
                ["example.template_echo", "--args"],
                value=case["arguments"],
                json_output=True,
            )
            for idx, case in enumerate(cases, start=1)
        )
        responses = self._run_template(payload)
        self.assertEqual(
            responses[0],
            {"type": "handshake", "protocol": workers.PROTOCOL_NAME, "version": 2},
        )
        for idx, (case, response) in enumerate(zip(cases, responses[1:]), start=1):
            with self.subTest(case=case["name"]):
                expect = case["expect"]
                self.assertEqual(response["version"], 2)
                self.assertEqual(response["id"], idx)
                self.assertEqual(response["status"], expect["status"])  # type: ignore[index]
                self.assertNotIn("output_base64", response)
                if expect["status"] == 0:  # type: ignore[index]
                    self.assertEqual(response["value"], expect["output"])  # type: ignore[index]
                else:
                    self.assertIsNone(response["value"])
                    self.assertIn(expect["stderr_contains"], response["stderr"])  # type: ignore[index]


if __name__ == "__main__":
    unittest.main()
