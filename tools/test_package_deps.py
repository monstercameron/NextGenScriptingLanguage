#!/usr/bin/env python3
"""Contract tests for `package.py deps`: executables to distro packages (issue #425)."""
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from aur import (  # noqa: E402
    depends_line,
    parse_srcinfo,
    pin_depends,
    render_bundle,
    render_program,
    render_srcinfo,
    verify_srcinfo,
)
from package import (  # noqa: E402
    candidate_paths,
    classify_executables,
    collect_bundle_programs,
    debian_control_text,
    derive_bundle_dependencies,
    discover_programs,
    executables_from_explain,
    explain_executables,
    extract_program_invocations,
    is_internal_manifest,
    load_manifest_catalog,
    render_wrapper_shim,
    resolve_depends,
    stage_debian_bundle,
    system_runner,
)
from release import ROOT  # noqa: E402

PACMAN_OUTPUT = {
    ("pacman", "-F", "usr/bin/ls"): "extra/coreutils 9.5-1\n    usr/bin/ls\n",
    ("pacman", "-F", "usr/sbin/ls"): "",
    ("pacman", "-F", "usr/bin/notify-send"): (
        "extra/libnotify 0.8.3-1\n    usr/bin/notify-send\n"
        "extra/notify-send-extra 1.0-1\n    usr/bin/notify-send\n"
    ),
    ("pacman", "-F", "usr/sbin/notify-send"): "",
    ("pacman", "-F", "usr/bin/omarchy-shell"): "",
    ("pacman", "-F", "usr/sbin/omarchy-shell"): "",
    ("pacman", "-F", "usr/bin/sh"): "core/bash 5.2-1\n    usr/bin/sh\n",
    ("pacman", "-F", "usr/sbin/sh"): "",
}

DPKG_OUTPUT = {
    ("dpkg", "-S", "/usr/bin/ls"): "coreutils: /usr/bin/ls\n",
    ("dpkg", "-S", "/usr/sbin/ls"): "",
    ("dpkg", "-S", "/usr/bin/notify-send"): (
        "libnotify-bin:amd64: /usr/bin/notify-send\n"
        "diversion by foo from: /usr/bin/notify-send\n"
    ),
    ("dpkg", "-S", "/usr/sbin/notify-send"): "",
    ("dpkg", "-S", "/usr/bin/omarchy-shell"): "",
    ("dpkg", "-S", "/usr/sbin/omarchy-shell"): "",
    ("dpkg", "-S", "/usr/bin/env"): "coreutils: /usr/bin/env\n",
    ("dpkg", "-S", "/usr/sbin/env"): "",
}


def fake_runner(table):
    def runner(argv):
        return table.get(tuple(argv), "")

    return runner


class CandidatePathTests(unittest.TestCase):
    def test_bare_names_look_in_system_bin_dirs(self):
        self.assertEqual(candidate_paths("ls"), ["usr/bin/ls", "usr/sbin/ls"])

    def test_absolute_names_are_queried_as_given(self):
        self.assertEqual(candidate_paths("/opt/tool/bin/x"), ["opt/tool/bin/x"])

    def test_relative_and_empty_names_are_not_system_executables(self):
        for name in ["./local", "bin/x", "", ".", ".."]:
            self.assertIsNone(candidate_paths(name), name)


class ExplainParseTests(unittest.TestCase):
    def test_reads_summary_executables(self):
        text = json.dumps({"summary": {"executables": ["ls", "notify-send"]}})
        self.assertEqual(executables_from_explain(text), ["ls", "notify-send"])

    def test_rejects_output_without_the_executables_list(self):
        with self.assertRaises(ValueError):
            executables_from_explain(json.dumps({"summary": {}}))
        with self.assertRaises(ValueError):
            executables_from_explain(json.dumps({"summary": {"executables": [1]}}))

    def test_explain_runs_the_command_with_json_flag(self):
        fake = (
            "import json, sys\n"
            "assert sys.argv[1] == 'explain' and sys.argv[3] == '--json'\n"
            "print(json.dumps({'summary': {'executables': ['ls']}}))\n"
        )
        with tempfile.TemporaryDirectory() as temp:
            script = Path(temp) / "fake_execute.py"
            script.write_text(fake, encoding="utf-8")
            names = explain_executables(
                [sys.executable, script], Path(temp) / "program.program"
            )
        self.assertEqual(names, ["ls"])


class ArchDependsTests(unittest.TestCase):
    def test_pacman_owners_become_depends_and_missing_is_flagged(self):
        depends, unresolved = resolve_depends(
            ["ls", "omarchy-shell", "sh"], "arch", fake_runner(PACMAN_OUTPUT)
        )
        self.assertEqual(depends, ["bash", "coreutils"])
        self.assertEqual(
            unresolved,
            [("omarchy-shell", "no arch package owns it")],
        )

    def test_two_owners_are_flagged_as_ambiguous_not_guessed(self):
        depends, unresolved = resolve_depends(
            ["notify-send"], "arch", fake_runner(PACMAN_OUTPUT)
        )
        self.assertEqual(depends, [])
        self.assertEqual(
            unresolved,
            [("notify-send", "ambiguous: libnotify, notify-send-extra")],
        )

    def test_relative_executable_is_flagged_without_a_query(self):
        calls = []

        def runner(argv):
            calls.append(argv)
            return ""

        depends, unresolved = resolve_depends(["./local-tool"], "arch", runner)
        self.assertEqual(depends, [])
        self.assertEqual(calls, [])
        self.assertEqual(len(unresolved), 1)


class DebianDependsTests(unittest.TestCase):
    def test_dpkg_owners_strip_architecture_and_missing_is_flagged(self):
        depends, unresolved = resolve_depends(
            ["ls", "env", "omarchy-shell"], "debian", fake_runner(DPKG_OUTPUT)
        )
        self.assertEqual(depends, ["coreutils"])
        self.assertEqual(
            unresolved,
            [("omarchy-shell", "no debian package owns it")],
        )

    def test_diversion_lines_do_not_count_as_owners(self):
        depends, unresolved = resolve_depends(
            ["notify-send"], "debian", fake_runner(DPKG_OUTPUT)
        )
        self.assertEqual(depends, ["libnotify-bin"])
        self.assertEqual(unresolved, [])


ARCH_PROGRAM_OUTPUT = {
    **PACMAN_OUTPUT,
    ("pacman", "-F", "usr/bin/grep"): "extra/grep 3.11-1\n    usr/bin/grep\n",
    ("pacman", "-F", "usr/sbin/grep"): "",
}

PKGBUILD_TEMPLATE = "pkgname=omarchy-execute-ports\n_tag=0.1\ndepends=()\n"


def fake_execute(directory, names):
    """A stand-in `execute` that answers `explain --json` with the given executables."""
    script = Path(directory) / "fake_execute.py"
    script.write_text(
        "import json\nprint(json.dumps({'summary': {'executables': %r}}))\n" % (names,),
        encoding="utf-8",
    )
    return [sys.executable, str(script)]


class AurDependsTests(unittest.TestCase):
    def test_depends_line_quotes_plain_package_names(self):
        self.assertEqual(depends_line(["bash", "grep"]), "depends=('bash' 'grep')")

    def test_depends_line_rejects_names_that_could_break_quoting(self):
        for name in ["bad'name", "a b", "$(reboot)", ""]:
            with self.assertRaises(ValueError, msg=name):
                depends_line([name])

    def test_template_without_a_depends_array_is_refused(self):
        with self.assertRaises(ValueError):
            pin_depends("pkgname=x\n", ["bash"])

    def test_generated_pkgbuild_depends_lists_the_resolved_packages(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            template = base / "PKGBUILD.in"
            template.write_text(PKGBUILD_TEMPLATE, encoding="utf-8")
            program = base / "toggle.program"
            program.write_text("", encoding="utf-8")
            execute = fake_execute(base, ["sh", "grep"])
            out = base / "out"
            depends = render_program(
                out, template, [program], execute=execute, runner=fake_runner(ARCH_PROGRAM_OUTPUT)
            )
            text = (out / "PKGBUILD").read_text(encoding="utf-8")
        self.assertEqual(depends, ["bash", "grep"])
        self.assertIn("depends=('bash' 'grep')\n", text)
        self.assertNotIn("depends=()", text)

    def test_unresolved_executable_fails_and_writes_no_pkgbuild(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            template = base / "PKGBUILD.in"
            template.write_text(PKGBUILD_TEMPLATE, encoding="utf-8")
            program = base / "toggle.program"
            program.write_text("", encoding="utf-8")
            execute = fake_execute(base, ["sh", "omarchy-shell"])
            out = base / "out"
            with self.assertRaisesRegex(ValueError, "omarchy-shell"):
                render_program(
                    out, template, [program], execute=execute, runner=fake_runner(ARCH_PROGRAM_OUTPUT)
                )
            self.assertFalse((out / "PKGBUILD").exists())


class SystemRunnerTests(unittest.TestCase):
    def run_exit(self, code):
        return system_runner(
            [sys.executable, "-c", "import sys; print('owned'); sys.exit(%d)" % code]
        )

    def test_exit_one_is_no_match(self):
        self.assertEqual(self.run_exit(1), "")

    def test_success_returns_stdout(self):
        self.assertEqual(self.run_exit(0), "owned\n")

    def test_other_failures_are_errors_not_silent_gaps(self):
        with self.assertRaises(RuntimeError):
            self.run_exit(2)


class CatalogDerivationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.catalog = load_manifest_catalog(ROOT / "manifests")

    def test_catalog_separates_internal_from_external_manifests(self):
        self.assertTrue(is_internal_manifest(self.catalog["text.default_if_empty"]))
        self.assertTrue(is_internal_manifest(self.catalog["jev.classify"]))
        self.assertTrue(is_internal_manifest(self.catalog["cd"]))
        self.assertFalse(is_internal_manifest(self.catalog["ls"]))
        self.assertFalse(is_internal_manifest(self.catalog["hypr.activewindow"]))
        self.assertFalse(is_internal_manifest(self.catalog["desktop.clock_format"]))

    def test_resolve_depends_skips_bundled_internal_binaries(self):
        calls = []

        def runner(argv):
            calls.append(argv)
            return ARCH_PROGRAM_OUTPUT.get(tuple(argv), "")

        depends, unresolved = resolve_depends(
            ["@execute-applet", "@execute-model", "@remote-applet", "grep"],
            "arch",
            runner,
        )
        self.assertEqual(depends, ["grep"])
        self.assertEqual(unresolved, [])
        queried = [argv[2] for argv in calls]
        self.assertEqual(queried, ["usr/bin/grep", "usr/sbin/grep"])

    def test_classify_executables_maps_manifests_and_keeps_internal_separate(self):
        internal, external, unresolved = classify_executables(
            ["@execute-applet", "text.concat", "hypr.activewindow", "omarchy-shell"],
            catalog=self.catalog,
        )
        self.assertEqual(internal, ["@execute-applet", "text.concat"])
        self.assertEqual(external, ["hyprctl", "omarchy-shell"])
        self.assertEqual(unresolved, [])

    def test_extract_program_invocations_handles_comments_pipelines_and_unknowns(self):
        source = "\n".join(
            [
                "execute 1",
                '# run "should-be-ignored"',
                'run text.default_if_empty with text x and default "a" as y',
                "run hypr.activewindow as win",
                "then jev.classify with question \"q\" as verdict",
                "then parse json as parsed",
                'then save to "out.json"',
                'if run "test" with arguments ["-f", p] succeeds',
                '  run "sed" with arguments ["-n", "1p"]',
                "run missing.applet with x 1",
            ]
        )
        internal, external, unresolved = extract_program_invocations(source, self.catalog)
        self.assertEqual(internal, ["jev.classify", "text.default_if_empty"])
        self.assertEqual(external, ["hyprctl", "sed", "test"])
        self.assertEqual(unresolved, [("missing.applet", "unknown manifest entry")])

    def test_derive_bundle_dependencies_with_fake_execute_and_unresolved(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            prog = base / "sample.program"
            prog.write_text("", encoding="utf-8")
            execute = fake_execute(
                base, ["@execute-applet", "@execute-model", "grep", "omarchy-shell"]
            )
            info = derive_bundle_dependencies(
                [prog],
                distro="arch",
                manifests_dir=ROOT / "manifests",
                execute=execute,
                runner=fake_runner(ARCH_PROGRAM_OUTPUT),
            )
        self.assertEqual(info["internal"], ["@execute-applet", "@execute-model"])
        self.assertEqual(info["external_binaries"], ["grep", "omarchy-shell"])
        self.assertEqual(info["package_depends"], ["grep"])
        self.assertEqual(info["depends"], ["execute", "grep"])
        self.assertEqual(
            info["unresolved"], [("omarchy-shell", "no arch package owns it")]
        )

    def test_omarchy_ports_directory_has_unique_names_and_clean_manifest_extraction(self):
        programs = discover_programs([ROOT / "examples/omarchy-ports"])
        entries = collect_bundle_programs(programs)
        self.assertGreaterEqual(len(entries), 30)
        names = [name for name, _ in entries]
        self.assertIn("omarchy-toggle-bar", names)
        self.assertIn("omarchy-launch-nautilus", names)
        self.assertIn("omarchy-menu-ask", names)
        self.assertIn("refresh-config", names)
        info = derive_bundle_dependencies(
            programs,
            distro="arch",
            manifests_dir=ROOT / "manifests",
            runner=None,
            package_map={"pacman": "pacman", "printf": "coreutils", "test": "coreutils"},
            provided_commands=("omarchy-toggle-enabled", "omarchy-hyprland-toggle-enabled"),
        )
        self.assertIn("text.default_if_empty", info["internal"])
        self.assertIn("omarchy.shell.summon", info["internal"])
        self.assertIn("jev.classify", info["internal"])
        self.assertIn("omarchy-shell", info["external_binaries"])
        self.assertEqual(
            info["provided_commands"],
            ["omarchy-hyprland-toggle-enabled", "omarchy-toggle-enabled"],
        )
        self.assertEqual(info["depends"], ["coreutils", "execute", "pacman"])
        unresolved_names = [name for name, _ in info["unresolved"]]
        self.assertIn("omarchy-shell", unresolved_names)
        self.assertNotIn("omarchy-toggle-enabled", unresolved_names)
        self.assertNotIn("text.default_if_empty", unresolved_names)


BUNDLE_PACMAN_OUTPUT = {
    **ARCH_PROGRAM_OUTPUT,
    ("pacman", "-F", "usr/bin/sed"): "core/sed 4.9-3\n    usr/bin/sed\n",
    ("pacman", "-F", "usr/sbin/sed"): "",
    ("pacman", "-F", "usr/bin/test"): "core/coreutils 9.5-1\n    usr/bin/test\n",
    ("pacman", "-F", "usr/sbin/test"): "",
}

BUNDLE_DPKG_OUTPUT = {
    **DPKG_OUTPUT,
    ("dpkg", "-S", "/usr/bin/sed"): "sed: /usr/bin/sed\n",
    ("dpkg", "-S", "/usr/sbin/sed"): "",
    ("dpkg", "-S", "/usr/bin/test"): "coreutils: /usr/bin/test\n",
    ("dpkg", "-S", "/usr/sbin/test"): "",
}


def write_sample_bundle_programs(directory):
    base = Path(directory)
    base.mkdir(parents=True, exist_ok=True)
    alpha = base / "omarchy-alpha.program"
    alpha.write_text(
        'execute 1\nrun text.default_if_empty with text x and default "ok" as y\n'
        'run "sed" with arguments ["-n", "1p"]\n',
        encoding="utf-8",
    )
    beta_dir = base / "omarchy-beta"
    beta_dir.mkdir()
    beta = beta_dir / "port.program"
    beta.write_text(
        'execute 1\nif run "test" with arguments ["-f", "/tmp/x"] succeeds\n'
        '  run "omarchy-alpha"\n',
        encoding="utf-8",
    )
    return [alpha, beta]


class ArchBundleTests(unittest.TestCase):
    def test_render_bundle_writes_pkgbuild_srcinfo_shims_and_is_deterministic(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            programs = write_sample_bundle_programs(base / "src")
            out_a = base / "out_a"
            out_b = base / "out_b"
            info_a = render_bundle(
                out_a,
                "omarchy-execute-ports",
                "0.9.0-rc.5",
                programs,
                manifests_dir=ROOT / "manifests",
                runner=fake_runner(BUNDLE_PACMAN_OUTPUT),
                exclude_provided=True,
            )
            info_b = render_bundle(
                out_b,
                "omarchy-execute-ports",
                "0.9.0-rc.5",
                programs,
                manifests_dir=ROOT / "manifests",
                runner=fake_runner(BUNDLE_PACMAN_OUTPUT),
                exclude_provided=True,
            )
            self.assertEqual(info_a["depends"], ["coreutils", "execute", "sed"])
            self.assertEqual(info_a["internal"], ["text.default_if_empty"])
            self.assertEqual(info_a["sources"], info_b["sources"])
            self.assertEqual(info_a["sha256sums"], info_b["sha256sums"])
            self.assertEqual(
                sorted(p.name for p in out_a.iterdir()),
                [
                    ".SRCINFO",
                    "PKGBUILD",
                    "omarchy-alpha.program",
                    "omarchy-alpha.shim",
                    "omarchy-beta.program",
                    "omarchy-beta.shim",
                ],
            )
            for name in sorted(p.name for p in out_a.iterdir()):
                self.assertEqual((out_a / name).read_bytes(), (out_b / name).read_bytes(), name)
            pkgbuild = (out_a / "PKGBUILD").read_text(encoding="utf-8")
            self.assertIn("pkgname=omarchy-execute-ports\n", pkgbuild)
            self.assertIn("pkgver=0.9.0rc5\n", pkgbuild)
            self.assertIn("depends=('coreutils' 'execute' 'sed')\n", pkgbuild)
            self.assertIn(
                '$pkgdir/usr/lib/omarchy-execute-ports/omarchy-beta.program',
                pkgbuild,
            )
            self.assertIn('$pkgdir/usr/bin/omarchy-beta', pkgbuild)
            srcinfo = (out_a / ".SRCINFO").read_text(encoding="utf-8")
            fields = verify_srcinfo(
                srcinfo,
                "omarchy-execute-ports",
                "0.9.0rc5",
                require_checksums=True,
                expected_depends=["coreutils", "execute", "sed"],
            )
            self.assertEqual(fields["depends"], ["coreutils", "execute", "sed"])
            with self.assertRaisesRegex(ValueError, "depends mismatch"):
                verify_srcinfo(
                    srcinfo,
                    "omarchy-execute-ports",
                    "0.9.0rc5",
                    require_checksums=True,
                    expected_depends=["coreutils", "execute"],
                )
            if shutil.which("makepkg") is not None:
                real_srcinfo = render_srcinfo(out_a)
                self.assertEqual(parse_srcinfo(real_srcinfo), fields)

    def test_render_bundle_refuses_unresolved_without_writing_output(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            prog = base / "bad.program"
            prog.write_text('execute 1\nrun "omarchy-shell"\n', encoding="utf-8")
            out = base / "out"
            with self.assertRaisesRegex(ValueError, "omarchy-shell"):
                render_bundle(
                    out,
                    "omarchy-execute-ports",
                    "0.9.0",
                    [prog],
                    manifests_dir=ROOT / "manifests",
                    runner=fake_runner(BUNDLE_PACMAN_OUTPUT),
                )
            self.assertFalse(out.exists())

    def test_render_bundle_no_shims_omits_shim_files(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            programs = write_sample_bundle_programs(base / "src")
            out = base / "out"
            info = render_bundle(
                out,
                "omarchy-execute-ports",
                "0.9.0",
                programs,
                manifests_dir=ROOT / "manifests",
                runner=fake_runner(BUNDLE_PACMAN_OUTPUT),
                exclude_provided=True,
                shims=False,
            )
            self.assertEqual(
                info["sources"], ["omarchy-alpha.program", "omarchy-beta.program"]
            )
            self.assertFalse((out / "omarchy-alpha.shim").exists())
            pkgbuild = (out / "PKGBUILD").read_text(encoding="utf-8")
            self.assertIn("install -Dm755", pkgbuild)


class DebianBundleTests(unittest.TestCase):
    def test_render_wrapper_shim_quotes_safely_and_rejects_relative_paths(self):
        shim = render_wrapper_shim("/usr/lib/my-pkg/it's a tool.program")
        self.assertEqual(
            shim,
            "#!/usr/bin/env bash\n"
            "# Generated by `execute shim`. Do not edit; regenerate it instead.\n"
            "exec execute run '/usr/lib/my-pkg/it'\\''s a tool.program' -- \"$@\"\n",
        )
        with self.assertRaises(ValueError):
            render_wrapper_shim("relative/tool.program")
        with self.assertRaises(ValueError):
            render_wrapper_shim("/usr/lib/bad\nname.program")

    def test_debian_control_text_validates_fields(self):
        text = debian_control_text(
            "omarchy-execute-ports", "0.9.0~rc.5-1", ["sed", "coreutils", "execute"]
        )
        self.assertIn("Package: omarchy-execute-ports\n", text)
        self.assertIn("Version: 0.9.0~rc.5-1\n", text)
        self.assertIn("Architecture: all\n", text)
        self.assertIn("Depends: coreutils, execute, sed\n", text)
        with self.assertRaises(ValueError):
            debian_control_text("Bad_Name", "1.0", ["execute"])
        with self.assertRaises(ValueError):
            debian_control_text("good-name", "bad version", ["execute"])

    def test_stage_debian_bundle_creates_tree_and_is_deterministic(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            programs = write_sample_bundle_programs(base / "src")
            out_a = base / "deb_a"
            out_b = base / "deb_b"
            info_a = stage_debian_bundle(
                out_a,
                "omarchy-execute-ports",
                "0.9.0~rc.5-1",
                programs,
                manifests_dir=ROOT / "manifests",
                runner=fake_runner(BUNDLE_DPKG_OUTPUT),
                exclude_provided=True,
            )
            stage_debian_bundle(
                out_b,
                "omarchy-execute-ports",
                "0.9.0~rc.5-1",
                programs,
                manifests_dir=ROOT / "manifests",
                runner=fake_runner(BUNDLE_DPKG_OUTPUT),
                exclude_provided=True,
            )
            self.assertEqual(info_a["depends"], ["coreutils", "execute", "sed"])
            control = (out_a / "DEBIAN/control").read_text(encoding="utf-8")
            self.assertIn("Depends: coreutils, execute, sed\n", control)
            shim_path = out_a / "usr/bin/omarchy-beta"
            self.assertTrue(shim_path.is_file())
            self.assertEqual(stat.S_IMODE(shim_path.stat().st_mode), 0o755)
            self.assertIn(
                "exec execute run '/usr/lib/omarchy-execute-ports/omarchy-beta.program' -- \"$@\"",
                shim_path.read_text(encoding="utf-8"),
            )
            prog_path = out_a / "usr/lib/omarchy-execute-ports/omarchy-beta.program"
            self.assertTrue(prog_path.is_file())
            self.assertEqual(stat.S_IMODE(prog_path.stat().st_mode), 0o644)
            files_a = sorted(
                p.relative_to(out_a).as_posix() for p in out_a.rglob("*") if p.is_file()
            )
            files_b = sorted(
                p.relative_to(out_b).as_posix() for p in out_b.rglob("*") if p.is_file()
            )
            self.assertEqual(files_a, files_b)
            for rel in files_a:
                self.assertEqual((out_a / rel).read_bytes(), (out_b / rel).read_bytes(), rel)

    def test_stage_debian_bundle_refuses_unresolved_and_writes_nothing(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            prog = base / "bad.program"
            prog.write_text('execute 1\nrun "omarchy-shell"\n', encoding="utf-8")
            out = base / "deb"
            with self.assertRaisesRegex(ValueError, "omarchy-shell"):
                stage_debian_bundle(
                    out,
                    "omarchy-execute-ports",
                    "0.9.0-1",
                    [prog],
                    manifests_dir=ROOT / "manifests",
                    runner=fake_runner(BUNDLE_DPKG_OUTPUT),
                )
            self.assertFalse(out.exists())

    def test_cli_bundle_and_deps_catalog_only(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            prog = base / "only_internal.program"
            prog.write_text(
                'execute 1\nrun text.default_if_empty with text "a" and default "b" as c\n',
                encoding="utf-8",
            )
            out_deb = base / "deb"
            out_aur = base / "aur"
            env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
            deps_run = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/package.py"),
                    "deps",
                    str(prog),
                    "--distro",
                    "arch",
                    "--catalog-only",
                    "--json",
                ],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
            deps_json = json.loads(deps_run.stdout)
            self.assertEqual(deps_json["internal"], ["text.default_if_empty"])
            self.assertEqual(deps_json["external_binaries"], [])
            self.assertEqual(deps_json["unresolved"], [])

            subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/package.py"),
                    "bundle",
                    "--out",
                    str(out_deb),
                    "--name",
                    "internal-only",
                    "--version",
                    "1.0.0-1",
                    str(prog),
                ],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertIn(
                "Depends: execute\n",
                (out_deb / "DEBIAN/control").read_text(encoding="utf-8"),
            )

            aur_cmd = [
                sys.executable,
                str(ROOT / "tools/aur.py"),
                "bundle",
                "--out",
                str(out_aur),
                "--name",
                "internal-only",
                "--version",
                "1.0.0",
                str(prog),
            ]
            if shutil.which("makepkg") is not None:
                aur_cmd.append("--verify-makepkg")
            subprocess.run(
                aur_cmd,
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertIn(
                "depends=('execute')\n",
                (out_aur / "PKGBUILD").read_text(encoding="utf-8"),
            )
            self.assertTrue((out_aur / ".SRCINFO").is_file())


if __name__ == "__main__":
    unittest.main()
