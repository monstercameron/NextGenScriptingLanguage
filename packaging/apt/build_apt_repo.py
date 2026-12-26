#!/usr/bin/env python3
"""Build and verify a Debian/Ubuntu APT repository from .deb artifacts.

Stdlib-only implementation supporting amd64 and arm64 packages, deterministic
Packages/Packages.gz indexes, Release checksums (MD5, SHA256, SHA512), optional
GPG detached/clearsigned signing (Release.gpg, InRelease,
execute-archive-keyring.asc), and unsigned dry-run staging (--allow-unsigned).
"""

from __future__ import annotations

import argparse
import datetime as dt
import gzip
import hashlib
import io
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from typing import Iterable, Mapping, Sequence

DEFAULT_ARCHES = ("amd64", "arm64")
DEFAULT_COMPONENT = "main"
DEFAULT_SUITE = "stable"
DEFAULT_ORIGIN = "Execute"
DEFAULT_LABEL = "Execute"
DEFAULT_SOURCES_FILENAME = "execute.sources"
DEFAULT_KEYRING_FILENAME = "execute-archive-keyring.asc"
DEFAULT_KEYRING_INSTALL_PATH = "/usr/share/keyrings/execute-archive-keyring.gpg"
REQUIRED_CONTROL_FIELDS = ("Package", "Version", "Architecture", "Description")
REQUIRED_PACKAGE_FIELDS = (
    "Package",
    "Version",
    "Architecture",
    "Filename",
    "Size",
    "MD5sum",
    "SHA256",
    "SHA512",
    "Description",
)
REQUIRED_RELEASE_FIELDS = (
    "Origin",
    "Label",
    "Suite",
    "Codename",
    "Date",
    "Architectures",
    "Components",
    "MD5Sum",
    "SHA256",
    "SHA512",
)
SAFE_TOKEN_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+-]*$")
SAFE_DEB_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+~-]*\.deb$")
DEBIAN_PACKAGE_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9+.-]+$")
DEBIAN_VERSION_RE = re.compile(r"^[0-9][A-Za-z0-9.+:~-]*$")
ARCH_RE = re.compile(r"^[a-z0-9-]+$")
HEX_LENGTHS = {
    "MD5Sum": 32,
    "SHA256": 64,
    "SHA512": 128,
}
HEX_RE = re.compile(r"^[0-9a-f]+$")


def _validate_token(value: str, label: str) -> str:
    if not SAFE_TOKEN_RE.fullmatch(value):
        raise ValueError(f"invalid {label}: {value!r}")
    return value


def _validate_relpath(relpath: str, label: str) -> str:
    if not relpath or relpath.startswith("/") or "\\" in relpath:
        raise ValueError(f"unsafe {label}: {relpath!r}")
    parts = relpath.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"path traversal in {label}: {relpath!r}")
    return relpath


def _pool_subdir(package_name: str, component: str = DEFAULT_COMPONENT) -> Path:
    if not DEBIAN_PACKAGE_NAME_RE.fullmatch(package_name):
        raise ValueError(f"invalid Debian package name: {package_name!r}")
    prefix = package_name[:4] if package_name.startswith("lib") else package_name[0]
    return Path("pool") / component / prefix / package_name


def _hashes_for_bytes(data: bytes) -> dict[str, str]:
    return {
        "MD5sum": hashlib.md5(data).hexdigest(),
        "SHA256": hashlib.sha256(data).hexdigest(),
        "SHA512": hashlib.sha512(data).hexdigest(),
    }


def _rfc2822_date() -> str:
    epoch_env = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch_env:
        now = dt.datetime.fromtimestamp(int(epoch_env), tz=dt.timezone.utc)
    else:
        now = dt.datetime.now(tz=dt.timezone.utc)
    return now.strftime("%a, %d %b %Y %H:%M:%S UTC")


def _gzip_deterministic(data: bytes) -> bytes:
    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, mtime=0) as gz:
        gz.write(data)
    return buf.getvalue()


def parse_deb822(text: str, *, source: str = "<input>") -> list[dict[str, str]]:
    """Parse RFC 822 / DEB822 stanzas, ignoring leading `#` comment lines."""
    stanzas: list[dict[str, str]] = []
    current: dict[str, str] = {}
    last_key: str | None = None

    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        if raw_line.strip() == "":
            if current:
                stanzas.append(current)
                current = {}
                last_key = None
            continue
        if raw_line.lstrip().startswith("#") and not current:
            continue
        if raw_line[0] in (" ", "\t"):
            if last_key is None:
                raise ValueError(
                    f"{source}:{lineno}: unexpected continuation line before field"
                )
            current[last_key] = f"{current[last_key]}\n{raw_line}"
            continue
        if ":" not in raw_line:
            raise ValueError(f"{source}:{lineno}: missing ':' in DEB822 field")
        key, value = raw_line.split(":", 1)
        if not key or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]*", key):
            raise ValueError(f"{source}:{lineno}: invalid DEB822 field name {key!r}")
        if key in current:
            raise ValueError(f"{source}:{lineno}: duplicate DEB822 field {key!r}")
        current[key] = value.strip()
        last_key = key

    if current:
        stanzas.append(current)
    return stanzas


def _iter_ar_members(data: bytes, source: str) -> Iterable[tuple[str, bytes]]:
    if not data.startswith(b"!<arch>\n"):
        raise ValueError(f"{source}: not a valid ar archive (.deb)")
    offset = 8
    total = len(data)
    while offset < total:
        if offset + 60 > total:
            raise ValueError(f"{source}: truncated ar member header at byte {offset}")
        header = data[offset : offset + 60]
        if header[58:60] != b"`\n":
            raise ValueError(f"{source}: malformed ar header trailer at byte {offset}")
        raw_name = header[0:16].decode("ascii", errors="strict").strip()
        name = raw_name.rstrip("/")
        raw_size = header[48:58].decode("ascii", errors="strict").strip()
        try:
            size = int(raw_size)
        except ValueError as exc:
            raise ValueError(f"{source}: invalid ar member size {raw_size!r}") from exc
        start = offset + 60
        end = start + size
        if end > total:
            raise ValueError(f"{source}: truncated ar member {name!r}")
        yield name, data[start:end]
        offset = end + (size % 2)


def _open_control_tar(member_name: str, payload: bytes, source: str) -> tarfile.TarFile:
    if member_name == "control.tar":
        return tarfile.open(fileobj=io.BytesIO(payload), mode="r:")
    if member_name == "control.tar.gz":
        return tarfile.open(fileobj=io.BytesIO(payload), mode="r:gz")
    if member_name == "control.tar.xz":
        return tarfile.open(fileobj=io.BytesIO(payload), mode="r:xz")
    if member_name == "control.tar.bz2":
        return tarfile.open(fileobj=io.BytesIO(payload), mode="r:bz2")
    if member_name == "control.tar.zst":
        zstd = shutil.which("zstd")
        if not zstd:
            raise ValueError(
                f"{source}: control.tar.zst requires the 'zstd' binary on PATH"
            )
        proc = subprocess.run(
            [zstd, "-d", "-c"],
            input=payload,
            capture_output=True,
            check=False,
        )
        if proc.returncode != 0:
            raise ValueError(
                f"{source}: failed to decompress control.tar.zst: "
                f"{proc.stderr.decode('utf-8', errors='replace').strip()}"
            )
        return tarfile.open(fileobj=io.BytesIO(proc.stdout), mode="r:")
    raise ValueError(f"{source}: unsupported control archive member {member_name!r}")


def parse_deb_control(deb_path: Path) -> dict[str, str]:
    """Read and validate the DEBIAN/control stanza from a .deb archive."""
    data = deb_path.read_bytes()
    source = str(deb_path)
    debian_binary: bytes | None = None
    control_member: tuple[str, bytes] | None = None
    has_data_member = False

    for name, payload in _iter_ar_members(data, source):
        if name == "debian-binary":
            debian_binary = payload
        elif name.startswith("control.tar"):
            control_member = (name, payload)
        elif name.startswith("data.tar"):
            has_data_member = True

    if debian_binary is None or debian_binary.strip() != b"2.0":
        raise ValueError(f"{source}: missing or unsupported debian-binary (expected 2.0)")
    if control_member is None:
        raise ValueError(f"{source}: missing control.tar* archive")
    if not has_data_member:
        raise ValueError(f"{source}: missing data.tar* archive")

    with _open_control_tar(control_member[0], control_member[1], source) as tf:
        control_bytes: bytes | None = None
        for member in tf.getmembers():
            normalized = member.name.lstrip("./")
            if normalized == "control" and member.isfile():
                extracted = tf.extractfile(member)
                if extracted is None:
                    raise ValueError(f"{source}: unable to read control file")
                control_bytes = extracted.read()
                break

    if control_bytes is None:
        raise ValueError(f"{source}: control file not found inside {control_member[0]}")

    stanzas = parse_deb822(control_bytes.decode("utf-8"), source=f"{source}:control")
    if len(stanzas) != 1:
        raise ValueError(
            f"{source}: expected exactly 1 control stanza, found {len(stanzas)}"
        )
    control = stanzas[0]
    for field in REQUIRED_CONTROL_FIELDS:
        if not control.get(field):
            raise ValueError(f"{source}: control stanza missing required field {field!r}")
    if not DEBIAN_PACKAGE_NAME_RE.fullmatch(control["Package"]):
        raise ValueError(f"{source}: invalid Package name {control['Package']!r}")
    if not DEBIAN_VERSION_RE.fullmatch(control["Version"]):
        raise ValueError(f"{source}: invalid Version {control['Version']!r}")
    if not ARCH_RE.fullmatch(control["Architecture"]):
        raise ValueError(f"{source}: invalid Architecture {control['Architecture']!r}")
    return control


def _format_stanza(fields: Sequence[tuple[str, str]]) -> str:
    lines = []
    for key, value in fields:
        if value.startswith("\n"):
            lines.append(f"{key}:{value}")
        else:
            lines.append(f"{key}: {value}")
    return "\n".join(lines) + "\n"


def _format_package_stanza(
    control: Mapping[str, str], relpath: str, size: int, hashes: Mapping[str, str]
) -> str:
    skip = {"Filename", "Size", "MD5sum", "SHA256", "SHA512"}
    ordered: list[tuple[str, str]] = []
    # Put canonical identity fields first, preserving any extra fields (e.g., Depends).
    preferred = (
        "Package",
        "Version",
        "Architecture",
        "Maintainer",
        "Section",
        "Priority",
        "Homepage",
        "Depends",
        "Recommends",
        "Suggests",
        "Conflicts",
        "Replaces",
        "Provides",
        "Installed-Size",
    )
    emitted = set()
    for key in preferred:
        if key in control and key not in skip:
            ordered.append((key, control[key]))
            emitted.add(key)
    for key, value in control.items():
        if key not in emitted and key not in skip and key != "Description":
            ordered.append((key, value))
    ordered.extend(
        [
            ("Filename", relpath),
            ("Size", str(size)),
            ("MD5sum", hashes["MD5sum"]),
            ("SHA256", hashes["SHA256"]),
            ("SHA512", hashes["SHA512"]),
            ("Description", control["Description"]),
        ]
    )
    return _format_stanza(ordered)


def _format_hash_block(entries: Sequence[tuple[str, int, str]]) -> str:
    return "\n" + "\n".join(f" {digest} {size} {relpath}" for digest, size, relpath in entries)


def _run_gpg(
    args: Sequence[str],
    *,
    gpg_homedir: Path | None = None,
    passphrase_env: str | None = None,
) -> subprocess.CompletedProcess[str]:
    gpg = shutil.which("gpg")
    if not gpg:
        raise RuntimeError("gpg is required for signing APT repository metadata")
    cmd = [gpg, "--batch", "--yes"]
    if gpg_homedir is not None:
        cmd.extend(["--homedir", str(gpg_homedir)])
    passphrase = None
    if passphrase_env:
        passphrase = os.environ.get(passphrase_env)
        if passphrase:
            cmd.extend(["--pinentry-mode", "loopback", "--passphrase-fd", "0"])
    cmd.extend(args)
    proc = subprocess.run(
        cmd,
        input=(passphrase + "\n") if passphrase else None,
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"gpg command failed ({' '.join(args)}): {proc.stderr.strip()}"
        )
    return proc


def _sign_release(
    repo_dir: Path,
    suite_dir: Path,
    gpg_key: str,
    *,
    gpg_homedir: Path | None = None,
    passphrase_env: str | None = None,
) -> None:
    release_path = suite_dir / "Release"
    release_gpg = suite_dir / "Release.gpg"
    in_release = suite_dir / "InRelease"
    keyring_asc = repo_dir / DEFAULT_KEYRING_FILENAME

    _run_gpg(
        [
            "--armor",
            "--detach-sign",
            "--digest-algo",
            "SHA256",
            "--default-key",
            gpg_key,
            "--output",
            str(release_gpg),
            str(release_path),
        ],
        gpg_homedir=gpg_homedir,
        passphrase_env=passphrase_env,
    )
    _run_gpg(
        [
            "--clearsign",
            "--digest-algo",
            "SHA256",
            "--default-key",
            gpg_key,
            "--output",
            str(in_release),
            str(release_path),
        ],
        gpg_homedir=gpg_homedir,
        passphrase_env=passphrase_env,
    )
    _run_gpg(
        [
            "--armor",
            "--export",
            "--output",
            str(keyring_asc),
            gpg_key,
        ],
        gpg_homedir=gpg_homedir,
        passphrase_env=None,
    )


def verify_sources_file(sources_path: Path) -> None:
    """Validate a DEB822 .sources file uses HTTPS and Signed-By pinning."""
    if not sources_path.is_file():
        raise ValueError(f"missing APT sources file: {sources_path}")
    text = sources_path.read_text(encoding="utf-8")
    lower = text.lower()
    if "apt-key" in lower:
        raise ValueError(f"{sources_path}: must never reference deprecated apt-key")
    if "trusted=yes" in lower or re.search(r"^\s*trusted\s*:\s*yes\b", lower, re.M):
        raise ValueError(f"{sources_path}: must never disable signature verification")

    stanzas = parse_deb822(text, source=str(sources_path))
    if not stanzas:
        raise ValueError(f"{sources_path}: contains no DEB822 stanzas")

    for index, stanza in enumerate(stanzas, start=1):
        if stanza.get("Types") != "deb":
            raise ValueError(
                f"{sources_path} stanza {index}: expected 'Types: deb', "
                f"got {stanza.get('Types')!r}"
            )
        uris = stanza.get("URIs", "").split()
        if not uris or not all(uri.startswith("https://") for uri in uris):
            raise ValueError(
                f"{sources_path} stanza {index}: URIs must use https://"
            )
        if not stanza.get("Suites", "").split():
            raise ValueError(f"{sources_path} stanza {index}: missing Suites")
        components = stanza.get("Components", "").split()
        if "main" not in components:
            raise ValueError(
                f"{sources_path} stanza {index}: Components must include 'main'"
            )
        arches = stanza.get("Architectures", "").split()
        for required_arch in DEFAULT_ARCHES:
            if required_arch not in arches:
                raise ValueError(
                    f"{sources_path} stanza {index}: Architectures missing {required_arch!r}"
                )
        signed_by = stanza.get("Signed-By", "").strip()
        if not signed_by or not signed_by.startswith("/"):
            raise ValueError(
                f"{sources_path} stanza {index}: missing absolute Signed-By keyring path"
            )
        if not signed_by.endswith((".gpg", ".asc")):
            raise ValueError(
                f"{sources_path} stanza {index}: Signed-By must point to a .gpg or .asc keyring"
            )


def _parse_release_hash_entries(
    value: str, field: str, source: str
) -> dict[str, tuple[str, int]]:
    expected_len = HEX_LENGTHS[field]
    entries: dict[str, tuple[str, int]] = {}
    for line in value.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split()
        if len(parts) != 3:
            raise ValueError(f"{source}: malformed {field} line {line!r}")
        digest, size_str, relpath = parts
        if len(digest) != expected_len or not HEX_RE.fullmatch(digest):
            raise ValueError(f"{source}: invalid {field} digest {digest!r}")
        if not size_str.isdigit():
            raise ValueError(f"{source}: invalid {field} size {size_str!r}")
        _validate_relpath(relpath, f"{field} path")
        if relpath in entries:
            raise ValueError(f"{source}: duplicate {field} entry for {relpath!r}")
        entries[relpath] = (digest, int(size_str))
    return entries


def _verify_gpg_signatures(repo_dir: Path, suite_dir: Path) -> None:
    keyring_asc = repo_dir / DEFAULT_KEYRING_FILENAME
    release_path = suite_dir / "Release"
    release_gpg = suite_dir / "Release.gpg"
    in_release = suite_dir / "InRelease"
    gpg = shutil.which("gpg")
    if not gpg:
        return
    if not keyring_asc.is_file():
        raise ValueError(
            f"{suite_dir}: signatures exist but {keyring_asc} is missing"
        )
    with tempfile.TemporaryDirectory(prefix="apt-verify-gpg-") as tmp:
        homedir = Path(tmp)
        os.chmod(homedir, 0o700)
        _run_gpg(["--import", str(keyring_asc)], gpg_homedir=homedir)
        if release_gpg.is_file():
            _run_gpg(
                ["--verify", str(release_gpg), str(release_path)],
                gpg_homedir=homedir,
            )
        if in_release.is_file():
            _run_gpg(["--verify", str(in_release)], gpg_homedir=homedir)


def build_apt_repo(
    deb_paths: Sequence[Path],
    output_dir: Path,
    *,
    suite: str = DEFAULT_SUITE,
    arches: Sequence[str] = DEFAULT_ARCHES,
    component: str = DEFAULT_COMPONENT,
    origin: str = DEFAULT_ORIGIN,
    label: str = DEFAULT_LABEL,
    gpg_key: str | None = None,
    gpg_homedir: Path | None = None,
    gpg_passphrase_env: str | None = None,
    allow_unsigned: bool = False,
    sources_template: Path | None = None,
) -> dict[str, object]:
    """Generate a standard Debian/Ubuntu APT repository directory from .deb files."""
    _validate_token(suite, "suite")
    _validate_token(component, "component")
    normalized_arches = tuple(sorted({_validate_token(a, "architecture") for a in arches}))
    if not normalized_arches:
        raise ValueError("at least one architecture must be specified")
    if not gpg_key and not allow_unsigned:
        raise ValueError(
            "refusing to build unsigned APT repository without --allow-unsigned "
            "(supply --gpg-key to sign Release.gpg/InRelease)"
        )

    output_dir = Path(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    suite_dir = output_dir / "dists" / suite
    if suite_dir.exists():
        shutil.rmtree(suite_dir)
    suite_dir.mkdir(parents=True, exist_ok=True)

    seen_keys: dict[tuple[str, str, str], str] = {}
    records_by_arch: dict[str, list[tuple[tuple[str, str, str, str], str]]] = {
        arch: [] for arch in normalized_arches
    }

    for raw_path in sorted(Path(p) for p in deb_paths):
        if not raw_path.is_file():
            raise ValueError(f".deb file not found: {raw_path}")
        if not SAFE_DEB_NAME_RE.fullmatch(raw_path.name):
            raise ValueError(f"unsafe .deb filename: {raw_path.name!r}")
        control = parse_deb_control(raw_path)
        pkg_name = control["Package"]
        pkg_ver = control["Version"]
        pkg_arch = control["Architecture"]

        if pkg_arch != "all" and pkg_arch not in normalized_arches:
            continue

        data = raw_path.read_bytes()
        hashes = _hashes_for_bytes(data)
        pool_rel = _pool_subdir(pkg_name, component) / raw_path.name
        pool_rel_str = pool_rel.as_posix()
        pool_dest = output_dir / pool_rel
        pool_dest.parent.mkdir(parents=True, exist_ok=True)

        dedup_key = (pkg_name, pkg_ver, pkg_arch)
        if dedup_key in seen_keys and seen_keys[dedup_key] != hashes["SHA256"]:
            raise ValueError(
                f"conflicting duplicate package for {dedup_key}: {raw_path}"
            )
        seen_keys[dedup_key] = hashes["SHA256"]
        if pool_dest.exists():
            existing_hash = hashlib.sha256(pool_dest.read_bytes()).hexdigest()
            if existing_hash != hashes["SHA256"]:
                raise ValueError(
                    f"pool collision for {pool_rel_str} with different content"
                )
        else:
            pool_dest.write_bytes(data)

        stanza = _format_package_stanza(control, pool_rel_str, len(data), hashes)
        sort_key = (pkg_name, pkg_ver, pkg_arch, pool_rel_str)
        target_arches = normalized_arches if pkg_arch == "all" else (pkg_arch,)
        for target_arch in target_arches:
            records_by_arch[target_arch].append((sort_key, stanza))

    md5_entries: list[tuple[str, int, str]] = []
    sha256_entries: list[tuple[str, int, str]] = []
    sha512_entries: list[tuple[str, int, str]] = []
    package_counts: dict[str, int] = {}

    for arch in normalized_arches:
        bin_dir = suite_dir / component / f"binary-{arch}"
        bin_dir.mkdir(parents=True, exist_ok=True)
        entries = sorted(records_by_arch[arch], key=lambda item: item[0])
        package_counts[arch] = len(entries)
        packages_text = "\n".join(stanza for _, stanza in entries)
        if packages_text and not packages_text.endswith("\n"):
            packages_text += "\n"
        packages_bytes = packages_text.encode("utf-8")
        packages_gz_bytes = _gzip_deterministic(packages_bytes)

        for name, content in (
            ("Packages", packages_bytes),
            ("Packages.gz", packages_gz_bytes),
        ):
            file_path = bin_dir / name
            file_path.write_bytes(content)
            relpath = file_path.relative_to(suite_dir).as_posix()
            file_hashes = _hashes_for_bytes(content)
            md5_entries.append((file_hashes["MD5sum"], len(content), relpath))
            sha256_entries.append((file_hashes["SHA256"], len(content), relpath))
            sha512_entries.append((file_hashes["SHA512"], len(content), relpath))

    md5_entries.sort(key=lambda item: item[2])
    sha256_entries.sort(key=lambda item: item[2])
    sha512_entries.sort(key=lambda item: item[2])

    release_fields = [
        ("Origin", origin),
        ("Label", label),
        ("Suite", suite),
        ("Codename", suite),
        ("Date", _rfc2822_date()),
        ("Architectures", " ".join(normalized_arches)),
        ("Components", component),
        (
            "Description",
            "APT repository for Execute "
            "(https://github.com/monstercameron/NextGenScriptingLanguage)",
        ),
        ("MD5Sum", _format_hash_block(md5_entries)),
        ("SHA256", _format_hash_block(sha256_entries)),
        ("SHA512", _format_hash_block(sha512_entries)),
    ]
    release_path = suite_dir / "Release"
    release_path.write_text(_format_stanza(release_fields), encoding="utf-8")

    signed = False
    if gpg_key:
        _sign_release(
            output_dir,
            suite_dir,
            gpg_key,
            gpg_homedir=gpg_homedir,
            passphrase_env=gpg_passphrase_env,
        )
        signed = True

    copied_sources = None
    if sources_template is not None:
        template = Path(sources_template)
        verify_sources_file(template)
        dest_sources = output_dir / DEFAULT_SOURCES_FILENAME
        shutil.copyfile(template, dest_sources)
        copied_sources = str(dest_sources)

    return {
        "repo_dir": str(output_dir),
        "suite": suite,
        "arches": list(normalized_arches),
        "packages": package_counts,
        "signed": signed,
        "sources": copied_sources,
    }


def verify_apt_repo(
    repo_dir: Path,
    *,
    suite: str | None = None,
    sources_path: Path | None = None,
    require_signed: bool = False,
) -> dict[str, object]:
    """Validate APT repository layout, DEB822 stanzas, hashes, signatures, and sources."""
    repo_dir = Path(repo_dir)
    if not repo_dir.is_dir():
        raise ValueError(f"APT repository directory not found: {repo_dir}")

    dists_dir = repo_dir / "dists"
    if not dists_dir.is_dir():
        raise ValueError(f"missing dists/ directory in {repo_dir}")

    if suite is not None:
        _validate_token(suite, "suite")
        suites = [suite]
    else:
        suites = sorted(p.name for p in dists_dir.iterdir() if p.is_dir())
    if not suites:
        raise ValueError(f"no suites found under {dists_dir}")

    checked_sources: str | None = None
    candidate_sources = (
        Path(sources_path)
        if sources_path is not None
        else (repo_dir / DEFAULT_SOURCES_FILENAME)
    )
    if sources_path is not None or candidate_sources.is_file():
        verify_sources_file(candidate_sources)
        checked_sources = str(candidate_sources)

    verified_suites: dict[str, dict[str, object]] = {}

    for current_suite in suites:
        suite_dir = dists_dir / current_suite
        release_path = suite_dir / "Release"
        if not release_path.is_file():
            raise ValueError(f"missing Release file: {release_path}")

        release_stanzas = parse_deb822(
            release_path.read_text(encoding="utf-8"), source=str(release_path)
        )
        if len(release_stanzas) != 1:
            raise ValueError(
                f"{release_path}: expected 1 DEB822 stanza, found {len(release_stanzas)}"
            )
        release = release_stanzas[0]
        for field in REQUIRED_RELEASE_FIELDS:
            if not release.get(field):
                raise ValueError(f"{release_path}: missing required field {field!r}")
        if release["Suite"] != current_suite:
            raise ValueError(
                f"{release_path}: Suite {release['Suite']!r} != {current_suite!r}"
            )
        if release["Codename"] != current_suite:
            raise ValueError(
                f"{release_path}: Codename {release['Codename']!r} != {current_suite!r}"
            )

        arches = release["Architectures"].split()
        components = release["Components"].split()
        if not arches or not components:
            raise ValueError(f"{release_path}: empty Architectures or Components")

        hash_tables = {
            field: _parse_release_hash_entries(
                release[field], field, str(release_path)
            )
            for field in ("MD5Sum", "SHA256", "SHA512")
        }
        expected_paths = set(hash_tables["SHA256"])
        if set(hash_tables["MD5Sum"]) != expected_paths or set(
            hash_tables["SHA512"]
        ) != expected_paths:
            raise ValueError(
                f"{release_path}: MD5Sum, SHA256, and SHA512 must cover the same files"
            )

        for relpath in sorted(expected_paths):
            target = suite_dir / relpath
            if not target.is_file():
                raise ValueError(f"{release_path}: indexed file missing: {target}")
            content = target.read_bytes()
            actual_hashes = _hashes_for_bytes(content)
            for field, key in (
                ("MD5Sum", "MD5sum"),
                ("SHA256", "SHA256"),
                ("SHA512", "SHA512"),
            ):
                expected_digest, expected_size = hash_tables[field][relpath]
                if len(content) != expected_size:
                    raise ValueError(
                        f"{release_path}: {field} size mismatch for {relpath}: "
                        f"expected {expected_size}, got {len(content)}"
                    )
                if actual_hashes[key] != expected_digest:
                    raise ValueError(
                        f"{release_path}: {field} digest mismatch for {relpath}"
                    )

        package_counts: dict[str, int] = {}
        for comp in components:
            _validate_token(comp, "component")
            for arch in arches:
                _validate_token(arch, "architecture")
                rel_pkg = f"{comp}/binary-{arch}/Packages"
                rel_gz = f"{comp}/binary-{arch}/Packages.gz"
                for rel in (rel_pkg, rel_gz):
                    if rel not in expected_paths:
                        raise ValueError(
                            f"{release_path}: missing required index entry {rel!r}"
                        )
                pkg_path = suite_dir / rel_pkg
                gz_path = suite_dir / rel_gz
                pkg_bytes = pkg_path.read_bytes()
                try:
                    decompressed = gzip.decompress(gz_path.read_bytes())
                except OSError as exc:
                    raise ValueError(f"{gz_path}: invalid gzip stream") from exc
                if decompressed != pkg_bytes:
                    raise ValueError(
                        f"{gz_path}: decompressed bytes do not match {pkg_path}"
                    )

                stanzas = parse_deb822(
                    pkg_bytes.decode("utf-8"), source=str(pkg_path)
                )
                package_counts[f"{comp}/{arch}"] = len(stanzas)
                for idx, stanza in enumerate(stanzas, start=1):
                    for field in REQUIRED_PACKAGE_FIELDS:
                        if not stanza.get(field):
                            raise ValueError(
                                f"{pkg_path} stanza {idx}: missing field {field!r}"
                            )
                    stanza_arch = stanza["Architecture"]
                    if stanza_arch not in (arch, "all"):
                        raise ValueError(
                            f"{pkg_path} stanza {idx}: Architecture {stanza_arch!r} "
                            f"does not belong in binary-{arch}"
                        )
                    filename = _validate_relpath(stanza["Filename"], "Packages Filename")
                    if not filename.startswith("pool/"):
                        raise ValueError(
                            f"{pkg_path} stanza {idx}: Filename must live under pool/: {filename!r}"
                        )
                    deb_file = repo_dir / filename
                    if not deb_file.is_file():
                        raise ValueError(
                            f"{pkg_path} stanza {idx}: referenced .deb missing: {deb_file}"
                        )
                    deb_bytes = deb_file.read_bytes()
                    if not stanza["Size"].isdigit() or len(deb_bytes) != int(stanza["Size"]):
                        raise ValueError(
                            f"{pkg_path} stanza {idx}: Size mismatch for {filename}"
                        )
                    deb_hashes = _hashes_for_bytes(deb_bytes)
                    for field in ("MD5sum", "SHA256", "SHA512"):
                        if deb_hashes[field] != stanza[field]:
                            raise ValueError(
                                f"{pkg_path} stanza {idx}: {field} mismatch for {filename}"
                            )

        release_gpg = suite_dir / "Release.gpg"
        in_release = suite_dir / "InRelease"
        keyring_asc = repo_dir / DEFAULT_KEYRING_FILENAME
        has_any_sig = release_gpg.exists() or in_release.exists()
        if require_signed:
            for required_sig in (release_gpg, in_release, keyring_asc):
                if not required_sig.is_file() or required_sig.stat().st_size == 0:
                    raise ValueError(
                        f"required signing artifact missing or empty: {required_sig}"
                    )
        if has_any_sig:
            if not release_gpg.is_file() or release_gpg.stat().st_size == 0:
                raise ValueError(f"missing or empty {release_gpg}")
            if not in_release.is_file() or in_release.stat().st_size == 0:
                raise ValueError(f"missing or empty {in_release}")
            in_release_text = in_release.read_text(encoding="utf-8")
            if (
                "-----BEGIN PGP SIGNED MESSAGE-----" not in in_release_text
                or "-----BEGIN PGP SIGNATURE-----" not in in_release_text
            ):
                raise ValueError(f"{in_release}: not a valid PGP clearsigned message")
            _verify_gpg_signatures(repo_dir, suite_dir)

        verified_suites[current_suite] = {
            "arches": arches,
            "components": components,
            "packages": package_counts,
            "signed": has_any_sig,
        }

    return {
        "repo_dir": str(repo_dir),
        "suites": verified_suites,
        "sources": checked_sources,
    }


def _collect_debs(deb_dir: Path | None, explicit_debs: Sequence[Path]) -> list[Path]:
    found: list[Path] = []
    if deb_dir is not None:
        if not deb_dir.is_dir():
            raise ValueError(f"--deb-dir does not exist: {deb_dir}")
        found.extend(sorted(deb_dir.glob("*.deb")))
    found.extend(Path(p) for p in explicit_debs)
    if not found:
        raise ValueError("no .deb artifacts provided")
    return found


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build and verify a signed Debian/Ubuntu APT repository for Execute."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    build_p = sub.add_parser("build", help="Generate APT repository metadata from .deb files.")
    build_p.add_argument("--deb-dir", type=Path, help="Directory containing *.deb artifacts.")
    build_p.add_argument("debs", nargs="*", type=Path, help="Explicit .deb file paths.")
    build_p.add_argument("--out", required=True, type=Path, help="Output APT repository directory.")
    build_p.add_argument("--suite", default=DEFAULT_SUITE, help="Suite name (e.g. stable, prerelease).")
    build_p.add_argument(
        "--arches",
        default=",".join(DEFAULT_ARCHES),
        help="Comma-separated Debian architectures (default: amd64,arm64).",
    )
    build_p.add_argument("--component", default=DEFAULT_COMPONENT, help="APT component (default: main).")
    build_p.add_argument("--gpg-key", help="GPG key ID or fingerprint for signing Release.gpg/InRelease.")
    build_p.add_argument("--gpg-homedir", type=Path, help="Optional GPG homedir.")
    build_p.add_argument(
        "--gpg-passphrase-env",
        help="Environment variable holding the GPG passphrase (optional).",
    )
    build_p.add_argument(
        "--allow-unsigned",
        action="store_true",
        help="Allow staging an unsigned repository for local/CI verification.",
    )
    build_p.add_argument(
        "--sources-template",
        type=Path,
        default=None,
        help="Optional DEB822 execute.sources template to validate and copy into --out.",
    )

    verify_p = sub.add_parser("verify", help="Verify APT repository metadata, hashes, and sources.")
    verify_p.add_argument("repo_dir", type=Path, help="APT repository directory to verify.")
    verify_p.add_argument("--suite", default=None, help="Verify a single suite (default: all).")
    verify_p.add_argument(
        "--sources",
        type=Path,
        default=None,
        help="Optional path to DEB822 execute.sources file to validate.",
    )
    verify_p.add_argument(
        "--require-signed",
        action="store_true",
        help="Fail unless Release.gpg, InRelease, and execute-archive-keyring.asc are present.",
    )

    args = parser.parse_args(argv)
    try:
        if args.command == "build":
            debs = _collect_debs(args.deb_dir, args.debs)
            arches = [item.strip() for item in args.arches.split(",") if item.strip()]
            result = build_apt_repo(
                debs,
                args.out,
                suite=args.suite,
                arches=arches,
                component=args.component,
                gpg_key=args.gpg_key,
                gpg_homedir=args.gpg_homedir,
                gpg_passphrase_env=args.gpg_passphrase_env,
                allow_unsigned=args.allow_unsigned,
                sources_template=args.sources_template,
            )
            print(
                f"built APT repo: suite={result['suite']} "
                f"arches={','.join(result['arches'])} "
                f"signed={result['signed']} "
                f"packages={result['packages']}"
            )
        else:
            result = verify_apt_repo(
                args.repo_dir,
                suite=args.suite,
                sources_path=args.sources,
                require_signed=args.require_signed,
            )
            print(f"verified APT repo: {result['repo_dir']} suites={list(result['suites'])}")
    except (ValueError, RuntimeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
