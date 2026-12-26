#!/usr/bin/env python3
"""Test install, upgrade, uninstall, and optional --purge lifecycle across profiles.

Stdlib-only harness covering Arch, Ubuntu, Debian, Fedora, and tarball install
layouts. Verifies binary installation, helper sidecar integrity, version checks,
per-user state/config preservation across upgrades, checkpoint journal version
compatibility, clean removal of installed package files, and safe --purge
cleanup of documented per-user state paths (see packaging/USER_STATE.md).
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
from typing import Any, Iterable, Sequence

SCHEMA = "execute.install_lifecycle/1"
CORE_BINARIES = ("execute", "execute-model", "execute-applet")
HELPER_BINARIES = ("execute-model", "execute-applet")
CORE_REQUIRED_FILES = ("manifests/printf.json",)
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")

CHECKPOINT_PROGRAM_MIN_VERSION = 1
CHECKPOINT_PROGRAM_MAX_VERSION = 6
CHECKPOINT_GRAPH_MIN_VERSION = 5
CHECKPOINT_GRAPH_MAX_VERSION = 6

# Matches pinned Arch base image in .github/workflows/packages.yml and tools/arch_test.sh.
ARCH_PINNED_IMAGE = (
    "archlinux:base-20261101.0.620205"
    "@sha256:ece6c971fec3c532fd508bce299a446deaf469feecbfe7c353e995bc1a5e7bba"
)

SYSTEM_EXTRAS_MAP: tuple[tuple[str, str], ...] = (
    ("completions/execute.bash", "usr/share/bash-completion/completions/execute"),
    ("completions/_execute", "usr/share/zsh/site-functions/_execute"),
    ("completions/execute.fish", "usr/share/fish/vendor_completions.d/execute.fish"),
    ("man/execute.1", "usr/share/man/man1/execute.1"),
    (
        "editors/vscode/syntaxes/execute.tmLanguage.json",
        "usr/share/execute/editors/vscode/syntaxes/execute.tmLanguage.json",
    ),
    (
        "editors/vscode/language-configuration.json",
        "usr/share/execute/editors/vscode/language-configuration.json",
    ),
    ("docs/language.md", "usr/share/execute/docs/language.md"),
    ("docs/grammar.md", "usr/share/execute/docs/grammar.md"),
    ("docs/windows.md", "usr/share/execute/docs/windows.md"),
    ("docs/releases.md", "usr/share/execute/docs/releases.md"),
    ("README.md", "usr/share/execute/README.md"),
    ("LICENSE", "usr/share/execute/LICENSE"),
)

TARBALL_EXTRAS_MAP: tuple[tuple[str, str], ...] = tuple(
    (src, src) for src, _ in SYSTEM_EXTRAS_MAP
)


@dataclass(frozen=True)
class Profile:
    """Filesystem install layout for a distribution or archive target."""

    name: str
    system_layout: bool
    package_format: str
    package_manager: str
    bin_rel: str
    manifests_rel: str
    extras_map: tuple[tuple[str, str], ...]


@dataclass(frozen=True)
class DistroTarget:
    """Container matrix definition for a supported distribution target."""

    name: str
    profile: str
    image: str
    pinned: bool
    install_cmd: str
    upgrade_cmd: str
    remove_cmd: str
    purge_cmd: str


PROFILES: dict[str, Profile] = {
    "arch": Profile(
        name="arch",
        system_layout=True,
        package_format="pkg.tar.zst",
        package_manager="pacman",
        bin_rel="usr/bin",
        manifests_rel="usr/share/execute/manifests",
        extras_map=SYSTEM_EXTRAS_MAP,
    ),
    "ubuntu": Profile(
        name="ubuntu",
        system_layout=True,
        package_format="deb",
        package_manager="apt",
        bin_rel="usr/bin",
        manifests_rel="usr/share/execute/manifests",
        extras_map=SYSTEM_EXTRAS_MAP,
    ),
    "debian": Profile(
        name="debian",
        system_layout=True,
        package_format="deb",
        package_manager="apt",
        bin_rel="usr/bin",
        manifests_rel="usr/share/execute/manifests",
        extras_map=SYSTEM_EXTRAS_MAP,
    ),
    "fedora": Profile(
        name="fedora",
        system_layout=True,
        package_format="rpm",
        package_manager="dnf",
        bin_rel="usr/bin",
        manifests_rel="usr/share/execute/manifests",
        extras_map=SYSTEM_EXTRAS_MAP,
    ),
    "tarball": Profile(
        name="tarball",
        system_layout=False,
        package_format="tar.gz",
        package_manager="tar",
        bin_rel="bin",
        manifests_rel="manifests",
        extras_map=TARBALL_EXTRAS_MAP,
    ),
}

DISTRO_MATRIX: dict[str, DistroTarget] = {
    "arch": DistroTarget(
        name="arch",
        profile="arch",
        image=ARCH_PINNED_IMAGE,
        pinned=True,
        install_cmd="pacman -U --noconfirm /pkg/old/execute-bin-*.pkg.tar.*",
        upgrade_cmd="pacman -U --noconfirm /pkg/new/execute-bin-*.pkg.tar.*",
        remove_cmd="pacman -Rns --noconfirm execute-bin",
        purge_cmd='rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "ubuntu-22.04": DistroTarget(
        name="ubuntu-22.04",
        profile="ubuntu",
        image="ubuntu:22.04",
        pinned=False,
        install_cmd="apt-get install -y /pkg/old/execute_*_amd64.deb",
        upgrade_cmd="apt-get install -y /pkg/new/execute_*_amd64.deb",
        remove_cmd="apt-get remove -y execute",
        purge_cmd='apt-get purge -y execute && rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "ubuntu-24.04": DistroTarget(
        name="ubuntu-24.04",
        profile="ubuntu",
        image="ubuntu:24.04",
        pinned=False,
        install_cmd="apt-get install -y /pkg/old/execute_*_amd64.deb",
        upgrade_cmd="apt-get install -y /pkg/new/execute_*_amd64.deb",
        remove_cmd="apt-get remove -y execute",
        purge_cmd='apt-get purge -y execute && rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "ubuntu-26.04": DistroTarget(
        name="ubuntu-26.04",
        profile="ubuntu",
        image="ubuntu:26.04",
        pinned=False,
        install_cmd="apt-get install -y /pkg/old/execute_*_amd64.deb",
        upgrade_cmd="apt-get install -y /pkg/new/execute_*_amd64.deb",
        remove_cmd="apt-get remove -y execute",
        purge_cmd='apt-get purge -y execute && rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "debian-12": DistroTarget(
        name="debian-12",
        profile="debian",
        image="debian:12",
        pinned=False,
        install_cmd="apt-get install -y /pkg/old/execute_*_amd64.deb",
        upgrade_cmd="apt-get install -y /pkg/new/execute_*_amd64.deb",
        remove_cmd="apt-get remove -y execute",
        purge_cmd='apt-get purge -y execute && rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "debian-13": DistroTarget(
        name="debian-13",
        profile="debian",
        image="debian:13",
        pinned=False,
        install_cmd="apt-get install -y /pkg/old/execute_*_amd64.deb",
        upgrade_cmd="apt-get install -y /pkg/new/execute_*_amd64.deb",
        remove_cmd="apt-get remove -y execute",
        purge_cmd='apt-get purge -y execute && rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "fedora": DistroTarget(
        name="fedora",
        profile="fedora",
        image="fedora:latest",
        pinned=False,
        install_cmd="dnf install -y /pkg/old/execute-*.x86_64.rpm",
        upgrade_cmd="dnf upgrade -y /pkg/new/execute-*.x86_64.rpm",
        remove_cmd="dnf remove -y execute",
        purge_cmd='rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
    "tarball": DistroTarget(
        name="tarball",
        profile="tarball",
        image="host",
        pinned=False,
        install_cmd="tar -xzf execute-OLD-linux-x64.tar.gz -C /opt",
        upgrade_cmd="rm -rf /opt/execute-OLD && tar -xzf execute-NEW-linux-x64.tar.gz -C /opt",
        remove_cmd="rm -rf /opt/execute-NEW",
        purge_cmd='rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute" "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"',
    ),
}


class LifecycleError(RuntimeError):
    """Raised when an install, upgrade, uninstall, or purge invariant fails."""


def validate_semver(value: str) -> str:
    """Validate a strict SemVer string without build metadata."""
    match = SEMVER_RE.fullmatch(value)
    if not match:
        raise ValueError(f"invalid SemVer version: {value!r}")
    prerelease = match.group(4)
    if prerelease and any(
        part.isdigit() and len(part) > 1 and part.startswith("0")
        for part in prerelease.split(".")
    ):
        raise ValueError(f"leading zero in numeric prerelease identifier: {value!r}")
    return value


def list_profiles() -> list[str]:
    """Return supported profile names in canonical order."""
    return list(PROFILES.keys())


def get_profile(name: str) -> Profile:
    """Look up a profile by name, raising ValueError if unsupported."""
    if name not in PROFILES:
        supported = ", ".join(PROFILES)
        raise ValueError(f"unknown profile {name!r}; expected one of: {supported}")
    return PROFILES[name]


def get_distro_target(name: str) -> DistroTarget:
    """Look up a container matrix entry by distro name."""
    if name not in DISTRO_MATRIX:
        supported = ", ".join(DISTRO_MATRIX)
        raise ValueError(f"unknown distro target {name!r}; expected one of: {supported}")
    return DISTRO_MATRIX[name]


def build_lifecycle_plan(distro_name: str) -> dict[str, Any]:
    """Return the documented lifecycle command plan for a distro target."""
    target = get_distro_target(distro_name)
    profile = get_profile(target.profile)
    return {
        "schema": SCHEMA,
        "distro": target.name,
        "profile": profile.name,
        "image": target.image,
        "pinned": target.pinned,
        "package_format": profile.package_format,
        "package_manager": profile.package_manager,
        "install_layout": {
            "bin_dir": "/" + profile.bin_rel if profile.system_layout else profile.bin_rel,
            "manifests_dir": (
                "/" + profile.manifests_rel
                if profile.system_layout
                else profile.manifests_rel
            ),
        },
        "commands": {
            "install": target.install_cmd,
            "upgrade": target.upgrade_cmd,
            "remove": target.remove_cmd,
            "purge": target.purge_cmd,
        },
        "user_state_paths": [
            "${XDG_STATE_HOME:-$HOME/.local/state}/execute",
            "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)",
            "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)",
        ],
    }


def _validate_relpath(relpath: str, label: str = "path") -> str:
    parts = PurePosixPath(relpath).parts
    if (
        not relpath
        or not parts
        or relpath.startswith("/")
        or "\\" in relpath
        or ":" in relpath
        or ".." in parts
        or "." in parts
    ):
        raise LifecycleError(f"unsafe relative {label}: {relpath!r}")
    return PurePosixPath(*parts).as_posix()


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _verify_no_symlink_components(base: Path, target: Path) -> None:
    rel = target.relative_to(base)
    current = base
    if current.is_symlink():
        raise LifecycleError(f"refusing symlink root: {current}")
    for part in rel.parts:
        current = current / part
        if current.is_symlink():
            raise LifecycleError(f"refusing symlink component: {current}")


def _copy_atomic(src: Path, dest: Path, mode: int) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{dest.name}.", dir=str(dest.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as out_handle, src.open("rb") as in_handle:
            shutil.copyfileobj(in_handle, out_handle)
        os.chmod(tmp_path, mode)
        os.replace(tmp_path, dest)
    except Exception:
        if tmp_path.exists():
            tmp_path.unlink()
        raise


def extract_archive(archive_path: Path, dest_dir: Path) -> Path:
    """Safely extract a .tar.gz release archive and return its single root dir."""
    if not archive_path.is_file():
        raise LifecycleError(f"archive does not exist: {archive_path}")
    dest_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive_path, mode="r:*") as archive:
        for member in archive.getmembers():
            _validate_relpath(member.name, "archive member")
            if not (member.isfile() or member.isdir()):
                raise LifecycleError(
                    f"archive special file or symlink is not permitted: {member.name!r}"
                )
        extract_kwargs: dict[str, Any] = {}
        if hasattr(tarfile, "data_filter"):
            extract_kwargs["filter"] = "data"
        archive.extractall(dest_dir, **extract_kwargs)
    roots = sorted(dest_dir.iterdir())
    if len(roots) != 1 or not roots[0].is_dir() or roots[0].is_symlink():
        raise LifecycleError(
            f"expected exactly one top-level directory in {archive_path}"
        )
    return roots[0]


def _detect_payload_layout(payload_root: Path) -> bool:
    """Return True if payload_root uses system layout (usr/bin), False for archive."""
    if (payload_root / "usr" / "bin").is_dir():
        return True
    if (payload_root / "bin").is_dir():
        return False
    raise LifecycleError(
        f"payload {payload_root} has neither bin/ nor usr/bin/ directory"
    )


def _collect_payload_files(
    payload_root: Path, profile: Profile, *, require_extras: bool
) -> tuple[list[tuple[Path, str, int]], list[str]]:
    """Map payload files into (src_path, dest_rel, mode) tuples for a profile."""
    src_is_system = _detect_payload_layout(payload_root)
    src_bin = payload_root / ("usr/bin" if src_is_system else "bin")
    src_manifests = payload_root / (
        "usr/share/execute/manifests" if src_is_system else "manifests"
    )
    if not src_manifests.is_dir():
        raise LifecycleError(f"missing manifests directory in payload: {src_manifests}")

    entries: list[tuple[Path, str, int]] = []
    sidecars_verified: list[str] = []

    for binary in CORE_BINARIES:
        src_path = src_bin / binary
        if src_path.is_symlink() or not src_path.is_file():
            raise LifecycleError(f"missing required binary: {src_path}")
        dest_rel = _validate_relpath(f"{profile.bin_rel}/{binary}", "binary destination")
        entries.append((src_path, dest_rel, 0o755))

        if binary in HELPER_BINARIES:
            sidecar_src = src_bin / f"{binary}.sha256"
            if sidecar_src.exists():
                if sidecar_src.is_symlink() or not sidecar_src.is_file():
                    raise LifecycleError(f"invalid helper sidecar: {sidecar_src}")
                tokens = sidecar_src.read_text(encoding="utf-8").strip().split()
                if not tokens or not HEX64_RE.fullmatch(tokens[0]):
                    raise LifecycleError(f"malformed helper sidecar: {sidecar_src}")
                actual_digest = _sha256_file(src_path)
                if tokens[0] != actual_digest:
                    raise LifecycleError(
                        f"helper sidecar mismatch for {binary}: "
                        f"expected {tokens[0]}, got {actual_digest}"
                    )
                sidecar_dest = _validate_relpath(
                    f"{profile.bin_rel}/{binary}.sha256", "sidecar destination"
                )
                entries.append((sidecar_src, sidecar_dest, 0o644))
                sidecars_verified.append(binary)

    manifest_files = sorted(
        p for p in src_manifests.rglob("*") if p.is_file() or p.is_symlink()
    )
    for manifest_path in manifest_files:
        if manifest_path.is_symlink():
            raise LifecycleError(f"refusing symlink manifest: {manifest_path}")
        rel_in_manifests = manifest_path.relative_to(src_manifests).as_posix()
        dest_rel = _validate_relpath(
            f"{profile.manifests_rel}/{rel_in_manifests}", "manifest destination"
        )
        entries.append((manifest_path, dest_rel, 0o644))

    for req_rel in CORE_REQUIRED_FILES:
        if not (payload_root / ("usr/share/execute/" + req_rel if src_is_system else req_rel)).is_file():
            raise LifecycleError(f"missing required catalog file: {req_rel}")

    src_extras_lookup = (
        {arch_rel: sys_rel for arch_rel, sys_rel in SYSTEM_EXTRAS_MAP}
        if src_is_system
        else {arch_rel: arch_rel for arch_rel, _ in TARBALL_EXTRAS_MAP}
    )
    for arch_rel, dest_rel_raw in profile.extras_map:
        src_rel = src_extras_lookup[arch_rel]
        src_path = payload_root / src_rel
        if src_path.is_symlink():
            raise LifecycleError(f"refusing symlink extra file: {src_path}")
        if src_path.is_file():
            dest_rel = _validate_relpath(dest_rel_raw, "extra destination")
            entries.append((src_path, dest_rel, 0o644))
        elif require_extras:
            raise LifecycleError(f"missing required package extra: {src_rel}")

    return entries, sidecars_verified


def install_payload(
    payload_root: Path,
    install_root: Path,
    profile: Profile,
    *,
    require_extras: bool = False,
    previous_files: Iterable[str] | None = None,
) -> dict[str, Any]:
    """Install or upgrade a payload into install_root using profile layout."""
    if install_root.is_symlink():
        raise LifecycleError(f"refusing symlink install root: {install_root}")
    install_root.mkdir(parents=True, exist_ok=True)
    entries, sidecars_verified = _collect_payload_files(
        payload_root, profile, require_extras=require_extras
    )
    new_relpaths = {dest_rel for _, dest_rel, _ in entries}

    removed_stale: list[str] = []
    if previous_files is not None:
        for old_rel in sorted(set(previous_files) - new_relpaths):
            safe_rel = _validate_relpath(old_rel, "stale file")
            old_path = install_root / safe_rel
            _verify_no_symlink_components(install_root, old_path)
            if old_path.is_file():
                old_path.unlink()
                removed_stale.append(safe_rel)

    for src_path, dest_rel, mode in entries:
        dest_path = install_root / dest_rel
        _verify_no_symlink_components(install_root, dest_path)
        _copy_atomic(src_path, dest_path, mode)

    return {
        "ok": True,
        "installed_files": sorted(new_relpaths),
        "removed_stale": removed_stale,
        "sidecars_verified": sidecars_verified,
        "bin_dir": str(install_root / profile.bin_rel),
        "manifests_dir": str(install_root / profile.manifests_rel),
    }


def check_versions(
    install_root: Path, profile: Profile, expected_version: str
) -> dict[str, Any]:
    """Run --version on all installed binaries and confirm exact match."""
    validate_semver(expected_version)
    versions: dict[str, str] = {}
    errors: list[str] = []
    bin_dir = install_root / profile.bin_rel

    for binary in CORE_BINARIES:
        exe = bin_dir / binary
        expected_line = f"{binary} {expected_version}"
        if exe.is_symlink() or not exe.is_file():
            errors.append(f"missing installed binary: {exe}")
            continue
        try:
            proc = subprocess.run(
                [str(exe), "--version"],
                capture_output=True,
                text=True,
                timeout=20,
                check=False,
            )
        except OSError as exc:
            errors.append(f"failed executing {exe} --version: {exc}")
            continue
        if proc.returncode != 0:
            errors.append(
                f"{binary} --version exited {proc.returncode}: {proc.stderr.strip()}"
            )
            continue
        reported = proc.stdout.strip()
        versions[binary] = reported
        if reported != expected_line:
            errors.append(
                f"{binary} --version mismatch: expected {expected_line!r}, got {reported!r}"
            )

    return {"ok": not errors, "versions": versions, "errors": errors}


def default_user_state_targets(
    home_dir: Path,
    runtime_dir: Path,
    *,
    xdg_state_home: Path | None = None,
    uid: int | None = None,
    checkpoint_dir: Path | None = None,
    cache_dir: Path | None = None,
    run_parts_state_dir: Path | None = None,
) -> list[Path]:
    """Return documented Execute-owned per-user state paths (USER_STATE.md)."""
    effective_uid = os.getuid() if uid is None else uid
    state_base = xdg_state_home if xdg_state_home is not None else home_dir / ".local/state"
    targets = [
        state_base / "execute",
        runtime_dir / f"execute-{effective_uid}",
        runtime_dir / f"execute-locks-{effective_uid}",
    ]
    for opt in (checkpoint_dir, cache_dir, run_parts_state_dir):
        if opt is not None:
            targets.append(opt)
    return targets


def seed_user_state(
    home_dir: Path,
    runtime_dir: Path,
    *,
    xdg_state_home: Path | None = None,
    uid: int | None = None,
    checkpoint_dir: Path | None = None,
    cache_dir: Path | None = None,
    run_parts_state_dir: Path | None = None,
) -> dict[str, Any]:
    """Populate realistic per-user state for upgrade-preservation and purge checks."""
    effective_uid = os.getuid() if uid is None else uid
    state_base = xdg_state_home if xdg_state_home is not None else home_dir / ".local/state"
    execute_state = state_base / "execute"
    for sub in ("flags", "values", "debounce"):
        d = execute_state / sub
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)
    os.chmod(execute_state, 0o700)

    key_file = execute_state / "what-if.key"
    key_file.write_bytes(bytes(range(32)))
    os.chmod(key_file, 0o600)

    flag_file = execute_state / "flags" / "theme-enabled"
    flag_file.write_bytes(b"")
    os.chmod(flag_file, 0o600)

    val_file = execute_state / "values" / "profile"
    val_file.write_text("default\n", encoding="utf-8")
    os.chmod(val_file, 0o600)

    debounce_file = execute_state / "debounce" / "notify"
    debounce_file.write_text("1700000000000", encoding="utf-8")
    os.chmod(debounce_file, 0o600)

    user_cfg_dir = home_dir / ".config" / "execute"
    user_cfg_dir.mkdir(parents=True, exist_ok=True)
    user_cfg = user_cfg_dir / "policy.json"
    user_cfg.write_text('{"version": 1, "note": "user-owned"}\n', encoding="utf-8")

    daemon_dir = runtime_dir / f"execute-{effective_uid}"
    daemon_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(daemon_dir, 0o700)
    daemon_sock_placeholder = daemon_dir / "daemon.sock"
    daemon_sock_placeholder.write_text("placeholder", encoding="utf-8")

    locks_dir = runtime_dir / f"execute-locks-{effective_uid}"
    locks_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(locks_dir, 0o700)
    (locks_dir / "sample.lock").write_bytes(b"")

    ckpt_dir = checkpoint_dir or (home_dir / "checkpoints" / "demo")
    (ckpt_dir / "blobs").mkdir(parents=True, exist_ok=True)
    os.chmod(ckpt_dir, 0o700)
    os.chmod(ckpt_dir / "blobs", 0o700)
    (ckpt_dir / "journal.json").write_text(
        json.dumps({"version": 6, "data": {"status": "idle", "completed_count": 0}}),
        encoding="utf-8",
    )
    os.chmod(ckpt_dir / "journal.json", 0o600)
    (ckpt_dir / "completed.jsonl").write_text("", encoding="utf-8")
    os.chmod(ckpt_dir / "completed.jsonl", 0o600)

    cache = cache_dir or (home_dir / ".cache" / "execute-custom")
    cache.mkdir(parents=True, exist_ok=True)
    (cache / "entry.bin").write_bytes(b"cached")

    rp_state = run_parts_state_dir or (home_dir / "run-parts-state")
    rp_state.mkdir(parents=True, exist_ok=True)
    (rp_state / "state.json").write_text('{"01-init.program": "abc"}\n', encoding="utf-8")
    (rp_state / "state.lock").write_bytes(b"")

    return {
        "user_config": user_cfg,
        "what_if_key": key_file,
        "state_dir": execute_state,
        "daemon_dir": daemon_dir,
        "locks_dir": locks_dir,
        "checkpoint_dir": ckpt_dir,
        "cache_dir": cache,
        "run_parts_state_dir": rp_state,
    }


def snapshot_paths(paths: Sequence[Path]) -> dict[str, dict[str, Any]]:
    """Capture SHA-256, kind, and Unix mode for files/dirs without following symlinks."""
    snap: dict[str, dict[str, Any]] = {}
    for root in paths:
        if root.is_symlink():
            snap[str(root)] = {"kind": "symlink", "mode": None, "sha256": None}
            continue
        if not root.exists():
            continue
        if root.is_file():
            snap[str(root)] = {
                "kind": "file",
                "mode": stat.S_IMODE(root.lstat().st_mode),
                "sha256": _sha256_file(root),
            }
            continue
        for entry in sorted([root, *root.rglob("*")]):
            st = entry.lstat()
            if stat.S_ISLNK(st.st_mode):
                snap[str(entry)] = {"kind": "symlink", "mode": None, "sha256": None}
            elif stat.S_ISDIR(st.st_mode):
                snap[str(entry)] = {
                    "kind": "dir",
                    "mode": stat.S_IMODE(st.st_mode),
                    "sha256": None,
                }
            elif stat.S_ISREG(st.st_mode):
                snap[str(entry)] = {
                    "kind": "file",
                    "mode": stat.S_IMODE(st.st_mode),
                    "sha256": _sha256_file(entry),
                }
    return snap


def verify_state_preserved(
    before: dict[str, dict[str, Any]], after: dict[str, dict[str, Any]]
) -> list[str]:
    """Verify every recorded path survived with identical kind, content, and mode."""
    errors: list[str] = []
    for path_str, expected in sorted(before.items()):
        actual = after.get(path_str)
        if actual is None:
            errors.append(f"state entry missing after upgrade: {path_str}")
        elif actual != expected:
            errors.append(
                f"state entry changed after upgrade: {path_str} "
                f"(before={expected}, after={actual})"
            )
    return errors


def check_checkpoint_compatibility(checkpoint_dir: Path) -> dict[str, Any]:
    """Validate checkpoint journal version against current runtime rules."""
    journal_path = checkpoint_dir / "journal.json"
    if journal_path.is_symlink() or not journal_path.is_file():
        return {
            "ok": False,
            "version": None,
            "kind": None,
            "error": f"checkpoint journal missing or symlink: {journal_path}",
        }
    try:
        doc = json.loads(journal_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        return {
            "ok": False,
            "version": None,
            "kind": None,
            "error": f"invalid checkpoint journal JSON: {exc}",
        }
    if not isinstance(doc, dict):
        return {
            "ok": False,
            "version": None,
            "kind": None,
            "error": "checkpoint journal root must be a JSON object",
        }
    version = doc.get("version")
    if not isinstance(version, int) or isinstance(version, bool):
        return {
            "ok": False,
            "version": version,
            "kind": None,
            "error": f"checkpoint journal version must be an integer, got {version!r}",
        }
    data = doc.get("data")
    kind = data.get("kind") if isinstance(data, dict) else doc.get("kind")
    if kind == "graph":
        ok = CHECKPOINT_GRAPH_MIN_VERSION <= version <= CHECKPOINT_GRAPH_MAX_VERSION
        error = (
            None
            if ok
            else f"unsupported graph journal version {version} "
            f"(supported: {CHECKPOINT_GRAPH_MIN_VERSION}-{CHECKPOINT_GRAPH_MAX_VERSION})"
        )
        return {"ok": ok, "version": version, "kind": "graph", "error": error}
    ok = CHECKPOINT_PROGRAM_MIN_VERSION <= version <= CHECKPOINT_PROGRAM_MAX_VERSION
    error = (
        None
        if ok
        else f"unsupported program journal version {version} "
        f"(supported: {CHECKPOINT_PROGRAM_MIN_VERSION}-{CHECKPOINT_PROGRAM_MAX_VERSION})"
    )
    return {"ok": ok, "version": version, "kind": "program", "error": error}


def uninstall_payload(install_root: Path, installed_files: Sequence[str]) -> dict[str, Any]:
    """Remove installed package files and verify none remain under install_root."""
    removed_files: list[str] = []
    errors: list[str] = []
    candidate_dirs: set[Path] = set()

    for rel in sorted(set(installed_files)):
        try:
            safe_rel = _validate_relpath(rel, "installed file")
            target = install_root / safe_rel
            _verify_no_symlink_components(install_root, target)
        except LifecycleError as exc:
            errors.append(str(exc))
            continue
        if target.is_file():
            target.unlink()
            removed_files.append(safe_rel)
        parent = target.parent
        while parent != install_root and parent.is_relative_to(install_root):
            candidate_dirs.add(parent)
            parent = parent.parent

    removed_dirs: list[str] = []
    for directory in sorted(
        candidate_dirs, key=lambda p: len(p.parts), reverse=True
    ):
        if directory.is_symlink() or not directory.is_dir():
            continue
        try:
            if not any(directory.iterdir()):
                directory.rmdir()
                removed_dirs.append(directory.relative_to(install_root).as_posix())
        except OSError as exc:
            errors.append(f"failed removing empty directory {directory}: {exc}")

    remaining_files = [
        rel
        for rel in sorted(set(installed_files))
        if (install_root / rel).exists() or (install_root / rel).is_symlink()
    ]
    if remaining_files:
        errors.append(f"package files remain after uninstall: {remaining_files}")

    return {
        "ok": not errors,
        "removed_files": removed_files,
        "removed_dirs": removed_dirs,
        "remaining_files": remaining_files,
        "errors": errors,
    }


def purge_user_state(
    targets: Sequence[Path], allowed_roots: Sequence[Path]
) -> dict[str, Any]:
    """Safely remove documented Execute-owned per-user state directories."""
    resolved_roots = [root.resolve() for root in allowed_roots]
    purged: list[str] = []
    skipped_absent: list[str] = []
    errors: list[str] = []

    for target in targets:
        if target.is_symlink():
            errors.append(f"refusing to purge symlink target: {target}")
            continue
        parent_resolved = target.parent.resolve()
        candidate_resolved = parent_resolved / target.name
        if candidate_resolved == Path("/") or candidate_resolved in resolved_roots:
            errors.append(f"refusing to purge root path: {target}")
            continue
        if not any(
            candidate_resolved.is_relative_to(root) for root in resolved_roots
        ):
            errors.append(f"refusing to purge path outside allowed roots: {target}")
            continue
        if not os.path.lexists(target):
            skipped_absent.append(str(target))
            continue
        try:
            if target.is_dir():
                shutil.rmtree(target)
            else:
                target.unlink()
            purged.append(str(target))
        except OSError as exc:
            errors.append(f"failed purging {target}: {exc}")

    return {
        "ok": not errors,
        "purged_paths": purged,
        "skipped_absent": skipped_absent,
        "errors": errors,
    }


def run_lifecycle(
    *,
    profile_name: str,
    old_payload: Path,
    new_payload: Path,
    old_version: str,
    new_version: str,
    install_root: Path,
    home_dir: Path,
    runtime_dir: Path,
    xdg_state_home: Path | None = None,
    uid: int | None = None,
    checkpoint_dir: Path | None = None,
    cache_dir: Path | None = None,
    run_parts_state_dir: Path | None = None,
    purge: bool = False,
    require_extras: bool = False,
    seed_state: bool = True,
) -> dict[str, Any]:
    """Execute install -> version -> upgrade -> state-check -> uninstall [-> purge]."""
    profile = get_profile(profile_name)
    validate_semver(old_version)
    validate_semver(new_version)
    steps: dict[str, Any] = {}
    errors: list[str] = []

    def fail_report() -> dict[str, Any]:
        return {
            "schema": SCHEMA,
            "ok": False,
            "profile": profile.name,
            "old_version": old_version,
            "new_version": new_version,
            "purge": purge,
            "steps": steps,
            "errors": errors,
        }

    # 1. Install previous version
    try:
        install_res = install_payload(
            old_payload, install_root, profile, require_extras=require_extras
        )
        steps["install"] = install_res
    except LifecycleError as exc:
        errors.append(f"install: {exc}")
        return fail_report()

    # 2. Version check on previous version
    old_ver_res = check_versions(install_root, profile, old_version)
    steps["version_check_old"] = old_ver_res
    if not old_ver_res["ok"]:
        errors.extend(f"version_check_old: {e}" for e in old_ver_res["errors"])
        return fail_report()

    # 3. Seed or locate per-user state and snapshot before upgrade
    if seed_state:
        seeded = seed_user_state(
            home_dir,
            runtime_dir,
            xdg_state_home=xdg_state_home,
            uid=uid,
            checkpoint_dir=checkpoint_dir,
            cache_dir=cache_dir,
            run_parts_state_dir=run_parts_state_dir,
        )
        checkpoint_to_check = seeded["checkpoint_dir"]
        cache_to_purge = seeded["cache_dir"]
        run_parts_to_purge = seeded["run_parts_state_dir"]
        tracked_state_paths = [
            seeded["user_config"],
            seeded["state_dir"],
            seeded["daemon_dir"],
            seeded["locks_dir"],
            checkpoint_to_check,
            cache_to_purge,
            run_parts_to_purge,
        ]
    else:
        checkpoint_to_check = checkpoint_dir
        cache_to_purge = cache_dir
        run_parts_to_purge = run_parts_state_dir
        tracked_state_paths = default_user_state_targets(
            home_dir,
            runtime_dir,
            xdg_state_home=xdg_state_home,
            uid=uid,
            checkpoint_dir=checkpoint_to_check,
            cache_dir=cache_to_purge,
            run_parts_state_dir=run_parts_to_purge,
        )

    before_upgrade = snapshot_paths(tracked_state_paths)

    # 4. Upgrade to new version
    try:
        upgrade_res = install_payload(
            new_payload,
            install_root,
            profile,
            require_extras=require_extras,
            previous_files=install_res["installed_files"],
        )
        steps["upgrade"] = upgrade_res
    except LifecycleError as exc:
        errors.append(f"upgrade: {exc}")
        return fail_report()

    # 5. Version check on new version
    new_ver_res = check_versions(install_root, profile, new_version)
    steps["version_check_new"] = new_ver_res
    if not new_ver_res["ok"]:
        errors.extend(f"version_check_new: {e}" for e in new_ver_res["errors"])
        return fail_report()

    # 6. Verify config & per-user state preserved across upgrade
    after_upgrade = snapshot_paths(tracked_state_paths)
    preserve_errors = verify_state_preserved(before_upgrade, after_upgrade)
    steps["state_preserved_on_upgrade"] = {
        "ok": not preserve_errors,
        "checked_entries": len(before_upgrade),
        "errors": preserve_errors,
    }
    if preserve_errors:
        errors.extend(f"state_preserved_on_upgrade: {e}" for e in preserve_errors)

    # 7. Checkpoint journal compatibility check
    if checkpoint_to_check is not None:
        ckpt_res = check_checkpoint_compatibility(checkpoint_to_check)
        steps["checkpoint_compatibility"] = ckpt_res
        if not ckpt_res["ok"]:
            errors.append(f"checkpoint_compatibility: {ckpt_res['error']}")

    # 8. Clean uninstall of package files (must preserve user state)
    uninstall_res = uninstall_payload(install_root, upgrade_res["installed_files"])
    steps["uninstall"] = uninstall_res
    if not uninstall_res["ok"]:
        errors.extend(f"uninstall: {e}" for e in uninstall_res["errors"])

    after_uninstall = snapshot_paths(tracked_state_paths)
    uninstall_preserve_errors = verify_state_preserved(before_upgrade, after_uninstall)
    steps["state_preserved_on_uninstall"] = {
        "ok": not uninstall_preserve_errors,
        "checked_entries": len(before_upgrade),
        "errors": uninstall_preserve_errors,
    }
    if uninstall_preserve_errors:
        errors.extend(
            f"state_preserved_on_uninstall: {e}" for e in uninstall_preserve_errors
        )

    # 9. Optional --purge of documented Execute-owned per-user state paths
    if purge:
        purge_targets = default_user_state_targets(
            home_dir,
            runtime_dir,
            xdg_state_home=xdg_state_home,
            uid=uid,
            checkpoint_dir=checkpoint_to_check,
            cache_dir=cache_to_purge,
            run_parts_state_dir=run_parts_to_purge,
        )
        allowed_roots = [home_dir, runtime_dir]
        if xdg_state_home is not None:
            allowed_roots.append(xdg_state_home)
        purge_res = purge_user_state(purge_targets, allowed_roots)
        steps["purge"] = purge_res
        if not purge_res["ok"]:
            errors.extend(f"purge: {e}" for e in purge_res["errors"])

    return {
        "schema": SCHEMA,
        "ok": not errors,
        "profile": profile.name,
        "old_version": old_version,
        "new_version": new_version,
        "purge": purge,
        "steps": steps,
        "errors": errors,
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode",
        choices=("run", "container-plan"),
        default="run",
        help="Execute lifecycle checks in a root dir or emit distro container plan.",
    )
    parser.add_argument(
        "--profile",
        choices=(*PROFILES.keys(), "all"),
        default="tarball",
        help="Install layout profile (arch, ubuntu, debian, fedora, tarball, or all).",
    )
    parser.add_argument(
        "--distro",
        choices=tuple(DISTRO_MATRIX.keys()),
        help="Distro matrix target for --mode container-plan.",
    )
    old_group = parser.add_mutually_exclusive_group()
    old_group.add_argument("--archive-old", type=Path, help="Previous release .tar.gz")
    old_group.add_argument("--stage-old", type=Path, help="Previous staged directory")
    new_group = parser.add_mutually_exclusive_group()
    new_group.add_argument("--archive-new", type=Path, help="New release .tar.gz")
    new_group.add_argument("--stage-new", type=Path, help="New staged directory")
    parser.add_argument("--old-version", help="Expected SemVer of previous payload")
    parser.add_argument("--new-version", help="Expected SemVer of new payload")
    parser.add_argument(
        "--root",
        type=Path,
        help="Sandbox root directory (defaults to a fresh temporary directory).",
    )
    parser.add_argument("--home-dir", type=Path, help="Override sandboxed HOME dir.")
    parser.add_argument(
        "--runtime-dir", type=Path, help="Override sandboxed XDG_RUNTIME_DIR."
    )
    parser.add_argument(
        "--xdg-state-home", type=Path, help="Override sandboxed XDG_STATE_HOME."
    )
    parser.add_argument("--checkpoint-dir", type=Path, help="Explicit checkpoint dir.")
    parser.add_argument("--cache-dir", type=Path, help="Explicit cache dir.")
    parser.add_argument(
        "--run-parts-state-dir", type=Path, help="Explicit run-parts state dir."
    )
    parser.add_argument(
        "--purge",
        action="store_true",
        help="After uninstall, purge documented Execute-owned per-user state paths.",
    )
    parser.add_argument(
        "--require-extras",
        action="store_true",
        help="Fail if completions, man page, editor grammar, or docs are missing.",
    )
    parser.add_argument(
        "--no-seed-state",
        action="store_true",
        help="Do not seed synthetic per-user state before upgrade.",
    )
    parser.add_argument(
        "--json", action="store_true", help="Print structured JSON output."
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.mode == "container-plan":
        if args.distro:
            plan = build_lifecycle_plan(args.distro)
            if args.json:
                print(json.dumps(plan, indent=2))
            else:
                print(f"{plan['distro']} ({plan['image']}): {plan['commands']['install']}")
            return 0
        plans = [build_lifecycle_plan(name) for name in DISTRO_MATRIX]
        if args.json:
            print(json.dumps({"schema": SCHEMA, "plans": plans}, indent=2))
        else:
            for plan in plans:
                print(f"{plan['distro']} ({plan['image']}): {plan['package_manager']}")
        return 0

    if (args.archive_old is None and args.stage_old is None) or (
        args.archive_new is None and args.stage_new is None
    ):
        parser.error(
            "--mode run requires (--archive-old or --stage-old) and "
            "(--archive-new or --stage-new)"
        )
    if not args.old_version or not args.new_version:
        parser.error("--old-version and --new-version are required in --mode run")

    profiles_to_run = list_profiles() if args.profile == "all" else [args.profile]
    reports: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="execute-lifecycle-") as tmp:
        tmp_path = Path(tmp)
        old_payload = (
            extract_archive(args.archive_old, tmp_path / "extract-old")
            if args.archive_old is not None
            else args.stage_old
        )
        new_payload = (
            extract_archive(args.archive_new, tmp_path / "extract-new")
            if args.archive_new is not None
            else args.stage_new
        )

        for idx, profile_name in enumerate(profiles_to_run):
            base = (
                args.root / profile_name
                if args.root is not None and args.profile == "all"
                else (args.root if args.root is not None else tmp_path / f"run-{idx}-{profile_name}")
            )
            install_root = base / "install"
            home_dir = args.home_dir if args.home_dir is not None else base / "home"
            runtime_dir = (
                args.runtime_dir if args.runtime_dir is not None else base / "runtime"
            )
            home_dir.mkdir(parents=True, exist_ok=True)
            runtime_dir.mkdir(parents=True, exist_ok=True)
            report = run_lifecycle(
                profile_name=profile_name,
                old_payload=old_payload,
                new_payload=new_payload,
                old_version=args.old_version,
                new_version=args.new_version,
                install_root=install_root,
                home_dir=home_dir,
                runtime_dir=runtime_dir,
                xdg_state_home=args.xdg_state_home,
                checkpoint_dir=args.checkpoint_dir,
                cache_dir=args.cache_dir,
                run_parts_state_dir=args.run_parts_state_dir,
                purge=args.purge,
                require_extras=args.require_extras,
                seed_state=not args.no_seed_state,
            )
            reports.append(report)

    all_ok = all(report["ok"] for report in reports)
    if args.json:
        output: Any = (
            reports[0]
            if len(reports) == 1
            else {"schema": SCHEMA, "ok": all_ok, "reports": reports}
        )
        print(json.dumps(output, indent=2))
    else:
        for report in reports:
            status = "PASS" if report["ok"] else "FAIL"
            print(
                f"[{status}] profile={report['profile']} "
                f"{report['old_version']} -> {report['new_version']} "
                f"purge={report['purge']}"
            )
            for error in report["errors"]:
                print(f"  error: {error}", file=sys.stderr)
    return 0 if all_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
