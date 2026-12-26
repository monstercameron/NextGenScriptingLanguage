"""Tests for tools/omarchy_upstream_map.py and tools/omarchy_upstream_tests.py.

Run with: python3 -m unittest -v tools/test_omarchy_upstream_map.py
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import omarchy_upstream_map as mapper  # noqa: E402
import omarchy_upstream_tests as harness  # noqa: E402


FIXTURE_A = """#!/bin/bash
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
bash "$ROOT/bin/omarchy-a" --check
bash "$ROOT/bin/omarchy-a" --other
bash "$ROOT/bin/omarchy-b"
"""

FIXTURE_B = """#!/bin/bash
bash $ROOT/bin/omarchy-a
bash "${ROOT}/bin/omarchy-c" arg
source "$ROOT/bin/omarchy-lib"
. "$ROOT/bin/omarchy-lib-two"
"""


def _snapshot_tree(root: Path) -> dict[str, tuple[str, int]]:
    """Capture relative POSIX paths -> (content_sha256_or_kind, mode)."""
    snap: dict[str, tuple[str, int]] = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        st = path.lstat()
        mode = stat.S_IMODE(st.st_mode)
        if path.is_symlink():
            snap[rel] = ("symlink:" + os.readlink(path), mode)
        elif path.is_dir():
            snap[rel] = ("dir", mode)
        else:
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            snap[rel] = (f"file:{digest}", mode)
    return snap


def _write_executable(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    os.chmod(path, 0o755)


class CallScanTests(unittest.TestCase):
    def test_quoted_calls_are_counted_per_command(self):
        calls, sourced = mapper.scan_text(FIXTURE_A)
        self.assertEqual(calls["omarchy-a"], 2)
        self.assertEqual(calls["omarchy-b"], 1)
        self.assertEqual(sourced, set())

    def test_unquoted_and_braced_root_forms_are_recognised(self):
        calls, _ = mapper.scan_text(FIXTURE_B)
        self.assertEqual(calls["omarchy-a"], 1)
        self.assertEqual(calls["omarchy-c"], 1)

    def test_sourced_bin_files_are_reported_not_counted_as_calls(self):
        calls, sourced = mapper.scan_text(FIXTURE_B)
        self.assertEqual(sourced, {"omarchy-lib", "omarchy-lib-two"})
        self.assertNotIn("omarchy-lib", calls)


class MapUpstreamTests(unittest.TestCase):
    def test_fixture_tree_maps_commands_to_files_and_counts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "test" / "shell.d"
            (root / "apps").mkdir(parents=True)
            (root / "omarchy-a-test.sh").write_text(FIXTURE_A, encoding="utf-8")
            (root / "apps" / "mixed-test.sh").write_text(FIXTURE_B, encoding="utf-8")

            result = mapper.map_upstream(root)

        self.assertEqual(result["files_scanned"], 2)
        self.assertEqual(
            result["commands"]["omarchy-a"],
            {
                "total_calls": 3,
                "files": {"apps/mixed-test.sh": 1, "omarchy-a-test.sh": 2},
            },
        )
        self.assertEqual(
            result["commands"]["omarchy-b"],
            {"total_calls": 1, "files": {"omarchy-a-test.sh": 1}},
        )
        self.assertEqual(result["commands"]["omarchy-c"]["total_calls"], 1)
        self.assertEqual(
            result["sourced"],
            {
                "omarchy-lib": ["apps/mixed-test.sh"],
                "omarchy-lib-two": ["apps/mixed-test.sh"],
            },
        )

    def test_text_rendering_lists_each_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "omarchy-a-test.sh").write_text(FIXTURE_A, encoding="utf-8")
            text = mapper.render_text(mapper.map_upstream(root))
        self.assertIn("omarchy-a  (2 calls in 1 files)", text)
        self.assertIn("omarchy-a-test.sh  x2", text)
        self.assertIn("omarchy-b  (1 calls in 1 files)", text)


class PortDiscoveryTests(unittest.TestCase):
    def test_all_repo_rewrites_and_helpers_are_discovered(self):
        rewrites = mapper.discover_rewrite_ports()
        helpers = mapper.discover_helper_ports()

        self.assertEqual(
            {entry["command"] for entry in rewrites},
            set(mapper.REWRITE_COMMANDS.values()),
        )
        self.assertEqual(len(rewrites), 10)
        self.assertEqual(
            {entry["command"] for entry in helpers},
            set(mapper.HELPER_COMMANDS.values()),
        )
        self.assertEqual(len(helpers), 12)
        self.assertTrue(all(entry["zero_bash"] for entry in helpers))

    def test_header_extraction_strips_trailing_punctuation(self):
        with tempfile.TemporaryDirectory() as tmp:
            prog = Path(tmp) / "custom-port.program"
            prog.write_text(
                "# Omarchy c668141, bin/omarchy-theme-set-browser.\nuse value \"ok\"\n",
                encoding="utf-8",
            )
            self.assertEqual(mapper.extract_port_command(prog), "omarchy-theme-set-browser")

    def test_discover_ports_resolves_overlaps_and_retains_candidates(self):
        prefer_rewrites = mapper.discover_ports(prefer="rewrites")
        prefer_helpers = mapper.discover_ports(prefer="helpers")

        self.assertEqual(len(prefer_rewrites), 20)
        self.assertEqual(len(prefer_helpers), 20)

        for overlap in ("omarchy-power-present", "omarchy-default-browser"):
            self.assertEqual(prefer_rewrites[overlap]["kind"], "rewrite")
            self.assertEqual(prefer_helpers[overlap]["kind"], "helper")
            self.assertEqual(len(prefer_rewrites[overlap]["candidates"]), 2)

        self.assertEqual(prefer_rewrites["omarchy-cmd-present"]["aliases"], ["omarchy-cmd-missing"])
        self.assertEqual(prefer_rewrites["omarchy-toggle"]["aliases"], ["omarchy-toggle-enabled"])

    def test_attach_ports_and_cli_with_ports(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "shell.d"
            root.mkdir()
            (root / "sample.sh").write_text(
                '#!/bin/bash\n'
                'bash "$ROOT/bin/omarchy-cmd-present" ls\n'
                'bash "$ROOT/bin/omarchy-cmd-missing" nope\n'
                'source "$ROOT/bin/omarchy-state"\n',
                encoding="utf-8",
            )
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = mapper.main([str(root), "--with-ports", "--json"])
            self.assertEqual(rc, 0)
            data = json.loads(buf.getvalue())

        self.assertEqual(data["ports"]["omarchy-cmd-present"]["total_calls"], 1)
        self.assertTrue(data["ports"]["omarchy-cmd-present"]["stub_compatible"])
        self.assertFalse(data["ports"]["omarchy-state"]["stub_compatible"])
        self.assertEqual(data["ports"]["omarchy-state"]["sourced_in"], ["sample.sh"])
        self.assertIn("omarchy-notification-time", data["untested_ports"])
        self.assertEqual(data["aliases"]["omarchy-cmd-missing"]["alias_of"], "omarchy-cmd-present")
        self.assertEqual(data["aliases"]["omarchy-cmd-missing"]["total_calls"], 1)


class UpstreamShimHarnessTests(unittest.TestCase):
    def test_render_shim_quotes_safely_and_supports_manifest_dir(self):
        shim = harness.render_shim(
            Path("/tmp/exec dir/it's execute"),
            Path("/tmp/port dir/cmd.program"),
        )
        self.assertIn('exec "$EXECUTE_BIN" run "$PORT_PROGRAM" -- "$@"', shim)
        self.assertIn("EXECUTE_BIN='/tmp/exec dir/it'\\''s execute'", shim)
        self.assertIn("PORT_PROGRAM='/tmp/port dir/cmd.program'", shim)

        shim_with_manifests = harness.render_shim(
            Path("/usr/bin/execute"),
            Path("/opt/ports/cmd.program"),
            manifest_dir=Path("/opt/manifests"),
        )
        self.assertIn(
            'exec "$EXECUTE_BIN" run "$PORT_PROGRAM" --manifest-dir "$MANIFEST_DIR" -- "$@"',
            shim_with_manifests,
        )

    def test_overlay_rejects_unsafe_command_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_exec = root / "execute"
            _write_executable(fake_exec, "#!/bin/sh\nexit 0\n")
            fake_prog = root / "p.program"
            fake_prog.write_text("# port\n", encoding="utf-8")
            ports = {
                "../escape": {
                    "command": "../escape",
                    "kind": "rewrite",
                    "name": "escape",
                    "program": "p.program",
                    "program_path": str(fake_prog),
                    "aliases": [],
                }
            }
            with self.assertRaises(ValueError):
                harness.overlay_shims(root / "shimmed", ports, fake_exec, overlay_missing=True)

    def _build_synthetic_workspace(self, base: Path) -> tuple[Path, Path, Path, Path]:
        upstream = base / "upstream"
        rewrites = base / "rewrites"
        helpers = base / "helpers"
        fake_execute = base / "bin" / "fake-execute"

        (upstream / "bin").mkdir(parents=True)
        (upstream / "test" / "shell.d").mkdir(parents=True)
        rewrites.mkdir(parents=True)
        helpers.mkdir(parents=True)

        # Fake `execute` runner: dispatches `run <program> -- <args...>` using the port name.
        _write_executable(
            fake_execute,
            """#!/usr/bin/env bash
set -euo pipefail
subcmd="$1"
shift
program="$1"
shift
if [[ "$subcmd" != "run" ]]; then
  echo "unexpected subcommand: $subcmd" >&2
  exit 99
fi
if [[ "$1" == "--" ]]; then
  shift
fi
name="$(basename "$program")"
case "$name" in
  01-pass.program)
    # Echo arguments with delimiter to prove exact argv forwarding through shim.
    printf 'PASS'
    for arg in "$@"; do
      printf '|<%s>' "$arg"
    done
    printf '\\n'
    exit 0
    ;;
  02-improved.program)
    echo "IMPROVED"
    exit 0
    ;;
  03-partial.program)
    if [[ "${1:-}" == "ok" ]]; then
      echo "OK"
      exit 0
    fi
    exit 1
    ;;
  04-fail.program)
    exit 1
    ;;
  05-base-fail.program)
    exit 1
    ;;
  *)
    exit 2
    ;;
esac
""",
        )

        # Upstream bin/ commands.
        _write_executable(
            upstream / "bin" / "omarchy-pass",
            """#!/usr/bin/env bash
printf 'PASS'
for arg in "$@"; do
  printf '|<%s>' "$arg"
done
printf '\\n'
""",
        )
        _write_executable(upstream / "bin" / "omarchy-improved", "#!/usr/bin/env bash\necho OLD\nexit 1\n")
        _write_executable(upstream / "bin" / "omarchy-partial", "#!/usr/bin/env bash\necho OK\nexit 0\n")
        _write_executable(upstream / "bin" / "omarchy-fail", "#!/usr/bin/env bash\necho OK\nexit 0\n")
        _write_executable(upstream / "bin" / "omarchy-base-fail", "#!/usr/bin/env bash\nexit 1\n")
        _write_executable(upstream / "bin" / "omarchy-sourced", "SOURCED_VALUE=from_upstream\n")

        # Rewrite ports (including one untested).
        (rewrites / "01-pass.program").write_text("# Upstream: bin/omarchy-pass\n", encoding="utf-8")
        (rewrites / "02-improved.program").write_text("# Upstream: bin/omarchy-improved\n", encoding="utf-8")
        (rewrites / "03-partial.program").write_text("# Upstream: bin/omarchy-partial\n", encoding="utf-8")
        (rewrites / "04-fail.program").write_text("# Upstream: bin/omarchy-fail\n", encoding="utf-8")
        (rewrites / "05-base-fail.program").write_text("# Upstream: bin/omarchy-base-fail\n", encoding="utf-8")
        (rewrites / "06-untested.program").write_text("# Upstream: bin/omarchy-untested\n", encoding="utf-8")

        # Helper port that is sourced by an upstream test.
        sourced_dir = helpers / "sourced"
        sourced_dir.mkdir()
        (sourced_dir / "helper.program").write_text("# helper\n", encoding="utf-8")
        (sourced_dir / "cases.json").write_text(
            json.dumps(
                {
                    "version": 1,
                    "helper": "sourced",
                    "omarchy_command": "omarchy-sourced",
                    "aliases": ["omarchy-sourced-alias"],
                    "applets": ["state.flag_is_set"],
                    "zero_bash": True,
                    "cases": [],
                }
            ),
            encoding="utf-8",
        )

        # Upstream shell tests.
        _write_executable(
            upstream / "test" / "shell.d" / "pass-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
out="$(bash "$ROOT/bin/omarchy-pass" "hello world" "--flag" "")"
test "$out" = "PASS|<hello world>|<--flag>|<>"
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "improved-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
bash "$ROOT/bin/omarchy-improved"
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "partial-ok-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
bash "$ROOT/bin/omarchy-partial" ok
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "partial-bad-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
bash "$ROOT/bin/omarchy-partial" bad
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "fail-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
bash "$ROOT/bin/omarchy-fail"
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "base-fail-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
bash "$ROOT/bin/omarchy-base-fail"
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "sourced-test.sh",
            """#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
source "$ROOT/bin/omarchy-sourced"
test "$SOURCED_VALUE" = "from_upstream"
""",
        )
        _write_executable(
            upstream / "test" / "shell.d" / "compositor-skip-test.sh",
            """#!/usr/bin/env bash
exit 42
""",
        )

        return upstream, rewrites, helpers, fake_execute

    def test_synthetic_baseline_vs_shimmed_certification_and_immutability(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            upstream, rewrites, helpers, fake_execute = self._build_synthetic_workspace(base)
            before = _snapshot_tree(upstream)

            report_a = harness.run_upstream_tests(
                upstream,
                fake_execute,
                rewrites_dir=rewrites,
                helpers_dir=helpers,
                exclude_globs=["*compositor*"],
            )
            report_b = harness.run_upstream_tests(
                upstream,
                fake_execute,
                rewrites_dir=rewrites,
                helpers_dir=helpers,
                exclude_globs=["*compositor*"],
            )
            after = _snapshot_tree(upstream)

        # Upstream checkout must never be modified in place.
        self.assertEqual(before, after)

        # Reports must be byte-for-byte deterministic.
        self.assertEqual(harness.render_json(report_a), harness.render_json(report_b))
        self.assertEqual(harness.render_markdown(report_a), harness.render_markdown(report_b))

        summary = report_a["summary"]
        self.assertEqual(summary["tests_total"], 7)
        self.assertEqual(summary["baseline_passed"], 5)
        self.assertEqual(summary["baseline_failed"], 2)
        self.assertEqual(summary["shimmed_passed"], 3)
        self.assertEqual(summary["shimmed_failed"], 3)
        self.assertEqual(summary["regressions"], 2)
        self.assertEqual(summary["improved"], 1)
        self.assertEqual(summary["baseline_failures"], 1)
        self.assertEqual(summary["incompatible_sourced"], 1)

        # Sourced command was NOT overlaid with an exec shim.
        self.assertNotIn("omarchy-sourced", report_a["overlay"]["overlaid"])
        self.assertEqual(report_a["overlay"]["skipped_sourced"], ["omarchy-sourced"])
        self.assertEqual(report_a["overlay"]["skipped_missing_in_upstream"], ["omarchy-untested"])

        ports = report_a["ports"]
        self.assertEqual(ports["omarchy-pass"]["status"], "certified")
        self.assertEqual(ports["omarchy-improved"]["status"], "certified")
        self.assertEqual(ports["omarchy-improved"]["tests_improved"], 1)
        self.assertEqual(ports["omarchy-partial"]["status"], "partial")
        self.assertEqual(ports["omarchy-partial"]["tests_passed"], 1)
        self.assertEqual(ports["omarchy-partial"]["tests_regressed"], 1)
        self.assertEqual(ports["omarchy-fail"]["status"], "failing")
        self.assertEqual(ports["omarchy-fail"]["tests_regressed"], 1)
        self.assertEqual(ports["omarchy-base-fail"]["status"], "failing")
        self.assertEqual(ports["omarchy-base-fail"]["tests_baseline_failed"], 1)
        self.assertEqual(ports["omarchy-sourced"]["status"], "failing")
        self.assertEqual(ports["omarchy-sourced"]["tests_incompatible_sourced"], 1)
        self.assertEqual(ports["omarchy-untested"]["status"], "no_upstream_test")

        self.assertEqual(
            report_a["regressions"],
            ["test/shell.d/fail-test.sh", "test/shell.d/partial-bad-test.sh"],
        )
        self.assertIn("omarchy-sourced-alias", report_a["aliases"])

        md = harness.render_markdown(report_a)
        self.assertIn("# Omarchy Upstream Test Certification Report", md)
        self.assertIn("`omarchy-pass`", md)
        self.assertIn("`certified`", md)
        self.assertIn("## Incompatible Sourced Tests", md)

    def test_cli_writes_reports_and_returns_expected_exit_codes(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            upstream, rewrites, helpers, fake_execute = self._build_synthetic_workspace(base)
            json_out = base / "out" / "report.json"
            md_out = base / "out" / "report.md"

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc_reg = harness.main(
                    [
                        str(upstream),
                        "--execute-bin",
                        str(fake_execute),
                        "--rewrites-dir",
                        str(rewrites),
                        "--helpers-dir",
                        str(helpers),
                        "--exclude",
                        "*compositor*",
                        "--json-out",
                        str(json_out),
                        "--markdown-out",
                        str(md_out),
                        "--format",
                        "json",
                    ]
                )
            self.assertEqual(rc_reg, 1)
            self.assertEqual(json_out.read_text(encoding="utf-8"), buf.getvalue())
            self.assertIn("Port Certification", md_out.read_text(encoding="utf-8"))

            buf_ok = io.StringIO()
            with redirect_stdout(buf_ok):
                rc_ok = harness.main(
                    [
                        str(upstream),
                        "--execute-bin",
                        str(fake_execute),
                        "--rewrites-dir",
                        str(rewrites),
                        "--helpers-dir",
                        str(helpers),
                        "--only",
                        "omarchy-pass",
                        "--exclude",
                        "*compositor*",
                        "--exclude",
                        "*fail*",
                        "--exclude",
                        "*partial*",
                        "--exclude",
                        "*improved*",
                        "--exclude",
                        "*sourced*",
                    ]
                )
            self.assertEqual(rc_ok, 0)
            self.assertIn("| `omarchy-pass` | rewrite | `certified` |", buf_ok.getvalue())


if __name__ == "__main__":
    unittest.main()
