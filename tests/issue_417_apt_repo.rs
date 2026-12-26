//! Issue #417: signed APT repository generator, DEB822 signed-by sources
//! template, documentation, and release.yml apt-repo staging job contracts.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn project_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn project_file(relative: &str) -> String {
    let path = project_path(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)
            .unwrap_or_else(|error| panic!("create {}: {error}", dir.display()));
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn execute_sources_uses_deb822_https_and_signed_by_pinning() {
    let sources = project_file("packaging/apt/execute.sources");
    let lower = sources.to_ascii_lowercase();
    assert!(
        !lower.contains("apt-key"),
        "execute.sources must never use deprecated apt-key"
    );
    assert!(
        !lower.contains("trusted=yes") && !lower.contains("trusted: yes"),
        "execute.sources must never disable APT signature verification"
    );
    for expected in [
        "Types: deb",
        "URIs: https://",
        "Suites: stable",
        "Components: main",
        "Architectures: amd64 arm64",
        "Signed-By: /usr/share/keyrings/execute-archive-keyring.gpg",
    ] {
        assert!(
            sources.contains(expected),
            "packaging/apt/execute.sources is missing {expected:?}"
        );
    }
}

#[test]
fn apt_readme_documents_signed_repo_and_launchpad_ppa_honestly() {
    let readme = project_file("packaging/apt/README.md");
    for expected in [
        "packaging/apt/build_apt_repo.py",
        "packaging/apt/execute.sources",
        "Signed-By:",
        "execute-archive-keyring.gpg",
        "APT_GPG_PRIVATE_KEY",
        "Launchpad PPA",
        "1.89.0",
        "unattended-upgrades",
        "--allow-unsigned",
        "--require-signed",
    ] {
        assert!(
            readme.contains(expected),
            "packaging/apt/README.md is missing {expected:?}"
        );
    }
}

#[test]
fn build_apt_repo_end_to_end_and_tamper_detection() {
    let tmp = TempDirGuard::new("execute-issue-417-apt");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = r##"
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile

repo_root = Path(sys.argv[1])
work = Path(sys.argv[2])
sys.path.insert(0, str(repo_root / "packaging" / "apt"))
import build_apt_repo as apt

def ar_member(name: str, payload: bytes) -> bytes:
    header = (
        f"{name:<16}"
        f"{0:<12}"
        f"{0:<6}"
        f"{0:<6}"
        f"{'100644':<8}"
        f"{len(payload):<10}"
        "`\n"
    ).encode("ascii")
    out = header + payload
    if len(payload) % 2 == 1:
        out += b"\n"
    return out

def make_deb(dest: Path, version: str, arch: str, payload_marker: bytes) -> Path:
    control_text = (
        "Package: execute\n"
        f"Version: {version}\n"
        f"Architecture: {arch}\n"
        "Maintainer: Execute maintainers <noreply@github.com>\n"
        "Section: devel\n"
        "Priority: optional\n"
        "Homepage: https://github.com/monstercameron/NextGenScriptingLanguage\n"
        "Description: Readable native command workflows\n"
        " Synthetic fixture package for APT repository tests.\n"
    ).encode("utf-8")

    ctrl_buf = io.BytesIO()
    with tarfile.open(fileobj=ctrl_buf, mode="w:gz") as tf:
        info = tarfile.TarInfo("./control")
        info.size = len(control_text)
        info.mode = 0o644
        info.mtime = 0
        tf.addfile(info, io.BytesIO(control_text))

    data_buf = io.BytesIO()
    with tarfile.open(fileobj=data_buf, mode="w:gz") as tf:
        info = tarfile.TarInfo("./usr/bin/execute")
        info.size = len(payload_marker)
        info.mode = 0o755
        info.mtime = 0
        tf.addfile(info, io.BytesIO(payload_marker))

    deb_bytes = (
        b"!<arch>\n"
        + ar_member("debian-binary", b"2.0\n")
        + ar_member("control.tar.gz", ctrl_buf.getvalue())
        + ar_member("data.tar.gz", data_buf.getvalue())
    )
    dest.write_bytes(deb_bytes)
    return dest

debs_dir = work / "debs"
debs_dir.mkdir()
amd64_deb = make_deb(debs_dir / "execute_0.9.0_amd64.deb", "0.9.0", "amd64", b"amd64-bin")
arm64_deb = make_deb(debs_dir / "execute_0.9.0_arm64.deb", "0.9.0", "arm64", b"arm64-bin")
rc_deb = make_deb(debs_dir / "execute_0.9.1-rc.1_amd64.deb", "0.9.1~rc.1", "amd64", b"rc-bin")

out_dir = work / "apt-repo"
sources_template = repo_root / "packaging" / "apt" / "execute.sources"

# Must refuse unsigned builds without allow_unsigned.
try:
    apt.build_apt_repo([amd64_deb], out_dir, suite="stable")
except ValueError:
    pass
else:
    raise AssertionError("expected ValueError when unsigned without allow_unsigned")

res_stable = apt.build_apt_repo(
    [amd64_deb, arm64_deb],
    out_dir,
    suite="stable",
    arches=("amd64", "arm64"),
    allow_unsigned=True,
    sources_template=sources_template,
)
assert res_stable["signed"] is False
assert res_stable["packages"] == {"amd64": 1, "arm64": 1}

res_pre = apt.build_apt_repo(
    [rc_deb],
    out_dir,
    suite="prerelease",
    arches=("amd64", "arm64"),
    allow_unsigned=True,
    sources_template=sources_template,
)
assert res_pre["packages"] == {"amd64": 1, "arm64": 0}

for expected in [
    out_dir / "pool/main/e/execute/execute_0.9.0_amd64.deb",
    out_dir / "pool/main/e/execute/execute_0.9.0_arm64.deb",
    out_dir / "pool/main/e/execute/execute_0.9.1-rc.1_amd64.deb",
    out_dir / "dists/stable/main/binary-amd64/Packages",
    out_dir / "dists/stable/main/binary-amd64/Packages.gz",
    out_dir / "dists/stable/main/binary-arm64/Packages",
    out_dir / "dists/stable/main/binary-arm64/Packages.gz",
    out_dir / "dists/stable/Release",
    out_dir / "dists/prerelease/Release",
    out_dir / "execute.sources",
]:
    assert expected.is_file(), f"missing expected artifact: {expected}"

verified = apt.verify_apt_repo(out_dir, sources_path=out_dir / "execute.sources")
assert set(verified["suites"]) == {"stable", "prerelease"}

# Verify Release hashes explicitly cover Packages and Packages.gz for both arches.
release_text = (out_dir / "dists/stable/Release").read_text(encoding="utf-8")
for field in ("MD5Sum:", "SHA256:", "SHA512:"):
    assert field in release_text, f"Release missing {field}"

# Tamper with .deb payload and confirm verify_apt_repo fails.
pool_deb = out_dir / "pool/main/e/execute/execute_0.9.0_amd64.deb"
orig_deb = pool_deb.read_bytes()
pool_deb.write_bytes(orig_deb + b"!")
try:
    apt.verify_apt_repo(out_dir, suite="stable")
except ValueError:
    pass
else:
    raise AssertionError("verify_apt_repo should reject tampered .deb")
pool_deb.write_bytes(orig_deb)

# Tamper with Packages file and confirm verify_apt_repo fails.
packages_file = out_dir / "dists/stable/main/binary-amd64/Packages"
orig_packages = packages_file.read_text(encoding="utf-8")
packages_file.write_text(orig_packages + "\n# tampered\n", encoding="utf-8")
try:
    apt.verify_apt_repo(out_dir, suite="stable")
except ValueError:
    pass
else:
    raise AssertionError("verify_apt_repo should reject tampered Packages")
packages_file.write_text(orig_packages, encoding="utf-8")

# Tamper with a Release SHA256 digest entry and confirm verify_apt_repo fails.
release_file = out_dir / "dists/stable/Release"
orig_release = release_file.read_text(encoding="utf-8")
lines = orig_release.splitlines()
in_sha256 = False
tampered = False
for idx, line in enumerate(lines):
    if line == "SHA256:":
        in_sha256 = True
        continue
    if in_sha256 and line.startswith(" "):
        parts = line.strip().split()
        flipped = ("0" if parts[0][0] != "0" else "1") + parts[0][1:]
        lines[idx] = f" {flipped} {parts[1]} {parts[2]}"
        tampered = True
        break
assert tampered, "failed to locate SHA256 entry in Release"
release_file.write_text("\n".join(lines) + "\n", encoding="utf-8")
try:
    apt.verify_apt_repo(out_dir, suite="stable")
except ValueError:
    pass
else:
    raise AssertionError("verify_apt_repo should reject tampered Release")
release_file.write_text(orig_release, encoding="utf-8")

# Tamper with execute.sources to add deprecated apt-key / Trusted: yes.
bad_sources = work / "bad.sources"
bad_sources.write_text(
    sources_template.read_text(encoding="utf-8") + "Trusted: yes\n",
    encoding="utf-8",
)
try:
    apt.verify_apt_repo(out_dir, suite="stable", sources_path=bad_sources)
except ValueError:
    pass
else:
    raise AssertionError("verify_apt_repo should reject Trusted: yes")

bad_sources.write_text(
    sources_template.read_text(encoding="utf-8") + "# apt-key add -\n",
    encoding="utf-8",
)
try:
    apt.verify_apt_repo(out_dir, suite="stable", sources_path=bad_sources)
except ValueError:
    pass
else:
    raise AssertionError("verify_apt_repo should reject apt-key")

# Confirm require_signed rejects unsigned repo.
try:
    apt.verify_apt_repo(out_dir, suite="stable", require_signed=True)
except ValueError:
    pass
else:
    raise AssertionError("require_signed should reject unsigned repo")

# If gpg is installed, test real signing and signature verification end-to-end.
if shutil.which("gpg"):
    gpg_home = work / "gnupg"
    gpg_home.mkdir()
    os.chmod(gpg_home, 0o700)
    batch_cfg = work / "gpg-batch.txt"
    batch_cfg.write_text(
        "%no-protection\n"
        "Key-Type: RSA\n"
        "Key-Length: 2048\n"
        "Name-Real: Execute Test Signing Key\n"
        "Name-Email: test@example.invalid\n"
        "Expire-Date: 1d\n"
        "%commit\n",
        encoding="utf-8",
    )
    subprocess.run(
        ["gpg", "--batch", "--homedir", str(gpg_home), "--gen-key", str(batch_cfg)],
        check=True,
        capture_output=True,
    )
    signed_dir = work / "apt-repo-signed"
    signed_res = apt.build_apt_repo(
        [amd64_deb, arm64_deb],
        signed_dir,
        suite="stable",
        arches=("amd64", "arm64"),
        gpg_key="test@example.invalid",
        gpg_homedir=gpg_home,
        sources_template=sources_template,
    )
    assert signed_res["signed"] is True
    apt.verify_apt_repo(
        signed_dir,
        suite="stable",
        sources_path=signed_dir / "execute.sources",
        require_signed=True,
    )
    # Tampering with signed Release must fail GPG signature verification.
    signed_release = signed_dir / "dists/stable/Release"
    orig_signed_release = signed_release.read_text(encoding="utf-8")
    signed_release.write_text(orig_signed_release + "\n", encoding="utf-8")
    try:
        apt.verify_apt_repo(signed_dir, suite="stable", require_signed=True)
    except (ValueError, RuntimeError):
        pass
    else:
        raise AssertionError("tampered signed Release must fail verification")
    signed_release.write_text(orig_signed_release, encoding="utf-8")
"##;

    let output = Command::new("python3")
        .args(["-c", script])
        .arg(root)
        .arg(tmp.path())
        .output()
        .expect("run python3 APT repo test");
    assert!(
        output.status.success(),
        "build_apt_repo.py end-to-end test failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn release_workflow_apt_repo_job_pins_actions_and_is_valid_yaml() {
    let path = project_path(".github/workflows/release.yml");
    let workflow = project_file(".github/workflows/release.yml");
    for expected in [
        "\n  oci:\n",
        "\n  oci-manifest:\n",
        "\n  apt-repo:\n",
        "packaging/apt/build_apt_repo.py",
        "packaging/apt/execute.sources",
        "APT_GPG_PRIVATE_KEY",
        "--allow-unsigned",
        "--require-signed",
    ] {
        assert!(
            workflow.contains(expected),
            "release.yml is missing {expected:?}"
        );
    }

    for line in workflow.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("- uses:")
            .or_else(|| trimmed.strip_prefix("uses:"))
        else {
            continue;
        };
        let target = rest
            .split('#')
            .next()
            .expect("action reference before comment")
            .trim();
        if target.starts_with("./") {
            continue;
        }
        let (_action, sha) = target
            .split_once('@')
            .unwrap_or_else(|| panic!("unpinned action reference: {target}"));
        assert!(
            sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "action must be pinned to a 40-char lowercase commit SHA: {target}"
        );
    }

    match Command::new("ruby")
        .args([
            "-ryaml",
            "-e",
            "YAML.safe_load_file(ARGV[0], aliases: true)",
        ])
        .arg(&path)
        .output()
    {
        Ok(output) => assert!(
            output.status.success(),
            "release.yml failed YAML validation:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("spawn ruby YAML check: {error}"),
    }
}
