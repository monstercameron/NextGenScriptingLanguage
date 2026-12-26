//! Issue #564: daemon accept-loop decoupling, bounded worker pool / child tracking,
//! `ProgramCache`, and `ManifestCache` reuse for custom `--manifest-dir`.

#[allow(dead_code)]
#[path = "../src/manifest_cache.rs"]
mod manifest_cache;

use flow::manifest::Registry;
use manifest_cache::{ManifestCache, ProgramCache, Source};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

fn restore_modified_time(path: &Path, modified: SystemTime) {
    let mut options = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES);
    }
    #[cfg(not(windows))]
    options.read(true);
    options
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

fn write_manifest(directory: &Path, name: &str) {
    let cat = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/cat.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(cat).unwrap()).unwrap();
    value["name"] = serde_json::Value::String(name.to_owned());
    value["phrases"] = serde_json::json!([format!("{name} copy")]);
    fs::write(
        directory.join(format!("{name}.json")),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
}

fn registry_names(registry: &Registry) -> Vec<String> {
    let mut names: Vec<String> = registry
        .manifests()
        .unwrap()
        .iter()
        .map(|manifest| manifest.name.clone())
        .collect();
    names.sort();
    names
}

#[test]
fn transport_kind_matches_platform() {
    #[cfg(unix)]
    assert_eq!(
        flow::agent::daemon::transport_kind(),
        flow::agent::daemon::TransportKind::UnixSocket
    );
    #[cfg(not(unix))]
    assert_eq!(
        flow::agent::daemon::transport_kind(),
        flow::agent::daemon::TransportKind::Unsupported
    );
}

#[test]
fn program_cache_hits_and_invalidates_on_edit_including_same_size_restored_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.program");
    let source_a = "run printf with message \"alpha\"\n";
    let source_b = "run printf with message \"bravo\"\n";
    assert_eq!(source_a.len(), source_b.len());
    fs::write(&path, source_a).unwrap();

    let mut cache = ProgramCache::new(4);
    let mut parses = 0usize;
    let first = cache
        .load_with(&path, |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    let second = cache
        .load_with(&path, |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 1, "unchanged program must hit ProgramCache");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(cache.len(), 1);

    // Same-size edit with restored mtime must invalidate via SHA-256.
    let before_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, source_b).unwrap();
    restore_modified_time(&path, before_mtime);
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        before_mtime
    );

    let updated = cache
        .load_with(&path, |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 2, "edited program must miss and re-parse");
    assert_ne!(first, updated);
    assert_eq!(
        cache.len(),
        1,
        "edit must replace prior entry for same path"
    );
}

#[test]
fn program_cache_evicts_least_recently_used_at_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = (0..3)
        .map(|i| {
            let path = dir.path().join(format!("p{i}.program"));
            fs::write(&path, format!("run printf with message \"m{i}\"\n")).unwrap();
            path
        })
        .collect();

    let mut cache = ProgramCache::new(2);
    let mut parses = 0usize;
    for path in &paths[..2] {
        cache
            .load_with(path, |src| {
                parses += 1;
                flow::parser::parse(src)
            })
            .unwrap();
    }
    assert_eq!(parses, 2);
    assert_eq!(cache.len(), 2);

    // Touch p0 so p1 becomes least recently used.
    cache
        .load_with(&paths[0], |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 2, "touching p0 must hit cache");

    // Inserting p2 must evict p1 while keeping p0.
    cache
        .load_with(&paths[2], |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 3);
    assert_eq!(cache.len(), 2);
    assert!(cache.contains_path(&paths[0]));
    assert!(!cache.contains_path(&paths[1]));
    assert!(cache.contains_path(&paths[2]));

    // Re-loading p0 hits; re-loading evicted p1 parses again.
    cache
        .load_with(&paths[0], |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 3);
    cache
        .load_with(&paths[1], |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 4);
}

#[cfg(unix)]
#[test]
fn program_cache_bypasses_and_evicts_untrusted_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("script.program");
    fs::write(&path, "run printf with message \"safe\"\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let mut cache = ProgramCache::new(4);
    cache.load(&path).unwrap();
    assert!(cache.contains_path(&path));

    // World-writable file must evict prior entry and bypass caching.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    let mut parses = 0usize;
    cache
        .load_with(&path, |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 1);
    assert!(!cache.contains_path(&path));

    // Symlink leaf must also bypass caching.
    let link = dir.path().join("link.program");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    cache
        .load_with(&link, |src| {
            parses += 1;
            flow::parser::parse(src)
        })
        .unwrap();
    assert_eq!(parses, 2);
    assert!(!cache.contains_path(&link));
}

#[test]
fn manifest_cache_reuses_and_invalidates_custom_manifest_dir() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "alpha");
    // Use a non-canonical path form (`dir/./`) to verify canonical-path reuse.
    let alias = dir.path().join(".");
    let canonical = fs::canonicalize(dir.path()).unwrap();

    let mut cache = ManifestCache::new(4);
    let mut builds = 0usize;
    let first = cache
        .load(Source::Directory(alias), || {
            builds += 1;
            Registry::load(dir.path())
        })
        .unwrap();
    let second = cache
        .load(Source::Directory(canonical.clone()), || {
            builds += 1;
            Registry::load(dir.path())
        })
        .unwrap();
    assert_eq!(
        builds, 1,
        "custom --manifest-dir must hit warm ManifestCache across equivalent paths"
    );
    assert_eq!(registry_names(&first), vec!["alpha".to_owned()]);
    assert_eq!(registry_names(&second), vec!["alpha".to_owned()]);
    assert_eq!(cache.len(), 1);

    // Adding a manifest invalidates the custom directory entry.
    write_manifest(dir.path(), "beta");
    let third = cache
        .load(Source::Directory(canonical.clone()), || {
            builds += 1;
            Registry::load(dir.path())
        })
        .unwrap();
    assert_eq!(builds, 2);
    assert_eq!(
        registry_names(&third),
        vec!["alpha".to_owned(), "beta".to_owned()]
    );

    // Same-size edit with restored mtime invalidates via SHA-256.
    let beta_path = dir.path().join("beta.json");
    let before_mtime = fs::metadata(&beta_path).unwrap().modified().unwrap();
    let original = fs::read_to_string(&beta_path).unwrap();
    let changed = original.replace("beta", "brav");
    assert_eq!(changed.len(), original.len());
    fs::write(&beta_path, changed).unwrap();
    restore_modified_time(&beta_path, before_mtime);

    let fourth = cache
        .load(Source::Directory(canonical), || {
            builds += 1;
            Registry::load(dir.path())
        })
        .unwrap();
    assert_eq!(builds, 3);
    assert_eq!(
        registry_names(&fourth),
        vec!["alpha".to_owned(), "brav".to_owned()]
    );
}

#[cfg(unix)]
mod unix_daemon_concurrency_tests {
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    struct DaemonGuard(Option<Child>);

    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn default_socket_under(runtime_dir: &Path) -> PathBuf {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        runtime_dir
            .join(format!("execute-{uid}"))
            .join("daemon.sock")
    }

    fn daemon_command(runtime_dir: &Path, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
        command
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env_remove("EXECUTE_DAEMON")
            .env_remove("EXECUTE_DAEMON_ACCEPT_CONTEXT")
            .env_remove("EXECUTE_DAEMON_MAX_RUNS")
            .arg("daemon")
            .args(arguments);
        command
    }

    fn try_raw_request(socket: &Path, operation: &str, timeout: Duration) -> Option<Value> {
        let mut stream = UnixStream::connect(socket).ok()?;
        stream.set_read_timeout(Some(timeout)).ok()?;
        let request = format!("{{\"protocol\":\"execute.daemon/1\",\"op\":\"{operation}\"}}\n");
        stream.write_all(request.as_bytes()).ok()?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let count = stream.read(&mut byte).ok()?;
            if count == 0 || byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        serde_json::from_slice(&line).ok()
    }

    fn raw_request(socket: &Path, operation: &str, timeout: Duration) -> Value {
        try_raw_request(socket, operation, timeout).expect("daemon request succeeded")
    }

    fn serve_in_background(runtime_dir: &Path) -> (DaemonGuard, PathBuf) {
        let socket = default_socket_under(runtime_dir);
        let child = daemon_command(runtime_dir, &["serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon serve");
        let daemon = DaemonGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(reply) = try_raw_request(&socket, "status", Duration::from_secs(2)) {
                if reply["running"] == true {
                    return (daemon, socket);
                }
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not start within 10 s"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn silent_client_does_not_block_accept_loop_for_second_client() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut daemon, socket) = serve_in_background(runtime.path());

        // Hold multiple silent/incomplete clients open across the 2 s IO_TIMEOUT window.
        let mut silent_clients = Vec::new();
        for _ in 0..3 {
            let mut silent = UnixStream::connect(&socket).unwrap();
            silent.write_all(b"{").unwrap();
            silent_clients.push(silent);
        }
        thread::sleep(Duration::from_millis(50));

        // A second client sending ping/status must complete well below IO_TIMEOUT (2 s).
        let started = Instant::now();
        let ping = raw_request(&socket, "ping", Duration::from_secs(1));
        let status = raw_request(&socket, "status", Duration::from_secs(1));
        let elapsed = started.elapsed();

        assert_eq!(ping["ok"], true, "unexpected ping reply: {ping}");
        assert_eq!(status["running"], true, "unexpected status reply: {status}");
        assert!(
            elapsed < Duration::from_millis(500),
            "silent clients stalled accept loop for {elapsed:?}"
        );

        let stop = raw_request(&socket, "stop", Duration::from_secs(2));
        assert_eq!(stop["stopping"], true);
        drop(silent_clients);

        let child = daemon.0.as_mut().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "daemon did not stop cleanly");
            thread::sleep(Duration::from_millis(20));
        }
        daemon.0 = None;
        assert!(!socket.exists(), "socket remained after clean stop");
    }
}
