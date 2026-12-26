"""Tests for tools/omarchy_port_report.py. Run with: python -m unittest tools/test_omarchy_port_report.py"""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import omarchy_port_report as report  # noqa: E402


def features_of(source: str) -> set[str]:
    return {item["feature"] for item in report.analyze_source(source)["features"]}


class LexerFeatureTests(unittest.TestCase):
    def test_here_document_is_detected_with_its_body(self):
        source = "cat <<EOF\nline one $(not_run)\nEOF\necho done\n"
        result = report.analyze_source(source)
        self.assertIn("heredoc", {f["feature"] for f in result["features"]})
        # Heredocs map to raw blocks with use value, so they are partial, not blocked.
        self.assertEqual(result["verdict"], "partial")
        # `cat` is an external command; `echo` is a builtin and is not listed.
        self.assertIn("cat", result["external_commands"])
        self.assertNotIn("echo", result["external_commands"])

    def test_double_angle_inside_quotes_or_comments_is_not_a_here_document(self):
        self.assertNotIn("heredoc", features_of('echo "a << b"\n'))
        self.assertNotIn("heredoc", features_of("# cat <<EOF\necho ok\n"))

    def test_arrays_and_array_expansion(self):
        features = features_of('files=(a b c)\nfor f in "${files[@]}"; do echo "$f"; done\n')
        self.assertIn("array_assign", features)
        self.assertIn("array_expansion", features)
        self.assertIn("loop", features)

    def test_regex_match_in_double_bracket_condition(self):
        self.assertIn("regex_match", features_of('if [[ "$x" =~ ^a+$ ]]; then echo y; fi\n'))

    def test_read_getopts_local_and_process_substitution(self):
        source = (
            "f() {\n  local name=$1\n  while read -r line; do echo \"$line\"; done < <(printf 'x\\n')\n}\n"
            "while getopts 'ab:' opt; do echo \"$opt\"; done\n"
        )
        features = features_of(source)
        self.assertIn("function_definition", features)
        self.assertIn("local_variable", features)
        self.assertIn("read_builtin", features)
        self.assertIn("process_substitution", features)
        self.assertIn("getopts", features)

    def test_trap_and_eval_block_a_direct_port(self):
        result = report.analyze_source("trap 'rm -f x' EXIT\neval \"$cmd\"\n")
        self.assertEqual(result["verdict"], "blocked")
        self.assertIn("trap", result["feature_names"])
        self.assertIn("eval", result["feature_names"])

    def test_command_substitution_and_positional_arguments_inside_quotes(self):
        features = features_of('name="$(basename "$1")"\necho "$name"\n')
        self.assertIn("command_substitution", features)
        self.assertIn("positional_arguments", features)

    def test_arithmetic_condition_after_if(self):
        result = report.analyze_source("if (($# == 0)); then exit 1; fi\n")
        self.assertIn("arithmetic", result["feature_names"])
        self.assertNotIn("$#", result["external_commands"])

    def test_exec_names_the_following_command(self):
        result = report.analyze_source("exec setsid uwsm-app -- nautilus\n")
        names = result["external_commands"]
        self.assertIn("setsid", names)
        self.assertEqual(result["verdict"], "partial")

    def test_verdict_levels(self):
        self.assertEqual(report.analyze_source("echo hi\n")["verdict"], "portable")
        self.assertEqual(report.analyze_source("x=$((1 + 2))\n")["verdict"], "partial")
        self.assertEqual(report.analyze_source("cat <<EOF\nx\nEOF\n")["verdict"], "partial")


class FileAnalysisTests(unittest.TestCase):
    def test_crlf_input_is_normalized_and_reported(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "script")
            with open(path, "wb") as handle:
                handle.write(b"#!/bin/bash\r\nif (($# == 0)); then\r\n  exit 1\r\nfi\r\n")
            result = report.analyze_file(path, None, set())
            self.assertEqual(result["line_endings"], "crlf_normalized")
            self.assertEqual(result["verdict"], "partial")
            self.assertNotIn("$#", [c["name"] for c in result["external_commands"]])

    def test_cli_writes_json_and_summary_over_the_fixtures(self):
        with tempfile.TemporaryDirectory() as directory:
            out = os.path.join(directory, "report.json")
            code = report.main(["--json", out])
            self.assertEqual(code, 0)
            with open(out, encoding="utf-8") as handle:
                data = json.load(handle)
            self.assertEqual(data["coverage"]["inventory_commands"], 444)
            self.assertGreaterEqual(data["coverage"]["analyzed"], 1)
            self.assertIn("bin/omarchy-launch-nautilus", data["scripts"])
            self.assertEqual(data["scripts"]["bin/omarchy-launch-nautilus"]["verdict"], "partial")


class ExternalCommandTests(unittest.TestCase):
    def test_function_call_is_not_an_external_command(self):
        source = "usage() {\n  ls\n}\nusage\nfunction helper {\n  true\n}\nhelper\n"
        result = report.analyze_source(source)
        self.assertEqual(result["external_commands"], ["ls"])
        self.assertEqual(result["functions"], ["helper", "usage"])

    def test_all_shell_function_styles_and_forward_calls(self):
        source = (
            "# fake_commented() { rm x; }\n"
            'echo "fake_quoted() { curl x; }"\n'
            "echo 'also_quoted() { wget x; }'\n"
            "main \"$@\"\n"
            "function inline_fn { ls -la; }\n"
            "function paren_fn() { cat a; }\n"
            "function tight_fn(){ head -n1 b; }\n"
            "my-helper() { tail -n1 c; }\n"
            "log::info() { printf '%s\\n' \"$1\"; }\n"
            "main() {\n"
            "  inline_fn\n"
            "  paren_fn\n"
            "  tight_fn\n"
            "  my-helper\n"
            "  log::info ok\n"
            "}\n"
        )
        result = report.analyze_source(source)
        self.assertEqual(
            result["functions"],
            ["inline_fn", "log::info", "main", "my-helper", "paren_fn", "tight_fn"],
        )
        self.assertEqual(result["external_commands"], ["cat", "head", "ls", "tail"])
        self.assertNotIn("fake_commented", result["functions"])
        self.assertNotIn("fake_quoted", result["functions"])
        self.assertNotIn("also_quoted", result["functions"])

    def test_case_labels_are_not_external_commands(self):
        source = (
            'case "$1" in\n'
            "  start|on) systemctl start x ;;\n"
            "  --clear) rm -f y ;;\n"
            "  *) cat z ;;\n"
            "esac\n"
        )
        result = report.analyze_source(source)
        self.assertEqual(result["external_commands"], ["cat", "rm", "systemctl"])

    def test_case_fallthrough_terminators_and_extglob_patterns(self):
        source = (
            'case "$1" in\n'
            "  113) echo sunny ;&\n"
            "  116|119) echo cloudy ;;&\n"
            "  (toggle|off) ls ;;\n"
            "  @(a|b)) cat x ;;\n"
            "  !(c|d)|if|function|usage) rm -f y ;;\n"
            '  "") echo empty ;;\n'
            "  *) head z ;;\n"
            "esac\n"
        )
        result = report.analyze_source(source)
        self.assertEqual(result["external_commands"], ["cat", "head", "ls", "rm"])
        self.assertNotIn("background_job", result["feature_names"])
        self.assertNotIn("function_definition", result["feature_names"])
        self.assertEqual(result["functions"], [])

    def test_nested_case_and_case_inside_function(self):
        source = (
            "dispatch() {\n"
            '  case "$1" in\n'
            "    a)\n"
            '      case "$2" in\n'
            "        x) ls\n"
            "      esac\n"
            "      ;;\n"
            "    b) cat f ;;\n"
            "  esac\n"
            "}\n"
            "dispatch a x\n"
        )
        result = report.analyze_source(source)
        self.assertEqual(result["functions"], ["dispatch"])
        self.assertEqual(result["external_commands"], ["cat", "ls"])

    def test_quoted_heredocs_and_comments_are_not_scanned(self):
        source = (
            "# sudo eval fake_cmd $(evil)\n"
            "# fake_fn() { wget x; }\n"
            "cat <<'EOF'\n"
            "sudo rm -rf /\n"
            "$(not_executed)\n"
            "def main():\n"
            "fake_in_heredoc() { curl x; }\n"
            "eval dangerous\n"
            "EOF\n"
            'cat <<"END"\n'
            "trap 'rm x' EXIT\n"
            "$(also_ignored)\n"
            "END\n"
            "cat <<-'INDENT'\n"
            "\tpython3 -c 'import os'\n"
            "\tINDENT\n"
            "echo ok # rm -rf / && eval bad\n"
            "name=$(# comment inside cmdsub\n"
            "  basename \"$1\"\n"
            ")\n"
            "ls\n"
        )
        result = report.analyze_source(source)
        self.assertEqual(result["external_commands"], ["cat", "ls"])
        self.assertEqual(result["functions"], [])
        for feat in ("eval", "trap", "privileged_command", "function_definition"):
            self.assertNotIn(feat, result["feature_names"])
        self.assertIn("heredoc", result["feature_names"])

    def test_python_script_is_not_lexed_as_bash(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "helper")
            with open(path, "wb") as handle:
                handle.write(b"#!/usr/bin/python3\ndef main():\n    import json\n    print(json.dumps({}))\n")
            result = report.analyze_file(path, None, set())
            self.assertEqual(result["language"], "python")
            self.assertEqual(result["analysis"], "not_shell")
            self.assertEqual(result["verdict"], "out_of_scope")
            self.assertEqual(result["external_commands"], [])

    def test_non_shell_shebangs_and_elf_binaries_are_out_of_scope(self):
        cases = [
            (b"#!/usr/bin/env python3\ndef f(): pass\n", "not_shell", "python"),
            (b"#!/usr/bin/env -S python3 -u\nimport sys\n", "not_shell", "python"),
            (b"#!/usr/bin/env -i FOO=1 python3.12\nimport os\n", "not_shell", "python"),
            (b"#!/usr/bin/python3.11\nprint(1)\n", "not_shell", "python"),
            (b"#!/usr/bin/env ruby\nputs 'hi'\n", "not_shell", "ruby"),
            (b"#!/usr/bin/env node\nconsole.log('hi')\n", "not_shell", "node"),
            (b"#!/usr/bin/env perl\nprint 'hi';\n", "not_shell", "perl"),
            (b"#!/usr/bin/awk -f\n{ print $1 }\n", "not_shell", "awk"),
            (b"#!/usr/bin/env gawk\n{ print $1 }\n", "not_shell", "awk"),
            (b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00", "binary", "elf"),
        ]
        with tempfile.TemporaryDirectory() as directory:
            for idx, (content, expected_analysis, expected_lang) in enumerate(cases):
                path = os.path.join(directory, f"cmd_{idx}")
                with open(path, "wb") as handle:
                    handle.write(content)
                result = report.analyze_file(path, None, set())
                self.assertEqual(result["analysis"], expected_analysis, content)
                self.assertEqual(result["language"], expected_lang, content)
                self.assertEqual(result["verdict"], "out_of_scope", content)
                self.assertEqual(result["external_commands"], [], content)

    def test_env_s_bash_shebang_is_still_lexed_as_shell(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "script")
            with open(path, "wb") as handle:
                handle.write(b"#!/usr/bin/env -S bash -euo pipefail\nls\n")
            result = report.analyze_file(path, None, set())
            self.assertEqual(result["analysis"], "lexed")
            self.assertEqual(result["language"], "shell")
            self.assertEqual(result["verdict"], "portable")
            self.assertEqual(result["external_commands"], [{"name": "ls", "manifest": False, "call_lines": 1}])

    def test_aggregate_ranking_has_no_function_label_or_python_token(self):
        with tempfile.TemporaryDirectory() as directory:
            bin_dir = os.path.join(directory, "bin")
            os.mkdir(bin_dir)
            with open(os.path.join(bin_dir, "tool"), "wb") as handle:
                handle.write(b"usage() { ls; }\ncase \"$1\" in\n  fail) cat x ;;\n  *) usage ;;\nesac\n")
            with open(os.path.join(bin_dir, "helper"), "wb") as handle:
                handle.write(b"#!/usr/bin/python3\ndef main():\n    import json\n")
            with open(os.path.join(bin_dir, "rubytool"), "wb") as handle:
                handle.write(b"#!/usr/bin/env ruby\nputs 'hi'\n")
            with open(os.path.join(bin_dir, "native"), "wb") as handle:
                handle.write(b"\x7fELF\x02\x01\x01\x00binary")
            out = os.path.join(directory, "report.json")
            manifests = os.path.join(directory, "manifests")
            os.mkdir(manifests)
            self.assertEqual(report.main(["--fixtures", bin_dir, "--manifests", manifests, "--json", out]), 0)
            with open(out, encoding="utf-8") as handle:
                data = json.load(handle)
            names = [entry["name"] for entry in data["external_command_ranking"]]
            self.assertEqual(names, ["cat", "ls"])
            self.assertEqual(data["verdicts"]["out_of_scope"], 3)


class TopCommandTableTests(unittest.TestCase):
    def test_call_lines_count_distinct_source_lines_per_external_command(self):
        result = report.analyze_source("cat a\ncat b\ncat c\nusage() { cat d; }\nusage\n")
        self.assertEqual(result["external_commands"], ["cat"])
        self.assertEqual(result["external_call_lines"], {"cat": 4})
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "script")
            with open(path, "wb") as handle:
                handle.write(b"#!/bin/bash\ncat a\ncat b\ncat c\nusage() { cat d; }\nusage\n")
            analyzed = report.analyze_file(path, None, set())
            self.assertEqual(analyzed["external_commands"], [{"name": "cat", "manifest": False, "call_lines": 4}])

    def test_top_fifty_table_has_no_function_case_label_or_python_token(self):
        with tempfile.TemporaryDirectory() as directory:
            bin_dir = os.path.join(directory, "bin")
            os.mkdir(bin_dir)
            commands = [f"tool{index:02d}" for index in range(60)]
            body = "usage() { ls; }\nfail() { false; }\ncase \"$1\" in\n  start|on) usage ;;\n  --clear) fail ;;\n  *) usage ;;\nesac\n"
            body += "".join(f"{name} x\n" for name in commands)
            with open(os.path.join(bin_dir, "tool"), "wb") as handle:
                handle.write(("#!/bin/bash\n" + body).encode("utf-8"))
            with open(os.path.join(bin_dir, "helper"), "wb") as handle:
                handle.write(b"#!/usr/bin/python3\ndef main():\n    import json\n    except ValueError:\n        raise\n")
            manifests = os.path.join(directory, "manifests")
            os.mkdir(manifests)
            out = os.path.join(directory, "report.json")
            markdown = os.path.join(directory, "top.md")
            code = report.main([
                "--fixtures", bin_dir, "--manifests", manifests,
                "--json", out, "--top-markdown", markdown,
            ])
            self.assertEqual(code, 0)
            with open(markdown, encoding="utf-8") as handle:
                rows = [line for line in handle.read().splitlines() if line.startswith("| ")]
            body_rows = rows[2:]  # header and separator
            self.assertEqual(len(body_rows), 50)
            # `ls` sorts before `tool00` when every command has one script.
            self.assertEqual(body_rows[0], "| 1 | `ls` | 1 | 1 | no |")
            self.assertEqual(body_rows[1], "| 2 | `tool00` | 1 | 1 | no |")
            table = "\n".join(body_rows)
            for token in ("usage", "fail", "start", "on", "--clear", "def", "import", "except", "raise", "json.dumps"):
                self.assertNotIn(f"`{token}`", table)
            with open(out, encoding="utf-8") as handle:
                data = json.load(handle)
            names = {entry["name"] for entry in data["external_command_ranking"]}
            self.assertEqual(names, set(commands) | {"ls"})


class InternalHelperRankingTests(unittest.TestCase):
    def run_report(self, scripts: dict[str, str], inventory_paths: list[str]) -> dict:
        with tempfile.TemporaryDirectory() as directory:
            bin_dir = os.path.join(directory, "bin")
            os.mkdir(bin_dir)
            for name, body in scripts.items():
                with open(os.path.join(bin_dir, name), "wb") as handle:
                    handle.write(body.encode("utf-8"))
            inventory = {
                "release_tag": "test",
                "commit": "0" * 40,
                "command_count": len(inventory_paths),
                "commands": [{"path": path} for path in inventory_paths],
            }
            inventory_file = os.path.join(directory, "inventory.json")
            with open(inventory_file, "w", encoding="utf-8") as handle:
                json.dump(inventory, handle)
            manifests = os.path.join(directory, "manifests")
            os.mkdir(manifests)
            out = os.path.join(directory, "report.json")
            code = report.main([
                "--inventory", inventory_file, "--fixtures", bin_dir,
                "--manifests", manifests, "--json", out,
            ])
            self.assertEqual(code, 0)
            with open(out, encoding="utf-8") as handle:
                return json.load(handle)

    def test_helpers_are_ranked_by_distinct_calling_scripts(self):
        scripts = {
            # Calls notify twice: still one calling script.
            "omarchy-menu": "#!/bin/bash\nomarchy-notify a\nomarchy-notify b\nomarchy-pkg-add x\nls\n",
            "omarchy-launch": "#!/bin/bash\nomarchy-notify c\nomarchy-launch again\n",
            "omarchy-sync": "#!/bin/bash\nomarchy-pkg-add y\nomarchy-remote-only\n",
            "omarchy-notify": "#!/bin/bash\necho sent\n",
            "omarchy-pkg-add": "#!/bin/bash\necho added\n",
            # A Python script is not lexed, so its mention of notify is not a call.
            "omarchy-py": "#!/usr/bin/python3\nprint('omarchy-notify')\n",
        }
        inventory = [f"bin/{name}" for name in scripts] + ["bin/omarchy-remote-only"]
        data = self.run_report(scripts, inventory)
        ranking = data["internal_helper_ranking"]
        self.assertEqual(
            [(item["name"], item["scripts"]) for item in ranking],
            [("omarchy-notify", 2), ("omarchy-pkg-add", 2), ("omarchy-remote-only", 1)],
        )
        notify = ranking[0]
        self.assertEqual(notify["path"], "bin/omarchy-notify")
        self.assertEqual(notify["callers"], ["bin/omarchy-launch", "bin/omarchy-menu"])
        self.assertFalse(notify["manifest"])

    def test_self_calls_and_external_commands_are_not_helpers(self):
        scripts = {
            "omarchy-loop": "#!/bin/bash\nomarchy-loop again\ncurl -s x\n",
            "omarchy-notify": "#!/bin/bash\necho sent\n",
        }
        data = self.run_report(scripts, ["bin/omarchy-loop", "bin/omarchy-notify"])
        self.assertEqual(data["internal_helper_ranking"], [])
        # The external ranking still lists curl; only the helper ranking excludes it.
        self.assertIn("curl", [item["name"] for item in data["external_command_ranking"]])


class NativeAppletsAndHelperModulesTests(unittest.TestCase):
    def test_all_newly_shipped_applets_are_recognized_and_in_manifests(self):
        expected_applets = {
            "unix.request",
            "hypr.request",
            "hypr.events",
            "sys.facts",
            "sys.pci",
            "sys.gpus",
            "sys.input_devices",
            "sys.match",
            "system.restart_required",
            "lock.try",
            "lock.acquire",
            "lock.held",
            "lock.release",
            "desktop.entry_get",
            "desktop.entry_set",
            "desktop.exec_argv",
            "desktop.entry_read",
            "desktop.entry_write",
            "desktop.default_for",
            "desktop.set_default",
            "pkg.ensure",
            "pkg.list",
            "pkg.owner",
            "pkg.info",
            "pkg.upgrade_plan",
            "pkg.set_load",
            "pkg.sync_set",
            "proc.find",
            "proc.identity",
            "proc.signal",
            "proc.wait_exit",
            "state.flag_set",
            "state.flag_clear",
            "state.flag_is_set",
            "state.flag_list",
            "state.toggle",
            "state.value_load",
            "state.value_store",
            "state.delete",
            "state.debounce",
            "fs.list",
            "fs.find",
            "fs.free_space",
            "fs.remove",
            "fs.chmod",
            "fs.chown",
            "fs.swap",
            "fs.touch",
            "fs.mkdir",
            "exec.which",
            "exec.require",
            "hash.sha256",
            "hash.sha512",
            "hash.hmac_sha256",
            "wait.until",
            "conf.set",
            "conf.ensure_block",
            "conf.remove_block",
            "conf.ensure_line_near",
            "conf.remove_matching",
            "text.regex_match",
            "text.regex_find_all",
            "text.regex_replace",
            "text.regex_split",
            "text.glob_match",
            "jsonl.parse",
            "jsonl.stringify",
            "tsv.parse",
            "tsv.stringify",
            "env.load",
            "env.stringify",
            "systemd.unit_state",
            "systemd.ensure",
            "systemd.reload",
            "systemd.daemon_reload",
            "systemd.try_restart",
            "systemd.list_failed",
            "systemd.reset_failed",
            "systemd.list_timers",
            "system.install_dropin",
            "apt.ensure",
            "apt.policy",
            "apt.autoremove",
            "dpkg.list",
            "snap.list",
            "snap.ensure",
            "snap.refresh_plan",
            "dbus.call",
            "dbus.wait_name",
            "log.emit",
            "log.query",
            "i18n.t",
            "i18n.number",
            "omarchy.shell.summon",
            "omarchy.shell.call",
            "omarchy.shell.pick_image",
            "gsettings.get",
            "gsettings.set",
            "gsettings.list",
            "gsettings.reset",
            "dconf.dump",
            "dconf.load",
            "gnome.extensions",
            "lua.literal",
            "lua.call_file",
            "lua.read_simple",
            "lua.decode",
            "lua.encode",
            "sudo.authorize",
            "sudo.revoke",
            "sudo.status",
            "sudo.withhold",
        }
        missing_catalog = expected_applets - set(report.NATIVE_APPLETS.keys())
        self.assertEqual(missing_catalog, set())

        available = report.manifest_applets(report.DEFAULT_MANIFESTS)
        missing_manifests = expected_applets - available
        self.assertEqual(missing_manifests, set())

        self.assertEqual(
            set(report.CONF_DIALECTS),
            {"generic", "ini", "shell_env", "hyprlang", "lua_local", "limine", "pam"},
        )
        self.assertEqual(
            set(report.WAIT_UNTIL_PROBES),
            {"file_exists", "file_readable", "file_changed", "socket_exists", "tcp_port_open", "process_exited"},
        )

    def test_helper_modules_are_zero_bash_with_valid_cases_and_applets(self):
        modules = report.discover_helper_modules(report.DEFAULT_HELPERS)
        by_name = {mod["name"]: mod for mod in modules}
        expected_helpers = {
            "hw-laptop",
            "hw-nvidia",
            "hw-intel",
            "hw-x86",
            "hw-platform",
            "hw-match",
            "state-toggle",
            "state-flag",
            "power-present",
            "cmd-present",
            "restart-required",
            "desktop-default-browser",
        }
        self.assertTrue(expected_helpers.issubset(set(by_name.keys())))

        available_applets = report.manifest_applets(report.DEFAULT_MANIFESTS)
        for name in sorted(expected_helpers):
            mod = by_name[name]
            self.assertTrue(mod["zero_bash"], f"{name} spawned external commands: {mod['external_spawns']}")
            self.assertEqual(mod["external_spawns"], [])
            self.assertTrue(mod["applets"], f"{name} should call at least one native applet")
            self.assertIsNotNone(mod["cases"], f"{name} is missing cases.json")
            self.assertGreaterEqual(mod["case_count"], 1, f"{name} cases.json has no cases")
            for applet in mod["applets"]:
                self.assertIn(applet, available_applets, f"{name} references unknown applet {applet}")
            cases_full = os.path.join(report.ROOT, mod["cases"])
            with open(cases_full, encoding="utf-8") as handle:
                spec = json.load(handle)
            self.assertEqual(spec["version"], 1)
            self.assertEqual(spec["helper"], name)
            self.assertTrue(spec["zero_bash"])
            self.assertEqual(set(spec["applets"]), set(mod["applets"]))

    def test_report_includes_native_applets_and_helper_coverage(self):
        with tempfile.TemporaryDirectory() as directory:
            bin_dir = os.path.join(directory, "bin")
            os.mkdir(bin_dir)
            with open(os.path.join(bin_dir, "omarchy-caller"), "wb") as handle:
                handle.write(
                    b"#!/bin/bash\n"
                    b"omarchy-hw-laptop\n"
                    b"omarchy-toggle-enabled screensaver-off\n"
                    b"omarchy-cmd-present jq\n"
                    b"omarchy-unported\n"
                    b"lspci\n"
                    b"hyprctl activeworkspace\n"
                )
            inventory = {
                "release_tag": "test",
                "commit": "0" * 40,
                "command_count": 5,
                "commands": [
                    {"path": "bin/omarchy-caller"},
                    {"path": "bin/omarchy-hw-laptop"},
                    {"path": "bin/omarchy-toggle-enabled"},
                    {"path": "bin/omarchy-cmd-present"},
                    {"path": "bin/omarchy-unported"},
                ],
            }
            inventory_file = os.path.join(directory, "inventory.json")
            with open(inventory_file, "w", encoding="utf-8") as handle:
                json.dump(inventory, handle)
            out = os.path.join(directory, "report.json")
            code = report.main([
                "--inventory", inventory_file,
                "--fixtures", bin_dir,
                "--manifests", report.DEFAULT_MANIFESTS,
                "--helpers", report.DEFAULT_HELPERS,
                "--json", out,
            ])
            self.assertEqual(code, 0)
            with open(out, encoding="utf-8") as handle:
                data = json.load(handle)

            self.assertEqual(data["native_applets"]["count"], len(report.NATIVE_APPLETS))
            self.assertEqual(data["native_applets"]["manifest_count"], len(report.NATIVE_APPLETS))
            self.assertGreaterEqual(data["native_applets"]["total_manifest_applets"], len(report.NATIVE_APPLETS))
            self.assertEqual(data["native_applets"]["conf_dialects"], list(report.CONF_DIALECTS))
            self.assertEqual(data["native_applets"]["wait_until_probes"], list(report.WAIT_UNTIL_PROBES))

            ext_by_name = {item["name"]: item for item in data["external_command_ranking"]}
            self.assertTrue(ext_by_name["lspci"]["applet_available"])
            self.assertIn("sys.gpus", ext_by_name["lspci"]["native_applets"])
            self.assertIn("sys.pci", ext_by_name["lspci"]["native_applets"])
            self.assertIn("hypr.request", ext_by_name["hyprctl"]["native_applets"])

            hm_cov = data["helper_module_coverage"]
            self.assertGreaterEqual(hm_cov["helpers_available"], 12)
            self.assertEqual(hm_cov["helpers_zero_bash"], hm_cov["helpers_available"])
            self.assertEqual(hm_cov["ranking_helpers_total"], 4)
            self.assertEqual(hm_cov["ranking_helpers_ported"], 3)
            self.assertAlmostEqual(hm_cov["ranking_helpers_ratio"], 0.75)

            helper_by_name = {item["name"]: item for item in data["internal_helper_ranking"]}
            self.assertTrue(helper_by_name["omarchy-hw-laptop"]["helper_module"])
            self.assertTrue(helper_by_name["omarchy-toggle-enabled"]["helper_module"])
            self.assertTrue(helper_by_name["omarchy-cmd-present"]["helper_module"])
            self.assertFalse(helper_by_name["omarchy-unported"]["helper_module"])

            summary = report.summary_table(data)
            self.assertIn("native applets:", summary)
            self.assertIn("helper modules:", summary)
            self.assertIn("ranking ported: 3/4", summary)
            self.assertIn("[module]", summary)


class MarkdownReportTests(unittest.TestCase):
    def test_compute_metrics_excludes_out_of_scope_and_handles_empty(self):
        empty = report.compute_metrics({})
        self.assertEqual(empty["in_scope_scripts"], 0)
        self.assertEqual(empty["portable_percent"], 0.0)
        self.assertEqual(empty["portable_line_ratio"], 0.0)

        scripts = {
            "bin/a": {"verdict": "portable", "lines": 10},
            "bin/b": {"verdict": "partial", "lines": 20},
            "bin/c": {"verdict": "blocked", "lines": 10},
            "bin/py": {"verdict": "out_of_scope", "lines": 100},
        }
        metrics = report.compute_metrics(scripts)
        self.assertEqual(metrics["in_scope_scripts"], 3)
        self.assertEqual(metrics["out_of_scope_scripts"], 1)
        self.assertEqual(metrics["portable_percent"], 33.3)
        self.assertEqual(metrics["non_blocked_percent"], 66.7)
        self.assertEqual(metrics["in_scope_lines"], 40)
        self.assertEqual(metrics["portable_lines"], 10)
        self.assertAlmostEqual(metrics["portable_line_ratio"], 0.25)
        self.assertAlmostEqual(metrics["non_blocked_line_ratio"], 0.75)

    def test_markdown_report_is_deterministic_and_caps_top_commands(self):
        with tempfile.TemporaryDirectory() as directory:
            bin_dir = os.path.join(directory, "bin")
            os.mkdir(bin_dir)
            commands = [f"cmd{index:02d}" for index in range(60)]
            with open(os.path.join(bin_dir, "omarchy-ok"), "wb") as handle:
                handle.write(b"#!/bin/bash\nomarchy-shell call\necho ok\n")
            with open(os.path.join(bin_dir, "omarchy-many"), "wb") as handle:
                body = "#!/bin/bash\ncat <<EOF\nhi\nEOF\n" + "".join(f"{name} x\n" for name in commands)
                handle.write(body.encode("utf-8"))
            with open(os.path.join(bin_dir, "omarchy-py"), "wb") as handle:
                handle.write(b"#!/usr/bin/python3\nprint('ok')\n")
            inventory = {
                "release_tag": "test-tag",
                "commit": "a" * 40,
                "command_count": 3,
                "commands": [
                    {"path": "bin/omarchy-ok"},
                    {"path": "bin/omarchy-many"},
                    {"path": "bin/omarchy-py"},
                ],
            }
            inv_path = os.path.join(directory, "inventory.json")
            with open(inv_path, "w", encoding="utf-8") as handle:
                json.dump(inventory, handle)
            out_md = os.path.join(directory, "report.md")
            out_json = os.path.join(directory, "report.json")
            code = report.main([
                "--inventory", inv_path,
                "--fixtures", bin_dir,
                "--manifests", report.DEFAULT_MANIFESTS,
                "--helpers", report.DEFAULT_HELPERS,
                "--json", out_json,
                "--markdown", out_md,
            ])
            self.assertEqual(code, 0)
            with open(out_md, encoding="utf-8") as handle:
                md_file = handle.read()
            with open(out_json, encoding="utf-8") as handle:
                data = json.load(handle)

            self.assertEqual(md_file, report.markdown_report(data) + "\n")
            self.assertEqual(report.markdown_report(data), report.markdown_report(data))
            self.assertIn("# Omarchy port report", md_file)
            self.assertIn("| Portable scripts | 1 (50.0%) |", md_file)
            self.assertIn("| Portable line ratio |", md_file)
            self.assertIn("| Non-blocked line ratio |", md_file)
            self.assertIn(f"| Native applets recognized | {len(report.NATIVE_APPLETS)} ({len(report.NATIVE_APPLETS)} in manifests) |", md_file)
            self.assertIn("total `@execute-applet` manifests", md_file)
            self.assertIn("| Helper modules |", md_file)
            self.assertIn("## Native applets by category", md_file)
            self.assertIn("## Top 50 external commands", md_file)
            self.assertIn("## Reproducing", md_file)

            ext_by_name = {item["name"]: item for item in data["external_command_ranking"]}
            self.assertTrue(ext_by_name["omarchy-shell"]["applet_available"])
            self.assertIn("omarchy.shell.summon", ext_by_name["omarchy-shell"]["native_applets"])

            top_section = md_file.split("## Top 50 external commands", 1)[1].split("## ", 1)[0]
            top_rows = [line for line in top_section.splitlines() if line.startswith("| ")][2:]
            self.assertEqual(len(top_rows), 50)

            buf = io.StringIO()
            with redirect_stdout(buf):
                stdout_code = report.main([
                    "--inventory", inv_path,
                    "--fixtures", bin_dir,
                    "--manifests", report.DEFAULT_MANIFESTS,
                    "--helpers", report.DEFAULT_HELPERS,
                    "--markdown", "-",
                ])
            self.assertEqual(stdout_code, 0)
            self.assertEqual(buf.getvalue(), md_file)


if __name__ == "__main__":
    unittest.main()
