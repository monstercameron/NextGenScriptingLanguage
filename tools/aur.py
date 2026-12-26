#!/usr/bin/env python3
"""Render the AUR PKGBUILDs for one release: pin the version, and the checksums of the
release inputs when they are given. Without inputs the checksums stay SKIP, which is for
local inspection only; publishing requires the inputs. Python 3.9+."""
import argparse
import hashlib
import re
import shutil
import subprocess
from pathlib import Path

from package import explain_executables, resolve_depends, system_runner
from release import ROOT, version as release_version

PACKAGES = ["execute-bin", "execute"]
BINARY_ARCHES = {"x86_64": "linux-x64", "aarch64": "linux-arm64"}
PACKAGE_NAME = re.compile(r"[A-Za-z0-9@._+-]+")
SHA256_HEX = re.compile(r"[0-9a-f]{64}")


def arch_pkgver(value):
    """Normalize a SemVer release version to an Arch pkgver that sorts before the final release.
    For example, '0.9.0-rc.5' -> '0.9.0rc5' (vercmp 0.9.0rc5 0.9.0 == -1)."""
    core, sep, pre = value.partition("-")
    if not sep:
        return core
    return core + re.sub(r"[-.]", "", pre)


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def substitute(text, pattern, replacement):
    text, count = re.subn(pattern, lambda _: replacement, text, flags=re.MULTILINE)
    if count != 1:
        raise ValueError("expected exactly one match for " + pattern)
    return text


def pin(text, value):
    """Set the release tag and the normalized Arch pkgver derived from it.
    Arch's pkgver takes no hyphen, and prerelease versions like '0.9.0rc5' sort before '0.9.0'."""
    text = substitute(text, r"^_tag=.*$", "_tag=" + value)
    return substitute(text, r"^pkgver=.*$", "pkgver=" + arch_pkgver(value))


def parse_srcinfo(text):
    """Parse key = value entries from `makepkg --printsrcinfo` output."""
    fields = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        fields.setdefault(key.strip(), []).append(value.strip())
    return fields


def verify_srcinfo(
    text,
    pkgname,
    expected_pkgver,
    require_checksums=False,
    checksum_arches=None,
):
    """Validate .SRCINFO metadata against the expected package name, normalized pkgver,
    expanded source URLs, and (when required) real SHA-256 checksums."""
    fields = parse_srcinfo(text)
    if fields.get("pkgbase") != [pkgname]:
        raise ValueError(
            "expected .SRCINFO pkgbase " + repr(pkgname) + ", got " + repr(fields.get("pkgbase"))
        )
    if fields.get("pkgname") != [pkgname]:
        raise ValueError(
            "expected .SRCINFO pkgname " + repr(pkgname) + ", got " + repr(fields.get("pkgname"))
        )
    if fields.get("pkgver") != [expected_pkgver]:
        raise ValueError(
            "expected .SRCINFO pkgver "
            + repr(expected_pkgver)
            + ", got "
            + repr(fields.get("pkgver"))
        )
    pkgrels = fields.get("pkgrel") or []
    if not pkgrels or not all(rel.isdigit() and int(rel) >= 1 for rel in pkgrels):
        raise ValueError("invalid .SRCINFO pkgrel: " + repr(pkgrels))

    source_keys = sorted(k for k in fields if k == "source" or k.startswith("source_"))
    if not source_keys:
        raise ValueError(".SRCINFO defines no source entries")
    for key in source_keys:
        for entry in fields[key]:
            if "$_tag" in entry or "${_tag}" in entry:
                raise ValueError(".SRCINFO " + key + " contains unexpanded _tag: " + entry)

    if require_checksums:
        if checksum_arches and pkgname == "execute-bin":
            keys = ["sha256sums_" + arch for arch in checksum_arches]
        else:
            keys = sorted(k for k in fields if k == "sha256sums" or k.startswith("sha256sums_"))
        if not keys:
            raise ValueError(".SRCINFO defines no sha256sums entries")
        for key in keys:
            values = fields.get(key)
            if not values:
                raise ValueError(".SRCINFO is missing " + key)
            for digest in values:
                if not SHA256_HEX.fullmatch(digest):
                    raise ValueError(
                        ".SRCINFO " + key + " has non-SHA256 checksum: " + repr(digest)
                    )
    return fields


def render_srcinfo(pkgdir):
    """Run `makepkg --printsrcinfo` in `pkgdir` and return its output."""
    result = subprocess.run(
        ["makepkg", "--printsrcinfo"],
        cwd=str(pkgdir),
        capture_output=True,
        text=True,
        check=True,
    )
    return result.stdout


def verify_pkgbuild_srcinfo(
    pkgdir,
    pkgname,
    expected_pkgver,
    require_checksums=False,
    checksum_arches=None,
    write_path=None,
):
    """Generate and validate .SRCINFO for a rendered PKGBUILD directory."""
    srcinfo = render_srcinfo(pkgdir)
    verify_srcinfo(
        srcinfo,
        pkgname,
        expected_pkgver,
        require_checksums=require_checksums,
        checksum_arches=checksum_arches,
    )
    if write_path is not None:
        Path(write_path).write_text(srcinfo)
    return srcinfo


def pin_checksum(text, array, digest):
    return substitute(text, r"^" + array + r"=\(.*\)$", array + "=('" + digest + "')")


def depends_line(packages):
    """The PKGBUILD depends array naming each package. Names must be plain package names,
    so nothing from a program's output can break out of the quoting."""
    for package in packages:
        if not PACKAGE_NAME.fullmatch(package):
            raise ValueError("not a package name: " + repr(package))
    return "depends=(" + " ".join("'" + package + "'" for package in packages) + ")"


def pin_depends(text, packages):
    """Set the depends array of a PKGBUILD template to the given packages."""
    return substitute(text, r"^depends=\(.*\)$", depends_line(packages))


def program_depends(programs, distro, execute=("execute",), runner=system_runner):
    """Packages that own every executable the programs invoke, from `explain --json`.
    An executable that no package owns, or that is ambiguous, fails here, so a package
    never ships with a silent dependency gap."""
    if distro != "arch":
        raise ValueError("PKGBUILD depends are only generated for arch, not " + distro)
    names = set()
    for program in programs:
        names.update(explain_executables(list(execute), program))
    depends, unresolved = resolve_depends(sorted(names), distro, runner)
    if unresolved:
        raise ValueError(
            "cannot resolve dependencies: "
            + "; ".join(name + " (" + reason + ")" for name, reason in unresolved)
        )
    return depends


def render_program(out, template, programs, distro="arch", execute=("execute",), runner=system_runner):
    """Write out/PKGBUILD from a template whose depends array is derived from the programs.
    Nothing is written when any executable cannot be resolved."""
    depends = program_depends(programs, distro, execute=execute, runner=runner)
    text = pin_depends(Path(template).read_text(), depends)
    out.mkdir(parents=True, exist_ok=True)
    (out / "PKGBUILD").write_text(text)
    return depends


def git_tags(repo=ROOT):
    """Return the release tags (without the leading v), newest first, as git sorts them."""
    result = subprocess.run(
        ["git", "-C", str(repo), "tag", "--list", "v*", "--sort=-v:refname"],
        capture_output=True,
        text=True,
        check=True,
    )
    return [tag[1:] for tag in result.stdout.split() if tag.startswith("v")]


def render(
    out,
    value,
    linux_x64=None,
    linux_arm64=None,
    source=None,
    root=ROOT,
    tags=None,
    allow_untagged=False,
    write_srcinfo=False,
):
    """Write one directory per package under `out`, each with its PKGBUILD and the inputs
    it needs, named as the PKGBUILD names them, so makepkg finds them without downloading.
    The release must already exist as a git tag unless `allow_untagged=True` (used for
    pre-tag CI validation), so release publishing never names a missing tag."""
    if value != release_version(root):
        raise ValueError("version " + value + " is not the repository version")
    if not allow_untagged:
        known = git_tags() if tags is None else tags
        if value not in known:
            raise ValueError("no git tag v" + value + " to render the AUR packages from")
    binaries = {"x86_64": linux_x64, "aarch64": linux_arm64}
    expected_pkgver = arch_pkgver(value)
    for name in PACKAGES:
        target = out / name
        target.mkdir(parents=True, exist_ok=True)
        text = pin(
            (root / "packaging/aur" / name / "PKGBUILD").read_text(), value
        )
        checksum_arches = []
        require_checksums = False
        if name == "execute-bin":
            for arch, label in BINARY_ARCHES.items():
                archive = binaries[arch]
                if archive is None:
                    continue
                staged = "execute-" + value + "-" + label + ".tar.gz"
                shutil.copyfile(archive, target / staged)
                text = pin_checksum(text, "sha256sums_" + arch, sha256(target / staged))
                checksum_arches.append(arch)
            require_checksums = bool(checksum_arches)
        else:
            if source is not None:
                staged = "NextGenScriptingLanguage-" + value + ".tar.gz"
                shutil.copyfile(source, target / staged)
                text = pin_checksum(text, "sha256sums", sha256(target / staged))
                require_checksums = True
        (target / "PKGBUILD").write_text(text)
        if write_srcinfo:
            verify_pkgbuild_srcinfo(
                target,
                name,
                expected_pkgver,
                require_checksums=require_checksums,
                checksum_arches=checksum_arches or None,
                write_path=target / ".SRCINFO",
            )
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    render_parser = sub.add_parser("render")
    render_parser.add_argument("--out", required=True, type=Path)
    render_parser.add_argument("--linux-x64", type=Path)
    render_parser.add_argument("--linux-arm64", type=Path)
    render_parser.add_argument("--source", type=Path)
    render_parser.add_argument("--allow-untagged", action="store_true")
    render_parser.add_argument("--verify-srcinfo", action="store_true")
    srcinfo_parser = sub.add_parser("verify-srcinfo")
    srcinfo_parser.add_argument("--pkgdir", required=True, type=Path)
    srcinfo_parser.add_argument("--pkgname", required=True, choices=PACKAGES)
    srcinfo_parser.add_argument("--version", dest="pkg_version")
    srcinfo_parser.add_argument("--arch", action="append", dest="arches")
    srcinfo_parser.add_argument("--require-checksums", action="store_true")
    srcinfo_parser.add_argument("--write", type=Path)
    program_parser = sub.add_parser("program")
    program_parser.add_argument("--out", required=True, type=Path)
    program_parser.add_argument("--template", required=True, type=Path)
    program_parser.add_argument("--execute", default="execute")
    program_parser.add_argument("programs", nargs="+", type=Path)
    args = parser.parse_args()
    if args.command == "render":
        render(
            args.out,
            release_version(),
            linux_x64=args.linux_x64,
            linux_arm64=args.linux_arm64,
            source=args.source,
            allow_untagged=args.allow_untagged,
            write_srcinfo=args.verify_srcinfo,
        )
        print("Rendered " + ", ".join(PACKAGES) + " in " + str(args.out))
    elif args.command == "verify-srcinfo":
        value = args.pkg_version or release_version()
        expected_pkgver = arch_pkgver(value)
        verify_pkgbuild_srcinfo(
            args.pkgdir,
            args.pkgname,
            expected_pkgver,
            require_checksums=args.require_checksums,
            checksum_arches=args.arches,
            write_path=args.write,
        )
        print("Verified .SRCINFO for " + args.pkgname + " " + expected_pkgver)
    elif args.command == "program":
        depends = render_program(
            args.out, args.template, args.programs, execute=[args.execute]
        )
        print("Rendered " + str(args.out / "PKGBUILD") + " depends " + " ".join(depends))


if __name__ == "__main__":
    main()
