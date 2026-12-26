#!/usr/bin/env python3
"""Build deterministic native archives and Linux packages from release binaries."""
import argparse
import gzip
import hashlib
import io
import json
import os
import re
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile
from release import ROOT, TARGETS, package_version, version


def run(*args, **kwargs):
    return subprocess.run(list(map(str, args)), check=True, **kwargs)


def pe_imports(data):
    """Read PE32+ imports without depending on an installed SDK or objdump."""
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    optional = pe + 24
    optional_size = struct.unpack_from("<H", data, pe + 20)[0]
    if optional_size < 240 or struct.unpack_from("<H", data, optional)[0] != 0x20B:
        raise ValueError("Windows release requires a PE32+ optional header")
    sections = []
    for i in range(struct.unpack_from("<H", data, pe + 6)[0]):
        offset = optional + optional_size + 40 * i
        virtual_size, address, size, raw = struct.unpack_from("<IIII", data, offset + 8)
        sections.append((address, max(size, virtual_size), raw, size))

    def location(rva):
        for address, extent, raw, size in sections:
            delta = rva - address
            if 0 <= delta < extent and delta < size and raw + delta < len(data):
                return raw + delta
        raise ValueError("invalid PE import RVA")

    directory_count = struct.unpack_from("<I", data, optional + 108)[0]
    if (
        directory_count > 13
        and struct.unpack_from("<I", data, optional + 112 + 13 * 8)[0]
    ):
        raise ValueError("delayed Windows imports require explicit packaging review")
    imports = []
    rva = (
        struct.unpack_from("<I", data, optional + 120)[0] if directory_count > 1 else 0
    )
    if not rva:
        return imports
    for index in range(4096):
        descriptor = struct.unpack_from("<IIIII", data, location(rva + index * 20))
        if not any(descriptor):
            return imports
        start = location(descriptor[3])
        end = data.find(b"\0", start, min(start + 4096, len(data)))
        if end < 0:
            raise ValueError("unterminated PE import name")
        imports.append(data[start:end].decode("ascii"))
    raise ValueError("too many PE import descriptors")


def check_binary(path, target):
    data = path.read_bytes()
    arm = target.startswith("aarch64")
    if "windows" in target:
        if data[:2] != b"MZ":
            raise ValueError("not a PE executable: " + str(path))
        offset = struct.unpack_from("<I", data, 0x3C)[0]
        if data[offset : offset + 4] != b"PE\0\0" or struct.unpack_from(
            "<H", data, offset + 4
        )[0] != (0xAA64 if arm else 0x8664):
            raise ValueError("PE architecture mismatch")
        for name in pe_imports(data):
            name = name.lower()
            if (
                name.startswith(("vcruntime", "msvcp", "concrt"))
                or name == "ucrtbased.dll"
                or re.fullmatch(r"msvcr[0-9]+d?\.dll", name)
            ):
                raise ValueError(
                    "Windows package depends on a non-system CRT DLL: " + name
                )
    elif "linux" in target:
        if data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", data, 18)[0] != (
            183 if arm else 62
        ):
            raise ValueError("ELF architecture mismatch")
        offset = struct.unpack_from("<Q", data, 32)[0]
        size, count = struct.unpack_from("<HH", data, 54)
        if any(
            struct.unpack_from("<I", data, offset + i * size)[0] == 3
            for i in range(count)
        ):
            raise ValueError("Linux release must be static (no PT_INTERP)")
    else:
        if data[:4] != b"\xcf\xfa\xed\xfe" or struct.unpack_from("<I", data, 4)[0] != (
            0x100000C if arm else 0x1000007
        ):
            raise ValueError("Mach-O architecture mismatch")


# Shell completions, the man page, the editor grammar and the docs. A system install
# (deb, rpm, AUR) puts each file where its tooling looks; an archive keeps the same files
# under the relative names below. Source paths are relative to the repository root.
COMPLETIONS = [
    ("completions/execute.bash", "share/bash-completion/completions/execute"),
    ("completions/_execute", "share/zsh/site-functions/_execute"),
    ("completions/execute.fish", "share/fish/vendor_completions.d/execute.fish"),
]
MAN_PAGE = "docs/man/execute.1"
GRAMMAR = [
    "editors/vscode/syntaxes/execute.tmLanguage.json",
    "editors/vscode/language-configuration.json",
]
DOCS = ["docs/language.md", "docs/grammar.md", "docs/windows.md", "docs/releases.md"]


def extra_files(system):
    """(source, destination) pairs for the extras, relative to the package prefix."""
    if system:
        completions = COMPLETIONS
        man = [(MAN_PAGE, "share/man/man1/execute.1")]

        def under(source):
            return "share/execute/" + source

    else:
        completions = [(source, source) for source, _ in COMPLETIONS]
        man = [(MAN_PAGE, "man/execute.1")]

        def under(source):
            return source

    pairs = list(completions) + man + [(s, under(s)) for s in GRAMMAR + DOCS]
    missing = [source for source, _ in pairs if not (ROOT / source).is_file()]
    if missing:
        raise ValueError("missing package extras: " + ", ".join(missing))
    return pairs


def populate(root, binaries, target, system=False):
    prefix = root / "usr" if system else root
    bindir = prefix / "bin"
    share = prefix / "share/execute" if system else root
    bindir.mkdir(parents=True)
    share.mkdir(parents=True, exist_ok=True)
    suffix = ".exe" if "windows" in target else ""
    for name in ["execute", "execute-model", "execute-applet"]:
        source = binaries / (name + suffix)
        check_binary(source, target)
        dest = bindir / source.name
        shutil.copyfile(source, dest)
        dest.chmod(0o755)
        if name != "execute":
            # Record the shipped helper hash beside it (issue #515): the
            # interpreter refuses a helper whose content differs from the
            # `<helper>.sha256` sidecar packaged here.
            digest = hashlib.sha256(dest.read_bytes()).hexdigest()
            (bindir / (name + ".sha256")).write_text(
                f"{digest}  {dest.name}\n", encoding="utf-8"
            )
    shutil.copytree(ROOT / "manifests", share / "manifests")
    for name in ["README.md", "LICENSE"]:
        shutil.copyfile(ROOT / name, share / name)
    for source, relative in extra_files(system):
        destination = prefix / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / source, destination)


def archive(root, destination, epoch):
    if destination.suffix == ".zip":
        date = time.gmtime(max(315532800, epoch))[:6]
        with zipfile.ZipFile(
            destination, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9
        ) as out:
            for p in sorted(root.rglob("*")):
                if p.is_file():
                    info = zipfile.ZipInfo(p.relative_to(root.parent).as_posix(), date)
                    info.external_attr = (p.stat().st_mode & 0xFFFF) << 16
                    info.create_system = 3
                    info.compress_type = zipfile.ZIP_DEFLATED
                    out.writestr(info, p.read_bytes())
    else:
        with destination.open("wb") as raw, gzip.GzipFile(
            filename="", mode="wb", fileobj=raw, mtime=epoch
        ) as zipped, tarfile.open(fileobj=zipped, mode="w") as out:
            for p in [root] + sorted(root.rglob("*")):
                info = out.gettarinfo(str(p), p.relative_to(root.parent).as_posix())
                info.uid = info.gid = 0
                info.uname = info.gname = "root"
                info.mtime = epoch
                info.mode = 0o755 if p.is_dir() or p.parent.name == "bin" else 0o644
                out.addfile(info, io.BytesIO(p.read_bytes()) if p.is_file() else None)


def linux_packages(work, binaries, target, dest, value, epoch):
    _, debarch, rpmarch = TARGETS[target]
    pkg = work / "deb"
    populate(pkg, binaries, target, system=True)
    control = pkg / "DEBIAN"
    control.mkdir()
    pv = package_version(value)
    (control / "control").write_text(
        "Package: execute\nVersion: "
        + pv
        + "\nArchitecture: "
        + debarch
        + "\nMaintainer: Execute maintainers <noreply@github.com>\nSection: devel\nPriority: optional\nHomepage: https://github.com/monstercameron/NextGenScriptingLanguage\nDescription: Readable native command workflows\n Typed .program glue, direct pipes, services, cache and live state.\n"
    )
    env = dict(os.environ, SOURCE_DATE_EPOCH=str(epoch))
    run(
        "dpkg-deb",
        "--root-owner-group",
        "--build",
        pkg,
        dest / ("execute_" + value + "_" + debarch + ".deb"),
        env=env,
    )
    rpmroot = work / "rpm"
    for name in ["BUILD", "BUILDROOT", "RPMS", "SOURCES", "SPECS", "SRPMS"]:
        (rpmroot / name).mkdir(parents=True)
    payload = work / "payload"
    populate(payload, binaries, target, system=True)
    # Files outside /usr/share/execute, which the spec lists one by one.
    outside_share_execute = "\n".join(
        "/usr/" + relative
        for _, relative in extra_files(True)
        if not relative.startswith("share/execute/")
    )
    # No shell interpolation of arbitrary input: all paths are controlled build directories.
    spec = rpmroot / "SPECS/execute.spec"
    spec.write_text(
        """Name: execute
Version: %s
Release: 1
Summary: Readable native command workflows
License: MIT
URL: https://github.com/monstercameron/NextGenScriptingLanguage
AutoReqProv: no
%%global debug_package %%{nil}
%%global __os_install_post %%{nil}
%%description
Typed .program glue, direct pipes, services, cache and live state.
%%install
mkdir -p %%{buildroot}/usr
cp -a "%s/usr/." %%{buildroot}/usr/
%%files
/usr/bin/execute
/usr/bin/execute-model
/usr/bin/execute-applet
/usr/share/execute
%s
"""
        % (pv, str(payload), outside_share_execute)
    )
    run(
        "rpmbuild",
        "-bb",
        "--target",
        rpmarch,
        "--define",
        "_topdir " + str(rpmroot),
        "--define",
        "use_source_date_epoch_as_buildtime 1",
        "--define",
        "clamp_mtime_to_source_date_epoch 1",
        spec,
        env=env,
    )
    packages = list((rpmroot / "RPMS").rglob("*.rpm"))
    if len(packages) != 1:
        raise ValueError("expected exactly one RPM")
    shutil.copyfile(packages[0], dest / ("execute-" + value + "-1." + rpmarch + ".rpm"))


DISTROS = ("arch", "debian")
DPKG_LINE = re.compile(r"^([^:\s]+)(?::[^:\s]+)?: (/\S+)$")
INTERNAL_BINARIES = frozenset({"@execute-applet", "@execute-model", "@remote-applet"})
PACKAGE_NAME_RE = re.compile(r"^[A-Za-z0-9@._+][A-Za-z0-9@._+-]*$")
DEBIAN_PACKAGE_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9+.-]+$")
DEBIAN_VERSION_RE = re.compile(r"^[0-9][A-Za-z0-9.+:~-]*$")
COMMAND_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+-]*$")
_INVOCATION_RE = re.compile(
    r'^\s*(?:(?:otherwise\s+if|else\s+if|if|while|and)\s+)?'
    r'(?P<verb>run|then)\s+(?:"(?P<quoted>[^"\n]+)"|(?P<bare>[A-Za-z][A-Za-z0-9_.-]*))(?=\s|$)'
)
SHIM_SHEBANG = "#!/usr/bin/env bash"
SHIM_COMMENT = "# Generated by `execute shim`. Do not edit; regenerate it instead."


def load_manifest_catalog(manifests_dir=None):
    """Load `manifests/*.json` into a `{name: manifest}` mapping."""
    directory = Path(manifests_dir) if manifests_dir is not None else ROOT / "manifests"
    catalog = {}
    for path in sorted(directory.glob("*.json")):
        entry = json.loads(path.read_text(encoding="utf-8"))
        name = entry.get("name")
        if not isinstance(name, str) or not name:
            raise ValueError("manifest missing non-empty name: " + str(path))
        catalog[name] = entry
    return catalog


def is_internal_manifest(entry):
    """Return True when a manifest runs in-process, as a builtin, or via a bundled helper
    that requires no external distro package beyond `execute`."""
    if entry.get("builtin"):
        return True
    if entry.get("binary") in INTERNAL_BINARIES:
        return True
    backend = (entry.get("contract") or {}).get("backend")
    return backend in ("in_process", "remote")


def classify_executables(executables, catalog=None):
    """Separate executable/manifest names into `(internal, external, unresolved)`.

    - `internal`: built-in, in-process, or bundled helper calls needing no external package.
    - `external`: external OS command binaries to map to distro packages.
    - `unresolved`: manifest entries lacking a binary or unknown names when strict.
    """
    internal = set()
    external = set()
    unresolved = []
    for name in sorted(set(executables)):
        if name in INTERNAL_BINARIES:
            internal.add(name)
            continue
        if catalog is not None and name in catalog:
            entry = catalog[name]
            if is_internal_manifest(entry):
                internal.add(name)
            else:
                binary = entry.get("binary")
                if isinstance(binary, str) and binary:
                    external.add(binary)
                else:
                    unresolved.append((name, "manifest has no binary"))
            continue
        external.add(name)
    return sorted(internal), sorted(external), unresolved


def extract_program_invocations(text, catalog=None):
    """Statically extract `(internal, external, unresolved)` invocations from `.program` text.

    Quoted names after `run`/`then` are external command binaries. Unquoted names are
    resolved against `catalog` (loaded from `manifests/*.json`): built-in/in-process
    `@execute-applet` / `@execute-model` / `@remote-applet` entries go to `internal`,
    command-backed manifest entries map to their `binary` in `external`, and missing
    manifest names go to `unresolved`.
    """
    if catalog is None:
        catalog = load_manifest_catalog()
    internal = set()
    external = set()
    unresolved = []
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        match = _INVOCATION_RE.match(line)
        if not match:
            continue
        quoted = match.group("quoted")
        if quoted is not None:
            if quoted in INTERNAL_BINARIES:
                internal.add(quoted)
            else:
                external.add(quoted)
            continue
        verb = match.group("verb")
        bare = match.group("bare")
        if bare in catalog:
            entry = catalog[bare]
            if is_internal_manifest(entry):
                internal.add(bare)
            else:
                binary = entry.get("binary")
                if isinstance(binary, str) and binary:
                    external.add(binary)
                else:
                    unresolved.append((bare, "manifest has no binary"))
        elif verb == "run" or "." in bare:
            unresolved.append((bare, "unknown manifest entry"))
    return sorted(internal), sorted(external), sorted(set(unresolved))


def explain_executables(command, program):
    """Executable names a program invokes, from `explain --json` (summary.executables).

    `command` is the argv prefix that runs execute, for example ["execute"]."""
    out = subprocess.run(
        list(map(str, command)) + ["explain", str(program), "--json"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return executables_from_explain(out)


def executables_from_explain(text):
    names = json.loads(text).get("summary", {}).get("executables")
    if not isinstance(names, list) or not all(isinstance(name, str) for name in names):
        raise ValueError("explain output has no summary.executables list")
    return names


def system_runner(argv):
    """Stdout of a package-database query. Exit 1 means no match, which is an empty answer;
    any other failure (missing database, missing tool) is an error, not a silent gap."""
    done = subprocess.run(argv, capture_output=True, text=True)
    if done.returncode == 1:
        return ""
    if done.returncode != 0:
        raise RuntimeError(" ".join(argv) + " failed: " + done.stderr.strip())
    return done.stdout


def candidate_paths(name):
    """Root-relative paths where a bare or absolute executable name is installed, or None
    when the name cannot name a system executable (relative or empty)."""
    if name.startswith("/"):
        return [name.lstrip("/")]
    if not name or "/" in name or name in (".", ".."):
        return None
    return ["usr/bin/" + name, "usr/sbin/" + name]


def owners(distro, relative, runner):
    """Packages that own one root-relative file, from `pacman -F` or `dpkg -S`."""
    if distro == "arch":
        packages = set()
        package = None
        for line in runner(["pacman", "-F", relative]).splitlines():
            if not line.strip():
                continue
            if line[0].isspace():
                if package and line.strip() == relative:
                    packages.add(package)
            else:
                # Header line: "repo/name version"; the package name follows the repo.
                package = line.split()[0].split("/")[-1]
        return packages
    absolute = "/" + relative
    packages = set()
    for line in runner(["dpkg", "-S", absolute]).splitlines():
        match = DPKG_LINE.match(line.strip())
        if match and match.group(2) == absolute:
            packages.add(match.group(1))
    return packages


def resolve_depends_detailed(executables, distro, runner=system_runner, package_map=None):
    """Resolve external executables to distro packages.

    Returns `(depends, binary_packages, unresolved)`. Built-in/bundled helper names
    (`@execute-applet`, `@execute-model`, `@remote-applet`) are skipped because they
    need no external distro package.
    """
    depends = set()
    binary_packages = {}
    unresolved = []
    mapping = package_map or {}
    for name in executables:
        if name in INTERNAL_BINARIES:
            continue
        if name in mapping:
            package = mapping[name]
            if not isinstance(package, str) or not PACKAGE_NAME_RE.fullmatch(package):
                raise ValueError("not a package name: " + repr(package))
            depends.add(package)
            binary_packages[name] = package
            continue
        relatives = candidate_paths(name)
        if relatives is None:
            unresolved.append((name, "not an installed system executable name"))
            continue
        if runner is None:
            unresolved.append((name, "no " + distro + " package mapping or runner"))
            continue
        found = set()
        for relative in relatives:
            found |= owners(distro, relative, runner)
        if not found:
            unresolved.append((name, "no " + distro + " package owns it"))
        elif len(found) > 1:
            unresolved.append((name, "ambiguous: " + ", ".join(sorted(found))))
        else:
            package = next(iter(found))
            depends.add(package)
            binary_packages[name] = package
    return sorted(depends), dict(sorted(binary_packages.items())), unresolved


def resolve_depends(executables, distro, runner):
    """(depends, unresolved): the packages that own the executables, and each executable
    that no package owns, is ambiguous, or cannot name a system executable."""
    depends, _binary_packages, unresolved = resolve_depends_detailed(
        executables, distro, runner=runner
    )
    return depends, unresolved


def derive_bundle_dependencies(
    programs,
    distro,
    manifests_dir=None,
    execute=None,
    runner=system_runner,
    package_map=None,
    base_depends=("execute",),
    provided_commands=(),
):
    """Derive distro dependencies for a set of `.program` files.

    When `execute` is given, invokes `execute explain --json` for each program and
    separates internal/bundled names from external command binaries. Otherwise, parses
    each `.program` file statically against `manifests/*.json`.
    """
    if distro not in DISTROS:
        raise ValueError("unsupported distro: " + repr(distro))
    program_paths = sorted(Path(p) for p in programs)
    if not program_paths:
        raise ValueError("no .program files provided")
    catalog = load_manifest_catalog(manifests_dir)
    internal = set()
    external = set()
    unresolved = []
    if execute is not None:
        command = list(execute) if isinstance(execute, (list, tuple)) else [execute]
        names = set()
        for program in program_paths:
            names.update(explain_executables(command, program))
        classified_internal, classified_external, classified_unresolved = classify_executables(
            names, catalog=catalog
        )
        internal.update(classified_internal)
        external.update(classified_external)
        unresolved.extend(classified_unresolved)
    else:
        for program in program_paths:
            text = program.read_text(encoding="utf-8")
            p_internal, p_external, p_unresolved = extract_program_invocations(
                text, catalog=catalog
            )
            internal.update(p_internal)
            external.update(p_external)
            unresolved.extend(p_unresolved)
    provided = set(provided_commands)
    external_to_resolve = sorted(name for name in external if name not in provided)
    pkg_depends, binary_packages, dep_unresolved = resolve_depends_detailed(
        external_to_resolve, distro, runner=runner, package_map=package_map
    )
    all_unresolved = sorted(set(unresolved) | set(dep_unresolved))
    base = []
    for pkg in base_depends:
        if not PACKAGE_NAME_RE.fullmatch(pkg):
            raise ValueError("not a package name: " + repr(pkg))
        base.append(pkg)
    depends = sorted(set(base) | set(pkg_depends))
    return {
        "distro": distro,
        "programs": [p.as_posix() for p in program_paths],
        "internal": sorted(internal),
        "external_binaries": sorted(external),
        "provided_commands": sorted(provided & external),
        "binary_packages": binary_packages,
        "package_depends": pkg_depends,
        "depends": depends,
        "unresolved": all_unresolved,
    }


def discover_programs(inputs):
    """Expand files and directories into a sorted list of `.program` Paths."""
    found = []
    for raw in inputs:
        path = Path(raw)
        if path.is_dir():
            found.extend(sorted(p for p in path.rglob("*.program") if p.is_file()))
        elif path.is_file():
            found.append(path)
        else:
            raise ValueError("program path does not exist: " + str(path))
    if not found:
        raise ValueError("no .program files found")
    return sorted(dict.fromkeys(found))


def program_command_name(program_path):
    """Derive the installed command name for a `.program` path.

    Layout conventions:
    - `omarchy-launch-nautilus.program` -> `omarchy-launch-nautilus`
    - `omarchy-toggle-bar/port.program` -> `omarchy-toggle-bar`
    - `omarchy-toggle-bar/main.program` -> `omarchy-toggle-bar`
    """
    path = Path(program_path)
    stem = path.stem
    name = path.parent.name if stem in ("port", "main") and path.parent.name else stem
    if not COMMAND_NAME_RE.fullmatch(name):
        raise ValueError("unsafe command name derived from " + str(path) + ": " + repr(name))
    return name


def collect_bundle_programs(programs):
    """Return sorted `[(command_name, Path), ...]` with unique validated command names."""
    seen = {}
    for raw in programs:
        path = Path(raw)
        name = program_command_name(path)
        if name in seen:
            raise ValueError(
                f"duplicate command name {name!r}: {seen[name]} and {path}"
            )
        seen[name] = path
    return sorted(seen.items())


def _bash_single_quote(text):
    if any(ch in text for ch in ("\n", "\r", "\0")):
        raise ValueError("refusing to quote value containing newline or NUL: " + repr(text))
    return "'" + text.replace("'", "'\\''") + "'"


def render_wrapper_shim(installed_program_path):
    """Render a safe executable Bash shim matching `execute shim`."""
    path_text = str(installed_program_path)
    if not path_text.startswith("/"):
        raise ValueError("wrapper shim requires an absolute program path: " + repr(path_text))
    return (
        SHIM_SHEBANG
        + "\n"
        + SHIM_COMMENT
        + "\nexec execute run "
        + _bash_single_quote(path_text)
        + ' -- "$@"\n'
    )


def debian_control_text(
    pkgname,
    pkgver,
    depends,
    arch="all",
    description=None,
    maintainer="Execute maintainers <noreply@github.com>",
    section="utils",
    priority="optional",
    homepage="https://github.com/monstercameron/NextGenScriptingLanguage",
):
    """Render a deterministic Debian `DEBIAN/control` file for a program bundle."""
    if not DEBIAN_PACKAGE_NAME_RE.fullmatch(pkgname):
        raise ValueError("invalid Debian package name: " + repr(pkgname))
    if not DEBIAN_VERSION_RE.fullmatch(pkgver):
        raise ValueError("invalid Debian package version: " + repr(pkgver))
    for dep in depends:
        if not PACKAGE_NAME_RE.fullmatch(dep):
            raise ValueError("not a package name: " + repr(dep))
    for label, value in (
        ("arch", arch),
        ("maintainer", maintainer),
        ("section", section),
        ("priority", priority),
        ("homepage", homepage),
    ):
        if "\n" in value or "\r" in value or "\0" in value:
            raise ValueError("invalid control field " + label + ": " + repr(value))
    summary = description or ("Packaged Execute programs (" + pkgname + ")")
    if "\n" in summary or "\r" in summary or "\0" in summary:
        raise ValueError("invalid control description: " + repr(summary))
    lines = [
        "Package: " + pkgname,
        "Version: " + pkgver,
        "Section: " + section,
        "Priority: " + priority,
        "Architecture: " + arch,
    ]
    sorted_deps = sorted(set(depends))
    if sorted_deps:
        lines.append("Depends: " + ", ".join(sorted_deps))
    lines.extend(
        [
            "Maintainer: " + maintainer,
            "Homepage: " + homepage,
            "Description: " + summary,
            " Installed .program files with catalog-derived distro dependencies.",
        ]
    )
    return "\n".join(lines) + "\n"


def stage_debian_bundle(
    out,
    pkgname,
    pkgver,
    programs,
    manifests_dir=None,
    execute=None,
    runner=system_runner,
    package_map=None,
    base_depends=("execute",),
    arch="all",
    description=None,
    shims=True,
    install_prefix="/usr/lib",
    bin_dir="/usr/bin",
    allow_unresolved=False,
    exclude_provided=False,
    build_deb=False,
    deb_output=None,
    epoch=0,
):
    """Stage a Debian binary package tree (and optionally build `.deb`) for a set of `.program` files.

    Fails with ValueError (writing nothing to `out`) when unresolved dependencies exist
    unless `allow_unresolved=True`.
    """
    if not DEBIAN_PACKAGE_NAME_RE.fullmatch(pkgname):
        raise ValueError("invalid Debian package name: " + repr(pkgname))
    if not DEBIAN_VERSION_RE.fullmatch(pkgver):
        raise ValueError("invalid Debian package version: " + repr(pkgver))
    if not install_prefix.startswith("/") or "\n" in install_prefix or "\0" in install_prefix:
        raise ValueError("install_prefix must be an absolute path: " + repr(install_prefix))
    if not bin_dir.startswith("/") or "\n" in bin_dir or "\0" in bin_dir:
        raise ValueError("bin_dir must be an absolute path: " + repr(bin_dir))
    entries = collect_bundle_programs(programs)
    provided = [name for name, _ in entries] if exclude_provided else ()
    deps_info = derive_bundle_dependencies(
        [path for _, path in entries],
        distro="debian",
        manifests_dir=manifests_dir,
        execute=execute,
        runner=runner,
        package_map=package_map,
        base_depends=base_depends,
        provided_commands=provided,
    )
    if deps_info["unresolved"] and not allow_unresolved:
        raise ValueError(
            "cannot resolve dependencies: "
            + "; ".join(name + " (" + reason + ")" for name, reason in deps_info["unresolved"])
        )
    control_text = debian_control_text(
        pkgname,
        pkgver,
        deps_info["depends"],
        arch=arch,
        description=description,
    )
    out = Path(out)
    control_dir = out / "DEBIAN"
    lib_dir = out / install_prefix.lstrip("/") / pkgname
    control_dir.mkdir(parents=True, exist_ok=True)
    lib_dir.mkdir(parents=True, exist_ok=True)
    control_path = control_dir / "control"
    control_path.write_text(control_text, encoding="utf-8")
    control_path.chmod(0o644)
    installed_programs = []
    installed_shims = []
    shim_dir = out / bin_dir.lstrip("/")
    if shims:
        shim_dir.mkdir(parents=True, exist_ok=True)
    for cmd_name, source_path in entries:
        dest_program = lib_dir / (cmd_name + ".program")
        shutil.copyfile(source_path, dest_program)
        dest_program.chmod(0o644 if shims else 0o755)
        installed_programs.append(dest_program)
        if shims:
            target_abs = install_prefix.rstrip("/") + "/" + pkgname + "/" + cmd_name + ".program"
            shim_path = shim_dir / cmd_name
            shim_path.write_text(render_wrapper_shim(target_abs), encoding="utf-8")
            shim_path.chmod(0o755)
            installed_shims.append(shim_path)
    deb_path = None
    if build_deb:
        target_deb = Path(deb_output) if deb_output is not None else out.parent / f"{pkgname}_{pkgver}_{arch}.deb"
        env = dict(os.environ, SOURCE_DATE_EPOCH=str(epoch))
        run("dpkg-deb", "--root-owner-group", "--build", out, target_deb, env=env)
        deb_path = target_deb
    return {
        **deps_info,
        "pkgname": pkgname,
        "pkgver": pkgver,
        "arch": arch,
        "control": control_path.as_posix(),
        "installed_programs": [p.as_posix() for p in installed_programs],
        "installed_shims": [p.as_posix() for p in installed_shims],
        "deb_path": deb_path.as_posix() if deb_path is not None else None,
    }


def deps_main(argv):
    parser = argparse.ArgumentParser(
        prog="package.py deps",
        description="Print the distro packages that own the executables the programs invoke. "
        "Queries local file databases only (pacman -F, dpkg -S); it never syncs them.",
    )
    parser.add_argument("programs", nargs="+", type=Path)
    parser.add_argument("--distro", required=True, choices=DISTROS)
    parser.add_argument("--execute", default="execute", help="execute binary to run explain with")
    parser.add_argument("--manifests", type=Path, default=None, help="manifests directory")
    parser.add_argument(
        "--catalog-only",
        action="store_true",
        help="derive dependencies statically from .program files + manifests without running execute",
    )
    parser.add_argument("--json", action="store_true", dest="as_json", help="emit JSON report")
    args = parser.parse_args(argv)
    program_paths = discover_programs(args.programs)
    if args.catalog_only or args.as_json:
        info = derive_bundle_dependencies(
            program_paths,
            distro=args.distro,
            manifests_dir=args.manifests,
            execute=None if args.catalog_only else [args.execute],
            runner=system_runner,
            base_depends=(),
        )
        if args.as_json:
            print(json.dumps(info, indent=2, sort_keys=True))
        else:
            for package in info["package_depends"]:
                print(package)
            for name, reason in info["unresolved"]:
                print("unresolved: " + name + " (" + reason + ")", file=sys.stderr)
        return 1 if info["unresolved"] else 0
    names = set()
    for program in program_paths:
        names.update(explain_executables([args.execute], program))
    depends, unresolved = resolve_depends(sorted(names), args.distro, system_runner)
    for package in depends:
        print(package)
    for name, reason in unresolved:
        print("unresolved: " + name + " (" + reason + ")", file=sys.stderr)
    return 1 if unresolved else 0


def bundle_main(argv):
    parser = argparse.ArgumentParser(
        prog="package.py bundle",
        description="Stage a Debian package tree (and optionally build a .deb) for a set of .program files.",
    )
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--name", required=True, dest="pkgname")
    parser.add_argument("--version", required=True, dest="pkgver")
    parser.add_argument("--distro", choices=("debian",), default="debian")
    parser.add_argument("--arch", default="all")
    parser.add_argument("--description", default=None)
    parser.add_argument("--manifests", type=Path, default=None)
    parser.add_argument("--execute", default=None, help="execute binary to run explain --json with")
    parser.add_argument("--no-shims", action="store_true")
    parser.add_argument("--exclude-provided", action="store_true")
    parser.add_argument("--allow-unresolved", action="store_true")
    parser.add_argument("--build-deb", action="store_true")
    parser.add_argument("--deb-output", type=Path, default=None)
    parser.add_argument("programs", nargs="+", type=Path)
    args = parser.parse_args(argv)
    program_paths = discover_programs(args.programs)
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH") or 0)
    result = stage_debian_bundle(
        args.out,
        args.pkgname,
        args.pkgver,
        program_paths,
        manifests_dir=args.manifests,
        execute=[args.execute] if args.execute else None,
        arch=args.arch,
        description=args.description,
        shims=not args.no_shims,
        exclude_provided=args.exclude_provided,
        allow_unresolved=args.allow_unresolved,
        build_deb=args.build_deb,
        deb_output=args.deb_output,
        epoch=epoch,
    )
    print(json.dumps(result, indent=2, sort_keys=True))
    return 1 if result["unresolved"] else 0


def main():
    if sys.argv[1:2] == ["deps"]:
        sys.exit(deps_main(sys.argv[2:]))
    if sys.argv[1:2] == ["bundle"]:
        sys.exit(bundle_main(sys.argv[2:]))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=TARGETS)
    parser.add_argument("--binaries", required=True, type=Path)
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    parser.add_argument("--linux-packages", action="store_true")
    args = parser.parse_args()
    value = version()
    epoch = int(
        os.environ.get("SOURCE_DATE_EPOCH")
        or subprocess.check_output(
            ["git", "show", "-s", "--format=%ct"], cwd=ROOT, text=True
        ).strip()
    )
    dest = args.output.resolve()
    dest.mkdir(parents=True, exist_ok=True)
    binaries = args.binaries.resolve()
    with tempfile.TemporaryDirectory(prefix="execute-package-") as temp:
        work = Path(temp)
        root = work / ("execute-" + value)
        populate(root, binaries, args.target)
        label = TARGETS[args.target][0]
        name = (
            "execute-"
            + value
            + "-"
            + label
            + (".zip" if "windows" in label else ".tar.gz")
        )
        archive(root, dest / name, epoch)
        if args.linux_packages:
            if "linux" not in args.target:
                parser.error("Linux packages require a Linux target")
            linux_packages(work, binaries, args.target, dest, value, epoch)
    print("Packaged " + label + " " + value)


if __name__ == "__main__":
    main()
