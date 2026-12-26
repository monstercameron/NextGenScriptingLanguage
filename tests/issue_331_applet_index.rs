use flow::modules::{
    generate_program_module_manifest, install_applet_package, install_from_index,
    package_provenance_report, parse_applet_index, remove_applet_package, remove_installed,
    review_applet_package, search_applet_index, search_index, sign_applet_package,
    validate_package_capabilities, verify_applet_package_dir, verify_applet_package_signature,
    AppletIndex, AppletIndexFile, AppletIndexPackage, AppletInstallLock, AppletInstallOutcome,
    AppletPackageSignature, AppletReview, APPLET_INDEX_FORMAT, APPLET_PACKAGE_MANIFEST_FILE,
    APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

const SOURCE: &str = "define a program named describe\n  accept text as text\n  run \"printf\" with arguments [\"{\\\"text\\\":\\\"%s\\\"}\", text]\n";
const LIBRARY: &str = "src/library.program";
const SOURCE_URL: &str = "https://example.invalid/packages/notes-1.0.0.tar";

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn zero_digest() -> String {
    "0".repeat(64)
}

/// Writes a two-file package (manifest and program source) and returns the
/// index entry that describes its current bytes.
fn write_package(
    dir: &Path,
    name: &str,
    capabilities: &[&str],
    effects: &[&str],
) -> AppletIndexPackage {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join(LIBRARY), SOURCE).unwrap();
    let text = generate_program_module_manifest(&dir.join(LIBRARY), dir, name, "1.0.0", "describe")
        .unwrap();
    let mut manifest: Value = serde_json::from_str(&text).unwrap();
    manifest["exports"]["describe"]["capabilities"] = json!(capabilities);
    manifest["exports"]["describe"]["effects"] = json!(effects);
    fs::write(
        dir.join(APPLET_PACKAGE_MANIFEST_FILE),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    package_entry(dir, name)
}

fn package_entry(dir: &Path, name: &str) -> AppletIndexPackage {
    let mut files = Vec::new();
    for path in [APPLET_PACKAGE_MANIFEST_FILE, LIBRARY] {
        let bytes = fs::read(dir.join(path)).unwrap();
        files.push(AppletIndexFile {
            path: path.to_owned(),
            sha256: digest(&bytes),
            size: u64::try_from(bytes.len()).unwrap(),
        });
    }
    AppletIndexPackage {
        name: name.to_owned(),
        version: "1.0.0".into(),
        description: Some("Notes helpers".into()),
        source: SOURCE_URL.into(),
        files,
        signature: None,
    }
}

fn index_entry(name: &str, description: Option<&str>) -> Value {
    let mut entry = json!({
        "name": name,
        "version": "1.0.0",
        "source": SOURCE_URL,
        "files": [{"path": APPLET_PACKAGE_MANIFEST_FILE, "sha256": zero_digest(), "size": 1}],
    });
    if let Some(description) = description {
        entry["description"] = json!(description);
    }
    entry
}

fn index_json(packages: Value) -> String {
    json!({"format_version": 1, "packages": packages}).to_string()
}

fn refusal(text: &str) -> String {
    format!("{:#}", parse_applet_index(text.as_bytes()).unwrap_err())
}

#[test]
fn index_parses_strictly_and_search_is_deterministic() {
    let text = index_json(json!([
        index_entry("zeta.tools", Some("Calendar helpers")),
        index_entry("alpha", None),
    ]));
    let index = parse_applet_index(text.as_bytes()).unwrap();
    let names = |query: &str| {
        search_applet_index(&index, query)
            .iter()
            .map(|package| package.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(""), ["alpha", "zeta.tools"]);
    assert_eq!(names("ALP"), ["alpha"]);
    assert_eq!(names("calendar"), ["zeta.tools"]);
    assert!(names("missing").is_empty());

    let unknown_top = json!({"format_version": 1, "packages": [], "extra": true}).to_string();
    assert!(refusal(&unknown_top).contains("unknown field"));

    let mut unknown_package = index_entry("alpha", None);
    unknown_package["maintainer"] = json!("someone");
    assert!(refusal(&index_json(json!([unknown_package]))).contains("unknown field"));

    let wrong_format = json!({"format_version": 2, "packages": []}).to_string();
    assert!(refusal(&wrong_format).contains("unsupported applet index format"));

    let duplicate = index_json(json!([
        index_entry("alpha", None),
        index_entry("ALPHA", None)
    ]));
    assert!(refusal(&duplicate).contains("more than once"));

    assert!(refusal(&index_json(json!([index_entry("../evil", None)])))
        .contains("invalid applet package name"));

    let mut bad_version = index_entry("alpha", None);
    bad_version["version"] = json!("1.0");
    assert!(refusal(&index_json(json!([bad_version]))).contains("version"));

    let mut no_source = index_entry("alpha", None);
    no_source["source"] = json!("");
    assert!(refusal(&index_json(json!([no_source]))).contains("source must be"));

    let mut bad_digest = index_entry("alpha", None);
    bad_digest["files"][0]["sha256"] = json!("XYZ");
    assert!(refusal(&index_json(json!([bad_digest]))).contains("64-character"));

    let mut no_files = index_entry("alpha", None);
    no_files["files"] = json!([]);
    assert!(refusal(&index_json(json!([no_files]))).contains("between 1 and"));
}

#[test]
fn hostile_listed_paths_are_refused_before_the_filesystem() {
    let hostile = [
        "../escape.program",
        "/etc/passwd",
        "src\\main.program",
        "C:/evil.program",
        "C:evil.program",
        "src/../../x",
        "./a.program",
        "src//a.program",
        "src/./a.program",
        "src/",
        "",
        "src/\u{7}.program",
    ];
    // The directory does not exist: any filesystem access would fail with a
    // different message, so "unsafe path" proves the path check ran first.
    let missing = Path::new("definitely/not/a/real/package/dir");
    for path in hostile {
        let mut entry = index_entry("alpha", None);
        entry["files"][0]["path"] = json!(path);
        assert!(
            parse_applet_index(index_json(json!([entry])).as_bytes()).is_err(),
            "{path:?} parsed"
        );
        let package = AppletIndexPackage {
            name: "alpha".into(),
            version: "1.0.0".into(),
            description: None,
            source: SOURCE_URL.into(),
            files: vec![AppletIndexFile {
                path: path.into(),
                sha256: zero_digest(),
                size: 1,
            }],
            signature: None,
        };
        let error = format!(
            "{:#}",
            verify_applet_package_dir(&package, missing).unwrap_err()
        );
        assert!(error.contains("unsafe path"), "{path:?}: {error}");
    }
}

#[test]
fn verify_names_the_file_for_extra_missing_and_mismatched_content() {
    let temp = tempdir().unwrap();
    let dir = temp.path().join("downloaded");
    let package = write_package(&dir, "notes", &[], &[]);
    verify_applet_package_dir(&package, &dir).unwrap();
    let original = fs::read(dir.join(LIBRARY)).unwrap();

    fs::write(dir.join("src/extra.program"), "unlisted").unwrap();
    let error = format!(
        "{:#}",
        verify_applet_package_dir(&package, &dir).unwrap_err()
    );
    assert!(
        error.contains("unlisted file \"src/extra.program\""),
        "{error}"
    );
    fs::remove_file(dir.join("src/extra.program")).unwrap();

    fs::create_dir(dir.join("stray")).unwrap();
    let error = format!(
        "{:#}",
        verify_applet_package_dir(&package, &dir).unwrap_err()
    );
    assert!(error.contains("unlisted directory \"stray\""), "{error}");
    fs::remove_dir(dir.join("stray")).unwrap();

    let edited = SOURCE.replacen("describe", "Describe", 1);
    assert_eq!(edited.len(), SOURCE.len());
    fs::write(dir.join(LIBRARY), &edited).unwrap();
    let listed = package
        .files
        .iter()
        .find(|file| file.path == LIBRARY)
        .unwrap()
        .sha256
        .clone();
    let error = format!(
        "{:#}",
        verify_applet_package_dir(&package, &dir).unwrap_err()
    );
    assert!(
        error.contains("\"src/library.program\" SHA-256 mismatch"),
        "{error}"
    );
    assert!(error.contains(&listed), "{error}");
    assert!(error.contains(&digest(edited.as_bytes())), "{error}");

    fs::write(dir.join(LIBRARY), format!("{SOURCE}# more\n")).unwrap();
    let error = format!(
        "{:#}",
        verify_applet_package_dir(&package, &dir).unwrap_err()
    );
    assert!(error.contains("\"src/library.program\" is"), "{error}");
    assert!(error.contains("bytes, but the index lists"), "{error}");

    fs::remove_file(dir.join(LIBRARY)).unwrap();
    let error = format!(
        "{:#}",
        verify_applet_package_dir(&package, &dir).unwrap_err()
    );
    assert!(
        error.contains("missing listed file \"src/library.program\""),
        "{error}"
    );

    fs::write(dir.join(LIBRARY), &original).unwrap();
    verify_applet_package_dir(&package, &dir).unwrap();
}

#[cfg(unix)]
#[test]
fn symlinks_inside_a_package_are_refused() {
    let temp = tempdir().unwrap();
    let dir = temp.path().join("downloaded");
    let package = write_package(&dir, "notes", &[], &[]);
    std::os::unix::fs::symlink(dir.join(LIBRARY), dir.join("src/alias.program")).unwrap();
    let error = format!(
        "{:#}",
        verify_applet_package_dir(&package, &dir).unwrap_err()
    );
    assert!(error.contains("symbolic link"), "{error}");
}

#[test]
fn review_reports_declared_capabilities_and_refuses_undeclared_effects() {
    let temp = tempdir().unwrap();
    let good = temp.path().join("good");
    let package = write_package(&good, "notes", &["filesystem.read"], &["filesystem.read"]);
    let review = review_applet_package(&package, &good).unwrap();
    assert!(review.refusals.is_empty(), "{:?}", review.refusals);
    assert_eq!(review.exports.len(), 1);
    assert_eq!(review.exports[0].name, "describe");
    assert_eq!(review.exports[0].capabilities, ["filesystem.read"]);
    assert_eq!(review.exports[0].effects[0].effect, "filesystem.read");
    assert_eq!(review.exports[0].effects[0].category, "reads");

    let bad = temp.path().join("bad");
    let package = write_package(&bad, "undeclared", &[], &["process.exec"]);
    let review = review_applet_package(&package, &bad).unwrap();
    assert!(review.exports.is_empty());
    assert_eq!(review.refusals.len(), 1);
    assert!(
        review.refusals[0].contains("effects must be unique and included in its capabilities"),
        "{:?}",
        review.refusals
    );
}

#[test]
fn install_writes_a_lock_and_a_second_install_is_unchanged() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("downloaded");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let package = write_package(&source, "notes", &["filesystem.read"], &["filesystem.read"]);
    let shown = review_applet_package(&package, &source).unwrap();

    let first = install_applet_package(&package, &source, &user, &shown).unwrap();
    assert_eq!(first.outcome, AppletInstallOutcome::Installed);
    assert_eq!(
        first.directory,
        fs::canonicalize(&user).unwrap().join("notes")
    );
    assert_eq!(
        fs::read(first.directory.join(LIBRARY)).unwrap(),
        SOURCE.as_bytes()
    );

    let lock: AppletInstallLock =
        serde_json::from_slice(&fs::read(&first.lock_path).unwrap()).unwrap();
    assert_eq!(lock.root, "notes");
    assert_eq!(lock.source, SOURCE_URL);
    assert_eq!(lock.packages["notes"].version, "1.0.0");
    assert_eq!(
        lock.packages["notes"].manifest,
        PathBuf::from(APPLET_PACKAGE_MANIFEST_FILE)
    );
    assert_eq!(
        lock.packages["notes"].source_sha256,
        digest(SOURCE.as_bytes())
    );
    assert_eq!(lock.files.len(), 2);
    assert_eq!(lock.files[LIBRARY].sha256, digest(SOURCE.as_bytes()));
    assert_eq!(
        lock.files[LIBRARY].size,
        u64::try_from(SOURCE.len()).unwrap()
    );

    let second = install_applet_package(&package, &source, &user, &shown).unwrap();
    assert_eq!(second.outcome, AppletInstallOutcome::Unchanged);
    let leftovers = fs::read_dir(&user)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    verify_applet_package_dir(&package, &first.directory).unwrap();
}

#[test]
fn install_refuses_unshown_reviews_refused_packages_and_different_existing_directories() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("downloaded");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let package = write_package(&source, "notes", &["filesystem.read"], &["filesystem.read"]);
    let shown = review_applet_package(&package, &source).unwrap();

    let mut altered: AppletReview = shown.clone();
    altered.exports.clear();
    let error = format!(
        "{:#}",
        install_applet_package(&package, &source, &user, &altered).unwrap_err()
    );
    assert!(
        error.contains("differ from the review that was shown"),
        "{error}"
    );
    assert!(!user.join("notes").exists());

    let installed = install_applet_package(&package, &source, &user, &shown).unwrap();
    fs::write(installed.directory.join(LIBRARY), "edited\n").unwrap();
    let error = format!(
        "{:#}",
        install_applet_package(&package, &source, &user, &shown).unwrap_err()
    );
    assert!(error.contains("not byte-identical"), "{error}");
    assert_eq!(
        fs::read_to_string(installed.directory.join(LIBRARY)).unwrap(),
        "edited\n"
    );

    let undeclared_source = temp.path().join("undeclared");
    let undeclared = write_package(&undeclared_source, "undeclared", &[], &["process.exec"]);
    let refused = review_applet_package(&undeclared, &undeclared_source).unwrap();
    let error = format!(
        "{:#}",
        install_applet_package(&undeclared, &undeclared_source, &user, &refused).unwrap_err()
    );
    assert!(error.contains("is refused"), "{error}");
    assert!(!user.join("undeclared").exists());
    assert!(!user.join("undeclared.lock").exists());
}

#[test]
fn remove_refuses_local_edits_and_otherwise_deletes_only_listed_files() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("downloaded");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let package = write_package(&source, "notes", &["filesystem.read"], &["filesystem.read"]);
    let shown = review_applet_package(&package, &source).unwrap();
    let installed = install_applet_package(&package, &source, &user, &shown).unwrap();

    let library = installed.directory.join(LIBRARY);
    fs::write(&library, "edited\n").unwrap();
    let error = format!("{:#}", remove_applet_package("notes", &user).unwrap_err());
    assert!(error.contains("changed since install"), "{error}");
    assert_eq!(fs::read_to_string(&library).unwrap(), "edited\n");
    assert!(installed.lock_path.is_file());

    fs::write(&library, SOURCE).unwrap();
    let removal = remove_applet_package("notes", &user).unwrap();
    assert_eq!(
        removal.removed_files,
        [APPLET_PACKAGE_MANIFEST_FILE, LIBRARY]
    );
    assert!(removal.directory_removed);
    assert!(!installed.directory.exists());
    assert!(!installed.lock_path.exists());
}

#[test]
fn remove_keeps_files_the_user_added() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("downloaded");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let package = write_package(&source, "notes", &[], &[]);
    let shown = review_applet_package(&package, &source).unwrap();
    let installed = install_applet_package(&package, &source, &user, &shown).unwrap();
    fs::write(installed.directory.join("notes.txt"), "mine").unwrap();

    let removal = remove_applet_package("notes", &user).unwrap();
    assert!(!removal.directory_removed);
    assert!(!installed.directory.join(LIBRARY).exists());
    assert_eq!(
        fs::read_to_string(installed.directory.join("notes.txt")).unwrap(),
        "mine"
    );
    assert!(!installed.lock_path.exists());
}

#[test]
fn remove_refuses_a_missing_listed_file_and_unsafe_names() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("downloaded");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let package = write_package(&source, "notes", &[], &[]);
    let shown = review_applet_package(&package, &source).unwrap();
    let installed = install_applet_package(&package, &source, &user, &shown).unwrap();
    fs::remove_file(installed.directory.join(APPLET_PACKAGE_MANIFEST_FILE)).unwrap();

    let error = format!("{:#}", remove_applet_package("notes", &user).unwrap_err());
    assert!(error.contains("missing or not a regular file"), "{error}");
    assert!(installed.directory.join(LIBRARY).is_file());
    assert!(installed.lock_path.is_file());

    assert!(remove_applet_package("../notes", &user).is_err());
    assert!(remove_applet_package("notes/x", &user).is_err());
}

fn grants(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn trusted_keys(entries: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    entries
        .iter()
        .map(|(id, key)| ((*id).to_owned(), (*key).to_vec()))
        .collect()
}

fn local_package_entry(dir: &Path, name: &str, source: String) -> AppletIndexPackage {
    let mut entry = package_entry(dir, name);
    entry.source = source;
    entry
}

#[test]
fn search_index_matches_deterministically_by_name_and_description() {
    let text = index_json(json!([
        index_entry("zeta.tools", Some("Calendar helpers")),
        index_entry("alpha", Some("Notes indexing")),
        index_entry("middle", None),
    ]));
    let index = parse_applet_index(text.as_bytes()).unwrap();
    let names = |query: &str| {
        search_index(&index, query)
            .iter()
            .map(|package| package.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(""), ["alpha", "middle", "zeta.tools"]);
    assert_eq!(names("MID"), ["middle"]);
    assert_eq!(names("calendar"), ["zeta.tools"]);
    assert_eq!(names("notes"), ["alpha"]);
    assert!(names("nonexistent").is_empty());
}

#[test]
fn install_from_index_verifies_signature_and_records_provenance() {
    let temp = tempdir().unwrap();
    let archive = temp.path().join("archive");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let mut package = write_package(
        &archive,
        "notes",
        &["filesystem.read"],
        &["filesystem.read"],
    );
    let canonical_archive = fs::canonicalize(&archive).unwrap();
    package.source = canonical_archive.to_string_lossy().into_owned();
    let key = b"super-secret-signing-key-32bytes".to_vec();
    package.signature = Some(sign_applet_package(&package, "release-2026", &key).unwrap());

    let index = AppletIndex {
        format_version: APPLET_INDEX_FORMAT,
        packages: vec![package.clone()],
    };
    let parsed = parse_applet_index(&serde_json::to_vec(&index).unwrap()).unwrap();
    let keys = trusted_keys(&[("release-2026", &key)]);
    verify_applet_package_signature(&parsed.packages[0], &keys).unwrap();

    let installed = install_from_index(&parsed, "notes", &user, &keys).unwrap();
    assert_eq!(installed.outcome, AppletInstallOutcome::Installed);
    assert_eq!(
        fs::read(installed.directory.join(LIBRARY)).unwrap(),
        SOURCE.as_bytes()
    );

    let lock: AppletInstallLock =
        serde_json::from_slice(&fs::read(&installed.lock_path).unwrap()).unwrap();
    let report = package_provenance_report(&lock).unwrap();
    assert_eq!(report.package, "notes");
    assert_eq!(report.version, "1.0.0");
    assert_eq!(report.interface_version, 1);
    assert_eq!(report.source, package.source);
    assert_eq!(report.lock_version, 1);
    assert!(report.signature_verified);
    assert_eq!(report.signature_key_id.as_deref(), Some("release-2026"));
    assert_eq!(
        report.signature_algorithm.as_deref(),
        Some(APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256)
    );
    assert!(report.payload_sha256.is_some());
    assert_eq!(report.file_count, 2);
    assert_eq!(
        report.total_bytes,
        report.files.iter().map(|file| file.size).sum::<u64>()
    );
    assert_eq!(report.packages.len(), 1);
    assert_eq!(report.packages[0].name, "notes");

    // Structured report round-trips cleanly through JSON for explain / applets list.
    let encoded = serde_json::to_value(&report).unwrap();
    assert_eq!(encoded["package"], "notes");
    assert_eq!(encoded["signature_verified"], true);
    assert_eq!(encoded["signature_key_id"], "release-2026");
    let decoded: flow::modules::AppletProvenanceReport = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, report);

    // Reinstalling the identical verified package is a no-op.
    let second = install_from_index(&parsed, "notes", &user, &keys).unwrap();
    assert_eq!(second.outcome, AppletInstallOutcome::Unchanged);
}

#[test]
fn install_from_index_accepts_unsigned_only_without_trusted_keys() {
    let temp = tempdir().unwrap();
    let archive = temp.path().join("archive");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let _ = write_package(
        &archive,
        "notes",
        &["filesystem.read"],
        &["filesystem.read"],
    );
    let canonical_archive = fs::canonicalize(&archive).unwrap();
    let file_url = format!(
        "file://{}",
        canonical_archive.to_string_lossy().replace('\\', "/")
    );
    let package = local_package_entry(&canonical_archive, "notes", file_url);
    let index = AppletIndex {
        format_version: APPLET_INDEX_FORMAT,
        packages: vec![package],
    };

    let keys = trusted_keys(&[("k1", b"key-bytes")]);
    let error = format!(
        "{:#}",
        install_from_index(&index, "notes", &user, &keys).unwrap_err()
    );
    assert!(error.contains("unsigned"), "{error}");
    assert!(!user.join("notes").exists());

    let installed = install_from_index(&index, "notes", &user, &BTreeMap::new()).unwrap();
    assert_eq!(installed.outcome, AppletInstallOutcome::Installed);
    let lock: AppletInstallLock =
        serde_json::from_slice(&fs::read(&installed.lock_path).unwrap()).unwrap();
    let report = package_provenance_report(&lock).unwrap();
    assert!(!report.signature_verified);
    assert_eq!(report.signature_key_id, None);
    assert!(report.payload_sha256.is_some());
}

#[test]
fn install_from_index_refuses_tampered_digest_bad_signature_and_remote_sources() {
    let temp = tempdir().unwrap();
    let archive = temp.path().join("archive");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let mut package = write_package(
        &archive,
        "notes",
        &["filesystem.read"],
        &["filesystem.read"],
    );
    let canonical_archive = fs::canonicalize(&archive).unwrap();
    package.source = canonical_archive.to_string_lossy().into_owned();
    let key = b"trusted-signing-key-value".to_vec();
    package.signature = Some(sign_applet_package(&package, "main", &key).unwrap());
    let keys = trusted_keys(&[("main", &key)]);

    // Untrusted key id.
    let error = format!(
        "{:#}",
        install_from_index(
            &AppletIndex {
                format_version: APPLET_INDEX_FORMAT,
                packages: vec![package.clone()],
            },
            "notes",
            &user,
            &trusted_keys(&[("other", &key)]),
        )
        .unwrap_err()
    );
    assert!(error.contains("untrusted key"), "{error}");
    assert!(!user.join("notes").exists());

    // Wrong signature value.
    let mut forged = package.clone();
    forged.signature = Some(AppletPackageSignature {
        key_id: "main".into(),
        algorithm: APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256.into(),
        value: "f".repeat(64),
    });
    let error = format!(
        "{:#}",
        install_from_index(
            &AppletIndex {
                format_version: APPLET_INDEX_FORMAT,
                packages: vec![forged],
            },
            "notes",
            &user,
            &keys,
        )
        .unwrap_err()
    );
    assert!(error.contains("signature verification failed"), "{error}");
    assert!(!user.join("notes").exists());

    // Unsupported signature algorithm rejected at parse time.
    let mut bad_alg = json!({
        "name": "notes",
        "version": "1.0.0",
        "source": package.source,
        "files": [{"path": APPLET_PACKAGE_MANIFEST_FILE, "sha256": zero_digest(), "size": 1}],
        "signature": {"key_id": "main", "algorithm": "none", "value": zero_digest()},
    });
    assert!(
        refusal(&index_json(json!([bad_alg.clone()]))).contains("unsupported signature algorithm")
    );
    bad_alg["signature"]["algorithm"] = json!(APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256);
    bad_alg["signature"]["key_id"] = json!("../bad");
    assert!(refusal(&index_json(json!([bad_alg]))).contains("invalid applet signing key id"));

    // Remote URL and relative path are refused offline.
    let mut remote = package.clone();
    remote.source = SOURCE_URL.into();
    remote.signature = Some(sign_applet_package(&remote, "main", &key).unwrap());
    let error = format!(
        "{:#}",
        install_from_index(
            &AppletIndex {
                format_version: APPLET_INDEX_FORMAT,
                packages: vec![remote],
            },
            "notes",
            &user,
            &keys,
        )
        .unwrap_err()
    );
    assert!(error.contains("remote URL"), "{error}");

    let mut relative = package.clone();
    relative.source = "relative/archive".into();
    relative.signature = Some(sign_applet_package(&relative, "main", &key).unwrap());
    let error = format!(
        "{:#}",
        install_from_index(
            &AppletIndex {
                format_version: APPLET_INDEX_FORMAT,
                packages: vec![relative],
            },
            "notes",
            &user,
            &keys,
        )
        .unwrap_err()
    );
    assert!(error.contains("absolute local directory path"), "{error}");

    // Tampered file content on disk fails SHA-256 verification even when signature is valid.
    let edited = SOURCE.replacen("describe", "Describe", 1);
    fs::write(archive.join(LIBRARY), edited).unwrap();
    let error = format!(
        "{:#}",
        install_from_index(
            &AppletIndex {
                format_version: APPLET_INDEX_FORMAT,
                packages: vec![package],
            },
            "notes",
            &user,
            &keys,
        )
        .unwrap_err()
    );
    assert!(error.contains("SHA-256 mismatch"), "{error}");
    assert!(!user.join("notes").exists());
    assert!(!user.join("notes.lock").exists());
}

#[test]
fn validate_package_capabilities_denies_unapproved_and_undeclared_grants() {
    let temp = tempdir().unwrap();
    let dir = temp.path().join("pkg");
    let package = write_package(
        &dir,
        "notes",
        &["filesystem.read", "network.http"],
        &["filesystem.read"],
    );
    let review = review_applet_package(&package, &dir).unwrap();

    validate_package_capabilities(&review, &grants(&["filesystem.read", "network.http"])).unwrap();

    let error = format!(
        "{:#}",
        validate_package_capabilities(&review, &grants(&["filesystem.read"])).unwrap_err()
    );
    assert!(error.contains("unapproved capabilities/effects"), "{error}");
    assert!(error.contains("network.http"), "{error}");

    let error = format!(
        "{:#}",
        validate_package_capabilities(&review, &BTreeSet::new()).unwrap_err()
    );
    assert!(error.contains("filesystem.read"), "{error}");
    assert!(error.contains("network.http"), "{error}");

    // Effect not listed in declared capabilities is rejected even if in allowed_grants.
    let mut forged_review = review.clone();
    forged_review.exports[0]
        .capabilities
        .retain(|cap| cap != "filesystem.read");
    let error = format!(
        "{:#}",
        validate_package_capabilities(
            &forged_review,
            &grants(&["filesystem.read", "network.http"])
        )
        .unwrap_err()
    );
    assert!(
        error.contains("without declaring it as a capability"),
        "{error}"
    );

    // Review carrying refusals is rejected regardless of grants.
    let bad_dir = temp.path().join("bad");
    let bad_pkg = write_package(&bad_dir, "bad", &[], &["process.exec"]);
    let bad_review = review_applet_package(&bad_pkg, &bad_dir).unwrap();
    let error = format!(
        "{:#}",
        validate_package_capabilities(&bad_review, &grants(&["process.exec"])).unwrap_err()
    );
    assert!(error.contains("is refused"), "{error}");
}

#[test]
fn remove_installed_cleans_lockfile_and_files_atomically() {
    let temp = tempdir().unwrap();
    let archive = temp.path().join("archive");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let mut package = write_package(
        &archive,
        "notes",
        &["filesystem.read"],
        &["filesystem.read"],
    );
    package.source = fs::canonicalize(&archive)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let key = b"atomic-remove-test-key".to_vec();
    package.signature = Some(sign_applet_package(&package, "k", &key).unwrap());
    let index = AppletIndex {
        format_version: APPLET_INDEX_FORMAT,
        packages: vec![package],
    };
    let installed =
        install_from_index(&index, "notes", &user, &trusted_keys(&[("k", &key)])).unwrap();

    // Tampered file refuses removal without deleting anything.
    fs::write(installed.directory.join(LIBRARY), "modified\n").unwrap();
    let error = format!("{:#}", remove_installed(&user, "notes").unwrap_err());
    assert!(error.contains("nothing was deleted"), "{error}");
    assert!(installed.lock_path.is_file());
    assert!(installed
        .directory
        .join(APPLET_PACKAGE_MANIFEST_FILE)
        .is_file());

    // Restoring the verified file allows clean atomic removal with no staging leftovers.
    fs::write(installed.directory.join(LIBRARY), SOURCE).unwrap();
    let removal = remove_installed(&user, "notes").unwrap();
    assert!(removal.directory_removed);
    assert_eq!(
        removal.removed_files,
        [APPLET_PACKAGE_MANIFEST_FILE, LIBRARY]
    );
    assert!(!installed.directory.exists());
    assert!(!installed.lock_path.exists());
    let leftovers = fs::read_dir(&user)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn provenance_report_rejects_bad_lock_version_and_missing_root() {
    let temp = tempdir().unwrap();
    let archive = temp.path().join("archive");
    let user = temp.path().join("user");
    fs::create_dir(&user).unwrap();
    let package = write_package(&archive, "notes", &[], &[]);
    let shown = review_applet_package(&package, &archive).unwrap();
    let installed = install_applet_package(&package, &archive, &user, &shown).unwrap();
    let lock: AppletInstallLock =
        serde_json::from_slice(&fs::read(&installed.lock_path).unwrap()).unwrap();

    let report = package_provenance_report(&lock).unwrap();
    assert!(!report.signature_verified);
    assert_eq!(report.payload_sha256, None);
    assert_eq!(report.file_count, 2);

    let mut wrong_version = lock.clone();
    wrong_version.lock_version = 99;
    assert!(format!(
        "{:#}",
        package_provenance_report(&wrong_version).unwrap_err()
    )
    .contains("unsupported applet install lock version"));

    let mut missing_root = lock;
    missing_root.packages.clear();
    assert!(format!(
        "{:#}",
        package_provenance_report(&missing_root).unwrap_err()
    )
    .contains("missing root package entry"));
}
