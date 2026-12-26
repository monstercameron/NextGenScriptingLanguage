use super::{absence, invalid, optional_bool, AppletError, ExecutionContext};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_CACHE_ENTRIES: usize = 512;

type PathDigest = [u8; 32];
type CacheKey = (PathDigest, String);

#[derive(Clone, Debug)]
enum CachedMatch {
    /// Result of stopping at the first executable match.
    First(Option<PathBuf>),
    /// Complete ordered list of executable matches across PATH.
    All(Vec<PathBuf>),
}

#[derive(Default)]
struct LookupCache {
    entries: HashMap<CacheKey, CachedMatch>,
    order: VecDeque<CacheKey>,
    #[cfg(test)]
    hits: u64,
    #[cfg(test)]
    misses: u64,
}

impl LookupCache {
    fn get_first(&mut self, key: &CacheKey) -> Option<Option<PathBuf>> {
        match self.entries.get(key) {
            Some(CachedMatch::First(path)) => {
                #[cfg(test)]
                {
                    self.hits += 1;
                }
                Some(path.clone())
            }
            Some(CachedMatch::All(paths)) => {
                #[cfg(test)]
                {
                    self.hits += 1;
                }
                Some(paths.first().cloned())
            }
            None => {
                #[cfg(test)]
                {
                    self.misses += 1;
                }
                None
            }
        }
    }

    fn get_all(&mut self, key: &CacheKey) -> Option<Vec<PathBuf>> {
        match self.entries.get(key) {
            Some(CachedMatch::All(paths)) => {
                #[cfg(test)]
                {
                    self.hits += 1;
                }
                Some(paths.clone())
            }
            Some(CachedMatch::First(_)) | None => {
                #[cfg(test)]
                {
                    self.misses += 1;
                }
                None
            }
        }
    }

    fn insert(&mut self, key: CacheKey, value: CachedMatch) {
        if let Some(existing) = self.entries.get_mut(&key) {
            if matches!(value, CachedMatch::All(_)) {
                *existing = value;
            }
            return;
        }
        while self.entries.len() >= MAX_CACHE_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }
}

fn lookup_cache() -> &'static Mutex<LookupCache> {
    static CACHE: OnceLock<Mutex<LookupCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LookupCache::default()))
}

#[cfg(any(unix, not(any(unix, windows))))]
fn update_len_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_os_str(hasher: &mut Sha256, value: &OsStr) {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        update_len_bytes(hasher, value.as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = value.encode_wide().collect();
        hasher.update((units.len() as u64).to_le_bytes());
        for unit in units {
            hasher.update(unit.to_le_bytes());
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let text = value.to_string_lossy();
        update_len_bytes(hasher, text.as_bytes());
    }
}

/// Computes a SHA-256 digest of the effective `PATH` (plus `PATHEXT` on Windows)
/// and each absolute directory entry's metadata (`mtime`, and Unix `ctime`,
/// `dev`, `ino`). Changes to `PATH` overlays or directory entries invalidate
/// cached lookups without walking every candidate on repeated queries.
fn path_digest(search_path: &OsStr) -> PathDigest {
    let mut hasher = Sha256::new();
    hasher.update(b"exec-lookup-v1\0");
    hash_os_str(&mut hasher, search_path);
    #[cfg(windows)]
    {
        let pathext = std::env::var_os("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
        hash_os_str(&mut hasher, &pathext);
    }
    for directory in std::env::split_paths(search_path) {
        // Hardened lookups ignore relative and empty entries, so only absolute
        // directories influence lookup results.
        if !directory.is_absolute() {
            continue;
        }
        hash_os_str(&mut hasher, directory.as_os_str());
        match fs::metadata(&directory) {
            Ok(metadata) => {
                hasher.update([1u8, u8::from(metadata.is_dir())]);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    hasher.update(metadata.mtime().to_le_bytes());
                    hasher.update(metadata.mtime_nsec().to_le_bytes());
                    hasher.update(metadata.ctime().to_le_bytes());
                    hasher.update(metadata.ctime_nsec().to_le_bytes());
                    hasher.update(metadata.dev().to_le_bytes());
                    hasher.update(metadata.ino().to_le_bytes());
                }
                #[cfg(not(unix))]
                {
                    let (secs, nanos) = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or((0u64, 0u32), |duration| {
                            (duration.as_secs(), duration.subsec_nanos())
                        });
                    hasher.update(secs.to_le_bytes());
                    hasher.update(nanos.to_le_bytes());
                }
            }
            Err(_) => {
                hasher.update([0u8]);
            }
        }
    }
    hasher.finalize().into()
}

fn parse_search_path(args: &Map<String, Value>) -> Result<OsString, AppletError> {
    match args.get("path") {
        None => Ok(std::env::var_os("PATH").unwrap_or_default()),
        Some(Value::String(path)) => Ok(OsString::from(path)),
        Some(_) => Err(invalid("args.path must be a string")),
    }
}

fn parse_name_list<'a>(
    value: Option<&'a Value>,
    missing_message: &'static str,
) -> Result<Vec<&'a str>, AppletError> {
    let array = value
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(missing_message))?;
    array
        .iter()
        .enumerate()
        .map(|(index, item)| {
            item.as_str()
                .ok_or_else(|| invalid(format!("args.names[{index}] must be a string")))
        })
        .collect()
}

fn validate_plain_names(names: Vec<&str>) -> Result<Vec<&str>, AppletError> {
    if names.is_empty()
        || names
            .iter()
            .any(|name| name.is_empty() || name.contains('\0'))
    {
        return Err(invalid("command names must be nonempty and contain no NUL"));
    }
    if names
        .iter()
        .any(|name| name.contains('/') || name.contains('\\') || Path::new(name).is_absolute())
    {
        return Err(invalid(
            "command names must not contain path separators; names are searched on PATH",
        ));
    }
    // A name must be one plain file name. A drive-relative name such as `C:tool` has no
    // separator but still names a location outside the search path.
    if names.iter().any(|name| {
        let mut components = Path::new(name).components();
        !matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(_)), None)
        )
    }) {
        return Err(invalid(
            "command names must be plain file names; names are searched on PATH",
        ));
    }
    Ok(names)
}

pub(super) fn which(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let names = match args.get("name") {
        Some(Value::String(name)) => vec![name.as_str()],
        Some(_) => return Err(invalid("args.name must be a string")),
        None => parse_name_list(
            args.get("names"),
            "args.name or args.names must be provided",
        )?,
    };
    let names = validate_plain_names(names)?;
    let search_path = parse_search_path(args)?;
    let digest = path_digest(&search_path);
    let mut all = Vec::new();
    for name in names {
        context.checkpoint()?;
        for found in find_all_cached(name, &search_path, digest, cwd) {
            all.push(Value::String(found.to_string_lossy().into_owned()));
        }
    }
    let path = all.first().cloned().unwrap_or(Value::Null);
    Ok(serde_json::json!({ "found": !all.is_empty(), "path": path, "all": all }))
}

/// Checks that every executable name in `args.names` exists on `PATH` (or the
/// optional workflow-scoped `args.path` overlay) without spawning a process.
///
/// Returns `{ "ok": bool, "found": { name: resolved_path }, "missing": [...] }`.
/// When any name is missing and `fail_if_missing` is true (the default), fails
/// with the typed absence code `"missing_executables"` (exit status 1).
pub(super) fn exec_require(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let names = parse_name_list(args.get("names"), "args.names must be a list of strings")?;
    let names = validate_plain_names(names)?;
    let search_path = parse_search_path(args)?;
    let fail_if_missing = optional_bool(args, "fail_if_missing", true)?;
    let digest = path_digest(&search_path);

    let mut found = Map::new();
    let mut missing: Vec<String> = Vec::new();
    for name in names {
        context.checkpoint()?;
        if found.contains_key(name) || missing.iter().any(|entry| entry == name) {
            continue;
        }
        match find_first_cached(name, &search_path, digest, cwd) {
            Some(resolved) => {
                found.insert(
                    name.to_owned(),
                    Value::String(resolved.to_string_lossy().into_owned()),
                );
            }
            None => missing.push(name.to_owned()),
        }
    }

    if !missing.is_empty() && fail_if_missing {
        return Err(absence(
            "missing_executables",
            format!("missing required executable(s): {}", missing.join(", ")),
        ));
    }

    Ok(serde_json::json!({
        "ok": missing.is_empty(),
        "found": found,
        "missing": missing,
    }))
}

fn find_first_cached(
    name: &str,
    search_path: &OsStr,
    digest: PathDigest,
    cwd: &Path,
) -> Option<PathBuf> {
    let key = (digest, name.to_owned());
    {
        let mut cache = lookup_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.get_first(&key) {
            return cached;
        }
    }
    let resolved = find_first_on_path(name, search_path, cwd);
    let mut cache = lookup_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(key, CachedMatch::First(resolved.clone()));
    resolved
}

fn find_all_cached(
    name: &str,
    search_path: &OsStr,
    digest: PathDigest,
    cwd: &Path,
) -> Vec<PathBuf> {
    let key = (digest, name.to_owned());
    {
        let mut cache = lookup_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.get_all(&key) {
            return cached;
        }
    }
    let resolved = find_all(name, search_path, cwd);
    let mut cache = lookup_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(key, CachedMatch::All(resolved.clone()));
    resolved
}

fn find_first_on_path(name: &str, search_path: &OsStr, _cwd: &Path) -> Option<PathBuf> {
    let name_path = Path::new(name);
    for directory in std::env::split_paths(search_path) {
        // An empty or relative entry would search the working directory, which
        // the caller of a lookup does not control. Hardened lookups skip them.
        if !directory.is_absolute() {
            continue;
        }
        for extension in extensions(name_path) {
            let mut candidate = directory.join(name);
            if !extension.is_empty() {
                candidate.set_extension(extension);
            }
            let Ok(metadata) = fs::metadata(&candidate) else {
                continue;
            };
            if crate::platform::executable(&metadata) {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_all(name: &str, search_path: &OsStr, cwd: &Path) -> Vec<PathBuf> {
    let name_path = Path::new(name);
    #[cfg(windows)]
    let has_separator = name.contains('/') || name.contains('\\');
    #[cfg(not(windows))]
    let has_separator = name.contains('/');
    let candidates = if has_separator || name_path.is_absolute() {
        vec![if name_path.is_absolute() {
            name_path.to_path_buf()
        } else {
            cwd.join(name_path)
        }]
    } else {
        let mut candidates = Vec::new();
        for directory in std::env::split_paths(search_path) {
            // An empty or relative entry would search the working directory, which
            // the caller of a lookup does not control. Hardened lookups skip them.
            if !directory.is_absolute() {
                continue;
            }
            for extension in extensions(name_path) {
                let mut candidate = directory.join(name);
                if !extension.is_empty() {
                    candidate.set_extension(extension);
                }
                candidates.push(candidate);
            }
        }
        candidates
    };
    let mut found = Vec::new();
    for candidate in candidates {
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if crate::platform::executable(&metadata) && !found.contains(&candidate) {
            found.push(candidate);
        }
    }
    found
}

#[cfg(windows)]
fn extensions(name: &Path) -> Vec<String> {
    if name.extension().is_some() {
        return vec![String::new()];
    }
    std::env::var_os("PATHEXT")
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into())
        .to_string_lossy()
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| extension.trim_start_matches('.').to_owned())
        .collect()
}

#[cfg(not(windows))]
fn extensions(_: &Path) -> Vec<String> {
    vec![String::new()]
}

#[cfg(test)]
mod tests {
    use super::{
        exec_require, find_all, find_first_cached, lookup_cache, path_digest, which, CachedMatch,
        ExecutionContext, MAX_CACHE_ENTRIES,
    };
    use crate::applets::AppletErrorKind;
    use serde_json::{json, Map, Value};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn write_executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn mutate_dir_and_wait_for_mtime(dir: &Path, action: impl FnOnce()) {
        let before = fs::metadata(dir).and_then(|meta| meta.modified()).ok();
        action();
        for attempt in 0..200 {
            if attempt > 0 {
                let sentinel = dir.join(format!(".cache-tick-{attempt}"));
                let _ = fs::write(&sentinel, b"");
                let _ = fs::remove_file(&sentinel);
            }
            let after = fs::metadata(dir).and_then(|meta| meta.modified()).ok();
            if before.is_some() && after != before {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn lookup_skips_directories_and_resolves_slash_names_from_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let executable = write_executable(temp.path(), "probe.exe");
        fs::create_dir(temp.path().join("folder.exe")).unwrap();
        let path = temp.path().as_os_str();
        assert_eq!(find_all("probe.exe", path, temp.path()), vec![executable]);
        assert!(find_all("folder.exe", path, temp.path()).is_empty());
        assert_eq!(
            find_all("./probe.exe", std::ffi::OsStr::new(""), temp.path()).len(),
            1
        );
    }

    /// A relative or empty search path entry would search the working directory. The
    /// runtime ignores such entries when it launches a bare name, and the lookup agrees.
    #[test]
    fn relative_and_empty_search_path_entries_are_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let executable = write_executable(temp.path(), "probe.exe");
        for entry in ["", ".", "bin"] {
            assert!(
                find_all("probe.exe", std::ffi::OsStr::new(entry), temp.path()).is_empty(),
                "entry {entry:?} must not search the working directory"
            );
        }
        let mixed = std::env::join_paths([Path::new("."), temp.path()]).unwrap();
        assert_eq!(
            find_all("probe.exe", &mixed, temp.path()),
            vec![executable],
            "an absolute entry beside a relative one is still searched"
        );
    }

    #[test]
    fn exec_require_reports_all_found_and_deduplicates_names() {
        let temp = tempfile::tempdir().unwrap();
        let alpha = write_executable(temp.path(), "alpha.exe");
        let beta = write_executable(temp.path(), "beta.exe");
        let ctx = ExecutionContext::unrestricted();
        let output = exec_require(
            &args(json!({
                "names": ["alpha.exe", "beta.exe", "alpha.exe"],
                "path": temp.path(),
            })),
            temp.path(),
            &ctx,
        )
        .unwrap();
        assert_eq!(
            output,
            json!({
                "ok": true,
                "found": {
                    "alpha.exe": alpha.to_string_lossy(),
                    "beta.exe": beta.to_string_lossy(),
                },
                "missing": [],
            })
        );
    }

    #[test]
    fn exec_require_fails_with_missing_executables_by_default_and_soft_fails_when_requested() {
        let temp = tempfile::tempdir().unwrap();
        let present = write_executable(temp.path(), "present.exe");
        let ctx = ExecutionContext::unrestricted();
        let err = exec_require(
            &args(json!({
                "names": ["present.exe", "absent_one", "absent_two", "absent_one"],
                "path": temp.path(),
            })),
            temp.path(),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(err.code, "missing_executables");
        assert_eq!(err.kind, AppletErrorKind::Absence);
        assert_eq!(err.exit_status(), 1);
        assert!(err.message.contains("absent_one"), "{}", err.message);
        assert!(err.message.contains("absent_two"), "{}", err.message);

        let soft = exec_require(
            &args(json!({
                "names": ["present.exe", "absent_one", "absent_two", "absent_one"],
                "path": temp.path(),
                "fail_if_missing": false,
            })),
            temp.path(),
            &ctx,
        )
        .unwrap();
        assert_eq!(
            soft,
            json!({
                "ok": false,
                "found": {
                    "present.exe": present.to_string_lossy(),
                },
                "missing": ["absent_one", "absent_two"],
            })
        );
    }

    #[test]
    fn exec_require_validates_arguments_and_ignores_relative_path_entries() {
        let temp = tempfile::tempdir().unwrap();
        let _present = write_executable(temp.path(), "present.exe");
        let ctx = ExecutionContext::unrestricted();
        for bad in [
            json!({}),
            json!({"names": []}),
            json!({"names": "present.exe"}),
            json!({"names": [42]}),
            json!({"names": [""]}),
            json!({"names": ["./present.exe"]}),
            json!({"names": ["bin/present.exe"]}),
            json!({"names": ["present.exe"], "path": 123}),
            json!({"names": ["present.exe"], "fail_if_missing": "no"}),
        ] {
            assert!(
                exec_require(&args(bad.clone()), temp.path(), &ctx).is_err(),
                "expected invalid args error for {bad}"
            );
        }

        let relative = exec_require(
            &args(json!({
                "names": ["present.exe"],
                "path": ".",
                "fail_if_missing": false,
            })),
            temp.path(),
            &ctx,
        )
        .unwrap();
        assert_eq!(
            relative,
            json!({"ok": false, "found": {}, "missing": ["present.exe"]})
        );
    }

    #[test]
    fn cache_hits_on_repeated_lookups_and_invalidates_on_directory_change() {
        let temp = tempfile::tempdir().unwrap();
        let path_os = temp.path().as_os_str();
        let digest_before = path_digest(path_os);

        let before_stats = {
            let cache = lookup_cache().lock().unwrap();
            (cache.hits, cache.misses)
        };
        assert_eq!(
            find_first_cached("later.exe", path_os, digest_before, temp.path()),
            None
        );
        assert_eq!(
            find_first_cached("later.exe", path_os, digest_before, temp.path()),
            None
        );
        let after_second = {
            let cache = lookup_cache().lock().unwrap();
            (cache.hits, cache.misses)
        };
        assert!(after_second.1 > before_stats.1, "first lookup must miss");
        assert!(after_second.0 > before_stats.0, "second lookup must hit");

        let mut added = PathBuf::new();
        mutate_dir_and_wait_for_mtime(temp.path(), || {
            added = write_executable(temp.path(), "later.exe");
        });
        let digest_after = path_digest(path_os);
        assert_ne!(
            digest_before, digest_after,
            "directory mtime change must change digest"
        );

        let ctx = ExecutionContext::unrestricted();
        let output = which(
            &args(json!({"name": "later.exe", "path": temp.path()})),
            temp.path(),
            &ctx,
        )
        .unwrap();
        assert_eq!(output["found"], json!(true));
        assert_eq!(output["path"], json!(added.to_string_lossy()));
    }

    #[test]
    fn cache_evicts_oldest_entries_when_bounded() {
        let mut cache = super::LookupCache::default();
        let digest = [7u8; 32];
        for index in 0..(MAX_CACHE_ENTRIES + 32) {
            cache.insert((digest, format!("tool-{index}")), CachedMatch::First(None));
        }
        assert_eq!(cache.entries.len(), MAX_CACHE_ENTRIES);
        assert!(!cache.entries.contains_key(&(digest, "tool-0".to_owned())));
        assert!(cache
            .entries
            .contains_key(&(digest, format!("tool-{}", MAX_CACHE_ENTRIES + 31))));
    }
}
