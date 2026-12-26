//! Parsed manifest registries kept between runs, so that a daemon serving runs with the same
//! `--manifest-dir` or `--manifest-catalog` parses those manifests once.
//!
//! An entry is immutable once built, keyed by the canonical path of its source, and checked
//! against a stamp of the source's files on every request. Each request, and each caller, gets
//! its own copy with fresh host state, so a policy installed for one run is never visible to
//! another. The daemon parent warms the cache before it forks, so each forked run inherits the
//! entries it needs.

use anyhow::Result;
use flow::ast::Program;
use flow::manifest::Registry;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Entries kept at once. When a new entry arrives beyond this, the least recently used goes.
const CAPACITY: usize = 8;

/// Default parsed-program entries kept at once.
#[allow(dead_code)]
pub const DEFAULT_PROGRAM_CACHE_CAPACITY: usize = 32;

/// Maximum workflow file size accepted into the parsed-program cache.
const MAX_PROGRAM_BYTES: u64 = 16 * 1024 * 1024;

/// Where a registry was loaded from, by canonical path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Directory(PathBuf),
    Catalog(PathBuf),
}

/// Content fingerprint for a manifest source: its canonical root (if any) and every
/// manifest file's name, canonical path, and SHA-256 digest. Used for both explicit
/// manifest sources and the daemon's preloaded plain-run registry (#447).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestFingerprint {
    source: Option<Source>,
    files: Vec<(OsString, PathBuf, [u8; 32])>,
}

impl ManifestFingerprint {
    /// Fingerprint for an absent default manifest directory.
    pub fn empty() -> Self {
        Self {
            source: None,
            files: Vec::new(),
        }
    }

    /// The per-file `(name, canonical_path, sha256)` entries in this fingerprint.
    pub fn files(&self) -> &[(OsString, PathBuf, [u8; 32])] {
        &self.files
    }
}

struct Entry {
    source: Source,
    fingerprint: ManifestFingerprint,
    registry: Arc<Registry>,
}

/// Bounded LRU cache of parsed manifest registries, keyed by canonical [`Source`] and
/// verified against a recursive SHA-256 [`ManifestFingerprint`] on every access.
#[allow(dead_code)]
pub struct ManifestCache {
    capacity: usize,
    entries: Vec<Entry>,
}

#[allow(dead_code)]
impl ManifestCache {
    /// Creates a manifest registry cache holding at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
        }
    }

    /// Creates a manifest registry cache with the default capacity (`CAPACITY`).
    pub fn with_default_capacity() -> Self {
        Self::new(CAPACITY)
    }

    /// Number of registries currently cached.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Maximum number of entries retained before least-recently-used eviction.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Drops all cached registries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Returns the registry for `source`, reusing the cached copy when the canonical source's
    /// content fingerprint still matches. Always returns a detached copy with fresh host state.
    pub fn load(
        &mut self,
        source: Source,
        build: impl FnOnce() -> Result<Registry>,
    ) -> Result<Registry> {
        let source = canonicalize_source(source);
        let Ok(current) = stamp(&source) else {
            self.evict(&source);
            return build();
        };
        if let Some(copy) = self.with_hit(&source, &current, Registry::detached) {
            return Ok(copy);
        }
        let built = build()?;
        if self.capacity > 0
            && built.loaded_file_fingerprint() == Some(current.files())
            && stamp(&source).is_ok_and(|after| after == current)
        {
            self.keep(source, current, Arc::new(built.detached()));
        }
        Ok(built)
    }

    /// Loads `source` into the cache without returning it, suitable for warming before fork.
    pub fn warm(&mut self, source: Source, build: impl FnOnce() -> Result<Registry>) -> Result<()> {
        let source = canonicalize_source(source);
        let Ok(current) = stamp(&source) else {
            self.evict(&source);
            return Ok(());
        };
        if self.with_hit(&source, &current, |_| ()).is_some() {
            return Ok(());
        }
        let built = build()?;
        if self.capacity > 0
            && built.loaded_file_fingerprint() == Some(current.files())
            && stamp(&source).is_ok_and(|after| after == current)
        {
            self.keep(source, current, Arc::new(built));
        }
        Ok(())
    }

    fn with_hit<R>(
        &mut self,
        source: &Source,
        current: &ManifestFingerprint,
        use_entry: impl FnOnce(&Registry) -> R,
    ) -> Option<R> {
        let index = self
            .entries
            .iter()
            .position(|entry| &entry.source == source)?;
        if &self.entries[index].fingerprint != current {
            self.entries.remove(index);
            return None;
        }
        let entry = self.entries.remove(index);
        let result = use_entry(&entry.registry);
        self.entries.push(entry);
        Some(result)
    }

    fn evict(&mut self, source: &Source) {
        self.entries.retain(|entry| &entry.source != source);
    }

    fn keep(&mut self, source: Source, fingerprint: ManifestFingerprint, registry: Arc<Registry>) {
        if self.capacity == 0 {
            return;
        }
        self.entries.retain(|entry| entry.source != source);
        self.entries.push(Entry {
            source,
            fingerprint,
            registry,
        });
        while self.entries.len() > self.capacity {
            self.entries.remove(0);
        }
    }
}

/// Content and metadata stamp for a cached parsed program file.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProgramStamp {
    len: u64,
    modified: Option<SystemTime>,
    sha256: [u8; 32],
}

#[allow(dead_code)]
impl ProgramStamp {
    /// File length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the stamped file is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// File modification timestamp, when reported by the filesystem.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    /// SHA-256 digest of the exact file bytes.
    pub fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }
}

/// Cache key for a parsed program: canonical path plus `(len, mtime, sha256)`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProgramCacheKey {
    canonical_path: PathBuf,
    stamp: ProgramStamp,
}

#[allow(dead_code)]
impl ProgramCacheKey {
    /// Canonical filesystem path of the workflow program.
    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    /// Metadata and content stamp of the workflow program.
    pub fn stamp(&self) -> &ProgramStamp {
        &self.stamp
    }
}

/// Bounded LRU cache of parsed workflow programs, keyed by canonical path and
/// `(len, mtime, sha256)`. Only trusted regular files within `MAX_PROGRAM_BYTES` are cached.
#[allow(dead_code)]
pub struct ProgramCache {
    capacity: usize,
    entries: Vec<(ProgramCacheKey, Arc<Program>)>,
}

#[allow(dead_code)]
impl ProgramCache {
    /// Creates a parsed-program cache holding at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
        }
    }

    /// Creates a parsed-program cache with [`DEFAULT_PROGRAM_CACHE_CAPACITY`].
    pub fn with_default_capacity() -> Self {
        Self::new(DEFAULT_PROGRAM_CACHE_CAPACITY)
    }

    /// Number of programs currently cached.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Maximum number of entries retained before least-recently-used eviction.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Drops all cached programs.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Whether an entry exists for `path` (canonicalized when possible).
    pub fn contains_path(&self, path: &Path) -> bool {
        let lookup = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.entries
            .iter()
            .any(|(key, _)| key.canonical_path == lookup)
    }

    /// Removes any cached entry matching `path` (canonicalized when possible).
    pub fn evict_path(&mut self, path: &Path) {
        let lookup = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.entries
            .retain(|(key, _)| key.canonical_path != lookup && key.canonical_path != path);
    }

    /// Looks up an exact key, promoting a hit to most recently used.
    pub fn get(&mut self, key: &ProgramCacheKey) -> Option<Arc<Program>> {
        let index = self
            .entries
            .iter()
            .position(|(existing, _)| existing == key)?;
        let entry = self.entries.remove(index);
        let program = Arc::clone(&entry.1);
        self.entries.push(entry);
        Some(program)
    }

    /// Inserts `program` under `key`, replacing any stale entry for the same canonical path
    /// and evicting the least recently used entries beyond `capacity`.
    pub fn insert(&mut self, key: ProgramCacheKey, program: Arc<Program>) {
        if self.capacity == 0 {
            return;
        }
        self.entries
            .retain(|(existing, _)| existing.canonical_path != key.canonical_path);
        self.entries.push((key, program));
        while self.entries.len() > self.capacity {
            self.entries.remove(0);
        }
    }

    /// Loads and parses `path` using [`flow::parser::parse`], caching trusted regular files.
    pub fn load(&mut self, path: &Path) -> Result<Arc<Program>> {
        self.load_with(path, flow::parser::parse)
    }

    /// Loads and parses `path` using `parse_fn`, reusing a cached AST when canonical path and
    /// `(len, mtime, sha256)` are unchanged. Untrusted files (symlink leaves, foreign-owned or
    /// world-writable files, or files larger than `MAX_PROGRAM_BYTES`) bypass the cache and
    /// evict any stale entry. Non-regular files (such as FIFOs) fail without blocking.
    pub fn load_with(
        &mut self,
        path: &Path,
        parse_fn: impl FnOnce(&str) -> Result<Program>,
    ) -> Result<Arc<Program>> {
        let opened = match open_program_no_follow(path) {
            Ok(file) => file,
            Err(error) if is_symlink_loop(&error) => {
                // Symlink leaves are parsed uncached and never served from or inserted into cache.
                self.evict_path(path);
                let source = read_regular_program_string(path, true)?;
                return Ok(Arc::new(parse_fn(&source)?));
            }
            Err(error) => {
                self.evict_path(path);
                return Err(error.into());
            }
        };
        let metadata = match opened.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                self.evict_path(path);
                return Err(error.into());
            }
        };
        if !metadata.is_file() {
            self.evict_path(path);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "program is not a regular file",
            )
            .into());
        }
        let Ok(canonical_path) = fs::canonicalize(path) else {
            self.evict_path(path);
            let source = read_open_file_string(opened, metadata.len(), false)?;
            return Ok(Arc::new(parse_fn(&source)?));
        };
        if !is_trusted_program_metadata(&metadata) {
            self.evict_path(&canonical_path);
            let source = read_open_file_string(opened, metadata.len(), false)?;
            return Ok(Arc::new(parse_fn(&source)?));
        }

        let mut file = opened;
        let len = metadata.len();
        let modified = metadata.modified().ok();
        let sha256 = flow::manifest::fingerprint_exact(&mut file, len)?;
        let key = ProgramCacheKey {
            canonical_path,
            stamp: ProgramStamp {
                len,
                modified,
                sha256,
            },
        };
        if let Some(hit) = self.get(&key) {
            return Ok(hit);
        }

        self.entries
            .retain(|(existing, _)| existing.canonical_path != key.canonical_path);
        file.seek(SeekFrom::Start(0))?;
        let source = read_open_file_string(file, len, true)?;
        let actual_digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        if source.len() as u64 != len || actual_digest != sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "program changed while being read",
            )
            .into());
        }
        let program = Arc::new(parse_fn(&source)?);
        if self.capacity > 0
            && stamp_trusted_program(&key.canonical_path).is_ok_and(|after| after == key)
        {
            self.insert(key, Arc::clone(&program));
        }
        Ok(program)
    }
}

thread_local! {
    // Least recently used first. Each process has its own copy: the daemon parent fills it, and
    // its forked runs inherit it. Nothing else touches it, so no lock is needed.
    static ENTRIES: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    // Parsed-program cache inherited across fork alongside ENTRIES.
    static PROGRAMS: RefCell<ProgramCache> = const {
        RefCell::new(ProgramCache {
            capacity: DEFAULT_PROGRAM_CACHE_CAPACITY,
            entries: Vec::new(),
        })
    };
    // Cached `(ManifestFingerprint, Arc<Registry>)` for the daemon's plain-run default
    // manifest registry. Re-fingerprinted before every forwarded run so added, removed,
    // or modified manifests reload automatically instead of serving a stale snapshot (#447).
    static PRELOADED: RefCell<Option<(ManifestFingerprint, Arc<Registry>)>> =
        const { RefCell::new(None) };
    // Off until the daemon parent enables it, so a cold run loads its manifests exactly as before.
    static ENABLED: Cell<bool> = const { Cell::new(false) };
}

/// Loads and parses `path` through the process-local [`ProgramCache`] when caching is enabled.
#[allow(dead_code)]
pub fn load_program(path: &Path) -> Result<Arc<Program>> {
    if !ENABLED.with(Cell::get) {
        let source = read_regular_program_string(path, true)?;
        return Ok(Arc::new(flow::parser::parse(&source)?));
    }
    PROGRAMS.with(|cache| cache.borrow_mut().load(path))
}

/// Pre-parses `path` into the process-local [`ProgramCache`], enabling caching for this process.
#[allow(dead_code)]
pub fn warm_program(path: &Path) -> Result<()> {
    enable();
    PROGRAMS.with(|cache| cache.borrow_mut().load(path).map(|_| ()))
}

fn canonicalize_source(source: Source) -> Source {
    match source {
        Source::Directory(path) => Source::Directory(fs::canonicalize(&path).unwrap_or(path)),
        Source::Catalog(path) => Source::Catalog(fs::canonicalize(&path).unwrap_or(path)),
    }
}

fn open_program_no_follow(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    options.open(path)
}

fn is_symlink_loop(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

fn is_trusted_program_metadata(metadata: &fs::Metadata) -> bool {
    if !metadata.is_file() || metadata.len() > MAX_PROGRAM_BYTES {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let uid = metadata.uid();
        (uid == euid || uid == 0) && (metadata.mode() & 0o002 == 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn read_regular_program_string(path: &Path, follow_symlinks: bool) -> Result<String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
        if !follow_symlinks {
            flags |= libc::O_NOFOLLOW;
        }
        options.custom_flags(flags);
    }
    #[cfg(not(unix))]
    let _ = follow_symlinks;
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "program is not a regular file").into(),
        );
    }
    read_open_file_string(file, metadata.len(), false)
}

fn read_open_file_string(mut file: fs::File, expected_len: u64, exact: bool) -> Result<String> {
    let mut bytes = Vec::new();
    if exact {
        let limit = expected_len
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "program is too large"))?;
        file.take(limit).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != expected_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "program changed while being read",
            )
            .into());
        }
    } else {
        file.read_to_end(&mut bytes)?;
    }
    String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error).into())
}

fn stamp_trusted_program(canonical_path: &Path) -> io::Result<ProgramCacheKey> {
    let mut file = open_program_no_follow(canonical_path)?;
    let metadata = file.metadata()?;
    if !is_trusted_program_metadata(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "program is not a trusted regular file",
        ));
    }
    let len = metadata.len();
    let modified = metadata.modified().ok();
    let sha256 = flow::manifest::fingerprint_exact(&mut file, len)?;
    Ok(ProgramCacheKey {
        canonical_path: canonical_path.to_path_buf(),
        stamp: ProgramStamp {
            len,
            modified,
            sha256,
        },
    })
}

/// Turns the cache on for this process. The daemon parent calls it; its forked runs inherit it.
pub fn enable() {
    ENABLED.with(|enabled| enabled.set(true));
}

/// The registry for `source`. With the cache on, a cached entry is used when the source's files
/// are unchanged; otherwise `build` loads it and the result is kept. Either way the caller gets a
/// copy with fresh host state. With the cache off, or when the source cannot be stamped, this is
/// `build` alone.
pub fn load(source: Source, build: impl FnOnce() -> Result<Registry>) -> Result<Registry> {
    if !ENABLED.with(Cell::get) {
        return build();
    }
    let source = canonicalize_source(source);
    let Ok(current) = stamp(&source) else {
        evict(&source);
        return build();
    };
    if let Some(copy) = with_hit(&source, &current, Registry::detached) {
        return Ok(copy);
    }
    let built = build()?;
    if built.loaded_file_fingerprint() == Some(current.files())
        && stamp(&source).is_ok_and(|after| after == current)
    {
        keep(source, current, Arc::new(built.detached()));
    }
    Ok(built)
}

/// Loads `source` into the cache without returning it, for the daemon parent to call before a
/// fork. A failure is returned to the caller, which may ignore it: the run reports it itself.
pub fn warm(source: Source, build: impl FnOnce() -> Result<Registry>) -> Result<()> {
    enable();
    let source = canonicalize_source(source);
    let Ok(current) = stamp(&source) else {
        evict(&source);
        return Ok(());
    };
    if with_hit(&source, &current, |_| ()).is_some() {
        return Ok(());
    }
    let built = build()?;
    if built.loaded_file_fingerprint() == Some(current.files())
        && stamp(&source).is_ok_and(|after| after == current)
    {
        keep(source, current, Arc::new(built));
    }
    Ok(())
}

/// The daemon's preloaded plain-run registry for `default_dir` (canonical path, or `None`
/// when no default manifest directory exists). With the cache on, re-fingerprints the
/// manifest tree and reuses the cached `Arc<Registry>` (detached for fresh host state)
/// only while its fingerprint matches; otherwise drops the stale entry and reloads (#447).
pub fn load_preloaded(
    default_dir: Option<PathBuf>,
    build: impl FnOnce() -> Result<Registry>,
) -> Result<Arc<Registry>> {
    if !ENABLED.with(Cell::get) {
        return Ok(Arc::new(build()?));
    }
    let Ok(current) = stamp_default(default_dir.as_deref()) else {
        clear_preloaded();
        return Ok(Arc::new(build()?));
    };
    if let Some(copy) = with_preloaded_hit(&current, |registry| Arc::new(registry.detached())) {
        return Ok(copy);
    }
    let built = Arc::new(build()?);
    if preloaded_matches_build(&built, &current)
        && stamp_default(default_dir.as_deref()).is_ok_and(|after| after == current)
    {
        store_preloaded(current, Arc::new(built.detached()));
    }
    Ok(built)
}

/// Refreshes the daemon parent's preloaded plain-run registry before a fork. A failure
/// drops any stale cached entry and is returned to the caller, which may ignore it so the
/// forked run reports the real error itself (#447).
pub fn warm_preloaded(
    default_dir: Option<PathBuf>,
    build: impl FnOnce() -> Result<Registry>,
) -> Result<()> {
    enable();
    let Ok(current) = stamp_default(default_dir.as_deref()) else {
        clear_preloaded();
        return Ok(());
    };
    if with_preloaded_hit(&current, |_| ()).is_some() {
        return Ok(());
    }
    let built = build()?;
    if preloaded_matches_build(&built, &current)
        && stamp_default(default_dir.as_deref()).is_ok_and(|after| after == current)
    {
        store_preloaded(current, Arc::new(built));
    }
    Ok(())
}

/// File-backed registries report the exact bytes they loaded; bundled registries have
/// no loaded-file fingerprint because they verify against the compiled-in index.
fn preloaded_matches_build(built: &Registry, current: &ManifestFingerprint) -> bool {
    match built.loaded_file_fingerprint() {
        Some(loaded) => loaded == current.files(),
        None => true,
    }
}

fn stamp_default(default_dir: Option<&Path>) -> std::io::Result<ManifestFingerprint> {
    match default_dir {
        Some(path) => stamp(&Source::Directory(path.to_path_buf())),
        None => Ok(ManifestFingerprint::empty()),
    }
}

/// Hash every manifest under a directory tree, or the bytes of one catalog. The
/// walk is recursive so a daemon warming this source reloads instead of serving
/// a stale entry when a manifest changes anywhere under the tree (#447).
/// Symlinked directories are not descended into; symlinked manifests keep the
/// previous behavior of missing the registry fingerprint, so they never cache.
fn stamp(source: &Source) -> std::io::Result<ManifestFingerprint> {
    match source {
        Source::Directory(path) => {
            let mut files = Vec::new();
            let mut dirs = vec![path.clone()];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        dirs.push(entry.path());
                        continue;
                    }
                    let name = entry.file_name();
                    if Path::new(&name)
                        .extension()
                        .is_some_and(|ext| ext == "json")
                    {
                        let path = entry.path();
                        files.push((name, fs::canonicalize(&path)?, digest(&path)?));
                    }
                }
            }
            files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            Ok(ManifestFingerprint {
                source: Some(source.clone()),
                files,
            })
        }
        Source::Catalog(path) => Ok(ManifestFingerprint {
            source: Some(source.clone()),
            files: vec![(
                path.file_name().unwrap_or_default().to_owned(),
                fs::canonicalize(path)?,
                digest(path)?,
            )],
        }),
    }
}

// Stream content so the stamp is independent of modification times without buffering
// an entire manifest; never block on a FIFO masquerading as a JSON file.
fn digest(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "manifest is not a regular file",
        ));
    }
    flow::manifest::fingerprint_exact(&mut file, metadata.len())
}

/// Applies `use_entry` to the cached registry for `source` when its fingerprint still matches,
/// and marks it most recently used. A stale entry is dropped.
fn with_hit<R>(
    source: &Source,
    current: &ManifestFingerprint,
    use_entry: impl FnOnce(&Registry) -> R,
) -> Option<R> {
    ENTRIES.with(|entries| {
        let mut entries = entries.borrow_mut();
        let index = entries.iter().position(|entry| &entry.source == source)?;
        if &entries[index].fingerprint != current {
            entries.remove(index);
            return None;
        }
        let entry = entries.remove(index);
        let result = use_entry(&entry.registry);
        entries.push(entry);
        Some(result)
    })
}

fn evict(source: &Source) {
    ENTRIES.with(|entries| {
        entries.borrow_mut().retain(|entry| &entry.source != source);
    });
}

/// Keeps `registry` for `source`, replacing any entry for it, and evicts the least recently
/// used entries beyond `CAPACITY`.
fn keep(source: Source, fingerprint: ManifestFingerprint, registry: Arc<Registry>) {
    ENTRIES.with(|entries| {
        let mut entries = entries.borrow_mut();
        entries.retain(|entry| entry.source != source);
        entries.push(Entry {
            source,
            fingerprint,
            registry,
        });
        while entries.len() > CAPACITY {
            entries.remove(0);
        }
    });
}

fn with_preloaded_hit<R>(
    current: &ManifestFingerprint,
    use_entry: impl FnOnce(&Arc<Registry>) -> R,
) -> Option<R> {
    PRELOADED.with(|slot| {
        let mut slot = slot.borrow_mut();
        let matches = slot
            .as_ref()
            .is_some_and(|(fingerprint, _)| fingerprint == current);
        if !matches {
            *slot = None;
            return None;
        }
        slot.as_ref().map(|(_, registry)| use_entry(registry))
    })
}

fn store_preloaded(fingerprint: ManifestFingerprint, registry: Arc<Registry>) {
    PRELOADED.with(|slot| {
        *slot.borrow_mut() = Some((fingerprint, registry));
    });
}

fn clear_preloaded() {
    PRELOADED.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Restore only the modification time after replacing a fixture's contents.
    /// Windows requires FILE_WRITE_ATTRIBUTES on the handle used by set_times;
    /// File::open creates a read-only handle and fails with Access is denied.
    fn restore_modified_time(path: &Path, modified: std::time::SystemTime) {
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

    /// Writes one manifest named `name` into `directory`, a copy of the shipped `cat` manifest
    /// with its name changed, since names must be unique within a registry.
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

    fn manifest_dir(names: &[&str]) -> tempfile::TempDir {
        enable();
        let directory = tempfile::tempdir().unwrap();
        for name in names {
            write_manifest(directory.path(), name);
        }
        directory
    }

    fn directory_source(directory: &tempfile::TempDir) -> Source {
        Source::Directory(fs::canonicalize(directory.path()).unwrap())
    }

    fn names(registry: &Registry) -> Vec<String> {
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
    fn an_unchanged_directory_is_served_from_the_cache() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        let mut builds = 0;
        for _ in 0..3 {
            let registry = load(source.clone(), || {
                builds += 1;
                Registry::load(directory.path())
            })
            .unwrap();
            assert_eq!(names(&registry), vec!["alpha".to_owned()]);
        }
        assert_eq!(builds, 1, "a stamp that still matches must not rebuild");
    }

    #[test]
    fn an_added_manifest_rebuilds_the_entry() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        load(source.clone(), || Registry::load(directory.path())).unwrap();
        write_manifest(directory.path(), "beta");
        let registry = load(source, || Registry::load(directory.path())).unwrap();
        assert_eq!(
            names(&registry),
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
    }

    #[test]
    fn a_nested_manifest_change_rebuilds_the_entry() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        load(source.clone(), || Registry::load(directory.path())).unwrap();
        // Manifest sources are a tree, not a flat listing (#447): a manifest
        // added or edited anywhere under the source directory must not keep
        // serving the cached entry. Nested manifests are stamped but never
        // loaded, so the registry keeps serving the top-level names, freshly.
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).unwrap();
        write_manifest(&nested, "beta");
        let mut builds = 0;
        let registry = load(source.clone(), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(
            builds, 1,
            "a manifest added under the source tree must rebuild"
        );
        assert_eq!(names(&registry), vec!["alpha".to_owned()]);
        let path = nested.join("beta.json");
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b" ");
        fs::write(&path, bytes).unwrap();
        let mut builds = 0;
        load(source, || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(
            builds, 1,
            "a manifest edited under the source tree must rebuild"
        );
    }

    #[test]
    fn nested_manifests_join_the_source_stamp() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        let before = stamp(&source).unwrap();
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).unwrap();
        write_manifest(&nested, "beta");
        let added = stamp(&source).unwrap();
        assert_ne!(
            added, before,
            "a manifest added under the source tree must join the stamp"
        );
        let path = nested.join("beta.json");
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b" ");
        fs::write(&path, bytes).unwrap();
        assert_ne!(
            stamp(&source).unwrap(),
            added,
            "a manifest edited under the source tree must change the stamp"
        );
    }

    #[test]
    fn a_changed_size_rebuilds_the_entry() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        load(source.clone(), || Registry::load(directory.path())).unwrap();
        let path = directory.path().join("alpha.json");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(&" ".repeat(64));
        fs::write(&path, text).unwrap();
        let mut builds = 0;
        load(source, || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 1, "a changed size is a changed stamp");
    }

    #[test]
    fn same_size_edit_with_restored_mtime_rebuilds_the_entry() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        load(source.clone(), || Registry::load(directory.path())).unwrap();
        let path = directory.path().join("alpha.json");
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        let original = fs::read_to_string(&path).unwrap();
        let changed = original.replace("alpha", "bravo");
        assert_ne!(changed, original);
        assert_eq!(changed.len(), original.len());
        fs::write(&path, changed).unwrap();
        restore_modified_time(&path, before);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        let result = load(source, || Registry::load(directory.path())).unwrap();
        assert_eq!(names(&result), vec!["bravo".to_owned()]);
    }

    #[test]
    fn same_size_catalog_edit_changes_stamp_even_when_mtime_is_restored() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.json");
        fs::write(&path, b"{\"name\":\"alpha\"}").unwrap();
        let source = Source::Catalog(path.clone());
        let before = stamp(&source).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, b"{\"name\":\"bravo\"}").unwrap();
        restore_modified_time(&path, modified);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        assert_ne!(before, stamp(&source).unwrap());
    }

    #[test]
    fn aba_changes_cannot_cache_registry_under_a_different_digest() {
        for catalog in [false, true] {
            for warming in [false, true] {
                let directory = manifest_dir(&[]);
                let path = directory.path().join(if catalog {
                    "catalog.json"
                } else {
                    "entry.json"
                });
                let manifest =
                    |name| format!(r#"{{"name":"{name}","binary":"printf","arguments":[]}}"#);
                let source_text = |name| {
                    if catalog {
                        format!(
                            r#"{{"format":"execute.manifest-catalog","version":1,"manifests":[{}]}}"#,
                            manifest(name)
                        )
                    } else {
                        manifest(name)
                    }
                };
                let a = source_text("alpha");
                let b = source_text("bravo");
                assert_eq!(a.len(), b.len());
                fs::write(&path, &a).unwrap();
                let source = if catalog {
                    Source::Catalog(path.clone())
                } else {
                    directory_source(&directory)
                };
                let build = || -> Result<Registry> {
                    fs::write(&path, &b)?;
                    let built = if catalog {
                        Registry::load_catalog(&path)?
                    } else {
                        Registry::load(directory.path())?
                    };
                    fs::write(&path, &a)?;
                    Ok(built)
                };
                if warming {
                    warm(source.clone(), build).unwrap();
                } else {
                    assert_eq!(names(&load(source.clone(), build).unwrap()), vec!["bravo"]);
                }
                let mut rebuilt = false;
                let current = load(source, || {
                    rebuilt = true;
                    if catalog {
                        Registry::load_catalog(&path)
                    } else {
                        Registry::load(directory.path())
                    }
                })
                .unwrap();
                assert!(
                    rebuilt,
                    "ABA registry must not be cached (catalog={catalog}, warm={warming})"
                );
                assert_eq!(names(&current), vec!["alpha"]);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn fifo_sources_fail_without_blocking_even_on_stamp_fallback() {
        use std::sync::mpsc;
        use std::time::Duration;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fifo.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        for catalog in [false, true] {
            let path = path.clone();
            let dir = directory.path().to_path_buf();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                enable();
                let source = if catalog {
                    Source::Catalog(path.clone())
                } else {
                    Source::Directory(dir.clone())
                };
                warm(source.clone(), || {
                    if catalog {
                        Registry::load_catalog(&path)
                    } else {
                        Registry::load(&dir)
                    }
                })
                .unwrap();
                let result = load(source, || {
                    if catalog {
                        Registry::load_catalog(&path)
                    } else {
                        Registry::load(&dir)
                    }
                });
                tx.send(result.is_err()).unwrap();
            });
            assert!(rx
                .recv_timeout(Duration::from_secs(3))
                .expect("FIFO read blocked"));
        }
    }

    #[test]
    fn source_changed_during_build_is_not_cached() {
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        load(source.clone(), || {
            let registry = Registry::load(directory.path())?;
            write_manifest(directory.path(), "beta");
            Ok(registry)
        })
        .unwrap();
        let mut rebuilt = false;
        load(source, || {
            rebuilt = true;
            Registry::load(directory.path())
        })
        .unwrap();
        assert!(rebuilt);
    }

    #[test]
    fn the_least_recently_used_entry_is_evicted_first() {
        let directories: Vec<_> = (0..=CAPACITY).map(|_| manifest_dir(&["alpha"])).collect();
        let sources: Vec<Source> = directories.iter().map(directory_source).collect();
        for (directory, source) in directories.iter().zip(&sources) {
            load(source.clone(), || Registry::load(directory.path())).unwrap();
        }
        // The first one was least recently used and is gone; the last one is still cached.
        let mut rebuilt_first = false;
        load(sources[0].clone(), || {
            rebuilt_first = true;
            Registry::load(directories[0].path())
        })
        .unwrap();
        assert!(
            rebuilt_first,
            "the least recently used entry must be evicted"
        );
        let mut rebuilt_last = false;
        load(sources[CAPACITY].clone(), || {
            rebuilt_last = true;
            Registry::load(directories[CAPACITY].path())
        })
        .unwrap();
        assert!(!rebuilt_last, "a recent entry must stay cached");
    }

    #[test]
    fn a_cold_process_loads_every_time_and_keeps_nothing() {
        // A fresh thread has the cache off, as a cold run does.
        std::thread::spawn(|| {
            let directory = tempfile::tempdir().unwrap();
            write_manifest(directory.path(), "alpha");
            let source = Source::Directory(fs::canonicalize(directory.path()).unwrap());
            let mut builds = 0;
            for _ in 0..2 {
                load(source.clone(), || {
                    builds += 1;
                    Registry::load(directory.path())
                })
                .unwrap();
            }
            assert_eq!(builds, 2);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn host_state_on_one_copy_is_not_seen_by_another() {
        #[derive(Default)]
        struct Marker(u32);
        let directory = manifest_dir(&["alpha"]);
        let source = directory_source(&directory);
        let first = load(source.clone(), || Registry::load(directory.path())).unwrap();
        first.set_host_state(Marker(7));
        let second = load(source, || Registry::load(directory.path())).unwrap();
        assert_eq!(second.host_state::<Marker>().0, 0);
        assert_eq!(first.host_state::<Marker>().0, 7);
    }

    #[test]
    fn preloaded_registry_caches_until_manifests_are_added_modified_or_removed() {
        let directory = manifest_dir(&["alpha"]);
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let mut builds = 0;
        for _ in 0..3 {
            let registry = load_preloaded(Some(canonical.clone()), || {
                builds += 1;
                Registry::load(directory.path())
            })
            .unwrap();
            assert_eq!(names(&registry), vec!["alpha".to_owned()]);
        }
        assert_eq!(
            builds, 1,
            "unchanged preloaded directory must reuse its cached Arc<Registry>"
        );

        // Adding a manifest reloads immediately.
        write_manifest(directory.path(), "beta");
        let added = load_preloaded(Some(canonical.clone()), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 2);
        assert_eq!(names(&added), vec!["alpha".to_owned(), "beta".to_owned()]);

        // Same-size edit with restored mtime reloads immediately.
        let path = directory.path().join("beta.json");
        let before_mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let original = fs::read_to_string(&path).unwrap();
        let changed = original.replace("beta", "brav");
        assert_eq!(changed.len(), original.len());
        fs::write(&path, changed).unwrap();
        restore_modified_time(&path, before_mtime);
        let modified = load_preloaded(Some(canonical.clone()), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 3);
        assert_eq!(
            names(&modified),
            vec!["alpha".to_owned(), "brav".to_owned()]
        );

        // Removing a manifest reloads immediately.
        fs::remove_file(&path).unwrap();
        let removed = load_preloaded(Some(canonical.clone()), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 4);
        assert_eq!(names(&removed), vec!["alpha".to_owned()]);

        // A failing reload drops the stale entry rather than serving it again.
        write_manifest(directory.path(), "gamma");
        assert!(
            load_preloaded(Some(canonical.clone()), || anyhow::bail!("reload failed")).is_err()
        );
        let recovered = load_preloaded(Some(canonical), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 5);
        assert_eq!(
            names(&recovered),
            vec!["alpha".to_owned(), "gamma".to_owned()]
        );
    }

    #[test]
    fn preloaded_registry_tracks_absent_to_present_transitions_and_isolates_host_state() {
        #[derive(Default)]
        struct Marker(u32);
        let directory = manifest_dir(&["alpha"]);
        let canonical = fs::canonicalize(directory.path()).unwrap();
        clear_preloaded();
        let mut builds = 0;
        let empty = load_preloaded(None, || {
            builds += 1;
            Ok(Registry::default())
        })
        .unwrap();
        assert!(names(&empty).is_empty());
        assert_eq!(builds, 1);

        let present = load_preloaded(Some(canonical.clone()), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(names(&present), vec!["alpha".to_owned()]);
        assert_eq!(builds, 2);

        present.set_host_state(Marker(42));
        let second = load_preloaded(Some(canonical), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 2);
        assert_eq!(second.host_state::<Marker>().0, 0);
        assert_eq!(present.host_state::<Marker>().0, 42);

        let empty_again = load_preloaded(None, || {
            builds += 1;
            Ok(Registry::default())
        })
        .unwrap();
        assert!(names(&empty_again).is_empty());
        assert_eq!(builds, 3);
    }

    #[test]
    fn preloaded_warm_and_aba_guard() {
        let directory = manifest_dir(&["alpha"]);
        let canonical = fs::canonicalize(directory.path()).unwrap();
        clear_preloaded();
        let mut warmed = 0;
        warm_preloaded(Some(canonical.clone()), || {
            warmed += 1;
            let registry = Registry::load(directory.path())?;
            write_manifest(directory.path(), "beta");
            Ok(registry)
        })
        .unwrap();
        assert_eq!(warmed, 1);
        let mut reloaded = false;
        let loaded = load_preloaded(Some(canonical), || {
            reloaded = true;
            Registry::load(directory.path())
        })
        .unwrap();
        assert!(reloaded, "ABA change during preloaded warm must not cache");
        assert_eq!(names(&loaded), vec!["alpha".to_owned(), "beta".to_owned()]);
    }

    #[test]
    fn bundled_overlay_directory_caches_and_invalidates_on_edit_or_extra() {
        enable();
        let directory = tempfile::tempdir().unwrap();
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let mut shipped_count = 0usize;
        for entry in fs::read_dir(&shipped).unwrap() {
            let entry = entry.unwrap();
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                fs::copy(entry.path(), directory.path().join(entry.file_name())).unwrap();
                shipped_count += 1;
            }
        }
        write_manifest(directory.path(), "overlay_extra");
        let source = directory_source(&directory);

        let mut builds = 0usize;
        let first = load(source.clone(), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 1);
        assert_eq!(first.bundled_reuse_count(), shipped_count);
        assert_eq!(
            first.resolve("overlay_extra").unwrap().name,
            "overlay_extra"
        );

        let second = load(source.clone(), || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 1, "unchanged overlay directory must hit cache");
        assert_eq!(second.bundled_reuse_count(), shipped_count);

        // Same-size edit with restored mtime on a bundled file invalidates the cached overlay
        // and falls back to parsing the modified file from disk.
        let awk = directory.path().join("awk.json");
        let before_mtime = fs::metadata(&awk).unwrap().modified().unwrap();
        let original = fs::read_to_string(&awk).unwrap();
        let changed = original.replace("\"binary\": \"awk\"", "\"binary\": \"sed\"");
        assert_eq!(original.len(), changed.len());
        fs::write(&awk, changed).unwrap();
        restore_modified_time(&awk, before_mtime);

        let third = load(source, || {
            builds += 1;
            Registry::load(directory.path())
        })
        .unwrap();
        assert_eq!(builds, 2, "modified bundled file must rebuild cache");
        assert_eq!(third.bundled_reuse_count(), shipped_count - 1);
        assert_eq!(third.resolve("awk").unwrap().binary, "sed");
        assert_eq!(third.resolve("cat").unwrap().name, "cat");
    }
}
