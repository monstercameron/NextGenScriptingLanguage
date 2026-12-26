#!/usr/bin/env python3
"""Offline guard tests for the opt-in Omarchy acceptance harness."""

from __future__ import annotations

import json
import os
import importlib.util
import pathlib
import socket
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest import mock


ROOT = pathlib.Path(__file__).resolve().parents[1]
HARNESS = ROOT / "tools" / "omarchy_acceptance.py"
SPEC = importlib.util.spec_from_file_location("omarchy_acceptance", HARNESS)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("could not load acceptance harness for focused helper tests")
ACCEPTANCE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = ACCEPTANCE
SPEC.loader.exec_module(ACCEPTANCE)


class HyprlandFocusCompatibilityTests(unittest.TestCase):
    def test_lua_dispatch_uses_documented_object_then_verifies_active_address(self) -> None:
        calls: list[list[str]] = []
        responses = [
            SimpleNamespace(returncode=0, stdout="ok\n", stderr=""),
            SimpleNamespace(returncode=0, stdout=json.dumps({"address": "0xabc"}), stderr=""),
        ]

        def runner(command: list[str], **_kwargs: object) -> SimpleNamespace:
            calls.append(command)
            return responses.pop(0)

        result = ACCEPTANCE.focus_hyprland_window(
            "/usr/bin/hyprctl",
            "Hyprland 0.56.2 built from branch v0.56.2 at commit efb5099",
            "0xabc",
            command_runner=runner,
        )
        self.assertEqual(
            calls,
            [
                ["/usr/bin/hyprctl", "dispatch", "hl.dsp.focus({ window = 'address:0xabc' })"],
                ["/usr/bin/hyprctl", "-j", "activewindow"],
            ],
        )
        self.assertEqual(result["focus_form"], "lua_dispatcher_object")
        self.assertEqual(result["focus_command"], calls[0])
        self.assertEqual(result["active_window_command"], calls[1])
        self.assertEqual(result["active_window_address"], "0xabc")
        self.assertTrue(result["active_window_verified"])

    def test_legacy_version_form_is_selected_and_mismatch_fails_closed(self) -> None:
        calls: list[list[str]] = []
        responses = [
            SimpleNamespace(returncode=0, stdout="ok\n", stderr=""),
            SimpleNamespace(returncode=0, stdout=json.dumps({"address": "0xdef"}), stderr=""),
        ]

        def runner(command: list[str], **_kwargs: object) -> SimpleNamespace:
            calls.append(command)
            return responses.pop(0)

        result = ACCEPTANCE.focus_hyprland_window(
            "/usr/bin/hyprctl",
            "Hyprland 0.54.3 built from branch v0.54.3",
            "0xabc",
            command_runner=runner,
        )
        self.assertEqual(
            calls[0],
            ["/usr/bin/hyprctl", "dispatch", "focuswindow", "address:0xabc"],
        )
        self.assertEqual(calls[1], ["/usr/bin/hyprctl", "-j", "activewindow"])
        self.assertEqual(result["focus_form"], "legacy_named_dispatcher")
        self.assertEqual(result["status"], "fail")
        self.assertFalse(result.get("active_window_verified", False))

    def test_failed_lua_dispatch_does_not_query_or_accept_an_active_window(self) -> None:
        calls: list[list[str]] = []

        def runner(command: list[str], **_kwargs: object) -> SimpleNamespace:
            calls.append(command)
            return SimpleNamespace(returncode=1, stdout="", stderr="unsupported dispatcher")

        result = ACCEPTANCE.focus_hyprland_window(
            "/usr/bin/hyprctl",
            "Hyprland 0.56.2 built from branch v0.56.2",
            "0xabc",
            command_runner=runner,
        )
        self.assertEqual(len(calls), 1)
        self.assertEqual(result["status"], "fail")
        self.assertEqual(result["focus_form"], "lua_dispatcher_object")
        self.assertFalse(result.get("active_window_verified", False))


class RendererLogDiagnosticsTests(unittest.TestCase):
    def test_startup_failure_logs_survive_temp_cleanup_with_bounded_utf8_tails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="desktop renderer diagnostics ") as raw:
            root = pathlib.Path(raw)
            runtime_dir = root / "runtime"
            runtime_dir.mkdir(mode=0o700)
            runtime_dir = runtime_dir.resolve()
            binary = root / "execute"
            binary.write_bytes(b"offline fixture")
            binary.chmod(0o700)
            observed: dict[str, pathlib.Path] = {}
            limit = ACCEPTANCE.RENDERER_LOG_TAIL_BYTES
            stdout_payload = b"a" * limit + b"TAIL"
            stderr_payload = b"z" * (limit - 1) + b"\xff!"

            def start_renderer(_qs: str, _config: pathlib.Path, log_path: pathlib.Path, _environment: dict[str, str]):
                stdout_path = log_path.with_suffix(".stdout.log")
                stderr_path = log_path.with_suffix(".stderr.log")
                stdout = stdout_path.open("wb")
                stderr = stderr_path.open("wb")
                stdout.write(stdout_payload)
                stderr.write(stderr_payload)
                stdout.flush()
                stderr.flush()
                observed["temporary_directory"] = log_path.parent.parent
                process = SimpleNamespace(pid=1234, poll=lambda: 255, returncode=255)
                return process, stdout, stderr

            tools = {name: f"/usr/bin/{name}" for name in ("qs", "hyprctl", "busctl", "loginctl")}
            environment = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "XDG_SESSION_TYPE": "wayland",
                "WAYLAND_DISPLAY": "wayland-1",
                "HYPRLAND_INSTANCE_SIGNATURE": "offline-test",
                "DBUS_SESSION_BUS_ADDRESS": "unix:path=/tmp/dbus-offline-test",
                "XDG_SESSION_ID": "42",
                "EXECUTE_OMARCHY_SESSION_ID": "disposable-offline-test",
            }
            report = ACCEPTANCE.base_report(binary)
            with (
                mock.patch.dict(ACCEPTANCE.os.environ, environment, clear=True),
                mock.patch.object(ACCEPTANCE, "read_os_release", return_value={"ID": "arch"}),
                mock.patch.object(ACCEPTANCE, "check_runtime_dir", return_value=(runtime_dir, None)),
                mock.patch.object(ACCEPTANCE, "inspect_live_session", return_value=({"session": {"status": "pass"}}, [])),
                mock.patch.object(ACCEPTANCE, "command_version", return_value={"available": True, "returncode": 0, "stdout": "Hyprland 0.56.2", "stderr": ""}),
                mock.patch.object(ACCEPTANCE.shutil, "which", side_effect=lambda name: tools.get(name)),
                mock.patch.object(ACCEPTANCE, "start_quickshell", side_effect=start_renderer),
            ):
                ACCEPTANCE.invoke_live(binary, report)

            self.assertEqual(report["status"], "failed")
            self.assertEqual(report["failure"], "Quickshell exited before IPC readiness (255)")
            self.assertEqual(report["cleanup"]["temporary_directory"]["status"], "removed", report["cleanup"])
            self.assertFalse(observed["temporary_directory"].exists())
            self.assertEqual(report["renderer_launch"]["argv"][:2], ["/usr/bin/qs", "--path"])
            self.assertEqual(len(report["renderer_launch"]["launched_qml_sha256"]), 64)

            diagnostics = report["renderer_diagnostics"]
            self.assertEqual(diagnostics["tail_limit_bytes_per_stream"], limit)
            self.assertEqual([item["stage"] for item in diagnostics["logs"]], ["initial"])
            stdout = diagnostics["logs"][0]["stdout"]
            self.assertEqual(stdout["status"], "captured")
            self.assertEqual(stdout["total_bytes"], limit + 4)
            self.assertEqual(stdout["captured_bytes"], limit)
            self.assertTrue(stdout["truncated"])
            self.assertTrue(stdout["tail_utf8"].endswith("TAIL"))
            stderr = diagnostics["logs"][0]["stderr"]
            self.assertEqual(stderr["status"], "captured")
            self.assertEqual(stderr["total_bytes"], limit + 1)
            self.assertEqual(stderr["captured_bytes"], limit)
            self.assertTrue(stderr["truncated"])
            self.assertTrue(stderr["tail_utf8"].endswith("\ufffd!"))

            # Headless software env and session diagnostics must also be captured on exit 255.
            renderer_env = diagnostics["renderer_env"]
            for key, expected in ACCEPTANCE.HEADLESS_SOFTWARE_ENV_DEFAULTS.items():
                self.assertEqual(renderer_env[key], expected)
            self.assertEqual(renderer_env["QS_DISABLE_FILE_WATCHER"], "1")
            session = diagnostics["session"]
            for field in (
                "hyprland_log",
                "env",
                "qs_version",
                "runtime_dir_listing",
                "systemctl_user_status",
            ):
                self.assertIn(field, session)
            self.assertEqual(session["runtime_dir_listing"]["mode"], "0o700")

    def test_diagnostics_are_also_captured_on_passing_live_run(self) -> None:
        with tempfile.TemporaryDirectory(prefix="desktop pass diagnostics ") as raw:
            root = pathlib.Path(raw)
            runtime_dir = root / "runtime"
            runtime_dir.mkdir(mode=0o700)
            runtime_dir = runtime_dir.resolve()
            hypr_dir = runtime_dir / "hypr" / "offline-pass"
            hypr_dir.mkdir(parents=True)
            (hypr_dir / "hyprland.log").write_text("hyprland started\n", encoding="utf-8")
            binary = root / "execute"
            binary.write_bytes(b"offline fixture")
            binary.chmod(0o700)

            def start_renderer(_qs: str, _config: pathlib.Path, log_path: pathlib.Path, _environment: dict[str, str]):
                stdout = log_path.with_suffix(".stdout.log").open("wb")
                stderr = log_path.with_suffix(".stderr.log").open("wb")
                stdout.write(b"qs ok\n")
                stderr.write(b"qt.qpa.wayland: connected\n")
                stdout.flush()
                stderr.flush()
                process = SimpleNamespace(pid=4321, poll=lambda: 0, returncode=0)
                return process, stdout, stderr

            class FakeClient:
                def __init__(self, _qs: str, process: object, _session_id: str) -> None:
                    self.process = process
                    self.version = 1
                    self.generation = 1
                    self.revision = 0

                def negotiate(self) -> None:
                    pass

                def mutation(self, _body: dict[str, object]) -> tuple[dict[str, object], int]:
                    self.revision += 1
                    return {"body": {"kind": "applied"}}, self.revision

                def frame(self, body: dict[str, object], *, revision: int | None = None) -> dict[str, object]:
                    return {"body": body, "revision": self.revision if revision is None else revision}

                def call(self, _request: dict[str, object], *, allow_error: bool = False) -> dict[str, object]:
                    del allow_error
                    return {"body": {"kind": "error", "code": "stale_session"}}

            tools = {name: f"/usr/bin/{name}" for name in ("qs", "hyprctl", "busctl", "loginctl")}
            environment = {
                "XDG_SESSION_TYPE": "wayland",
                "WAYLAND_DISPLAY": "wayland-1",
                "HYPRLAND_INSTANCE_SIGNATURE": "offline-pass",
                "DBUS_SESSION_BUS_ADDRESS": "unix:path=/tmp/dbus-offline-pass",
                "XDG_SESSION_ID": "43",
                "EXECUTE_OMARCHY_SESSION_ID": "disposable-offline-pass",
                "SYNTHETIC_API_TOKEN": "super-secret-value",
            }
            report = ACCEPTANCE.base_report(binary)
            with (
                mock.patch.dict(ACCEPTANCE.os.environ, environment),
                mock.patch.object(ACCEPTANCE, "read_os_release", return_value={"ID": "arch"}),
                mock.patch.object(ACCEPTANCE, "check_runtime_dir", return_value=(runtime_dir, None)),
                mock.patch.object(ACCEPTANCE, "inspect_live_session", return_value=({"session": {"status": "pass"}}, [])),
                mock.patch.object(ACCEPTANCE, "command_version", return_value={"available": True, "returncode": 0, "stdout": "Hyprland 0.56.2", "stderr": ""}),
                mock.patch.object(ACCEPTANCE.shutil, "which", side_effect=lambda name: tools.get(name)),
                mock.patch.object(ACCEPTANCE, "start_quickshell", side_effect=start_renderer),
                mock.patch.object(ACCEPTANCE, "RendererClient", FakeClient),
            ):
                ACCEPTANCE.invoke_live(binary, report)

            self.assertEqual(report["status"], "completed_with_pending_gates")
            diagnostics = report["renderer_diagnostics"]
            self.assertEqual([item["stage"] for item in diagnostics["logs"]], ["initial", "restart"])
            self.assertEqual(diagnostics["renderer_env"]["SYNTHETIC_API_TOKEN"], "<redacted>")
            self.assertEqual(diagnostics["session"]["env"]["SYNTHETIC_API_TOKEN"], "<redacted>")
            self.assertEqual(diagnostics["session"]["hyprland_log"]["status"], "captured")
            self.assertIn("hyprland started", diagnostics["session"]["hyprland_log"]["tail_utf8"])
            self.assertEqual(report["cleanup"]["temporary_directory"]["status"], "removed")

    def test_hyprland_log_rejects_path_traversal_signature(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            runtime_dir = pathlib.Path(raw)
            result = ACCEPTANCE.capture_hyprland_log(runtime_dir, "../escape")
            self.assertEqual(result["status"], "unavailable")

    def test_collect_session_diagnostics_handles_commands_and_missing_tools(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            runtime_dir = pathlib.Path(raw)
            runtime_dir.chmod(0o700)
            hypr_dir = runtime_dir / "hypr" / "sig-1"
            hypr_dir.mkdir(parents=True)
            (hypr_dir / "hyprland.log").write_text("log line\n", encoding="utf-8")

            calls: list[list[str]] = []

            def fake_runner(command: list[str], **_kwargs: object) -> SimpleNamespace:
                calls.append(command)
                if command[0] == "/usr/bin/qs":
                    return SimpleNamespace(returncode=0, stdout=b"quickshell 0.2.0\n", stderr=b"")
                if command[0] == "ls":
                    return SimpleNamespace(returncode=0, stdout=b"drwx------ 2 u u 40 .\n", stderr=b"")
                return SimpleNamespace(returncode=3, stdout=b"degraded\n", stderr=b"")

            env = {
                "HYPRLAND_INSTANCE_SIGNATURE": "sig-1",
                "QT_QPA_PLATFORM": "wayland",
                "DEMO_SECRET": "do-not-leak",
            }
            with mock.patch.object(ACCEPTANCE.shutil, "which", return_value="/usr/bin/systemctl"):
                diagnostics = ACCEPTANCE.collect_session_diagnostics(
                    runtime_dir,
                    "/usr/bin/qs",
                    env,
                    command_runner=fake_runner,
                )

            self.assertEqual(diagnostics["hyprland_log"]["status"], "captured")
            self.assertEqual(diagnostics["env"]["QT_QPA_PLATFORM"], "wayland")
            self.assertEqual(diagnostics["env"]["DEMO_SECRET"], "<redacted>")
            self.assertEqual(diagnostics["qs_version"]["stdout"].strip(), "quickshell 0.2.0")
            self.assertEqual(diagnostics["runtime_dir_listing"]["mode"], "0o700")
            self.assertEqual(diagnostics["systemctl_user_status"]["returncode"], 3)
            self.assertEqual(len(calls), 3)

            with mock.patch.object(ACCEPTANCE.shutil, "which", return_value=None):
                missing = ACCEPTANCE.collect_session_diagnostics(runtime_dir, None, env, command_runner=fake_runner)
            self.assertEqual(missing["qs_version"]["status"], "unavailable")
            self.assertEqual(missing["systemctl_user_status"]["status"], "unavailable")

    def test_missing_and_unreadable_logs_have_structured_errors(self) -> None:
        with tempfile.TemporaryDirectory(prefix="desktop renderer log errors ") as raw:
            missing = ACCEPTANCE.capture_renderer_log_tail(pathlib.Path(raw) / "missing.stderr.log")
            self.assertEqual(missing["status"], "missing")
            self.assertEqual(missing["error"]["type"], "FileNotFoundError")
            with mock.patch.object(ACCEPTANCE.Path, "open", side_effect=PermissionError("denied")):
                unreadable = ACCEPTANCE.capture_renderer_log_tail(pathlib.Path(raw) / "locked.stderr.log")
            self.assertEqual(unreadable["status"], "read_error")
            self.assertEqual(unreadable["error"]["type"], "PermissionError")


class HeadlessWaylandEnvironmentTests(unittest.TestCase):
    def test_build_quickshell_env_sets_software_defaults_and_preserves_overrides(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            temp_path = pathlib.Path(raw)
            env = ACCEPTANCE.build_quickshell_env(
                {
                    "PATH": "/usr/bin",
                    "QSG_RHI_BACKEND": "vulkan",
                    "QT_LOGGING_RULES": "",
                },
                temp_path,
            )
            self.assertEqual(env["WLR_BACKENDS"], "headless")
            self.assertEqual(env["AQ_BACKEND"], "headless")
            self.assertEqual(env["WLR_RENDERER"], "pixman")
            self.assertEqual(env["LIBGL_ALWAYS_SOFTWARE"], "1")
            self.assertEqual(env["QT_QPA_PLATFORM"], "wayland")
            self.assertEqual(env["QT_QUICK_BACKEND"], "software")
            self.assertEqual(env["QSG_RHI_BACKEND"], "vulkan")
            self.assertEqual(env["QSG_INFO"], "1")
            self.assertEqual(
                env["QT_LOGGING_RULES"],
                "quickshell.*=true;qt.qpa.*=true;qt.qml.*=true",
            )
            self.assertEqual(env["QS_DISABLE_FILE_WATCHER"], "1")
            self.assertEqual(env["XDG_CONFIG_HOME"], str(temp_path / "config"))
            self.assertEqual(env["XDG_CACHE_HOME"], str(temp_path / "cache"))
            self.assertEqual(env["XDG_STATE_HOME"], str(temp_path / "state"))
            self.assertEqual(env["XDG_DATA_HOME"], str(temp_path / "data"))

    def test_check_runtime_dir_enforces_exact_0700_mode(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            runtime_dir = pathlib.Path(raw) / "runtime"
            runtime_dir.mkdir(mode=0o700)
            with mock.patch.dict(ACCEPTANCE.os.environ, {"XDG_RUNTIME_DIR": str(runtime_dir)}):
                resolved, error = ACCEPTANCE.check_runtime_dir()
                self.assertEqual(resolved, runtime_dir.resolve())
                self.assertIsNone(error)

            for bad_mode in (0o755, 0o750, 0o500):
                runtime_dir.chmod(bad_mode)
                try:
                    with mock.patch.dict(ACCEPTANCE.os.environ, {"XDG_RUNTIME_DIR": str(runtime_dir)}):
                        resolved, error = ACCEPTANCE.check_runtime_dir()
                        self.assertIsNone(resolved)
                        self.assertIsNotNone(error)
                        self.assertIn("0700", error or "")
                finally:
                    runtime_dir.chmod(0o700)

            link = pathlib.Path(raw) / "runtime-link"
            link.symlink_to(runtime_dir)
            with mock.patch.dict(ACCEPTANCE.os.environ, {"XDG_RUNTIME_DIR": str(link)}):
                resolved, error = ACCEPTANCE.check_runtime_dir()
                self.assertIsNone(resolved)
                self.assertIn("symlink", error or "")

    def test_wait_for_wayland_display_polls_until_socket_appears(self) -> None:
        with tempfile.TemporaryDirectory(prefix="wl-") as raw:
            runtime_dir = pathlib.Path(raw).resolve()
            socket_path = runtime_dir / "wayland-1"
            clock = [0.0]
            sleeps: list[float] = []
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                def fake_sleep(duration: float) -> None:
                    sleeps.append(duration)
                    clock[0] += duration
                    if len(sleeps) == 2:
                        sock.bind(str(socket_path))

                evidence, error = ACCEPTANCE.wait_for_wayland_display(
                    runtime_dir,
                    "wayland-1",
                    timeout=5.0,
                    poll_interval=0.25,
                    sleep_fn=fake_sleep,
                    monotonic_fn=lambda: clock[0],
                )
            finally:
                sock.close()

            self.assertIsNone(error)
            self.assertEqual(evidence["status"], "pass")
            self.assertEqual(evidence["attempts"], 3)
            self.assertEqual(len(sleeps), 2)
            self.assertEqual(len(evidence["sha256"]), 64)

    def test_wait_for_wayland_display_timeout_and_non_socket_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="wl-") as raw:
            runtime_dir = pathlib.Path(raw).resolve()
            clock = [0.0]

            def advance(duration: float) -> None:
                clock[0] += max(duration, 0.1)

            evidence, error = ACCEPTANCE.wait_for_wayland_display(
                runtime_dir,
                "wayland-missing",
                timeout=0.3,
                poll_interval=0.1,
                sleep_fn=advance,
                monotonic_fn=lambda: clock[0],
            )
            self.assertEqual(evidence["status"], "blocked")
            self.assertIsNotNone(error)
            self.assertIn("waiting", error or "")

            regular = runtime_dir / "wayland-file"
            regular.write_text("not a socket", encoding="utf-8")
            bad_evidence, bad_error = ACCEPTANCE.wait_for_wayland_display(
                runtime_dir,
                "wayland-file",
                timeout=5.0,
                sleep_fn=lambda _d: self.fail("should not retry on non-socket"),
            )
            self.assertEqual(bad_evidence["status"], "blocked")
            self.assertEqual(bad_evidence["attempts"], 1)
            self.assertIn("user-owned socket", bad_error or "")

            empty_evidence, empty_error = ACCEPTANCE.wait_for_wayland_display(runtime_dir, "")
            self.assertEqual(empty_evidence["status"], "blocked")
            self.assertIn("unset", empty_error or "")


class DesktopLiveWorkflowIntegrityTests(unittest.TestCase):
    WORKFLOW_PATH = ROOT / ".github" / "workflows" / "desktop-live-acceptance.yml"

    def _load_workflow(self) -> dict[str, object]:
        ruby = (
            "require 'yaml'; require 'json'; "
            "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true))"
        )
        completed = subprocess.run(
            ["ruby", "-e", ruby, str(self.WORKFLOW_PATH)],
            check=False,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        data = json.loads(completed.stdout)
        self.assertIsInstance(data, dict)
        return data

    def test_workflow_parses_keeps_sha_pins_and_configures_headless_diagnostics(self) -> None:
        workflow = self._load_workflow()
        raw_text = self.WORKFLOW_PATH.read_text(encoding="utf-8")
        self.assertIn("arch_image_sha256:", raw_text)
        self.assertIn("ARCH_IMAGE_SHA256: ${{ inputs.arch_image_sha256 }}", raw_text)

        job = workflow["jobs"]["arch-hyprland-quickshell"]
        job_env = job["env"]
        for key, expected in ACCEPTANCE.HEADLESS_SOFTWARE_ENV_DEFAULTS.items():
            self.assertEqual(job_env.get(key), expected, f"missing or mismatched env {key}")

        steps = job["steps"]
        uses_refs = [step["uses"] for step in steps if "uses" in step]
        self.assertTrue(uses_refs)
        for ref in uses_refs:
            self.assertRegex(
                ref,
                r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}$",
                f"GitHub Action must stay pinned to a 40-char SHA: {ref}",
            )

        diag_step = next(step for step in steps if step.get("name") == "Capture diagnostic artifacts")
        self.assertEqual(diag_step.get("if"), "always()")
        diag_run = diag_step["run"]
        for snippet in (
            "env | sort",
            "qs --version",
            "ls -la \"$XDG_RUNTIME_DIR\"",
            "systemctl --user status",
            "hyprland.log",
            "quickshell-diagnostics.json",
        ):
            self.assertIn(snippet, diag_run)

        upload_step = next(
            step for step in steps if "actions/upload-artifact@" in step.get("uses", "")
        )
        self.assertEqual(upload_step.get("if"), "always()")

        for step in steps:
            if "run" in step:
                check = subprocess.run(
                    ["bash", "-n"],
                    input=step["run"],
                    text=True,
                    capture_output=True,
                    check=False,
                    timeout=5,
                )
                self.assertEqual(
                    check.returncode,
                    0,
                    f"shell syntax error in step {step.get('name')!r}: {check.stderr}",
                )


class DesktopAcceptanceHarnessTests(unittest.TestCase):
    def run_harness(self, *arguments: str) -> tuple[subprocess.CompletedProcess[str], dict[str, object]]:
        environment = os.environ.copy()
        environment.pop("EXECUTE_OMARCHY_DISPOSABLE", None)
        environment.pop("EXECUTE_OMARCHY_SESSION_ID", None)
        completed = subprocess.run(
            [sys.executable, str(HARNESS), *arguments],
            cwd=ROOT,
            env=environment,
            check=False,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=5,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        return completed, json.loads(completed.stdout)

    def test_default_is_pending_and_does_not_probe_a_desktop(self) -> None:
        _, report = self.run_harness()
        self.assertEqual(report["native_desktop_certification"], "PENDING")
        self.assertEqual(report["status"], "pending")
        self.assertNotIn("target", report)
        self.assertIn("A11", report["findings"])
        self.assertIn("O07", report["findings"])
        source_files = report["source"]["files"]
        self.assertTrue(source_files)
        self.assertTrue(all(value is not None and len(value) == 64 for value in source_files.values()))

    def test_cli_opt_in_without_disposable_marker_stays_pending(self) -> None:
        _, report = self.run_harness("--run-in-disposable-omarchy")
        self.assertEqual(report["native_desktop_certification"], "PENDING")
        self.assertEqual(report["checks"]["quickshell_wayland_smoke"]["status"], "pending")

    def test_evidence_contains_the_final_machine_report_and_is_exclusive(self) -> None:
        with tempfile.TemporaryDirectory(prefix="desktop acceptance report ") as directory:
            evidence = pathlib.Path(directory) / "evidence.json"
            completed, report = self.run_harness("--evidence", str(evidence))
            saved = json.loads(evidence.read_text(encoding="utf-8"))
            self.assertEqual(saved, report)
            self.assertEqual(report["evidence_write"]["status"], "written")
            self.assertEqual(evidence.stat().st_mode & 0o777, 0o600)
            before = evidence.read_bytes()
            _, second = self.run_harness("--evidence", str(evidence))
            self.assertEqual(second["evidence_write"]["status"], "failed")
            self.assertEqual(evidence.read_bytes(), before)
            self.assertEqual(json.loads(completed.stdout), report)


if __name__ == "__main__":
    unittest.main()
