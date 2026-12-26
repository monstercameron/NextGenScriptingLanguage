"""Tests for tools/applet_docs.py. Run with: python3 -m unittest -v tools/test_applet_docs.py"""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import applet_docs as gen  # noqa: E402

REPO = gen.ROOT

WAVE_PREFIXES = (
    "http.",
    "inhibit.",
    "dbus.",
    "gsettings.",
    "systemd.",
    "apt.",
    "snap.",
    "sudo.",
    "omarchy.shell.",
    "lua.",
    "log.",
    "i18n.",
    "state.",
    "proc.",
)


def entry(page: str, name: str) -> str:
    """Return the text of one applet section from a rendered page."""
    start = page.index(f"### `{name}`")
    end = page.find("\n### `", start + 1)
    return page[start:] if end == -1 else page[start:end]


def manifest(name: str, **overrides) -> dict:
    data = {
        "name": name,
        "description": f"Description of {name}.",
        "binary": "@execute-applet",
        "accepts_stdin": False,
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "in_process",
            "lifecycle": {"kind": "oneshot"},
            "capabilities": ["filesystem.read"],
            "effects": ["filesystem.read"],
        },
    }
    data.update(overrides)
    return data


class CommittedDocsTests(unittest.TestCase):
    def test_committed_outputs_match_manifests(self):
        expected = gen.expected_outputs(REPO, per_applet=True)
        for rel, content in sorted(expected.items()):
            path = REPO / rel
            self.assertTrue(path.is_file(), f"missing generated file: {rel.as_posix()}")
            actual = path.read_bytes().decode("utf-8").replace("\r\n", "\n")
            self.assertEqual(
                actual,
                content,
                f"{rel.as_posix()} is stale; run python3 tools/applet_docs.py",
            )
        orphans = gen._find_orphans(REPO, expected, per_applet=True)
        self.assertEqual(orphans, [], f"orphan generated files found: {orphans}")

    def test_check_cli_passes_on_repo(self):
        quiet = io.StringIO()
        with contextlib.redirect_stdout(quiet), contextlib.redirect_stderr(quiet):
            self.assertEqual(gen.main(["--root", str(REPO), "--check"]), 0)

    def test_every_manifest_has_entry_and_per_applet_page(self):
        entries = gen.load_manifest_entries(REPO / "manifests")
        names = [app["name"] for _, app in entries]
        self.assertEqual(len(names), len(set(names)))
        self.assertGreater(len(names), 300)

        outputs = gen.expected_outputs(REPO, per_applet=True)
        core_page = outputs[gen.PAGE]
        non_core_page = outputs[gen.NON_CORE_PAGE]
        index_page = outputs[gen.INDEX_PAGE]

        for fn, app in entries:
            name = app["name"]
            if gen.is_core_manifest(fn):
                self.assertEqual(core_page.count(f"### `{name}`"), 1, name)
            else:
                self.assertEqual(non_core_page.count(f"### `{name}`"), 1, name)
            self.assertIn(f"by-name/{name}.md", index_page)
            per_page_path = gen.BY_NAME_DIR / f"{name}.md"
            self.assertIn(per_page_path, outputs)
            self.assertIn(f"# `{name}`", outputs[per_page_path])

    def test_wave_5_to_9_namespaces_present(self):
        names = {app["name"] for app in gen.load_manifests(REPO / "manifests")}
        outputs = gen.expected_outputs(REPO, per_applet=True)
        index_page = outputs[gen.INDEX_PAGE]
        for prefix in WAVE_PREFIXES:
            matched = sorted(n for n in names if n.startswith(prefix))
            self.assertGreater(len(matched), 0, f"missing namespace prefix {prefix}")
            for name in matched:
                self.assertIn(f"by-name/{name}.md", index_page)
                self.assertIn(gen.BY_NAME_DIR / f"{name}.md", outputs)

    def test_exec_which_entry_lists_capability_parameters_and_effects(self):
        page = gen.render_page(gen.load_manifests(REPO / "manifests", gen.CORE_MANIFEST_GLOB))
        section = entry(page, "exec.which")
        self.assertIn("- Capabilities: `filesystem.read`", section)
        self.assertIn("- Effects: `filesystem.read`", section)
        self.assertIn("- Reversibility: not declared", section)
        self.assertIn("| `name` | string | no | — |", section)
        self.assertIn("| `names` | list of string | no | — |", section)
        self.assertIn("| `path` | string | no | — |", section)
        self.assertIn('run exec.which with name "execute" and path "" as result', section)

    def test_generation_is_deterministic(self):
        first = gen.expected_outputs(REPO, per_applet=True)
        second = gen.expected_outputs(REPO, per_applet=True)
        self.assertEqual(first, second)


class RenderAndCheckTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.manifests = self.root / "manifests"
        self.manifests.mkdir()

    def tearDown(self):
        self._tmp.cleanup()

    def write(self, filename: str, data: dict) -> None:
        (self.manifests / filename).write_text(json.dumps(data), encoding="utf-8")

    def render_all(self) -> str:
        return gen.render_page(gen.load_manifests(self.manifests))

    def test_editing_a_manifest_changes_its_entry(self):
        self.write("core.fs_demo.json", manifest("fs.demo"))
        before = self.render_all()
        self.assertIn("Description of fs.demo.", before)

        self.write("core.fs_demo.json", manifest("fs.demo", description="Now described differently."))
        after = self.render_all()
        self.assertIn("Now described differently.", after)
        self.assertNotIn("Description of fs.demo.", after)

    def test_required_default_enum_constraints_and_list_types_render(self):
        self.write(
            "core.text_demo.json",
            manifest(
                "text.demo",
                phrases=["demo text"],
                parameters={
                    "from": {"type": "path", "required": True, "description": "Source."},
                    "comment": {
                        "type": "string",
                        "enum": ["#", "//"],
                        "default": "#",
                        "description": "Comment marker.",
                    },
                    "files": {
                        "type": "list",
                        "items": "string",
                        "min_items": 1,
                        "description": "Names.",
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "default": 1000,
                        "description": "Timeout.",
                    },
                },
                contract={
                    "version": 1,
                    "backend": "in_process",
                    "lifecycle": {"kind": "oneshot"},
                    "capabilities": ["filesystem.read"],
                    "effects": ["filesystem.read"],
                    "reversibility": "reversible",
                },
            ),
        )
        section = entry(self.render_all(), "text.demo")
        self.assertIn('Phrases: "demo text"', section)
        self.assertIn("- Reversibility: `reversible`", section)
        self.assertIn("| `from` | path | yes | — | Source. |", section)
        self.assertIn("| `comment` | string, one of `#`, `//` | no | `#` | Comment marker. |", section)
        self.assertIn("| `files` | list of string (min 1 items) | no | — | Names. |", section)
        self.assertIn("| `timeout_ms` | integer (1..5000) | no | `1000` | Timeout. |", section)

    def test_pipe_and_newline_in_description_are_escaped(self):
        self.write(
            "core.text_pipe.json",
            manifest(
                "text.pipe",
                parameters={"value": {"type": "string", "description": "a | b\nc"}},
            ),
        )
        section = entry(self.render_all(), "text.pipe")
        self.assertIn("| `value` | string | no | — | a \\| b c |", section)

    def test_applet_without_example_says_so(self):
        self.write("core.text_plain.json", manifest("text.plain"))
        section = entry(self.render_all(), "text.plain")
        self.assertIn("No example is declared in the manifest.", section)
        self.assertIn("This applet takes no parameters.", section)

    def test_manifest_without_contract_renders_cleanly(self):
        self.write(
            "cd.json",
            {
                "name": "cd",
                "description": "Change directory.",
                "binary": "cd",
                "builtin": "cd",
                "parameters": {"path": {"type": "string", "required": True}},
                "arguments": [{"parameter": "path"}],
            },
        )
        outputs = gen.expected_outputs(self.root, per_applet=True)
        non_core = outputs[gen.NON_CORE_PAGE]
        page = outputs[gen.BY_NAME_DIR / "cd.md"]
        self.assertIn("### `cd`", non_core)
        self.assertIn("- Builtin: `cd`", non_core)
        self.assertIn("# `cd`", page)
        self.assertIn("[non-core reference](../non-core.md#cd)", page)

    def test_core_and_non_core_split_and_per_applet_pages(self):
        self.write("core.text_plain.json", manifest("text.plain"))
        self.write("other.thing.json", manifest("other.thing"))
        outputs = gen.expected_outputs(self.root, per_applet=True)
        self.assertIn("### `text.plain`", outputs[gen.PAGE])
        self.assertNotIn("other.thing", outputs[gen.PAGE])
        self.assertIn("### `other.thing`", outputs[gen.NON_CORE_PAGE])
        self.assertNotIn("text.plain", outputs[gen.NON_CORE_PAGE])
        self.assertIn(gen.BY_NAME_DIR / "text.plain.md", outputs)
        self.assertIn(gen.BY_NAME_DIR / "other.thing.md", outputs)
        self.assertIn("by-name/text.plain.md", outputs[gen.INDEX_PAGE])
        self.assertIn("by-name/other.thing.md", outputs[gen.INDEX_PAGE])

    def test_no_per_applet_flag_omits_by_name_dir(self):
        self.write("core.text_plain.json", manifest("text.plain"))
        quiet = io.StringIO()
        with contextlib.redirect_stdout(quiet), contextlib.redirect_stderr(quiet):
            self.assertEqual(gen.main(["--root", str(self.root), "--no-per-applet"]), 0)
            self.assertEqual(
                gen.main(["--root", str(self.root), "--no-per-applet", "--check"]), 0
            )
        self.assertTrue((self.root / gen.INDEX_PAGE).is_file())
        self.assertTrue((self.root / gen.PAGE).is_file())
        self.assertTrue((self.root / gen.NON_CORE_PAGE).is_file())
        self.assertFalse((self.root / gen.BY_NAME_DIR).exists())
        self.assertNotIn("by-name/", (self.root / gen.INDEX_PAGE).read_text(encoding="utf-8"))

    def test_check_mode_fails_on_stale_missing_and_orphan_pages(self):
        self.write("core.text_plain.json", manifest("text.plain"))
        quiet = io.StringIO()
        with contextlib.redirect_stdout(quiet), contextlib.redirect_stderr(quiet):
            # Missing outputs fail
            self.assertEqual(gen.main(["--root", str(self.root), "--check"]), 1)
            # Generate and verify pass
            self.assertEqual(gen.main(["--root", str(self.root)]), 0)
            self.assertEqual(gen.main(["--root", str(self.root), "--check"]), 0)

            # Mutating core.md fails
            target = self.root / gen.PAGE
            target.write_text("stale\n", encoding="utf-8")
            self.assertEqual(gen.main(["--root", str(self.root), "--check"]), 1)

            # Regenerate and mutate a per-applet page
            self.assertEqual(gen.main(["--root", str(self.root)]), 0)
            per_page = self.root / gen.BY_NAME_DIR / "text.plain.md"
            per_page.write_text("drifted\n", encoding="utf-8")
            self.assertEqual(gen.main(["--root", str(self.root), "--check"]), 1)

            # Regenerate, add an orphan page, verify failure, then regenerate removes orphan
            self.assertEqual(gen.main(["--root", str(self.root)]), 0)
            orphan = self.root / gen.BY_NAME_DIR / "deleted.applet.md"
            orphan.write_text("old\n", encoding="utf-8")
            self.assertEqual(gen.main(["--root", str(self.root), "--check"]), 1)
            self.assertEqual(gen.main(["--root", str(self.root)]), 0)
            self.assertFalse(orphan.exists())
            self.assertEqual(gen.main(["--root", str(self.root), "--check"]), 0)


if __name__ == "__main__":
    unittest.main()
