//! Versioned, declarative applet input, output, outcome, and lifecycle contracts.
//!
//! These types describe boundaries. They do not grant a sandbox or enforce
//! capabilities by themselves; hosts decide which declared capabilities to
//! permit.

use crate::ast::{InputType, Value};
use anyhow::{anyhow, bail, Context, Result};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::fmt;
use std::path::PathBuf;

pub mod health;
pub mod reconcile;

const NONEMPTY_TEXT_WHITESPACE_PATTERN: &str =
    r"^[\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]*$";
/// A small set of explicit string refinements supported by applet contracts.
/// These are intentionally named formats rather than arbitrary regular
/// expressions, so validation stays predictable across hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StringPattern {
    OctalMode,
    HexColorOptionalHash,
}

impl StringPattern {
    pub fn matches(self, value: &str) -> bool {
        match self {
            Self::OctalMode => {
                (1..=4).contains(&value.len())
                    && value.bytes().all(|byte| (b'0'..=b'7').contains(&byte))
            }
            Self::HexColorOptionalHash => {
                let digits = value.strip_prefix('#').unwrap_or(value);
                digits.len() == 6 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
            }
        }
    }

    /// JSON Schema projection for clients that support the standard pattern
    /// keyword. Runtime validation uses `matches` above, not a regex engine.
    pub fn json_schema_pattern(self) -> &'static str {
        match self {
            Self::OctalMode => "^[0-7]{1,4}$",
            Self::HexColorOptionalHash => "^#?[0-9A-Fa-f]{6}$",
        }
    }

    pub(crate) fn guarantees_nonempty(self) -> bool {
        match self {
            Self::OctalMode | Self::HexColorOptionalHash => true,
        }
    }

    pub(crate) fn guarantees_single_line(self) -> bool {
        match self {
            Self::OctalMode | Self::HexColorOptionalHash => true,
        }
    }
}

/// How a host should connect one standard stream for a manifest's native
/// command. An omitted stream in [`StdioContract`] keeps the host's legacy
/// behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StdioDisposition {
    Capture,
    Discard,
    Inherit,
}

/// Optional manifest defaults for stdout and stderr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StdioContract {
    #[serde(default, deserialize_with = "deserialize_present")]
    pub stdout: Option<StdioDisposition>,
    #[serde(default, deserialize_with = "deserialize_present")]
    pub stderr: Option<StdioDisposition>,
}

/// Per-applet environment changes. Values are part of the manifest execution
/// identity, while Debug and discovery output expose names only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletEnvironment {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unset: BTreeSet<String>,
}

impl std::fmt::Debug for AppletEnvironment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppletEnvironment")
            .field("set", &self.set.keys().collect::<Vec<_>>())
            .field("unset", &self.unset)
            .finish()
    }
}

impl AppletEnvironment {
    pub(crate) fn validate(&self) -> Result<()> {
        for (name, value) in &self.set {
            if !valid_env_name(name) {
                bail!("environment variable name {name:?} is invalid");
            }
            if value.contains('\0') {
                bail!("environment variable {name:?} contains a NUL byte");
            }
        }
        for name in &self.unset {
            if !valid_env_name(name) {
                bail!("environment variable name {name:?} is invalid");
            }
            if self.set.contains_key(name) {
                bail!("environment variable {name:?} cannot be both set and unset");
            }
        }
        Ok(())
    }
}

impl StdioContract {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.stdout.is_none() && self.stderr.is_none() {
            bail!("stdio must declare stdout, stderr, or both");
        }
        Ok(())
    }
}

/// The backend selected by a versioned applet contract.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppletBackend {
    /// Launch the manifest's binary as a native command.
    #[default]
    Command,
    /// Dispatch to a built-in applet implementation in the host process.
    InProcess,
    /// Keep a JSON-lines worker alive across calls.
    JsonLinesWorker,
    /// Execute a finite program entry selected from a verified local module,
    /// or supervise a scheduled/listener module service when paired with its v2
    /// interface.
    ProgramModule,
    /// Invoke the versioned `execute.applet/1` HTTP protocol.
    Remote,
}

/// The supported applet lifecycle protocols.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Lifecycle {
    #[serde(rename = "oneshot")]
    #[default]
    OneShot,
    /// Run an interface-2 `.program` schedule or listener under the host's
    /// service supervisor. The source trigger selects the service driver.
    ProgramService,
    #[serde(rename = "json_lines")]
    JsonLines {
        /// Highest JSON-lines framing version this worker implements. Existing
        /// manifests default to version 1; version 2 uses a startup handshake
        /// before sending compact base64 bytes and typed JSON values.
        #[serde(default = "default_worker_protocol_version")]
        #[serde(skip_serializing_if = "is_default_worker_protocol_version")]
        protocol_version: u32,
        /// Arguments passed when the worker process starts.
        #[serde(default = "default_worker_startup_arguments")]
        startup_arguments: Vec<String>,
        /// Maximum time in milliseconds to wait for a worker response.
        #[serde(default = "default_worker_timeout_ms")]
        timeout_ms: u64,
        /// Maximum encoded request or response frame size.
        #[serde(default = "default_worker_max_frame_bytes")]
        max_frame_bytes: usize,
        /// Maximum retained bytes from worker stderr.
        #[serde(default = "default_worker_max_stderr_bytes")]
        max_stderr_bytes: usize,
    },
}

fn default_worker_startup_arguments() -> Vec<String> {
    vec!["--worker".into()]
}

fn default_worker_timeout_ms() -> u64 {
    30_000
}

fn default_worker_max_frame_bytes() -> usize {
    8 * 1_048_576
}

fn default_worker_max_stderr_bytes() -> usize {
    64 * 1_024
}

fn default_worker_protocol_version() -> u32 {
    1
}

fn is_default_worker_protocol_version(value: &u32) -> bool {
    *value == default_worker_protocol_version()
}

fn default_remote_timeout_ms() -> u64 {
    30_000
}

fn default_remote_frame_bytes() -> usize {
    1_048_576
}

impl Lifecycle {
    pub fn validate(&self) -> Result<()> {
        if let Self::JsonLines {
            protocol_version,
            startup_arguments,
            timeout_ms,
            max_frame_bytes,
            max_stderr_bytes,
        } = self
        {
            if !(1..=2).contains(protocol_version) {
                bail!("json_lines protocol_version must be 1 or 2");
            }
            if *timeout_ms == 0 || *timeout_ms > 300_000 {
                bail!("json_lines timeout_ms must be between 1 and 300000");
            }
            if *max_frame_bytes == 0 || *max_frame_bytes > 64 * 1024 * 1024 {
                bail!("json_lines max_frame_bytes must be between 1 and 67108864");
            }
            if *max_stderr_bytes == 0 || *max_stderr_bytes > 1024 * 1024 {
                bail!("json_lines max_stderr_bytes must be between 1 and 1048576");
            }
            if startup_arguments
                .iter()
                .any(|argument| argument.contains('\0'))
            {
                bail!("json_lines startup arguments cannot contain a NUL byte");
            }
        }
        Ok(())
    }

    pub fn is_json_lines(&self) -> bool {
        matches!(self, Self::JsonLines { .. })
    }

    pub fn is_program_service(&self) -> bool {
        matches!(self, Self::ProgramService)
    }
}

/// Reference to a finite or persistent program exported by a local `.program` module.
/// Paths are resolved relative to the applet manifest and confined to the
/// configured module root by the module loader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramModule {
    pub source: PathBuf,
    pub entry: String,
    pub interface_version: u32,
    /// SHA-256 of the `.program` source bytes. Required at load time for a
    /// direct-source module unless `allow_unpinned` is set; when present in
    /// package mode it must also match the locked export source.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_sha256: Option<String>,
    /// Explicit opt-out of the direct-source hash pin. Default is fail-closed:
    /// an unpinned direct-source module is refused at load time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_unpinned: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub package_manifest: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub package_lock: Option<PathBuf>,
    /// SHA-256 of the package manifest file bytes. When present (package mode
    /// only), the loader verifies the manifest bytes on every run before
    /// parsing or trusting the package manifest, anchoring its export metadata
    /// and dependency pins in the applet manifest.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub package_manifest_sha256: Option<String>,
    /// SHA-256 of the package lock file bytes. When present (package mode
    /// only), the loader verifies the lock bytes on every run before trusting
    /// the lock, anchoring the whole pinned package graph in the applet
    /// manifest instead of only in the writable module root.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub package_lock_sha256: Option<String>,
}

impl ProgramModule {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.interface_version, 1 | 2) {
            bail!(
                "unsupported program module interface version {}; supported versions are 1 (finite) and 2 (persistent service)",
                self.interface_version
            );
        }
        validate_manifest_relative_path(&self.source, "program module source")?;
        if !valid_port_name(&self.entry) {
            bail!("program module entry must be an identifier");
        }
        if self.package_manifest.is_some() != self.package_lock.is_some() {
            bail!("program module package_manifest and package_lock must be declared together");
        }
        if let Some(path) = &self.package_manifest {
            validate_manifest_relative_path(path, "program module package_manifest")?;
        }
        if let Some(path) = &self.package_lock {
            validate_manifest_relative_path(path, "program module package_lock")?;
        }
        if let Some(pin) = &self.source_sha256 {
            if pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("program module source_sha256 must be a 64-character SHA-256 hex digest");
            }
        }
        if let Some(pin) = &self.package_manifest_sha256 {
            if pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!(
                    "program module package_manifest_sha256 must be a 64-character SHA-256 hex digest"
                );
            }
        }
        if self.package_manifest_sha256.is_some() && self.package_manifest.is_none() {
            bail!(
                "program module package_manifest_sha256 requires package_manifest and package_lock"
            );
        }
        if let Some(pin) = &self.package_lock_sha256 {
            if pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!(
                    "program module package_lock_sha256 must be a 64-character SHA-256 hex digest"
                );
            }
        }
        if self.package_lock_sha256.is_some() && self.package_manifest.is_none() {
            bail!("program module package_lock_sha256 requires package_manifest and package_lock");
        }
        if self.allow_unpinned && self.source_sha256.is_some() {
            bail!("program module allow_unpinned cannot be combined with source_sha256");
        }
        if self.allow_unpinned && self.package_manifest.is_some() {
            bail!(
                "program module allow_unpinned applies only to direct-source modules, not package mode"
            );
        }
        Ok(())
    }
}

/// Explicit source for a bearer credential used by a remote applet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteAuthSource {
    BearerEnv { name: String },
    BearerFile { path: PathBuf },
}

/// Transport settings for one `execute.applet/1` endpoint. This declaration
/// identifies the remote boundary; hosts still validate URL policy before
/// reading credentials or opening a connection.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteEndpointConfig {
    pub endpoint: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub auth: Option<RemoteAuthSource>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_loopback_http_fixture: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_discovery: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub descriptor_cache: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub descriptor_sha256: Option<String>,
    #[serde(default = "default_remote_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_remote_frame_bytes")]
    pub max_request_bytes: usize,
    #[serde(default = "default_remote_frame_bytes")]
    pub max_response_bytes: usize,
}

impl std::fmt::Debug for RemoteEndpointConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteEndpointConfig")
            .field("endpoint", &"<redacted>")
            .field(
                "auth",
                &self.auth.as_ref().map(|auth| match auth {
                    RemoteAuthSource::BearerEnv { .. } => "bearer_env",
                    RemoteAuthSource::BearerFile { .. } => "bearer_file",
                }),
            )
            .field(
                "allow_loopback_http_fixture",
                &self.allow_loopback_http_fixture,
            )
            .field("allow_discovery", &self.allow_discovery)
            .field(
                "descriptor_cache",
                &self.descriptor_cache.as_ref().map(|_| "<configured>"),
            )
            .field(
                "descriptor_sha256",
                &self.descriptor_sha256.as_ref().map(|_| "<configured>"),
            )
            .field("timeout_ms", &self.timeout_ms)
            .field("max_request_bytes", &self.max_request_bytes)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl RemoteEndpointConfig {
    pub fn validate_declaration(&self) -> Result<()> {
        if self.endpoint.is_empty() || self.endpoint.contains('\0') {
            bail!("remote endpoint must be a nonempty string without NUL bytes");
        }
        if self.descriptor_cache.is_some() != self.descriptor_sha256.is_some() {
            bail!("remote descriptor_cache and descriptor_sha256 must be declared together");
        }
        if let Some(path) = &self.descriptor_cache {
            validate_manifest_relative_path(path, "remote descriptor_cache")?;
        }
        if let Some(digest) = &self.descriptor_sha256 {
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                bail!("remote descriptor_sha256 must be 64 lowercase hexadecimal characters");
            }
        }
        if self.timeout_ms == 0 || self.timeout_ms > 300_000 {
            bail!("remote timeout_ms must be between 1 and 300000");
        }
        if self.max_request_bytes == 0
            || self.max_request_bytes > 16 * 1_048_576
            || self.max_response_bytes == 0
            || self.max_response_bytes > 16 * 1_048_576
        {
            bail!("remote frame limits must be between 1 and 16777216 bytes");
        }
        match &self.auth {
            Some(RemoteAuthSource::BearerEnv { name }) if valid_env_name(name) => {}
            Some(RemoteAuthSource::BearerFile { path }) => {
                if path.as_os_str().is_empty() || path.to_string_lossy().contains('\0') {
                    bail!("remote bearer file path must be nonempty and contain no NUL bytes");
                }
            }
            Some(RemoteAuthSource::BearerEnv { .. }) => {
                bail!("remote bearer environment name is invalid")
            }
            None => {}
        }
        Ok(())
    }
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

/// Validate a relative reference that is resolved from a manifest origin.
/// Parent components stay visible so the owning loader can resolve and apply
/// any required canonical-root policy before opening the path.
fn validate_manifest_relative_path(path: &std::path::Path, label: &str) -> Result<()> {
    let path_text = path.to_string_lossy();
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path_text.contains('\0')
        || path_text.len() > 4096
    {
        bail!("{label} must be a nonempty relative path without NUL bytes and at most 4096 bytes");
    }
    if path.components().any(|component| {
        matches!(
            component,
            std::path::Component::RootDir | std::path::Component::Prefix(_)
        )
    }) {
        bail!("{label} cannot contain root path components");
    }
    Ok(())
}

/// Namespaced machine-readable capability identifier. The vocabulary is
/// extensible; hosts exact-match these IDs against their grant policy.
pub type Capability = String;

/// Effects use the same extensible identifier syntax as capabilities. A
/// declared effect must also be present in the capability set.
pub type Effect = String;

/// Shipped effect names that the prefix rules below do not place. Each one is mapped on
/// purpose: reading host state is `reads`; creating or locking a file is `writes`; an
/// action that starts or drives another program is `process`. Installing packages,
/// elevating privileges, and controlling services change the system, so they are
/// `system`, which approving `process` does not cover.
const EXPLICIT_EFFECTS: &[(&str, &str)] = &[
    ("clock.read", "reads"),
    ("compositor.dispatch", "process"),
    ("filesystem.lock", "writes"),
    ("network.loopback", "network"),
    ("package.install", "system"),
    ("privilege.elevate", "system"),
    ("systemd.control", "system"),
];

/// The category one declared effect string belongs to. Both the legacy `fs.read*`
/// prefix and the shipped `filesystem.read*` vocabulary map to `reads`, so honest
/// file readers stay cacheable and pass the gate without an `undeclared` approval.
/// A `process.exec` *effect* (child command execution beyond the spawn itself, such
/// as `awk` `system()`, GNU `sed` `e`, or `git.commit` hooks/GPG/editors) stays
/// `undeclared` on purpose. The advisory gate reports it as a violation unless
/// explicitly approved with `--allow undeclared`, and the capability policy
/// refuses any grant that withholds `process.exec`; the native sandbox path
/// additionally narrows the surrounding filesystem/network grants to the
/// declared effects, but it does not individually confine the child command.
/// The marking is conservative: platforms lacking a vector (e.g. BSD `sed`
/// without `e`) still declare it and still require the same approval.
pub fn effect_category(effect: &str) -> &'static str {
    if let Some((_, category)) = EXPLICIT_EFFECTS.iter().find(|(name, _)| *name == effect) {
        category
    } else if effect.starts_with("fs.read") || effect.starts_with("filesystem.read") {
        "reads"
    } else if effect.starts_with("fs.write")
        || effect.starts_with("file.write")
        || effect.contains(".write")
    {
        "writes"
    } else if effect.starts_with("network.") {
        "network"
    } else if effect == "process.spawn" {
        "process"
    } else {
        "undeclared"
    }
}

/// Whether every declared effect is a read, or none is declared. Re-running such an
/// applet repeats no write, process, network, or system effect.
pub fn effects_are_read_only(effects: &[Effect]) -> bool {
    effects
        .iter()
        .all(|effect| effect_category(effect) == "reads")
}

/// How the output bytes become a typed value at the explicit contract boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputEncoding {
    Raw,
    Json,
}

/// Declared information sensitivity for one applet port. Unknown remains a
/// distinct, conservative value rather than being treated as public data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Sensitivity {
    Public,
    Internal,
    Confidential,
    Secret,
    #[default]
    Unknown,
}

impl Sensitivity {
    pub fn rank(self) -> u8 {
        match self {
            Self::Public => 0,
            Self::Internal => 1,
            Self::Confidential => 2,
            Self::Secret => 3,
            Self::Unknown => 4,
        }
    }
}

/// A top-level output schema. `encoding` is explicit whenever a contract
/// declares an output schema; an omitted output schema means raw bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSchema {
    #[serde(rename = "type")]
    pub kind: OutputType,
    pub encoding: OutputEncoding,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub items: Option<Box<ValueSchema>>,
    #[serde(default, deserialize_with = "deserialize_unique_map")]
    pub fields: BTreeMap<String, ValueSchema>,
    #[serde(default)]
    pub required: Vec<String>,
    /// Allowed string values when `type` is `text`.
    #[serde(
        default,
        rename = "enum",
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub enum_values: Option<Vec<String>>,
    /// Preserve the declared item type of a named list parameter in this output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_as_parameter: Option<String>,
    /// Map a text field of a record output to the list parameter whose literal
    /// items are the only values that field can hold, such as `label` to
    /// `labels` for a classifier. Checked statically when the list is literal.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enum_from_parameter: BTreeMap<String, String>,
    /// Remove exactly one final LF from raw UTF-8 text or path output. No other
    /// whitespace or line ending is normalized.
    #[serde(default)]
    pub trim_final_lf: bool,
}

// This is only a fast-path eligibility bound. Deeper values go through the
// original strict byte parser, which remains authoritative for recursion
// limits and therefore preserves acceptance and error behavior.
#[cfg(any(not(target_arch = "wasm32"), test))]
const MAX_PREDECODED_JSON_CONTAINER_DEPTH: usize = 64;

#[cfg(any(not(target_arch = "wasm32"), test))]
fn predecoded_json_depth_is_safe(value: &serde_json::Value) -> bool {
    fn visit(value: &serde_json::Value, depth: usize) -> bool {
        match value {
            serde_json::Value::Array(items) => {
                if depth >= MAX_PREDECODED_JSON_CONTAINER_DEPTH {
                    return false;
                }
                items.iter().all(|item| visit(item, depth + 1))
            }
            serde_json::Value::Object(fields) => {
                if depth >= MAX_PREDECODED_JSON_CONTAINER_DEPTH {
                    return false;
                }
                fields.values().all(|field| visit(field, depth + 1))
            }
            _ => true,
        }
    }

    visit(value, 0)
}

/// Types supported at an applet output boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputType {
    Bytes,
    Text,
    Path,
    Integer,
    /// A nonnegative JSON integer in the full u64 domain.
    #[serde(rename = "unsigned_integer")]
    UnsignedInteger,
    /// A nonnegative integer in the platform's `usize` domain.
    #[serde(rename = "usize")]
    Usize,
    /// Any finite JSON numeric value, including integers and fractions.
    Number,
    Boolean,
    Json,
    Record,
    List,
}

/// A recursive JSON field schema used inside a record output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueSchema {
    #[serde(rename = "type")]
    pub kind: OutputType,
    /// Restrict a JSON value to the scalar types accepted by text templates.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scalar_only: bool,
    /// Schema applied to arbitrary property names on an open record. Records
    /// remain closed when this is omitted.
    #[serde(
        default,
        rename = "additionalProperties",
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub additional_properties: Option<Box<ValueSchema>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_properties: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_properties: Option<usize>,
    /// Require text to contain at least one non-whitespace character.
    #[serde(default, skip_serializing_if = "is_false")]
    pub nonempty: bool,
    /// Permit JSON null in addition to `kind`. JSON itself already includes
    /// null; this flag is useful for typed union fields such as envelopes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub nullable: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub items: Option<Box<ValueSchema>>,
    /// Minimum number of entries in a list. `None` leaves cardinality open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<usize>,
    #[serde(
        default,
        deserialize_with = "deserialize_unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub fields: BTreeMap<String, ValueSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    /// Allowed string values when `type` is `text`.
    #[serde(
        default,
        rename = "enum",
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub enum_values: Option<Vec<String>>,
    /// Require text values to contain neither carriage returns nor line feeds.
    /// Empty text remains valid.
    #[serde(default, skip_serializing_if = "is_false")]
    pub single_line: bool,
    /// Inclusive numeric lower bound when `type` is `integer` or `number`.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub minimum: Option<serde_json::Number>,
    /// A named character pattern for text values. References are type-checked
    /// statically and the concrete pattern is checked after runtime resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<StringPattern>,
}

/// A named typed port on a versioned applet interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletPort {
    pub schema: ValueSchema,
    pub delivery: PortDelivery,
    #[serde(default, skip_serializing_if = "is_unknown_sensitivity")]
    pub sensitivity: Sensitivity,
    /// JSON Pointer into the applet's canonical output value. Valid only for
    /// stdout-backed output ports.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pointer: Option<String>,
    /// Explicit framing for the special `stdin` input port. Other named
    /// parameter and event ports carry typed values directly.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub encoding: Option<OutputEncoding>,
}

fn is_unknown_sensitivity(value: &Sensitivity) -> bool {
    *value == Sensitivity::Unknown
}

/// Whether a port carries one value, a stream of data records, or events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortDelivery {
    Single,
    Records,
    Events,
}

/// Named port namespaces for a versioned applet interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletPorts {
    #[serde(
        default,
        deserialize_with = "deserialize_unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub inputs: BTreeMap<String, AppletPort>,
    #[serde(
        default,
        deserialize_with = "deserialize_unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub outputs: BTreeMap<String, AppletPort>,
    #[serde(
        default,
        deserialize_with = "deserialize_unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub events: BTreeMap<String, AppletPort>,
}

fn deserialize_unique_map<'de, D, T>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct UniqueMapVisitor<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for UniqueMapVisitor<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object with unique keys")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, T>()? {
                if values.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                }
                values.insert(key, value);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_map(UniqueMapVisitor(std::marker::PhantomData))
}

impl ValueSchema {
    /// Validate recursive record/list structure and semantic path constraints.
    pub fn validate(&self) -> Result<()> {
        validate_min_items(self)?;
        validate_schema_parts(
            self.kind,
            self.additional_properties.as_deref(),
            self.min_properties,
            self.max_properties,
            self.nonempty,
            self.scalar_only,
            self.items.as_deref(),
            &self.fields,
            &self.required,
            self.enum_values.as_deref(),
            self.single_line,
            self.pattern,
            self.nullable,
            self.minimum.as_ref(),
            true,
        )
    }

    pub fn json_schema(&self) -> serde_json::Value {
        schema_json(
            self.kind,
            self.additional_properties.as_deref(),
            self.min_properties,
            self.max_properties,
            self.nonempty,
            self.scalar_only,
            self.items.as_deref(),
            &self.fields,
            &self.required,
            self.enum_values.as_deref(),
            self.single_line,
            self.pattern,
            self.nullable,
            self.minimum.as_ref(),
            self.min_items,
        )
    }

    /// Validate an AST value against this recursive schema. Byte payloads are
    /// carried separately and cannot be represented by `Value`.
    pub fn validate_value(&self, value: &Value) -> Result<()> {
        self.validate()?;
        validate_ast_value(self, value)
    }

    /// Return whether every value produced by this schema is accepted by
    /// `target`, without a conversion. This relation is directional: for
    /// example, Integer is assignable to Number, while Number is not
    /// assignable to Integer.
    pub fn is_assignable_to(&self, target: &Self) -> bool {
        schema_cardinality_assignable(self, target) && schema_is_assignable(self, target)
    }
}

fn validate_min_items(schema: &ValueSchema) -> Result<()> {
    if schema.min_items.is_some() && schema.kind != OutputType::List {
        bail!("min_items applies only to list schemas");
    }
    for field in schema.fields.values() {
        validate_min_items(field)?;
    }
    if let Some(additional) = schema.additional_properties.as_deref() {
        validate_min_items(additional)?;
    }
    if let Some(item) = schema.items.as_deref() {
        validate_min_items(item)?;
    }
    Ok(())
}

fn schema_cardinality_assignable(source: &ValueSchema, target: &ValueSchema) -> bool {
    if source.kind == OutputType::List
        && target.kind == OutputType::List
        && target.min_items.is_some_and(|minimum| {
            minimum > 0
                && source
                    .min_items
                    .is_none_or(|source_min| source_min < minimum)
        })
    {
        return false;
    }
    target.fields.iter().all(|(name, target_field)| {
        source
            .fields
            .get(name)
            .or(source.additional_properties.as_deref())
            .is_none_or(|source_field| schema_cardinality_assignable(source_field, target_field))
    }) && source
        .additional_properties
        .as_deref()
        .is_none_or(|source_value| {
            target
                .fields
                .values()
                .all(|target_field| schema_cardinality_assignable(source_value, target_field))
                && target
                    .additional_properties
                    .as_deref()
                    .is_none_or(|target_value| {
                        schema_cardinality_assignable(source_value, target_value)
                    })
        })
        && match (source.items.as_deref(), target.items.as_deref()) {
            (Some(source_item), Some(target_item)) => {
                schema_cardinality_assignable(source_item, target_item)
            }
            _ => true,
        }
}

fn schema_is_assignable(source: &ValueSchema, target: &ValueSchema) -> bool {
    let kinds_assignable = source.kind == target.kind
        || (source.kind == OutputType::UnsignedInteger
            && target.kind == OutputType::Usize
            && usize::MAX as u128 >= u64::MAX as u128)
        || matches!(
            (source.kind, target.kind),
            (
                OutputType::Integer | OutputType::UnsignedInteger | OutputType::Usize,
                OutputType::Number | OutputType::Json
            ) | (OutputType::Usize, OutputType::UnsignedInteger)
                | (OutputType::Number, OutputType::Json)
                | (
                    OutputType::Text
                        | OutputType::Path
                        | OutputType::Boolean
                        | OutputType::Record
                        | OutputType::List,
                    OutputType::Json
                )
        );
    if !kinds_assignable {
        return false;
    }
    let source_may_be_null = source.nullable || source.kind == OutputType::Json;
    let target_accepts_null = target.nullable || target.kind == OutputType::Json;
    if source_may_be_null && !target_accepts_null {
        return false;
    }
    if let Some(target_minimum) = target.minimum.as_ref() {
        let minimum_satisfied = match source.kind {
            OutputType::Integer => {
                let lower_bound = effective_integer_minimum(source.minimum.as_ref());
                compare_integer_to_number(lower_bound, target_minimum)
                    .is_some_and(|ordering| ordering != std::cmp::Ordering::Less)
            }
            OutputType::UnsignedInteger | OutputType::Usize => {
                compare_integer_to_number(0, target_minimum)
                    .is_some_and(|ordering| ordering != std::cmp::Ordering::Less)
            }
            OutputType::Number => source.minimum.as_ref().is_some_and(|source_minimum| {
                compare_numbers(source_minimum, target_minimum)
                    .is_some_and(|ordering| ordering != std::cmp::Ordering::Less)
            }),
            _ => true,
        };
        if !minimum_satisfied {
            return false;
        }
    }
    if source.kind != target.kind {
        return true;
    }
    match source.kind {
        OutputType::Text => {
            (!target.nonempty || text_schema_guarantees_nonempty(source))
                && (!target.single_line || text_schema_guarantees_single_line(source))
                && enum_assignable(source.enum_values.as_deref(), target.enum_values.as_deref())
                && pattern_assignable(
                    source.pattern,
                    source.enum_values.as_deref(),
                    target.pattern,
                )
        }
        OutputType::Record => {
            // A target may declare optional fields the source never emits.
            // Conversely, every source field must be accepted by the target,
            // and any target-required field must always be present in source
            // values.
            let source_min_properties = source
                .min_properties
                .unwrap_or(0)
                .max(source.required.len());
            let source_max_properties = if source.additional_properties.is_none() {
                Some(
                    source
                        .max_properties
                        .map_or(source.fields.len(), |maximum| {
                            maximum.min(source.fields.len())
                        }),
                )
            } else {
                source.max_properties
            };
            source.fields.iter().all(|(name, source_field)| {
                target
                    .fields
                    .get(name)
                    .or(target.additional_properties.as_deref())
                    .is_some_and(|target_field| schema_is_assignable(source_field, target_field))
            }) && source
                .additional_properties
                .as_deref()
                .is_none_or(|source_value| {
                    target
                        .fields
                        .iter()
                        .filter(|(name, _)| !source.fields.contains_key(*name))
                        .all(|(_, target_field)| schema_is_assignable(source_value, target_field))
                        && target
                            .additional_properties
                            .as_deref()
                            .is_some_and(|target_value| {
                                schema_is_assignable(source_value, target_value)
                            })
                })
                && target
                    .required
                    .iter()
                    .all(|name| source.required.contains(name))
                && target
                    .min_properties
                    .is_none_or(|minimum| source_min_properties >= minimum)
                && target.max_properties.is_none_or(|maximum| {
                    source_max_properties.is_some_and(|source_maximum| source_maximum <= maximum)
                })
        }
        OutputType::List => match (source.items.as_deref(), target.items.as_deref()) {
            (Some(source_item), Some(target_item)) => {
                schema_is_assignable(source_item, target_item)
            }
            _ => false,
        },
        OutputType::Json => !target.scalar_only || source.scalar_only,
        _ => true,
    }
}

pub(crate) fn text_schema_guarantees_nonempty(schema: &ValueSchema) -> bool {
    schema.nonempty
        || schema
            .pattern
            .is_some_and(StringPattern::guarantees_nonempty)
        || schema.enum_values.as_ref().is_some_and(|values| {
            !values.is_empty()
                && values
                    .iter()
                    .all(|value| !value.trim().is_empty() && !value.contains('\0'))
        })
}

pub(crate) fn text_schema_guarantees_single_line(schema: &ValueSchema) -> bool {
    schema.single_line
        || schema
            .pattern
            .is_some_and(StringPattern::guarantees_single_line)
        || schema.enum_values.as_ref().is_some_and(|values| {
            !values.is_empty() && values.iter().all(|value| !value.contains(['\n', '\r']))
        })
}

fn enum_assignable(source: Option<&[String]>, target: Option<&[String]>) -> bool {
    match (source, target) {
        (_, None) => true,
        (Some(source), Some(target)) => source.iter().all(|value| target.contains(value)),
        (None, Some(_)) => false,
    }
}

fn pattern_assignable(
    source: Option<StringPattern>,
    source_enum: Option<&[String]>,
    target: Option<StringPattern>,
) -> bool {
    match target {
        None => true,
        Some(target) if source == Some(target) => true,
        Some(target) => {
            source_enum.is_some_and(|values| values.iter().all(|value| target.matches(value)))
        }
    }
}

fn validate_enum_schema(kind: OutputType, values: Option<&[String]>) -> Result<()> {
    let Some(values) = values else {
        return Ok(());
    };
    if kind != OutputType::Text {
        bail!("enum constraints apply only to text schemas");
    }
    if values.is_empty() {
        bail!("text enum constraints must contain at least one value");
    }
    let mut unique = BTreeSet::new();
    if values.iter().any(|value| !unique.insert(value)) {
        bail!("text enum constraints must not contain duplicate values");
    }
    Ok(())
}

fn validate_enum_value(values: Option<&[String]>, value: &str) -> Result<()> {
    if values.is_some_and(|values| !values.iter().any(|allowed| allowed == value)) {
        bail!("text value {value:?} is outside the declared enum");
    }
    Ok(())
}

fn validate_property_count(
    count: usize,
    minimum: Option<usize>,
    maximum: Option<usize>,
) -> Result<()> {
    if let Some(minimum) = minimum {
        if count < minimum {
            bail!("object must contain at least {minimum} properties");
        }
    }
    if let Some(maximum) = maximum {
        if count > maximum {
            bail!("object must contain at most {maximum} properties");
        }
    }
    Ok(())
}

fn validate_string_pattern(pattern: Option<StringPattern>, value: &str) -> Result<()> {
    if pattern.is_some_and(|pattern| !pattern.matches(value)) {
        bail!("text value {value:?} does not match the declared string pattern");
    }
    Ok(())
}

fn validate_ast_value(schema: &ValueSchema, value: &Value) -> Result<()> {
    if matches!(value, Value::Null) && schema.nullable {
        return Ok(());
    }
    match (schema.kind, value) {
        (OutputType::Bytes, _) => {
            bail!("bytes use the raw byte transport and cannot be represented as a Value")
        }
        (OutputType::Text, Value::String(text)) => {
            validate_enum_value(schema.enum_values.as_deref(), text)?;
            if schema.single_line && (text.contains('\n') || text.contains('\r')) {
                bail!("text value must not contain a carriage return or line feed");
            }
            if schema.nonempty && (text.trim().is_empty() || text.contains('\0')) {
                bail!("text value must be nonempty");
            }
            validate_string_pattern(schema.pattern, text)
        }
        (OutputType::Path, Value::String(path)) => {
            if path.is_empty() || path.contains('\0') {
                bail!("path value must be nonempty and contain no NUL bytes");
            }
            Ok(())
        }
        (OutputType::Integer, Value::Integer(value))
        | (OutputType::Number, Value::Integer(value)) => validate_numeric_minimum(
            schema.minimum.as_ref(),
            NumericValue::Integer(i128::from(*value)),
        ),
        (OutputType::Integer, Value::Number(value)) if value.as_i64().is_some() => {
            validate_numeric_minimum(schema.minimum.as_ref(), NumericValue::Number(value))
        }
        (OutputType::UnsignedInteger, Value::Integer(value)) if *value >= 0 => {
            validate_numeric_minimum(
                schema.minimum.as_ref(),
                NumericValue::Integer(i128::from(*value)),
            )
        }
        (OutputType::UnsignedInteger, Value::Number(value)) if value.as_u64().is_some() => {
            validate_numeric_minimum(schema.minimum.as_ref(), NumericValue::Number(value))
        }
        (OutputType::Usize, Value::Integer(value))
            if *value >= 0 && *value as u64 <= usize::MAX as u64 =>
        {
            validate_numeric_minimum(
                schema.minimum.as_ref(),
                NumericValue::Integer(i128::from(*value)),
            )
        }
        (OutputType::Usize, Value::Number(value))
            if value
                .as_u64()
                .is_some_and(|value| value <= usize::MAX as u64) =>
        {
            validate_numeric_minimum(schema.minimum.as_ref(), NumericValue::Number(value))
        }
        (OutputType::Number, Value::Number(value)) => {
            validate_numeric_minimum(schema.minimum.as_ref(), NumericValue::Number(value))
        }
        (OutputType::Boolean, Value::Bool(_)) => Ok(()),
        (OutputType::Json, value) => {
            if schema.scalar_only
                && !matches!(
                    value,
                    Value::String(_) | Value::Integer(_) | Value::Number(_) | Value::Bool(_)
                )
            {
                bail!("expected a text, number, or boolean scalar");
            }
            crate::structured::to_json(value)
                .context("validating value as JSON")
                .map(|_| ())
        }
        (OutputType::Record, Value::Record(values)) => {
            validate_property_count(values.len(), schema.min_properties, schema.max_properties)?;
            for name in &schema.required {
                if !values.contains_key(name) {
                    bail!("record is missing required field {name:?}");
                }
            }
            for (name, value) in values {
                let Some(field_schema) = schema
                    .fields
                    .get(name)
                    .or(schema.additional_properties.as_deref())
                else {
                    bail!("record contains undeclared field {name:?}");
                };
                validate_ast_value(field_schema, value)
                    .with_context(|| format!("validating record field {name:?}"))?;
            }
            Ok(())
        }
        (OutputType::List, Value::List(values)) => {
            if schema
                .min_items
                .is_some_and(|minimum| values.len() < minimum)
            {
                bail!("list requires at least {} items", schema.min_items.unwrap());
            }
            let item_schema = schema
                .items
                .as_deref()
                .ok_or_else(|| anyhow!("list schema is missing items"))?;
            for (index, value) in values.iter().enumerate() {
                validate_ast_value(item_schema, value)
                    .with_context(|| format!("validating list item {index}"))?;
            }
            Ok(())
        }
        (kind, _) => bail!("expected {kind:?} value"),
    }
}

fn validate_numeric_minimum(
    minimum: Option<&serde_json::Number>,
    value: NumericValue<'_>,
) -> Result<()> {
    if let Some(minimum) = minimum {
        let ordering = match value {
            NumericValue::Integer(value) => compare_integer_to_number(value, minimum),
            NumericValue::Number(value) => compare_numbers(value, minimum),
        }
        .ok_or_else(|| anyhow!("numeric value or schema minimum is not finite"))?;
        if ordering == std::cmp::Ordering::Less {
            bail!("numeric value is below the minimum {minimum}");
        }
    }
    Ok(())
}

enum NumericValue<'a> {
    Integer(i128),
    Number(&'a serde_json::Number),
}

fn compare_numbers(
    left: &serde_json::Number,
    right: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    match (integer_number(left), integer_number(right)) {
        (Some(left), Some(right)) => Some(left.cmp(&right)),
        (Some(left), None) => compare_integer_to_float(left, right.as_f64()?),
        (None, Some(right)) => {
            compare_integer_to_float(right, left.as_f64()?).map(std::cmp::Ordering::reverse)
        }
        (None, None) => {
            let left = left.as_f64()?;
            let right = right.as_f64()?;
            if left.is_finite() && right.is_finite() {
                left.partial_cmp(&right)
            } else {
                None
            }
        }
    }
}

/// Compare a validated manifest numeric value with a JSON Schema bound.
/// Integer values use exact integer comparisons, including above 2^53.
pub(crate) fn compare_numeric_value_to_number(
    value: &Value,
    bound: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    match value {
        Value::Integer(value) => compare_integer_to_number(i128::from(*value), bound),
        Value::Number(value) => compare_numbers(value, bound),
        _ => None,
    }
}

/// Compare two finite JSON numbers with the same semantics as `ValueSchema`.
pub(crate) fn compare_json_numbers(
    left: &serde_json::Number,
    right: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    compare_numbers(left, right)
}

fn integer_number(number: &serde_json::Number) -> Option<i128> {
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

fn compare_integer_to_number(
    integer: i128,
    number: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    match integer_number(number) {
        Some(number) => Some(integer.cmp(&number)),
        None => compare_integer_to_float(integer, number.as_f64()?),
    }
}

fn compare_integer_to_float(integer: i128, float: f64) -> Option<std::cmp::Ordering> {
    if !float.is_finite() {
        return None;
    }
    if float >= 2_f64.powi(127) {
        return Some(std::cmp::Ordering::Less);
    }
    if float < -2_f64.powi(127) {
        return Some(std::cmp::Ordering::Greater);
    }
    // Compare against the exact integer part of the f64, then inspect its
    // fractional remainder. Never cast `integer` to f64: that loses unit
    // precision above 2^53.
    let truncated = float.trunc() as i128;
    Some(match integer.cmp(&truncated) {
        std::cmp::Ordering::Equal if float.fract() > 0.0 => std::cmp::Ordering::Less,
        std::cmp::Ordering::Equal if float.fract() < 0.0 => std::cmp::Ordering::Greater,
        ordering => ordering,
    })
}

fn effective_integer_minimum(minimum: Option<&serde_json::Number>) -> i128 {
    let Some(minimum) = minimum else {
        return i128::from(i64::MIN);
    };
    if let Some(minimum) = integer_number(minimum) {
        return minimum.max(i128::from(i64::MIN));
    }
    let Some(minimum) = minimum.as_f64() else {
        return i128::from(i64::MIN);
    };
    if minimum <= i64::MIN as f64 {
        return i128::from(i64::MIN);
    }
    if minimum >= 2_f64.powi(63) {
        return i128::from(i64::MAX) + 1;
    }
    minimum.ceil() as i128
}

impl AppletPort {
    pub(crate) fn validate(&self) -> Result<()> {
        self.schema.validate()?;
        if let Some(pointer) = &self.pointer {
            json_pointer_segments(pointer)?;
        }
        Ok(())
    }
}

impl AppletPorts {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.inputs.is_empty() && self.outputs.is_empty() && self.events.is_empty() {
            bail!("contract ports must declare at least one input, output, or event");
        }
        for namespace in [&self.inputs, &self.outputs, &self.events] {
            for (name, port) in namespace {
                if !valid_port_name(name) {
                    bail!("contract port names must be identifiers; invalid name {name:?}");
                }
                port.validate()?;
            }
        }
        for (name, port) in &self.inputs {
            if port.pointer.is_some() {
                bail!("input ports cannot declare output JSON pointers");
            }
            if name == "stdin" {
                validate_stdin_port(port)?;
            } else if port.encoding.is_some() {
                bail!("only the special stdin input port can declare an encoding");
            }
        }
        for port in self.outputs.values() {
            if port.encoding.is_some() {
                bail!("output ports use the contract output encoding, not per-port encoding");
            }
        }
        for port in self.events.values() {
            if port.delivery != PortDelivery::Events {
                bail!("event namespace ports must use events delivery");
            }
            if port.pointer.is_some() || port.encoding.is_some() {
                bail!("event ports cannot declare stdout JSON pointers or stdin encoding");
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_stdin_port(port: &AppletPort) -> Result<()> {
    match (port.schema.kind, port.encoding) {
        (OutputType::Bytes, Some(OutputEncoding::Raw)) => {}
        (OutputType::Bytes, Some(OutputEncoding::Json)) => {
            bail!("bytes stdin requires raw encoding")
        }
        (OutputType::Text | OutputType::Path, Some(OutputEncoding::Raw | OutputEncoding::Json)) => {
        }
        (
            OutputType::Integer
            | OutputType::UnsignedInteger
            | OutputType::Usize
            | OutputType::Number
            | OutputType::Boolean
            | OutputType::Json
            | OutputType::Record
            | OutputType::List,
            Some(OutputEncoding::Json),
        ) => {}
        (
            OutputType::Bytes
            | OutputType::Text
            | OutputType::Path
            | OutputType::Integer
            | OutputType::UnsignedInteger
            | OutputType::Usize
            | OutputType::Number
            | OutputType::Boolean
            | OutputType::Json
            | OutputType::Record
            | OutputType::List,
            None,
        ) => {
            bail!("stdin input requires an explicit encoding")
        }
        (
            OutputType::Integer
            | OutputType::UnsignedInteger
            | OutputType::Usize
            | OutputType::Number
            | OutputType::Boolean
            | OutputType::Json
            | OutputType::Record
            | OutputType::List,
            Some(OutputEncoding::Raw),
        ) => {
            bail!("structured stdin input requires JSON encoding")
        }
    }
    Ok(())
}

fn valid_port_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric() || ch == '-')
}

/// Runtime limits used by JSON Pointer applets. Keep static pointer selection
/// within the same bounds so checking cannot report a value-shape error for a
/// pointer that the applet rejects before traversal.
pub(crate) const JSON_POINTER_MAX_BYTES: usize = 4096;
pub(crate) const JSON_POINTER_MAX_SEGMENTS: usize = 256;

/// Parse RFC 6901 JSON Pointer syntax, returning decoded path segments.
pub(crate) fn json_pointer_segments(pointer: &str) -> Result<Vec<String>> {
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    let Some(pointer) = pointer.strip_prefix('/') else {
        bail!("JSON pointer must be empty or begin with '/'");
    };
    pointer
        .split('/')
        .map(|segment| {
            let mut decoded = String::with_capacity(segment.len());
            let mut chars = segment.chars();
            while let Some(ch) = chars.next() {
                if ch != '~' {
                    decoded.push(ch);
                    continue;
                }
                match chars.next() {
                    Some('0') => decoded.push('~'),
                    Some('1') => decoded.push('/'),
                    _ => bail!("JSON pointer contains an invalid escape"),
                }
            }
            Ok(decoded)
        })
        .collect()
}

/// Structured failure returned by [`resolve_schema_at_pointer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PointerSchemaError {
    InvalidPointer(String),
    UnknownField {
        segment_index: usize,
        segment: String,
        declared_fields: Vec<String>,
    },
    InvalidListIndex {
        segment_index: usize,
        segment: String,
    },
    ListIndexOutOfRange {
        segment_index: usize,
        segment: String,
    },
    MissingListItems,
    TraverseScalar {
        segment_index: usize,
        segment: String,
        kind: OutputType,
    },
}

impl fmt::Display for PointerSchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPointer(message) => formatter.write_str(message),
            Self::UnknownField { segment, .. } => {
                write!(
                    formatter,
                    "JSON pointer selects undeclared record field {segment:?}"
                )
            }
            Self::InvalidListIndex { .. } => formatter
                .write_str("JSON pointer list segment must be a canonical nonnegative index"),
            Self::ListIndexOutOfRange { .. } => {
                formatter.write_str("JSON pointer list index is out of range")
            }
            Self::MissingListItems => formatter.write_str("list schema is missing items"),
            Self::TraverseScalar { .. } => {
                formatter.write_str("JSON pointer cannot traverse through a scalar value")
            }
        }
    }
}

/// Resolve a schema reached by a JSON Pointer, returning structured segment
/// information on static traversal failure. `Ok(None)` means traversal entered
/// an unconstrained JSON subtree.
pub(crate) fn resolve_schema_at_pointer(
    root: &ValueSchema,
    pointer: &str,
) -> std::result::Result<Option<ValueSchema>, PointerSchemaError> {
    let segments = json_pointer_segments(pointer)
        .map_err(|error| PointerSchemaError::InvalidPointer(format!("{error:#}")))?;
    let mut current = root.clone();
    for (segment_index, segment) in segments.into_iter().enumerate() {
        match current.kind {
            OutputType::Json => return Ok(None),
            OutputType::Record => {
                let Some(next) = current
                    .fields
                    .get(&segment)
                    .or(current.additional_properties.as_deref())
                else {
                    return Err(PointerSchemaError::UnknownField {
                        segment_index,
                        segment,
                        declared_fields: current.fields.keys().cloned().collect(),
                    });
                };
                current = next.clone();
            }
            OutputType::List => {
                if segment == "-"
                    || segment.is_empty()
                    || (segment.len() > 1 && segment.starts_with('0'))
                    || !segment.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(PointerSchemaError::InvalidListIndex {
                        segment_index,
                        segment,
                    });
                }
                if segment.parse::<usize>().is_err() {
                    return Err(PointerSchemaError::ListIndexOutOfRange {
                        segment_index,
                        segment,
                    });
                }
                current = *current.items.ok_or(PointerSchemaError::MissingListItems)?;
            }
            kind => {
                return Err(PointerSchemaError::TraverseScalar {
                    segment_index,
                    segment,
                    kind,
                });
            }
        }
    }
    Ok(Some(current))
}

/// Infer a schema reached by a JSON Pointer. `None` means traversal entered
/// an unconstrained JSON subtree; malformed or impossible static traversal is
/// an error.
pub(crate) fn schema_at_pointer(root: &ValueSchema, pointer: &str) -> Result<Option<ValueSchema>> {
    resolve_schema_at_pointer(root, pointer).map_err(|error| anyhow!("{error}"))
}

impl OutputSchema {
    /// The value schema of this output's JSON root, for static pointer checks.
    pub(crate) fn value_schema(&self) -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: self.kind,
            nullable: false,
            items: self.items.clone(),
            fields: self.fields.clone(),
            required: self.required.clone(),
            enum_values: self.enum_values.clone(),
            single_line: false,
            minimum: None,
            pattern: None,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        for field in self.fields.values() {
            validate_min_items(field)?;
        }
        if let Some(item) = self.items.as_deref() {
            validate_min_items(item)?;
        }
        validate_schema_parts(
            self.kind,
            None,
            None,
            None,
            false,
            false,
            self.items.as_deref(),
            &self.fields,
            &self.required,
            self.enum_values.as_deref(),
            false,
            None,
            false,
            None,
            true,
        )?;
        if self
            .same_as_parameter
            .as_ref()
            .is_some_and(|name| name.is_empty() || name.contains('\0'))
        {
            bail!("same_as_parameter must name a parameter");
        }
        if self.same_as_parameter.is_some()
            && !matches!(self.kind, OutputType::Json | OutputType::List)
        {
            bail!("same_as_parameter applies only to json or list output");
        }
        for (field, parameter) in &self.enum_from_parameter {
            if parameter.is_empty() || parameter.contains('\0') {
                bail!("enum_from_parameter must name a parameter");
            }
            let Some(schema) = self.fields.get(field) else {
                bail!("enum_from_parameter names {field:?}, which is not an output field");
            };
            if schema.kind != OutputType::Text || schema.enum_values.is_some() {
                bail!("enum_from_parameter applies only to plain text output fields");
            }
        }
        match (self.kind, self.encoding) {
            (OutputType::Bytes, OutputEncoding::Raw)
            | (OutputType::Text | OutputType::Path, OutputEncoding::Raw | OutputEncoding::Json)
            | (
                OutputType::Integer
                | OutputType::UnsignedInteger
                | OutputType::Usize
                | OutputType::Number
                | OutputType::Boolean
                | OutputType::Json
                | OutputType::Record
                | OutputType::List,
                OutputEncoding::Json,
            ) => {}
            (OutputType::Bytes, OutputEncoding::Json) => {
                bail!("bytes output requires raw encoding")
            }
            (
                OutputType::Integer
                | OutputType::UnsignedInteger
                | OutputType::Usize
                | OutputType::Number
                | OutputType::Boolean
                | OutputType::Json
                | OutputType::Record
                | OutputType::List,
                OutputEncoding::Raw,
            ) => {
                bail!("integer, boolean, json, record, and list output require json encoding")
            }
        }
        if self.trim_final_lf
            && (self.encoding != OutputEncoding::Raw
                || !matches!(self.kind, OutputType::Text | OutputType::Path))
        {
            bail!("trim_final_lf applies only to raw text or path output");
        }
        Ok(())
    }

    pub fn input_kind(&self) -> Option<InputType> {
        match self.kind {
            OutputType::Bytes => None,
            OutputType::Text | OutputType::Path => Some(InputType::Text),
            OutputType::Integer => Some(InputType::Integer),
            OutputType::UnsignedInteger => Some(InputType::UnsignedInteger),
            OutputType::Usize => Some(InputType::Usize),
            OutputType::Number => Some(InputType::Json),
            OutputType::Boolean => Some(InputType::Boolean),
            OutputType::Json | OutputType::Record => Some(InputType::Json),
            OutputType::List => Some(match self.items.as_deref().map(|item| item.kind) {
                Some(OutputType::Text | OutputType::Path) => InputType::TextList,
                Some(OutputType::Integer) => InputType::IntegerList,
                Some(OutputType::UnsignedInteger) => InputType::UnsignedIntegerList,
                Some(OutputType::Usize) => InputType::UsizeList,
                Some(OutputType::Json) => InputType::JsonList,
                _ => InputType::Json,
            }),
        }
    }

    pub fn decode(&self, bytes: &[u8]) -> Result<AppletOutput> {
        match self.kind {
            OutputType::Bytes => Ok(AppletOutput::Bytes(bytes.to_vec())),
            OutputType::Text | OutputType::Path => match self.encoding {
                OutputEncoding::Raw => {
                    let end = if self.trim_final_lf && bytes.last() == Some(&b'\n') {
                        bytes.len() - 1
                    } else {
                        bytes.len()
                    };
                    let value = std::str::from_utf8(&bytes[..end])
                        .context("decoding applet output as UTF-8")?
                        .to_owned();
                    self.decode_string_value(value)
                }
                OutputEncoding::Json => {
                    let value = parse_json_strict(bytes)
                        .context("decoding applet output as JSON string")?;
                    self.decode_json_value(value)
                }
            },
            OutputType::Integer
            | OutputType::UnsignedInteger
            | OutputType::Usize
            | OutputType::Number
            | OutputType::Boolean
            | OutputType::Json
            | OutputType::Record
            | OutputType::List => {
                let json = parse_json_strict(bytes).context("decoding applet output as JSON")?;
                self.decode_json_value(json)
            }
        }
    }

    /// Decode JSON that an in-process applet already produced as a typed
    /// value. This applies the same output-schema checks as the byte decoder
    /// without serializing and parsing the JSON a second time.
    pub(crate) fn decode_json_value(&self, json: serde_json::Value) -> Result<AppletOutput> {
        if self.encoding != OutputEncoding::Json {
            bail!("predecoded JSON output requires json encoding");
        }
        match self.kind {
            OutputType::Text | OutputType::Path => {
                let value = match json {
                    serde_json::Value::String(value) => value,
                    _ => bail!("expected JSON string output"),
                };
                self.decode_string_value(value)
            }
            OutputType::Integer
            | OutputType::UnsignedInteger
            | OutputType::Usize
            | OutputType::Number
            | OutputType::Boolean
            | OutputType::Json
            | OutputType::Record
            | OutputType::List => {
                validate_json_value(
                    self.kind,
                    None,
                    None,
                    None,
                    false,
                    false,
                    self.items.as_deref(),
                    &self.fields,
                    &self.required,
                    self.enum_values.as_deref(),
                    false,
                    None,
                    false,
                    None,
                    &json,
                )?;
                Ok(AppletOutput::Value(crate::structured::from_json(json)))
            }
            OutputType::Bytes => bail!("bytes output requires raw encoding"),
        }
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(crate) fn decode_json_value_or_bytes(
        &self,
        json: serde_json::Value,
        bytes: &[u8],
    ) -> Result<AppletOutput> {
        if self.encoding == OutputEncoding::Json && predecoded_json_depth_is_safe(&json) {
            self.decode_json_value(json)
        } else {
            self.decode(bytes)
        }
    }

    fn decode_raw_text_value(&self, bytes: &[u8]) -> Result<AppletOutput> {
        let value = std::str::from_utf8(bytes)
            .context("decoding in-process text output as UTF-8")?
            .to_owned();
        self.decode_string_value(value)
    }

    fn decode_string_value(&self, value: String) -> Result<AppletOutput> {
        if self.kind == OutputType::Path {
            if value.is_empty() {
                bail!("path output must be nonempty");
            }
            if value.contains('\0') {
                bail!("path output contains a NUL byte");
            }
        }
        validate_enum_value(self.enum_values.as_deref(), &value)?;
        Ok(AppletOutput::Value(Value::String(value)))
    }

    pub fn json_schema(&self) -> serde_json::Value {
        let mut schema = schema_json(
            self.kind,
            None,
            None,
            None,
            false,
            false,
            self.items.as_deref(),
            &self.fields,
            &self.required,
            self.enum_values.as_deref(),
            false,
            None,
            false,
            None,
            None,
        );
        let object = schema
            .as_object_mut()
            .expect("schema projection is an object");
        object.insert("encoding".into(), serde_json::json!(self.encoding));
        if self.trim_final_lf {
            object.insert("trim_final_lf".into(), serde_json::Value::Bool(true));
        }
        schema
    }
}

// Keep the recursive schema fields explicit here so both output and value
// schemas can share the same validation without constructing temporary trees.
#[allow(clippy::too_many_arguments)]
fn validate_schema_parts(
    kind: OutputType,
    additional_properties: Option<&ValueSchema>,
    min_properties: Option<usize>,
    max_properties: Option<usize>,
    nonempty: bool,
    scalar_only: bool,
    items: Option<&ValueSchema>,
    fields: &BTreeMap<String, ValueSchema>,
    required: &[String],
    enum_values: Option<&[String]>,
    single_line: bool,
    pattern: Option<StringPattern>,
    nullable: bool,
    minimum: Option<&serde_json::Number>,
    top_level: bool,
) -> Result<()> {
    if let Some(minimum) = minimum {
        if !matches!(kind, OutputType::Integer | OutputType::Number) {
            bail!("minimum constraints apply only to numeric schemas");
        }
        if !minimum.as_f64().is_some_and(f64::is_finite) {
            bail!("numeric schema minimum must be finite");
        }
    }
    if kind != OutputType::Record
        && (!fields.is_empty()
            || !required.is_empty()
            || additional_properties.is_some()
            || min_properties.is_some()
            || max_properties.is_some())
    {
        bail!("record constraints only apply to record schemas");
    }
    if min_properties
        .zip(max_properties)
        .is_some_and(|(min, max)| min > max)
    {
        bail!("minProperties cannot exceed maxProperties");
    }
    if additional_properties.is_none()
        && (min_properties.is_some_and(|minimum| minimum > fields.len())
            || max_properties.is_some_and(|maximum| maximum < required.len()))
    {
        bail!("record property-count constraints cannot be satisfied by its fields");
    }
    if nonempty && kind != OutputType::Text {
        bail!("nonempty only applies to text schemas");
    }
    if scalar_only && kind != OutputType::Json {
        bail!("scalar_only applies only to JSON schemas");
    }
    if (kind == OutputType::List) != items.is_some() {
        bail!("list schemas require items, and non-list schemas cannot declare items");
    }
    if nullable && kind == OutputType::Bytes {
        bail!("bytes schemas cannot be nullable; use the JSON output kind for null");
    }
    validate_enum_schema(kind, enum_values)?;
    if single_line && kind != OutputType::Text {
        bail!("single_line constraint applies only to text schemas");
    }
    if single_line
        && enum_values.is_some_and(|values| values.iter().any(|value| value.contains(['\n', '\r'])))
    {
        bail!("single_line text enums cannot contain carriage returns or line feeds");
    }
    if pattern.is_some() && kind != OutputType::Text {
        bail!("string patterns apply only to text schemas");
    }
    if pattern.is_some() && enum_values.is_some() {
        bail!("text schemas cannot combine enum and pattern constraints");
    }
    let mut unique = BTreeSet::new();
    for name in required {
        if !fields.contains_key(name) || !unique.insert(name) {
            bail!("record required fields must be declared once in fields");
        }
    }
    for (name, schema) in fields {
        if name.is_empty() {
            bail!("record field names must be nonempty");
        }
        if schema.kind == OutputType::Bytes {
            bail!("bytes cannot be nested in a JSON record");
        }
        validate_schema_parts(
            schema.kind,
            schema.additional_properties.as_deref(),
            schema.min_properties,
            schema.max_properties,
            schema.nonempty,
            schema.scalar_only,
            schema.items.as_deref(),
            &schema.fields,
            &schema.required,
            schema.enum_values.as_deref(),
            schema.single_line,
            schema.pattern,
            schema.nullable,
            schema.minimum.as_ref(),
            false,
        )?;
    }
    if let Some(schema) = additional_properties {
        if schema.kind == OutputType::Bytes {
            bail!("bytes cannot be nested in a JSON record");
        }
        validate_schema_parts(
            schema.kind,
            schema.additional_properties.as_deref(),
            schema.min_properties,
            schema.max_properties,
            schema.nonempty,
            schema.scalar_only,
            schema.items.as_deref(),
            &schema.fields,
            &schema.required,
            schema.enum_values.as_deref(),
            schema.single_line,
            schema.pattern,
            schema.nullable,
            schema.minimum.as_ref(),
            false,
        )?;
    }
    if let Some(items) = items {
        if items.kind == OutputType::Bytes {
            bail!("bytes cannot be nested in a JSON list");
        }
        validate_schema_parts(
            items.kind,
            items.additional_properties.as_deref(),
            items.min_properties,
            items.max_properties,
            items.nonempty,
            items.scalar_only,
            items.items.as_deref(),
            &items.fields,
            &items.required,
            items.enum_values.as_deref(),
            items.single_line,
            items.pattern,
            items.nullable,
            items.minimum.as_ref(),
            false,
        )?;
    }
    if top_level && kind == OutputType::Bytes && (!fields.is_empty() || !required.is_empty()) {
        bail!("bytes output cannot declare record fields");
    }
    Ok(())
}

// This mirrors `ValueSchema`'s recursive shape and avoids cloning it for
// projection into the public JSON Schema representation.
#[allow(clippy::too_many_arguments)]
fn schema_json(
    kind: OutputType,
    additional_properties: Option<&ValueSchema>,
    min_properties: Option<usize>,
    max_properties: Option<usize>,
    nonempty: bool,
    scalar_only: bool,
    items: Option<&ValueSchema>,
    fields: &BTreeMap<String, ValueSchema>,
    required: &[String],
    enum_values: Option<&[String]>,
    single_line: bool,
    pattern: Option<StringPattern>,
    nullable: bool,
    minimum: Option<&serde_json::Number>,
    min_items: Option<usize>,
) -> serde_json::Value {
    let mut schema = match kind {
        OutputType::Bytes => serde_json::json!({"type":"bytes"}),
        OutputType::Text => {
            let mut schema = serde_json::json!({"type":"string"});
            if nonempty {
                schema["minLength"] = serde_json::json!(1);
                schema["not"] = serde_json::json!({
                    "pattern": NONEMPTY_TEXT_WHITESPACE_PATTERN
                });
            }
            if let Some(values) = enum_values {
                schema["enum"] = serde_json::json!(values);
            }
            if single_line {
                schema["pattern"] = serde_json::json!(if nonempty {
                    "^[^\\u0000\\r\\n]*$"
                } else {
                    "^[^\\r\\n]*$"
                });
            } else if nonempty {
                schema["pattern"] = serde_json::json!("^[^\\u0000]*$");
            }
            if let Some(pattern) = pattern {
                schema["pattern"] = serde_json::json!(pattern.json_schema_pattern());
            }
            schema
        }
        OutputType::Path => serde_json::json!({
            "type":"string", "format":"path", "minLength":1,
            "pattern":"^[^\\u0000]+$"
        }),
        OutputType::Integer => serde_json::json!({
            "type":"integer", "minimum":i64::MIN, "maximum":i64::MAX
        }),
        OutputType::UnsignedInteger => serde_json::json!({
            "type":"integer", "minimum":0, "maximum":u64::MAX
        }),
        OutputType::Usize => serde_json::json!({
            "type":"integer", "minimum":0, "maximum":usize::MAX as u64
        }),
        OutputType::Number => serde_json::json!({"type":"number"}),
        OutputType::Boolean => serde_json::json!({"type":"boolean"}),
        OutputType::Json if scalar_only => serde_json::json!({
            "anyOf":[{"type":"string"},{"type":"number"},{"type":"boolean"}]
        }),
        OutputType::Json => serde_json::json!({}),
        OutputType::Record => {
            let properties = fields
                .iter()
                .map(|(name, schema)| {
                    (
                        name.clone(),
                        schema_json(
                            schema.kind,
                            schema.additional_properties.as_deref(),
                            schema.min_properties,
                            schema.max_properties,
                            schema.nonempty,
                            schema.scalar_only,
                            schema.items.as_deref(),
                            &schema.fields,
                            &schema.required,
                            schema.enum_values.as_deref(),
                            schema.single_line,
                            schema.pattern,
                            schema.nullable,
                            schema.minimum.as_ref(),
                            schema.min_items,
                        ),
                    )
                })
                .collect::<serde_json::Map<_, _>>();
            let additional =
                additional_properties.map_or(serde_json::Value::Bool(false), |schema| {
                    schema_json(
                        schema.kind,
                        schema.additional_properties.as_deref(),
                        schema.min_properties,
                        schema.max_properties,
                        schema.nonempty,
                        schema.scalar_only,
                        schema.items.as_deref(),
                        &schema.fields,
                        &schema.required,
                        schema.enum_values.as_deref(),
                        schema.single_line,
                        schema.pattern,
                        schema.nullable,
                        schema.minimum.as_ref(),
                        schema.min_items,
                    )
                });
            let mut object = serde_json::json!({
                "type":"object", "properties":properties,
                "required":required, "additionalProperties":additional
            });
            if let Some(minimum) = min_properties {
                object["minProperties"] = serde_json::json!(minimum);
            }
            if let Some(maximum) = max_properties {
                object["maxProperties"] = serde_json::json!(maximum);
            }
            object
        }
        OutputType::List => {
            let item = items.expect("list schema validated");
            let list = serde_json::json!({
                "type":"array",
                "items":schema_json(
                    item.kind,
                    item.additional_properties.as_deref(),
                    item.min_properties,
                    item.max_properties,
                    item.nonempty,
                    item.scalar_only,
                    item.items.as_deref(),
                    &item.fields,
                    &item.required,
                    item.enum_values.as_deref(),
                    item.single_line,
                    item.pattern,
                    item.nullable,
                    item.minimum.as_ref(),
                    item.min_items,
                )
            });
            list
        }
    };
    if let Some(minimum) = minimum {
        schema["minimum"] = serde_json::Value::Number(minimum.clone());
    }
    if let Some(minimum) = min_items {
        schema["minItems"] = serde_json::json!(minimum);
    }
    if nullable && kind != OutputType::Json {
        if enum_values.is_some() || pattern.is_some() {
            return serde_json::json!({"anyOf":[schema,{"type":"null"}]});
        }
        let object = schema
            .as_object_mut()
            .expect("schema projection is an object");
        object.insert("nullable".into(), serde_json::Value::Bool(true));
        if let Some(kind_schema) = object.get_mut("type") {
            match kind_schema {
                serde_json::Value::String(kind) => {
                    *kind_schema = serde_json::json!([kind, "null"]);
                }
                serde_json::Value::Array(kinds) => kinds.push(serde_json::json!("null")),
                _ => {}
            }
        }
    }
    schema
}

// This mirrors `ValueSchema`'s recursive shape and validates borrowed JSON.
#[allow(clippy::too_many_arguments)]
fn validate_json_value(
    kind: OutputType,
    additional_properties: Option<&ValueSchema>,
    min_properties: Option<usize>,
    max_properties: Option<usize>,
    nonempty: bool,
    scalar_only: bool,
    items: Option<&ValueSchema>,
    fields: &BTreeMap<String, ValueSchema>,
    required: &[String],
    enum_values: Option<&[String]>,
    single_line: bool,
    pattern: Option<StringPattern>,
    nullable: bool,
    minimum: Option<&serde_json::Number>,
    value: &serde_json::Value,
) -> Result<()> {
    if nullable && value.is_null() {
        return Ok(());
    }
    match kind {
        OutputType::Bytes | OutputType::Text | OutputType::Path => {
            if !value.is_string() {
                bail!("expected JSON string, got {}", json_kind(value));
            }
            if kind == OutputType::Path {
                let path = value.as_str().expect("string checked above");
                if path.is_empty() {
                    bail!("path output must be nonempty");
                }
                if path.contains('\0') {
                    bail!("path output contains a NUL byte");
                }
            }
            if kind == OutputType::Text {
                let text = value.as_str().expect("string checked above");
                validate_enum_value(enum_values, text)?;
                if single_line && (text.contains('\n') || text.contains('\r')) {
                    bail!("text value must not contain a carriage return or line feed");
                }
                if nonempty && (text.trim().is_empty() || text.contains('\0')) {
                    bail!("text value must be nonempty");
                }
                validate_string_pattern(pattern, text)?;
            }
        }
        OutputType::Integer => {
            let number = value.as_number().ok_or_else(|| {
                anyhow!(
                    "expected JSON signed 64-bit integer, got {}",
                    json_kind(value)
                )
            })?;
            if number.as_i64().is_none() {
                bail!(
                    "expected JSON signed 64-bit integer, got {}",
                    json_kind(value)
                );
            }
            validate_numeric_minimum(minimum, NumericValue::Number(number))?;
        }
        OutputType::UnsignedInteger => {
            let number = value.as_number().ok_or_else(|| {
                anyhow!(
                    "expected JSON nonnegative 64-bit integer, got {}",
                    json_kind(value)
                )
            })?;
            if number.as_u64().is_none() {
                bail!(
                    "expected JSON nonnegative 64-bit integer, got {}",
                    json_kind(value)
                );
            }
            validate_numeric_minimum(minimum, NumericValue::Number(number))?;
        }
        OutputType::Usize => {
            let number = value.as_number().ok_or_else(|| {
                anyhow!(
                    "expected JSON nonnegative platform-sized integer, got {}",
                    json_kind(value)
                )
            })?;
            if number
                .as_u64()
                .is_none_or(|value| value > usize::MAX as u64)
            {
                bail!(
                    "expected JSON nonnegative platform-sized integer, got {}",
                    json_kind(value)
                );
            }
            validate_numeric_minimum(minimum, NumericValue::Number(number))?;
        }
        OutputType::Number => {
            let number = value
                .as_number()
                .ok_or_else(|| anyhow!("expected JSON number, got {}", json_kind(value)))?;
            validate_numeric_minimum(minimum, NumericValue::Number(number))?;
        }
        OutputType::Boolean => {
            if !value.is_boolean() {
                bail!("expected JSON boolean, got {}", json_kind(value));
            }
        }
        OutputType::Json => {
            if scalar_only && !(value.is_string() || value.is_number() || value.is_boolean()) {
                bail!("expected JSON text, number, or boolean scalar");
            }
        }
        OutputType::Record => {
            let object = value
                .as_object()
                .ok_or_else(|| anyhow!("expected JSON object, got {}", json_kind(value)))?;
            validate_property_count(object.len(), min_properties, max_properties)?;
            for name in required {
                if !object.contains_key(name) {
                    bail!("record output is missing required field {name:?}");
                }
            }
            for name in object.keys() {
                if !fields.contains_key(name) && additional_properties.is_none() {
                    bail!("record output contains undeclared field {name:?}");
                }
            }
            for (name, value) in object {
                if let Some(schema) = fields.get(name).or(additional_properties) {
                    validate_json_value(
                        schema.kind,
                        schema.additional_properties.as_deref(),
                        schema.min_properties,
                        schema.max_properties,
                        schema.nonempty,
                        schema.scalar_only,
                        schema.items.as_deref(),
                        &schema.fields,
                        &schema.required,
                        schema.enum_values.as_deref(),
                        schema.single_line,
                        schema.pattern,
                        schema.nullable,
                        schema.minimum.as_ref(),
                        value,
                    )
                    .with_context(|| format!("validating record field {name:?}"))?;
                }
            }
        }
        OutputType::List => {
            let values = value
                .as_array()
                .ok_or_else(|| anyhow!("expected JSON array, got {}", json_kind(value)))?;
            let item_schema = items.expect("list schema validated");
            for (index, value) in values.iter().enumerate() {
                validate_json_value(
                    item_schema.kind,
                    item_schema.additional_properties.as_deref(),
                    item_schema.min_properties,
                    item_schema.max_properties,
                    item_schema.nonempty,
                    item_schema.scalar_only,
                    item_schema.items.as_deref(),
                    &item_schema.fields,
                    &item_schema.required,
                    item_schema.enum_values.as_deref(),
                    item_schema.single_line,
                    item_schema.pattern,
                    item_schema.nullable,
                    item_schema.minimum.as_ref(),
                    value,
                )
                .with_context(|| format!("validating list item {index}"))?;
            }
        }
    }
    Ok(())
}

fn json_kind(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Parse JSON while rejecting duplicate object keys. A normal `Value` parse
/// silently keeps the last duplicate key, which could change a validated
/// record after an applet's bytes cross the contract boundary.
pub fn parse_json_strict(bytes: &[u8]) -> Result<serde_json::Value> {
    #[cfg(all(test, unix))]
    STRICT_JSON_PARSE_CALLS.with(|calls| calls.set(calls.get() + 1));
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = StrictJsonValue::deserialize(&mut deserializer).context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    Ok(value.into_json())
}

#[cfg(all(test, unix))]
thread_local! {
    static STRICT_JSON_PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, unix))]
pub(crate) fn reset_strict_json_parse_calls() {
    STRICT_JSON_PARSE_CALLS.with(|calls| calls.set(0));
}

#[cfg(all(test, unix))]
pub(crate) fn strict_json_parse_calls() -> usize {
    STRICT_JSON_PARSE_CALLS.with(std::cell::Cell::get)
}

enum StrictJsonValue {
    Null,
    Boolean(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Self>),
    Object(BTreeMap<String, Self>),
}

impl StrictJsonValue {
    fn into_json(self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Boolean(value) => serde_json::Value::Bool(value),
            Self::Number(value) => serde_json::Value::Number(value),
            Self::String(value) => serde_json::Value::String(value),
            Self::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(Self::into_json).collect())
            }
            Self::Object(values) => serde_json::Value::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, value.into_json()))
                    .collect(),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictVisitor;
        impl<'de> serde::de::Visitor<'de> for StrictVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON value with unique object keys")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::Null)
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::Null)
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::Boolean(value))
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(StrictJsonValue::Number)
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue::String(value))
            }

            fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(StrictJsonValue::Array(values))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, StrictJsonValue>()? {
                    if values.insert(key.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate JSON object key {key:?}"
                        )));
                    }
                }
                Ok(StrictJsonValue::Object(values))
            }
        }
        deserializer.deserialize_any(StrictVisitor)
    }
}

/// Classification for one exit status. Only `Success` is implicitly accepted
/// by runtimes; the other kinds remain explicit control-flow outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Success,
    Absence,
    Failure,
    Retryable,
}

/// Host-visible certainty about whether an applet's declared effect occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectCertainty {
    NotStarted,
    KnownResponse,
    Uncertain,
}

impl EffectCertainty {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::KnownResponse => "known_response",
            Self::Uncertain => "uncertain",
        }
    }
}

impl OutcomeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Absence => "absence",
            Self::Failure => "failure",
            Self::Retryable => "retryable",
        }
    }
}

/// A declared mapping from a native status code to a named outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeSpec {
    pub status: i32,
    pub name: String,
    pub kind: OutcomeKind,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub effect_certainty: Option<EffectCertainty>,
}

impl OutcomeSpec {
    pub fn resolved_effect_certainty(&self) -> EffectCertainty {
        self.effect_certainty.unwrap_or(match self.kind {
            OutcomeKind::Success | OutcomeKind::Absence => EffectCertainty::KnownResponse,
            OutcomeKind::Failure | OutcomeKind::Retryable => EffectCertainty::Uncertain,
        })
    }
}

/// Resolved status classification returned to runtimes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub status: i32,
    pub name: String,
    pub kind: OutcomeKind,
    pub effect_certainty: EffectCertainty,
}

/// Output preserved as raw bytes or decoded only at an explicit typed boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum AppletOutput {
    Bytes(Vec<u8>),
    Value(Value),
}

/// Whether a declared effect can be undone, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReversibilityKind {
    /// The runtime undoes the effect by running the `compensate` applet.
    Reversible,
    /// The platform reverts the effect unless it is confirmed within `confirm_within_ms`.
    Confirmable,
    /// Nothing can undo the effect once it has happened.
    Irreversible,
}

/// Upper bound for a confirm deadline: seven days.
const MAX_CONFIRM_WITHIN_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Reversibility declaration for one effect the contract declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectReversibility {
    pub kind: ReversibilityKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compensate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_within_ms: Option<u64>,
}

impl EffectReversibility {
    fn validate(&self, effect: &str) -> Result<()> {
        match self.kind {
            ReversibilityKind::Reversible => {
                let Some(compensate) = self.compensate.as_deref() else {
                    bail!("reversible effect {effect:?} requires a compensate applet");
                };
                if !valid_capability_id(compensate) {
                    bail!("compensate for effect {effect:?} must be a namespaced applet name");
                }
                if self.confirm_within_ms.is_some() {
                    bail!("reversible effect {effect:?} cannot declare confirm_within_ms");
                }
            }
            ReversibilityKind::Confirmable => {
                match self.confirm_within_ms {
                    None => bail!("confirmable effect {effect:?} requires confirm_within_ms"),
                    Some(0) => bail!("confirm_within_ms for effect {effect:?} must be positive"),
                    Some(ms) if ms > MAX_CONFIRM_WITHIN_MS => bail!(
                        "confirm_within_ms for effect {effect:?} must be at most {MAX_CONFIRM_WITHIN_MS}"
                    ),
                    Some(_) => {}
                }
                if self.compensate.is_some() {
                    bail!("confirmable effect {effect:?} cannot declare compensate");
                }
            }
            ReversibilityKind::Irreversible => {
                if self.compensate.is_some() {
                    bail!("irreversible effect {effect:?} cannot declare compensate");
                }
                if self.confirm_within_ms.is_some() {
                    bail!("irreversible effect {effect:?} cannot declare confirm_within_ms");
                }
            }
        }
        Ok(())
    }
}

/// Reversibility of one effect as callers see it. `Undeclared` is the state
/// for an effect with no entry in the contract's `reversibility` map; it is
/// never treated as reversible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectReversibilityStatus<'a> {
    Reversible { compensate: &'a str },
    Confirmable { confirm_within_ms: u64 },
    Irreversible,
    Undeclared,
}

/// Effects the contract declares that no runtime step can undo, in declared order.
pub fn irreversible_effects(contract: &AppletContract) -> Vec<&str> {
    contract
        .effects
        .iter()
        .map(String::as_str)
        .filter(|effect| {
            contract.effect_reversibility(effect) == EffectReversibilityStatus::Irreversible
        })
        .collect()
}

/// Effects the contract declares reversible with a compensating applet, in declared order.
pub fn reversible_effects(contract: &AppletContract) -> Vec<&str> {
    contract
        .effects
        .iter()
        .map(String::as_str)
        .filter(|effect| {
            matches!(
                contract.effect_reversibility(effect),
                EffectReversibilityStatus::Reversible { .. }
            )
        })
        .collect()
}

/// Effects the contract declares confirmable with a timed platform auto-revert, in declared order.
pub fn confirmable_effects(contract: &AppletContract) -> Vec<&str> {
    contract
        .effects
        .iter()
        .map(String::as_str)
        .filter(|effect| {
            matches!(
                contract.effect_reversibility(effect),
                EffectReversibilityStatus::Confirmable { .. }
            )
        })
        .collect()
}

/// One step that has already been applied, with the effect names it performed.
#[derive(Debug, Clone, Copy)]
pub struct AppliedStep<'a> {
    pub applet: &'a str,
    pub contract: &'a AppletContract,
    pub performed_effects: &'a [String],
}

/// A compensation the caller should run to undo one performed effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedCompensation {
    /// Index of the applied step in the list the plan was built from.
    pub step_index: usize,
    pub applet: String,
    pub effect: String,
    /// Applet to call to undo the effect.
    pub compensate: String,
}

/// A confirmable effect that the platform reverts unless confirmed in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedPlatformRevert {
    pub step_index: usize,
    pub applet: String,
    pub effect: String,
    pub confirm_within_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackBlockReason {
    Irreversible,
    Undeclared,
}

/// The step at which rollback must stop, because its effect cannot be undone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackBlock {
    pub step_index: usize,
    pub applet: String,
    pub effect: String,
    pub reason: RollbackBlockReason,
}

/// Rollback plan for a list of applied steps. `compensations` and
/// `platform_reverts` run in reverse order; `blocked` is set when rollback
/// cannot pass an irreversible or undeclared step.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompensationPlan {
    pub compensations: Vec<PlannedCompensation>,
    pub platform_reverts: Vec<PlannedPlatformRevert>,
    pub blocked: Option<RollbackBlock>,
}

/// Build the rollback plan for `steps`, given in the order they were applied.
///
/// The walk starts at the last applied step. A step with no performed effects
/// contributes nothing. A step with an irreversible or undeclared performed
/// effect ends the walk: that step and every step before it are left alone,
/// and the block is reported. Within a step, effects are compensated in
/// reverse performed order.
pub fn compensation_plan(steps: &[AppliedStep<'_>]) -> CompensationPlan {
    let mut plan = CompensationPlan::default();
    for (step_index, step) in steps.iter().enumerate().rev() {
        let blocking = step.performed_effects.iter().find_map(|effect| {
            match step.contract.effect_reversibility(effect) {
                EffectReversibilityStatus::Irreversible => {
                    Some((effect, RollbackBlockReason::Irreversible))
                }
                EffectReversibilityStatus::Undeclared => {
                    Some((effect, RollbackBlockReason::Undeclared))
                }
                EffectReversibilityStatus::Reversible { .. }
                | EffectReversibilityStatus::Confirmable { .. } => None,
            }
        });
        if let Some((effect, reason)) = blocking {
            plan.blocked = Some(RollbackBlock {
                step_index,
                applet: step.applet.to_owned(),
                effect: effect.clone(),
                reason,
            });
            return plan;
        }
        for effect in step.performed_effects.iter().rev() {
            match step.contract.effect_reversibility(effect) {
                EffectReversibilityStatus::Reversible { compensate } => {
                    plan.compensations.push(PlannedCompensation {
                        step_index,
                        applet: step.applet.to_owned(),
                        effect: effect.clone(),
                        compensate: compensate.to_owned(),
                    });
                }
                EffectReversibilityStatus::Confirmable { confirm_within_ms } => {
                    plan.platform_reverts.push(PlannedPlatformRevert {
                        step_index,
                        applet: step.applet.to_owned(),
                        effect: effect.clone(),
                        confirm_within_ms,
                    });
                }
                // Already excluded by the blocking check above.
                EffectReversibilityStatus::Irreversible | EffectReversibilityStatus::Undeclared => {
                }
            }
        }
    }
    plan
}

/// Schema version for durable [`CompensationJournal`] files.
pub const COMPENSATION_JOURNAL_VERSION: u32 = 1;

/// Policy-header / `--allow` category name that gates irreversible effects.
pub const IRREVERSIBLE_POLICY_CATEGORY: &str = "irreversible";

/// Owned, JSON-serializable classification of one recorded effect in a
/// [`CompensationJournal`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompensationEntryKind {
    Reversible { compensate: String },
    Confirmable { confirm_within_ms: u64 },
    Irreversible,
    Undeclared,
}

impl CompensationEntryKind {
    fn validate(&self, effect: &str) -> Result<()> {
        match self {
            Self::Reversible { compensate } => {
                if !valid_capability_id(compensate) {
                    bail!("compensate for effect {effect:?} must be a namespaced applet name");
                }
            }
            Self::Confirmable { confirm_within_ms } => {
                if *confirm_within_ms == 0 || *confirm_within_ms > MAX_CONFIRM_WITHIN_MS {
                    bail!(
                        "confirm_within_ms for effect {effect:?} must be between 1 and {MAX_CONFIRM_WITHIN_MS}"
                    );
                }
            }
            Self::Irreversible | Self::Undeclared => {}
        }
        Ok(())
    }
}

/// Durable lifecycle state for one [`CompensationEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CompensationState {
    /// Forward effect completed; no compensation has been attempted yet.
    Applied,
    /// Compensation intent has been persisted durably before invoking the
    /// compensating operation. A crash leaves the entry here for resume.
    Compensating,
    /// Compensation succeeded and must never be re-run on resume.
    Compensated,
    /// Confirmable effect was left unconfirmed so the platform can revert it.
    PlatformRevertPending,
    /// Confirmable effect passed verification and was confirmed before deadline.
    Confirmed,
    /// Confirmable effect reverted (either explicitly or after deadline expiry).
    Reverted,
    /// Compensation failed with a typed error outcome.
    CompensationFailed { message: String, attempts: u32 },
    /// Target state diverged from the recorded post-effect state; journal is
    /// retained rather than overwriting a third state.
    Conflict { message: String },
}

impl CompensationState {
    /// Whether this entry has reached a terminal state and needs no further action.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Compensated | Self::Confirmed | Self::Reverted)
    }

    /// Whether this entry requires rollback recovery or manual conflict resolution,
    /// blocking forward resume.
    pub fn needs_attention(&self) -> bool {
        matches!(
            self,
            Self::Compensating | Self::CompensationFailed { .. } | Self::Conflict { .. }
        )
    }
}

/// One applied effect recorded in a durable [`CompensationJournal`].
///
/// Ordinary run records must not store secret pre-images here; `post_state_digest`
/// holds only an opaque digest (e.g. SHA-256) used to detect external drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompensationEntry {
    pub step_index: usize,
    pub applet: String,
    pub effect: String,
    pub reversibility: CompensationEntryKind,
    pub state: CompensationState,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_state_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_at_ms: Option<u64>,
}

impl CompensationEntry {
    pub fn reversible(
        step_index: usize,
        applet: impl Into<String>,
        effect: impl Into<String>,
        compensate: impl Into<String>,
    ) -> Self {
        Self {
            step_index,
            applet: applet.into(),
            effect: effect.into(),
            reversibility: CompensationEntryKind::Reversible {
                compensate: compensate.into(),
            },
            state: CompensationState::Applied,
            attempts: 0,
            post_state_digest: None,
            last_error: None,
            confirmed_at_ms: None,
            reverted_at_ms: None,
        }
    }

    pub fn confirmable(
        step_index: usize,
        applet: impl Into<String>,
        effect: impl Into<String>,
        confirm_within_ms: u64,
    ) -> Self {
        Self {
            step_index,
            applet: applet.into(),
            effect: effect.into(),
            reversibility: CompensationEntryKind::Confirmable { confirm_within_ms },
            state: CompensationState::Applied,
            attempts: 0,
            post_state_digest: None,
            last_error: None,
            confirmed_at_ms: None,
            reverted_at_ms: None,
        }
    }

    pub fn irreversible(
        step_index: usize,
        applet: impl Into<String>,
        effect: impl Into<String>,
    ) -> Self {
        Self {
            step_index,
            applet: applet.into(),
            effect: effect.into(),
            reversibility: CompensationEntryKind::Irreversible,
            state: CompensationState::Applied,
            attempts: 0,
            post_state_digest: None,
            last_error: None,
            confirmed_at_ms: None,
            reverted_at_ms: None,
        }
    }

    pub fn undeclared(
        step_index: usize,
        applet: impl Into<String>,
        effect: impl Into<String>,
    ) -> Self {
        Self {
            step_index,
            applet: applet.into(),
            effect: effect.into(),
            reversibility: CompensationEntryKind::Undeclared,
            state: CompensationState::Applied,
            attempts: 0,
            post_state_digest: None,
            last_error: None,
            confirmed_at_ms: None,
            reverted_at_ms: None,
        }
    }

    pub fn with_post_state_digest(mut self, digest: impl Into<String>) -> Self {
        self.post_state_digest = Some(digest.into());
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.applet.trim().is_empty() {
            bail!("compensation entry applet must be nonempty");
        }
        if self.effect.trim().is_empty() {
            bail!("compensation entry effect must be nonempty");
        }
        self.reversibility.validate(&self.effect)?;
        if let Some(digest) = &self.post_state_digest {
            if digest.trim().is_empty() {
                bail!(
                    "compensation entry post_state_digest for {:?} must be nonempty",
                    self.effect
                );
            }
        }
        Ok(())
    }
}

/// Overall phase of a durable [`CompensationJournal`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompensationPhase {
    #[default]
    Recording,
    RollingBack,
    Compensated,
    CompletedWithFailures,
    Blocked,
    Confirmed,
}

/// Result returned by a caller-supplied compensating callback for one entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CompensationStepResult {
    /// Compensation succeeded and restored the prior state.
    Compensated,
    /// Compensation failed; reported as a typed failure outcome.
    Failed { message: String },
    /// Current state no longer matches the recorded post-effect state.
    Conflict { message: String },
    /// Stop rollback immediately while leaving the entry durably marked
    /// `compensating` so a subsequent resume continues from this point.
    Interrupted { message: String },
}

/// Typed failure or conflict record emitted when a compensation does not complete cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompensationFailure {
    pub step_index: usize,
    pub applet: String,
    pub effect: String,
    pub compensate: String,
    pub attempts: u32,
    pub message: String,
}

/// Overall outcome of running [`CompensationJournal::compensate_all`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompensationRunOutcome {
    Completed,
    AlreadyComplete,
    CompletedWithFailures,
    Conflict,
    Blocked,
    Interrupted,
}

/// Structured audit report produced by [`CompensationJournal::compensate_all`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompensationRunReport {
    pub outcome: CompensationRunOutcome,
    pub compensated: Vec<PlannedCompensation>,
    pub skipped_already_compensated: usize,
    pub platform_reverts: Vec<PlannedPlatformRevert>,
    pub failed: Vec<CompensationFailure>,
    pub conflicts: Vec<CompensationFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<RollbackBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_at: Option<PlannedCompensation>,
}

/// Durable, checkpoint-aware recovery journal for effect compensation.
///
/// Entries are recorded in forward execution order. On verification failure,
/// [`Self::compensate_all`] walks entries in reverse order, durably persists
/// `Compensating` intent before calling each compensation operation, never
/// repeats already-`Compensated` entries on resume, and stops when an
/// irreversible or undeclared effect is encountered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompensationJournal {
    pub schema_version: u32,
    pub run_id: String,
    pub phase: CompensationPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<RollbackBlock>,
    pub entries: Vec<CompensationEntry>,
}

static COMPENSATION_TEMP_COUNTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

impl CompensationJournal {
    pub fn new(run_id: impl Into<String>) -> Result<Self> {
        let run_id = run_id.into();
        if run_id.trim().is_empty() {
            bail!("compensation journal run_id must be nonempty");
        }
        Ok(Self {
            schema_version: COMPENSATION_JOURNAL_VERSION,
            run_id,
            phase: CompensationPhase::Recording,
            failure_reason: None,
            blocked: None,
            entries: Vec::new(),
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != COMPENSATION_JOURNAL_VERSION {
            bail!(
                "unsupported compensation journal schema_version {}; expected {COMPENSATION_JOURNAL_VERSION}",
                self.schema_version
            );
        }
        if self.run_id.trim().is_empty() {
            bail!("compensation journal run_id must be nonempty");
        }
        let mut seen = BTreeSet::new();
        for entry in &self.entries {
            entry.validate()?;
            if !seen.insert((entry.step_index, entry.effect.as_str())) {
                bail!(
                    "duplicate compensation journal entry for step {} effect {:?}",
                    entry.step_index,
                    entry.effect
                );
            }
        }
        Ok(())
    }

    /// Record one applied effect in forward execution order.
    pub fn record_applied(&mut self, entry: CompensationEntry) -> Result<()> {
        entry.validate()?;
        if self.blocks_forward_resume() {
            bail!("cannot record new forward effect while compensation rollback is pending");
        }
        if self.phase != CompensationPhase::Recording {
            bail!(
                "cannot record new forward effect while journal phase is {:?}",
                self.phase
            );
        }
        if self.entries.iter().any(|existing| {
            existing.step_index == entry.step_index && existing.effect == entry.effect
        }) {
            bail!(
                "duplicate compensation journal entry for step {} effect {:?}",
                entry.step_index,
                entry.effect
            );
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Record all performed effects of one applied step using its contract's
    /// declared reversibility.
    pub fn record_step(
        &mut self,
        step_index: usize,
        applet: &str,
        contract: &AppletContract,
        performed_effects: &[String],
    ) -> Result<()> {
        for effect in performed_effects {
            let entry = match contract.effect_reversibility(effect) {
                EffectReversibilityStatus::Reversible { compensate } => {
                    CompensationEntry::reversible(step_index, applet, effect, compensate)
                }
                EffectReversibilityStatus::Confirmable { confirm_within_ms } => {
                    CompensationEntry::confirmable(step_index, applet, effect, confirm_within_ms)
                }
                EffectReversibilityStatus::Irreversible => {
                    CompensationEntry::irreversible(step_index, applet, effect)
                }
                EffectReversibilityStatus::Undeclared => {
                    CompensationEntry::undeclared(step_index, applet, effect)
                }
            };
            self.record_applied(entry)?;
        }
        Ok(())
    }

    /// Whether rollback state prevents forward resume from proceeding.
    pub fn blocks_forward_resume(&self) -> bool {
        matches!(
            self.phase,
            CompensationPhase::RollingBack
                | CompensationPhase::CompletedWithFailures
                | CompensationPhase::Blocked
        ) || self
            .entries
            .iter()
            .any(|entry| entry.state.needs_attention())
    }

    /// Entries still pending compensation in reverse execution order, stopping
    /// before any irreversible or undeclared effect.
    pub fn pending_compensations(&self) -> Vec<&CompensationEntry> {
        let mut pending = Vec::new();
        for entry in self.entries.iter().rev() {
            if entry.state.is_terminal() {
                continue;
            }
            match entry.reversibility {
                CompensationEntryKind::Irreversible | CompensationEntryKind::Undeclared => break,
                CompensationEntryKind::Reversible { .. } => pending.push(entry),
                CompensationEntryKind::Confirmable { .. } => {}
            }
        }
        pending
    }

    /// Mark the journal confirmed once verification succeeds and no rollback is pending.
    pub fn mark_journal_confirmed(&mut self) -> Result<()> {
        if self.blocks_forward_resume() {
            bail!("cannot confirm journal while rollback is pending");
        }
        if self.phase != CompensationPhase::Recording {
            bail!("cannot confirm journal in phase {:?}", self.phase);
        }
        if self
            .entries
            .iter()
            .any(|entry| matches!(entry.state, CompensationState::PlatformRevertPending))
        {
            bail!("cannot confirm journal while a platform revert is pending");
        }
        self.phase = CompensationPhase::Confirmed;
        Ok(())
    }

    /// Record that a confirmable effect was confirmed before its deadline.
    pub fn mark_confirmable_confirmed(
        &mut self,
        step_index: usize,
        effect: &str,
        confirmed_at_ms: u64,
    ) -> Result<()> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.step_index == step_index && entry.effect == effect)
            .ok_or_else(|| {
                anyhow!("no compensation journal entry for step {step_index} effect {effect:?}")
            })?;
        if !matches!(
            entry.reversibility,
            CompensationEntryKind::Confirmable { .. }
        ) {
            bail!("effect {effect:?} at step {step_index} is not confirmable");
        }
        if matches!(
            entry.state,
            CompensationState::Reverted | CompensationState::PlatformRevertPending
        ) {
            bail!("cannot confirm effect {effect:?} at step {step_index}: revert already started");
        }
        entry.state = CompensationState::Confirmed;
        entry.confirmed_at_ms = Some(confirmed_at_ms);
        Ok(())
    }

    /// Record that a confirmable effect was reverted by the platform.
    pub fn mark_confirmable_reverted(
        &mut self,
        step_index: usize,
        effect: &str,
        reverted_at_ms: u64,
    ) -> Result<()> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.step_index == step_index && entry.effect == effect)
            .ok_or_else(|| {
                anyhow!("no compensation journal entry for step {step_index} effect {effect:?}")
            })?;
        if !matches!(
            entry.reversibility,
            CompensationEntryKind::Confirmable { .. }
        ) {
            bail!("effect {effect:?} at step {step_index} is not confirmable");
        }
        if matches!(entry.state, CompensationState::Confirmed) {
            bail!("cannot mark confirmed effect {effect:?} at step {step_index} as reverted");
        }
        entry.state = CompensationState::Reverted;
        entry.reverted_at_ms = Some(reverted_at_ms);
        Ok(())
    }

    /// Execute (or resume) reverse-order compensation for all recorded entries.
    ///
    /// When `persist_path` is provided, the journal is atomically persisted with
    /// private permissions (`0o600` on Unix) before each compensating callback
    /// starts and immediately after every state transition. On resume after a
    /// crash, entries already marked [`CompensationState::Compensated`] are
    /// skipped so completed compensations never repeat, while an entry left in
    /// [`CompensationState::Compensating`] is retried.
    pub fn compensate_all<F>(
        &mut self,
        persist_path: Option<&std::path::Path>,
        reason: Option<&str>,
        mut run_compensation: F,
    ) -> Result<CompensationRunReport>
    where
        F: FnMut(&CompensationEntry) -> CompensationStepResult,
    {
        if self.phase == CompensationPhase::Confirmed {
            bail!("cannot compensate a journal that has already been confirmed");
        }
        if let Some(reason) = reason {
            if self.failure_reason.is_none() {
                self.failure_reason = Some(reason.to_owned());
            }
        }

        let mut report = CompensationRunReport {
            outcome: CompensationRunOutcome::AlreadyComplete,
            compensated: Vec::new(),
            skipped_already_compensated: 0,
            platform_reverts: Vec::new(),
            failed: Vec::new(),
            conflicts: Vec::new(),
            blocked: None,
            interrupted_at: None,
        };

        if self.phase == CompensationPhase::Compensated
            && self.entries.iter().all(|entry| {
                matches!(
                    entry.state,
                    CompensationState::Compensated
                        | CompensationState::PlatformRevertPending
                        | CompensationState::Confirmed
                        | CompensationState::Reverted
                )
            })
        {
            for entry in self.entries.iter().rev() {
                match (&entry.reversibility, &entry.state) {
                    (_, CompensationState::Compensated) => {
                        report.skipped_already_compensated += 1;
                    }
                    (
                        CompensationEntryKind::Confirmable { confirm_within_ms },
                        CompensationState::PlatformRevertPending,
                    ) => {
                        report.platform_reverts.push(PlannedPlatformRevert {
                            step_index: entry.step_index,
                            applet: entry.applet.clone(),
                            effect: entry.effect.clone(),
                            confirm_within_ms: *confirm_within_ms,
                        });
                    }
                    _ => {}
                }
            }
            return Ok(report);
        }

        self.phase = CompensationPhase::RollingBack;
        self.blocked = None;
        if let Some(path) = persist_path {
            self.save_atomic(path)?;
        }

        let mut had_work = false;
        for idx in (0..self.entries.len()).rev() {
            match self.entries[idx].state.clone() {
                CompensationState::Compensated => {
                    report.skipped_already_compensated += 1;
                    continue;
                }
                CompensationState::Confirmed | CompensationState::Reverted => {
                    continue;
                }
                CompensationState::PlatformRevertPending => {
                    if let CompensationEntryKind::Confirmable { confirm_within_ms } =
                        self.entries[idx].reversibility
                    {
                        report.platform_reverts.push(PlannedPlatformRevert {
                            step_index: self.entries[idx].step_index,
                            applet: self.entries[idx].applet.clone(),
                            effect: self.entries[idx].effect.clone(),
                            confirm_within_ms,
                        });
                    }
                    continue;
                }
                CompensationState::Conflict { message } => {
                    if let CompensationEntryKind::Reversible { compensate } =
                        &self.entries[idx].reversibility
                    {
                        report.conflicts.push(CompensationFailure {
                            step_index: self.entries[idx].step_index,
                            applet: self.entries[idx].applet.clone(),
                            effect: self.entries[idx].effect.clone(),
                            compensate: compensate.clone(),
                            attempts: self.entries[idx].attempts,
                            message,
                        });
                    }
                    continue;
                }
                CompensationState::Applied
                | CompensationState::Compensating
                | CompensationState::CompensationFailed { .. } => {}
            }

            let reversibility = self.entries[idx].reversibility.clone();
            match reversibility {
                CompensationEntryKind::Irreversible => {
                    let block = RollbackBlock {
                        step_index: self.entries[idx].step_index,
                        applet: self.entries[idx].applet.clone(),
                        effect: self.entries[idx].effect.clone(),
                        reason: RollbackBlockReason::Irreversible,
                    };
                    self.phase = CompensationPhase::Blocked;
                    self.blocked = Some(block.clone());
                    report.blocked = Some(block);
                    if let Some(path) = persist_path {
                        self.save_atomic(path)?;
                    }
                    report.outcome = CompensationRunOutcome::Blocked;
                    return Ok(report);
                }
                CompensationEntryKind::Undeclared => {
                    let block = RollbackBlock {
                        step_index: self.entries[idx].step_index,
                        applet: self.entries[idx].applet.clone(),
                        effect: self.entries[idx].effect.clone(),
                        reason: RollbackBlockReason::Undeclared,
                    };
                    self.phase = CompensationPhase::Blocked;
                    self.blocked = Some(block.clone());
                    report.blocked = Some(block);
                    if let Some(path) = persist_path {
                        self.save_atomic(path)?;
                    }
                    report.outcome = CompensationRunOutcome::Blocked;
                    return Ok(report);
                }
                CompensationEntryKind::Confirmable { confirm_within_ms } => {
                    had_work = true;
                    self.entries[idx].state = CompensationState::PlatformRevertPending;
                    report.platform_reverts.push(PlannedPlatformRevert {
                        step_index: self.entries[idx].step_index,
                        applet: self.entries[idx].applet.clone(),
                        effect: self.entries[idx].effect.clone(),
                        confirm_within_ms,
                    });
                    if let Some(path) = persist_path {
                        self.save_atomic(path)?;
                    }
                }
                CompensationEntryKind::Reversible { compensate } => {
                    had_work = true;
                    self.entries[idx].state = CompensationState::Compensating;
                    self.entries[idx].attempts = self.entries[idx].attempts.saturating_add(1);
                    if let Some(path) = persist_path {
                        self.save_atomic(path)?;
                    }
                    let snapshot = self.entries[idx].clone();
                    match run_compensation(&snapshot) {
                        CompensationStepResult::Compensated => {
                            self.entries[idx].state = CompensationState::Compensated;
                            self.entries[idx].last_error = None;
                            report.compensated.push(PlannedCompensation {
                                step_index: snapshot.step_index,
                                applet: snapshot.applet,
                                effect: snapshot.effect,
                                compensate,
                            });
                            if let Some(path) = persist_path {
                                self.save_atomic(path)?;
                            }
                        }
                        CompensationStepResult::Failed { message } => {
                            let attempts = self.entries[idx].attempts;
                            self.entries[idx].state = CompensationState::CompensationFailed {
                                message: message.clone(),
                                attempts,
                            };
                            self.entries[idx].last_error = Some(message.clone());
                            report.failed.push(CompensationFailure {
                                step_index: snapshot.step_index,
                                applet: snapshot.applet,
                                effect: snapshot.effect,
                                compensate,
                                attempts,
                                message,
                            });
                            if let Some(path) = persist_path {
                                self.save_atomic(path)?;
                            }
                        }
                        CompensationStepResult::Conflict { message } => {
                            let attempts = self.entries[idx].attempts;
                            self.entries[idx].state = CompensationState::Conflict {
                                message: message.clone(),
                            };
                            self.entries[idx].last_error = Some(message.clone());
                            report.conflicts.push(CompensationFailure {
                                step_index: snapshot.step_index,
                                applet: snapshot.applet,
                                effect: snapshot.effect,
                                compensate,
                                attempts,
                                message,
                            });
                            if let Some(path) = persist_path {
                                self.save_atomic(path)?;
                            }
                        }
                        CompensationStepResult::Interrupted { message } => {
                            self.entries[idx].last_error = Some(message);
                            if let Some(path) = persist_path {
                                self.save_atomic(path)?;
                            }
                            report.interrupted_at = Some(PlannedCompensation {
                                step_index: snapshot.step_index,
                                applet: snapshot.applet,
                                effect: snapshot.effect,
                                compensate,
                            });
                            report.outcome = CompensationRunOutcome::Interrupted;
                            return Ok(report);
                        }
                    }
                }
            }
        }

        if !report.failed.is_empty() {
            self.phase = CompensationPhase::CompletedWithFailures;
            report.outcome = CompensationRunOutcome::CompletedWithFailures;
        } else if !report.conflicts.is_empty() {
            self.phase = CompensationPhase::CompletedWithFailures;
            report.outcome = CompensationRunOutcome::Conflict;
        } else {
            self.phase = CompensationPhase::Compensated;
            self.blocked = None;
            report.outcome = if had_work {
                CompensationRunOutcome::Completed
            } else {
                CompensationRunOutcome::AlreadyComplete
            };
        }
        if let Some(path) = persist_path {
            self.save_atomic(path)?;
        }
        Ok(report)
    }

    /// Persist this journal atomically as private JSON (`0o600` on Unix).
    pub fn save_atomic(&self, path: &std::path::Path) -> Result<()> {
        self.validate()?;
        let mut content =
            serde_json::to_string_pretty(self).context("serializing compensation journal")?;
        content.push('\n');
        write_private_atomic(path, content.as_bytes())
    }

    /// Load and validate a durable journal from disk using strict duplicate-key checking.
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading compensation journal {}", path.display()))?;
        let value = parse_json_strict(&bytes)
            .with_context(|| format!("parsing compensation journal {}", path.display()))?;
        let journal: Self = serde_json::from_value(value)
            .with_context(|| format!("decoding compensation journal {}", path.display()))?;
        journal.validate()?;
        Ok(journal)
    }
}

fn write_private_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    if !parent.exists() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating journal directory {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("compensation-journal");
    let pid = std::process::id();
    let seq = COMPENSATION_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.comp-{pid}-{seq}.tmp"));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, path)?;
        #[cfg(unix)]
        {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err)
            .with_context(|| format!("persisting compensation journal {}", path.display()));
    }
    Ok(())
}

/// Lifecycle state for a [`ConfirmableHold`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmableHoldState {
    /// Applied and awaiting verification before the auto-revert deadline.
    Pending,
    /// Verification passed and platform confirm succeeded before deadline.
    Confirmed,
    /// Verification failed or was cancelled; platform should revert the effect.
    Reverting,
    /// Deadline elapsed without confirmation, or platform revert completed.
    Reverted,
    /// Verification passed in time, but the platform confirm call failed.
    ConfirmFailed,
}

/// Decision produced by evaluating a [`ConfirmableHold`] at a point in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ConfirmableDecision {
    /// Still within deadline and verification has not reported yet.
    AwaitVerification { remaining_ms: u64 },
    /// Verification passed before deadline; invoke the platform confirm step now.
    ConfirmNow { remaining_ms: u64 },
    /// Effect was already confirmed.
    AlreadyConfirmed,
    /// Verification failed before deadline; allow the platform to revert.
    LetRevert { reason: String },
    /// Auto-revert deadline elapsed without confirmation.
    DeadlineExpired { overdue_ms: u64 },
    /// Effect was already reverted.
    AlreadyReverted,
    /// Platform confirm failed previously.
    ConfirmFailed { message: String },
}

/// Tracks one `confirmable` effect's timed confirm / auto-revert window.
///
/// Uses caller-supplied millisecond timestamps so deadline evaluation is
/// deterministic and testable without wall-clock sleeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmableHold {
    pub step_index: usize,
    pub applet: String,
    pub effect: String,
    pub applied_at_ms: u64,
    pub confirm_within_ms: u64,
    pub deadline_ms: u64,
    pub state: ConfirmableHoldState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ConfirmableHold {
    pub fn new(
        step_index: usize,
        applet: impl Into<String>,
        effect: impl Into<String>,
        applied_at_ms: u64,
        confirm_within_ms: u64,
    ) -> Result<Self> {
        let applet = applet.into();
        let effect = effect.into();
        if applet.trim().is_empty() {
            bail!("confirmable hold applet must be nonempty");
        }
        if effect.trim().is_empty() {
            bail!("confirmable hold effect must be nonempty");
        }
        if confirm_within_ms == 0 || confirm_within_ms > MAX_CONFIRM_WITHIN_MS {
            bail!(
                "confirm_within_ms for effect {effect:?} must be between 1 and {MAX_CONFIRM_WITHIN_MS}"
            );
        }
        let deadline_ms = applied_at_ms
            .checked_add(confirm_within_ms)
            .ok_or_else(|| anyhow!("confirm deadline overflow for effect {effect:?}"))?;
        Ok(Self {
            step_index,
            applet,
            effect,
            applied_at_ms,
            confirm_within_ms,
            deadline_ms,
            state: ConfirmableHoldState::Pending,
            resolved_at_ms: None,
            message: None,
        })
    }

    /// Build holds for every confirmable revert recorded in a [`CompensationPlan`].
    pub fn from_plan(plan: &CompensationPlan, applied_at_ms: u64) -> Result<Vec<Self>> {
        plan.platform_reverts
            .iter()
            .map(|revert| {
                Self::new(
                    revert.step_index,
                    revert.applet.clone(),
                    revert.effect.clone(),
                    applied_at_ms,
                    revert.confirm_within_ms,
                )
            })
            .collect()
    }

    /// Whether the auto-revert deadline has been reached at `now_ms`.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.deadline_ms
    }

    /// Milliseconds remaining before the auto-revert deadline (0 once expired).
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.deadline_ms.saturating_sub(now_ms)
    }

    /// Purely evaluate what the runtime should do at `now_ms` given an optional
    /// verification outcome (`None` = still verifying, `Some(Ok(()))` = passed,
    /// `Some(Err(reason))` = failed).
    pub fn evaluate(
        &self,
        now_ms: u64,
        verification: Option<std::result::Result<(), &str>>,
    ) -> ConfirmableDecision {
        match self.state {
            ConfirmableHoldState::Confirmed => ConfirmableDecision::AlreadyConfirmed,
            ConfirmableHoldState::Reverted => ConfirmableDecision::AlreadyReverted,
            ConfirmableHoldState::ConfirmFailed => ConfirmableDecision::ConfirmFailed {
                message: self.message.clone().unwrap_or_default(),
            },
            ConfirmableHoldState::Reverting => {
                if self.is_expired(now_ms) {
                    ConfirmableDecision::DeadlineExpired {
                        overdue_ms: now_ms.saturating_sub(self.deadline_ms),
                    }
                } else {
                    ConfirmableDecision::LetRevert {
                        reason: self.message.clone().unwrap_or_default(),
                    }
                }
            }
            ConfirmableHoldState::Pending => {
                if self.is_expired(now_ms) {
                    return ConfirmableDecision::DeadlineExpired {
                        overdue_ms: now_ms.saturating_sub(self.deadline_ms),
                    };
                }
                let remaining_ms = self.remaining_ms(now_ms);
                match verification {
                    None => ConfirmableDecision::AwaitVerification { remaining_ms },
                    Some(Ok(())) => ConfirmableDecision::ConfirmNow { remaining_ms },
                    Some(Err(reason)) => ConfirmableDecision::LetRevert {
                        reason: reason.to_owned(),
                    },
                }
            }
        }
    }

    /// Confirm this hold after verification passes. Refuses confirmation once
    /// the deadline has elapsed, transitioning the hold to [`ConfirmableHoldState::Reverted`].
    pub fn confirm(&mut self, now_ms: u64) -> ConfirmableDecision {
        let decision = self.evaluate(now_ms, Some(Ok(())));
        match &decision {
            ConfirmableDecision::ConfirmNow { .. } => {
                self.state = ConfirmableHoldState::Confirmed;
                self.resolved_at_ms = Some(now_ms);
                self.message = None;
            }
            ConfirmableDecision::DeadlineExpired { .. } => {
                self.state = ConfirmableHoldState::Reverted;
                self.resolved_at_ms = Some(now_ms);
                self.message = Some("confirm deadline expired before confirmation".to_owned());
            }
            _ => {}
        }
        decision
    }

    /// Transition a pending hold to `Reverting` after verification fails so the
    /// platform auto-revert executes (or report `DeadlineExpired` if already past deadline).
    pub fn begin_revert(&mut self, now_ms: u64, reason: impl Into<String>) -> ConfirmableDecision {
        let reason = reason.into();
        let decision = self.evaluate(now_ms, Some(Err(reason.as_str())));
        match &decision {
            ConfirmableDecision::LetRevert { reason } => {
                self.state = ConfirmableHoldState::Reverting;
                self.message = Some(reason.clone());
            }
            ConfirmableDecision::DeadlineExpired { .. } => {
                self.state = ConfirmableHoldState::Reverted;
                self.resolved_at_ms = Some(now_ms);
                self.message = Some(reason);
            }
            _ => {}
        }
        decision
    }

    /// Mark that the platform revert has been observed/completed.
    pub fn mark_reverted(&mut self, now_ms: u64, message: Option<String>) {
        if self.state != ConfirmableHoldState::Confirmed {
            self.state = ConfirmableHoldState::Reverted;
            self.resolved_at_ms = Some(now_ms);
            if message.is_some() {
                self.message = message;
            }
        }
    }

    /// Record that the platform confirm call failed after verification passed.
    pub fn mark_confirm_failed(&mut self, now_ms: u64, message: impl Into<String>) {
        if self.state != ConfirmableHoldState::Confirmed {
            self.state = ConfirmableHoldState::ConfirmFailed;
            self.resolved_at_ms = Some(now_ms);
            self.message = Some(message.into());
        }
    }
}

/// One step whose irreversible effects failed policy-header or approval gating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrreversibleGateViolation {
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applet: Option<String>,
    pub effects: Vec<String>,
    /// `"not_approved"` when `allowed_categories` omits `"irreversible"`, or
    /// `"not_declared"` when the policy header omits `"irreversible"`.
    pub reason: String,
}

/// Verdict produced by [`gate_irreversible_effects`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrreversibleGateVerdict {
    pub allowed: bool,
    pub irreversible_effects: Vec<String>,
    pub violations: Vec<IrreversibleGateViolation>,
}

/// Check an explain plan's irreversible effects against explicit approvals and
/// an optional `# execute-policy:` declaration.
///
/// The policy header only restricts (never approves): when any step declares
/// irreversible effects, passing requires `"irreversible"` in
/// `allowed_categories`, AND (when `declared_categories` is `Some`) in
/// `declared_categories`. Plans with no irreversible effects always pass.
pub fn gate_irreversible_effects(
    explain_plan: &serde_json::Value,
    allowed_categories: &BTreeSet<String>,
    declared_categories: Option<&BTreeSet<String>>,
) -> IrreversibleGateVerdict {
    let mut all_irreversible = BTreeSet::new();
    let mut violations = Vec::new();
    let approved = allowed_categories.contains(IRREVERSIBLE_POLICY_CATEGORY);
    let declared =
        declared_categories.map(|categories| categories.contains(IRREVERSIBLE_POLICY_CATEGORY));

    if let Some(steps) = explain_plan
        .get("steps")
        .and_then(serde_json::Value::as_array)
    {
        for row in steps {
            let row_effects: Vec<String> = row
                .get("irreversible_effects")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect();
            if row_effects.is_empty() {
                continue;
            }
            all_irreversible.extend(row_effects.iter().cloned());
            let reason = if !approved {
                Some("not_approved")
            } else if declared == Some(false) {
                Some("not_declared")
            } else {
                None
            };
            if let Some(reason) = reason {
                violations.push(IrreversibleGateViolation {
                    line: row
                        .get("line")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0) as usize,
                    applet: row
                        .get("applet")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    effects: row_effects,
                    reason: reason.to_owned(),
                });
            }
        }
    }

    IrreversibleGateVerdict {
        allowed: violations.is_empty(),
        irreversible_effects: all_irreversible.into_iter().collect(),
        violations,
    }
}

/// Inspect a program's leading `# execute-policy:` header for the
/// `irreversible` category without executing the program.
///
/// Returns:
/// - `Ok(None)` when no leading `# execute-policy:` header is present.
/// - `Ok(Some(true))` when the leading header declares `irreversible`.
/// - `Ok(Some(false))` when a leading header exists and omits `irreversible`
///   (including `allow none`).
/// - `Err(_)` when the leading header is malformed or duplicated.
///
/// As with `src/agent/policy.rs`, the header only restricts and never approves.
pub fn policy_header_declares_irreversible(source: &str) -> Result<Option<bool>> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut headers = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('#') {
            break;
        }
        let rest = trimmed
            .strip_prefix('#')
            .map(str::trim_start)
            .map(|inner| inner.trim_start_matches('#').trim_start())
            .and_then(|inner| inner.strip_prefix("execute-policy:"));
        if let Some(rest) = rest {
            headers.push(rest.trim().to_owned());
        } else if trimmed.contains("execute-policy") {
            bail!("malformed `# execute-policy:` header: {trimmed}");
        }
    }
    let rest = match headers.as_slice() {
        [] => return Ok(None),
        [single] => single.as_str(),
        _ => bail!("more than one `# execute-policy:` header in the leading comments"),
    };
    let mut words = rest.split_whitespace();
    if words.next() != Some("allow") {
        bail!("`# execute-policy:` must be `allow CATEGORY...` or `allow none`");
    }
    let names: Vec<&str> = words.collect();
    if names == ["none"] {
        return Ok(Some(false));
    }
    if names.is_empty() {
        bail!("`# execute-policy:` must name at least one category, or `allow none`");
    }
    if names.contains(&"none") {
        bail!("`none` cannot be combined with other categories in `# execute-policy:`");
    }
    Ok(Some(names.contains(&IRREVERSIBLE_POLICY_CATEGORY)))
}

/// Desired-state reconciler declaration. The runtime calls `observe`, computes
/// the difference from the desired state, calls `apply` only when that
/// difference is non-empty, and then checks the result with `verify`. Each
/// operation is the name of an applet. `diff` and `verify` are optional: without
/// `diff` the engine's structural diff is used, and without `verify` the engine
/// observes again and diffs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcilerContract {
    pub observe: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub diff: Option<String>,
    pub apply: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub verify: Option<String>,
    /// Schema of the observed and desired state. Reuses the output schema type.
    pub state: OutputSchema,
}

impl ReconcilerContract {
    /// Return the four stage roles paired with their declared applet name, if any.
    pub fn operations(&self) -> [(&'static str, Option<&str>); 4] {
        [
            ("observe", Some(self.observe.as_str())),
            ("diff", self.diff.as_deref()),
            ("apply", Some(self.apply.as_str())),
            ("verify", self.verify.as_deref()),
        ]
    }

    /// Return all declared stage applet names in execution order.
    pub fn referenced_applets(&self) -> Vec<&str> {
        self.operations()
            .into_iter()
            .filter_map(|(_, name)| name)
            .collect()
    }

    /// Validate the declaration independent of the applet that carries it.
    /// `effects` is the contract's declared effect list.
    fn validate(&self, effects: &[Effect]) -> Result<()> {
        for (role, name) in self.operations() {
            if let Some(name) = name {
                if !valid_capability_id(name) {
                    bail!("reconciler {role} must be a namespaced applet name");
                }
            }
        }
        if self.observe == self.apply {
            bail!("reconciler observe and apply must not name the same applet");
        }
        if self.diff.as_deref() == Some(self.apply.as_str()) {
            bail!("reconciler diff and apply must not name the same applet");
        }
        if effects.is_empty() {
            bail!("reconciler must declare at least one effect because apply changes state");
        }
        self.state.validate()
    }

    /// Refuse a reconciler whose read-only stages (`observe`, `diff`, `verify`)
    /// name the applet itself. The contract does not know its own name, so the
    /// loader calls this with the applet name it loaded the contract under.
    pub fn validate_not_self_referential(&self, applet: &str) -> Result<()> {
        for (role, name) in [
            ("observe", Some(self.observe.as_str())),
            ("diff", self.diff.as_deref()),
            ("verify", self.verify.as_deref()),
        ] {
            if name == Some(applet) {
                bail!("reconciler {role} must not name the applet itself ({applet:?})");
            }
        }
        Ok(())
    }

    /// Validate stage metadata for a reconciler loaded under `applet`,
    /// rejecting invalid names, self-reference in any stage (including
    /// `apply`), mutating alias overlap (`observe`/`diff` matching `apply`),
    /// and invalid state schema.
    pub fn validate_stages(&self, applet: &str) -> Result<()> {
        for (role, name) in self.operations() {
            if let Some(name) = name {
                if !valid_capability_id(name) {
                    bail!("reconciler {role} must be a namespaced applet name");
                }
                if name == applet {
                    bail!("reconciler {role} must not name the applet itself ({applet:?})");
                }
            }
        }
        if self.observe == self.apply {
            bail!("reconciler observe and apply must not name the same applet");
        }
        if self.diff.as_deref() == Some(self.apply.as_str()) {
            bail!("reconciler diff and apply must not name the same applet");
        }
        self.state.validate()
    }
}

/// Validate a loaded set of applet contracts for reconciler safety:
/// - each reconciler's stage names, state schema, and declared effects are valid;
/// - no reconciler stage (`observe`, `diff`, `apply`, `verify`) references itself;
/// - no chain of reconciler declarations forms a dependency cycle;
/// - when a referenced `observe`, `diff`, or `verify` stage contract is present
///   in `contracts`, its declared effects must be read-only.
pub fn validate_reconciler_contracts(contracts: &BTreeMap<String, AppletContract>) -> Result<()> {
    for (applet_name, contract) in contracts {
        let Some(reconciler) = &contract.reconciler else {
            continue;
        };
        reconciler
            .validate(&contract.effects)
            .with_context(|| format!("invalid reconciler contract {applet_name:?}"))?;
        reconciler
            .validate_stages(applet_name)
            .with_context(|| format!("invalid reconciler stages for {applet_name:?}"))?;
        for (role, name) in reconciler.operations() {
            let Some(target) = name else {
                continue;
            };
            if matches!(role, "observe" | "diff" | "verify") {
                if let Some(target_contract) = contracts.get(target) {
                    if !effects_are_read_only(&target_contract.effects) {
                        bail!(
                            "reconciler {applet_name:?} {role} stage {target:?} must be read-only"
                        );
                    }
                }
            }
        }
    }

    fn visit<'a>(
        name: &'a str,
        contracts: &'a BTreeMap<String, AppletContract>,
        visiting: &mut BTreeSet<&'a str>,
        visited: &mut BTreeSet<&'a str>,
        stack: &mut Vec<&'a str>,
    ) -> Result<()> {
        if visited.contains(name) {
            return Ok(());
        }
        visiting.insert(name);
        stack.push(name);
        if let Some(reconciler) = contracts.get(name).and_then(|c| c.reconciler.as_ref()) {
            for target in reconciler.referenced_applets() {
                if !contracts
                    .get(target)
                    .is_some_and(|c| c.reconciler.is_some())
                {
                    continue;
                }
                if visiting.contains(target) {
                    let start = stack.iter().position(|entry| *entry == target).unwrap_or(0);
                    let mut cycle: Vec<&str> = stack[start..].to_vec();
                    cycle.push(target);
                    bail!("reconciler cycle detected: {}", cycle.join(" -> "));
                }
                visit(target, contracts, visiting, visited, stack)?;
            }
        }
        stack.pop();
        visiting.remove(name);
        visited.insert(name);
        Ok(())
    }

    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();
    for (applet_name, contract) in contracts {
        if contract.reconciler.is_some() {
            visit(
                applet_name.as_str(),
                contracts,
                &mut visiting,
                &mut visited,
                &mut stack,
            )?;
        }
    }
    Ok(())
}

/// Version 1 applet execution contract. A missing output schema means bytes;
/// missing outcomes use the conventional status-zero success rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletContract {
    pub version: u32,
    #[serde(default)]
    pub backend: AppletBackend,
    #[serde(default)]
    pub lifecycle: Lifecycle,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub program: Option<ProgramModule>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub remote: Option<RemoteEndpointConfig>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub environment: Option<AppletEnvironment>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<OutputSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<OutcomeSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<Effect>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub result_envelope: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ports: Option<AppletPorts>,
    /// Marks a spelling that a canonical form supersedes. Nothing rejects a
    /// deprecated applet yet; the flag is recorded for `check` hints.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deprecated: bool,
    /// The canonical applet name that replaces this one, when `deprecated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    /// Reversibility of declared effects, keyed by effect name. An effect with
    /// no entry is undeclared.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reversibility: BTreeMap<String, EffectReversibility>,
    /// Desired-state reconciler operations. Absent for ordinary applets.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub reconciler: Option<ReconcilerContract>,
    /// Typed health probes the runtime runs to classify this applet or service.
    /// Empty for ordinary applets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health: Vec<health::HealthProbe>,
    /// Recovery rows for faults from this applet or service. Absent means no
    /// automatic recovery is declared.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub recovery: Option<health::RecoveryPolicy>,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl AppletContract {
    pub fn validate(&self) -> Result<()> {
        self.validate_interface()?;
        self.lifecycle.validate()?;
        if let Some(environment) = &self.environment {
            environment.validate()?;
        }
        if self.lifecycle.is_program_service() && self.backend != AppletBackend::ProgramModule {
            bail!("program_service lifecycle requires program_module backend");
        }
        match (self.backend, self.lifecycle.is_json_lines()) {
            (AppletBackend::JsonLinesWorker, true)
            | (
                AppletBackend::Command
                | AppletBackend::InProcess
                | AppletBackend::ProgramModule
                | AppletBackend::Remote,
                false,
            ) => {}
            (AppletBackend::JsonLinesWorker, false) => {
                bail!("json_lines_worker backend requires json_lines lifecycle")
            }
            (_, true) => bail!("json_lines lifecycle requires json_lines_worker backend"),
        }
        match self.backend {
            AppletBackend::ProgramModule => {
                let program = self.program.as_ref().ok_or_else(|| {
                    anyhow!("program_module backend requires a program descriptor")
                })?;
                program.validate()?;
                match (program.interface_version, &self.lifecycle) {
                    (1, Lifecycle::OneShot) | (2, Lifecycle::ProgramService) => {}
                    (1, Lifecycle::ProgramService) => bail!(
                        "program_service lifecycle requires program module interface version 2"
                    ),
                    (2, _) => bail!(
                        "program module interface version 2 requires program_service lifecycle"
                    ),
                    _ => unreachable!("ProgramModule::validate checks supported interfaces"),
                }
                if self.remote.is_some() {
                    bail!("program_module backend cannot declare a remote endpoint");
                }
            }
            AppletBackend::Remote => {
                self.remote
                    .as_ref()
                    .ok_or_else(|| anyhow!("remote backend requires a remote endpoint config"))?
                    .validate_declaration()?;
                if self.program.is_some() {
                    bail!("remote backend cannot declare a program module");
                }
            }
            _ => {
                if self.lifecycle.is_program_service() {
                    bail!("program_service lifecycle requires program_module backend");
                }
                if self.program.is_some() || self.remote.is_some() {
                    bail!("program and remote descriptors require their matching backend");
                }
            }
        }
        if self.backend == AppletBackend::InProcess
            && !self.outcomes.is_empty()
            && !self
                .outcomes
                .iter()
                .any(|outcome| outcome.status == 0 && outcome.kind == OutcomeKind::Success)
        {
            bail!("in_process outcome tables must declare status 0 as success");
        }
        Ok(())
    }

    /// Validate interface-only metadata. Remote discovery descriptors use
    /// this without requiring the caller's endpoint/backend configuration.
    pub(crate) fn validate_interface(&self) -> Result<()> {
        if self.version != 1 {
            bail!(
                "unsupported applet contract version {}; supported version is 1",
                self.version
            );
        }
        if let Some(output) = &self.output {
            output.validate()?;
        }
        if let Some(ports) = &self.ports {
            ports.validate()?;
        }
        let mut statuses = BTreeSet::new();
        let mut names = BTreeSet::new();
        for outcome in &self.outcomes {
            if !statuses.insert(outcome.status) {
                bail!("contract outcome statuses must be unique");
            }
            if !valid_outcome_name(&outcome.name) || !names.insert(&outcome.name) {
                bail!("contract outcome names must be unique lowercase identifiers");
            }
        }
        let mut capabilities = BTreeSet::new();
        for capability in &self.capabilities {
            if !valid_capability_id(capability) || !capabilities.insert(capability) {
                bail!("contract capabilities must be unique namespaced identifiers");
            }
        }
        let mut effects = BTreeSet::new();
        for effect in &self.effects {
            if !valid_capability_id(effect) || !effects.insert(effect) {
                bail!("contract effects must be unique namespaced identifiers");
            }
        }
        if !effects.is_subset(&capabilities) {
            bail!("contract effects must be included in declared capabilities");
        }
        for (effect, reversibility) in &self.reversibility {
            if !self.effects.iter().any(|declared| declared == effect) {
                bail!("reversibility entry {effect:?} must name an effect the contract declares");
            }
            reversibility.validate(effect)?;
        }
        if let Some(reconciler) = &self.reconciler {
            reconciler.validate(&self.effects)?;
        }
        health::validate_probes(&self.health)?;
        if let Some(recovery) = &self.recovery {
            recovery.validate(&self.health, &self.effects)?;
        }
        if self.result_envelope
            && self
                .output
                .as_ref()
                .is_none_or(|output| output.kind == OutputType::Bytes)
        {
            bail!("result_envelope requires a typed non-bytes output schema");
        }
        Ok(())
    }

    /// Reversibility of one effect. A malformed entry (only possible when
    /// validation was skipped) is reported as undeclared, so it never counts as
    /// reversible.
    pub fn effect_reversibility(&self, effect: &str) -> EffectReversibilityStatus<'_> {
        match self.reversibility.get(effect) {
            None => EffectReversibilityStatus::Undeclared,
            Some(entry) => match (
                entry.kind,
                entry.compensate.as_deref(),
                entry.confirm_within_ms,
            ) {
                (ReversibilityKind::Reversible, Some(compensate), _) => {
                    EffectReversibilityStatus::Reversible { compensate }
                }
                (ReversibilityKind::Confirmable, _, Some(confirm_within_ms)) => {
                    EffectReversibilityStatus::Confirmable { confirm_within_ms }
                }
                (ReversibilityKind::Irreversible, _, _) => EffectReversibilityStatus::Irreversible,
                _ => EffectReversibilityStatus::Undeclared,
            },
        }
    }

    /// The `check` hint for a superseded spelling: one line naming the applet
    /// and its canonical replacement. `None` unless the contract is
    /// `deprecated` and names a `replaced_by` target.
    pub fn deprecation_warning(&self, applet: &str) -> Option<String> {
        if !self.deprecated {
            return None;
        }
        let target = self.replaced_by.as_deref()?;
        Some(format!(
            "applet `{applet}` is deprecated; use `{target}` instead"
        ))
    }

    pub fn output_kind(&self) -> Option<InputType> {
        if self.result_envelope {
            Some(InputType::Json)
        } else {
            self.output.as_ref().and_then(OutputSchema::input_kind)
        }
    }

    /// Whether a `then` edge from this applet can feed a typed stdin port
    /// described by `input` without conversion. An applet that declares no
    /// output, and a `bytes` input, are never rejected here.
    pub fn then_edge_accepts(&self, input: &ValueSchema) -> bool {
        if input.kind == OutputType::Bytes {
            return true;
        }
        self.output
            .as_ref()
            .is_none_or(|output| output.value_schema().is_assignable_to(input))
    }

    /// Schema for the typed value produced when `result_envelope` is enabled.
    /// The outcome metadata is part of this interface so callers can inspect
    /// uncertainty without guessing from the exit status.
    pub fn result_envelope_schema(&self) -> Option<ValueSchema> {
        if !self.result_envelope {
            return None;
        }
        let output = self.output.as_ref()?;
        let value_schema = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: output.kind,
            nullable: true,
            items: output.items.clone(),
            fields: output.fields.clone(),
            required: output.required.clone(),
            enum_values: output.enum_values.clone(),
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let text_schema = || ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Text,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let integer_schema = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Integer,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let fields = BTreeMap::from([
            ("value".into(), value_schema),
            ("outcome".into(), text_schema()),
            ("kind".into(), text_schema()),
            ("effect_certainty".into(), text_schema()),
            ("status".into(), integer_schema),
        ]);
        Some(ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Record,
            nullable: false,
            items: None,
            fields,
            required: vec![
                "value".into(),
                "outcome".into(),
                "kind".into(),
                "effect_certainty".into(),
                "status".into(),
            ],
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        })
    }

    pub fn success_status(&self) -> Option<i32> {
        if self.outcomes.is_empty() {
            Some(0)
        } else {
            self.outcomes
                .iter()
                .filter(|outcome| outcome.kind == OutcomeKind::Success)
                .map(|outcome| outcome.status)
                .min()
        }
    }

    pub fn outcome_for(&self, status: i32) -> Outcome {
        if let Some(declared) = self
            .outcomes
            .iter()
            .find(|outcome| outcome.status == status)
        {
            return Outcome {
                status,
                name: declared.name.clone(),
                kind: declared.kind,
                effect_certainty: declared.resolved_effect_certainty(),
            };
        }
        Outcome {
            status,
            name: if self.outcomes.is_empty() && status == 0 {
                "success".into()
            } else {
                format!("exit_{status}")
            },
            kind: if self.outcomes.is_empty() && status == 0 {
                OutcomeKind::Success
            } else {
                OutcomeKind::Failure
            },
            effect_certainty: if self.outcomes.is_empty() && status == 0 {
                EffectCertainty::KnownResponse
            } else {
                EffectCertainty::Uncertain
            },
        }
    }

    pub fn decode_output(&self, bytes: &[u8], status: i32) -> Result<AppletOutput> {
        // In-process text and path results cross runtime boundaries as raw UTF-8.
        let raw_text = self.in_process_text_output();
        self.decode_output_with(
            status,
            |schema| {
                if raw_text {
                    schema.decode_raw_text_value(bytes)
                } else {
                    schema.decode(bytes)
                }
            },
            || Ok(AppletOutput::Bytes(bytes.to_vec())),
        )
    }

    /// Whether this in-process applet returns text or a path. Such results are
    /// raw UTF-8 bytes at the pipe, `then`, save and terminal boundaries.
    pub(crate) fn in_process_text_output(&self) -> bool {
        self.backend == AppletBackend::InProcess
            && self
                .output
                .as_ref()
                .is_some_and(|schema| matches!(schema.kind, OutputType::Text | OutputType::Path))
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(crate) fn decode_json_output_value(
        &self,
        value: serde_json::Value,
        bytes: &[u8],
        status: i32,
    ) -> Result<AppletOutput> {
        self.decode_output_with(
            status,
            |schema| schema.decode_json_value_or_bytes(value, bytes),
            || bail!("typed JSON output requires a declared output schema"),
        )
    }

    fn decode_output_with(
        &self,
        status: i32,
        decode_success: impl FnOnce(&OutputSchema) -> Result<AppletOutput>,
        decode_without_schema: impl FnOnce() -> Result<AppletOutput>,
    ) -> Result<AppletOutput> {
        let outcome = self.outcome_for(status);
        if outcome.kind != OutcomeKind::Success && !self.result_envelope {
            bail!(
                "applet outcome {:?} ({}) is not an implicitly accepted success",
                outcome.name,
                outcome.kind.as_str()
            );
        }
        let decoded = if outcome.kind == OutcomeKind::Success {
            match &self.output {
                Some(schema) => decode_success(schema)?,
                None => decode_without_schema()?,
            }
        } else {
            AppletOutput::Value(Value::Null)
        };
        if !self.result_envelope {
            return Ok(decoded);
        }
        let value = match decoded {
            AppletOutput::Value(value) => value,
            AppletOutput::Bytes(_) => bail!("result_envelope cannot contain raw bytes"),
        };
        let envelope = BTreeMap::from([
            ("value".to_owned(), value),
            ("outcome".to_owned(), Value::String(outcome.name)),
            (
                "kind".to_owned(),
                Value::String(outcome.kind.as_str().into()),
            ),
            (
                "effect_certainty".to_owned(),
                Value::String(outcome.effect_certainty.as_str().into()),
            ),
            ("status".to_owned(), Value::Integer(i64::from(status))),
        ]);
        Ok(AppletOutput::Value(Value::Record(envelope)))
    }

    pub fn capabilities(&self) -> &[String] {
        &self.capabilities
    }

    pub fn effects(&self) -> &[String] {
        &self.effects
    }

    /// Symbolic error codes implied by this contract's declared non-success
    /// outcomes (both exit-status codes from [`exit_status_code`] and declared
    /// outcome names).
    pub fn declared_error_codes(&self) -> BTreeSet<String> {
        let mut codes = BTreeSet::new();
        for outcome in &self.outcomes {
            if outcome.kind != OutcomeKind::Success {
                if let Some(code) = exit_status_code(outcome.status) {
                    codes.insert(code.to_owned());
                }
                codes.insert(outcome.name.clone());
            }
        }
        codes
    }

    /// Whether `code` is covered by this contract's declared non-success
    /// outcomes or by an explicit list of additional returnable codes.
    pub fn can_return_error_code(&self, code: &str, extra_codes: &[ErrorCodeSpec]) -> bool {
        if self.outcomes.iter().any(|outcome| {
            outcome.kind != OutcomeKind::Success
                && (outcome.name == code || exit_status_code(outcome.status) == Some(code))
        }) {
            return true;
        }
        extra_codes.iter().any(|spec| spec.code == code)
    }
}

/// Symbolic failure code for a process exit status: the sysexits names plus
/// the shell's 126, 127 and 130 conventions. Every other status has no code;
/// an unlisted status is never guessed.
pub const fn exit_status_code(status: i32) -> Option<&'static str> {
    match status {
        64 => Some("usage"),
        65 => Some("data_error"),
        66 => Some("no_input"),
        69 => Some("unavailable"),
        70 => Some("software"),
        75 => Some("temp_fail"),
        77 => Some("no_permission"),
        78 => Some("config"),
        126 => Some("not_executable"),
        127 => Some("not_found"),
        130 => Some("interrupted"),
        _ => None,
    }
}

/// HTTP status class for a numeric HTTP status code (issue #238).
pub const fn http_status_class(status: u16) -> Option<&'static str> {
    match status {
        100..=199 => Some("informational"),
        200..=299 => Some("success"),
        300..=399 => Some("redirect"),
        400..=499 => Some("client_error"),
        500..=599 => Some("server_error"),
        _ => None,
    }
}

/// Symbolic error code for a non-2xx HTTP status code (issue #238).
/// Only 3xx, 4xx and 5xx statuses carry a symbolic error code; 1xx, 2xx and
/// out-of-range values return `None`.
pub const fn http_error_code(status: u16) -> Option<&'static str> {
    match status {
        300..=399 => Some("http_redirect"),
        400 => Some("http_bad_request"),
        401 => Some("http_unauthorized"),
        403 => Some("http_forbidden"),
        404 => Some("http_not_found"),
        405 => Some("http_method_not_allowed"),
        408 => Some("http_timeout"),
        409 => Some("http_conflict"),
        410 => Some("http_gone"),
        413 => Some("http_payload_too_large"),
        422 => Some("http_unprocessable"),
        429 => Some("http_rate_limited"),
        400..=499 => Some("http_client_error"),
        502 => Some("http_bad_gateway"),
        503 => Some("http_unavailable"),
        504 => Some("http_gateway_timeout"),
        500..=599 => Some("http_server_error"),
        _ => None,
    }
}

/// Structured HTTP error metadata extracted from a failed HTTP response (issue #238).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpErrorInfo {
    pub status: u16,
    pub class: Option<&'static str>,
    pub code: Option<&'static str>,
}

impl HttpErrorInfo {
    pub const fn from_status(status: u16) -> Self {
        Self {
            status,
            class: http_status_class(status),
            code: http_error_code(status),
        }
    }
}

/// Whether `value` is a valid symbolic error code identifier: 1..=128 bytes
/// of ASCII lowercase letters, digits, `_`, `.`, or `-`.
pub fn valid_error_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.' | b'-')
        })
}

/// Optional declaration of a symbolic error code an applet can return
/// (issue #238). Kept as a standalone validated type alongside
/// [`AppletContract`] so contracts can declare returnable codes (such as
/// `http_not_found`, `http_rate_limited`, or custom applet codes) without
/// breaking existing exhaustive contract literals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorCodeSpec {
    pub code: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub http_status: Option<u16>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
}

impl ErrorCodeSpec {
    pub fn validate(&self) -> Result<()> {
        if !valid_error_code(&self.code) {
            bail!(
                "error code {:?} must be 1..=128 ASCII lowercase letters, digits, '_', '.', or '-'",
                self.code
            );
        }
        if let Some(status) = self.http_status {
            if http_error_code(status).is_none() {
                bail!(
                    "error code {:?} http_status {status} must be a 3xx, 4xx, or 5xx HTTP status",
                    self.code
                );
            }
        }
        if let Some(description) = &self.description {
            if description.trim().is_empty() || description.contains('\0') {
                bail!(
                    "error code {:?} description must be nonempty without NUL bytes",
                    self.code
                );
            }
        }
        Ok(())
    }
}

/// Validate a declared list of symbolic error code strings (unique, valid syntax).
pub fn validate_declared_error_codes(codes: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for code in codes {
        if !valid_error_code(code) {
            bail!(
                "error code {:?} must be 1..=128 ASCII lowercase letters, digits, '_', '.', or '-'",
                code
            );
        }
        if !seen.insert(code.as_str()) {
            bail!("declared error code {:?} is duplicated", code);
        }
    }
    Ok(())
}

/// Validate a declared list of [`ErrorCodeSpec`] entries (unique codes, valid fields).
pub fn validate_error_code_specs(specs: &[ErrorCodeSpec]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for spec in specs {
        spec.validate()?;
        if !seen.insert(spec.code.as_str()) {
            bail!("declared error code {:?} is duplicated", spec.code);
        }
    }
    Ok(())
}

/// Check that a code matched by a script belongs to a contract's returnable
/// error codes (derived from non-success outcomes plus `declared` specs).
pub fn validate_matched_error_code(
    contract: &AppletContract,
    declared: &[ErrorCodeSpec],
    code: &str,
) -> Result<()> {
    if !valid_error_code(code) {
        bail!(
            "error code {:?} must be 1..=128 ASCII lowercase letters, digits, '_', '.', or '-'",
            code
        );
    }
    if contract.can_return_error_code(code, declared) {
        return Ok(());
    }
    bail!(
        "error code {:?} is not declared as returnable by this applet contract",
        code
    )
}

fn valid_capability_id(value: &str) -> bool {
    let mut segments = value.split('.');
    let first = segments.next().unwrap_or_default();
    if first.is_empty()
        || !first
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
    {
        return false;
    }
    let mut found_namespace_separator = false;
    for segment in segments {
        found_namespace_separator = true;
        if segment.is_empty()
            || !segment
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
        {
            return false;
        }
    }
    found_namespace_separator
}

fn valid_outcome_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// Deserialize an optional field while rejecting an explicit JSON `null`.
/// The default handler still maps an omitted field to `None`.
pub(crate) fn deserialize_present<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod typed_json_decode_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_string_patterns_validate_values_and_refine_assignability() {
        let mode: ValueSchema = serde_json::from_value(json!({
            "type": "text",
            "pattern": "octal_mode"
        }))
        .unwrap();
        assert!(mode.validate().is_ok());
        for valid in ["0", "0644", "7777"] {
            assert!(
                mode.validate_value(&Value::String(valid.into())).is_ok(),
                "{valid}"
            );
        }
        for invalid in ["", "8888", "00000", "６４４"] {
            assert!(
                mode.validate_value(&Value::String(invalid.into())).is_err(),
                "{invalid:?}"
            );
        }
        assert_eq!(mode.json_schema()["pattern"], "^[0-7]{1,4}$");

        let hex: ValueSchema = serde_json::from_value(json!({
            "type": "text",
            "pattern": "hex_color_optional_hash"
        }))
        .unwrap();
        for valid in ["12aB34", "#12aB34", "ABCDEF", "#abcdef"] {
            assert!(
                hex.validate_value(&Value::String(valid.into())).is_ok(),
                "{valid}"
            );
        }
        for invalid in ["", "#", "zzzzzz", "##12345", "12345", "1234567"] {
            assert!(
                hex.validate_value(&Value::String(invalid.into())).is_err(),
                "{invalid:?}"
            );
        }
        let unconstrained: ValueSchema = serde_json::from_value(json!({"type":"text"})).unwrap();
        assert!(mode.is_assignable_to(&unconstrained));
        assert!(!unconstrained.is_assignable_to(&mode));
        assert!(!mode.is_assignable_to(&hex));
    }

    #[test]
    fn predecoded_json_uses_the_same_schema_validation_as_bytes() {
        let cases = [
            (
                json!({"type":"text","encoding":"json","enum":["ready"]}),
                json!("ready"),
            ),
            (json!({"type":"path","encoding":"json"}), json!("/tmp/item")),
            (json!({"type":"integer","encoding":"json"}), json!(7)),
            (json!({"type":"number","encoding":"json"}), json!(1.25)),
            (json!({"type":"json","encoding":"json"}), json!(u64::MAX)),
            (json!({"type":"json","encoding":"json"}), json!(-0.0)),
            (json!({"type":"json","encoding":"json"}), json!(1e100)),
            (json!({"type":"boolean","encoding":"json"}), json!(true)),
            (
                json!({"type":"json","encoding":"json"}),
                json!({"x":[null,2]}),
            ),
            (
                json!({
                    "type":"record","encoding":"json",
                    "fields":{"count":{"type":"integer"}},"required":["count"]
                }),
                json!({"count":4}),
            ),
            (
                json!({"type":"list","encoding":"json","items":{"type":"integer"}}),
                json!([1, 2, 3]),
            ),
        ];

        for (schema, value) in cases {
            let schema: OutputSchema = serde_json::from_value(schema).unwrap();
            let bytes = serde_json::to_vec(&value).unwrap();
            assert_eq!(
                schema.decode(&bytes).unwrap(),
                schema.decode_json_value(value).unwrap()
            );
        }
    }

    #[test]
    fn usize_schema_tracks_the_platform_domain_directionally() {
        let schema = |kind| serde_json::from_value::<ValueSchema>(json!({ "type": kind })).unwrap();
        let unsigned = schema("unsigned_integer");
        let usize_schema = schema("usize");
        let signed = schema("integer");

        assert!(usize_schema.is_assignable_to(&unsigned));
        assert_eq!(
            unsigned.is_assignable_to(&usize_schema),
            usize::MAX as u128 >= u64::MAX as u128
        );
        assert!(!signed.is_assignable_to(&usize_schema));
        assert!(usize_schema
            .validate_value(&Value::Number(usize::MAX.into()))
            .is_ok());
        if (usize::MAX as u128) < u64::MAX as u128 {
            assert!(usize_schema
                .validate_value(&Value::Number((usize::MAX as u64 + 1).into()))
                .is_err());
        }
    }

    #[test]
    fn predecoded_json_keeps_schema_errors_and_result_envelope_semantics() {
        let invalid_cases = [
            (
                json!({"type":"text","encoding":"json","enum":["ready"]}),
                json!("waiting"),
            ),
            (json!({"type":"path","encoding":"json"}), json!("")),
            (json!({"type":"integer","encoding":"json"}), json!("four")),
            (
                json!({
                    "type":"record","encoding":"json",
                    "fields":{"count":{"type":"integer"}},"required":["count"]
                }),
                json!({"count":"four"}),
            ),
            (
                json!({
                    "type":"record","encoding":"json",
                    "fields":{"count":{"type":"number","minimum":1}},"required":["count"]
                }),
                json!({"count":0}),
            ),
            (
                json!({
                    "type":"record","encoding":"json",
                    "fields":{"line":{"type":"text","single_line":true}},"required":["line"]
                }),
                json!({"line":"first\nsecond"}),
            ),
            (
                json!({
                    "type":"list","encoding":"json",
                    "items":{"type":"number","minimum":1}
                }),
                json!([0]),
            ),
            (
                json!({
                    "type":"list","encoding":"json",
                    "items":{"type":"text","single_line":true}
                }),
                json!(["first\nsecond"]),
            ),
        ];
        for (schema, invalid) in invalid_cases {
            let schema: OutputSchema = serde_json::from_value(schema).unwrap();
            let bytes = serde_json::to_vec(&invalid).unwrap();
            assert_eq!(
                format!("{:#}", schema.decode(&bytes).unwrap_err()),
                format!(
                    "{:#}",
                    schema
                        .decode_json_value_or_bytes(invalid, &bytes)
                        .unwrap_err()
                )
            );
        }

        let contract: AppletContract = serde_json::from_value(json!({
            "version":1,
            "output":{
                "type":"record","encoding":"json",
                "fields":{"count":{"type":"integer"}},"required":["count"]
            },
            "result_envelope":true
        }))
        .unwrap();
        let value = json!({"count":5});
        let bytes = serde_json::to_vec(&value).unwrap();
        assert_eq!(
            contract.decode_output(&bytes, 0).unwrap(),
            contract.decode_json_output_value(value, &bytes, 0).unwrap()
        );
        let non_success = json!({"count":"ignored for declared non-success"});
        let bytes = serde_json::to_vec(&non_success).unwrap();
        assert_eq!(
            contract.decode_output(&bytes, 7).unwrap(),
            contract
                .decode_json_output_value(non_success, &bytes, 7)
                .unwrap()
        );
    }

    #[test]
    fn predecoded_json_falls_back_to_bytes_at_the_strict_parser_depth_boundary() {
        let schema: OutputSchema =
            serde_json::from_value(json!({"type":"json","encoding":"json"})).unwrap();
        let mut parser_limit_depth = None;
        for depth in 0..=256 {
            let value = (0..depth).fold(json!(null), |nested, _| json!([nested]));
            let fast_path_safe = predecoded_json_depth_is_safe(&value);
            let bytes = serde_json::to_vec(&value).unwrap();
            let byte_result = schema.decode(&bytes);
            let parser_limit_rejected = byte_result
                .as_ref()
                .err()
                .is_some_and(|error| format!("{error:#}").contains("recursion limit"));
            let carried_result = schema.decode_json_value_or_bytes(value, &bytes);
            assert_eq!(describe(byte_result), describe(carried_result));

            if parser_limit_rejected {
                assert!(!fast_path_safe);
                parser_limit_depth = Some(depth);
                break;
            }
        }
        assert!(
            parser_limit_depth.is_some(),
            "expected serde_json's strict parser to reject deeply nested arrays"
        );
    }

    fn describe(result: Result<AppletOutput>) -> std::result::Result<AppletOutput, String> {
        result.map_err(|error| format!("{error:#}"))
    }
}

/// Why a remote applet call failed. Core types, so the runtime can classify the failure
/// in every build; the remote client that produces them is part of the `remote` feature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteErrorKind {
    InvalidConfiguration,
    CredentialUnavailable,
    CredentialInvalid,
    Cancelled,
    Timeout,
    Transport,
    HttpStatus(u16),
    RequestTooLarge,
    ResponseTooLarge,
    UnsupportedProtocolVersion(u32),
    InvalidDescriptor,
    IncompatibleContract,
    DiscoveryNotCached,
    InvalidRequest,
    InvalidResponse,
    RequestIdMismatch,
    IdempotencyNotDeclared,
    DescriptorCacheUnavailable,
    DescriptorCacheHashMismatch,
    InvalidStream,
    StreamTooLarge,
    StreamClosed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteError {
    pub kind: RemoteErrorKind,
    pub effect_certainty: EffectCertainty,
}

impl RemoteError {
    #[cfg(all(feature = "remote", not(target_arch = "wasm32")))]
    pub fn new(kind: RemoteErrorKind, effect_certainty: EffectCertainty) -> Self {
        Self {
            kind,
            effect_certainty,
        }
    }

    /// HTTP status code when this error came from a non-2xx HTTP response.
    pub const fn http_status(&self) -> Option<u16> {
        match self.kind {
            RemoteErrorKind::HttpStatus(status) => Some(status),
            _ => None,
        }
    }

    /// Structured HTTP error metadata when this error came from a non-2xx HTTP response.
    pub const fn http_error(&self) -> Option<HttpErrorInfo> {
        match self.kind {
            RemoteErrorKind::HttpStatus(status) => Some(HttpErrorInfo::from_status(status)),
            _ => None,
        }
    }
}

impl fmt::Display for RemoteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.kind {
            RemoteErrorKind::InvalidConfiguration => "invalid_configuration",
            RemoteErrorKind::CredentialUnavailable => "credential_unavailable",
            RemoteErrorKind::CredentialInvalid => "credential_invalid",
            RemoteErrorKind::Cancelled => "cancelled",
            RemoteErrorKind::Timeout => "timeout",
            RemoteErrorKind::Transport => "transport",
            RemoteErrorKind::HttpStatus(_) => "http_status",
            RemoteErrorKind::RequestTooLarge => "request_too_large",
            RemoteErrorKind::ResponseTooLarge => "response_too_large",
            RemoteErrorKind::UnsupportedProtocolVersion(_) => "unsupported_protocol_version",
            RemoteErrorKind::InvalidDescriptor => "invalid_descriptor",
            RemoteErrorKind::IncompatibleContract => "incompatible_contract",
            RemoteErrorKind::DiscoveryNotCached => "discovery_not_cached",
            RemoteErrorKind::InvalidRequest => "invalid_request",
            RemoteErrorKind::InvalidResponse => "invalid_response",
            RemoteErrorKind::RequestIdMismatch => "request_id_mismatch",
            RemoteErrorKind::IdempotencyNotDeclared => "idempotency_not_declared",
            RemoteErrorKind::DescriptorCacheUnavailable => "descriptor_cache_unavailable",
            RemoteErrorKind::DescriptorCacheHashMismatch => "descriptor_cache_hash_mismatch",
            RemoteErrorKind::InvalidStream => "invalid_stream",
            RemoteErrorKind::StreamTooLarge => "stream_too_large",
            RemoteErrorKind::StreamClosed => "stream_closed",
        };
        match self.kind {
            RemoteErrorKind::HttpStatus(status) => write!(formatter, "{name} {status}"),
            RemoteErrorKind::UnsupportedProtocolVersion(version) => {
                write!(formatter, "{name} {version}")
            }
            _ => formatter.write_str(name),
        }
    }
}

impl StdError for RemoteError {}

#[cfg(test)]
mod duplicate_map_tests {
    use super::AppletPorts;

    #[test]
    fn contract_port_and_nested_field_maps_reject_duplicate_keys() {
        for source in [
            r#"{"inputs":{"a":{"schema":{"type":"text"},"delivery":"single"},"a":{"schema":{"type":"text"},"delivery":"single"}}}"#,
            r#"{"outputs":{"a":{"schema":{"type":"text"},"delivery":"single"},"a":{"schema":{"type":"text"},"delivery":"single"}}}"#,
            r#"{"events":{"a":{"schema":{"type":"text"},"delivery":"single"},"a":{"schema":{"type":"text"},"delivery":"single"}}}"#,
        ] {
            let error = serde_json::from_str::<AppletPorts>(source).unwrap_err();
            assert!(error.to_string().contains("duplicate key \"a\""), "{error}");
        }
        let source = r#"{"type":"record","encoding":"json","fields":{"a":{"type":"text"},"a":{"type":"text"}}}"#;
        let error = serde_json::from_str::<super::OutputSchema>(source).unwrap_err();
        assert!(error.to_string().contains("duplicate key \"a\""), "{error}");
    }
}

#[cfg(test)]
mod numeric_minimum_tests {
    use super::*;

    fn schema(kind: OutputType, minimum: Option<serde_json::Number>) -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            pattern: None,
            minimum,
        }
    }

    #[test]
    fn numeric_minimum_compares_large_integers_exactly_and_handles_fractions() {
        let above_f64_integer_range = schema(
            OutputType::Number,
            Some(serde_json::Number::from(9_007_199_254_740_993_u64)),
        );
        assert!(above_f64_integer_range
            .validate_value(&Value::Number(serde_json::Number::from(
                9_007_199_254_740_992_u64
            )))
            .is_err());
        assert!(above_f64_integer_range
            .validate_value(&Value::Number(serde_json::Number::from(
                9_007_199_254_740_993_u64
            )))
            .is_ok());

        let beyond_i64 = schema(
            OutputType::Number,
            Some(serde_json::Number::from(9_223_372_036_854_775_808_u64)),
        );
        assert!(beyond_i64
            .validate_value(&Value::Integer(i64::MAX))
            .is_err());

        let mixed_integer_float_minimum = schema(
            OutputType::Number,
            Some(serde_json::Number::from_f64(9_007_199_254_740_994.0).unwrap()),
        );
        assert!(mixed_integer_float_minimum
            .validate_value(&Value::Integer(9_007_199_254_740_993))
            .is_err());
        let mixed_i64_float_minimum = schema(
            OutputType::Number,
            Some(serde_json::Number::from_f64(9_223_372_036_854_775_808.0).unwrap()),
        );
        assert!(mixed_i64_float_minimum
            .validate_value(&Value::Integer(i64::MAX))
            .is_err());

        let fractional = schema(
            OutputType::Integer,
            Some(serde_json::Number::from_f64(0.5).unwrap()),
        );
        assert!(fractional.validate_value(&Value::Integer(0)).is_err());
        assert!(fractional.validate_value(&Value::Integer(1)).is_ok());

        let fractional_number = schema(
            OutputType::Number,
            Some(serde_json::Number::from_f64(0.5).unwrap()),
        );
        assert!(fractional_number
            .validate_value(&Value::Number(serde_json::Number::from_f64(0.49).unwrap()))
            .is_err());
        assert!(fractional_number
            .validate_value(&Value::Number(serde_json::Number::from_f64(0.5).unwrap()))
            .is_ok());
    }

    #[test]
    fn numeric_minimum_assignability_uses_effective_integer_domain_bounds() {
        let unrestricted_integer = schema(OutputType::Integer, None);
        let unsigned = schema(OutputType::UnsignedInteger, None);
        let usize_schema = schema(OutputType::Usize, None);
        let minimum_i64 = schema(
            OutputType::Integer,
            Some(serde_json::Number::from(i64::MIN)),
        );
        assert!(unrestricted_integer.is_assignable_to(&minimum_i64));

        let positive_number = schema(OutputType::Number, Some(serde_json::Number::from(1)));
        let zero_number = schema(OutputType::Number, Some(serde_json::Number::from(0)));
        let negative_number = schema(OutputType::Number, Some(serde_json::Number::from(-1)));
        assert!(!unsigned.is_assignable_to(&positive_number));
        assert!(!usize_schema.is_assignable_to(&positive_number));
        assert!(unsigned.is_assignable_to(&zero_number));
        assert!(usize_schema.is_assignable_to(&zero_number));
        assert!(unsigned.is_assignable_to(&negative_number));
        assert!(usize_schema.is_assignable_to(&negative_number));

        let fractional_integer_minimum = schema(
            OutputType::Integer,
            Some(serde_json::Number::from_f64(0.5).unwrap()),
        );
        let higher_fractional_integer_minimum = schema(
            OutputType::Integer,
            Some(serde_json::Number::from_f64(0.75).unwrap()),
        );
        assert!(fractional_integer_minimum.is_assignable_to(&higher_fractional_integer_minimum));

        let larger_exact_number_minimum = schema(
            OutputType::Number,
            Some(serde_json::Number::from(9_007_199_254_740_993_u64)),
        );
        let smaller_exact_number_minimum = schema(
            OutputType::Number,
            Some(serde_json::Number::from(9_007_199_254_740_992_u64)),
        );
        assert!(larger_exact_number_minimum.is_assignable_to(&smaller_exact_number_minimum));
        assert!(!smaller_exact_number_minimum.is_assignable_to(&larger_exact_number_minimum));
    }
}

#[cfg(test)]
mod deprecation_field_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deprecation_fields_default_to_absent() {
        let contract: AppletContract = serde_json::from_value(json!({"version": 1})).unwrap();
        assert!(!contract.deprecated);
        assert_eq!(contract.replaced_by, None);
        let serialized = serde_json::to_value(&contract).unwrap();
        assert!(serialized.get("deprecated").is_none());
        assert!(serialized.get("replaced_by").is_none());
    }

    #[test]
    fn deprecation_fields_parse_when_present() {
        let contract: AppletContract = serde_json::from_value(json!({
            "version": 1,
            "deprecated": true,
            "replaced_by": "text.upper"
        }))
        .unwrap();
        assert!(contract.deprecated);
        assert_eq!(contract.replaced_by.as_deref(), Some("text.upper"));
    }

    #[test]
    fn replaced_by_names_an_applet_and_survives_a_round_trip() {
        let contract: AppletContract = serde_json::from_value(json!({
            "version": 1,
            "deprecated": true,
            "replaced_by": "color.parse_rgb"
        }))
        .unwrap();
        let serialized = serde_json::to_value(&contract).unwrap();
        assert_eq!(serialized["deprecated"], json!(true));
        assert_eq!(serialized["replaced_by"], json!("color.parse_rgb"));
        let reparsed: AppletContract = serde_json::from_value(serialized).unwrap();
        assert_eq!(reparsed, contract);
    }

    #[test]
    fn deprecated_must_be_a_boolean() {
        let result: Result<AppletContract, _> =
            serde_json::from_value(json!({"version": 1, "deprecated": "yes"}));
        assert!(result.is_err());
    }

    #[test]
    fn deprecated_contract_warns_once_naming_both_applets() {
        let contract: AppletContract = serde_json::from_value(json!({
            "version": 1,
            "deprecated": true,
            "replaced_by": "text.upper"
        }))
        .unwrap();
        let warning = contract.deprecation_warning("upper");
        assert_eq!(
            warning.as_deref(),
            Some("applet `upper` is deprecated; use `text.upper` instead")
        );
    }

    #[test]
    fn non_deprecated_contract_has_no_deprecation_warning() {
        let contract: AppletContract = serde_json::from_value(json!({
            "version": 1,
            "replaced_by": "text.upper"
        }))
        .unwrap();
        assert_eq!(contract.deprecation_warning("upper"), None);
    }

    #[test]
    fn deprecated_without_replacement_has_no_deprecation_warning() {
        let contract: AppletContract =
            serde_json::from_value(json!({"version": 1, "deprecated": true})).unwrap();
        assert_eq!(contract.deprecation_warning("upper"), None);
    }
}

#[cfg(test)]
mod effect_reversibility_tests {
    use super::*;
    use serde_json::{json, Value};

    /// Parse and validate a contract whose effects are all also capabilities.
    fn parse(effects: &[&str], reversibility: Value) -> Result<AppletContract> {
        let contract: AppletContract = serde_json::from_value(json!({
            "version": 1,
            "capabilities": effects,
            "effects": effects,
            "reversibility": reversibility,
        }))?;
        contract.validate()?;
        Ok(contract)
    }

    fn rejected(effects: &[&str], reversibility: Value) -> String {
        match parse(effects, reversibility) {
            Ok(_) => panic!("contract should have been refused"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn contract_without_reversibility_is_unchanged() {
        let contract: AppletContract = serde_json::from_value(json!({
            "version": 1,
            "capabilities": ["filesystem.write"],
            "effects": ["filesystem.write"],
        }))
        .unwrap();
        contract.validate().unwrap();
        assert!(contract.reversibility.is_empty());
        assert_eq!(
            contract.effect_reversibility("filesystem.write"),
            EffectReversibilityStatus::Undeclared
        );
        assert!(irreversible_effects(&contract).is_empty());
        let serialized = serde_json::to_value(&contract).unwrap();
        assert!(serialized.get("reversibility").is_none());
    }

    #[test]
    fn all_three_kinds_round_trip_through_json() {
        let source = json!({
            "version": 1,
            "capabilities": ["filesystem.write", "network.connect", "messages.send"],
            "effects": ["filesystem.write", "network.connect", "messages.send"],
            "reversibility": {
                "filesystem.write": {"kind": "reversible", "compensate": "fs.restore"},
                "network.connect": {"kind": "confirmable", "confirm_within_ms": 120000},
                "messages.send": {"kind": "irreversible"}
            }
        });
        let contract: AppletContract = serde_json::from_value(source).unwrap();
        contract.validate().unwrap();
        let serialized = serde_json::to_value(&contract).unwrap();
        assert_eq!(
            serialized["reversibility"]["filesystem.write"],
            json!({"kind": "reversible", "compensate": "fs.restore"})
        );
        assert_eq!(
            serialized["reversibility"]["network.connect"],
            json!({"kind": "confirmable", "confirm_within_ms": 120000})
        );
        assert_eq!(
            serialized["reversibility"]["messages.send"],
            json!({"kind": "irreversible"})
        );
        let reparsed: AppletContract = serde_json::from_value(serialized).unwrap();
        assert_eq!(reparsed, contract);
        reparsed.validate().unwrap();
    }

    #[test]
    fn statuses_distinguish_all_four_states() {
        let contract = parse(
            &["fs.write", "net.up", "msg.send", "clock.set"],
            json!({
                "fs.write": {"kind": "reversible", "compensate": "fs.restore"},
                "net.up": {"kind": "confirmable", "confirm_within_ms": 60000},
                "msg.send": {"kind": "irreversible"}
            }),
        )
        .unwrap();
        assert_eq!(
            contract.effect_reversibility("fs.write"),
            EffectReversibilityStatus::Reversible {
                compensate: "fs.restore"
            }
        );
        assert_eq!(
            contract.effect_reversibility("net.up"),
            EffectReversibilityStatus::Confirmable {
                confirm_within_ms: 60000
            }
        );
        assert_eq!(
            contract.effect_reversibility("msg.send"),
            EffectReversibilityStatus::Irreversible
        );
        assert_eq!(
            contract.effect_reversibility("clock.set"),
            EffectReversibilityStatus::Undeclared
        );
        assert_eq!(irreversible_effects(&contract), vec!["msg.send"]);
    }

    #[test]
    fn entry_must_name_a_declared_effect() {
        let message = rejected(&["fs.write"], json!({"net.up": {"kind": "irreversible"}}));
        assert!(
            message.contains("must name an effect the contract declares"),
            "{message}"
        );
    }

    #[test]
    fn reversible_requires_compensate() {
        let message = rejected(&["fs.write"], json!({"fs.write": {"kind": "reversible"}}));
        assert!(
            message.contains("requires a compensate applet"),
            "{message}"
        );
    }

    #[test]
    fn reversible_compensate_must_be_a_namespaced_applet_name() {
        let message = rejected(
            &["fs.write"],
            json!({"fs.write": {"kind": "reversible", "compensate": "restore"}}),
        );
        assert!(message.contains("namespaced applet name"), "{message}");
    }

    #[test]
    fn reversible_refuses_confirm_within_ms() {
        let message = rejected(
            &["fs.write"],
            json!({"fs.write": {
                "kind": "reversible",
                "compensate": "fs.restore",
                "confirm_within_ms": 1000
            }}),
        );
        assert!(
            message.contains("cannot declare confirm_within_ms"),
            "{message}"
        );
    }

    #[test]
    fn confirmable_requires_confirm_within_ms() {
        let message = rejected(&["net.up"], json!({"net.up": {"kind": "confirmable"}}));
        assert!(message.contains("requires confirm_within_ms"), "{message}");
    }

    #[test]
    fn confirmable_deadline_must_be_positive_and_bounded() {
        let zero = rejected(
            &["net.up"],
            json!({"net.up": {"kind": "confirmable", "confirm_within_ms": 0}}),
        );
        assert!(zero.contains("must be positive"), "{zero}");

        let too_large = rejected(
            &["net.up"],
            json!({"net.up": {
                "kind": "confirmable",
                "confirm_within_ms": MAX_CONFIRM_WITHIN_MS + 1
            }}),
        );
        assert!(too_large.contains("must be at most"), "{too_large}");

        parse(
            &["net.up"],
            json!({"net.up": {
                "kind": "confirmable",
                "confirm_within_ms": MAX_CONFIRM_WITHIN_MS
            }}),
        )
        .unwrap();
    }

    #[test]
    fn confirmable_refuses_compensate() {
        let message = rejected(
            &["net.up"],
            json!({"net.up": {
                "kind": "confirmable",
                "confirm_within_ms": 1000,
                "compensate": "net.down"
            }}),
        );
        assert!(message.contains("cannot declare compensate"), "{message}");
    }

    #[test]
    fn irreversible_refuses_compensate_and_confirm_within_ms() {
        let with_compensate = rejected(
            &["msg.send"],
            json!({"msg.send": {"kind": "irreversible", "compensate": "msg.recall"}}),
        );
        assert!(
            with_compensate.contains("cannot declare compensate"),
            "{with_compensate}"
        );

        let with_deadline = rejected(
            &["msg.send"],
            json!({"msg.send": {"kind": "irreversible", "confirm_within_ms": 1000}}),
        );
        assert!(
            with_deadline.contains("cannot declare confirm_within_ms"),
            "{with_deadline}"
        );
    }

    #[test]
    fn unknown_kind_and_unknown_entry_keys_are_refused() {
        let kind = serde_json::from_value::<AppletContract>(json!({
            "version": 1,
            "capabilities": ["fs.write"],
            "effects": ["fs.write"],
            "reversibility": {"fs.write": {"kind": "sometimes"}}
        }));
        assert!(kind.is_err());

        let key = serde_json::from_value::<AppletContract>(json!({
            "version": 1,
            "capabilities": ["fs.write"],
            "effects": ["fs.write"],
            "reversibility": {"fs.write": {"kind": "irreversible", "note": "x"}}
        }));
        assert!(key.is_err());
    }

    #[test]
    fn irreversible_effects_lists_only_irreversible_in_declared_order() {
        let contract = parse(
            &["a.write", "b.send", "c.read", "d.send"],
            json!({
                "b.send": {"kind": "irreversible"},
                "a.write": {"kind": "reversible", "compensate": "a.restore"},
                "d.send": {"kind": "irreversible"}
            }),
        )
        .unwrap();
        assert_eq!(irreversible_effects(&contract), vec!["b.send", "d.send"]);
    }

    fn steps_contract() -> (AppletContract, AppletContract, AppletContract) {
        let writer = parse(
            &["fs.write"],
            json!({"fs.write": {"kind": "reversible", "compensate": "fs.restore"}}),
        )
        .unwrap();
        let network = parse(
            &["net.up"],
            json!({"net.up": {"kind": "confirmable", "confirm_within_ms": 120000}}),
        )
        .unwrap();
        let sender = parse(&["msg.send"], json!({"msg.send": {"kind": "irreversible"}})).unwrap();
        (writer, network, sender)
    }

    #[test]
    fn plan_runs_reversible_compensations_in_reverse_and_skips_unapplied_steps() {
        let (writer, network, sender) = steps_contract();
        let first = vec!["fs.write".to_string()];
        let second = vec!["net.up".to_string()];
        let third = vec!["fs.write".to_string()];
        // A step that declares an irreversible effect but did not perform it.
        let unapplied: Vec<String> = Vec::new();
        let steps = [
            AppliedStep {
                applet: "file.one",
                contract: &writer,
                performed_effects: &first,
            },
            AppliedStep {
                applet: "net.bring_up",
                contract: &network,
                performed_effects: &second,
            },
            AppliedStep {
                applet: "file.two",
                contract: &writer,
                performed_effects: &third,
            },
            AppliedStep {
                applet: "msg.skipped",
                contract: &sender,
                performed_effects: &unapplied,
            },
        ];
        let plan = compensation_plan(&steps);
        assert_eq!(plan.blocked, None);
        assert_eq!(
            plan.compensations,
            vec![
                PlannedCompensation {
                    step_index: 2,
                    applet: "file.two".into(),
                    effect: "fs.write".into(),
                    compensate: "fs.restore".into(),
                },
                PlannedCompensation {
                    step_index: 0,
                    applet: "file.one".into(),
                    effect: "fs.write".into(),
                    compensate: "fs.restore".into(),
                },
            ]
        );
        assert_eq!(
            plan.platform_reverts,
            vec![PlannedPlatformRevert {
                step_index: 1,
                applet: "net.bring_up".into(),
                effect: "net.up".into(),
                confirm_within_ms: 120000,
            }]
        );
    }

    #[test]
    fn plan_stops_at_irreversible_step_and_leaves_earlier_steps_alone() {
        let (writer, _network, sender) = steps_contract();
        let first = vec!["fs.write".to_string()];
        let second = vec!["msg.send".to_string()];
        let third = vec!["fs.write".to_string()];
        let steps = [
            AppliedStep {
                applet: "file.one",
                contract: &writer,
                performed_effects: &first,
            },
            AppliedStep {
                applet: "msg.notify",
                contract: &sender,
                performed_effects: &second,
            },
            AppliedStep {
                applet: "file.two",
                contract: &writer,
                performed_effects: &third,
            },
        ];
        let plan = compensation_plan(&steps);
        assert_eq!(
            plan.compensations
                .iter()
                .map(|c| c.step_index)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(
            plan.blocked,
            Some(RollbackBlock {
                step_index: 1,
                applet: "msg.notify".into(),
                effect: "msg.send".into(),
                reason: RollbackBlockReason::Irreversible,
            })
        );
    }

    #[test]
    fn plan_stops_at_undeclared_effect() {
        let (writer, _network, _sender) = steps_contract();
        let undeclared = parse(&["gpu.run"], json!({})).unwrap();
        let first = vec!["fs.write".to_string()];
        let second = vec!["gpu.run".to_string()];
        let steps = [
            AppliedStep {
                applet: "file.one",
                contract: &writer,
                performed_effects: &first,
            },
            AppliedStep {
                applet: "gpu.job",
                contract: &undeclared,
                performed_effects: &second,
            },
        ];
        let plan = compensation_plan(&steps);
        assert!(plan.compensations.is_empty());
        assert_eq!(
            plan.blocked,
            Some(RollbackBlock {
                step_index: 1,
                applet: "gpu.job".into(),
                effect: "gpu.run".into(),
                reason: RollbackBlockReason::Undeclared,
            })
        );
    }

    #[test]
    fn plan_compensates_multiple_effects_of_one_step_in_reverse() {
        let contract = parse(
            &["a.write", "b.write"],
            json!({
                "a.write": {"kind": "reversible", "compensate": "a.restore"},
                "b.write": {"kind": "reversible", "compensate": "b.restore"}
            }),
        )
        .unwrap();
        let performed = vec!["a.write".to_string(), "b.write".to_string()];
        let steps = [AppliedStep {
            applet: "both.write",
            contract: &contract,
            performed_effects: &performed,
        }];
        let plan = compensation_plan(&steps);
        assert_eq!(plan.blocked, None);
        let order: Vec<&str> = plan
            .compensations
            .iter()
            .map(|c| c.compensate.as_str())
            .collect();
        assert_eq!(order, vec!["b.restore", "a.restore"]);
    }

    #[test]
    fn plan_for_no_steps_is_empty() {
        let plan = compensation_plan(&[]);
        assert_eq!(plan, CompensationPlan::default());
    }
}

#[cfg(test)]
mod reconciler_contract_tests {
    use super::*;
    use serde_json::{json, Value};

    fn reconciler_source(effects: &[&str], reconciler: Value) -> Value {
        json!({
            "version": 1,
            "capabilities": effects,
            "effects": effects,
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {"mode": {"type": "text"}},
                "required": ["mode"]
            },
            "reconciler": reconciler,
        })
    }

    fn parse(effects: &[&str], reconciler: Value) -> Result<AppletContract> {
        let contract: AppletContract =
            serde_json::from_value(reconciler_source(effects, reconciler))?;
        contract.validate()?;
        Ok(contract)
    }

    fn rejected(effects: &[&str], reconciler: Value) -> String {
        match parse(effects, reconciler) {
            Ok(_) => panic!("reconciler contract should have been refused"),
            Err(error) => error.to_string(),
        }
    }

    fn state_only() -> Value {
        json!({"observe": "sys.observe", "apply": "sys.apply"})
    }

    #[test]
    fn reconciler_is_absent_by_default_and_not_serialized() {
        let contract: AppletContract = serde_json::from_value(json!({"version": 1})).unwrap();
        contract.validate().unwrap();
        assert!(contract.reconciler.is_none());
        let serialized = serde_json::to_value(&contract).unwrap();
        assert!(serialized.get("reconciler").is_none());
    }

    #[test]
    fn reconciler_round_trips_with_optional_operations_omitted() {
        let mut reconciler = state_only();
        reconciler["state"] = json!({"type": "record", "encoding": "json",
            "fields": {"mode": {"type": "text"}}, "required": ["mode"]});
        let contract = parse(&["sys.apply"], reconciler).unwrap();
        let declared = contract.reconciler.as_ref().unwrap();
        assert_eq!(declared.observe, "sys.observe");
        assert_eq!(declared.apply, "sys.apply");
        assert_eq!(declared.diff, None);
        assert_eq!(declared.verify, None);
        let serialized = serde_json::to_value(&contract).unwrap();
        assert!(serialized["reconciler"].get("diff").is_none());
        assert!(serialized["reconciler"].get("verify").is_none());
        let reparsed: AppletContract = serde_json::from_value(serialized).unwrap();
        assert_eq!(reparsed, contract);
    }

    #[test]
    fn observe_and_apply_are_required() {
        let without_observe: Result<AppletContract, _> = serde_json::from_value(reconciler_source(
            &["sys.apply"],
            json!({"apply": "sys.apply", "state": {"type": "text", "encoding": "raw"}}),
        ));
        assert!(without_observe.is_err());
        let without_apply: Result<AppletContract, _> = serde_json::from_value(reconciler_source(
            &["sys.apply"],
            json!({"observe": "sys.observe", "state": {"type": "text", "encoding": "raw"}}),
        ));
        assert!(without_apply.is_err());
    }

    #[test]
    fn operation_names_must_be_namespaced_applet_names() {
        let mut reconciler = state_only();
        reconciler["observe"] = json!("observe");
        reconciler["state"] = json!({"type": "text", "encoding": "raw"});
        let message = rejected(&["sys.apply"], reconciler);
        assert!(message.contains("namespaced applet name"), "{message}");
    }

    #[test]
    fn a_reconciler_must_declare_an_effect() {
        let mut reconciler = state_only();
        reconciler["state"] = json!({"type": "text", "encoding": "raw"});
        let message = rejected(&[], reconciler);
        assert!(message.contains("at least one effect"), "{message}");
    }

    #[test]
    fn observe_cannot_name_the_applet_itself() {
        let mut reconciler = state_only();
        reconciler["state"] = json!({"type": "text", "encoding": "raw"});
        let contract = parse(&["sys.apply"], reconciler).unwrap();
        let declared = contract.reconciler.as_ref().unwrap();
        declared.validate_not_self_referential("sys.apply").unwrap();
        let error = declared
            .validate_not_self_referential("sys.observe")
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("must not name the applet itself"));
    }

    #[test]
    fn reconciler_refuses_unknown_keys() {
        let result: Result<AppletContract, _> = serde_json::from_value(reconciler_source(
            &["sys.apply"],
            json!({
                "observe": "sys.observe",
                "apply": "sys.apply",
                "state": {"type": "text", "encoding": "raw"},
                "rollback": "sys.undo"
            }),
        ));
        assert!(result.is_err());
    }

    #[test]
    fn then_edge_checks_declared_stdout_against_a_typed_stdin() {
        let producer: AppletContract = serde_json::from_value(json!({
            "version":1,
            "output":{
                "type":"record","encoding":"json",
                "fields":{"count":{"type":"integer"}},"required":["count"]
            }
        }))
        .unwrap();
        let text_input: ValueSchema = serde_json::from_value(json!({"type":"text"})).unwrap();
        let bytes_input: ValueSchema = serde_json::from_value(json!({"type":"bytes"})).unwrap();
        let record_input: ValueSchema = serde_json::from_value(json!({
            "type":"record",
            "fields":{"count":{"type":"integer"}},"required":["count"]
        }))
        .unwrap();

        assert!(!producer.then_edge_accepts(&text_input));
        assert!(producer.then_edge_accepts(&bytes_input));
        assert!(producer.then_edge_accepts(&record_input));

        let undeclared: AppletContract = serde_json::from_value(json!({"version":1})).unwrap();
        assert!(undeclared.then_edge_accepts(&text_input));
    }
}
