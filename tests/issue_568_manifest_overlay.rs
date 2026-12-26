//! Issue #568: non-default manifest directories reuse the compiled-in bundled
//! index for byte-matching files and parse only extra or modified manifests.

use flow::bundled_manifests;
use flow::manifest::{ManifestCheck, Registry};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn shipped_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

fn copy_shipped_manifests(dest: &Path) -> usize {
    let mut count = 0usize;
    for entry in fs::read_dir(shipped_dir()).expect("read shipped manifests") {
        let entry = entry.expect("dir entry");
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            fs::copy(entry.path(), dest.join(entry.file_name())).expect("copy manifest");
            count += 1;
        }
    }
    count
}

fn write_custom_manifest(dir: &Path, file: &str, name: &str, binary: &str) {
    let json =
        format!(r#"{{"name":"{name}","binary":"{binary}","parameters":{{}},"arguments":[]}}"#);
    fs::write(dir.join(file), json).expect("write custom manifest");
}

#[test]
fn exact_copy_of_shipped_manifests_reuses_entire_bundled_index() {
    let dir = tempdir().unwrap();
    let shipped_count = copy_shipped_manifests(dir.path());

    let loaded = Registry::load(dir.path()).unwrap();
    let bundled = Registry::load_default(dir.path(), ManifestCheck::Lazy).unwrap();

    assert_eq!(loaded.bundled_reuse_count(), shipped_count);
    assert!(loaded.loaded_file_fingerprint().is_some());
    assert_eq!(
        loaded.loaded_file_fingerprint().unwrap().len(),
        shipped_count
    );
    assert_eq!(loaded.applet_names(), bundled.applet_names());

    let loaded_list = loaded.manifests().unwrap();
    let bundled_list = bundled.manifests().unwrap();
    assert_eq!(loaded_list.len(), bundled_list.len());
    for (left, right) in loaded_list.iter().zip(&bundled_list) {
        assert_eq!(
            serde_json::to_value(left).unwrap(),
            serde_json::to_value(right).unwrap()
        );
        assert_eq!(left.origin(), right.origin());
    }
}

#[test]
fn bundled_plus_extra_overlay_reuses_bundled_entries_and_loads_extra() {
    let dir = tempdir().unwrap();
    let shipped_count = copy_shipped_manifests(dir.path());
    write_custom_manifest(dir.path(), "zzz_custom.json", "custom.extra", "printf");

    let eager = Registry::load(dir.path()).unwrap();
    assert_eq!(eager.bundled_reuse_count(), shipped_count);
    assert!(eager.loaded_file_fingerprint().is_some());
    assert_eq!(eager.manifests().unwrap().len(), shipped_count + 1);
    assert_eq!(eager.resolve("cat").unwrap().name, "cat");
    assert_eq!(eager.resolve("custom.extra").unwrap().binary, "printf");
    assert_eq!(
        eager.resolve("custom.extra").unwrap().origin().unwrap(),
        fs::canonicalize(dir.path().join("zzz_custom.json")).unwrap()
    );
    assert_eq!(
        eager.resolve("cat").unwrap().origin().unwrap(),
        fs::canonicalize(dir.path().join("cat.json")).unwrap()
    );

    let lazy = Registry::load_overlay(dir.path(), ManifestCheck::Lazy).unwrap();
    assert_eq!(lazy.bundled_reuse_count(), shipped_count);
    assert!(
        lazy.loaded_file_fingerprint().is_none(),
        "lazy overlay must not expose an unverified fingerprint"
    );
    assert_eq!(lazy.resolve("custom.extra").unwrap().binary, "printf");
    assert_eq!(lazy.resolve("cat").unwrap().name, "cat");
    assert_eq!(lazy.bundled_reuse_count(), shipped_count);
    assert_eq!(lazy.applet_names(), eager.applet_names());

    let full = Registry::load_overlay(dir.path(), ManifestCheck::Full).unwrap();
    assert_eq!(full.bundled_reuse_count(), shipped_count);
    assert!(full.loaded_file_fingerprint().is_some());
}

#[test]
fn modified_bundled_manifest_same_size_and_different_size_override_wins() {
    let dir = tempdir().unwrap();
    let shipped_count = copy_shipped_manifests(dir.path());
    let awk_path = dir.path().join("awk.json");
    let original = fs::read_to_string(&awk_path).unwrap();
    let same_size = original.replace("\"binary\": \"awk\"", "\"binary\": \"sed\"");
    assert_ne!(original, same_size);
    assert_eq!(original.len(), same_size.len());
    fs::write(&awk_path, &same_size).unwrap();

    // Eager load detects the same-size SHA-256 mismatch and overrides with disk content.
    let eager = Registry::load(dir.path()).unwrap();
    assert_eq!(eager.bundled_reuse_count(), shipped_count - 1);
    assert_eq!(eager.resolve("awk").unwrap().binary, "sed");
    assert_eq!(eager.resolve("cat").unwrap().name, "cat");

    // Lazy overlay also refuses to reuse the bundled entry for the tampered file.
    let lazy = Registry::load_overlay(dir.path(), ManifestCheck::Lazy).unwrap();
    assert_eq!(lazy.resolve("awk").unwrap().binary, "sed");
    assert_eq!(lazy.bundled_reuse_count(), shipped_count - 1);
    assert_eq!(lazy.resolve("cat").unwrap().name, "cat");

    // Different-size edit behaves identically.
    let mut larger = same_size;
    larger.push_str("\n  ");
    fs::write(&awk_path, larger).unwrap();
    let resized = Registry::load(dir.path()).unwrap();
    assert_eq!(resized.bundled_reuse_count(), shipped_count - 1);
    assert_eq!(resized.resolve("awk").unwrap().binary, "sed");
}

#[test]
fn small_overlay_and_pure_custom_directories_track_bundled_reuse() {
    let overlay = tempdir().unwrap();
    fs::copy(
        shipped_dir().join("printf.json"),
        overlay.path().join("printf.json"),
    )
    .unwrap();
    write_custom_manifest(overlay.path(), "alpha.json", "custom.alpha", "echo");
    write_custom_manifest(overlay.path(), "omega.json", "custom.omega", "true");

    let registry = Registry::load(overlay.path()).unwrap();
    assert_eq!(registry.bundled_reuse_count(), 1);
    assert_eq!(registry.manifests().unwrap().len(), 3);
    assert_eq!(
        registry.applet_names(),
        vec!["custom.alpha", "custom.omega", "printf"]
    );
    assert_eq!(registry.resolve("printf").unwrap().name, "printf");
    assert_eq!(registry.resolve("custom.alpha").unwrap().binary, "echo");

    let custom_only = tempdir().unwrap();
    write_custom_manifest(custom_only.path(), "only.json", "custom.only", "echo");
    let custom = Registry::load(custom_only.path()).unwrap();
    assert_eq!(custom.bundled_reuse_count(), 0);
    assert_eq!(custom.resolve("custom.only").unwrap().binary, "echo");
}

#[test]
fn duplicate_and_renamed_manifest_rules_are_preserved() {
    // Extra manifest duplicating a bundled name fails whether sorted before or after it.
    for extra_file in ["aaa_dup.json", "zzz_dup.json"] {
        let dir = tempdir().unwrap();
        copy_shipped_manifests(dir.path());
        write_custom_manifest(dir.path(), extra_file, "cat", "echo");

        let eager_err = format!("{:#}", Registry::load(dir.path()).err().unwrap());
        assert!(
            eager_err.contains("duplicate manifest name or phrase"),
            "{extra_file}: {eager_err}"
        );
        let lazy_err = format!(
            "{:#}",
            Registry::load_overlay(dir.path(), ManifestCheck::Lazy)
                .err()
                .unwrap()
        );
        assert!(
            lazy_err.contains("duplicate manifest name or phrase"),
            "{extra_file}: {lazy_err}"
        );
    }

    // Removing the bundled file lets a custom manifest claim its name without conflict.
    let removed = tempdir().unwrap();
    copy_shipped_manifests(removed.path());
    fs::remove_file(removed.path().join("cat.json")).unwrap();
    write_custom_manifest(removed.path(), "replacement.json", "cat", "echo");
    let registry = Registry::load(removed.path()).unwrap();
    assert_eq!(registry.resolve("cat").unwrap().binary, "echo");

    // Modifying a bundled manifest to rename itself works cleanly in both modes and does
    // not falsely conflict with an extra manifest claiming the old name.
    for extra_file in ["aaa_takeover.json", "zzz_takeover.json"] {
        let renamed = tempdir().unwrap();
        copy_shipped_manifests(renamed.path());
        let awk_path = renamed.path().join("awk.json");
        let original = fs::read_to_string(&awk_path).unwrap();
        let renamed_awk = original.replace("\"name\": \"awk\"", "\"name\": \"awk_renamed\"");
        assert_ne!(original, renamed_awk);
        fs::write(&awk_path, renamed_awk).unwrap();
        write_custom_manifest(renamed.path(), extra_file, "awk", "printf");

        let eager = Registry::load(renamed.path()).unwrap();
        assert_eq!(eager.resolve("awk").unwrap().binary, "printf");
        assert_eq!(eager.resolve("awk_renamed").unwrap().binary, "awk");

        let lazy = Registry::load_overlay(renamed.path(), ManifestCheck::Lazy).unwrap();
        assert_eq!(lazy.resolve("awk").unwrap().binary, "printf");
    }

    // Without a replacement, lazy overlay refuses to serve a renamed manifest under the old name.
    let renamed_only = tempdir().unwrap();
    copy_shipped_manifests(renamed_only.path());
    let awk_path = renamed_only.path().join("awk.json");
    let original = fs::read_to_string(&awk_path).unwrap();
    let renamed_awk = original.replace("\"name\": \"awk\"", "\"name\": \"awk_renamed\"");
    fs::write(&awk_path, renamed_awk).unwrap();
    let eager = Registry::load(renamed_only.path()).unwrap();
    assert!(eager.resolve("awk").is_err());
    assert_eq!(eager.resolve("awk_renamed").unwrap().binary, "awk");
    let lazy = Registry::load_overlay(renamed_only.path(), ManifestCheck::Lazy).unwrap();
    assert!(lazy.resolve("awk").is_err());
}

#[test]
fn missing_empty_and_corrupt_manifests_report_errors() {
    let missing_root = tempdir().unwrap();
    let missing = missing_root.path().join("does-not-exist");
    assert!(Registry::load(&missing).is_err());
    assert!(Registry::load_overlay(&missing, ManifestCheck::Lazy).is_err());

    let empty = tempdir().unwrap();
    let empty_err = format!("{:#}", Registry::load(empty.path()).err().unwrap());
    assert!(empty_err.contains("no JSON manifests found"), "{empty_err}");
    let empty_lazy_err = format!(
        "{:#}",
        Registry::load_overlay(empty.path(), ManifestCheck::Lazy)
            .err()
            .unwrap()
    );
    assert!(
        empty_lazy_err.contains("no JSON manifests found"),
        "{empty_lazy_err}"
    );

    // Corrupt extra manifest fails eagerly in both modes.
    let corrupt_extra = tempdir().unwrap();
    copy_shipped_manifests(corrupt_extra.path());
    fs::write(corrupt_extra.path().join("broken.json"), "{").unwrap();
    for result in [
        Registry::load(corrupt_extra.path()),
        Registry::load_overlay(corrupt_extra.path(), ManifestCheck::Lazy),
    ] {
        let message = format!("{:#}", result.err().unwrap());
        assert!(message.contains("invalid manifest"), "{message}");
        assert!(message.contains("broken.json"), "{message}");
    }

    // Corrupt modified bundled manifest fails eagerly in Load/Full, and on first use in Lazy.
    let corrupt_bundled = tempdir().unwrap();
    copy_shipped_manifests(corrupt_bundled.path());
    fs::write(corrupt_bundled.path().join("awk.json"), "{").unwrap();
    let eager_err = format!(
        "{:#}",
        Registry::load(corrupt_bundled.path()).err().unwrap()
    );
    assert!(eager_err.contains("invalid manifest"), "{eager_err}");
    assert!(eager_err.contains("awk.json"), "{eager_err}");

    let lazy = Registry::load_overlay(corrupt_bundled.path(), ManifestCheck::Lazy).unwrap();
    assert_eq!(lazy.resolve("cat").unwrap().name, "cat");
    let lazy_err = format!("{:#}", lazy.resolve("awk").err().unwrap());
    assert!(lazy_err.contains("invalid manifest"), "{lazy_err}");
    assert!(lazy_err.contains("awk.json"), "{lazy_err}");
}

#[cfg(unix)]
#[test]
fn symlinked_entries_in_overlay_directory_are_refused() {
    let dir = tempdir().unwrap();
    copy_shipped_manifests(dir.path());
    let outside = tempdir().unwrap();
    let target = outside.path().join("target.json");
    write_custom_manifest(outside.path(), "target.json", "custom.linked", "echo");
    std::os::unix::fs::symlink(&target, dir.path().join("link.json")).unwrap();

    for result in [
        Registry::load(dir.path()),
        Registry::load_overlay(dir.path(), ManifestCheck::Lazy),
    ] {
        let message = format!("{:#}", result.err().unwrap());
        assert!(
            message.contains("link.json") && message.contains("symbolic link"),
            "{message}"
        );
    }

    // Replacing a bundled-named file with a symlink after lazy load must fail closed on use.
    fs::remove_file(dir.path().join("link.json")).unwrap();
    let lazy = Registry::load_overlay(dir.path(), ManifestCheck::Lazy).unwrap();
    let awk_backup = outside.path().join("awk.json");
    fs::copy(dir.path().join("awk.json"), &awk_backup).unwrap();
    fs::remove_file(dir.path().join("awk.json")).unwrap();
    std::os::unix::fs::symlink(&awk_backup, dir.path().join("awk.json")).unwrap();
    assert!(lazy.resolve("awk").is_err());
}

#[test]
fn bundled_index_lookup_file_and_digest_helper_are_consistent() {
    let index = bundled_manifests::index().expect("bundled index");
    let pos = index.lookup_file("awk.json").expect("awk.json indexed");
    let entry = &index.entries()[pos];
    let bytes = fs::read(shipped_dir().join("awk.json")).unwrap();
    assert_eq!(bytes.len() as u64, entry.bytes());
    let digest: [u8; 32] = {
        use sha2::Digest;
        sha2::Sha256::digest(&bytes).into()
    };
    assert!(entry.sha256_matches(&digest));
    assert_eq!(index.lookup_file("missing.json"), None);
}
