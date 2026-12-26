# Omarchy Demonstration Branch Checklist

Use this checklist when preparing an isolated, reversible demonstration branch in
[`omacom/omarchy`](https://github.com/omacom/omarchy) (Phase 2 of
[`docs/omarchy-upstream-rfc.md`](../../docs/omarchy-upstream-rfc.md)).

## 1. Pin baseline and provenance

- [ ] Pin the upstream Omarchy base commit: `v4.0.4` (`c668141e9c42b13c80c9ca4ea108e11708c5e8a5`), or update [`docs/omarchy-inventory.json`](../../docs/omarchy-inventory.json) explicitly if rebasing onto a newer tag.
- [ ] Pin a tagged Execute release (do **not** track untagged `main`) and record its `SHA256SUMS`, Sigstore bundle or build provenance, and `execute --version` output.
- [ ] Verify the binary SHA-256 and helper sidecars (`execute-model.sha256`, `execute-applet.sha256`) match the pinned release.
- [ ] Branch from the pinned commit on a dedicated branch name (for example `feat/execute-opt-in`).

## 2. Enforce scope and coexistence boundaries

- [ ] Keep all Bash originals intact as reference oracles or under clean rollback control.
- [ ] Select only 5–10 **non-sourced, non-privileged leaf commands** for the initial pilot.
- [ ] Exclude all `install/` leaves and every `bin/` command with sourcing behavior (15 commands show lexical `sourcing` signal in the pinned `v4.0.4` inventory).
- [ ] Exclude `omarchy-hook`, `omarchy-migrate`, and `bin/omarchy` dispatcher rewrites from the pilot.
- [ ] Exclude commands requiring `sudo` or package mutation (`pacman`, `paru`, `yay`) from the pilot.
- [ ] Confirm no pilot command relies on Bash `exec` PID replacement without using `hand over` and explicit verification.
- [ ] Preserve upstream MIT license headers alongside ported command files.

## 3. Wire opt-in shims and metadata

- [ ] Validate every pilot `.program` file with `execute check`, `execute explain`, and `execute run --what-if`.
- [ ] Review generated `# omarchy:` metadata headers with `execute help FILE --format omarchy-metadata` and confirm parity with upstream's command metadata expectations.
- [ ] Generate managed stubs with `execute shim install` using an explicit `--manifest-dir`, `--confirm` fingerprint where applicable, and absolute program path.
- [ ] Verify every generated stub passes `execute shim verify --json` (valid `Execute-Shim-SHA256` body digest, mode `0755`, no foreign files overwritten).
- [ ] Test stub invocation under a minimal environment (`env -i PATH=/usr/bin:/bin`) to confirm `execute` is resolvable from `PATH`.

## 4. Automated non-graphical verification

- [ ] Run `python3 tests/omarchy_interfaces.py` against fake `PATH` backends and record exact results.
- [ ] Run `python3 tools/port_compare.py --binary <execute>` over all pilot ports and confirm byte-for-byte parity on exit status, stdout, stderr, fake-call log, and final file tree.
- [ ] Run `python3 tools/omarchy_port_report.py --checkout <omarchy-checkout> --markdown <report.md>` to replace the fixture-only 10-script snapshot with full 444-command coverage data.
- [ ] Run upstream Omarchy's non-graphical test suite on the demonstration branch with zero new failures.
- [ ] Confirm `sample-150.json` status is reported honestly (currently 30 / 150 ports; Phase 3 gate is **not** yet met).

## 5. Disposable Arch/Omarchy VM desktop verification

- [ ] Provision a disposable Arch/Omarchy VM (never run unverified ports against a primary desktop session).
- [ ] Verify active Wayland/Hyprland session startup and confirm the current Quickshell exit-255 IPC-readiness blocker is resolved before marking desktop acceptance passed.
- [ ] Exercise every pilot command interactively (success path, missing argument, failing backend, cancellation).
- [ ] Verify D-Bus, notifications, window toggles, and daemon/listener teardown leave no orphaned processes.
- [ ] Verify clean rollback inside the VM restores original Bash behavior without restarting the session or touching `~/.config/omarchy/`.

## 6. Package verification (clean chroot)

- [ ] Confirm [`packaging/omarchy-opt-in/PKGBUILD`](PKGBUILD) builds in a clean Arch chroot (`extra-x86_64-build`) with real SHA-256 checksums (no `SKIP`).
- [ ] Run `namcap PKGBUILD execute-omarchy-*.pkg.tar.zst` and fix any errors or packaging warnings.
- [ ] Inspect `pacman -Qlp execute-omarchy-*.pkg.tar.zst` to confirm all files stay under `/usr/share/execute-omarchy/` and `/usr/share/licenses/execute-omarchy/`.
- [ ] Test `pacman -U` followed by `pacman -R execute-omarchy` and confirm zero conflicts with `omarchy`, `bash`, `execute`, or `execute-bin`.

## 7. Upstream PR hygiene and rollback

- [ ] Include a summary table clearly separating **measured passes**, **fake-backend-only checks**, **pending/blocked checks**, and **out-of-scope items**.
- [ ] Document the exact one-step rollback: `execute shim uninstall --out <dir>` and `git revert <commit-range>` (or `sudo pacman -R execute-omarchy`).
- [ ] Link [`docs/omarchy-upstream-rfc.md`](../../docs/omarchy-upstream-rfc.md), [`docs/production-readiness.md`](../../docs/production-readiness.md), and [`docs/threat-model.md`](../../docs/threat-model.md) in the PR description.
