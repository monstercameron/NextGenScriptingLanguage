use crate::ast::{InputType, Invocation, Value};
use crate::bundled_manifests;
pub use crate::contracts::{
    AppletBackend, AppletContract, AppletEnvironment, AppletOutput, AppletPort, AppletPorts,
    Capability, Effect, EffectCertainty, Lifecycle, Outcome, OutcomeKind, OutcomeSpec,
    OutputEncoding, OutputSchema, OutputType, PortDelivery, ProgramModule, RemoteAuthSource,
    RemoteEndpointConfig, Sensitivity, StdioContract, StdioDisposition, StringPattern, ValueSchema,
};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::any::{Any, TypeId};
use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const OPEN_OBJECT_NONEMPTY_WHITESPACE_PATTERN: &str =
    r"^[\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]*$";

/// A declarative description of an applet. Argument nodes produce argv elements
/// directly; no shell is involved in expanding a manifest.
#[derive(Debug, Clone, Serialize)]
pub struct Manifest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<ManifestExample>,
    pub binary: String,
    /// Expected SHA-256 (64 lowercase or uppercase hexadecimal characters) of
    /// the resolved applet executable. Verified at launch, with or without a
    /// capability policy; a mismatch refuses the launch. This narrows, but
    /// cannot eliminate, replacement races between hashing and `exec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
    pub builtin: Option<Builtin>,
    pub accepts_stdin: bool,
    pub cacheable: bool,
    /// Relative dependency paths whose contents participate in cache identity.
    /// The runtime resolves these against the invocation working directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cache_dependencies: Vec<String>,
    /// A failed attempt may already have caused an external effect, such as billing.
    #[serde(skip_serializing_if = "is_false")]
    pub uncertain_on_failure: bool,
    /// The output stream replays from its first byte on every start, so a restarted
    /// listener may skip the bytes it already committed. Live event sources omit this.
    #[serde(skip_serializing_if = "is_false")]
    pub replayable_stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    contract: Option<AppletContract>,
    /// The gated build feature this applet needs, when its backend alone does not say so.
    /// Remote-backed applets need `remote` whether or not they declare it.
    #[serde(skip_serializing_if = "Option::is_none")]
    build_feature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdio: Option<StdioContract>,
    /// Optional abstract cross-distro capability provided by this manifest (#330).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provides: Option<String>,
    /// Optional host-matching rules selecting this manifest for `provides` (#330).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    when: Option<CapabilityWhen>,
    /// Canonical source path for file-loaded manifests; embedded manifests
    /// have no origin. This runtime identity is excluded from serialization.
    #[serde(skip)]
    origin: Option<PathBuf>,
    pub phrases: Vec<String>,
    parameters: BTreeMap<String, ParameterSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parameter_alternatives: Vec<ParameterAlternatives>,
    arguments: Vec<ArgumentNode>,
}

/// A runnable `.program` excerpt and the value its applet call should return.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestExample {
    pub program: String,
    pub expected_output: serde_json::Value,
}

fn is_zero_i32(value: &i32) -> bool {
    *value == 0
}

/// Declarative host-selection predicate for a capability-providing manifest (#330).
/// Every specified field must match (logical AND); `None`/empty fields match any host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapabilityWhen {
    /// Matches `os-release` `ID`, `ID_LIKE`, or normalized distro family (ASCII case-insensitive).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub os_id: Vec<String>,
    /// Matches normalized distro family (`arch`, `debian`, `fedora`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distro_family: Option<String>,
    /// Matches normalized package manager (`pacman`, `apt`, `snap`, `dnf`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<String>,
    /// Matches normalized service manager (`systemd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_manager: Option<String>,
    /// Matches normalized audio stack (`pipewire`, `pulseaudio`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_stack: Option<String>,
    /// Matches normalized display server (`hyprland`, `wayland`, `x11`).
    /// `wayland` also matches `hyprland`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_server: Option<String>,
    /// Matches normalized notification daemon (`mako`, `swaync`, `gnome`, `notify_send`).
    /// Accepts hyphenated `notify-send` as equivalent to `notify_send`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notification_daemon: Option<String>,
    /// Executable basenames that must all be present in the profile's `available_binaries`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub binaries: Vec<String>,
    /// Explicit tie-breaking priority (higher wins). Defaults to 0.
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub priority: i32,
}

impl CapabilityWhen {
    /// Returns true when no host constraints are set (priority alone does not constrain).
    pub fn is_empty(&self) -> bool {
        self.os_id.is_empty()
            && self.distro_family.is_none()
            && self.package_manager.is_none()
            && self.service_manager.is_none()
            && self.audio_stack.is_none()
            && self.display_server.is_none()
            && self.notification_daemon.is_none()
            && self.binaries.is_empty()
    }

    /// Counts how many host constraints this predicate enforces, used for tie-breaking.
    pub fn specificity(&self) -> usize {
        usize::from(!self.os_id.is_empty())
            + usize::from(self.distro_family.is_some())
            + usize::from(self.package_manager.is_some())
            + usize::from(self.service_manager.is_some())
            + usize::from(self.audio_stack.is_some())
            + usize::from(self.display_server.is_some())
            + usize::from(self.notification_daemon.is_some())
            + self.binaries.len()
    }

    fn validate(&self, manifest_name: &str) -> Result<()> {
        let check_token = |field: &str, value: &str| -> Result<()> {
            if value.trim().is_empty() || value.contains(['\0', '\n', '\r']) {
                bail!(
                    "manifest {manifest_name:?} has invalid when.{field} value {value:?}; must be nonempty single-line text"
                );
            }
            Ok(())
        };
        for id in &self.os_id {
            check_token("os_id", id)?;
        }
        if let Some(value) = &self.distro_family {
            check_token("distro_family", value)?;
        }
        if let Some(value) = &self.package_manager {
            check_token("package_manager", value)?;
        }
        if let Some(value) = &self.service_manager {
            check_token("service_manager", value)?;
        }
        if let Some(value) = &self.audio_stack {
            check_token("audio_stack", value)?;
        }
        if let Some(value) = &self.display_server {
            check_token("display_server", value)?;
        }
        if let Some(value) = &self.notification_daemon {
            check_token("notification_daemon", value)?;
        }
        for bin in &self.binaries {
            check_token("binaries", bin)?;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Evaluates every constraint in `self` against `profile`.
    /// Returns `Ok(())` on match, or `Err(reasons)` describing each unmet predicate.
    pub fn matches_profile(
        &self,
        profile: &crate::sysfacts::HostCapabilityProfile,
    ) -> std::result::Result<(), Vec<String>> {
        let mut mismatches = Vec::new();
        if !self.os_id.is_empty() && !self.os_id.iter().any(|id| profile.supports_os_id(id)) {
            mismatches.push(format!(
                "os_id {:?} does not match {:?}",
                profile.os_id.as_deref().unwrap_or("unknown"),
                self.os_id
            ));
        }
        if let Some(want) = &self.distro_family {
            let actual = profile.distro_family.as_str();
            if profile.distro_family == crate::sysfacts::DistroFamily::Unknown
                || !actual.eq_ignore_ascii_case(want)
            {
                mismatches.push(format!("distro_family={actual} (want {want})"));
            }
        }
        if let Some(want) = &self.package_manager {
            let actual = profile.package_manager.as_str();
            if !actual.eq_ignore_ascii_case(want) {
                mismatches.push(format!("package_manager={actual} (want {want})"));
            }
        }
        if let Some(want) = &self.service_manager {
            let actual = profile.service_manager.as_str();
            if !actual.eq_ignore_ascii_case(want) {
                mismatches.push(format!("service_manager={actual} (want {want})"));
            }
        }
        if let Some(want) = &self.audio_stack {
            let actual = profile.audio_stack.as_str();
            if !actual.eq_ignore_ascii_case(want) {
                mismatches.push(format!("audio_stack={actual} (want {want})"));
            }
        }
        if let Some(want) = &self.display_server {
            let actual = profile.display_server;
            let matched = actual.as_str().eq_ignore_ascii_case(want)
                || (want.eq_ignore_ascii_case("wayland")
                    && actual == crate::sysfacts::DisplayServer::Hyprland);
            if !matched {
                mismatches.push(format!("display_server={} (want {want})", actual.as_str()));
            }
        }
        if let Some(want) = &self.notification_daemon {
            let normalized_want = want.replace('-', "_");
            let actual = profile.notification_daemon.as_str();
            if !actual.eq_ignore_ascii_case(&normalized_want) {
                mismatches.push(format!("notification_daemon={actual} (want {want})"));
            }
        }
        for bin in &self.binaries {
            if !profile.has_binary(bin) {
                mismatches.push(format!("missing binary {bin:?}"));
            }
        }
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(mismatches)
        }
    }
}

/// One mapping rule connecting an abstract capability name to a concrete applet (#330).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityProviderRule {
    pub capability: String,
    pub applet: String,
    #[serde(default)]
    pub when: CapabilityWhen,
}

/// Declarative map from abstract cross-distro capability names to concrete applets (#330).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityProviderMap {
    rules: BTreeMap<String, Vec<CapabilityProviderRule>>,
}

impl Default for CapabilityProviderMap {
    fn default() -> Self {
        Self::default_cross_distro()
    }
}

impl CapabilityProviderMap {
    /// Creates an empty provider map.
    pub fn new() -> Self {
        Self {
            rules: BTreeMap::new(),
        }
    }

    /// Returns the built-in cross-distro capability mappings for Arch/Omarchy and
    /// Ubuntu/Debian backed by the repository's existing concrete applets.
    pub fn default_cross_distro() -> Self {
        let mut map = Self::new();
        for cap in ["package.ensure", "package.install"] {
            map.register(
                cap,
                "pkg.ensure",
                CapabilityWhen {
                    distro_family: Some("arch".into()),
                    package_manager: Some("pacman".into()),
                    priority: 10,
                    ..CapabilityWhen::default()
                },
            );
            map.register(
                cap,
                "apt.ensure",
                CapabilityWhen {
                    distro_family: Some("debian".into()),
                    package_manager: Some("apt".into()),
                    priority: 10,
                    ..CapabilityWhen::default()
                },
            );
            map.register(
                cap,
                "snap.ensure",
                CapabilityWhen {
                    distro_family: Some("debian".into()),
                    package_manager: Some("snap".into()),
                    priority: 5,
                    ..CapabilityWhen::default()
                },
            );
        }
        map.register(
            "package.list",
            "pkg.list",
            CapabilityWhen {
                distro_family: Some("arch".into()),
                package_manager: Some("pacman".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.list",
            "dpkg.list",
            CapabilityWhen {
                distro_family: Some("debian".into()),
                package_manager: Some("apt".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.list",
            "snap.list",
            CapabilityWhen {
                distro_family: Some("debian".into()),
                package_manager: Some("snap".into()),
                priority: 5,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.query",
            "pkg.info",
            CapabilityWhen {
                distro_family: Some("arch".into()),
                package_manager: Some("pacman".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.query",
            "apt.policy",
            CapabilityWhen {
                distro_family: Some("debian".into()),
                package_manager: Some("apt".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.upgrade_plan",
            "pkg.upgrade_plan",
            CapabilityWhen {
                distro_family: Some("arch".into()),
                package_manager: Some("pacman".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.upgrade_plan",
            "snap.refresh_plan",
            CapabilityWhen {
                distro_family: Some("debian".into()),
                package_manager: Some("snap".into()),
                priority: 5,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "package.autoremove",
            "apt.autoremove",
            CapabilityWhen {
                distro_family: Some("debian".into()),
                package_manager: Some("apt".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );

        let systemd_when = CapabilityWhen {
            service_manager: Some("systemd".into()),
            priority: 10,
            ..CapabilityWhen::default()
        };
        for (cap, applet) in [
            ("service.ensure", "systemd.ensure"),
            ("service.state", "systemd.unit_state"),
            ("service.status", "systemd.unit_state"),
            ("service.reload", "systemd.reload"),
            ("service.restart", "systemd.try_restart"),
            ("service.daemon_reload", "systemd.daemon_reload"),
            ("service.list_failed", "systemd.list_failed"),
            ("service.enable", "systemd.user.enable"),
            ("service.disable", "systemd.user.disable"),
            ("service.start", "systemd.user.start"),
            ("service.stop", "systemd.user.stop"),
        ] {
            map.register(cap, applet, systemd_when.clone());
        }

        map.register(
            "audio.volume.osd",
            "osd.volume",
            CapabilityWhen {
                audio_stack: Some("pipewire".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );

        let hypr_when = CapabilityWhen {
            display_server: Some("hyprland".into()),
            priority: 10,
            ..CapabilityWhen::default()
        };
        for (cap, applet) in [
            ("display.monitors", "hypr.monitors"),
            ("display.workspaces", "hypr.workspaces"),
            ("display.clients", "hypr.clients"),
            ("display.active_window", "hypr.activewindow"),
        ] {
            map.register(cap, applet, hypr_when.clone());
        }

        for daemon in ["mako", "swaync", "gnome", "notify_send"] {
            map.register(
                "notification.send",
                "notify.send",
                CapabilityWhen {
                    notification_daemon: Some(daemon.into()),
                    priority: 10,
                    ..CapabilityWhen::default()
                },
            );
        }
        map.register(
            "notification.dismiss",
            "notify.dismiss",
            CapabilityWhen {
                notification_daemon: Some("mako".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map.register(
            "notification.restore",
            "notify.restore",
            CapabilityWhen {
                notification_daemon: Some("mako".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
        map
    }

    /// Registers a single provider rule.
    pub fn register(
        &mut self,
        capability: impl Into<String>,
        applet: impl Into<String>,
        when: CapabilityWhen,
    ) {
        let capability = capability.into();
        let rule = CapabilityProviderRule {
            capability: capability.clone(),
            applet: applet.into(),
            when,
        };
        self.rules.entry(capability).or_default().push(rule);
    }

    /// Fluent builder wrapper around [`Self::register`].
    pub fn with_rule(
        mut self,
        capability: impl Into<String>,
        applet: impl Into<String>,
        when: CapabilityWhen,
    ) -> Self {
        self.register(capability, applet, when);
        self
    }

    /// Returns all rules registered for `capability`.
    pub fn rules_for(&self, capability: &str) -> &[CapabilityProviderRule] {
        self.rules.get(capability).map_or(&[], Vec::as_slice)
    }

    /// Iterates over every capability name present in this map in sorted order.
    pub fn capabilities(&self) -> impl Iterator<Item = &str> {
        self.rules.keys().map(String::as_str)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Resolves `capability` to a concrete applet name for `profile` with deterministic
    /// tie-breaking by `(priority, specificity)` descending.
    pub fn resolve_name(
        &self,
        capability: &str,
        profile: &crate::sysfacts::HostCapabilityProfile,
    ) -> Result<CapabilitySelection> {
        let rules = self.rules_for(capability);
        if rules.is_empty() {
            bail!("unknown capability {capability:?}");
        }
        let mut matched: Vec<(&CapabilityProviderRule, usize)> = Vec::new();
        let mut rejected: Vec<String> = Vec::new();
        for rule in rules {
            match rule.when.matches_profile(profile) {
                Ok(()) => matched.push((rule, rule.when.specificity())),
                Err(reasons) => rejected.push(format!("{} ({})", rule.applet, reasons.join("; "))),
            }
        }
        if matched.is_empty() {
            bail!(
                "unsupported platform for capability {capability:?} on {}: no candidate matched [{}]",
                profile_summary(profile),
                rejected.join(", ")
            );
        }
        matched.sort_by(|(a, a_spec), (b, b_spec)| {
            std::cmp::Reverse(a.when.priority)
                .cmp(&std::cmp::Reverse(b.when.priority))
                .then_with(|| std::cmp::Reverse(*a_spec).cmp(&std::cmp::Reverse(*b_spec)))
                .then_with(|| a.applet.cmp(&b.applet))
        });
        let (best, best_spec) = matched[0];
        let tied: Vec<&str> = matched
            .iter()
            .filter(|(rule, spec)| rule.when.priority == best.when.priority && *spec == best_spec)
            .map(|(rule, _)| rule.applet.as_str())
            .collect();
        if tied.len() > 1 {
            bail!(
                "ambiguous capability {capability:?} on {}: tied candidates [{}] (priority={}, specificity={best_spec})",
                profile_summary(profile),
                tied.join(", "),
                best.when.priority
            );
        }
        Ok(CapabilitySelection {
            capability: capability.to_string(),
            applet: best.applet.clone(),
            reason: format!(
                "selected {} for {capability} on {} (priority={}, specificity={best_spec})",
                best.applet,
                profile_summary(profile),
                best.when.priority
            ),
            candidates_considered: rules.iter().map(|rule| rule.applet.clone()).collect(),
        })
    }
}

/// How a capability/name lookup resolved to a concrete manifest (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionSource {
    DirectName,
    ManifestProvides,
    ProviderMap,
}

#[cfg(not(target_arch = "wasm32"))]
/// Result of resolving a capability name against a [`CapabilityProviderMap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySelection {
    pub capability: String,
    pub applet: String,
    pub reason: String,
    pub candidates_considered: Vec<String>,
}

#[cfg(not(target_arch = "wasm32"))]
/// Detailed resolution result returned by [`Registry::resolve_for_profile_explained`].
#[derive(Debug, Clone)]
pub struct CapabilityResolution<'a> {
    pub requested: String,
    pub manifest: &'a Manifest,
    pub reason: String,
    pub source: ResolutionSource,
    pub candidates_considered: Vec<String>,
}

#[cfg(not(target_arch = "wasm32"))]
fn profile_summary(profile: &crate::sysfacts::HostCapabilityProfile) -> String {
    format!(
        "distro_family={}, package_manager={}, service_manager={}, audio_stack={}, display_server={}, notification_daemon={}",
        profile.distro_family.as_str(),
        profile.package_manager.as_str(),
        profile.service_manager.as_str(),
        profile.audio_stack.as_str(),
        profile.display_server.as_str(),
        profile.notification_daemon.as_str(),
    )
}

/// An invocation is valid if at least one branch can match. References whose
/// value is not known during checking remain possible until runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParameterAlternatives {
    message: String,
    any_of: Vec<Vec<ParameterPredicate>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "test", rename_all = "snake_case", deny_unknown_fields)]
enum ParameterPredicate {
    Present {
        parameter: String,
    },
    Absent {
        parameter: String,
    },
    Nonempty {
        parameter: String,
    },
    PositiveInteger {
        parameter: String,
    },
    NonnegativeInteger {
        parameter: String,
    },
    NonzeroInteger {
        parameter: String,
    },
    NegativeInteger {
        parameter: String,
    },
    Boolean {
        parameter: String,
        value: bool,
    },
    StringNotEquals {
        parameter: String,
        value: String,
    },
    NumberRange {
        parameter: String,
        minimum: i64,
        maximum: i64,
    },
    NumberRangeByRepresentation {
        parameter: String,
        based_on: String,
        representation: NumberRepresentation,
        minimum: i64,
        maximum: i64,
    },
}

/// Numeric JSON representation as consumed by applets: integer JSON numbers
/// use the integer path, while fractional numbers use the floating-point path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NumberRepresentation {
    Integer,
    Float,
}

impl ParameterPredicate {
    fn parameter(&self) -> &str {
        match self {
            Self::Present { parameter }
            | Self::Absent { parameter }
            | Self::Nonempty { parameter }
            | Self::PositiveInteger { parameter }
            | Self::NonnegativeInteger { parameter }
            | Self::NonzeroInteger { parameter }
            | Self::NegativeInteger { parameter }
            | Self::Boolean { parameter, .. }
            | Self::StringNotEquals { parameter, .. }
            | Self::NumberRange { parameter, .. }
            | Self::NumberRangeByRepresentation { parameter, .. } => parameter,
        }
    }

    fn json_schema(&self) -> serde_json::Value {
        let parameter = self.parameter();
        match self {
            Self::Present { .. } => serde_json::json!({"required": [parameter]}),
            Self::Absent { .. } => serde_json::json!({"not": {"required": [parameter]}}),
            Self::Nonempty { .. } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "string", "minLength": 1}}})
            }
            Self::PositiveInteger { .. } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "integer", "exclusiveMinimum": 0}}})
            }
            Self::NonnegativeInteger { .. } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "integer", "minimum": 0}}})
            }
            Self::NonzeroInteger { .. } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "integer", "not": {"const": 0}}}})
            }
            Self::NegativeInteger { .. } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "integer", "exclusiveMaximum": 0}}})
            }
            Self::Boolean { value, .. } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "boolean", "const": value}}})
            }
            Self::StringNotEquals { value, .. } => {
                serde_json::json!({"properties": {(parameter): {"not": {"const": value}}}})
            }
            Self::NumberRange {
                minimum, maximum, ..
            } => {
                serde_json::json!({"required": [parameter], "properties": {(parameter): {"type": "number", "minimum": minimum, "maximum": maximum}}})
            }
            Self::NumberRangeByRepresentation {
                based_on,
                representation,
                minimum,
                maximum,
                ..
            } => {
                // JSON Schema's `integer` type is mathematical, not a JSON
                // number's parsed representation. Keep this as an explicit
                // extension rather than projecting an inaccurate constraint.
                serde_json::json!({
                    "required": [parameter, based_on],
                    "x-number-range-by-representation": {
                        "parameter": parameter,
                        "based_on": based_on,
                        "representation": representation,
                        "minimum": minimum,
                        "maximum": maximum
                    }
                })
            }
        }
    }

    /// None means that a reference makes the predicate undecidable statically.
    fn matches<V: Borrow<Value>>(&self, values: &BTreeMap<String, V>) -> Option<bool> {
        let value = values.get(self.parameter()).map(Borrow::borrow);
        match self {
            Self::Present { .. } => Some(value.is_some()),
            Self::Absent { .. } => Some(value.is_none()),
            _ if matches!(value, Some(Value::Reference(_))) => None,
            Self::Nonempty { .. } => {
                Some(matches!(value, Some(Value::String(text)) if !text.is_empty()))
            }
            Self::PositiveInteger { .. } => Some(
                value
                    .and_then(exact_integer_value)
                    .is_some_and(|number| number > 0),
            ),
            Self::NonnegativeInteger { .. } => Some(
                value
                    .and_then(exact_integer_value)
                    .is_some_and(|number| number >= 0),
            ),
            Self::NonzeroInteger { .. } => Some(
                value
                    .and_then(exact_integer_value)
                    .is_some_and(|number| number != 0),
            ),
            Self::NegativeInteger { .. } => Some(
                value
                    .and_then(exact_integer_value)
                    .is_some_and(|number| number < 0),
            ),
            Self::Boolean {
                value: expected, ..
            } => Some(matches!(value, Some(Value::Bool(actual)) if actual == expected)),
            Self::StringNotEquals {
                value: expected, ..
            } => Some(match value {
                None => true,
                Some(Value::String(actual)) => actual != expected,
                _ => false,
            }),
            Self::NumberRange {
                minimum, maximum, ..
            } => Some(match value {
                Some(Value::Integer(value)) => value >= minimum && value <= maximum,
                Some(Value::Number(value)) if value.is_i64() => value
                    .as_i64()
                    .is_some_and(|value| value >= *minimum && value <= *maximum),
                Some(Value::Number(value)) if value.is_u64() => {
                    value.as_u64().is_some_and(|value| {
                        i128::from(value) >= i128::from(*minimum)
                            && i128::from(value) <= i128::from(*maximum)
                    })
                }
                Some(Value::Number(value)) => value.as_f64().is_some_and(|value| {
                    value.is_finite() && value >= *minimum as f64 && value <= *maximum as f64
                }),
                _ => false,
            }),
            Self::NumberRangeByRepresentation {
                based_on,
                representation,
                minimum,
                maximum,
                ..
            } => {
                let Some(source) = values.get(based_on).map(Borrow::borrow) else {
                    return Some(false);
                };
                let source_representation = match source {
                    Value::Reference(_) => return None,
                    Value::Integer(_) => NumberRepresentation::Integer,
                    Value::Number(number) if number.is_i64() || number.is_u64() => {
                        NumberRepresentation::Integer
                    }
                    Value::Number(_) => NumberRepresentation::Float,
                    _ => return Some(false),
                };
                if source_representation != *representation {
                    return Some(false);
                }
                Some(match value {
                    Some(Value::Integer(value)) => value >= minimum && value <= maximum,
                    Some(Value::Number(value)) if value.is_i64() => value
                        .as_i64()
                        .is_some_and(|value| value >= *minimum && value <= *maximum),
                    Some(Value::Number(value)) if value.is_u64() => {
                        value.as_u64().is_some_and(|value| {
                            i128::from(value) >= i128::from(*minimum)
                                && i128::from(value) <= i128::from(*maximum)
                        })
                    }
                    Some(Value::Number(value)) => value.as_f64().is_some_and(|value| {
                        value.is_finite() && value >= *minimum as f64 && value <= *maximum as f64
                    }),
                    _ => false,
                })
            }
        }
    }
}

/// Preserve exact integer values across the signed and unsigned JSON ranges.
/// Fractional JSON numbers deliberately remain unmatched.
fn exact_integer_value(value: &Value) -> Option<i128> {
    match value {
        Value::Integer(value) => Some(i128::from(*value)),
        Value::Number(value) => value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from)),
        _ => None,
    }
}

fn is_exact_integer_number(value: &serde_json::Number) -> bool {
    value.as_i64().is_some() || value.as_u64().is_some()
}
/// A cacheable manifest declares an effect that can change external state.
#[derive(Debug)]
pub struct CacheableEffectConflict {
    pub effect: String,
}

impl CacheableEffectConflict {
    pub const CODE: &'static str = "cacheable_effect_conflict";
}

impl std::fmt::Display for CacheableEffectConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: cacheable applet declares non-read effect {:?}",
            Self::CODE,
            self.effect
        )
    }
}
impl std::error::Error for CacheableEffectConflict {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Builtin {
    Cd,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// ECMAScript-compatible character class for the Unicode White_Space values
/// treated as whitespace by Rust's `str::trim`.
const RUST_TRIM_WHITESPACE_PATTERN: &str =
    r"^[\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]*$";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "RawParameter")]
struct ParameterSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    kind: ParameterType,
    item_type: Option<ParameterType>,
    /// Optional recursive value constraint for JSON parameters. Unlike the
    /// legacy parameter type, this can describe nested closed records and
    /// structural unions without narrowing the parameter's transport type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema: Option<ParameterSchema>,
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    enum_values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pattern: Option<StringPattern>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    min_items: Option<usize>,
    /// Inclusive lower bound for integer and number parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minimum: Option<serde_json::Number>,
    /// Inclusive upper bound for integer and number parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    maximum: Option<serde_json::Number>,
    /// Minimum Unicode scalar values in a string parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_length: Option<usize>,
    /// Require non-whitespace text for a string parameter.
    #[serde(default, skip_serializing_if = "is_false")]
    nonempty: bool,
    /// For string lists: the first item's first word must be one of these
    /// (compared ASCII case-insensitively). Empty means no restriction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allow_first_token: Vec<String>,
    /// For string lists: the first item's first word must not be one of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deny_first_token: Vec<String>,
    /// For string lists: every item must be safe to pass to a tool that reads
    /// options and `;`-separated command batches. Items starting with `-` are
    /// refused unless they are plain numbers, and separators or control bytes
    /// are refused everywhere.
    #[serde(default, skip_serializing_if = "is_false")]
    forbid_option_items: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fields: Option<BTreeMap<String, ParameterFieldSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    additional_properties: Option<Box<ParameterFieldSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_properties: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_properties: Option<usize>,
}

impl From<RawParameter> for ParameterSpec {
    fn from(raw: RawParameter) -> Self {
        Self {
            description: raw.description,
            kind: raw.kind,
            item_type: raw.items,
            schema: raw.schema,
            enum_values: raw.enum_values,
            pattern: raw.pattern,
            required: raw.required,
            min_items: raw.min_items,
            minimum: raw.minimum,
            maximum: raw.maximum,
            min_length: raw.min_length,
            nonempty: raw.nonempty,
            allow_first_token: raw.allow_first_token,
            deny_first_token: raw.deny_first_token,
            forbid_option_items: raw.forbid_option_items,
            fields: raw.fields,
            additional_properties: raw.additional_properties,
            min_properties: raw.min_properties,
            max_properties: raw.max_properties,
        }
    }
}

/// Recursive validation schema for structured JSON parameters. `one_of`
/// models alternatives such as tagged actions and mutually exclusive tests.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParameterSchema {
    #[serde(rename = "type")]
    kind: ParameterType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    items: Option<Box<ParameterSchema>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_items: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_items: Option<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    fields: BTreeMap<String, ParameterSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    required: Vec<String>,
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    enum_values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    one_of: Vec<ParameterSchema>,
}

impl ParameterSchema {
    fn json_schema(&self) -> serde_json::Value {
        let base = match self.kind {
            ParameterType::Json => serde_json::json!({}),
            ParameterType::String => {
                let mut value = serde_json::json!({"type":"string"});
                if let Some(choices) = &self.enum_values {
                    value["enum"] = serde_json::json!(choices);
                }
                value
            }
            ParameterType::Path => {
                serde_json::json!({
                    "type":"string",
                    "format":"path",
                    "minLength":1,
                    "pattern":"^[^\\u0000]+$"
                })
            }
            ParameterType::Integer => serde_json::json!({
                "type":"integer",
                "minimum":i64::MIN,
                "maximum":i64::MAX
            }),
            ParameterType::UnsignedInteger => serde_json::json!({
                "type":"integer",
                "minimum":0,
                "maximum":usize::MAX as u64
            }),
            ParameterType::Number => serde_json::json!({"type":"number"}),
            ParameterType::Boolean => serde_json::json!({"type":"boolean"}),
            ParameterType::Record => {
                let properties = self
                    .fields
                    .iter()
                    .map(|(name, schema)| (name.clone(), schema.json_schema()))
                    .collect::<serde_json::Map<_, _>>();
                serde_json::json!({"type":"object","properties":properties,"required":self.required,"additionalProperties":!self.one_of.is_empty()})
            }
            ParameterType::List => {
                let mut schema = serde_json::json!({"type":"array","items":self.items.as_deref().expect("list schema validated").json_schema()});
                if let Some(minimum) = self.min_items {
                    schema["minItems"] = minimum.into();
                }
                if let Some(maximum) = self.max_items {
                    schema["maxItems"] = maximum.into();
                }
                schema
            }
            ParameterType::Scalar => serde_json::json!({}),
        };
        if self.one_of.is_empty() {
            base
        } else if self.kind == ParameterType::Json {
            serde_json::json!({"oneOf":self.one_of.iter().map(Self::json_schema).collect::<Vec<_>>()})
        } else {
            serde_json::json!({"allOf":[base,{"oneOf":self.one_of.iter().map(Self::json_schema).collect::<Vec<_>>()}]})
        }
    }

    fn validate_schema(&self, path: &str) -> Result<()> {
        match self.kind {
            ParameterType::List => {
                if self.items.is_none() || !self.fields.is_empty() || !self.required.is_empty() {
                    bail!("{path}: list schemas require items and cannot declare fields");
                }
                if self
                    .min_items
                    .zip(self.max_items)
                    .is_some_and(|(minimum, maximum)| minimum > maximum)
                {
                    bail!("{path}: min_items cannot exceed max_items");
                }
            }
            ParameterType::Record => {
                if self.items.is_some() || self.min_items.is_some() || self.max_items.is_some() {
                    bail!("{path}: record schemas cannot declare list constraints");
                }
                let mut seen = BTreeSet::new();
                for name in &self.required {
                    if !self.fields.contains_key(name) || !seen.insert(name) {
                        bail!("{path}: required fields must be declared once in fields");
                    }
                }
            }
            ParameterType::String => {
                if self.items.is_some()
                    || self.min_items.is_some()
                    || self.max_items.is_some()
                    || !self.fields.is_empty()
                    || !self.required.is_empty()
                {
                    bail!("{path}: string schemas cannot declare items or fields");
                }
                if self.enum_values.as_ref().is_some_and(Vec::is_empty) {
                    bail!("{path}: string enums must not be empty");
                }
                if self.enum_values.as_ref().is_some_and(|values| {
                    values.iter().collect::<BTreeSet<_>>().len() != values.len()
                }) {
                    bail!("{path}: string enums cannot contain duplicates");
                }
            }
            ParameterType::Path
            | ParameterType::Integer
            | ParameterType::UnsignedInteger
            | ParameterType::Number
            | ParameterType::Boolean
            | ParameterType::Json => {
                if self.items.is_some()
                    || self.min_items.is_some()
                    || self.max_items.is_some()
                    || !self.fields.is_empty()
                    || !self.required.is_empty()
                    || self.enum_values.is_some()
                {
                    bail!(
                        "{path}: {} schemas cannot declare items, fields, or enums",
                        self.kind
                    );
                }
            }
            ParameterType::Scalar => bail!("{path}: scalar is not valid in a JSON schema"),
        }
        if self.kind != ParameterType::String && self.enum_values.is_some() {
            bail!("{path}: enum constraints apply only to string schemas");
        }
        if let Some(item) = &self.items {
            item.validate_schema(&format!("{path}[]"))?;
        }
        for (name, schema) in &self.fields {
            if name.is_empty() {
                bail!("{path}: field names must be nonempty");
            }
            schema.validate_schema(&format!("{path}.{name}"))?;
        }
        for (index, schema) in self.one_of.iter().enumerate() {
            schema.validate_schema(&format!("{path}.one_of[{index}]"))?;
        }
        if self.one_of.len() == 1 {
            bail!("{path}: one_of requires at least two variants");
        }
        if !self.one_of.is_empty()
            && !matches!(self.kind, ParameterType::Json | ParameterType::Record)
        {
            bail!("{path}: one_of applies only to JSON or record schemas");
        }
        Ok(())
    }

    fn validate_value(
        &self,
        value: &Value,
        path: &str,
        allow_references: bool,
        bindings: &BTreeMap<String, InputType>,
    ) -> Result<()> {
        if allow_references {
            if let Value::Reference(reference) = value {
                let kind = bindings.get(reference).copied().unwrap_or(InputType::Text);
                if kind == InputType::Never {
                    return Ok(());
                }
                let accepts = match self.kind {
                    ParameterType::Json => true,
                    ParameterType::String | ParameterType::Path => kind == InputType::Text,
                    ParameterType::Integer => kind == InputType::Integer,
                    ParameterType::Number => matches!(
                        kind,
                        InputType::Integer | InputType::UnsignedInteger | InputType::Usize
                    ),
                    ParameterType::UnsignedInteger => matches!(
                        kind,
                        InputType::Integer | InputType::UnsignedInteger | InputType::Usize
                    ),
                    ParameterType::Boolean => kind == InputType::Boolean,
                    ParameterType::Record => kind == InputType::Json,
                    ParameterType::List => {
                        kind == InputType::Json
                            || kind == InputType::JsonList
                            || (kind == InputType::TextList
                                && self.items.as_deref().is_some_and(|item| {
                                    matches!(item.kind, ParameterType::String | ParameterType::Path)
                                }))
                            || (kind == InputType::IntegerList
                                && self.items.as_deref().is_some_and(|item| {
                                    matches!(
                                        item.kind,
                                        ParameterType::Integer | ParameterType::UnsignedInteger
                                    )
                                }))
                            || (matches!(
                                kind,
                                InputType::UnsignedIntegerList | InputType::UsizeList
                            ) && self
                                .items
                                .as_deref()
                                .is_some_and(|item| item.kind == ParameterType::UnsignedInteger))
                    }
                    ParameterType::Scalar => false,
                };
                if accepts {
                    return Ok(());
                }
                bail!("{path} reference {reference:?} has incompatible type {kind}");
            }
        }
        match (self.kind, value) {
            (
                ParameterType::Json,
                Value::String(_)
                | Value::Integer(_)
                | Value::Number(_)
                | Value::Bool(_)
                | Value::List(_)
                | Value::Record(_)
                | Value::Null,
            ) => {}
            (ParameterType::String, Value::String(text)) => {
                if let Some(choices) = &self.enum_values {
                    if !choices.contains(text) {
                        bail!("{path} must be one of {choices:?}");
                    }
                }
            }
            (ParameterType::Path, Value::String(text))
                if !text.is_empty() && !text.contains('\0') => {}
            (ParameterType::Integer, Value::Integer(_))
            | (ParameterType::Boolean, Value::Bool(_)) => {}
            (ParameterType::Number, Value::Integer(_) | Value::Number(_)) => {}
            (ParameterType::UnsignedInteger, Value::Integer(value))
                if *value >= 0 && *value as u64 <= usize::MAX as u64 => {}
            (ParameterType::UnsignedInteger, Value::Number(value))
                if value
                    .as_u64()
                    .is_some_and(|value| value <= usize::MAX as u64) => {}
            (ParameterType::Record, Value::Record(fields)) => {
                for name in &self.required {
                    if !fields.contains_key(name) {
                        bail!("{path} is missing required field {name:?}");
                    }
                }
                for (name, value) in fields {
                    if let Some(schema) = self.fields.get(name) {
                        schema.validate_value(
                            value,
                            &format!("{path}.{name}"),
                            allow_references,
                            bindings,
                        )?;
                    } else if self.one_of.is_empty() {
                        bail!("{path} contains undeclared field {name:?}");
                    }
                }
            }
            (ParameterType::List, Value::List(items)) => {
                if let Some(minimum) = self.min_items {
                    if items.len() < minimum {
                        bail!("{path} requires at least {minimum} item(s)");
                    }
                }
                if let Some(maximum) = self.max_items {
                    if items.len() > maximum {
                        bail!("{path} allows at most {maximum} item(s)");
                    }
                }
                let schema = self
                    .items
                    .as_deref()
                    .ok_or_else(|| anyhow!("{path}: list schema is missing items"))?;
                for (index, value) in items.iter().enumerate() {
                    schema.validate_value(
                        value,
                        &format!("{path}[{index}]"),
                        allow_references,
                        bindings,
                    )?;
                }
            }
            _ => bail!("{path} has the wrong value type for {:?}", self.kind),
        }
        if !self.one_of.is_empty() {
            let mut matches = 0;
            for schema in &self.one_of {
                if schema
                    .validate_value(value, path, allow_references, bindings)
                    .is_ok()
                {
                    matches += 1;
                }
            }
            let deferred = allow_references && contains_parameter_reference(value);
            if matches == 0 || (!deferred && matches != 1) {
                bail!("{path} must match exactly one schema variant");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "RawParameterField")]
struct ParameterFieldSpec {
    kind: ParameterType,
    required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fields: Option<BTreeMap<String, ParameterFieldSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    additional_properties: Option<Box<ParameterFieldSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_properties: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_properties: Option<usize>,
    #[serde(default, skip_serializing_if = "is_false")]
    nonempty: bool,
}

impl From<RawParameterField> for ParameterFieldSpec {
    fn from(raw: RawParameterField) -> Self {
        Self {
            kind: raw.kind,
            required: raw.required,
            fields: raw.fields,
            additional_properties: raw.additional_properties,
            min_properties: raw.min_properties,
            max_properties: raw.max_properties,
            nonempty: raw.nonempty,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum ParameterType {
    String,
    Path,
    Integer,
    #[serde(rename = "unsigned_integer")]
    UnsignedInteger,
    Number,
    Boolean,
    List,
    Json,
    Record,
    Scalar,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ArgumentNode {
    Literal {
        literal: String,
    },
    Parameter {
        parameter: String,
    },
    Spread {
        spread: String,
    },
    JsonParameter {
        json_parameter: String,
    },
    JsonArguments,
    /// A literal prefix followed by one path-like parameter, rendered as one
    /// argument. The value must be an absolute path free of address
    /// metacharacters (see `check_prefixed_path`), so the prefix chooses the
    /// address family and the parameter cannot change it.
    PrefixedParameter {
        prefix: String,
        parameter: String,
    },
    WhenPresent {
        when_present: String,
        append: Vec<ArgumentNode>,
    },
}

/// Loaded manifest catalog. `resolve` accepts either a canonical name or phrase.
#[derive(Clone, Default)]
pub struct Registry {
    data: Arc<RegistryData>,
}

#[derive(Default)]
struct RegistryData {
    // Shared between a registry and its detached copies: the parsed manifests and their names
    // are immutable once a registry is built, so a copy shares them and copies only the rest.
    manifests: Arc<Manifests>,
    names: Arc<BTreeMap<String, usize>>,
    module_root: Option<PathBuf>,
    loaded_file_fingerprint: Option<Vec<(OsString, PathBuf, [u8; 32])>>,
    scope_identity: Option<String>,
    host_state: Arc<Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>>,
}

/// The manifests of one registry, in resolution order. A file load or an extension
/// keeps them parsed. A bundled registry shares the immutable build-time index and
/// parses each entry into its own cell on first use, with origin under `root`.
/// An overlay registry reuses bundled entries for byte-matching files and parses
/// only extra or modified manifests from disk.
#[derive(Clone)]
enum Manifests {
    Parsed(Vec<Manifest>),
    Bundled {
        index: &'static bundled_manifests::BundledIndex,
        root: PathBuf,
        /// Parsed value or fail-closed verification/parse error, checked on first use.
        /// The cells live with this root so neither parsed origins nor verification
        /// results can leak across registries for different manifest directories.
        cells: Vec<OnceLock<std::result::Result<Manifest, String>>>,
    },
    Overlay {
        index: &'static bundled_manifests::BundledIndex,
        root: PathBuf,
        /// Active entries in sorted filename order (matching `Registry::load`).
        entries: Vec<OverlayEntry>,
        /// True when every entry in `index` is active at its exact index position,
        /// allowing direct `index.lookup` without populating a `BTreeMap`.
        exact_bundled: bool,
    },
}

#[derive(Clone)]
enum OverlayEntry {
    /// Verified against the bundled index at load time; body inflates lazily on first use.
    BundledVerified {
        bundled_index: usize,
        cell: OnceLock<std::result::Result<Manifest, String>>,
    },
    /// Filename matches a bundled entry; trust, size, and SHA-256 verification (and body
    /// inflation or disk override parse) are deferred until first use (`ManifestCheck::Lazy`).
    /// The boolean records whether the cached manifest came from the bundled index (`true`)
    /// or fell back to parsing a modified disk file (`false`).
    BundledLazy {
        bundled_index: usize,
        cell: OnceLock<std::result::Result<(Manifest, bool), String>>,
    },
    /// Extra or modified user manifest parsed and validated from disk.
    Custom(Manifest),
}

/// Freshness rule used for the default manifest directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestCheck {
    /// File names at load time; each file's content when its manifest is first used. A
    /// changed file then fails closed: the registry never switches to disk content
    /// after it has handed manifests out, so preflight and execution see the same set.
    Lazy,
    /// Every file's content at load time. A mismatch fails closed with the same
    /// diagnostic used by `Lazy` on first use.
    Full,
}

impl ManifestCheck {
    /// `check` compares the whole directory; every other command checks lazily.
    pub fn for_command(command: &str) -> Self {
        if command == "check" {
            Self::Full
        } else {
            Self::Lazy
        }
    }
}

impl Default for Manifests {
    fn default() -> Self {
        Self::Parsed(Vec::new())
    }
}

// Check the opened object, not an earlier path lookup. Unix opens are nonblocking
// so a FIFO substituted during a lookup is refused without hanging. Bundled files
// also reject symlinks and reparse points; explicit sources retain symlink support.
fn open_regular_manifest(path: &Path, nofollow: bool) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            libc::O_NONBLOCK | libc::O_CLOEXEC | if nofollow { libc::O_NOFOLLOW } else { 0 },
        );
    }
    #[cfg(windows)]
    if nofollow {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(any(unix, windows)))]
    if nofollow && fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "manifest is a symbolic link",
        ));
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "manifest is not a regular file",
        ));
    }
    #[cfg(windows)]
    if nofollow && crate::platform::windows::is_reparse(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "manifest is a reparse point",
        ));
    }
    Ok(file)
}

/// Read a trusted manifest through its already-verified canonical path: open
/// without following a trailing link, re-verify ownership/mode/links/ACLs on
/// the opened descriptor (`fstat` plus descriptor ACL/ACE checks), then read
/// with a growth check. The descriptor re-check narrows the race between the
/// path-side trust verification and this read, but a replacement after the
/// final byte is still read remains possible; see SECURITY.md.
#[cfg(not(target_arch = "wasm32"))]
fn read_trusted_manifest_file(path: &Path, label: &str) -> Result<String> {
    let file = open_regular_manifest(path, true)
        .with_context(|| format!("reading {label} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("reading {label} metadata {}", path.display()))?;
    crate::security::verify_trusted_fd(
        path,
        &file,
        &metadata,
        crate::security::TrustedInputKind::File,
        label,
    )?;
    let size = metadata.len();
    let limit = size
        .checked_add(1)
        .ok_or_else(|| anyhow!("{label} {} is too large", path.display()))?;
    let mut raw = String::new();
    file.take(limit)
        .read_to_string(&mut raw)
        .with_context(|| format!("reading {label} {}", path.display()))?;
    if raw.len() as u64 != size {
        bail!("{label} {} changed while being read", path.display());
    }
    Ok(raw)
}

/// Read a trusted manifest through its already-verified canonical path into
/// `buffer`, enforcing descriptor trust checks and a bounded growth check,
/// and return `(size, sha256)`. Reusing `buffer` avoids per-file allocation
/// when scanning a directory overlay.
#[cfg(not(target_arch = "wasm32"))]
fn read_trusted_manifest_bytes_into(
    path: &Path,
    label: &str,
    buffer: &mut Vec<u8>,
) -> Result<(u64, [u8; 32])> {
    let file = open_regular_manifest(path, true)
        .with_context(|| format!("reading {label} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("reading {label} metadata {}", path.display()))?;
    crate::security::verify_trusted_fd(
        path,
        &file,
        &metadata,
        crate::security::TrustedInputKind::File,
        label,
    )?;
    let size = metadata.len();
    let limit = size
        .checked_add(1)
        .ok_or_else(|| anyhow!("{label} {} is too large", path.display()))?;
    buffer.clear();
    if let Ok(capacity) = usize::try_from(size) {
        buffer.reserve(capacity);
    }
    file.take(limit)
        .read_to_end(buffer)
        .with_context(|| format!("reading {label} {}", path.display()))?;
    if buffer.len() as u64 != size {
        bail!("{label} {} changed while being read", path.display());
    }
    let digest: [u8; 32] = Sha256::digest(&*buffer).into();
    Ok((size, digest))
}

/// Hash exactly `size` bytes, reading at most one extra byte to detect growth.
#[doc(hidden)]
pub fn fingerprint_exact(reader: &mut impl Read, size: u64) -> std::io::Result<[u8; 32]> {
    let limit = size.checked_add(1).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "manifest is too large")
    })?;
    let mut limited = reader.take(limit);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    let mut total = 0u64;
    loop {
        let count = limited.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        hasher.update(&buffer[..count]);
    }
    if total != size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "manifest changed while being read",
        ));
    }
    Ok(hasher.finalize().into())
}

/// Whether the file for a bundled entry is still a plain file with indexed content.
fn entry_matches(root: &Path, entry: &bundled_manifests::BundledEntry) -> bool {
    let Ok(mut file) = open_regular_manifest(&root.join(entry.file()), true) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.len() == entry.bytes())
    {
        return false;
    }
    fingerprint_exact(&mut file, entry.bytes()).is_ok_and(|digest| entry.sha256_matches(&digest))
}

#[cfg(not(target_arch = "wasm32"))]
fn load_overlay_entry_from_disk(
    root: &Path,
    index: &'static bundled_manifests::BundledIndex,
    bundled_index: usize,
) -> Result<(Manifest, bool)> {
    let entry = &index.entries()[bundled_index];
    let origin = root.join(entry.file());
    crate::security::verify_trusted_file_in_verified_dir(root, &origin, "manifest")
        .with_context(|| format!("trusting manifest {}", origin.display()))?;
    let mut buffer = Vec::new();
    let (size, digest) = read_trusted_manifest_bytes_into(&origin, "manifest", &mut buffer)?;
    if size == entry.bytes() && entry.sha256_matches(&digest) {
        let mut manifest = parse_manifest(index.body(bundled_index)?)
            .with_context(|| format!("invalid bundled manifest {}", entry.file()))?;
        manifest.origin = Some(origin);
        return Ok((manifest, true));
    }
    let raw = std::str::from_utf8(&buffer)
        .with_context(|| format!("reading manifest {}", origin.display()))?;
    let mut manifest =
        parse_manifest(raw).with_context(|| format!("invalid manifest {}", origin.display()))?;
    manifest.origin = Some(origin);
    Ok((manifest, false))
}

#[cfg(target_arch = "wasm32")]
fn load_overlay_entry_from_disk(
    root: &Path,
    _index: &'static bundled_manifests::BundledIndex,
    _bundled_index: usize,
) -> Result<(Manifest, bool)> {
    bail!(
        "trusted manifest loading is unavailable on wasm, refusing {}",
        root.display()
    );
}

fn overlay_entry_name<'a>(
    index: &'static bundled_manifests::BundledIndex,
    entry: &'a OverlayEntry,
) -> &'a str {
    match entry {
        OverlayEntry::BundledVerified { bundled_index, .. } => {
            index.entries()[*bundled_index].name()
        }
        OverlayEntry::BundledLazy {
            bundled_index,
            cell,
        } => match cell.get() {
            Some(Ok((manifest, _))) => manifest.name.as_str(),
            _ => index.entries()[*bundled_index].name(),
        },
        OverlayEntry::Custom(manifest) => manifest.name.as_str(),
    }
}

fn insert_overlay_keys(
    names: &mut BTreeMap<String, usize>,
    index: &'static bundled_manifests::BundledIndex,
    entries: &[OverlayEntry],
    slot: usize,
    canonical_name: &str,
    phrases: &[&str],
) -> Result<()> {
    for key in std::iter::once(canonical_name).chain(phrases.iter().copied()) {
        if let Some(previous) = names.insert(key.to_owned(), slot) {
            let previous_name = overlay_entry_name(index, &entries[previous]);
            bail!(
                "duplicate manifest name or phrase {key:?} (used by {previous_name:?} and {canonical_name:?})"
            );
        }
    }
    Ok(())
}

fn populate_overlay_names(
    names: &mut BTreeMap<String, usize>,
    index: &'static bundled_manifests::BundledIndex,
    entries: &[OverlayEntry],
) -> Result<()> {
    for (slot, entry) in entries.iter().enumerate() {
        match entry {
            OverlayEntry::BundledVerified { bundled_index, .. }
            | OverlayEntry::BundledLazy { bundled_index, .. } => {
                let bundled = &index.entries()[*bundled_index];
                insert_overlay_keys(
                    names,
                    index,
                    entries,
                    slot,
                    bundled.name(),
                    bundled.phrases(),
                )?;
            }
            OverlayEntry::Custom(manifest) => {
                let phrases: Vec<&str> = manifest.phrases.iter().map(String::as_str).collect();
                insert_overlay_keys(names, index, entries, slot, &manifest.name, &phrases)?;
            }
        }
    }
    Ok(())
}

fn manifest_mismatch_message(root: &Path, entry: &bundled_manifests::BundledEntry) -> String {
    format!(
        "manifest {} in {} differs from the bundled copy; pass --manifest-dir {} to load edited manifests as files",
        entry.file(),
        root.display(),
        root.display()
    )
}

impl Manifests {
    fn len(&self) -> usize {
        match self {
            Self::Parsed(list) => list.len(),
            Self::Bundled { index, .. } => index.entries().len(),
            Self::Overlay { entries, .. } => entries.len(),
        }
    }

    fn get(&self, position: usize) -> Result<&Manifest> {
        match self {
            Self::Parsed(list) => list
                .get(position)
                .ok_or_else(|| anyhow!("manifest {position} is out of range")),
            Self::Bundled { index, root, cells } => {
                let cell = cells
                    .get(position)
                    .ok_or_else(|| anyhow!("manifest {position} is out of range"))?;
                let entry = &index.entries()[position];
                cell.get_or_init(|| {
                    let load = || -> Result<Manifest> {
                        if !entry_matches(root, entry) {
                            bail!(manifest_mismatch_message(root, entry));
                        }
                        let mut manifest =
                            parse_manifest(index.body(position)?).with_context(|| {
                                format!("invalid bundled manifest {}", entry.file())
                            })?;
                        manifest.origin = Some(root.join(entry.file()));
                        Ok(manifest)
                    };
                    load().map_err(|error| format!("{error:#}"))
                })
                .as_ref()
                .map_err(|message| anyhow!("{message}"))
            }
            Self::Overlay {
                index,
                root,
                entries,
                ..
            } => {
                let entry = entries
                    .get(position)
                    .ok_or_else(|| anyhow!("manifest {position} is out of range"))?;
                match entry {
                    OverlayEntry::BundledVerified {
                        bundled_index,
                        cell,
                    } => {
                        let bundled = &index.entries()[*bundled_index];
                        cell.get_or_init(|| {
                            let load = || -> Result<Manifest> {
                                let mut manifest = parse_manifest(index.body(*bundled_index)?)
                                    .with_context(|| {
                                        format!("invalid bundled manifest {}", bundled.file())
                                    })?;
                                manifest.origin = Some(root.join(bundled.file()));
                                Ok(manifest)
                            };
                            load().map_err(|error| format!("{error:#}"))
                        })
                        .as_ref()
                        .map_err(|message| anyhow!("{message}"))
                    }
                    OverlayEntry::BundledLazy {
                        bundled_index,
                        cell,
                    } => cell
                        .get_or_init(|| {
                            load_overlay_entry_from_disk(root, index, *bundled_index)
                                .map_err(|error| format!("{error:#}"))
                        })
                        .as_ref()
                        .map(|(manifest, _)| manifest)
                        .map_err(|message| anyhow!("{message}")),
                    OverlayEntry::Custom(manifest) => Ok(manifest),
                }
            }
        }
    }

    fn all(&self) -> Result<Vec<&Manifest>> {
        (0..self.len()).map(|position| self.get(position)).collect()
    }

    fn to_parsed(&self) -> Result<Vec<Manifest>> {
        self.all()?
            .into_iter()
            .map(|manifest| Ok(manifest.clone()))
            .collect()
    }
}

/// Gated build features a manifest may declare. Each names a Cargo feature.
const KNOWN_BUILD_FEATURES: &[&str] = &["desktop", "remote"];

const MANIFEST_CATALOG_FORMAT: &str = "execute.manifest-catalog";
const MANIFEST_CATALOG_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifestCatalog<'a> {
    format: String,
    version: u32,
    #[serde(borrow)]
    manifests: Vec<&'a RawValue>,
}

impl Registry {
    /// Missing optional catalogs do not prevent direct executable calls.
    /// Explicit catalog paths should use `load` so configuration mistakes fail.
    pub fn load_optional(path: &Path) -> Result<Self> {
        match fs::metadata(path) {
            Ok(_) => Self::load(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => {
                Err(error).with_context(|| format!("reading manifest path {}", path.display()))
            }
        }
    }

    pub fn resolve_call(&self, call: &Invocation) -> Result<&Manifest> {
        if !call.direct {
            return self.resolve(&call.operation);
        }
        if call.operation.is_empty() || call.operation.contains('\0') {
            bail!("executable name must be nonempty and cannot contain a NUL byte");
        }
        static DIRECT: OnceLock<Manifest> = OnceLock::new();
        Ok(DIRECT.get_or_init(|| Manifest {
            name: "direct executable".into(),
            description: None,
            examples: Vec::new(),
            binary: "".into(),
            binary_sha256: None,
            builtin: None,
            accepts_stdin: true,
            cacheable: false,
            cache_dependencies: Vec::new(),
            uncertain_on_failure: false,
            replayable_stream: false,
            contract: None,
            stdio: None,
            provides: None,
            when: None,
            origin: None,
            build_feature: None,
            phrases: Vec::new(),
            parameters: BTreeMap::from([(
                "arguments".into(),
                ParameterSpec {
                    description: None,
                    kind: ParameterType::List,
                    item_type: Some(ParameterType::Scalar),
                    schema: None,
                    enum_values: None,
                    pattern: None,
                    required: false,
                    min_items: None,
                    minimum: None,
                    maximum: None,
                    min_length: None,
                    nonempty: false,
                    allow_first_token: Vec::new(),
                    deny_first_token: Vec::new(),
                    forbid_option_items: false,
                    fields: None,
                    additional_properties: None,
                    min_properties: None,
                    max_properties: None,
                },
            )]),
            parameter_alternatives: Vec::new(),
            arguments: vec![ArgumentNode::WhenPresent {
                when_present: "arguments".into(),
                append: vec![ArgumentNode::Spread {
                    spread: "arguments".into(),
                }],
            }],
        }))
    }

    /// Load one JSON manifest file or all `.json` files in a directory. The
    /// manifest directory (or the single file's parent module root) and every
    /// manifest file must pass the trusted-input ownership and writability
    /// gate, including writable-ancestor, hardlink and setuid checks.
    /// Directory scans list the verified canonical directory (not the
    /// caller-supplied alias) and refuse embedded symlinked or reparse-point
    /// entries outright: a link would let an untrusted target decide what runs
    /// under a trusted name. An explicitly named single file or catalog may
    /// name a symlink alias; the alias is resolved and the canonical target
    /// passes the same gate before anything is read. Every entry is verified
    /// before it is read, and the read re-verifies the opened descriptor, but
    /// a replacement after the final check remains a race; see SECURITY.md.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load(path: &Path) -> Result<Self> {
        // Each entry records whether it is a plain file. Directory symlinks
        // are resolved through canonicalization and verified at their target;
        // embedded file symlinks are refused below, before anything is read.
        let mut canonical_dir = None;
        let paths = if path.is_dir() {
            let canonical = fs::canonicalize(path)
                .with_context(|| format!("canonicalizing manifest root {}", path.display()))?;
            crate::security::verify_trusted_input_dir(&canonical, "manifest directory")
                .with_context(|| format!("trusting manifest directory {}", path.display()))?;
            // The one canonical value that passed the gate is the directory
            // that is listed, the parent every entry is joined to, and the
            // module root. Canonicalizing a second time could name a different
            // directory if the alias was swapped in between.
            canonical_dir = Some(canonical.clone());
            // List the verified canonical directory so the entries match the
            // directory that passed the gate, not a swapped alias.
            let mut entries = fs::read_dir(&canonical)
                .with_context(|| format!("reading manifest directory {}", path.display()))?
                .map(|entry| {
                    entry.map(|e| {
                        let plain = e.file_type().is_ok_and(|kind| kind.is_file());
                        (e.path(), plain)
                    })
                })
                .collect::<std::io::Result<Vec<_>>>()?;
            entries.retain(|(p, _)| p.extension().is_some_and(|ext| ext == "json"));
            entries.sort();
            entries
        } else {
            // An explicit file may be a symlink alias to a trusted target
            // (stow-style layouts); resolve it and verify the target below.
            // Directory scans keep refusing embedded links outright.
            let origin = fs::canonicalize(path)
                .with_context(|| format!("canonicalizing manifest {}", path.display()))?;
            vec![(origin, false)]
        };
        if paths.is_empty() {
            bail!("no JSON manifests found in {}", path.display());
        }

        let module_root = Some(match &canonical_dir {
            // Already verified above as the manifest directory.
            Some(root) => root.clone(),
            None => {
                let root = paths[0]
                    .0
                    .parent()
                    .ok_or_else(|| anyhow!("manifest path has no parent directory"))?
                    .to_path_buf();
                crate::security::verify_trusted_input_dir(&root, "module root")
                    .with_context(|| format!("trusting module root {}", root.display()))?;
                root
            }
        });
        let mut data = RegistryData {
            module_root,
            ..RegistryData::default()
        };
        let mut fingerprint = Vec::with_capacity(paths.len());
        let bundled_index = if canonical_dir.is_some() {
            bundled_manifests::index().ok()
        } else {
            None
        };
        let mut exact_bundled_so_far =
            bundled_index.is_some_and(|idx| paths.len() == idx.entries().len());
        let mut overlay_entries: Vec<OverlayEntry> = Vec::with_capacity(paths.len());
        let mut overlay_names: BTreeMap<String, usize> = BTreeMap::new();
        let mut bundled_count = 0usize;
        let mut buffer: Vec<u8> = Vec::new();
        for (path, plain) in paths {
            if !plain {
                if fs::symlink_metadata(&path)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    bail!(
                        "manifest {} is a symbolic link; symlinked manifests are refused, pass the real file",
                        path.display()
                    );
                }
                #[cfg(windows)]
                if fs::symlink_metadata(&path)
                    .is_ok_and(|metadata| crate::platform::windows::is_reparse(&metadata))
                {
                    bail!(
                        "manifest {} is a reparse point; pass the real file",
                        path.display()
                    );
                }
            }
            // Resolve the trust origin first and verify it before reading any
            // content through it; the read then re-verifies the descriptor.
            let origin = match (&canonical_dir, path.file_name(), plain) {
                (Some(root), Some(name), true) => root.join(name),
                _ => path.clone(),
            };
            match (&canonical_dir, plain) {
                // A plain entry of the verified directory: its ancestors are
                // the directory and the directory's ancestors, which the gate
                // above already walked. Only the file itself is new.
                (Some(root), true) => {
                    crate::security::verify_trusted_file_in_verified_dir(root, &origin, "manifest")
                }
                _ => crate::security::verify_trusted_input_file(&origin, "manifest"),
            }
            .with_context(|| format!("trusting manifest {}", path.display()))?;
            let (size, digest) = read_trusted_manifest_bytes_into(&origin, "manifest", &mut buffer)
                .with_context(|| format!("reading manifest {}", path.display()))?;
            let file_name = path.file_name().unwrap_or_default().to_owned();
            let bundled_match = bundled_index.and_then(|idx| {
                let name = file_name.to_str()?;
                let pos = idx.lookup_file(name)?;
                let entry = &idx.entries()[pos];
                (size == entry.bytes() && entry.sha256_matches(&digest)).then_some((idx, pos))
            });
            fingerprint.push((file_name, origin.clone(), digest));
            if let Some((idx, pos)) = bundled_match {
                let slot = overlay_entries.len();
                if exact_bundled_so_far && pos == slot {
                    overlay_entries.push(OverlayEntry::BundledVerified {
                        bundled_index: pos,
                        cell: OnceLock::new(),
                    });
                    bundled_count += 1;
                    continue;
                }
                if exact_bundled_so_far {
                    populate_overlay_names(&mut overlay_names, idx, &overlay_entries)?;
                    exact_bundled_so_far = false;
                }
                let entry = &idx.entries()[pos];
                insert_overlay_keys(
                    &mut overlay_names,
                    idx,
                    &overlay_entries,
                    slot,
                    entry.name(),
                    entry.phrases(),
                )?;
                overlay_entries.push(OverlayEntry::BundledVerified {
                    bundled_index: pos,
                    cell: OnceLock::new(),
                });
                bundled_count += 1;
            } else {
                if exact_bundled_so_far {
                    if let Some(idx) = bundled_index {
                        populate_overlay_names(&mut overlay_names, idx, &overlay_entries)?;
                    }
                    exact_bundled_so_far = false;
                }
                let raw = std::str::from_utf8(&buffer)
                    .with_context(|| format!("reading manifest {}", path.display()))?;
                let mut manifest = parse_manifest(raw)
                    .with_context(|| format!("invalid manifest {}", path.display()))?;
                if manifest.execution_backend() == AppletBackend::ProgramModule
                    && data.module_root.is_none()
                {
                    bail!(
                        "invalid manifest {}: program_module manifests require a file-loaded registry with a module root",
                        path.display()
                    );
                }
                manifest.origin = Some(origin);
                if let Some(idx) = bundled_index {
                    let slot = overlay_entries.len();
                    let phrases: Vec<&str> = manifest.phrases.iter().map(String::as_str).collect();
                    insert_overlay_keys(
                        &mut overlay_names,
                        idx,
                        &overlay_entries,
                        slot,
                        &manifest.name,
                        &phrases,
                    )?;
                }
                overlay_entries.push(OverlayEntry::Custom(manifest));
            }
        }
        if bundled_count > 0 {
            let index =
                bundled_index.ok_or_else(|| anyhow!("bundled overlay requires a bundled index"))?;
            let root = canonical_dir
                .ok_or_else(|| anyhow!("bundled overlay requires a canonical directory"))?;
            data.manifests = Arc::new(Manifests::Overlay {
                index,
                root,
                entries: overlay_entries,
                exact_bundled: exact_bundled_so_far,
            });
            data.names = Arc::new(overlay_names);
        } else {
            let mut list: Vec<Manifest> = Vec::with_capacity(overlay_entries.len());
            let mut names = BTreeMap::new();
            for entry in overlay_entries {
                let OverlayEntry::Custom(manifest) = entry else {
                    unreachable!("bundled_count == 0 contains only custom entries");
                };
                let slot = list.len();
                for key in std::iter::once(&manifest.name).chain(manifest.phrases.iter()) {
                    if let Some(previous) = names.insert(key.clone(), slot) {
                        let previous_name = &list[previous].name;
                        bail!(
                            "duplicate manifest name or phrase {key:?} (used by {previous_name:?} and {:?})",
                            manifest.name
                        );
                    }
                }
                list.push(manifest);
            }
            data.manifests = Arc::new(Manifests::Parsed(list));
            data.names = Arc::new(names);
        }
        data.loaded_file_fingerprint = Some(fingerprint);
        Ok(Self {
            data: Arc::new(data),
        })
    }

    /// Load a manifest directory as an overlay over the compiled-in bundled index.
    ///
    /// With [`ManifestCheck::Full`] (or for a single file), every file is verified
    /// and fingerprinted immediately (delegating to [`Registry::load`]), reusing
    /// bundled entries for byte-matching files and parsing only extra or modified ones.
    ///
    /// With [`ManifestCheck::Lazy`], files whose names match bundled entries defer
    /// trust, size, and SHA-256 verification until first use; extra manifests are
    /// trusted, read, and parsed up front. A modified bundled-named file is parsed
    /// from disk on first use rather than trusting bundled bytes, and `loaded_file_fingerprint`
    /// returns `None` so callers never cache an unverified directory stamp.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_overlay(path: &Path, check: ManifestCheck) -> Result<Self> {
        if check == ManifestCheck::Full || !path.is_dir() {
            return Self::load(path);
        }
        let canonical = fs::canonicalize(path)
            .with_context(|| format!("canonicalizing manifest root {}", path.display()))?;
        crate::security::verify_trusted_input_dir(&canonical, "manifest directory")
            .with_context(|| format!("trusting manifest directory {}", path.display()))?;
        let mut raw_entries = fs::read_dir(&canonical)
            .with_context(|| format!("reading manifest directory {}", path.display()))?
            .map(|entry| {
                entry.map(|e| {
                    let plain = e.file_type().is_ok_and(|kind| kind.is_file());
                    (e.path(), plain)
                })
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        raw_entries.retain(|(p, _)| p.extension().is_some_and(|ext| ext == "json"));
        raw_entries.sort();
        if raw_entries.is_empty() {
            bail!("no JSON manifests found in {}", path.display());
        }

        let index = bundled_manifests::index()?;
        let mut exact_bundled_so_far = raw_entries.len() == index.entries().len();
        let mut entries: Vec<OverlayEntry> = Vec::with_capacity(raw_entries.len());
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        let mut bundled_count = 0usize;
        let mut buffer: Vec<u8> = Vec::new();
        for (entry_path, plain) in raw_entries {
            if !plain {
                if fs::symlink_metadata(&entry_path)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    bail!(
                        "manifest {} is a symbolic link; symlinked manifests are refused, pass the real file",
                        entry_path.display()
                    );
                }
                #[cfg(windows)]
                if fs::symlink_metadata(&entry_path)
                    .is_ok_and(|metadata| crate::platform::windows::is_reparse(&metadata))
                {
                    bail!(
                        "manifest {} is a reparse point; pass the real file",
                        entry_path.display()
                    );
                }
            }
            let file_name = entry_path.file_name().unwrap_or_default().to_owned();
            if let Some(pos) = file_name.to_str().and_then(|name| index.lookup_file(name)) {
                let slot = entries.len();
                if exact_bundled_so_far && pos == slot {
                    entries.push(OverlayEntry::BundledLazy {
                        bundled_index: pos,
                        cell: OnceLock::new(),
                    });
                    bundled_count += 1;
                    continue;
                }
                if exact_bundled_so_far {
                    populate_overlay_names(&mut names, index, &entries)?;
                    exact_bundled_so_far = false;
                }
                let bundled = &index.entries()[pos];
                let collides_with_existing = std::iter::once(bundled.name())
                    .chain(bundled.phrases().iter().copied())
                    .any(|key| names.contains_key(key));
                if collides_with_existing {
                    let (resolved, from_bundle) =
                        load_overlay_entry_from_disk(&canonical, index, pos)?;
                    if !from_bundle {
                        let phrases: Vec<&str> =
                            resolved.phrases.iter().map(String::as_str).collect();
                        insert_overlay_keys(
                            &mut names,
                            index,
                            &entries,
                            slot,
                            &resolved.name,
                            &phrases,
                        )?;
                        entries.push(OverlayEntry::Custom(resolved));
                        continue;
                    }
                    let cell = OnceLock::new();
                    let _ = cell.set(Ok((resolved, true)));
                    insert_overlay_keys(
                        &mut names,
                        index,
                        &entries,
                        slot,
                        bundled.name(),
                        bundled.phrases(),
                    )?;
                    entries.push(OverlayEntry::BundledLazy {
                        bundled_index: pos,
                        cell,
                    });
                    bundled_count += 1;
                    continue;
                }
                insert_overlay_keys(
                    &mut names,
                    index,
                    &entries,
                    slot,
                    bundled.name(),
                    bundled.phrases(),
                )?;
                entries.push(OverlayEntry::BundledLazy {
                    bundled_index: pos,
                    cell: OnceLock::new(),
                });
                bundled_count += 1;
                continue;
            }
            if exact_bundled_so_far {
                populate_overlay_names(&mut names, index, &entries)?;
                exact_bundled_so_far = false;
            }
            let origin = match (entry_path.file_name(), plain) {
                (Some(name), true) => canonical.join(name),
                _ => entry_path.clone(),
            };
            if plain {
                crate::security::verify_trusted_file_in_verified_dir(
                    &canonical, &origin, "manifest",
                )
            } else {
                crate::security::verify_trusted_input_file(&origin, "manifest")
            }
            .with_context(|| format!("trusting manifest {}", entry_path.display()))?;
            read_trusted_manifest_bytes_into(&origin, "manifest", &mut buffer)
                .with_context(|| format!("reading manifest {}", entry_path.display()))?;
            let raw = std::str::from_utf8(&buffer)
                .with_context(|| format!("reading manifest {}", entry_path.display()))?;
            let mut manifest = parse_manifest(raw)
                .with_context(|| format!("invalid manifest {}", entry_path.display()))?;
            manifest.origin = Some(origin);
            let slot = entries.len();
            // If an extra manifest collides with an unverified lazy bundled slot, verify that
            // single colliding slot right now so renamed overrides do not cause false conflicts
            // and genuine duplicates still fail immediately.
            let keys: Vec<String> = std::iter::once(manifest.name.clone())
                .chain(manifest.phrases.iter().cloned())
                .collect();
            for key in &keys {
                if let Some(&existing_slot) = names.get(key) {
                    let lazy_bundled_index = match &entries[existing_slot] {
                        OverlayEntry::BundledLazy {
                            bundled_index,
                            cell,
                        } if cell.get().is_none() => Some(*bundled_index),
                        _ => None,
                    };
                    if let Some(bundled_index) = lazy_bundled_index {
                        let (resolved, from_bundle) =
                            load_overlay_entry_from_disk(&canonical, index, bundled_index)?;
                        if !from_bundle {
                            let stale_entry = &index.entries()[bundled_index];
                            for stale_key in std::iter::once(stale_entry.name())
                                .chain(stale_entry.phrases().iter().copied())
                            {
                                if names.get(stale_key) == Some(&existing_slot) {
                                    names.remove(stale_key);
                                }
                            }
                            let new_phrases: Vec<String> = resolved.phrases.clone();
                            let new_name = resolved.name.clone();
                            entries[existing_slot] = OverlayEntry::Custom(resolved);
                            bundled_count -= 1;
                            let new_phrase_refs: Vec<&str> =
                                new_phrases.iter().map(String::as_str).collect();
                            insert_overlay_keys(
                                &mut names,
                                index,
                                &entries,
                                existing_slot,
                                &new_name,
                                &new_phrase_refs,
                            )?;
                        }
                    }
                }
            }
            let phrases: Vec<&str> = manifest.phrases.iter().map(String::as_str).collect();
            insert_overlay_keys(&mut names, index, &entries, slot, &manifest.name, &phrases)?;
            entries.push(OverlayEntry::Custom(manifest));
        }

        let manifests = if bundled_count > 0 {
            Manifests::Overlay {
                index,
                root: canonical.clone(),
                entries,
                exact_bundled: exact_bundled_so_far,
            }
        } else {
            let list = entries
                .into_iter()
                .map(|entry| match entry {
                    OverlayEntry::Custom(manifest) => manifest,
                    _ => unreachable!("bundled_count == 0 contains only custom entries"),
                })
                .collect();
            Manifests::Parsed(list)
        };
        Ok(Self {
            data: Arc::new(RegistryData {
                manifests: Arc::new(manifests),
                names: Arc::new(names),
                module_root: Some(canonical),
                loaded_file_fingerprint: None,
                ..RegistryData::default()
            }),
        })
    }

    /// Fail closed on wasm: without host ownership/permission checks,
    /// file-backed overlay loading is refused.
    #[cfg(target_arch = "wasm32")]
    pub fn load_overlay(path: &Path, _check: ManifestCheck) -> Result<Self> {
        bail!(
            "trusted manifest loading is unavailable on wasm: host ownership and permission checks have no browser equivalent, refusing {}",
            path.display()
        );
    }

    /// Fail closed on wasm: without host ownership/permission checks,
    /// file-backed manifest loading is refused.
    #[cfg(target_arch = "wasm32")]
    pub fn load(path: &Path) -> Result<Self> {
        bail!(
            "trusted manifest loading is unavailable on wasm: host ownership and permission checks have no browser equivalent, refusing {}",
            path.display()
        );
    }

    /// Load one explicit, versioned catalog file containing an ordered array
    /// of manifest objects. Every entry receives the catalog's canonical path
    /// as its origin, and its parent directory is the module root. The whole
    /// envelope's JSON syntax is parsed first; semantic manifest validation
    /// then runs in array order. A later syntax error therefore takes
    /// precedence over an earlier semantic manifest error.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_catalog(path: &Path) -> Result<Self> {
        // An explicit catalog path may name a symlink alias, like a single
        // manifest file: it is resolved first and the canonical catalog and
        // its module root pass the same trusted-input gate as directory loads
        // before anything is read. The read then re-verifies the descriptor.
        let origin = fs::canonicalize(path)
            .with_context(|| format!("canonicalizing manifest catalog {}", path.display()))?;
        crate::security::verify_trusted_input_file(&origin, "manifest catalog")
            .with_context(|| format!("trusting manifest catalog {}", path.display()))?;
        let module_root = origin
            .parent()
            .ok_or_else(|| anyhow!("manifest catalog path has no parent directory"))?
            .to_path_buf();
        crate::security::verify_trusted_input_dir(&module_root, "module root")
            .with_context(|| format!("trusting module root {}", module_root.display()))?;
        let raw = read_trusted_manifest_file(&origin, "manifest catalog")
            .with_context(|| format!("reading manifest catalog {}", path.display()))?;
        let catalog: RawManifestCatalog<'_> = serde_json::from_str(&raw)
            .with_context(|| format!("parsing manifest catalog {}", path.display()))?;
        if catalog.format != MANIFEST_CATALOG_FORMAT {
            bail!(
                "unsupported manifest catalog format {:?}; expected {:?}",
                catalog.format,
                MANIFEST_CATALOG_FORMAT
            );
        }
        if catalog.version != MANIFEST_CATALOG_VERSION {
            bail!(
                "unsupported manifest catalog version {}; supported version is {}",
                catalog.version,
                MANIFEST_CATALOG_VERSION
            );
        }
        if catalog.manifests.is_empty() {
            bail!("manifest catalog {} contains no manifests", path.display());
        }

        let mut data = RegistryData {
            module_root: Some(module_root),
            loaded_file_fingerprint: Some(vec![(
                origin.file_name().unwrap_or_default().to_owned(),
                origin.clone(),
                Sha256::digest(raw.as_bytes()).into(),
            )]),
            ..RegistryData::default()
        };
        for (index, manifest) in catalog.manifests.iter().enumerate() {
            Self::insert_source(&mut data, manifest.get(), Some(origin.clone())).with_context(
                || {
                    format!(
                        "invalid manifest catalog entry {index} in {}",
                        path.display()
                    )
                },
            )?;
        }
        Ok(Self {
            data: Arc::new(data),
        })
    }

    /// Fail closed on wasm: without host ownership/permission checks,
    /// file-backed manifest loading is refused.
    #[cfg(target_arch = "wasm32")]
    pub fn load_catalog(path: &Path) -> Result<Self> {
        bail!(
            "trusted manifest catalog loading is unavailable on wasm: host ownership and permission checks have no browser equivalent, refusing {}",
            path.display()
        );
    }

    /// Parse embedded manifests with the same schema and duplicate checks as files.
    pub fn from_sources(sources: &[impl AsRef<str>]) -> Result<Self> {
        let mut data = RegistryData::default();
        for raw in sources {
            Self::insert_source(&mut data, raw.as_ref(), None)
                .context("invalid embedded manifest")?;
        }
        Ok(Self {
            data: Arc::new(data),
        })
    }

    /// Create a registry scope for manifests generated from one declaring
    /// package manifest. Canonical applet names in the scope can shadow
    /// ambient catalog entries; phrase collisions remain errors.
    pub fn with_scoped_manifest_sources(&self, sources: &[String], origin: &Path) -> Result<Self> {
        if sources.is_empty() {
            return Ok(self.clone());
        }
        let origin = fs::canonicalize(origin).with_context(|| {
            format!("canonicalizing scoped manifest origin {}", origin.display())
        })?;
        let base_len = self.data.manifests.len();
        let mut manifests = self.data.manifests.to_parsed()?;
        let mut names = (*self.data.names).clone();
        match self.data.manifests.as_ref() {
            Manifests::Bundled { index, .. }
            | Manifests::Overlay {
                index,
                exact_bundled: true,
                ..
            } => {
                for (key, position) in index.names() {
                    names.insert((*key).to_owned(), usize::from(*position));
                }
            }
            Manifests::Parsed(_)
            | Manifests::Overlay {
                exact_bundled: false,
                ..
            } => {}
        }
        let mut data = RegistryData {
            manifests: Arc::new(Manifests::default()),
            names: Arc::new(names),
            module_root: self.data.module_root.clone(),
            loaded_file_fingerprint: None,
            scope_identity: None,
            host_state: Arc::clone(&self.data.host_state),
        };
        let mut scoped_keys = BTreeSet::new();
        for source in sources {
            let mut manifest = parse_manifest(source)?;
            if manifest.execution_backend() == AppletBackend::ProgramModule
                && data.module_root.is_none()
            {
                bail!("program_module manifests require a registry module root");
            }
            manifest.origin = Some(origin.clone());
            let canonical_name = manifest.name.clone();
            let keys = std::iter::once(manifest.name.clone())
                .chain(manifest.phrases.iter().cloned())
                .collect::<Vec<_>>();
            for key in &keys {
                if !scoped_keys.insert(key.clone()) {
                    bail!("duplicate scoped manifest name or phrase {key:?}");
                }
                if key != &canonical_name && data.names.contains_key(key) {
                    bail!(
                        "scoped manifest phrase {key:?} conflicts with an existing name or phrase"
                    );
                }
            }
            let index = manifests.len();
            for key in keys {
                Arc::make_mut(&mut data.names).insert(key, index);
            }
            manifests.push(manifest);
        }
        data.scope_identity = Some(scoped_registry_identity(
            &manifests[..base_len],
            self.data.module_root.as_deref(),
            self.data.scope_identity.as_deref(),
            &origin,
            sources,
        )?);
        data.manifests = Arc::new(Manifests::Parsed(manifests));
        Ok(Self {
            data: Arc::new(data),
        })
    }

    /// A registry over the embedded bundled index, with origins under `root`. Each
    /// manifest is parsed on first use. Clones share the registry's parsed cells, and
    /// each root gets its own registry.
    pub fn from_bundled(root: &Path) -> Result<Self> {
        let index = bundled_manifests::index()?;
        let root = fs::canonicalize(root)
            .with_context(|| format!("canonicalizing manifest root {}", root.display()))?;
        Self::from_bundled_canonical(root, index)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn from_bundled_canonical(
        root: PathBuf,
        index: &'static bundled_manifests::BundledIndex,
    ) -> Result<Self> {
        // Installed default roots decide what runs when no explicit manifest
        // source is given, so they pass the same ownership and writability
        // gate as explicit directories. Per-entry content is still verified
        // against the bundled index on first use.
        crate::security::verify_trusted_input_dir(&root, "manifest directory")
            .with_context(|| format!("trusting manifest directory {}", root.display()))?;
        let cells = (0..index.entries().len())
            .map(|_| OnceLock::new())
            .collect();
        Ok(Self {
            data: Arc::new(RegistryData {
                manifests: Arc::new(Manifests::Bundled {
                    index,
                    root: root.clone(),
                    cells,
                }),
                names: Arc::new(BTreeMap::new()),
                module_root: Some(root),
                ..RegistryData::default()
            }),
        })
    }

    /// Fail closed on wasm: without host ownership/permission checks,
    /// bundled-root trust cannot be established.
    #[cfg(target_arch = "wasm32")]
    fn from_bundled_canonical(
        root: PathBuf,
        _index: &'static bundled_manifests::BundledIndex,
    ) -> Result<Self> {
        bail!(
            "trusted bundled manifest loading is unavailable on wasm: host ownership and permission checks have no browser equivalent, refusing {}",
            root.display()
        );
    }

    /// Load the default manifest directory. When it holds the bundled file names (and,
    /// with [`ManifestCheck::Full`], their contents), the bundled index serves it.
    /// Other directory contents require an explicit manifest selector.
    /// A missing directory is an empty registry.
    pub fn load_default(path: &Path, check: ManifestCheck) -> Result<Self> {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                Self::load_default_directory(path, &metadata, check)
            }
            Ok(_) => Self::load(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => {
                Err(error).with_context(|| format!("reading manifest path {}", path.display()))
            }
        }
    }

    /// Load an implicitly discovered directory without accepting legacy files.
    /// Explicit single-file sources remain available through `load`.
    pub fn load_default_directory_only(path: &Path, check: ManifestCheck) -> Result<Self> {
        let metadata = fs::metadata(path)
            .with_context(|| format!("reading manifest directory {}", path.display()))?;
        if !metadata.is_dir() {
            bail!(
                "default manifest path {} is not a directory",
                path.display()
            );
        }
        Self::load_default_directory(path, &metadata, check)
    }

    fn load_default_directory(
        path: &Path,
        metadata: &fs::Metadata,
        check: ManifestCheck,
    ) -> Result<Self> {
        debug_assert!(metadata.is_dir());
        let index = bundled_manifests::index()?;
        if !bundled_manifests::directory_matches(path, index)
            .with_context(|| format!("checking default manifest directory {}", path.display()))?
        {
            bail!(
                "default manifest directory {} differs from the bundled file set; pass --manifest-dir {} to load custom manifests as files",
                path.display(),
                path.display()
            );
        }
        let canonical_root = fs::canonicalize(path)
            .with_context(|| format!("canonicalizing manifest root {}", path.display()))?;
        if check == ManifestCheck::Full {
            for entry in index.entries() {
                if !entry_matches(&canonical_root, entry) {
                    bail!(manifest_mismatch_message(&canonical_root, entry));
                }
            }
        }
        Self::from_bundled_canonical(canonical_root, index)
    }

    /// Select the first existing directory from ordered candidates and load it as
    /// the default manifest root. Each candidate is probed once; the selected root
    /// is canonicalized once and that identity is retained for authorization and
    /// bundled manifest integrity checks. If no candidate is a directory, returns
    /// an empty registry, matching default discovery's optional-directory behavior.
    pub fn load_default_from_candidates(
        candidates: &[PathBuf],
        check: ManifestCheck,
    ) -> Result<Self> {
        // Earlier candidates are used only when they are directories; the last one keeps
        // load_default's handling (a legacy JSON file, or an error other than not-found
        // is reported rather than silently giving an empty registry).
        let Some((last, earlier)) = candidates.split_last() else {
            return Ok(Self::default());
        };
        for candidate in earlier {
            if let Ok(metadata) = fs::metadata(candidate) {
                if metadata.is_dir() {
                    return Self::load_default_directory(candidate, &metadata, check);
                }
            }
        }
        Self::load_default(last, check)
    }

    fn insert_source(data: &mut RegistryData, raw: &str, origin: Option<PathBuf>) -> Result<()> {
        let mut manifest = parse_manifest(raw)?;
        if manifest.execution_backend() == AppletBackend::ProgramModule
            && (origin.is_none() || data.module_root.is_none())
        {
            bail!("program_module manifests require a file-loaded registry with a module root");
        }
        manifest.origin = origin;
        let Manifests::Parsed(list) = Arc::make_mut(&mut data.manifests) else {
            bail!("internal error: a bundled registry takes no new manifests");
        };
        let index = list.len();
        for key in std::iter::once(&manifest.name).chain(manifest.phrases.iter()) {
            if let Some(previous) = Arc::make_mut(&mut data.names).insert(key.clone(), index) {
                let previous_name = &list[previous].name;
                bail!(
                    "duplicate manifest name or phrase {key:?} (used by {previous_name:?} and {:?})",
                    manifest.name
                );
            }
        }
        list.push(manifest);
        Ok(())
    }

    pub fn resolve(&self, name_or_phrase: &str) -> Result<&Manifest> {
        let index = match self.data.manifests.as_ref() {
            Manifests::Bundled { index, .. }
            | Manifests::Overlay {
                index,
                exact_bundled: true,
                ..
            } => index.lookup(name_or_phrase),
            Manifests::Parsed(_)
            | Manifests::Overlay {
                exact_bundled: false,
                ..
            } => self.data.names.get(name_or_phrase).copied(),
        };
        match index {
            Some(index) => {
                let manifest = self.data.manifests.get(index)?;
                if let Manifests::Overlay { entries, .. } = self.data.manifests.as_ref() {
                    if let Some(OverlayEntry::BundledLazy { cell, .. }) = entries.get(index) {
                        if matches!(cell.get(), Some(Ok((_, false))))
                            && manifest.name != name_or_phrase
                            && !manifest.phrases.iter().any(|p| p == name_or_phrase)
                        {
                            bail!("unknown applet {name_or_phrase:?}");
                        }
                    }
                }
                Ok(manifest)
            }
            None => bail!("unknown applet {name_or_phrase:?}"),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Resolves either a concrete applet name/phrase or an abstract cross-distro
    /// capability name (such as `"package.ensure"` or `"service.ensure"`) against
    /// `profile`, using the built-in [`CapabilityProviderMap::default_cross_distro`]
    /// rules alongside any manifest-declared `provides`/`when` metadata (#330).
    pub fn resolve_for_profile(
        &self,
        abstract_capability_or_name: &str,
        profile: &crate::sysfacts::HostCapabilityProfile,
    ) -> Result<&Manifest> {
        self.resolve_for_profile_explained(abstract_capability_or_name, profile)
            .map(|resolution| resolution.manifest)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Like [`Self::resolve_for_profile`], returning the selected backend, source,
    /// explanation reason, and considered candidates for `explain` diagnostics (#330).
    pub fn resolve_for_profile_explained(
        &self,
        abstract_capability_or_name: &str,
        profile: &crate::sysfacts::HostCapabilityProfile,
    ) -> Result<CapabilityResolution<'_>> {
        let map = CapabilityProviderMap::default_cross_distro();
        self.resolve_for_profile_with_map(abstract_capability_or_name, profile, &map)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Resolves a concrete name or abstract capability using an explicit
    /// [`CapabilityProviderMap`] merged with manifest-declared `provides`/`when`
    /// rules. Manifest-declared rules take precedence over map rules for the same
    /// applet name and break ties strictly before failing closed on ambiguity (#330).
    pub fn resolve_for_profile_with_map<'a>(
        &'a self,
        abstract_capability_or_name: &str,
        profile: &crate::sysfacts::HostCapabilityProfile,
        provider_map: &CapabilityProviderMap,
    ) -> Result<CapabilityResolution<'a>> {
        if let Ok(manifest) = self.resolve(abstract_capability_or_name) {
            return Ok(CapabilityResolution {
                requested: abstract_capability_or_name.to_string(),
                manifest,
                reason: format!("matched concrete applet name {:?}", manifest.name),
                source: ResolutionSource::DirectName,
                candidates_considered: vec![manifest.name.clone()],
            });
        }

        struct Candidate<'a> {
            applet: String,
            manifest: &'a Manifest,
            when: CapabilityWhen,
            from_manifest: bool,
        }

        let mut candidates: Vec<Candidate<'a>> = Vec::new();
        let mut seen_manifest_applets: BTreeSet<String> = BTreeSet::new();

        for manifest in self.data.manifests.all()? {
            if manifest.provides.as_deref() == Some(abstract_capability_or_name) {
                let when = manifest.when.clone().unwrap_or_default();
                seen_manifest_applets.insert(manifest.name.clone());
                candidates.push(Candidate {
                    applet: manifest.name.clone(),
                    manifest,
                    when,
                    from_manifest: true,
                });
            }
        }

        for rule in provider_map.rules_for(abstract_capability_or_name) {
            if seen_manifest_applets.contains(&rule.applet) {
                continue;
            }
            if let Ok(manifest) = self.resolve(&rule.applet) {
                candidates.push(Candidate {
                    applet: manifest.name.clone(),
                    manifest,
                    when: rule.when.clone(),
                    from_manifest: false,
                });
            }
        }

        if candidates.is_empty() {
            bail!("unknown applet or capability {abstract_capability_or_name:?}");
        }

        let candidates_considered: Vec<String> =
            candidates.iter().map(|c| c.applet.clone()).collect();
        let mut matched: Vec<(&Candidate<'a>, usize)> = Vec::new();
        let mut rejected: Vec<String> = Vec::new();

        for candidate in &candidates {
            match candidate.when.matches_profile(profile) {
                Ok(()) => matched.push((candidate, candidate.when.specificity())),
                Err(reasons) => {
                    rejected.push(format!("{} ({})", candidate.applet, reasons.join("; ")))
                }
            }
        }

        if matched.is_empty() {
            bail!(
                "unsupported platform for capability {abstract_capability_or_name:?} on {}: no candidate matched [{}]",
                profile_summary(profile),
                rejected.join(", ")
            );
        }

        matched.sort_by(|(a, a_spec), (b, b_spec)| {
            std::cmp::Reverse(a.when.priority)
                .cmp(&std::cmp::Reverse(b.when.priority))
                .then_with(|| std::cmp::Reverse(*a_spec).cmp(&std::cmp::Reverse(*b_spec)))
                .then_with(|| {
                    std::cmp::Reverse(a.from_manifest).cmp(&std::cmp::Reverse(b.from_manifest))
                })
                .then_with(|| a.applet.cmp(&b.applet))
        });

        let (best, best_spec) = matched[0];
        let tied: Vec<&str> = matched
            .iter()
            .filter(|(c, spec)| {
                c.when.priority == best.when.priority
                    && *spec == best_spec
                    && c.from_manifest == best.from_manifest
            })
            .map(|(c, _)| c.applet.as_str())
            .collect();
        if tied.len() > 1 {
            bail!(
                "ambiguous capability {abstract_capability_or_name:?} on {}: tied candidates [{}] (priority={}, specificity={best_spec})",
                profile_summary(profile),
                tied.join(", "),
                best.when.priority
            );
        }

        let source = if best.from_manifest {
            ResolutionSource::ManifestProvides
        } else {
            ResolutionSource::ProviderMap
        };
        let reason = format!(
            "selected {} for {abstract_capability_or_name} via {} on {} (priority={}, specificity={best_spec})",
            best.applet,
            if best.from_manifest {
                "manifest provides"
            } else {
                "provider map"
            },
            profile_summary(profile),
            best.when.priority
        );
        Ok(CapabilityResolution {
            requested: abstract_capability_or_name.to_string(),
            manifest: best.manifest,
            reason,
            source,
            candidates_considered,
        })
    }

    /// Like `resolve`, then by description words for discovery (`applets inspect`, the
    /// language server). Execution and capability checks use `resolve` only: a free-text
    /// description must never decide which applet a program runs.
    pub fn discover(&self, name_or_phrase: &str) -> Result<&Manifest> {
        if let Ok(manifest) = self.resolve(name_or_phrase) {
            return Ok(manifest);
        }
        let words = normalized_description_words(name_or_phrase);
        if words.is_empty() {
            bail!("unknown applet {name_or_phrase:?}");
        }
        let candidates = self
            .data
            .manifests
            .all()?
            .into_iter()
            .filter(|manifest| {
                let description = manifest.description.as_deref().unwrap_or_default();
                let available = normalized_description_words(description);
                words.iter().all(|word| available.contains(word))
            })
            .collect::<Vec<_>>();
        match candidates.as_slice() {
            [manifest] => Ok(manifest),
            [] => bail!("unknown applet {name_or_phrase:?}"),
            _ => bail!(
                "ambiguous applet description {name_or_phrase:?}; candidates: {}",
                candidates
                    .iter()
                    .map(|manifest| manifest.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Every manifest in resolution order. On a bundled registry this parses any entry
    /// not yet used, so the first call parses the whole set.
    pub fn manifests(&self) -> Result<Vec<&Manifest>> {
        self.data.manifests.all()
    }

    /// Canonical applet names in resolution order, without parsing any manifest. A
    /// bundled or overlay registry reads unmodified names from its index.
    pub fn applet_names(&self) -> Vec<&str> {
        match self.data.manifests.as_ref() {
            Manifests::Parsed(list) => list.iter().map(|manifest| manifest.name.as_str()).collect(),
            Manifests::Bundled { index, .. } => index
                .entries()
                .iter()
                .map(bundled_manifests::BundledEntry::name)
                .collect(),
            Manifests::Overlay { index, entries, .. } => entries
                .iter()
                .map(|entry| overlay_entry_name(index, entry))
                .collect(),
        }
    }

    /// Number of entries in this registry backed by the compiled-in bundled index
    /// (verified against disk bytes rather than parsed from disk JSON).
    #[doc(hidden)]
    pub fn bundled_reuse_count(&self) -> usize {
        match self.data.manifests.as_ref() {
            Manifests::Parsed(_) => 0,
            Manifests::Bundled { index, .. } => index.entries().len(),
            Manifests::Overlay { entries, .. } => entries
                .iter()
                .filter(|entry| match entry {
                    OverlayEntry::BundledVerified { .. } => true,
                    OverlayEntry::BundledLazy { cell, .. } => {
                        matches!(cell.get(), None | Some(Ok((_, true))))
                    }
                    OverlayEntry::Custom(_) => false,
                })
                .count(),
        }
    }

    /// Canonical filesystem root used to confine file-loaded program modules.
    /// Embedded manifests do not carry filesystem authority.
    pub fn module_root(&self) -> Option<&Path> {
        self.data.module_root.as_deref()
    }

    /// Stable identity for this generated applet scope, including its parent
    /// catalog, source manifests, origin, and module root.
    pub fn scope_identity(&self) -> Option<&str> {
        self.data.scope_identity.as_deref()
    }

    /// Digests of the exact file bytes parsed into this unmodified file-backed registry.
    #[doc(hidden)]
    pub fn loaded_file_fingerprint(&self) -> Option<&[(OsString, PathBuf, [u8; 32])]> {
        self.data.loaded_file_fingerprint.as_deref()
    }

    /// An independent registry over the same manifests, with a fresh host-state map. The
    /// manifests are copied, so host state set on the copy (a capability policy, for example)
    /// is visible neither to this registry nor to any other copy.
    pub fn detached(&self) -> Self {
        Self {
            data: Arc::new(RegistryData {
                manifests: Arc::clone(&self.data.manifests),
                names: Arc::clone(&self.data.names),
                module_root: self.data.module_root.clone(),
                loaded_file_fingerprint: self.data.loaded_file_fingerprint.clone(),
                scope_identity: self.data.scope_identity.clone(),
                host_state: Arc::new(Mutex::new(HashMap::new())),
            }),
        }
    }

    /// Access a host-owned value scoped to this registry and all of its clones.
    /// The state is dropped when the last registry clone is released.
    pub fn host_state<T>(&self) -> Arc<T>
    where
        T: Default + Any + Send + Sync + 'static,
    {
        let mut states = self
            .data
            .host_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = states.get(&TypeId::of::<T>()) {
            if let Ok(state) = Arc::clone(state).downcast::<T>() {
                return state;
            }
        }
        let state = Arc::new(T::default());
        states.insert(TypeId::of::<T>(), state.clone());
        state
    }

    /// Install or replace a host-owned value before execution. Registry clones
    /// see the same immutable configuration through [`Registry::host_state`].
    pub fn set_host_state<T>(&self, value: T) -> Arc<T>
    where
        T: Any + Send + Sync + 'static,
    {
        let state = Arc::new(value);
        self.data
            .host_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(TypeId::of::<T>(), state.clone());
        state
    }
}

const EXECUTE_MODULES_HEADER: &str = "execute-modules:";

/// The catalog directory named by a program's leading `# execute-modules: <path>` header.
/// The path is relative to the program file. Exactly one header may appear, in the
/// leading comment block; a program without one returns `None`.
pub fn execute_modules_header(source: &str) -> Result<Option<PathBuf>> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut headers = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(comment) = trimmed.strip_prefix('#') else {
            break;
        };
        if let Some(rest) = comment.trim_start().strip_prefix(EXECUTE_MODULES_HEADER) {
            headers.push(rest.trim().to_owned());
        } else if trimmed.contains("execute-modules") {
            // A leading comment that names the header but does not parse is an error,
            // so a typo cannot silently drop the catalog.
            bail!("malformed `# {EXECUTE_MODULES_HEADER}` header: {trimmed}");
        }
    }
    let path = match headers.as_slice() {
        [] => return Ok(None),
        [single] => single,
        _ => bail!("more than one `# {EXECUTE_MODULES_HEADER}` header in the leading comments"),
    };
    if path.is_empty() {
        bail!("`# {EXECUTE_MODULES_HEADER}` header names no catalog directory");
    }
    let path = PathBuf::from(path);
    if path.has_root() || path.is_absolute() {
        bail!(
            "`# {EXECUTE_MODULES_HEADER}` path {} must be relative to the program file",
            path.display()
        );
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!(
            "`# {EXECUTE_MODULES_HEADER}` path {} must not contain `..`",
            path.display()
        );
    }
    Ok(Some(path))
}

/// Resolve an `# execute-modules:` path against the program's directory. The result is
/// an existing directory whose symlink-resolved location is inside the program's own
/// tree; anything else is refused.
pub fn resolve_execute_modules_dir(program_dir: &Path, relative: &Path) -> Result<PathBuf> {
    let root = fs::canonicalize(program_dir)
        .with_context(|| format!("canonicalizing program directory {}", program_dir.display()))?;
    let catalog = fs::canonicalize(root.join(relative))
        .with_context(|| format!("reading execute-modules catalog {}", relative.display()))?;
    if !catalog.starts_with(&root) {
        bail!(
            "execute-modules catalog {} is outside the program's directory tree",
            relative.display()
        );
    }
    if !catalog.is_dir() {
        bail!(
            "execute-modules catalog {} is not a directory",
            relative.display()
        );
    }
    Ok(catalog)
}

/// A program catalog adds applet names and never replaces shipped ones: refuse any
/// catalog applet whose name the shipped catalog already defines.
pub fn ensure_no_shadowed_applets(shipped: &[&str], catalog: &[&str]) -> Result<()> {
    let shipped: BTreeSet<&str> = shipped.iter().copied().collect();
    let shadowed: Vec<&str> = catalog
        .iter()
        .copied()
        .filter(|name| shipped.contains(name))
        .collect();
    if shadowed.is_empty() {
        return Ok(());
    }
    bail!(
        "execute-modules catalog shadows shipped applet(s): {}",
        shadowed.join(", ")
    );
}

fn normalized_description_words(value: &str) -> BTreeSet<String> {
    value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn scoped_registry_identity(
    catalog: &[Manifest],
    module_root: Option<&Path>,
    parent_scope: Option<&str>,
    origin: &Path,
    sources: &[String],
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"execute-manifest-scope-v1\0");
    if let Some(module_root) = module_root {
        update_identity_component(&mut hasher, module_root.to_string_lossy().as_bytes());
    } else {
        update_identity_component(&mut hasher, &[]);
    }
    update_identity_component(&mut hasher, parent_scope.unwrap_or_default().as_bytes());
    update_identity_component(&mut hasher, origin.to_string_lossy().as_bytes());
    for manifest in catalog {
        update_identity_component(&mut hasher, &serde_json::to_vec(manifest)?);
    }
    let mut sorted_sources = sources.iter().map(String::as_str).collect::<Vec<_>>();
    sorted_sources.sort_unstable();
    for source in sorted_sources {
        update_identity_component(&mut hasher, source.as_bytes());
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn update_identity_component(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

impl Manifest {
    /// The parsed, versioned execution contract, when one was declared.
    pub fn execution_contract(&self) -> Option<&AppletContract> {
        self.contract.as_ref()
    }

    /// The backend selected by a versioned contract. Legacy applets remain
    /// native commands; runtime builtins are still exposed separately.
    /// A cache declaration alone does not describe the applet's effects.
    pub(crate) fn cacheable_with_read_only_effects(&self) -> bool {
        self.cacheable
            && self
                .execution_contract()
                .is_some_and(|contract| crate::contracts::effects_are_read_only(&contract.effects))
    }

    pub fn execution_backend(&self) -> AppletBackend {
        self.contract
            .as_ref()
            .map_or(AppletBackend::Command, |contract| contract.backend)
    }

    pub fn stdio(&self) -> Option<&StdioContract> {
        self.stdio.as_ref()
    }

    /// Abstract cross-distro capability name declared by this manifest, if any (#330).
    pub fn provides(&self) -> Option<&str> {
        self.provides.as_deref()
    }

    /// Host-matching predicate declared for [`Self::provides`], if any (#330).
    pub fn when(&self) -> Option<&CapabilityWhen> {
        self.when.as_ref()
    }

    pub fn environment(&self) -> Option<&AppletEnvironment> {
        self.contract
            .as_ref()
            .and_then(|contract| contract.environment.as_ref())
    }

    pub fn origin(&self) -> Option<&Path> {
        self.origin.as_deref()
    }

    /// Expected SHA-256 of the resolved executable, when the manifest pins one.
    pub fn binary_sha256(&self) -> Option<&str> {
        self.binary_sha256.as_deref()
    }

    pub fn cache_dependencies(&self) -> &[String] {
        &self.cache_dependencies
    }

    /// Validate the applet parameter interface against a finite module export.
    /// The tuple order is `(name, type, required)`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn validate_program_module_inputs(
        &self,
        inputs: &[(String, InputType, bool)],
    ) -> Result<()> {
        if inputs.len() != self.parameters.len() {
            bail!(
                "program module declares {} inputs but applet manifest declares {} parameters",
                inputs.len(),
                self.parameters.len()
            );
        }
        let mut seen = BTreeSet::new();
        for (name, input_type, required) in inputs {
            if !seen.insert(name) {
                bail!("program module has duplicate input {name:?}");
            }
            let Some(spec) = self.parameters.get(name) else {
                bail!("program module input {name:?} is not an applet parameter");
            };
            let expected = parameter_input_kind(spec)?;
            if expected != *input_type {
                bail!(
                    "program module input {name:?} has type {input_type}, applet parameter expects {}",
                    spec.kind
                );
            }
            if spec.required != *required {
                bail!(
                    "program module input {name:?} required flag does not match applet parameter"
                );
            }
        }
        for name in self.parameters.keys() {
            if !seen.contains(name) {
                bail!("program module does not declare applet parameter {name:?}");
            }
        }
        Ok(())
    }

    /// Named typed input/output/event metadata for graph-capable consumers.
    pub fn ports(&self) -> Option<&AppletPorts> {
        self.contract
            .as_ref()
            .and_then(|contract| contract.ports.as_ref())
    }

    pub fn result_envelope(&self) -> bool {
        self.contract
            .as_ref()
            .is_some_and(|contract| contract.result_envelope)
    }

    /// Output type for binding validation. Raw bytes have no typed binding;
    /// paths intentionally use existing text bindings while retaining their
    /// distinct schema metadata in the applet contract.
    pub fn output_kind(&self) -> Option<InputType> {
        self.contract.as_ref().and_then(AppletContract::output_kind)
    }

    /// Report schema and framing mismatches for a native stdout-to-stdin pipe.
    /// Native stages exchange bytes directly, so semantic assignability alone
    /// is not enough: structured inputs must agree on explicit framing. A
    /// bytes input intentionally accepts any producer's stdout bytes.
    pub(crate) fn native_pipe_compatibility_issues(&self, consumer: &Manifest) -> Vec<String> {
        let Some(producer_contract) = self.execution_contract() else {
            return Vec::new();
        };
        let Some(input) = consumer.ports().and_then(|ports| ports.inputs.get("stdin")) else {
            return Vec::new();
        };
        if input.schema.kind == OutputType::Bytes {
            return Vec::new();
        };

        let (output_schema, output_encoding) = producer_contract.output.as_ref().map_or_else(
            || (leaf_value_schema(OutputType::Bytes), OutputEncoding::Raw),
            |output| (output_value_schema(output), output.encoding),
        );
        let mut issues = Vec::new();
        if producer_contract
            .output
            .as_ref()
            .is_some_and(|output| output.trim_final_lf)
        {
            issues.push(
                "trim_final_lf applies only to typed output decoding; native pipes preserve the final LF".into(),
            );
        }
        if !output_schema.is_assignable_to(&input.schema) {
            issues.push(format!(
                "stdout schema is {}, expected {}",
                output_type_name(output_schema.kind),
                output_type_name(input.schema.kind)
            ));
        }
        match input.encoding {
            Some(input_encoding) if output_encoding != input_encoding => issues.push(format!(
                "stdout encoding is {output_encoding:?}, expected stdin encoding {input_encoding:?}"
            )),
            None => issues.push("stdin encoding is not declared".into()),
            _ => {}
        }
        issues
    }

    pub fn success_status(&self) -> Option<i32> {
        self.contract
            .as_ref()
            .map_or(Some(0), AppletContract::success_status)
    }

    pub fn outcome_for(&self, status: i32) -> Outcome {
        self.contract.as_ref().map_or_else(
            || Outcome {
                status,
                name: if status == 0 {
                    "success".into()
                } else {
                    format!("exit_{status}")
                },
                kind: if status == 0 {
                    OutcomeKind::Success
                } else {
                    OutcomeKind::Failure
                },
                effect_certainty: if status == 0 {
                    EffectCertainty::KnownResponse
                } else {
                    EffectCertainty::Uncertain
                },
            },
            |contract| contract.outcome_for(status),
        )
    }

    /// Whether results of this in-process applet are raw UTF-8 text or a path.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn in_process_text_output(&self) -> bool {
        self.contract
            .as_ref()
            .is_some_and(|contract| contract.in_process_text_output())
    }

    /// Decode output only at the explicit contract boundary. Legacy output is
    /// always preserved as bytes; status acceptance is a separate runtime
    /// decision. For a typed contract, non-success is an error unless a
    /// declared result envelope preserves it as structured outcome data.
    pub fn decode_output(&self, bytes: &[u8], status: i32) -> Result<AppletOutput> {
        if let Some(contract) = &self.contract {
            contract.decode_output(bytes, status)
        } else {
            Ok(AppletOutput::Bytes(bytes.to_vec()))
        }
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(crate) fn has_json_encoded_output_schema(&self) -> bool {
        self.contract
            .as_ref()
            .and_then(|contract| contract.output.as_ref())
            .is_some_and(|schema| schema.encoding == OutputEncoding::Json)
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(crate) fn decode_json_output_value(
        &self,
        value: serde_json::Value,
        bytes: &[u8],
        status: i32,
    ) -> Result<AppletOutput> {
        self.contract
            .as_ref()
            .context("predecoded JSON output requires an execution contract")?
            .decode_json_output_value(value, bytes, status)
    }

    /// The gated build feature this applet needs. Remote-backed applets need `remote`
    /// regardless of what they declare; any other applet declares its own.
    pub fn required_build_feature(&self) -> Option<&str> {
        if self.execution_backend() == AppletBackend::Remote {
            return Some("remote");
        }
        self.build_feature.as_deref()
    }

    /// Whether this build includes the applet's gated feature. An applet with no
    /// requirement is always available.
    pub fn build_available(&self) -> bool {
        self.required_build_feature()
            .is_none_or(build_feature_enabled)
    }

    /// The refusal for an applet this build cannot run, or `None` when it can.
    pub fn build_unavailable_message(&self) -> Option<String> {
        let feature = self.required_build_feature()?;
        if build_feature_enabled(feature) {
            return None;
        }
        let capability = match feature {
            "remote" => "remote backend",
            "desktop" => "desktop renderer",
            _ => "gated feature",
        };
        Some(format!(
            "applet {} requires the full build: this build has no {capability}; use the full build",
            self.name
        ))
    }

    /// Describe the validated callable interface without executing or locating
    /// its binary. This is deliberately separate from Serialize: checkpoint
    /// identities retain their existing representation.
    pub fn contract(&self) -> serde_json::Value {
        let properties = self
            .parameters
            .iter()
            .map(|(name, spec)| {
                let mut schema = parameter_schema(spec.kind, spec.fields.as_ref());
                if let Some(constraint) = &spec.schema {
                    schema = constraint.json_schema();
                }
                if let Some(description) = &spec.description {
                    schema["description"] = serde_json::Value::String(description.clone());
                }
                if let Some(values) = &spec.enum_values {
                    schema["enum"] = serde_json::json!(values);
                }
                if let Some(pattern) = spec.pattern {
                    schema["pattern"] = serde_json::json!(pattern.json_schema_pattern());
                }
                if let Some(items) = spec.item_type {
                    schema["items"] = parameter_schema(items, None);
                }
                if let Some(minimum) = spec.min_length {
                    schema["minLength"] = minimum.into();
                }
                if spec.nonempty {
                    schema["minLength"] = schema["minLength"].as_u64().unwrap_or(0).max(1).into();
                    schema["not"] = serde_json::json!({"pattern": RUST_TRIM_WHITESPACE_PATTERN});
                }
                if let Some(minimum) = spec.min_items {
                    schema["minItems"] = minimum.into();
                }
                if let Some(minimum) = &spec.minimum {
                    schema["minimum"] = serde_json::Value::Number(minimum.clone());
                }
                if let Some(maximum) = &spec.maximum {
                    schema["maximum"] = serde_json::Value::Number(maximum.clone());
                }
                if let Some(additional) = &spec.additional_properties {
                    schema["additionalProperties"] = parameter_field_schema(additional);
                }
                if let Some(minimum) = spec.min_properties {
                    schema["minProperties"] = minimum.into();
                }
                if let Some(maximum) = spec.max_properties {
                    schema["maxProperties"] = maximum.into();
                }
                (name.clone(), schema)
            })
            .collect::<serde_json::Map<_, _>>();
        let required = self
            .parameters
            .iter()
            .filter_map(|(name, spec)| spec.required.then_some(name))
            .collect::<Vec<_>>();
        let mut projection = serde_json::json!({
            "name": self.name,
            "description": self.description,
            "phrases": self.phrases,
            "backend": if self.builtin.is_some() { "builtin" } else { "native_process" },
            "binary": self.binary,
            "builtin": self.builtin,
            "parameters_schema": {
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object", "properties": properties,
                "required": required, "additionalProperties": false
            },
            "argv_template": self.arguments,
            "io": {
                "stdin": if self.accepts_stdin { "bytes" } else { "not_accepted" },
                "stdout": if self.builtin.is_some() { "empty" } else { "bytes" },
                "output_schema": null
            },
            "execution": {
                "shell_expansion": false,
                "availability": if self.builtin.is_some() { "runtime_builtin" } else if self.build_available() { "not_checked" } else { "requires_full_build" },
                "sandbox": "not_enforced",
                "cacheable": self.cacheable,
                "uncertain_on_failure": self.uncertain_on_failure,
                "effect": if self.builtin.is_some() { "working_directory" } else { "native_command" }
            }
        });
        if !self.examples.is_empty() {
            projection["examples"] =
                serde_json::to_value(&self.examples).expect("manifest examples serialize");
        }
        if !self.parameter_alternatives.is_empty() {
            projection["parameter_alternatives"] =
                serde_json::to_value(&self.parameter_alternatives)
                    .expect("parameter alternatives serialize");
            let rules: Vec<_> = self.parameter_alternatives.iter().map(|rule| {
                let branches: Vec<_> = rule.any_of.iter().map(|branch| {
                    serde_json::json!({"allOf": branch.iter().map(ParameterPredicate::json_schema).collect::<Vec<_>>()})
                }).collect();
                serde_json::json!({"anyOf": branches})
            }).collect();
            projection["parameters_schema"]["allOf"] = serde_json::json!(rules);
        }
        if let Some(feature) = self.required_build_feature() {
            projection["execution"]["build_feature"] = feature.into();
        }
        if let Some(contract) = &self.contract {
            projection["contract_version"] = contract.version.into();
            projection["io"]["output_schema"] = contract
                .output
                .as_ref()
                .map(OutputSchema::json_schema)
                .unwrap_or(serde_json::Value::Null);
            projection["execution"]["contract_backend"] =
                serde_json::to_value(contract.backend).expect("backend serializes");
            projection["execution"]["capabilities"] =
                serde_json::to_value(&contract.capabilities).expect("capabilities serialize");
            projection["execution"]["effects"] =
                serde_json::to_value(&contract.effects).expect("effects serialize");
            projection["execution"]["outcomes"] =
                serde_json::to_value(&contract.outcomes).expect("outcomes serialize");
            projection["execution"]["lifecycle"] =
                serde_json::to_value(&contract.lifecycle).expect("lifecycle serializes");
            projection["execution"]["result_envelope"] = contract.result_envelope.into();
            if let Some(schema) = contract.result_envelope_schema() {
                projection["execution"]["result_envelope_schema"] = schema.json_schema();
            }
            if let Some(program) = &contract.program {
                projection["execution"]["program_module"] =
                    serde_json::to_value(program).expect("program module serializes");
            }
            if let Some(remote) = &contract.remote {
                projection["execution"]["remote"] = serde_json::json!({
                    "configured": true,
                    "allow_discovery": remote.allow_discovery,
                    "pinned_descriptor": remote.descriptor_cache.is_some()
                });
            }
            if let Some(environment) = &contract.environment {
                projection["execution"]["environment"] = serde_json::json!({
                    "set": environment.set.keys().collect::<Vec<_>>(),
                    "unset": environment.unset.iter().collect::<Vec<_>>()
                });
            }
            if let Some(ports) = &contract.ports {
                projection["ports"] = serde_json::to_value(ports).expect("ports serialize");
            }
        }
        if !self.cache_dependencies.is_empty() {
            projection["execution"]["cache_dependencies"] =
                serde_json::to_value(&self.cache_dependencies)
                    .expect("cache dependencies serialize");
        }
        if let Some(stdio) = &self.stdio {
            projection["io"]["stdio"] = serde_json::to_value(stdio).expect("stdio serializes");
        }
        projection
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn checkpoint_identity(&self, call: &Invocation) -> Result<Vec<u8>> {
        if call.direct {
            // Widening accepted scalar argv does not change the command mapping
            // for existing calls. Keep the 0.7.0 direct-call identity; actual
            // values and new input signatures are fingerprinted independently.
            let mut legacy = self.clone();
            legacy
                .parameters
                .get_mut("arguments")
                .ok_or_else(|| anyhow!("direct argv schema is missing arguments parameter"))?
                .item_type = Some(ParameterType::String);
            Ok(serde_json::to_vec(&legacy)?)
        } else {
            Ok(serde_json::to_vec(self)?)
        }
    }

    pub fn name_for<'a>(&'a self, invocation: &'a Invocation) -> &'a str {
        if invocation.direct {
            &invocation.operation
        } else {
            &self.name
        }
    }

    pub fn binary_for<'a>(&'a self, invocation: &'a Invocation) -> &'a str {
        if invocation.direct {
            &invocation.operation
        } else {
            &self.binary
        }
    }

    /// The operation selected by a command manifest that uses the generic applet
    /// helper with a statically generated operation and JSON arguments. Other
    /// argument templates may choose an operation dynamically at runtime.
    pub(crate) fn execute_applet_operation(&self) -> Option<&str> {
        if self.execution_backend() != AppletBackend::Command || self.binary != "@execute-applet" {
            return None;
        }
        match self.arguments.as_slice() {
            [ArgumentNode::Literal { literal: operation }, ArgumentNode::Literal { literal: flag }, ArgumentNode::JsonArguments]
                if flag == "--args" =>
            {
                Some(operation)
            }
            _ => None,
        }
    }

    /// The model operation and schema parameter selected by a command
    /// manifest that dispatches the model helper's extraction operation.
    /// Both parts are derived from the effective argv template so aliases can
    /// be checked while custom commands and other model operations stay opaque.
    pub(crate) fn execute_model_extract_schema_parameter(&self) -> Option<&str> {
        if self.execution_backend() != AppletBackend::Command || self.binary != "@execute-model" {
            return None;
        }
        if !matches!(
            self.arguments.first(),
            Some(ArgumentNode::Literal { literal }) if literal == "extract"
        ) {
            return None;
        }

        let mut seen = BTreeSet::new();
        let mut arguments = self.arguments.iter().skip(1);
        while let Some(argument) = arguments.next() {
            match argument {
                ArgumentNode::Literal { literal } if literal.starts_with("--") => {
                    // The helper treats these as variable-length list options;
                    // their token consumption is not a normal option/value pair.
                    if matches!(literal.as_str(), "--labels" | "--levels" | "--act-on") {
                        return None;
                    }
                    if !matches!(
                        literal.as_str(),
                        "--provider"
                            | "--api"
                            | "--model"
                            | "--question"
                            | "--instruction"
                            | "--criteria"
                            | "--questions"
                            | "--effort"
                            | "--temperature"
                            | "--minimum"
                            | "--max-tokens"
                            | "--timeout-ms"
                            | "--max-bytes"
                            | "--env-file"
                            | "--endpoint"
                            | "--api-key-env"
                            | "--fixture"
                            | "--schema"
                    ) || !seen.insert(literal.as_str())
                    {
                        // Unknown and duplicate flags make the helper stop before
                        // any later schema option can be consumed.
                        return None;
                    }
                    // The model helper consumes the next argv token as the
                    // value for every ordinary option. A literal `--schema`
                    // in that position is data, not an option selector.
                    let value = arguments.next()?;
                    if !matches!(
                        value,
                        ArgumentNode::Literal { .. }
                            | ArgumentNode::Parameter { .. }
                            | ArgumentNode::PrefixedParameter { .. }
                            | ArgumentNode::JsonParameter { .. }
                    ) {
                        // Spread, conditional, and aggregate nodes can emit a
                        // variable number of tokens, shifting later flags.
                        return None;
                    }
                    if literal == "--schema" {
                        return match value {
                            ArgumentNode::Parameter { parameter } => Some(parameter),
                            _ => None,
                        };
                    }
                }
                // Every remaining token is interpreted as an option by the
                // helper, so a bare token would fail before a later schema.
                ArgumentNode::Literal { .. } | ArgumentNode::Parameter { .. } => return None,
                // Variable-length or conditional template nodes make token
                // positions uncertain, so leave them to runtime validation.
                _ => return None,
            }
        }
        None
    }

    /// Whether this manifest dispatches the canonical in-process CSV stringifier.
    /// Keep its literal-only relational checks away from custom applets that happen
    /// to use a similarly shaped table input.
    fn is_builtin_csv_stringify(&self) -> bool {
        self.name == "csv.stringify"
            && self.binary == "@execute-applet"
            && self.execution_backend() == AppletBackend::InProcess
            && matches!(
                self.arguments.as_slice(),
                [
                    ArgumentNode::Literal { literal: operation },
                    ArgumentNode::Literal { literal: flag },
                    ArgumentNode::JsonArguments
                ] if operation == "csv.stringify" && flag == "--args"
            )
    }

    /// Check names, required parameters, and statically known types. Named
    /// results contain text; their string contents are checked after resolution.
    pub fn validate(&self, invocation: &Invocation) -> Result<()> {
        self.validate_with_types(invocation, &BTreeMap::new())
    }

    pub(crate) fn validate_with_types(
        &self,
        invocation: &Invocation,
        bindings: &BTreeMap<String, InputType>,
    ) -> Result<()> {
        if invocation.binding.is_some()
            && self
                .contract
                .as_ref()
                .is_some_and(|contract| contract.output_kind().is_none())
        {
            bail!("raw bytes output cannot be bound to a typed applet value");
        }
        for name in invocation.parameters.keys() {
            if !self.parameters.contains_key(name) {
                bail!("applet {:?} has no parameter {name:?}", self.name);
            }
        }
        for (name, spec) in &self.parameters {
            if spec.required && !invocation.parameters.contains_key(name) {
                bail!("applet {:?} requires parameter {name:?}", self.name);
            }
        }
        // Literal values bound to a prefixed argument are checked now, so a
        // refused address fails at check time. Resolved values are checked again
        // when the argument is built, before any process starts.
        let mut prefixed = Vec::new();
        prefixed_parameter_names(&self.arguments, &mut prefixed);
        for name in prefixed {
            if let Some(Value::String(path)) = invocation.parameters.get(name) {
                check_prefixed_path(name, path)?;
            }
        }
        for (name, value) in &invocation.parameters {
            let spec = &self.parameters[name];
            if let Value::Reference(reference) = value {
                let kind = bindings.get(reference).copied().unwrap_or(InputType::Text);
                if !parameter_accepts_reference(spec.kind, spec.item_type, kind) {
                    bail!(
                        "parameter {name:?} expects {}, but reference {reference:?} contains {kind}; named results contain text",
                        spec.kind,
                    );
                }
                if self
                    .ports()
                    .and_then(|ports| ports.inputs.get(name))
                    .is_some_and(|port| !schema_accepts_reference(&port.schema, kind))
                {
                    bail!(
                        "parameter {name:?} contract port does not accept reference {reference:?} of type {kind}"
                    );
                }
                continue;
            }
            if let Value::List(items) = value {
                for item in items {
                    if let Value::Reference(reference) = item {
                        let kind = bindings.get(reference).copied().unwrap_or(InputType::Text);
                        if !list_item_accepts_reference(spec.item_type, kind) {
                            let item_type = spec.item_type.ok_or_else(|| {
                                anyhow!("list parameter {name:?} is missing an item type")
                            })?;
                            bail!(
                                "parameter {name:?} requires {item_type} list items, but reference {reference:?} contains {kind}"
                            );
                        }
                    }
                }
            }
            validate_value(name, value, spec, true, bindings)?;
            if let Some(port) = self.ports().and_then(|ports| ports.inputs.get(name)) {
                if contains_parameter_reference(value) {
                    validate_port_value_with_references(&port.schema, value, bindings)
                        .with_context(|| format!("validating input port {name:?}"))?;
                } else {
                    port.schema
                        .validate_value(value)
                        .with_context(|| format!("validating input port {name:?}"))?;
                    if name == "table" && self.is_builtin_csv_stringify() {
                        validate_literal_csv_table(value)?;
                    }
                }
            }
        }
        self.validate_parameter_alternatives(&invocation.parameters, true)?;
        Ok(())
    }

    fn validate_parameter_alternatives<V: Borrow<Value>>(
        &self,
        values: &BTreeMap<String, V>,
        allow_unknown: bool,
    ) -> Result<()> {
        for rule in &self.parameter_alternatives {
            let possible = rule.any_of.iter().any(|branch| {
                branch
                    .iter()
                    .all(|predicate| match predicate.matches(values) {
                        Some(result) => result,
                        None => allow_unknown,
                    })
            });
            if !possible {
                bail!("applet {:?}: {}", self.name, rule.message);
            }
        }
        Ok(())
    }

    /// Validate resolved values and produce the exact argv vector for the child.
    /// Render the native argument template without resolving runtime bindings.
    pub fn explain_arguments(
        &self,
        values: &BTreeMap<String, serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        fn render(
            nodes: &[ArgumentNode],
            values: &BTreeMap<String, serde_json::Value>,
            out: &mut Vec<serde_json::Value>,
        ) {
            use serde_json::{json, Value as J};
            fn scalar(value: &J) -> J {
                match value {
                    J::String(_) | J::Object(_) => value.clone(),
                    _ => J::String(value.to_string()),
                }
            }
            for node in nodes {
                match node {
                    ArgumentNode::Literal { literal } => out.push(json!(literal)),
                    ArgumentNode::Parameter { parameter } => {
                        if let Some(v) = values.get(parameter) {
                            out.push(scalar(v));
                        }
                    }
                    ArgumentNode::Spread { spread } => {
                        if let Some(v) = values.get(spread) {
                            match v {
                                J::Array(items) => out.extend(items.iter().map(scalar)),
                                _ => out.push(v.clone()),
                            }
                        }
                    }
                    ArgumentNode::JsonParameter { json_parameter } => {
                        if let Some(v) = values.get(json_parameter) {
                            out.push(json!({"json_parameter": v}));
                        }
                    }
                    ArgumentNode::JsonArguments => out.push(json!({"json_arguments": values})),
                    ArgumentNode::PrefixedParameter { prefix, parameter } => {
                        if let Some(v) = values.get(parameter) {
                            match v.as_str() {
                                Some(s) => out.push(json!(format!("{prefix}{s}"))),
                                None => out.push(json!({"prefix": prefix, "value": v})),
                            }
                        }
                    }
                    ArgumentNode::WhenPresent {
                        when_present,
                        append,
                    } => {
                        if values.contains_key(when_present) {
                            render(append, values, out);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        render(&self.arguments, values, &mut out);
        out
    }

    pub fn build_arguments(&self, values: &BTreeMap<String, Value>) -> Result<Vec<String>> {
        let values = self.home_expanded_values(values)?;
        self.validate_argument_values(values.as_ref())?;
        let mut argv = Vec::with_capacity(self.arguments.len());
        for node in &self.arguments {
            append_arguments(node, &values, &mut argv)?;
        }
        Ok(argv)
    }

    /// Build v2 worker arguments without stringifying JSON parameter values.
    /// The returned object contains parameters mapped through `json_parameter`
    /// and `json_arguments` nodes; ordinary arguments retain their usual argv
    /// representation.
    pub(crate) fn build_worker_arguments(
        &self,
        values: &BTreeMap<String, Value>,
    ) -> Result<(Vec<String>, Option<serde_json::Value>)> {
        let values = self.home_expanded_values(values)?;
        self.validate_argument_values(values.as_ref())?;
        let mut arguments = Vec::with_capacity(self.arguments.len());
        let mut typed_values = serde_json::Map::new();
        for node in &self.arguments {
            append_worker_arguments(node, &values, &mut arguments, &mut typed_values)?;
        }
        let value = (!typed_values.is_empty()).then_some(serde_json::Value::Object(typed_values));
        Ok((arguments, value))
    }

    /// Return the supplied, already-resolved parameters as a JSON object for
    /// in-process applet dispatch. Optional parameters remain omitted. The values may
    /// be borrowed (a binding passed by reference is validated and converted in place,
    /// never cloned first); they are copied only when a path needs `~` expanded.
    pub fn parameters_json<V: Borrow<Value>>(
        &self,
        values: &BTreeMap<String, V>,
    ) -> Result<serde_json::Map<String, serde_json::Value>> {
        self.parameters_json_skipping(values, None)
    }

    /// Validate every supplied parameter while omitting one value from the converted
    /// applet argument map. This is used when an in-process applet can consume a typed
    /// binding directly, avoiding a full JSON tree copy for that parameter.
    pub(crate) fn parameters_json_skipping<V: Borrow<Value>>(
        &self,
        values: &BTreeMap<String, V>,
        skipped: Option<&str>,
    ) -> Result<serde_json::Map<String, serde_json::Value>> {
        let needs_home = values.iter().any(|(name, value)| {
            self.is_path_parameter(name)
                && matches!(value.borrow(), Value::String(text) if starts_with_home(text))
        });
        if needs_home {
            let owned = values
                .iter()
                .map(|(name, value)| (name.clone(), value.borrow().clone()))
                .collect::<BTreeMap<_, _>>();
            let expanded = self.home_expanded_values(&owned)?;
            return self.converted_parameters_skipping(expanded.as_ref(), skipped);
        }
        self.converted_parameters_skipping(values, skipped)
    }

    fn converted_parameters_skipping<V: Borrow<Value>>(
        &self,
        values: &BTreeMap<String, V>,
        skipped: Option<&str>,
    ) -> Result<serde_json::Map<String, serde_json::Value>> {
        self.validate_argument_values_skipping_json_port(values, skipped)?;
        values
            .iter()
            .filter(|(name, _)| skipped != Some(name.as_str()))
            .map(|(name, value)| Ok((name.clone(), crate::structured::to_json(value.borrow())?)))
            .collect()
    }

    /// Whether the manifest declares this parameter with the `path` type. Only such
    /// parameters have a leading `~/` expanded to the home directory; string and
    /// list parameters, and literal argv text, keep `~` as written.
    pub fn is_path_parameter(&self, name: &str) -> bool {
        self.parameters
            .get(name)
            .is_some_and(|spec| spec.kind == ParameterType::Path)
    }

    /// The supplied values with a leading `~` expanded in path-typed parameters.
    /// Borrowed when nothing needs expanding, so ordinary calls allocate nothing.
    fn home_expanded_values<'a>(
        &self,
        values: &'a BTreeMap<String, Value>,
    ) -> Result<Cow<'a, BTreeMap<String, Value>>> {
        let needs_home = |name: &str, value: &Value| {
            self.is_path_parameter(name)
                && matches!(value, Value::String(text) if starts_with_home(text))
        };
        if !values.iter().any(|(name, value)| needs_home(name, value)) {
            return Ok(Cow::Borrowed(values));
        }
        let mut owned = values.clone();
        for (name, value) in owned.iter_mut() {
            if !self.is_path_parameter(name) {
                continue;
            }
            if let Value::String(text) = value {
                if starts_with_home(text) {
                    let expanded = crate::home::expand_home_path(text)
                        .with_context(|| format!("parameter {name:?}"))?;
                    *text = expanded.into_os_string().into_string().map_err(|_| {
                        anyhow!("parameter {name:?}: the home directory is not UTF-8")
                    })?;
                }
            }
        }
        Ok(Cow::Owned(owned))
    }

    /// Build argv for immediate Command construction without cloning borrowed text.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn build_arguments_borrowed<'a>(
        &'a self,
        values: &'a BTreeMap<String, Value>,
    ) -> Result<Vec<Cow<'a, str>>> {
        let values = match self.home_expanded_values(values)? {
            Cow::Borrowed(values) => values,
            // An expanded path is an owned string, so the owned builder is used.
            Cow::Owned(owned) => {
                return Ok(self
                    .build_arguments(&owned)?
                    .into_iter()
                    .map(Cow::Owned)
                    .collect());
            }
        };
        self.validate_argument_values(values)?;
        let mut argv = Vec::with_capacity(self.arguments.len());
        for node in &self.arguments {
            append_arguments_borrowed(node, values, &mut argv)?;
        }
        Ok(argv)
    }

    fn validate_argument_values<V: Borrow<Value>>(
        &self,
        values: &BTreeMap<String, V>,
    ) -> Result<()> {
        self.validate_argument_values_skipping_json_port(values, None)
    }

    fn validate_argument_values_skipping_json_port<V: Borrow<Value>>(
        &self,
        values: &BTreeMap<String, V>,
        skipped_json_port: Option<&str>,
    ) -> Result<()> {
        // Both maps are ordered. Merge their keys to find the first unknown
        // supplied name in linear time while preserving the old error order.
        let supplied_names = values.keys();
        let mut parameter_names = self.parameters.keys().peekable();
        for name in supplied_names {
            while parameter_names
                .peek()
                .is_some_and(|parameter| parameter.as_str() < name.as_str())
            {
                parameter_names.next();
            }
            if parameter_names
                .peek()
                .is_none_or(|parameter| parameter.as_str() != name.as_str())
            {
                bail!("applet {:?} has no parameter {name:?}", self.name);
            }
        }

        let mut supplied = values.iter().peekable();
        for (name, spec) in &self.parameters {
            while supplied
                .peek()
                .is_some_and(|(supplied_name, _)| supplied_name.as_str() < name.as_str())
            {
                supplied.next();
            }
            let value = match supplied.peek() {
                Some((supplied_name, value)) if supplied_name.as_str() == name.as_str() => {
                    let value: &Value = (*value).borrow();
                    supplied.next();
                    Some(value)
                }
                _ => None,
            };
            match value {
                None if spec.required => {
                    bail!("applet {:?} requires parameter {name:?}", self.name)
                }
                None => {}
                Some(value) => {
                    validate_value(name, value, spec, false, &BTreeMap::new())?;
                    // Resolved values are checked explicitly, so the first-token
                    // rule does not depend on the static path's deferral.
                    if let Value::List(items) = value {
                        check_first_token(name, spec, items)?;
                        check_option_items(name, spec, items, false)?;
                    }
                    if let Some(port) = self.ports().and_then(|ports| ports.inputs.get(name)) {
                        if skipped_json_port == Some(name.as_str())
                            && port.schema.kind == crate::contracts::OutputType::Json
                            && !contains_parameter_reference(value)
                        {
                            // A reference-free AST JSON value is already a valid JSON
                            // representation. Keep schema validation, but avoid creating
                            // a serde_json tree solely to validate a `json` port.
                            port.schema.validate()?;
                        } else {
                            port.schema
                                .validate_value(value)
                                .with_context(|| format!("validating input port {name:?}"))?;
                        }
                    }
                }
            }
        }
        self.validate_parameter_alternatives(values, false)?;
        Ok(())
    }
}

fn parameter_schema(
    kind: ParameterType,
    fields: Option<&BTreeMap<String, ParameterFieldSpec>>,
) -> serde_json::Value {
    match kind {
        ParameterType::String => serde_json::json!({"type": "string", "pattern": "^[^\\u0000]*$"}),
        ParameterType::Path => {
            serde_json::json!({"type": "string", "format":"path", "minLength":1, "pattern": "^[^\\u0000]+$"})
        }
        ParameterType::Integer => serde_json::json!({
            "type": "integer", "minimum": i64::MIN, "maximum": i64::MAX
        }),
        ParameterType::UnsignedInteger => serde_json::json!({
            "type": "integer", "minimum": 0, "maximum": usize::MAX as u64
        }),
        ParameterType::Number => serde_json::json!({"type": "number"}),
        ParameterType::Boolean => serde_json::json!({"type": "boolean"}),
        ParameterType::List => serde_json::json!({"type": "array"}),
        ParameterType::Json => serde_json::json!({}),
        ParameterType::Record => {
            let empty_fields = BTreeMap::new();
            let fields = fields.unwrap_or(&empty_fields);
            let properties = fields
                .iter()
                .map(|(name, field)| (name.clone(), parameter_field_schema(field)))
                .collect::<serde_json::Map<_, _>>();
            let required = fields
                .iter()
                .filter_map(|(name, field)| field.required.then_some(name))
                .collect::<Vec<_>>();
            serde_json::json!({
                "type":"object", "properties":properties,
                "required":required, "additionalProperties":false
            })
        }
        ParameterType::Scalar => serde_json::json!({
            "anyOf": [parameter_schema(ParameterType::String, None),
                parameter_schema(ParameterType::Integer, None), {"type":"number"},
                parameter_schema(ParameterType::Boolean, None)]
        }),
    }
}

fn parameter_field_schema(field: &ParameterFieldSpec) -> serde_json::Value {
    let mut schema = if field.kind == ParameterType::Record && field.fields.is_none() {
        serde_json::json!({"type":"object","properties":{},"required":[],"additionalProperties":false})
    } else {
        parameter_schema(field.kind, field.fields.as_ref())
    };
    if let Some(additional) = &field.additional_properties {
        schema["additionalProperties"] = parameter_field_schema(additional);
    }
    if let Some(minimum) = field.min_properties {
        schema["minProperties"] = minimum.into();
    }
    if let Some(maximum) = field.max_properties {
        schema["maxProperties"] = maximum.into();
    }
    if field.nonempty {
        schema["minLength"] = 1.into();
        schema["pattern"] = "^[^\\u0000]*$".into();
        schema["not"] = serde_json::json!({
            "pattern": OPEN_OBJECT_NONEMPTY_WHITESPACE_PATTERN
        });
    }
    schema
}

/// Check whether a typed reference can satisfy an applet parameter. JSON is
/// deliberately deferred: its runtime value may satisfy any parameter type,
/// but a partial JSON input is not itself proof of that value's shape. Runtime
/// validation checks the resolved value before invocation.
fn parameter_accepts_reference(
    expected: ParameterType,
    item_type: Option<ParameterType>,
    actual: InputType,
) -> bool {
    if actual == InputType::Never {
        return true;
    }
    if actual == InputType::Json {
        return true;
    }
    matches!(
        (expected, actual),
        (ParameterType::String | ParameterType::Path, InputType::Text)
            | (ParameterType::Integer, InputType::Integer)
            | (
                ParameterType::Number,
                InputType::Integer | InputType::UnsignedInteger | InputType::Usize
            )
            | (
                ParameterType::UnsignedInteger,
                InputType::Integer | InputType::UnsignedInteger | InputType::Usize
            )
            | (ParameterType::Boolean, InputType::Boolean)
            | (
                ParameterType::Scalar,
                InputType::Text | InputType::Integer | InputType::Boolean
            )
            | (
                ParameterType::Json,
                InputType::Text
                    | InputType::Integer
                    | InputType::UnsignedInteger
                    | InputType::Usize
                    | InputType::Boolean
                    | InputType::TextList
                    | InputType::IntegerList
                    | InputType::UnsignedIntegerList
                    | InputType::UsizeList
                    | InputType::JsonList
            )
            | (ParameterType::Record, InputType::Json)
    ) || (expected == ParameterType::List
        && actual == InputType::TextList
        && matches!(
            item_type,
            Some(ParameterType::String | ParameterType::Path | ParameterType::Scalar)
        ))
        || (expected == ParameterType::List
            && actual == InputType::IntegerList
            && matches!(
                item_type,
                Some(
                    ParameterType::Integer
                        | ParameterType::UnsignedInteger
                        | ParameterType::Number
                        | ParameterType::Scalar
                )
            ))
        || (expected == ParameterType::List
            && actual == InputType::UnsignedIntegerList
            && item_type == Some(ParameterType::UnsignedInteger))
        || (expected == ParameterType::List
            && actual == InputType::IntegerList
            && item_type == Some(ParameterType::UnsignedInteger))
        || (expected == ParameterType::List
            && actual == InputType::UsizeList
            && item_type == Some(ParameterType::UnsignedInteger))
        || (expected == ParameterType::List
            && actual == InputType::UsizeList
            && item_type == Some(ParameterType::Number))
        || (expected == ParameterType::List
            && actual == InputType::UnsignedIntegerList
            && item_type == Some(ParameterType::Number))
        || (expected == ParameterType::List
            && actual == InputType::JsonList
            && matches!(item_type, Some(ParameterType::Json | ParameterType::Number)))
        || (expected == ParameterType::List
            && item_type == Some(ParameterType::Json)
            && matches!(
                actual,
                InputType::TextList
                    | InputType::IntegerList
                    | InputType::UnsignedIntegerList
                    | InputType::UsizeList
                    | InputType::JsonList
            ))
}

/// A reference used as one list item must resolve to a single scalar of the
/// declared item type. Whole-list JSON references are handled by
/// `parameter_accepts_reference`; list-valued references inside a list are
/// intentionally unsupported.
fn list_item_accepts_reference(item_type: Option<ParameterType>, actual: InputType) -> bool {
    if actual == InputType::Never {
        return true;
    }
    if matches!(item_type, None | Some(ParameterType::Json)) {
        // Every declared input except raw bytes has a JSON representation. A
        // JSON or untyped list item may be any of those values, including nested arrays.
        return actual != InputType::Bytes;
    }
    if actual == InputType::Json {
        // A JSON reference is an aggregate at this boundary. Whole-list JSON
        // references may defer their shape check, but a scalar list item must
        // have a statically scalar input type.
        return false;
    }
    matches!(
        (item_type, actual),
        (
            Some(ParameterType::String | ParameterType::Path),
            InputType::Text
        ) | (Some(ParameterType::Integer), InputType::Integer)
            | (
                Some(ParameterType::Number),
                InputType::Integer | InputType::UnsignedInteger | InputType::Usize
            )
            | (
                Some(ParameterType::UnsignedInteger),
                InputType::Integer | InputType::UnsignedInteger | InputType::Usize
            )
            | (Some(ParameterType::Boolean), InputType::Boolean)
            | (
                Some(ParameterType::Scalar),
                InputType::Text | InputType::Integer | InputType::Boolean
            )
    )
}

fn validate_value(
    name: &str,
    value: &Value,
    spec: &ParameterSpec,
    allow_reference_items: bool,
    bindings: &BTreeMap<String, InputType>,
) -> Result<()> {
    let valid = matches!(
        (spec.kind, value),
        (
            ParameterType::String | ParameterType::Path,
            Value::String(_)
        ) | (ParameterType::Integer, Value::Integer(_))
            | (ParameterType::Number, Value::Integer(_) | Value::Number(_))
            | (
                ParameterType::Scalar,
                Value::String(_) | Value::Integer(_) | Value::Number(_) | Value::Bool(_)
            )
            | (ParameterType::Boolean, Value::Bool(_))
            | (ParameterType::List, Value::List(_))
            | (
                ParameterType::Json,
                Value::String(_)
                    | Value::Integer(_)
                    | Value::Number(_)
                    | Value::Bool(_)
                    | Value::List(_)
                    | Value::Record(_)
                    | Value::Null
            )
            | (ParameterType::Record, Value::Record(_))
    ) || matches!((spec.kind, value), (ParameterType::Integer, Value::Number(number)) if number.as_i64().is_some())
        || matches!((spec.kind, value), (ParameterType::Number, Value::Number(number)) if number.as_f64().is_some_and(f64::is_finite))
        || matches!((spec.kind, value), (ParameterType::UnsignedInteger, Value::Integer(number)) if *number >= 0 && *number as u64 <= usize::MAX as u64)
        || matches!((spec.kind, value), (ParameterType::UnsignedInteger, Value::Number(number)) if number.as_u64().is_some_and(|number| number <= usize::MAX as u64));
    if !valid {
        bail!(
            "parameter {name:?} expects {}, got {}",
            spec.kind,
            value_kind(value)
        );
    }
    if matches!(
        spec.kind,
        ParameterType::Integer | ParameterType::UnsignedInteger | ParameterType::Number
    ) {
        validate_numeric_bounds(name, value, spec.minimum.as_ref(), spec.maximum.as_ref())?;
    }
    if spec.kind == ParameterType::Json
        && allow_reference_items
        && contains_parameter_reference(value)
    {
        validate_json_references(value, bindings)
            .with_context(|| format!("validating JSON parameter {name:?}"))?;
    }
    if let Value::String(string) = value {
        if string.contains('\0') {
            bail!("parameter {name:?} contains a NUL byte, which cannot be passed in argv");
        }
        if spec.kind == ParameterType::Path && string.is_empty() {
            bail!("path parameter {name:?} must be nonempty");
        }
        if spec.nonempty && string.trim().is_empty() {
            bail!("parameter {name:?} must be nonempty text");
        }
        if let Some(minimum) = spec.min_length {
            let length = string.chars().count();
            if length < minimum {
                bail!("parameter {name:?} needs at least {minimum} character(s)");
            }
        }
        if let Some(values) = &spec.enum_values {
            if !values.iter().any(|allowed| allowed == string) {
                bail!("parameter {name:?} must be one of {values:?}, got {string:?}");
            }
        }
        if let Some(pattern) = spec.pattern {
            if !pattern.matches(string) {
                let expected = match pattern {
                    StringPattern::OctalMode => "1 to 4 ASCII octal digits",
                    StringPattern::HexColorOptionalHash => {
                        "six ASCII hexadecimal digits, optionally prefixed with #"
                    }
                };
                bail!("parameter {name:?} must contain {expected}");
            }
        }
    }
    if let (ParameterType::Record, Value::Record(values)) = (spec.kind, value) {
        let empty_fields = BTreeMap::new();
        validate_record_parameter(
            name,
            values,
            RecordConstraints {
                fields: spec.fields.as_ref().unwrap_or(&empty_fields),
                additional_properties: spec.additional_properties.as_deref(),
                min_properties: spec.min_properties,
                max_properties: spec.max_properties,
            },
            ValidationContext {
                allow_references: allow_reference_items,
                bindings,
            },
        )?;
    }
    if let Some(schema) = &spec.schema {
        schema
            .validate_value(
                value,
                &format!("parameter {name:?}"),
                allow_reference_items,
                bindings,
            )
            .with_context(|| format!("validating parameter {name:?} schema"))?;
    }
    if let (ParameterType::List, Value::List(items)) = (spec.kind, value) {
        let item_type = spec
            .item_type
            .ok_or_else(|| anyhow!("list parameter {name:?} is missing an item type"))?;
        if allow_reference_items && item_type == ParameterType::Json {
            validate_json_references(value, bindings)
                .with_context(|| format!("validating JSON list parameter {name:?}"))?;
        }
        let mut contains_nul = false;
        for item in items {
            let valid_item = if item_type == ParameterType::Json {
                crate::structured::literal(item)
                    || allow_reference_items && contains_parameter_reference(item)
            } else {
                is_scalar_type(item, item_type)
            };
            if !(valid_item
                || allow_reference_items
                    && matches!(
                        item_type,
                        ParameterType::String
                            | ParameterType::Path
                            | ParameterType::Integer
                            | ParameterType::UnsignedInteger
                            | ParameterType::Number
                            | ParameterType::Boolean
                            | ParameterType::Json
                            | ParameterType::Scalar
                    )
                    && matches!(item, Value::Reference(_)))
            {
                bail!(
                    "parameter {name:?} contains an item that is not {}",
                    item_type
                );
            }
            contains_nul |= matches!(item, Value::String(string) if string.contains('\0'));
            if item_type == ParameterType::Path
                && matches!(item, Value::String(string) if string.is_empty())
            {
                bail!("parameter {name:?} contains an empty path item");
            }
        }
        if contains_nul {
            bail!("parameter {name:?} contains a NUL byte, which cannot be passed in argv");
        }
        if let Some(minimum) = spec.min_items {
            if items.len() < minimum {
                bail!("parameter {name:?} needs at least {minimum} item(s)");
            }
        }
        // A reference first item is deferred: validate_argument_values checks the
        // resolved list (with references disallowed) before any argv is built.
        if !matches!(items.first(), Some(Value::Reference(_))) {
            check_first_token(name, spec, items)?;
        }
        check_option_items(name, spec, items, allow_reference_items)?;
    }
    Ok(())
}

fn numeric_bound(value: &serde_json::Number) -> Result<()> {
    if value.as_f64().is_some_and(f64::is_finite) {
        Ok(())
    } else {
        bail!("numeric bounds must be finite JSON numbers");
    }
}

fn validate_numeric_bounds(
    name: &str,
    value: &Value,
    minimum: Option<&serde_json::Number>,
    maximum: Option<&serde_json::Number>,
) -> Result<()> {
    if let Some(minimum) = minimum {
        let ordering = crate::contracts::compare_numeric_value_to_number(value, minimum)
            .ok_or_else(|| anyhow!("parameter {name:?} must be a finite number"))?;
        if ordering == std::cmp::Ordering::Less {
            bail!("parameter {name:?} is below its minimum of {minimum}");
        }
    }
    if let Some(maximum) = maximum {
        let ordering = crate::contracts::compare_numeric_value_to_number(value, maximum)
            .ok_or_else(|| anyhow!("parameter {name:?} must be a finite number"))?;
        if ordering == std::cmp::Ordering::Greater {
            bail!("parameter {name:?} is above its maximum of {maximum}");
        }
    }
    Ok(())
}

/// Enforce a list's first-token rules on the list's values. The whole first item
/// is compared, exactly and case-insensitively, against the allow or deny list.
/// There is no word extraction: a sub-word can hide a dispatcher, and a leading
/// `-` is an option to the tool, so a first item that is empty, whitespace-only,
/// or starts with `-` is refused whenever a rule applies. The check fails closed:
/// a missing first item (for an allow list), a non-text first item, or an
/// unresolved reference is an error, never a pass. Callers run it on resolved
/// values before any argument is rendered.
fn check_first_token(name: &str, spec: &ParameterSpec, items: &[Value]) -> Result<()> {
    if spec.allow_first_token.is_empty() && spec.deny_first_token.is_empty() {
        return Ok(());
    }
    match items.first() {
        None if !spec.allow_first_token.is_empty() => {
            bail!("parameter {name:?} requires a first item")
        }
        None => Ok(()),
        Some(Value::String(first)) => {
            if first.trim().is_empty() {
                bail!("parameter {name:?} first item must not be empty");
            }
            if first.trim_start().starts_with('-') {
                bail!(
                    "parameter {name:?} first item {first:?} starts with '-' and would be read as an option"
                );
            }
            if !spec.allow_first_token.is_empty()
                && !spec
                    .allow_first_token
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(first))
            {
                bail!(
                    "parameter {name:?} first item must be one of {:?}, got {first:?}",
                    spec.allow_first_token
                );
            }
            if spec
                .deny_first_token
                .iter()
                .any(|denied| denied.eq_ignore_ascii_case(first))
            {
                bail!("parameter {name:?} first item {first:?} is refused");
            }
            Ok(())
        }
        Some(other) => bail!(
            "parameter {name:?} first item must be resolved text when first-token rules apply, got {}",
            value_kind(other)
        ),
    }
}

/// Refuse list items that a tool would read as an option or as a command batch.
/// The rule applies to every item, not only the first, because a later
/// `--batch` or `;`-separated command still runs. A plain number may start with
/// `-` (for example a resize amount), but nothing else may. Separators and
/// control bytes are refused everywhere. `allow_references` is true for the
/// static check; at argument-build time every item must already be text.
fn check_option_items(
    name: &str,
    spec: &ParameterSpec,
    items: &[Value],
    allow_references: bool,
) -> Result<()> {
    if !spec.forbid_option_items {
        return Ok(());
    }
    for (index, item) in items.iter().enumerate() {
        let text = match item {
            Value::String(text) => text,
            Value::Reference(_) if allow_references => continue,
            other => bail!(
                "parameter {name:?} item {index} must be resolved text when option rules apply, got {}",
                value_kind(other)
            ),
        };
        if text.contains([';', '\n', '\r', '\0']) {
            bail!("parameter {name:?} item {index} contains a command separator or control byte");
        }
        let trimmed = text.trim();
        if trimmed.starts_with('-') && !is_plain_number(trimmed) {
            bail!(
                "parameter {name:?} item {index} {text:?} would be read as an option; only plain numbers may start with '-'"
            );
        }
    }
    Ok(())
}

/// `-?[0-9]+(\.[0-9]+)?%?`, the number shapes a resize or move amount uses.
fn is_plain_number(text: &str) -> bool {
    let text = text.strip_suffix('%').unwrap_or(text);
    let text = text.strip_prefix('-').unwrap_or(text);
    let mut parts = text.splitn(2, '.');
    let integer = parts.next().unwrap_or("");
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    digits(integer) && parts.next().is_none_or(digits)
}

#[derive(Clone, Copy)]
struct RecordConstraints<'a> {
    fields: &'a BTreeMap<String, ParameterFieldSpec>,
    additional_properties: Option<&'a ParameterFieldSpec>,
    min_properties: Option<usize>,
    max_properties: Option<usize>,
}

#[derive(Clone, Copy)]
struct ValidationContext<'a> {
    allow_references: bool,
    bindings: &'a BTreeMap<String, InputType>,
}

// Keep the recursive map policy and reference context explicit at each level.
fn validate_record_parameter(
    name: &str,
    values: &BTreeMap<String, Value>,
    constraints: RecordConstraints<'_>,
    context: ValidationContext<'_>,
) -> Result<()> {
    if let Some(minimum) = constraints.min_properties {
        if values.len() < minimum {
            bail!("parameter {name:?} needs at least {minimum} properties");
        }
    }
    if let Some(maximum) = constraints.max_properties {
        if values.len() > maximum {
            bail!("parameter {name:?} allows at most {maximum} properties");
        }
    }
    for (field_name, field) in constraints.fields {
        match values.get(field_name) {
            None if field.required => {
                bail!("parameter {name:?} is missing required field {field_name:?}")
            }
            None => {}
            Some(value) => {
                validate_parameter_field(&format!("{name}.{field_name}"), value, field, context)?
            }
        }
    }
    for (field_name, value) in values {
        if !constraints.fields.contains_key(field_name) {
            if let Some(field) = constraints.additional_properties {
                validate_parameter_field(&format!("{name}.{field_name}"), value, field, context)?;
                continue;
            }
            bail!("parameter {name:?} has undeclared field {field_name:?}");
        }
    }
    Ok(())
}

fn validate_parameter_field(
    name: &str,
    value: &Value,
    field: &ParameterFieldSpec,
    context: ValidationContext<'_>,
) -> Result<()> {
    if let Value::Reference(reference) = value {
        if context.allow_references {
            let kind = context
                .bindings
                .get(reference)
                .copied()
                .unwrap_or(InputType::Text);
            if !parameter_accepts_reference(field.kind, None, kind) {
                bail!(
                    "record field {name:?} expects {}, but reference {reference:?} contains {kind}",
                    field.kind
                );
            }
            return Ok(());
        }
    }
    let valid = match field.kind {
        ParameterType::String | ParameterType::Path => matches!(value, Value::String(_)),
        ParameterType::Integer => {
            matches!(value, Value::Integer(_))
                || matches!(value, Value::Number(number) if number.as_i64().is_some())
        }
        ParameterType::Number => {
            matches!(value, Value::Integer(_))
                || matches!(value, Value::Number(number) if number.as_f64().is_some_and(f64::is_finite))
        }
        ParameterType::UnsignedInteger => {
            matches!(value, Value::Integer(number) if *number >= 0 && *number as u64 <= usize::MAX as u64)
                || matches!(value, Value::Number(number) if number.as_u64().is_some_and(|number| number <= usize::MAX as u64))
        }
        ParameterType::Boolean => matches!(value, Value::Bool(_)),
        ParameterType::Json => matches!(
            value,
            Value::String(_)
                | Value::Integer(_)
                | Value::Number(_)
                | Value::Bool(_)
                | Value::List(_)
                | Value::Record(_)
                | Value::Null
        ),
        ParameterType::Record => matches!(value, Value::Record(_)),
        ParameterType::Scalar => matches!(
            value,
            Value::String(_) | Value::Integer(_) | Value::Number(_) | Value::Bool(_)
        ),
        ParameterType::List => false,
    };
    if !valid {
        bail!(
            "record field {name:?} expects {}, got {}",
            field.kind,
            value_kind(value)
        );
    }
    if let Value::String(string) = value {
        if string.contains('\0') {
            bail!("record field {name:?} contains a NUL byte");
        }
        if field.kind == ParameterType::Path && string.is_empty() {
            bail!("path field {name:?} must be nonempty");
        }
        if field.nonempty && string.trim().is_empty() {
            bail!("field {name:?} must be nonempty");
        }
    }
    if field.kind == ParameterType::Json
        && context.allow_references
        && contains_parameter_reference(value)
    {
        validate_json_references(value, context.bindings)
            .with_context(|| format!("validating JSON field {name:?}"))?;
    }
    if field.kind == ParameterType::Record {
        let Value::Record(values) = value else {
            unreachable!("type checked above")
        };
        let empty_fields = BTreeMap::new();
        validate_record_parameter(
            name,
            values,
            RecordConstraints {
                fields: field.fields.as_ref().unwrap_or(&empty_fields),
                additional_properties: field.additional_properties.as_deref(),
                min_properties: field.min_properties,
                max_properties: field.max_properties,
            },
            context,
        )?;
    }
    Ok(())
}

fn is_scalar_type(value: &Value, expected: ParameterType) -> bool {
    matches!(
        (expected, value),
        (ParameterType::String, Value::String(_))
            | (ParameterType::Path, Value::String(_))
            | (ParameterType::Integer, Value::Integer(_))
            | (ParameterType::Number, Value::Integer(_) | Value::Number(_))
            | (ParameterType::Boolean, Value::Bool(_))
            | (
                ParameterType::Json,
                Value::String(_)
                    | Value::Integer(_)
                    | Value::Number(_)
                    | Value::Bool(_)
                    | Value::List(_)
                    | Value::Record(_)
                    | Value::Null
            )
            | (
                ParameterType::Scalar,
                Value::String(_) | Value::Integer(_) | Value::Number(_) | Value::Bool(_)
            )
    ) || matches!((expected, value), (ParameterType::Integer, Value::Number(number)) if number.as_i64().is_some())
        || matches!((expected, value), (ParameterType::Number, Value::Number(number)) if number.as_f64().is_some_and(f64::is_finite))
        || matches!((expected, value), (ParameterType::UnsignedInteger, Value::Integer(number)) if *number >= 0 && *number as u64 <= usize::MAX as u64)
        || matches!((expected, value), (ParameterType::UnsignedInteger, Value::Number(number)) if number.as_u64().is_some_and(|number| number <= usize::MAX as u64))
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "string",
        Value::Integer(_) => "integer",
        Value::Number(number) if is_exact_integer_number(number) => "integer",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::List(_) => "list",
        Value::Reference(_) => "reference",
        Value::Record(_) | Value::Null => "json",
    }
}

/// Render `prefix` followed by a validated path parameter as one argument.
fn prefixed_argument(
    prefix: &str,
    values: &BTreeMap<String, Value>,
    parameter: &str,
) -> Result<String> {
    let value = values
        .get(parameter)
        .ok_or_else(|| anyhow!("missing parameter {parameter:?}"))?;
    let Value::String(path) = value else {
        bail!("prefixed parameter {parameter:?} must be text");
    };
    check_prefixed_path(parameter, path)?;
    Ok(format!("{prefix}{path}"))
}

fn prefixed_parameter_names<'a>(nodes: &'a [ArgumentNode], out: &mut Vec<&'a str>) {
    for node in nodes {
        match node {
            ArgumentNode::PrefixedParameter { parameter, .. } => out.push(parameter),
            ArgumentNode::WhenPresent { append, .. } => prefixed_parameter_names(append, out),
            _ => {}
        }
    }
}

/// A prefixed value is appended to a tool's own address or mini-language, so it
/// must be a plain absolute path. Address syntax treats `,`, `:` and `!` as
/// separators and options, and whitespace or control bytes as delimiters, so
/// those are refused here, before any process starts. `..` components are
/// refused so the path cannot climb out of the directory it names.
fn check_prefixed_path(parameter: &str, path: &str) -> Result<()> {
    if path.len() < 2 || !path.starts_with('/') {
        bail!("parameter {parameter:?} must be an absolute path below /");
    }
    if path
        .chars()
        .any(|c| matches!(c, ',' | ':' | '!') || c.is_whitespace() || c.is_control())
    {
        bail!(
            "parameter {parameter:?} contains a character reserved by address syntax (, : ! whitespace or control)"
        );
    }
    if path.split('/').any(|part| part == "..") {
        bail!("parameter {parameter:?} must not contain .. components");
    }
    Ok(())
}

/// Whether a path value begins with the home shorthand: `~`, `~/`, or `~\` on Windows.
/// `~user` is not a home shorthand and is never expanded.
fn starts_with_home(text: &str) -> bool {
    text == "~" || text.starts_with("~/") || (cfg!(windows) && text.starts_with("~\\"))
}

fn append_arguments(
    node: &ArgumentNode,
    values: &BTreeMap<String, Value>,
    out: &mut Vec<String>,
) -> Result<()> {
    match node {
        ArgumentNode::Literal { literal } => out.push(literal.clone()),
        ArgumentNode::Parameter { parameter } => {
            let value = values
                .get(parameter)
                .ok_or_else(|| anyhow!("missing parameter {parameter:?}"))?;
            out.push(value_to_string(value)?);
        }
        ArgumentNode::Spread { spread } => {
            let value = values
                .get(spread)
                .ok_or_else(|| anyhow!("missing parameter {spread:?}"))?;
            let Value::List(items) = value else {
                bail!("parameter {spread:?} must be a list")
            };
            out.reserve(items.len());
            for item in items {
                out.push(value_to_string(item)?);
            }
        }
        ArgumentNode::JsonParameter { json_parameter } => {
            let value = values
                .get(json_parameter)
                .ok_or_else(|| anyhow!("missing parameter {json_parameter:?}"))?;
            out.push(json_value_to_string(value)?);
        }
        ArgumentNode::JsonArguments => out.push(json_arguments_to_string(values)?),
        ArgumentNode::PrefixedParameter { prefix, parameter } => {
            out.push(prefixed_argument(prefix, values, parameter)?);
        }
        ArgumentNode::WhenPresent {
            when_present,
            append,
        } => {
            if values.contains_key(when_present) {
                for child in append {
                    append_arguments(child, values, out)?;
                }
            }
        }
    }
    Ok(())
}

fn append_worker_arguments(
    node: &ArgumentNode,
    values: &BTreeMap<String, Value>,
    arguments: &mut Vec<String>,
    typed_values: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    match node {
        ArgumentNode::Literal { literal } => arguments.push(literal.clone()),
        ArgumentNode::Parameter { parameter } => {
            let value = values
                .get(parameter)
                .ok_or_else(|| anyhow!("missing parameter {parameter:?}"))?;
            arguments.push(value_to_string(value)?);
        }
        ArgumentNode::Spread { spread } => {
            let value = values
                .get(spread)
                .ok_or_else(|| anyhow!("missing parameter {spread:?}"))?;
            let Value::List(items) = value else {
                bail!("parameter {spread:?} must be a list")
            };
            arguments.reserve(items.len());
            for item in items {
                arguments.push(value_to_string(item)?);
            }
        }
        ArgumentNode::JsonParameter { json_parameter } => {
            let value = values
                .get(json_parameter)
                .ok_or_else(|| anyhow!("missing parameter {json_parameter:?}"))?;
            typed_values.insert(json_parameter.clone(), crate::structured::to_json(value)?);
        }
        ArgumentNode::JsonArguments => {
            for (name, value) in values {
                typed_values.insert(name.clone(), crate::structured::to_json(value)?);
            }
        }
        ArgumentNode::PrefixedParameter { prefix, parameter } => {
            arguments.push(prefixed_argument(prefix, values, parameter)?);
        }
        ArgumentNode::WhenPresent {
            when_present,
            append,
        } => {
            if values.contains_key(when_present) {
                for child in append {
                    append_worker_arguments(child, values, arguments, typed_values)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn append_arguments_borrowed<'a>(
    node: &'a ArgumentNode,
    values: &'a BTreeMap<String, Value>,
    out: &mut Vec<Cow<'a, str>>,
) -> Result<()> {
    match node {
        ArgumentNode::Literal { literal } => out.push(Cow::Borrowed(literal)),
        ArgumentNode::Parameter { parameter } => {
            let value = values
                .get(parameter)
                .ok_or_else(|| anyhow!("missing parameter {parameter:?}"))?;
            out.push(value_to_cow(value)?);
        }
        ArgumentNode::Spread { spread } => {
            let value = values
                .get(spread)
                .ok_or_else(|| anyhow!("missing parameter {spread:?}"))?;
            let Value::List(items) = value else {
                bail!("parameter {spread:?} must be a list")
            };
            out.reserve(items.len());
            for item in items {
                out.push(value_to_cow(item)?);
            }
        }
        ArgumentNode::JsonParameter { json_parameter } => {
            let value = values
                .get(json_parameter)
                .ok_or_else(|| anyhow!("missing parameter {json_parameter:?}"))?;
            out.push(Cow::Owned(json_value_to_string(value)?));
        }
        ArgumentNode::JsonArguments => {
            out.push(Cow::Owned(json_arguments_to_string(values)?));
        }
        ArgumentNode::PrefixedParameter { prefix, parameter } => {
            out.push(Cow::Owned(prefixed_argument(prefix, values, parameter)?));
        }
        ArgumentNode::WhenPresent {
            when_present,
            append,
        } => {
            if values.contains_key(when_present) {
                for child in append {
                    append_arguments_borrowed(child, values, out)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn value_to_cow(value: &Value) -> Result<Cow<'_, str>> {
    match value {
        Value::String(value) => Ok(Cow::Borrowed(value)),
        Value::Integer(value) => Ok(Cow::Owned(value.to_string())),
        Value::Number(value) if is_exact_integer_number(value) => Ok(Cow::Owned(value.to_string())),
        Value::Bool(value) => Ok(Cow::Borrowed(if *value { "true" } else { "false" })),
        Value::List(_) => bail!("cannot use a list as one argument"),
        Value::Reference(_) => bail!("unresolved reference cannot become an argument"),
        Value::Record(_) | Value::Null | Value::Number(_) => {
            bail!("select a typed scalar or encode JSON before passing an argument")
        }
    }
}

fn value_to_string(value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Integer(n) => Ok(n.to_string()),
        Value::Number(n) if is_exact_integer_number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::List(_) => bail!("cannot use a list as one argument"),
        Value::Reference(_) => bail!("unresolved reference cannot become an argument"),
        Value::Record(_) | Value::Null | Value::Number(_) => {
            bail!("select a typed scalar or encode JSON before passing an argument")
        }
    }
}

fn json_value_to_string(value: &Value) -> Result<String> {
    let json = crate::structured::to_json(value)?;
    Ok(serde_json::to_string(&json)?)
}

fn json_arguments_to_string(values: &BTreeMap<String, Value>) -> Result<String> {
    let object = values
        .iter()
        .map(|(name, value)| Ok((name.clone(), crate::structured::to_json(value)?)))
        .collect::<Result<serde_json::Map<_, _>>>()?;
    Ok(serde_json::to_string(&serde_json::Value::Object(object))?)
}

fn deserialize_unique_map<'de, D, K, V>(
    deserializer: D,
) -> std::result::Result<BTreeMap<K, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Ord + std::fmt::Display,
    V: Deserialize<'de>,
{
    struct UniqueMapVisitor<K, V>(std::marker::PhantomData<(K, V)>);

    impl<'de, K, V> serde::de::Visitor<'de> for UniqueMapVisitor<K, V>
    where
        K: Deserialize<'de> + Ord + std::fmt::Display,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map with unique keys")
        }

        fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = access.next_entry()? {
                let key: K = key;
                if values.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!("duplicate key {key}")));
                }
                values.insert(key, value);
            }
            Ok(values)
        }
    }

    deserializer.deserialize_map(UniqueMapVisitor(std::marker::PhantomData))
}

fn deserialize_unique_optional_map<'de, D, K, V>(
    deserializer: D,
) -> std::result::Result<Option<BTreeMap<K, V>>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Ord + std::fmt::Display,
    V: Deserialize<'de>,
{
    struct OptionalMapVisitor<K, V>(std::marker::PhantomData<(K, V)>);

    impl<'de, K, V> serde::de::Visitor<'de> for OptionalMapVisitor<K, V>
    where
        K: Deserialize<'de> + Ord + std::fmt::Display,
        V: Deserialize<'de>,
    {
        type Value = Option<BTreeMap<K, V>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or a map with unique keys")
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> std::result::Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserialize_unique_map(deserializer).map(Some)
        }
    }

    deserializer.deserialize_option(OptionalMapVisitor(std::marker::PhantomData))
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    examples: Vec<ManifestExample>,
    #[serde(default)]
    phrases: Vec<String>,
    binary: String,
    #[serde(default)]
    binary_sha256: Option<String>,
    #[serde(default)]
    builtin: Option<Builtin>,
    #[serde(default)]
    accepts_stdin: bool,
    #[serde(default)]
    cacheable: bool,
    #[serde(default)]
    cache_dependencies: Vec<String>,
    #[serde(default)]
    uncertain_on_failure: bool,
    #[serde(default)]
    replayable_stream: bool,
    #[serde(default, deserialize_with = "crate::contracts::deserialize_present")]
    contract: Option<AppletContract>,
    #[serde(default)]
    build_feature: Option<String>,
    #[serde(default, deserialize_with = "crate::contracts::deserialize_present")]
    stdio: Option<StdioContract>,
    #[serde(default, deserialize_with = "crate::contracts::deserialize_present")]
    provides: Option<String>,
    #[serde(default, deserialize_with = "crate::contracts::deserialize_present")]
    when: Option<CapabilityWhen>,
    #[serde(default, deserialize_with = "deserialize_unique_map")]
    parameters: BTreeMap<String, ParameterSpec>,
    #[serde(default)]
    parameter_alternatives: Vec<ParameterAlternatives>,
    arguments: Vec<RawArgument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParameter {
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "type")]
    kind: ParameterType,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    items: Option<ParameterType>,
    #[serde(default, rename = "enum")]
    enum_values: Option<Vec<String>>,
    #[serde(default)]
    pattern: Option<StringPattern>,
    #[serde(default)]
    min_items: Option<usize>,
    #[serde(default)]
    minimum: Option<serde_json::Number>,
    #[serde(default)]
    maximum: Option<serde_json::Number>,
    #[serde(default)]
    min_length: Option<usize>,
    #[serde(default)]
    nonempty: bool,
    #[serde(default)]
    allow_first_token: Vec<String>,
    #[serde(default)]
    deny_first_token: Vec<String>,
    #[serde(default)]
    forbid_option_items: bool,
    #[serde(default, deserialize_with = "deserialize_unique_optional_map")]
    fields: Option<BTreeMap<String, ParameterFieldSpec>>,
    #[serde(default)]
    additional_properties: Option<Box<ParameterFieldSpec>>,
    #[serde(default)]
    min_properties: Option<usize>,
    #[serde(default)]
    max_properties: Option<usize>,
    #[serde(default, deserialize_with = "crate::contracts::deserialize_present")]
    schema: Option<ParameterSchema>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParameterField {
    #[serde(rename = "type")]
    kind: ParameterType,
    #[serde(default)]
    required: bool,
    #[serde(default, deserialize_with = "deserialize_unique_optional_map")]
    fields: Option<BTreeMap<String, ParameterFieldSpec>>,
    #[serde(default)]
    additional_properties: Option<Box<ParameterFieldSpec>>,
    #[serde(default)]
    min_properties: Option<usize>,
    #[serde(default)]
    max_properties: Option<usize>,
    #[serde(default)]
    nonempty: bool,
}

#[derive(Debug)]
enum RawArgument {
    Literal {
        literal: String,
    },
    Parameter {
        parameter: String,
    },
    Spread {
        spread: String,
    },
    JsonParameter {
        json_parameter: String,
    },
    JsonArguments,
    PrefixedParameter {
        prefix: String,
        parameter: String,
    },
    WhenPresent {
        when_present: String,
        append: Vec<RawArgument>,
    },
}

fn raw_argument_has_json_arguments_for_parameter(
    argument: &RawArgument,
    parameter: &str,
    parameters: &BTreeMap<String, ParameterSpec>,
    guards: &mut Vec<String>,
) -> bool {
    match argument {
        RawArgument::JsonArguments => guards.iter().all(|guard| {
            guard == parameter
                || parameters
                    .get(guard)
                    .is_some_and(|parameter| parameter.required)
        }),
        RawArgument::WhenPresent {
            when_present,
            append,
        } => {
            guards.push(when_present.clone());
            let available = append.iter().any(|argument| {
                raw_argument_has_json_arguments_for_parameter(
                    argument, parameter, parameters, guards,
                )
            });
            guards.pop();
            available
        }
        _ => false,
    }
}

fn raw_argument_maps_parameter(argument: &RawArgument, parameter: &str) -> bool {
    match argument {
        RawArgument::Parameter { parameter: mapped }
        | RawArgument::Spread { spread: mapped }
        | RawArgument::JsonParameter {
            json_parameter: mapped,
        }
        | RawArgument::PrefixedParameter {
            parameter: mapped, ..
        } => mapped == parameter,
        RawArgument::WhenPresent { append, .. } => append
            .iter()
            .any(|argument| raw_argument_maps_parameter(argument, parameter)),
        _ => false,
    }
}

impl<'de> Deserialize<'de> for RawArgument {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Missing fields and explicit null have different meanings: all present
        // values must decode to their required type, including in mixed nodes.
        fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
            deserializer: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(deserializer).map(Some)
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            #[serde(default, deserialize_with = "present")]
            literal: Option<String>,
            #[serde(default, deserialize_with = "present")]
            parameter: Option<String>,
            #[serde(default, deserialize_with = "present")]
            spread: Option<String>,
            #[serde(default, deserialize_with = "present")]
            json_parameter: Option<String>,
            #[serde(default, deserialize_with = "present")]
            json_arguments: Option<bool>,
            #[serde(default, deserialize_with = "present")]
            when_present: Option<String>,
            #[serde(default, deserialize_with = "present")]
            append: Option<Vec<RawArgument>>,
            #[serde(default, deserialize_with = "present")]
            prefix: Option<String>,
        }
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RawArgument;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a manifest argument node")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut fields =
                    Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                if let Some(prefix) = fields.prefix.take() {
                    return match (
                        fields.parameter,
                        fields.literal,
                        fields.spread,
                        fields.json_parameter,
                        fields.json_arguments,
                        fields.when_present,
                        fields.append,
                    ) {
                        (Some(parameter), None, None, None, None, None, None) => {
                            Ok(RawArgument::PrefixedParameter { prefix, parameter })
                        }
                        _ => Err(serde::de::Error::custom(
                            "prefix requires exactly one parameter and no other argument fields",
                        )),
                    };
                }
                match (
                    fields.literal,
                    fields.parameter,
                    fields.spread,
                    fields.json_parameter,
                    fields.json_arguments,
                    fields.when_present,
                    fields.append,
                ) {
                    (Some(literal), None, None, None, None, None, None) => {
                        Ok(RawArgument::Literal { literal })
                    }
                    (None, Some(parameter), None, None, None, None, None) => {
                        Ok(RawArgument::Parameter { parameter })
                    }
                    (None, None, Some(spread), None, None, None, None) => {
                        Ok(RawArgument::Spread { spread })
                    }
                    (None, None, None, Some(json_parameter), None, None, None) => {
                        Ok(RawArgument::JsonParameter { json_parameter })
                    }
                    (None, None, None, None, Some(true), None, None) => {
                        Ok(RawArgument::JsonArguments)
                    }
                    (None, None, None, None, Some(false), None, None) => {
                        Err(serde::de::Error::custom("json_arguments must be true"))
                    }
                    (None, None, None, None, None, Some(when_present), Some(append)) => {
                        Ok(RawArgument::WhenPresent {
                            when_present,
                            append,
                        })
                    }
                    _ => Err(serde::de::Error::custom(
                        "expected exactly one literal, parameter, spread, json_parameter, json_arguments:true, or when_present with append",
                    )),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Whether this build was compiled with the named gated feature.
fn build_feature_enabled(feature: &str) -> bool {
    (feature == "remote" && cfg!(feature = "remote"))
        || (feature == "desktop" && cfg!(feature = "desktop"))
}

fn parse_manifest(raw: &str) -> Result<Manifest> {
    let raw: RawManifest = serde_json::from_str(raw)?;
    if raw.name.trim().is_empty() || raw.binary.trim().is_empty() {
        bail!("manifest name and binary must be nonempty");
    }
    if raw.binary.contains('\0') {
        bail!("manifest binary cannot contain a NUL byte");
    }
    if let Some(digest) = &raw.binary_sha256 {
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!(
                "manifest {:?} has invalid binary_sha256; expected exactly 64 hexadecimal characters",
                raw.name
            );
        }
    }
    if raw.description.as_deref().is_some_and(|description| {
        description.trim().is_empty() || description.contains(['\n', '\r'])
    }) {
        bail!("manifest description must be a nonempty single line when present");
    }
    let mut phrases = BTreeSet::new();
    for phrase in &raw.phrases {
        if phrase.trim().is_empty() || phrase == &raw.name || !phrases.insert(phrase) {
            bail!(
                "manifest {:?} has an empty or duplicate phrase {phrase:?}",
                raw.name
            );
        }
    }
    if let Some(feature) = &raw.build_feature {
        if !KNOWN_BUILD_FEATURES.contains(&feature.as_str()) {
            bail!(
                "manifest {:?} declares unknown build_feature {feature:?}; expected one of {KNOWN_BUILD_FEATURES:?}",
                raw.name
            );
        }
    }
    let parameters = raw.parameters;
    for (name, spec) in &parameters {
        if name.trim().is_empty() {
            bail!("parameter names must be nonempty");
        }
        if spec.kind == ParameterType::Scalar {
            bail!(
                "parameter {name:?}: scalar is only valid as a parameter-list item or record field type"
            );
        }
        if let Some(values) = &spec.enum_values {
            if spec.kind != ParameterType::String {
                bail!("parameter {name:?}: enum constraints apply only to string parameters");
            }
            if values.is_empty() {
                bail!("parameter {name:?}: enum constraints must contain at least one value");
            }
            let mut unique = BTreeSet::new();
            if values
                .iter()
                .any(|value| value.contains('\0') || !unique.insert(value))
            {
                bail!("parameter {name:?}: enum values must be unique and contain no NUL bytes");
            }
        }
        if (spec.min_length.is_some() || spec.nonempty) && spec.kind != ParameterType::String {
            bail!(
                "parameter {name:?}: min_length and nonempty constraints apply only to string parameters"
            );
        }
        if spec.pattern.is_some() {
            if spec.kind != ParameterType::String {
                bail!("parameter {name:?}: pattern constraints apply only to string parameters");
            }
            if spec.enum_values.is_some() {
                bail!("parameter {name:?}: enum and pattern constraints cannot be combined");
            }
        }
        let is_list = spec.kind == ParameterType::List;
        if is_list != spec.item_type.is_some() {
            bail!(
                "parameter {name:?}: list requires an items type, and scalar types cannot have one"
            );
        }
        if spec.item_type == Some(ParameterType::List) {
            bail!("parameter {name:?}: nested lists are not supported");
        }
        if spec
            .item_type
            .is_some_and(|item| matches!(item, ParameterType::Json | ParameterType::Record))
        {
            let has_json_arguments = raw.arguments.iter().any(|argument| {
                raw_argument_has_json_arguments_for_parameter(
                    argument,
                    name,
                    &parameters,
                    &mut Vec::new(),
                )
            });
            let has_direct_mapping = raw
                .arguments
                .iter()
                .any(|argument| raw_argument_maps_parameter(argument, name));
            if !has_json_arguments || has_direct_mapping {
                bail!(
                    "parameter {name:?}: json and record list items require json_arguments rather than spread"
                );
            }
        }
        if !is_list && spec.min_items.is_some() {
            bail!("parameter {name:?}: min_items only applies to lists");
        }
        if spec.minimum.is_some() || spec.maximum.is_some() {
            if !matches!(
                spec.kind,
                ParameterType::Integer | ParameterType::UnsignedInteger | ParameterType::Number
            ) {
                bail!(
                    "parameter {name:?}: numeric bounds only apply to integer, unsigned_integer, or number parameters"
                );
            }
            if let Some(minimum) = &spec.minimum {
                numeric_bound(minimum)?;
            }
            if let Some(maximum) = &spec.maximum {
                numeric_bound(maximum)?;
            }
            if let (Some(minimum), Some(maximum)) = (&spec.minimum, &spec.maximum) {
                match crate::contracts::compare_json_numbers(minimum, maximum) {
                    Some(std::cmp::Ordering::Greater) => {
                        bail!("parameter {name:?}: minimum must not exceed maximum");
                    }
                    None => bail!("parameter {name:?}: numeric bounds must be finite JSON numbers"),
                    _ => {}
                }
            }
        }
        let token_rules = !spec.allow_first_token.is_empty() || !spec.deny_first_token.is_empty();
        if token_rules && (!is_list || spec.item_type != Some(ParameterType::String)) {
            bail!("parameter {name:?}: first-token rules apply only to string lists");
        }
        if spec.forbid_option_items && (!is_list || spec.item_type != Some(ParameterType::String)) {
            bail!("parameter {name:?}: forbid_option_items applies only to string lists");
        }
        if spec
            .min_properties
            .zip(spec.max_properties)
            .is_some_and(|(min, max)| min > max)
        {
            bail!("parameter {name:?}: min_properties cannot exceed max_properties");
        }
        if spec
            .additional_properties
            .as_ref()
            .is_some_and(|field| field.required)
        {
            bail!("parameter {name:?}: additional_properties cannot be required");
        }
        if (spec.additional_properties.is_some()
            || spec.min_properties.is_some()
            || spec.max_properties.is_some())
            && spec.kind != ParameterType::Record
        {
            bail!("parameter {name:?}: object constraints only apply to record parameters");
        }
        validate_parameter_fields(name, FieldConstraints::from_spec(spec))?;
        if let Some(schema) = &spec.schema {
            if spec.kind != ParameterType::Json {
                bail!("parameter {name:?}: schema is only supported on json parameters");
            }
            if spec.item_type.is_some()
                || spec.min_items.is_some()
                || !spec.allow_first_token.is_empty()
                || !spec.deny_first_token.is_empty()
                || spec.forbid_option_items
                || spec.fields.is_some()
                || spec.enum_values.is_some()
                || spec.additional_properties.is_some()
                || spec.min_properties.is_some()
                || spec.max_properties.is_some()
                || spec.min_length.is_some()
                || spec.nonempty
            {
                bail!(
                    "parameter {name:?}: schema cannot be combined with legacy list, record, object, or enum constraints"
                );
            }
            schema.validate_schema(&format!("parameter {name:?}"))?;
        }
    }
    validate_parameter_alternatives(&raw.parameter_alternatives, &parameters)?;
    if let Some(contract) = &raw.contract {
        if raw.cacheable {
            if let Some(effect) = contract
                .effects
                .iter()
                .find(|effect| crate::contracts::effect_category(effect) != "reads")
            {
                return Err(CacheableEffectConflict {
                    effect: effect.clone(),
                }
                .into());
            }
        }
        contract.validate()?;
        if let Some(parameter) = contract
            .output
            .as_ref()
            .and_then(|output| output.same_as_parameter.as_deref())
        {
            let Some(spec) = parameters.get(parameter) else {
                bail!("same_as_parameter names unknown parameter {parameter:?}");
            };
            if !matches!(spec.kind, ParameterType::Json | ParameterType::List) {
                bail!("same_as_parameter requires a json or list parameter");
            }
        }
        if contract.backend == AppletBackend::InProcess && raw.binary != "@execute-applet" {
            bail!("in_process backend requires binary \"@execute-applet\"");
        }
        if contract.backend == AppletBackend::ProgramModule && raw.binary != "@program-module" {
            bail!("program_module backend requires binary \"@program-module\"");
        }
        if contract.backend == AppletBackend::Remote && raw.binary != "@remote-applet" {
            bail!("remote backend requires binary \"@remote-applet\"");
        }
        if raw.binary_sha256.is_some()
            && !matches!(
                contract.backend,
                AppletBackend::Command | AppletBackend::JsonLinesWorker
            )
        {
            bail!(
                "manifest {:?} declares binary_sha256, which is only supported for command and json_lines_worker backends",
                raw.name
            );
        }
    }
    if raw.binary_sha256.is_some() && raw.contract.is_none() && raw.binary.starts_with('@') {
        bail!(
            "manifest {:?} declares binary_sha256 for a helper binary, which cannot be pinned",
            raw.name
        );
    }
    validate_cache_dependencies(&raw.cache_dependencies, raw.cacheable)?;
    if let Some(stdio) = &raw.stdio {
        stdio.validate()?;
        if raw.builtin.is_some() {
            bail!("stdio defaults cannot be declared for a runtime builtin");
        }
        if raw.contract.as_ref().is_some_and(|contract| {
            contract.backend != AppletBackend::Command
                && (stdio
                    .stdout
                    .is_some_and(|mode| mode != StdioDisposition::Capture)
                    || stdio
                        .stderr
                        .is_some_and(|mode| mode != StdioDisposition::Capture))
        }) {
            bail!("non-Capture stdio dispositions are only supported by the command backend");
        }
    }
    if let Some(capability) = &raw.provides {
        if capability.trim().is_empty()
            || capability
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            bail!(
                "manifest {:?} has invalid provides capability {capability:?}; expected nonempty identifier without whitespace or control characters",
                raw.name
            );
        }
    }
    if let Some(when) = &raw.when {
        if raw.provides.is_none() {
            bail!(
                "manifest {:?} declares when rules without a provides capability",
                raw.name
            );
        }
        when.validate(&raw.name)?;
    }
    let arguments = raw
        .arguments
        .into_iter()
        .map(|node| convert_argument(node, &parameters))
        .collect::<Result<Vec<_>>>()?;
    let manifest = Manifest {
        name: raw.name,
        description: raw.description,
        examples: raw.examples,
        phrases: raw.phrases,
        binary: raw.binary,
        binary_sha256: raw.binary_sha256,
        builtin: raw.builtin,
        accepts_stdin: raw.accepts_stdin,
        cacheable: raw.cacheable,
        cache_dependencies: raw.cache_dependencies,
        uncertain_on_failure: raw.uncertain_on_failure,
        replayable_stream: raw.replayable_stream,
        contract: raw.contract,
        build_feature: raw.build_feature,
        stdio: raw.stdio,
        provides: raw.provides,
        when: raw.when,
        origin: None,
        parameters,
        parameter_alternatives: raw.parameter_alternatives,
        arguments,
    };
    validate_builtin(&manifest)?;
    validate_manifest_ports(&manifest)?;
    if manifest.uncertain_on_failure && (manifest.cacheable || manifest.builtin.is_some()) {
        bail!("uncertain_on_failure requires a non-cacheable external applet");
    }
    validate_argument_usage(&manifest)?;
    Ok(manifest)
}

fn validate_parameter_alternatives(
    rules: &[ParameterAlternatives],
    parameters: &BTreeMap<String, ParameterSpec>,
) -> Result<()> {
    if rules.len() > 32 {
        bail!("too many parameter alternative rules");
    }
    for rule in rules {
        if rule.message.trim().is_empty()
            || rule.message.len() > 512
            || rule.message.contains(['\r', '\n'])
        {
            bail!(
                "parameter alternative message must be a nonempty single line of at most 512 bytes"
            );
        }
        if rule.any_of.is_empty() || rule.any_of.len() > 32 {
            bail!("parameter alternatives require 1 through 32 branches");
        }
        for branch in &rule.any_of {
            if branch.is_empty() || branch.len() > 32 {
                bail!("parameter alternative branch requires 1 through 32 predicates");
            }
            for predicate in branch {
                let name = predicate.parameter();
                let spec = parameters.get(name).ok_or_else(|| {
                    anyhow!("parameter alternative references unknown parameter {name:?}")
                })?;
                match predicate {
                    ParameterPredicate::Nonempty { .. }
                        if !matches!(spec.kind, ParameterType::String | ParameterType::Path) =>
                    {
                        bail!("nonempty predicate requires a string or path parameter")
                    }
                    ParameterPredicate::PositiveInteger { .. }
                    | ParameterPredicate::NonnegativeInteger { .. }
                    | ParameterPredicate::NonzeroInteger { .. }
                        if !matches!(
                            spec.kind,
                            ParameterType::Integer | ParameterType::UnsignedInteger
                        ) =>
                    {
                        bail!("integer-domain predicate requires an integer parameter")
                    }
                    ParameterPredicate::NegativeInteger { .. }
                        if spec.kind != ParameterType::Integer =>
                    {
                        bail!("negative_integer predicate requires an integer parameter")
                    }
                    ParameterPredicate::Boolean { .. } if spec.kind != ParameterType::Boolean => {
                        bail!("boolean predicate requires a boolean parameter")
                    }
                    ParameterPredicate::StringNotEquals { .. }
                        if !matches!(spec.kind, ParameterType::String | ParameterType::Path) =>
                    {
                        bail!("string_not_equals predicate requires a string or path parameter")
                    }
                    ParameterPredicate::NumberRange {
                        minimum, maximum, ..
                    } if !matches!(
                        spec.kind,
                        ParameterType::Integer
                            | ParameterType::UnsignedInteger
                            | ParameterType::Number
                            | ParameterType::Json
                    ) || minimum > maximum
                        || *minimum < -9_007_199_254_740_992
                        || *maximum > 9_007_199_254_740_992 =>
                    {
                        bail!(
                            "number_range predicate requires a numeric parameter and ordered integer bounds within binary64 exact range"
                        );
                    }
                    ParameterPredicate::NumberRangeByRepresentation {
                        based_on,
                        minimum,
                        maximum,
                        ..
                    } => {
                        let source = parameters.get(based_on).ok_or_else(|| {
                            anyhow!(
                                "number_range_by_representation references unknown parameter {based_on:?}"
                            )
                        })?;
                        if based_on == name
                            || !matches!(
                                spec.kind,
                                ParameterType::Integer
                                    | ParameterType::Number
                                    | ParameterType::Json
                            )
                            || source.kind != ParameterType::Json
                            || minimum > maximum
                            || *minimum < -9_007_199_254_740_992
                            || *maximum > 9_007_199_254_740_992
                        {
                            bail!(
                                "number_range_by_representation requires distinct numeric parameters, a JSON source parameter, and ordered integer bounds within binary64 exact range"
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn validate_builtin(manifest: &Manifest) -> Result<()> {
    match manifest.builtin {
        None => Ok(()),
        Some(Builtin::Cd) => {
            if manifest.binary != "cd"
                || manifest.accepts_stdin
                || manifest.cacheable
                || manifest.parameters.len() != 1
                || manifest.parameters.get("path").is_none_or(|path| {
                    path.kind != ParameterType::String
                        || !path.required
                        || path.item_type.is_some()
                        || path.min_items.is_some()
                })
                || !matches!(
                    manifest.arguments.as_slice(),
                    [ArgumentNode::Parameter { parameter }] if parameter == "path"
                )
            {
                bail!(
                    "cd builtin must use binary cd, one required string path parameter, no stdin or caching, and map only path as its argument"
                );
            }
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct FieldConstraints<'a> {
    kind: ParameterType,
    fields: Option<&'a BTreeMap<String, ParameterFieldSpec>>,
    additional_properties: Option<&'a ParameterFieldSpec>,
    min_properties: Option<usize>,
    max_properties: Option<usize>,
    nonempty: bool,
}

impl<'a> FieldConstraints<'a> {
    fn from_spec(spec: &'a ParameterSpec) -> Self {
        Self {
            kind: spec.kind,
            fields: spec.fields.as_ref(),
            additional_properties: spec.additional_properties.as_deref(),
            min_properties: spec.min_properties,
            max_properties: spec.max_properties,
            nonempty: spec.nonempty,
        }
    }

    fn from_field(field: &'a ParameterFieldSpec) -> Self {
        Self {
            kind: field.kind,
            fields: field.fields.as_ref(),
            additional_properties: field.additional_properties.as_deref(),
            min_properties: field.min_properties,
            max_properties: field.max_properties,
            nonempty: field.nonempty,
        }
    }

    fn of_kind(kind: ParameterType) -> Self {
        Self {
            kind,
            fields: None,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
        }
    }
}

fn validate_parameter_fields(name: &str, constraints: FieldConstraints<'_>) -> Result<()> {
    if constraints.nonempty && constraints.kind != ParameterType::String {
        bail!("parameter {name:?}: nonempty only applies to strings");
    }
    if constraints
        .min_properties
        .zip(constraints.max_properties)
        .is_some_and(|(min, max)| min > max)
    {
        bail!("parameter {name:?}: min_properties cannot exceed max_properties");
    }
    if constraints
        .additional_properties
        .is_some_and(|field| field.required)
    {
        bail!("parameter {name:?}: additional_properties cannot be required");
    }
    match (constraints.kind, constraints.fields) {
        // A declared empty record is a valid zero-field value, such as a
        // button's clicked signal. `None` still means the schema is missing.
        (ParameterType::Record, Some(fields)) => {
            if constraints.additional_properties.is_none()
                && (constraints
                    .min_properties
                    .is_some_and(|minimum| minimum > fields.len())
                    || constraints.max_properties.is_some_and(|maximum| {
                        maximum < fields.values().filter(|field| field.required).count()
                    }))
            {
                bail!(
                    "parameter {name:?}: property-count constraints cannot be satisfied by its fields"
                );
            }
            for (field_name, field) in fields {
                if field_name.trim().is_empty() {
                    bail!("record parameter {name:?} has an empty field name");
                }
                if field.kind == ParameterType::List {
                    bail!(
                        "record field {field_name:?} in parameter {name:?} has unsupported type {}",
                        field.kind
                    );
                }
                validate_parameter_fields(
                    &format!("{name}.{field_name}"),
                    FieldConstraints::from_field(field),
                )?;
            }
            if let Some(field) = constraints.additional_properties {
                if field.kind == ParameterType::List {
                    bail!(
                        "additional property in parameter {name:?} has unsupported type {}",
                        field.kind
                    );
                }
                validate_parameter_fields(
                    &format!("{name} additional property"),
                    FieldConstraints::from_field(field),
                )?;
            }
            Ok(())
        }
        (ParameterType::Record, None) => {
            let Some(field) = constraints.additional_properties else {
                bail!("record parameter {name:?} requires fields");
            };
            if field.kind == ParameterType::List {
                bail!(
                    "additional property in parameter {name:?} has unsupported type {}",
                    field.kind
                );
            }
            validate_parameter_fields(
                &format!("{name} additional property"),
                FieldConstraints::from_field(field),
            )
        }
        (_, Some(_)) => {
            bail!("fields only apply to record parameter {name:?}")
        }
        (_, None)
            if constraints.additional_properties.is_some()
                || constraints.min_properties.is_some()
                || constraints.max_properties.is_some() =>
        {
            bail!("object constraints only apply to record parameter {name:?}")
        }
        (_, None) => Ok(()),
    }
}

fn validate_cache_dependencies(dependencies: &[String], cacheable: bool) -> Result<()> {
    const MAX_DEPENDENCIES: usize = 128;
    const MAX_PATH_BYTES: usize = 4096;
    const MAX_TOTAL_BYTES: usize = 64 * 1024;
    if dependencies.len() > MAX_DEPENDENCIES {
        bail!("cache_dependencies cannot contain more than {MAX_DEPENDENCIES} paths");
    }
    if !dependencies.is_empty() && !cacheable {
        bail!("cache_dependencies require cacheable:true");
    }
    let mut unique = BTreeSet::new();
    let mut total_bytes = 0usize;
    for dependency in dependencies {
        if dependency.is_empty() || dependency.len() > MAX_PATH_BYTES || dependency.contains('\0') {
            bail!(
                "cache dependency paths must be nonempty, NUL-free, and at most {MAX_PATH_BYTES} bytes"
            );
        }
        let path = Path::new(dependency);
        if path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::CurDir
                        | std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            bail!("cache dependency {dependency:?} must be a normalized relative path");
        }
        if !unique.insert(dependency) {
            bail!("cache_dependencies must not contain duplicate paths");
        }
        total_bytes = total_bytes
            .checked_add(dependency.len())
            .ok_or_else(|| anyhow!("cache dependency declaration size overflow"))?;
    }
    if total_bytes > MAX_TOTAL_BYTES {
        bail!("cache_dependencies exceeds {MAX_TOTAL_BYTES} total bytes");
    }
    Ok(())
}

fn validate_manifest_ports(manifest: &Manifest) -> Result<()> {
    let Some(contract) = manifest.execution_contract() else {
        return Ok(());
    };
    let Some(ports) = contract.ports.as_ref() else {
        return Ok(());
    };

    if manifest.accepts_stdin && manifest.parameters.contains_key("stdin") {
        bail!("manifest parameter \"stdin\" conflicts with the special stdin port");
    }
    let has_stdin_port = ports.inputs.contains_key("stdin") && manifest.accepts_stdin;
    if ports.inputs.contains_key("stdin") && !manifest.accepts_stdin {
        bail!("contract stdin port requires accepts_stdin:true");
    }
    let declared_parameters = ports
        .inputs
        .iter()
        .filter(|(name, _)| !(has_stdin_port && name.as_str() == "stdin"))
        .map(|(name, _)| name)
        .cloned()
        .collect::<BTreeSet<_>>();
    let manifest_parameters = manifest.parameters.keys().cloned().collect::<BTreeSet<_>>();
    if declared_parameters != manifest_parameters {
        let missing = manifest_parameters
            .difference(&declared_parameters)
            .cloned()
            .collect::<Vec<_>>();
        let extra = declared_parameters
            .difference(&manifest_parameters)
            .cloned()
            .collect::<Vec<_>>();
        bail!(
            "contract input ports must match manifest parameters exactly (missing: {missing:?}; unknown: {extra:?})"
        );
    }
    for (name, spec) in &manifest.parameters {
        let port = &ports.inputs[name];
        if port.encoding.is_some() {
            bail!("parameter input port {name:?} carries a typed value, not an encoded stream");
        }
        let expected = parameter_value_schema(spec)?;
        if !port.schema.is_assignable_to(&expected) {
            bail!("input port {name:?} schema does not match the manifest parameter schema");
        }
    }
    if let Some(stdin) = ports.inputs.get("stdin") {
        crate::contracts::validate_stdin_port(stdin)?;
    }

    let output_root = contract
        .result_envelope_schema()
        .or_else(|| contract.output.as_ref().map(output_value_schema))
        .unwrap_or_else(|| leaf_value_schema(OutputType::Bytes));
    if ports.outputs.len() > 1 && ports.outputs.values().any(|port| port.pointer.is_none()) {
        bail!("multiple output ports require an explicit JSON pointer for each output");
    }
    for (name, port) in &ports.outputs {
        if port.delivery == PortDelivery::Events {
            bail!(
                "output port {name:?} must use single or records delivery; use events namespace for events"
            );
        }
        let pointer = port.pointer.as_deref().unwrap_or("");
        if let Some(actual) = crate::contracts::schema_at_pointer(&output_root, pointer)? {
            let actual =
                if port.delivery == PortDelivery::Records && actual.kind == OutputType::List {
                    *actual
                        .items
                        .ok_or_else(|| anyhow!("list output schema is missing items"))?
                } else {
                    actual
                };
            if actual != port.schema {
                bail!("output port {name:?} schema does not match its JSON pointer target");
            }
        }
    }
    Ok(())
}

fn schema_accepts_input_kind(schema: &ValueSchema, kind: InputType) -> bool {
    if kind == InputType::Never {
        return true;
    }
    match schema.kind {
        OutputType::Bytes => false,
        OutputType::Text | OutputType::Path => kind == InputType::Text,
        OutputType::Integer => kind == InputType::Integer,
        OutputType::UnsignedInteger => {
            matches!(kind, InputType::UnsignedInteger | InputType::Usize)
        }
        OutputType::Usize => {
            // References are checked against the resolved value below. Keep
            // signed and full-u64 inputs statically admissible here so that
            // in-range values can flow to a platform-sized parameter.
            matches!(
                kind,
                InputType::Integer | InputType::UnsignedInteger | InputType::Usize
            )
        }
        OutputType::Number => matches!(
            kind,
            InputType::Integer | InputType::UnsignedInteger | InputType::Usize | InputType::Json
        ),
        OutputType::Boolean => kind == InputType::Boolean,
        OutputType::Json => {
            kind != InputType::Bytes
                && (!schema.scalar_only
                    || matches!(
                        kind,
                        InputType::Text
                            | InputType::Integer
                            | InputType::UnsignedInteger
                            | InputType::Usize
                            | InputType::Boolean
                            | InputType::Json
                    ))
        }
        OutputType::Record => kind == InputType::Json,
        OutputType::List => {
            kind == InputType::Json
                || (kind == InputType::TextList
                    && schema.items.as_deref().is_some_and(|item| {
                        matches!(item.kind, OutputType::Text | OutputType::Path)
                    }))
                || (kind == InputType::IntegerList
                    && schema.items.as_deref().is_some_and(|item| {
                        matches!(item.kind, OutputType::Integer | OutputType::Usize)
                    }))
                || (kind == InputType::UnsignedIntegerList
                    && schema.items.as_deref().is_some_and(|item| {
                        matches!(item.kind, OutputType::UnsignedInteger | OutputType::Usize)
                    }))
                || (kind == InputType::UsizeList
                    && schema.items.as_deref().is_some_and(|item| {
                        matches!(item.kind, OutputType::UnsignedInteger | OutputType::Usize)
                    }))
                || (kind == InputType::JsonList
                    && schema
                        .items
                        .as_deref()
                        .is_some_and(|item| item.kind == OutputType::Json))
                || (matches!(
                    kind,
                    InputType::TextList
                        | InputType::IntegerList
                        | InputType::UnsignedIntegerList
                        | InputType::UsizeList
                ) && schema
                    .items
                    .as_deref()
                    .is_some_and(|item| item.kind == OutputType::Json))
        }
    }
}

fn schema_accepts_reference(schema: &ValueSchema, kind: InputType) -> bool {
    if kind == InputType::Json {
        // JSON may resolve to any structured value except raw bytes. Defer the
        // value-shape check until inputs have been resolved.
        return schema.kind != OutputType::Bytes;
    }
    schema_accepts_input_kind(schema, kind)
}

/// Validate the known shape around unresolved references. Literal siblings
/// still receive their normal schema checks, while JSON references defer the
/// concrete value check until runtime resolution.
fn validate_port_value_with_references(
    schema: &ValueSchema,
    value: &Value,
    bindings: &BTreeMap<String, InputType>,
) -> Result<()> {
    if schema.kind == OutputType::Json {
        validate_json_references(value, bindings)?;
        if let Value::Reference(reference) = value {
            let kind = bindings.get(reference).copied().unwrap_or(InputType::Text);
            if !schema_accepts_reference(schema, kind) {
                bail!("reference {reference:?} of type {kind} does not satisfy JSON schema");
            }
            return Ok(());
        }
        if schema.scalar_only {
            return schema.validate_value(value);
        }
        return Ok(());
    }
    match (schema.kind, value) {
        (_, Value::Reference(reference)) => {
            let kind = bindings.get(reference).copied().unwrap_or(InputType::Text);
            if !schema_accepts_reference(schema, kind) {
                bail!(
                    "reference {reference:?} of type {kind} does not satisfy {:?} schema",
                    schema.kind
                );
            }
            Ok(())
        }
        (OutputType::Record, Value::Record(fields)) => {
            if let Some(minimum) = schema.min_properties {
                if fields.len() < minimum {
                    bail!("object must contain at least {minimum} properties");
                }
            }
            if let Some(maximum) = schema.max_properties {
                if fields.len() > maximum {
                    bail!("object must contain at most {maximum} properties");
                }
            }
            for name in &schema.required {
                if !fields.contains_key(name) {
                    bail!("record is missing required field {name:?}");
                }
            }
            for (name, value) in fields {
                let Some(field_schema) = schema
                    .fields
                    .get(name)
                    .or(schema.additional_properties.as_deref())
                else {
                    bail!("record contains undeclared field {name:?}");
                };
                validate_port_value_with_references(field_schema, value, bindings)
                    .with_context(|| format!("validating record field {name:?}"))?;
            }
            Ok(())
        }
        (OutputType::List, Value::List(items)) => {
            let item_schema = schema
                .items
                .as_deref()
                .ok_or_else(|| anyhow!("list schema is missing items"))?;
            for (index, value) in items.iter().enumerate() {
                validate_port_value_with_references(item_schema, value, bindings)
                    .with_context(|| format!("validating list item {index}"))?;
            }
            Ok(())
        }
        _ => schema.validate_value(value),
    }
}

fn validate_json_references(value: &Value, bindings: &BTreeMap<String, InputType>) -> Result<()> {
    match value {
        Value::Reference(reference)
            if bindings.get(reference).copied().unwrap_or(InputType::Text) == InputType::Bytes =>
        {
            bail!("raw bytes reference {reference:?} cannot appear inside a JSON value")
        }
        Value::List(items) => {
            for (index, item) in items.iter().enumerate() {
                validate_json_references(item, bindings)
                    .with_context(|| format!("validating JSON array item {index}"))?;
            }
        }
        Value::Record(fields) => {
            for (name, value) in fields {
                validate_json_references(value, bindings)
                    .with_context(|| format!("validating JSON field {name:?}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_literal_csv_table(value: &Value) -> Result<()> {
    let Value::Record(fields) = value else {
        bail!("CSV table must be a record");
    };
    let Some(Value::List(headers)) = fields.get("headers") else {
        bail!("CSV table headers must be a list");
    };
    let Some(Value::List(rows)) = fields.get("rows") else {
        bail!("CSV table rows must be a list");
    };

    let mut seen = BTreeSet::new();
    for (index, header) in headers.iter().enumerate() {
        let Value::String(header) = header else {
            bail!("CSV header {index} must be text");
        };
        if !seen.insert(header.as_str()) {
            bail!("CSV header {header:?} is duplicated at column {index}");
        }
    }

    let expected_columns = if headers.is_empty() {
        match rows.first() {
            Some(Value::List(first_row)) => first_row.len(),
            Some(_) => bail!("CSV row 0 must be a list"),
            None => 0,
        }
    } else {
        headers.len()
    };
    for (row_index, row) in rows.iter().enumerate() {
        let Value::List(fields) = row else {
            bail!("CSV row {row_index} must be a list");
        };
        if fields.is_empty() {
            bail!("CSV row {row_index} must contain at least one field");
        }
        if fields.len() != expected_columns {
            bail!(
                "CSV row {row_index} has {} fields; expected {expected_columns}",
                fields.len()
            );
        }
    }
    Ok(())
}

fn contains_parameter_reference(value: &Value) -> bool {
    match value {
        Value::Reference(_) => true,
        Value::List(values) => values.iter().any(contains_parameter_reference),
        Value::Record(values) => values.values().any(contains_parameter_reference),
        Value::String(_) | Value::Integer(_) | Value::Bool(_) | Value::Null | Value::Number(_) => {
            false
        }
    }
}

fn parameter_value_schema(spec: &ParameterSpec) -> Result<ValueSchema> {
    if spec.kind == ParameterType::List {
        let item_type = spec
            .item_type
            .ok_or_else(|| anyhow!("list parameter is missing an item type"))?;
        let item = parameter_field_value_schema(FieldConstraints::of_kind(item_type))?;
        return Ok(ValueSchema {
            min_items: spec.min_items,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::List,
            nullable: false,
            items: Some(Box::new(item)),
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        });
    }
    let mut schema = parameter_field_value_schema(FieldConstraints::from_spec(spec))?;
    schema.enum_values = spec.enum_values.clone();
    schema.pattern = spec.pattern;
    Ok(schema)
}

#[cfg(not(target_arch = "wasm32"))]
fn parameter_input_kind(spec: &ParameterSpec) -> Result<InputType> {
    Ok(match spec.kind {
        ParameterType::String | ParameterType::Path => InputType::Text,
        ParameterType::Integer => InputType::Integer,
        ParameterType::UnsignedInteger => InputType::Usize,
        ParameterType::Number => InputType::Json,
        ParameterType::Boolean => InputType::Boolean,
        ParameterType::Json | ParameterType::Record => InputType::Json,
        ParameterType::List
            if matches!(
                spec.item_type,
                Some(ParameterType::String | ParameterType::Path | ParameterType::Scalar)
            ) =>
        {
            InputType::TextList
        }
        ParameterType::List if spec.item_type == Some(ParameterType::Integer) => {
            InputType::IntegerList
        }
        ParameterType::List if spec.item_type == Some(ParameterType::UnsignedInteger) => {
            InputType::UsizeList
        }
        ParameterType::List if spec.item_type == Some(ParameterType::Number) => InputType::JsonList,
        ParameterType::List if spec.item_type == Some(ParameterType::Json) => InputType::JsonList,
        ParameterType::List => {
            bail!("program modules support only text, integer, and JSON-valued list parameters")
        }
        ParameterType::Scalar => bail!("scalar is only valid as a parameter-list item type"),
    })
}

fn parameter_field_value_schema(constraints: FieldConstraints<'_>) -> Result<ValueSchema> {
    let scalar_only = constraints.kind == ParameterType::Scalar;
    let kind = match constraints.kind {
        ParameterType::String => OutputType::Text,
        ParameterType::Path => OutputType::Path,
        ParameterType::Integer => OutputType::Integer,
        ParameterType::UnsignedInteger => OutputType::Usize,
        ParameterType::Number => OutputType::Number,
        ParameterType::Boolean => OutputType::Boolean,
        ParameterType::Json => OutputType::Json,
        ParameterType::Record => OutputType::Record,
        ParameterType::Scalar => OutputType::Json,
        ParameterType::List => bail!("nested parameter lists are not supported"),
    };
    let mut value_fields = BTreeMap::new();
    let mut required = Vec::new();
    if kind == OutputType::Record {
        let empty_fields = BTreeMap::new();
        for (name, field) in constraints.fields.unwrap_or(&empty_fields) {
            value_fields.insert(
                name.clone(),
                parameter_field_value_schema(FieldConstraints::from_field(field))?,
            );
            if field.required {
                required.push(name.clone());
            }
        }
    }
    let additional_properties = constraints
        .additional_properties
        .map(|field| {
            parameter_field_value_schema(FieldConstraints::from_field(field)).map(Box::new)
        })
        .transpose()?;
    Ok(ValueSchema {
        min_items: None,
        scalar_only,
        additional_properties,
        min_properties: constraints.min_properties,
        max_properties: constraints.max_properties,
        nonempty: constraints.nonempty,
        kind,
        nullable: false,
        items: None,
        fields: value_fields,
        required,
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    })
}

fn output_value_schema(output: &OutputSchema) -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: output.kind,
        nullable: false,
        items: output.items.clone(),
        fields: output.fields.clone(),
        required: output.required.clone(),
        enum_values: output.enum_values.clone(),
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn leaf_value_schema(kind: OutputType) -> ValueSchema {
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
        minimum: None,
        pattern: None,
    }
}

fn output_type_name(kind: OutputType) -> &'static str {
    match kind {
        OutputType::Bytes => "bytes",
        OutputType::Text => "text",
        OutputType::Path => "path",
        OutputType::Integer => "integer",
        OutputType::UnsignedInteger => "unsigned integer",
        OutputType::Usize => "usize",
        OutputType::Number => "number",
        OutputType::Boolean => "boolean",
        OutputType::Json => "json",
        OutputType::Record => "record",
        OutputType::List => "list",
    }
}

fn convert_argument(
    raw: RawArgument,
    parameters: &BTreeMap<String, ParameterSpec>,
) -> Result<ArgumentNode> {
    Ok(match raw {
        RawArgument::Literal { literal } => {
            if literal.contains('\0') {
                bail!("literal argument cannot contain a NUL byte");
            }
            ArgumentNode::Literal { literal }
        }
        RawArgument::Parameter { parameter } => {
            let spec = parameters.get(&parameter).ok_or_else(|| {
                anyhow!("argument mapping references undeclared parameter {parameter:?}")
            })?;
            if spec.kind == ParameterType::List {
                bail!("list parameter {parameter:?} must use spread");
            }
            if matches!(spec.kind, ParameterType::Json | ParameterType::Record) {
                bail!(
                    "json or record parameter {parameter:?} must use json_parameter or json_arguments"
                );
            }
            ArgumentNode::Parameter { parameter }
        }
        RawArgument::Spread { spread } => {
            let spec = parameters.get(&spread).ok_or_else(|| {
                anyhow!("argument mapping references undeclared parameter {spread:?}")
            })?;
            if spec.kind != ParameterType::List {
                bail!("spread parameter {spread:?} must be a list");
            }
            if spec
                .item_type
                .is_some_and(|item| matches!(item, ParameterType::Json | ParameterType::Record))
            {
                bail!(
                    "parameter {spread:?}: json and record list items require json_arguments rather than spread"
                );
            }
            ArgumentNode::Spread { spread }
        }
        RawArgument::JsonParameter { json_parameter } => {
            let spec = parameters.get(&json_parameter).ok_or_else(|| {
                anyhow!("JSON argument mapping references undeclared parameter {json_parameter:?}")
            })?;
            if !matches!(
                spec.kind,
                ParameterType::Json | ParameterType::Number | ParameterType::Record
            ) {
                bail!(
                    "json_parameter requires a json, number, or record parameter, got {}",
                    spec.kind
                );
            }
            ArgumentNode::JsonParameter { json_parameter }
        }
        RawArgument::JsonArguments => ArgumentNode::JsonArguments,
        RawArgument::PrefixedParameter { prefix, parameter } => {
            if prefix.contains('\0') {
                bail!("prefix argument cannot contain a NUL byte");
            }
            let spec = parameters.get(&parameter).ok_or_else(|| {
                anyhow!("argument mapping references undeclared parameter {parameter:?}")
            })?;
            if !matches!(spec.kind, ParameterType::String | ParameterType::Path) {
                bail!("prefixed parameter {parameter:?} must be a string or path");
            }
            ArgumentNode::PrefixedParameter { prefix, parameter }
        }
        RawArgument::WhenPresent {
            when_present,
            append,
        } => {
            if !parameters.contains_key(&when_present) {
                bail!("conditional references undeclared parameter {when_present:?}");
            }
            ArgumentNode::WhenPresent {
                when_present,
                append: append
                    .into_iter()
                    .map(|n| convert_argument(n, parameters))
                    .collect::<Result<_>>()?,
            }
        }
    })
}

fn validate_argument_usage(manifest: &Manifest) -> Result<()> {
    fn visit<'a>(
        nodes: &'a [ArgumentNode],
        guards: &mut Vec<&'a str>,
        manifest: &Manifest,
    ) -> Result<()> {
        for node in nodes {
            match node {
                ArgumentNode::Literal { .. } | ArgumentNode::JsonArguments => {}
                ArgumentNode::Parameter { parameter }
                | ArgumentNode::PrefixedParameter { parameter, .. }
                | ArgumentNode::Spread { spread: parameter }
                | ArgumentNode::JsonParameter {
                    json_parameter: parameter,
                } => {
                    if !manifest.parameters[parameter].required
                        && !guards.contains(&parameter.as_str())
                    {
                        bail!(
                            "optional parameter {parameter:?} must be emitted within its own when_present condition"
                        );
                    }
                }
                ArgumentNode::WhenPresent {
                    when_present,
                    append,
                } => {
                    guards.push(when_present);
                    visit(append, guards, manifest)?;
                    guards.pop();
                }
            }
        }
        Ok(())
    }
    visit(&manifest.arguments, &mut Vec::new(), manifest)
}

impl std::fmt::Display for ParameterType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::String => "string",
            Self::Path => "path",
            Self::Integer => "integer",
            Self::UnsignedInteger => "unsigned integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::List => "list",
            Self::Json => "json",
            Self::Record => "record",
            Self::Scalar => "string, integer, or boolean",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn structured_json(value: serde_json::Value) -> Value {
        crate::structured::from_json(value)
    }

    fn schema_invocation(operation: &str, parameter: &str, value: Value) -> Invocation {
        Invocation {
            operation: operation.into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([(parameter.into(), value)]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        }
    }

    #[test]
    fn numeric_parameter_constraints_keep_fractions_and_defer_references() {
        let manifest = parse_manifest(
            r#"{"name":"number.test","binary":"echo","parameters":{"temperature":{"type":"number","minimum":0,"maximum":2}},"arguments":[{"when_present":"temperature","append":[{"json_parameter":"temperature"}]}]}"#,
        )
        .unwrap();
        let schema = manifest.contract()["parameters_schema"]["properties"]["temperature"].clone();
        assert_eq!(schema["type"], "number");
        assert_eq!(schema["minimum"], 0);
        assert_eq!(schema["maximum"], 2);

        let fraction = serde_json::Number::from_f64(0.25).unwrap();
        let invocation = |value| schema_invocation("number.test", "temperature", value);
        assert!(manifest
            .validate(&invocation(Value::Number(fraction)))
            .is_ok());
        assert!(manifest.validate(&invocation(Value::Integer(2))).is_ok());
        assert!(manifest
            .validate(&invocation(Value::String("warm".into())))
            .is_err());
        assert!(manifest
            .validate(&invocation(Value::Number(
                serde_json::Number::from_f64(2.5).unwrap()
            )))
            .is_err());
        let resolved = BTreeMap::from([(
            "temperature".into(),
            Value::Number(serde_json::Number::from_f64(2.5).unwrap()),
        )]);
        assert!(manifest.build_arguments(&resolved).is_err());

        let dynamic = invocation(Value::Reference("temperature".into()));
        let bindings = BTreeMap::from([("temperature".into(), InputType::Json)]);
        assert!(manifest.validate_with_types(&dynamic, &bindings).is_ok());
        let integer_binding = schema_invocation(
            "number.test",
            "temperature",
            Value::Reference("count".into()),
        );
        let bindings = BTreeMap::from([("count".into(), InputType::Usize)]);
        assert!(manifest
            .validate_with_types(&integer_binding, &bindings)
            .is_ok());
    }

    #[test]
    fn integer_parameter_bounds_compare_values_above_binary64_precision_exactly() {
        let manifest = parse_manifest(
            r#"{"name":"integer.test","binary":"echo","parameters":{"count":{"type":"integer","required":true,"minimum":9007199254740993,"maximum":9007199254740994}},"arguments":[{"parameter":"count"}]}"#,
        )
        .unwrap();
        let within = schema_invocation(
            "integer.test",
            "count",
            Value::Integer(9_007_199_254_740_993),
        );
        let at_max = schema_invocation(
            "integer.test",
            "count",
            Value::Integer(9_007_199_254_740_994),
        );
        let below = schema_invocation(
            "integer.test",
            "count",
            Value::Integer(9_007_199_254_740_992),
        );
        let above = schema_invocation(
            "integer.test",
            "count",
            Value::Integer(9_007_199_254_740_995),
        );
        assert!(manifest.validate(&within).is_ok());
        assert!(manifest.validate(&at_max).is_ok());
        assert!(manifest.validate(&below).is_err());
        assert!(manifest.validate(&above).is_err());
    }

    #[test]
    fn numeric_parameter_bounds_reject_invalid_manifest_rules() {
        for source in [
            r#"{"name":"number.test","binary":"echo","parameters":{"value":{"type":"string","minimum":0}}}"#,
            r#"{"name":"number.test","binary":"echo","parameters":{"value":{"type":"number","minimum":2,"maximum":1}}}"#,
            r#"{"name":"number.test","binary":"echo","parameters":{"value":{"type":"number","minimum":1e10000}}}"#,
        ] {
            assert!(parse_manifest(source).is_err(), "accepted {source}");
        }
    }

    #[test]
    fn recursive_path_and_integer_schemas_match_parameter_projections() {
        for kind in [ParameterType::Path, ParameterType::Integer] {
            let schema: ParameterSchema =
                serde_json::from_value(serde_json::json!({"type": kind})).unwrap();
            assert_eq!(
                schema.json_schema(),
                parameter_schema(kind, None),
                "recursive {kind} projection must preserve its base constraints"
            );
        }
    }

    #[test]
    fn fs_transaction_static_schema_checks_variant_records() {
        let manifest = parse_manifest(include_str!("../manifests/core.fs_transaction.json"))
            .expect("transaction manifest schema parses");
        let projected =
            manifest.contract()["parameters_schema"]["properties"]["operations"].clone();
        assert_eq!(projected["minItems"], 1);
        assert_eq!(projected["maxItems"], 32);
        assert_eq!(
            projected["items"]["oneOf"][0]["properties"]["path"],
            parameter_schema(ParameterType::Path, None)
        );
        let operations = |values: serde_json::Value| structured_json(values);
        let valid = operations(serde_json::json!([
            {"action":"write","path":"/tmp/item","expected_content_hash":"hash","content":"new"},
            {"action":"remove","path":"/tmp/other","expected_content_hash":"hash"}
        ]));
        let validate = |value| {
            let mut invocation = schema_invocation("fs.transaction", "operations", value);
            invocation
                .parameters
                .insert("journal".into(), Value::String("/tmp/journal".into()));
            manifest.validate(&invocation)
        };
        validate(valid).unwrap_or_else(|error| panic!("{error:#}"));
        let too_many = serde_json::Value::Array(
            (0..33)
                .map(|index| {
                    serde_json::json!({
                        "action":"remove",
                        "path":format!("/tmp/item-{index}"),
                        "expected_content_hash":"hash"
                    })
                })
                .collect(),
        );

        for value in [
            serde_json::json!([]),
            too_many,
            serde_json::json!([1]),
            serde_json::json!([{"action":"write","path":"/tmp/item","expected_content_hash":"hash"}]),
            serde_json::json!([{"action":"remove","path":"/tmp/item","expected_content_hash":"hash","content":"x"}]),
            serde_json::json!([{"action":"copy","path":"/tmp/item","expected_content_hash":"hash"}]),
            serde_json::json!([{"action":"remove","path":"/tmp/item","expected_content_hash":"hash","extra":true}]),
        ] {
            let error = validate(operations(value))
                .expect_err("malformed transaction operation must fail static validation");
            assert!(
                error.to_string().contains("schema") || format!("{error:#}").contains("schema"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn json_filter_static_schema_checks_predicate_variants_and_defers_references() {
        let manifest = parse_manifest(include_str!("../manifests/core.json_filter.json"))
            .expect("filter manifest schema parses");
        let projected = manifest.contract()["parameters_schema"]["properties"]["where"].clone();
        assert_eq!(projected["minItems"], serde_json::Value::Null);
        assert_eq!(projected["maxItems"], 32);
        let predicates = |values: serde_json::Value| structured_json(values);
        let valid = predicates(serde_json::json!([
            {"exists":true},
            {"pointer":"/name","equals":"Ada"},
            {"not_equals":null},
            {"pointer":"/items","type":"array"}
        ]));
        assert!(manifest
            .validate(&schema_invocation("json.filter", "where", valid))
            .is_ok());

        let deferred = Value::List(vec![Value::Record(BTreeMap::from([
            ("pointer".into(), Value::Reference("dynamic_pointer".into())),
            ("exists".into(), Value::Bool(true)),
        ]))]);
        assert!(manifest
            .validate(&schema_invocation("json.filter", "where", deferred))
            .is_ok());
        let dynamic_list = schema_invocation(
            "json.filter",
            "where",
            Value::Reference("dynamic_predicates".into()),
        );
        assert!(manifest
            .validate_with_types(
                &dynamic_list,
                &BTreeMap::from([("dynamic_predicates".into(), InputType::JsonList)]),
            )
            .is_ok());
        let too_many = serde_json::Value::Array(
            (0..33)
                .map(|_| serde_json::json!({"exists":true}))
                .collect(),
        );

        for value in [
            too_many,
            serde_json::json!([1]),
            serde_json::json!([{"type":"task"}]),
            serde_json::json!([{"exists":"yes"}]),
            serde_json::json!([{"exists":true,"equals":1}]),
            serde_json::json!([{"equals":1,"extra":true}]),
        ] {
            let error = manifest
                .validate(&schema_invocation(
                    "json.filter",
                    "where",
                    predicates(value),
                ))
                .expect_err("malformed predicate must fail static validation");
            assert!(
                error.to_string().contains("schema") || format!("{error:#}").contains("schema"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn integer_parameter_references_keep_signed_and_unsigned_domains_distinct() {
        assert!(parameter_accepts_reference(
            ParameterType::Integer,
            None,
            InputType::Integer
        ));
        assert!(!parameter_accepts_reference(
            ParameterType::Integer,
            None,
            InputType::UnsignedInteger
        ));
        assert!(parameter_accepts_reference(
            ParameterType::UnsignedInteger,
            None,
            InputType::UnsignedInteger
        ));
        assert!(parameter_accepts_reference(
            ParameterType::UnsignedInteger,
            None,
            InputType::Integer
        ));
        assert!(parameter_accepts_reference(
            ParameterType::List,
            Some(ParameterType::UnsignedInteger),
            InputType::IntegerList
        ));
        assert!(!parameter_accepts_reference(
            ParameterType::List,
            Some(ParameterType::Integer),
            InputType::UnsignedIntegerList
        ));
        assert!(parameter_accepts_reference(
            ParameterType::List,
            Some(ParameterType::UnsignedInteger),
            InputType::UnsignedIntegerList
        ));
    }

    #[test]
    fn json_parameter_references_accept_unsigned_and_platform_sized_values() {
        for kind in [
            InputType::Text,
            InputType::Integer,
            InputType::UnsignedInteger,
            InputType::Usize,
            InputType::Boolean,
            InputType::TextList,
            InputType::IntegerList,
            InputType::UnsignedIntegerList,
            InputType::UsizeList,
            InputType::JsonList,
            InputType::Json,
            InputType::Never,
        ] {
            assert!(
                parameter_accepts_reference(ParameterType::Json, None, kind),
                "JSON parameters should accept JSON-representable {kind} references"
            );
        }
        assert!(!parameter_accepts_reference(
            ParameterType::Json,
            None,
            InputType::Bytes
        ));

        for kind in [InputType::UnsignedIntegerList, InputType::UsizeList] {
            assert!(parameter_accepts_reference(
                ParameterType::List,
                Some(ParameterType::Json),
                kind
            ));
        }
        assert!(!parameter_accepts_reference(
            ParameterType::List,
            Some(ParameterType::Json),
            InputType::Bytes
        ));
        assert!(!parameter_accepts_reference(
            ParameterType::Integer,
            None,
            InputType::UnsignedInteger
        ));
    }

    #[test]
    fn json_schemas_accept_unsigned_scalars_and_json_compatible_lists() {
        let mut scalar_schema = leaf_value_schema(OutputType::Json);
        scalar_schema.scalar_only = true;
        for kind in [
            InputType::Text,
            InputType::Integer,
            InputType::UnsignedInteger,
            InputType::Usize,
            InputType::Boolean,
            InputType::Json,
        ] {
            assert!(
                schema_accepts_input_kind(&scalar_schema, kind),
                "scalar JSON schema should accept {kind}"
            );
        }
        for kind in [
            InputType::TextList,
            InputType::IntegerList,
            InputType::UnsignedIntegerList,
            InputType::UsizeList,
            InputType::JsonList,
            InputType::Bytes,
        ] {
            assert!(
                !schema_accepts_input_kind(&scalar_schema, kind),
                "scalar-only JSON schema should reject {kind}"
            );
        }

        let list_schema = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::List,
            nullable: false,
            items: Some(Box::new(leaf_value_schema(OutputType::Json))),
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        for kind in [InputType::UnsignedIntegerList, InputType::UsizeList] {
            assert!(
                schema_accepts_input_kind(&list_schema, kind),
                "JSON array schema should accept {kind}"
            );
        }
        assert!(!schema_accepts_input_kind(&list_schema, InputType::Bytes));
    }

    #[test]
    fn unsigned_integer_parameter_schema_keeps_its_full_platform_domain() {
        let schema =
            parameter_field_value_schema(FieldConstraints::of_kind(ParameterType::UnsignedInteger))
                .unwrap();
        assert_eq!(schema.kind, OutputType::Usize);
        assert!(schema_accepts_reference(&schema, InputType::Integer));
        assert!(schema_accepts_reference(
            &schema,
            InputType::UnsignedInteger
        ));
        let unsigned_schema = leaf_value_schema(OutputType::UnsignedInteger);
        assert!(schema_accepts_reference(&unsigned_schema, InputType::Usize));
        let unsigned_list_schema = ValueSchema {
            min_items: None,
            kind: OutputType::List,
            items: Some(Box::new(unsigned_schema)),
            ..schema.clone()
        };
        assert!(schema_accepts_reference(
            &unsigned_list_schema,
            InputType::UsizeList
        ));
        assert!(schema_accepts_reference(
            &unsigned_list_schema,
            InputType::UnsignedIntegerList
        ));
        assert!(schema
            .validate_value(&Value::Number(serde_json::Number::from(usize::MAX as u64)))
            .is_ok());
        assert_eq!(
            parameter_schema(ParameterType::UnsignedInteger, None)["maximum"],
            usize::MAX as u64
        );
    }

    #[test]
    fn json_list_item_references_accept_json_values_but_reject_bytes() {
        for kind in [
            InputType::Text,
            InputType::Integer,
            InputType::UnsignedInteger,
            InputType::Boolean,
            InputType::TextList,
            InputType::IntegerList,
            InputType::UnsignedIntegerList,
            InputType::JsonList,
            InputType::Json,
            InputType::Never,
        ] {
            assert!(
                list_item_accepts_reference(Some(ParameterType::Json), kind),
                "expected {kind} to be a JSON-compatible list item"
            );
        }
        assert!(!list_item_accepts_reference(
            Some(ParameterType::Json),
            InputType::Bytes
        ));
    }

    #[test]
    fn json_list_parameters_reject_nested_bytes_without_a_port_schema() {
        let manifest = parse_manifest(
            r#"{"name":"custom.list","binary":"tool","parameters":{"items":{"type":"list","items":"json","required":true}},"arguments":[{"json_arguments":true}]}"#,
        )
        .unwrap();
        assert!(manifest.contract.is_none());
        let invocation = Invocation {
            operation: "custom.list".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([(
                "items".into(),
                Value::List(vec![Value::Record(BTreeMap::from([(
                    "nested".into(),
                    Value::Reference("raw".into()),
                )]))]),
            )]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        let bytes = BTreeMap::from([("raw".into(), InputType::Bytes)]);
        let error = manifest
            .validate_with_types(&invocation, &bytes)
            .unwrap_err();
        assert!(format!("{error:#}").contains("raw bytes reference \"raw\""));

        let text = BTreeMap::from([("raw".into(), InputType::Text)]);
        assert!(manifest.validate_with_types(&invocation, &text).is_ok());
    }

    #[test]
    fn string_parameter_enums_are_validated_and_projected() {
        let manifest = parse_manifest(
            r#"{"name":"enum.test","binary":"echo","parameters":{"choice":{"type":"string","required":true,"enum":["left","right"]}},"arguments":[{"parameter":"choice"}]}"#,
        )
        .unwrap();
        let schema = manifest.contract()["parameters_schema"]["properties"]["choice"].clone();
        assert_eq!(schema["enum"], serde_json::json!(["left", "right"]));
        assert_eq!(
            manifest
                .build_arguments(&BTreeMap::from([(
                    "choice".to_owned(),
                    Value::String("left".to_owned()),
                )]))
                .unwrap(),
            ["left"]
        );
        let error = manifest
            .build_arguments(&BTreeMap::from([(
                "choice".to_owned(),
                Value::String("middle".to_owned()),
            )]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("must be one of"), "{error}");
    }

    #[test]
    fn string_parameter_enums_reject_invalid_manifest_constraints() {
        for source in [
            r#"{"name":"enum.test","binary":"echo","parameters":{"choice":{"type":"integer","enum":["1"]}},"arguments":[]}"#,
            r#"{"name":"enum.test","binary":"echo","parameters":{"choice":{"type":"string","enum":[]}},"arguments":[]}"#,
            r#"{"name":"enum.test","binary":"echo","parameters":{"choice":{"type":"string","enum":["same","same"]}},"arguments":[]}"#,
            r#"{"name":"enum.test","binary":"echo","parameters":{"choice":{"type":"string","enum":["bad\u0000value"]}},"arguments":[]}"#,
        ] {
            assert!(parse_manifest(source).is_err(), "accepted {source}");
        }
    }

    #[test]
    fn string_lengths_count_unicode_scalar_values_and_validate_literals() {
        let manifest = parse_manifest(
            r#"{"name":"length.test","binary":"echo","parameters":{"text":{"type":"string","required":true,"min_length":2}},"arguments":[{"parameter":"text"}]}"#,
        )
        .unwrap();
        assert_eq!(
            manifest.contract()["parameters_schema"]["properties"]["text"]["minLength"],
            2
        );
        assert!(manifest
            .build_arguments(&BTreeMap::from([(
                "text".into(),
                Value::String("éa".into())
            )]))
            .is_ok());
        let error = manifest
            .build_arguments(&BTreeMap::from([(
                "text".into(),
                Value::String("é".into()),
            )]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("at least 2 character"), "{error}");
        assert!(parse_manifest(
            r#"{"name":"length.test","binary":"echo","parameters":{"text":{"type":"integer","min_length":1}},"arguments":[]}"#
        )
        .is_err());
    }

    #[test]
    fn nonempty_string_constraints_defer_references_and_check_resolved_values() {
        let manifest = parse_manifest(
            r#"{"name":"nonempty.test","binary":"echo","parameters":{"text":{"type":"string","required":true,"nonempty":true}},"arguments":[{"parameter":"text"}]}"#,
        )
        .unwrap();
        let projected = manifest.contract()["parameters_schema"]["properties"]["text"].clone();
        assert_eq!(projected["minLength"], 1);
        assert_eq!(projected["not"]["pattern"], RUST_TRIM_WHITESPACE_PATTERN);

        let invocation = Invocation {
            operation: "nonempty.test".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([("text".into(), Value::Reference("dynamic".into()))]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(manifest.validate(&invocation).is_ok());
        for value in ["", " \t\n", "\u{0085}"] {
            let error = manifest
                .build_arguments(&BTreeMap::from([(
                    "text".into(),
                    Value::String(value.into()),
                )]))
                .unwrap_err()
                .to_string();
            assert!(error.contains("must be nonempty text"), "{error}");
        }
        assert!(manifest
            .build_arguments(&BTreeMap::from([(
                "text".into(),
                Value::String("é".into())
            )]))
            .is_ok());
        assert!(manifest
            .build_arguments(&BTreeMap::from([(
                "text".into(),
                Value::String("\u{FEFF}".into())
            )]))
            .is_ok());
    }

    #[test]
    fn open_record_parameters_accept_arbitrary_keys_and_enforce_value_shapes() {
        let dynamic = parse_manifest(
            r#"{"name":"dynamic","binary":"echo","parameters":{"value":{"type":"record","required":true,"fields":{},"additional_properties":{"type":"json"}}},"arguments":[{"json_parameter":"value"}]}"#,
        )
        .unwrap();
        let dynamic_value = Value::Record(BTreeMap::from([
            ("user key".into(), Value::List(vec![Value::Integer(1)])),
            (
                "nested".into(),
                Value::Record(BTreeMap::from([("ok".into(), Value::Bool(true))])),
            ),
        ]));
        assert!(dynamic
            .validate_argument_values(&BTreeMap::from([("value".into(), dynamic_value)]))
            .is_ok());
        assert_eq!(
            dynamic.contract()["parameters_schema"]["properties"]["value"]["additionalProperties"],
            serde_json::json!({})
        );

        let scalars = parse_manifest(
            r#"{"name":"scalars","binary":"echo","parameters":{"values":{"type":"record","required":true,"fields":{},"additional_properties":{"type":"scalar"}}},"arguments":[{"json_parameter":"values"}]}"#,
        )
        .unwrap();
        assert!(scalars
            .validate_argument_values(&BTreeMap::from([(
                "values".into(),
                Value::Record(BTreeMap::from([
                    ("text".into(), Value::String("hello".into())),
                    ("integer".into(), Value::Integer(1)),
                    (
                        "number".into(),
                        Value::Number(serde_json::Number::from_f64(1.5).unwrap()),
                    ),
                    ("boolean".into(), Value::Bool(true)),
                ]))
            )]))
            .is_ok());
        assert!(scalars
            .validate_argument_values(&BTreeMap::from([(
                "values".into(),
                Value::Record(BTreeMap::from([("bad".into(), Value::Null)]))
            )]))
            .is_err());

        let criteria = parse_manifest(
            r#"{"name":"criteria","binary":"echo","parameters":{"values":{"type":"record","required":true,"fields":{},"additional_properties":{"type":"string","nonempty":true},"min_properties":2,"max_properties":3}},"arguments":[{"json_parameter":"values"}]}"#,
        )
        .unwrap();
        let values = |entries| BTreeMap::from([("values".into(), Value::Record(entries))]);
        assert!(criteria
            .validate_argument_values(&values(BTreeMap::from([
                ("first".into(), Value::String("description".into())),
                ("second".into(), Value::String("another".into())),
            ])))
            .is_ok());
        assert!(criteria
            .validate_argument_values(&values(BTreeMap::new()))
            .is_err());
        assert!(criteria
            .validate_argument_values(&values(BTreeMap::from([
                ("first".into(), Value::String(" ".into())),
                ("second".into(), Value::String("another".into())),
            ])))
            .is_err());
        assert!(criteria
            .validate_argument_values(&values(BTreeMap::from([
                ("first".into(), Value::String("one".into())),
                ("second".into(), Value::String("two".into())),
                ("third".into(), Value::String("three".into())),
                ("fourth".into(), Value::String("four".into())),
            ])))
            .is_err());
    }

    #[test]
    fn json_map_values_reject_bytes_references_without_a_contract_port() {
        let manifest = parse_manifest(
            r#"{"name":"open","binary":"echo","parameters":{"values":{"type":"record","required":true,"fields":{},"additional_properties":{"type":"json"}}},"arguments":[{"json_parameter":"values"}]}"#,
        )
        .unwrap();
        let invocation = |value| Invocation {
            operation: "open".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([(
                "values".into(),
                Value::Record(BTreeMap::from([("question".into(), value)])),
            )]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        let bytes = BTreeMap::from([("raw".into(), InputType::Bytes)]);
        assert!(manifest
            .validate_with_types(&invocation(Value::Reference("raw".into())), &bytes)
            .is_err());
        assert!(manifest
            .validate_with_types(
                &invocation(Value::List(vec![Value::Reference("raw".into())])),
                &bytes,
            )
            .is_err());

        for kind in [InputType::Text, InputType::Json] {
            let bindings = BTreeMap::from([("valid".into(), kind)]);
            assert!(manifest
                .validate_with_types(&invocation(Value::Reference("valid".into())), &bindings,)
                .is_ok());
        }
    }

    #[test]
    fn scalar_parameter_type_is_rejected_at_the_top_level() {
        assert!(parse_manifest(
            r#"{"name":"scalar","binary":"echo","parameters":{"value":{"type":"scalar"}},"arguments":[]}"#,
        )
        .is_err());
    }

    #[test]
    fn the_borrowed_builder_expands_a_home_path_into_owned_argv() {
        let registry = Registry::from_sources(&[serde_json::json!({
            "name": "reader.path",
            "binary": "reader",
            "accepts_stdin": false,
            "cacheable": false,
            "parameters": { "file": { "type": "path", "required": true } },
            "arguments": [{ "parameter": "file" }]
        })
        .to_string()])
        .unwrap();
        let manifest = registry.resolve("reader.path").unwrap();
        let supplied = BTreeMap::from([("file".to_owned(), Value::String("~/a.txt".to_owned()))]);
        let borrowed = manifest.build_arguments_borrowed(&supplied).unwrap();
        let expected = crate::home::expand_home_path("~/a.txt")
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap();
        assert_eq!(borrowed.len(), 1);
        assert_eq!(borrowed[0], expected.as_str());
        assert!(
            matches!(borrowed[0], Cow::Owned(_)),
            "an expanded path is owned"
        );
    }

    fn write_manifest(dir: &Path, name: &str, json: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, json).unwrap();
        path
    }

    #[test]
    fn catalog_resolves_canonical_names_and_phrases() {
        let dir = tempdir().unwrap();
        write_manifest(
            dir.path(),
            "one.json",
            r#"{"name":"say","phrases":["say text"],"binary":"printf","arguments":[]}"#,
        );
        let registry = Registry::load(dir.path()).unwrap();
        assert_eq!(registry.resolve("say").unwrap().binary, "printf");
        assert_eq!(registry.resolve("say text").unwrap().name, "say");
        assert_eq!(registry.manifests().unwrap().len(), 1);
        assert!(registry.resolve("missing").is_err());
    }

    /// Applets that need a gated build feature whose backend alone does not say so.
    /// Add an entry here when a gated applet is added; the remote backend is covered
    /// without a list entry.
    const GATED_APPLETS: &[(&str, &str)] = &[("desktop.quickshell", "desktop")];

    /// Every manifest that needs a gated feature must declare it as `build_feature`, so
    /// a new remote or renderer applet cannot reach a lean build without the marker.
    /// Reads the shipped JSON directly, so the test does not depend on the registry.
    #[test]
    fn every_gated_manifest_declares_its_build_feature() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let mut checked = 0;
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let value: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let name = value["name"].as_str().unwrap_or_default().to_owned();
            let backend = value["contract"]["backend"].as_str().unwrap_or("command");
            let needed = if backend == "remote" {
                Some("remote")
            } else {
                GATED_APPLETS
                    .iter()
                    .find(|(gated, _)| *gated == name)
                    .map(|(_, feature)| *feature)
            };
            let Some(needed) = needed else {
                continue;
            };
            checked += 1;
            assert_eq!(
                value["build_feature"].as_str(),
                Some(needed),
                "{} needs the `{needed}` build feature and must declare \"build_feature\": \"{needed}\"",
                path.display()
            );
        }
        assert!(
            checked >= 3,
            "expected the remote and renderer applets to be checked, saw {checked}"
        );
    }

    /// Gated applets are available exactly when this build compiled their feature, and
    /// unavailable applets carry the full-build refusal.
    #[test]
    fn gated_applets_report_availability_for_this_build() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry = Registry::load_default(&dir, ManifestCheck::Lazy).unwrap();
        let quickshell = registry.resolve("desktop.quickshell").unwrap();
        assert_eq!(quickshell.build_available(), cfg!(feature = "desktop"));
        let remote = registry.resolve("desktop.clock_remote").unwrap();
        assert_eq!(remote.build_available(), cfg!(feature = "remote"));
        assert_eq!(
            remote.build_unavailable_message().is_some(),
            !cfg!(feature = "remote")
        );
        assert!(registry.resolve("printf").unwrap().build_available());
    }

    #[test]
    fn bundled_registry_matches_a_full_load() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let full = Registry::load(&dir).unwrap();
        let bundled = Registry::load_default(&dir, ManifestCheck::Lazy).unwrap();
        assert!(
            matches!(*bundled.data.manifests, Manifests::Bundled { .. }),
            "the shipped directory should be served by the bundled index"
        );
        let full_list = full.manifests().unwrap();
        let bundled_list = bundled.manifests().unwrap();
        assert_eq!(full_list.len(), bundled_list.len());
        for (left, right) in full_list.iter().zip(&bundled_list) {
            assert_eq!(
                serde_json::to_value(left).unwrap(),
                serde_json::to_value(right).unwrap()
            );
            assert_eq!(left.origin, right.origin);
        }
        assert_eq!(full.applet_names(), bundled.applet_names());
        for key in full.data.names.keys() {
            assert_eq!(
                full.resolve(key).unwrap().name,
                bundled.resolve(key).unwrap().name,
                "{key}"
            );
        }
    }

    fn copy_shipped_manifests(dir: &Path) {
        for entry in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")).unwrap()
        {
            let entry = entry.unwrap();
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
            }
        }
    }

    #[test]
    fn full_check_fails_closed_for_changed_default_content() {
        let dir = tempdir().unwrap();
        copy_shipped_manifests(dir.path());
        fs::write(dir.path().join("awk.json"), "{").unwrap();
        let full_error = format!(
            "{:#}",
            Registry::load_default(dir.path(), ManifestCheck::Full)
                .err()
                .unwrap()
        );
        let lazy = Registry::load_default(dir.path(), ManifestCheck::Lazy).unwrap();
        let lazy_error = format!("{:#}", lazy.resolve("awk").err().unwrap());
        assert!(
            full_error.contains("differs from the bundled copy"),
            "{full_error}"
        );
        assert_eq!(full_error, lazy_error);
    }

    #[test]
    fn changed_manifest_fails_closed_on_first_use() {
        let dir = tempdir().unwrap();
        copy_shipped_manifests(dir.path());
        let path = dir.path().join("awk.json");
        let mut changed = fs::read_to_string(&path).unwrap();
        changed.push(' ');
        fs::write(&path, changed).unwrap();

        let registry = Registry::load_default(dir.path(), ManifestCheck::Lazy).unwrap();
        assert!(matches!(
            *registry.data.manifests,
            Manifests::Bundled { .. }
        ));
        // Unchanged manifests still resolve from the bundled index.
        assert_eq!(registry.resolve("cat").unwrap().name, "cat");
        let error = format!("{:#}", registry.resolve("awk").err().unwrap());
        assert!(error.contains("differs from the bundled copy"), "{error}");
        // The registry never switches to disk content, so enumeration fails closed too.
        assert!(registry.manifests().is_err());

        // Full and lazy checks use the same manifest definition and freshness rule.
        let error = format!(
            "{:#}",
            Registry::load_default(dir.path(), ManifestCheck::Full)
                .err()
                .unwrap()
        );
        assert!(error.contains("differs from the bundled copy"), "{error}");
    }

    #[test]
    fn fingerprint_reader_is_bounded_even_if_source_never_ends() {
        struct Endless {
            read: usize,
        }
        impl std::io::Read for Endless {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                buffer.fill(b'x');
                self.read += buffer.len();
                Ok(buffer.len())
            }
        }
        let mut reader = Endless { read: 0 };
        let error = fingerprint_exact(&mut reader, 8193).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(reader.read, 8194);
        let mut short = &b"ab"[..];
        assert!(fingerprint_exact(&mut short, 3).is_err());
        let mut exact = &b"abc"[..];
        assert_eq!(
            fingerprint_exact(&mut exact, 3).unwrap().as_slice(),
            Sha256::digest(b"abc").as_slice()
        );
    }

    #[cfg(unix)]
    #[test]
    fn bundled_manifest_open_refuses_links_and_fifos() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("file.json");
        fs::write(&file, "{}").unwrap();
        let link = directory.path().join("link.json");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(open_regular_manifest(&link, true).is_err());
        assert!(open_regular_manifest(&link, false).is_ok());
        let fifo = directory.path().join("fifo.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        assert!(open_regular_manifest(&fifo, true).is_err());
        assert!(open_regular_manifest(&fifo, false).is_err());
    }

    #[test]
    fn same_size_manifest_edit_is_detected_by_content_hash() {
        let dir = tempdir().unwrap();
        copy_shipped_manifests(dir.path());
        let path = dir.path().join("awk.json");
        let original = fs::read_to_string(&path).unwrap();
        let changed = original.replace("\"binary\": \"awk\"", "\"binary\": \"sed\"");
        assert_eq!(original.len(), changed.len());
        fs::write(path, changed).unwrap();

        let registry = Registry::load_default(dir.path(), ManifestCheck::Lazy).unwrap();
        let error = format!("{:#}", registry.resolve("awk").err().unwrap());
        assert!(error.contains("differs from the bundled copy"), "{error}");
    }

    #[test]
    fn duplicate_parameter_keys_are_rejected_with_the_key_name() {
        let source = r#"{"name":"foo","binary":"echo","parameters":{"a":{"type":"list","items":"string","required":true},"a":{"type":"list","items":"string"}},"arguments":[{"when_present":"a","append":[{"spread":"a"}]}]}"#;
        let error = format!("{:#}", parse_manifest(source).err().unwrap());
        assert!(error.contains("duplicate key a"), "{error}");
    }

    #[test]
    fn duplicate_nested_parameter_fields_are_rejected() {
        let source = r#"{"name":"foo","binary":"echo","parameters":{"record":{"type":"record","fields":{"a":{"type":"string"},"a":{"type":"integer"}}}},"arguments":[]}"#;
        let error = format!("{:#}", parse_manifest(source).err().unwrap());
        assert!(error.contains("duplicate key a"), "{error}");
    }

    #[test]
    fn option_like_manifest_operands_follow_a_double_dash() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        // Keep exceptions visible for native tools that cannot parse the standard
        // end-of-options marker.
        const NO_DOUBLE_DASH: &[&str] = &[];

        fn flatten<'a>(nodes: &'a [serde_json::Value], out: &mut Vec<&'a serde_json::Value>) {
            for node in nodes {
                if let Some(children) = node.get("append").and_then(serde_json::Value::as_array) {
                    flatten(children, out);
                } else {
                    out.push(node);
                }
            }
        }

        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let name = value["name"].as_str().unwrap();
            let mut arguments = Vec::new();
            flatten(value["arguments"].as_array().unwrap(), &mut arguments);
            let mut saw_option = false;
            let mut after_double_dash = false;
            for (index, argument) in arguments.iter().enumerate() {
                if argument["literal"] == "--" {
                    after_double_dash = true;
                    continue;
                }
                if let Some(literal) = argument.get("literal").and_then(serde_json::Value::as_str) {
                    saw_option |= literal.starts_with('-');
                    continue;
                }
                let dynamic_name = argument
                    .get("parameter")
                    .or_else(|| argument.get("spread"))
                    .and_then(serde_json::Value::as_str);
                let Some(dynamic_name) = dynamic_name else {
                    continue;
                };
                if dynamic_name == "flags" {
                    saw_option = true;
                    continue;
                }
                if !saw_option || after_double_dash || NO_DOUBLE_DASH.contains(&name) {
                    continue;
                }
                let is_option_value = index > 0
                    && arguments[index - 1]
                        .get("literal")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|literal| literal.starts_with('-') && literal != "--")
                    || index > 1
                        && arguments[index - 2]
                            .get("literal")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|literal| {
                                matches!(literal, "--arg" | "--argjson" | "--argstr")
                            });
                assert!(
                    is_option_value,
                    "{} passes user parameter {dynamic_name:?} after an option without --",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn rejects_unknown_fields_bad_mappings_and_duplicate_aliases() {
        let dir = tempdir().unwrap();
        let values_dir = tempdir().unwrap();
        let path = write_manifest(
            values_dir.path(),
            "bad.json",
            r#"{"name":"x","binary":"x","surprise":true,"arguments":[]}"#,
        );
        assert!(Registry::load(&path).is_err());

        let path = write_manifest(
            dir.path(),
            "bad.json",
            r#"{"name":"x","binary":"x","parameters":{"p":{"type":"string"}},"arguments":[{"parameter":"nope"}]}"#,
        );
        assert!(Registry::load(&path).is_err());

        write_manifest(
            dir.path(),
            "one.json",
            r#"{"name":"x","phrases":["same"],"binary":"x","arguments":[]}"#,
        );
        write_manifest(
            dir.path(),
            "two.json",
            r#"{"name":"y","phrases":["same"],"binary":"y","arguments":[]}"#,
        );
        assert!(Registry::load(dir.path()).is_err());
    }

    #[test]
    fn validates_references_then_builds_conditional_spread_argv_without_shell_expansion() {
        let dir = tempdir().unwrap();
        write_manifest(
            dir.path(),
            "commit.json",
            r#"{
          "name":"commit","binary":"git",
          "parameters":{"message":{"type":"string","required":true},"files":{"type":"list","items":"string","min_items":1}},
          "arguments":[{"literal":"commit"},{"literal":"-m"},{"parameter":"message"},{"when_present":"files","append":[{"literal":"--only"},{"literal":"--"},{"spread":"files"}]}]
        }"#,
        );
        let manifest = Registry::load(dir.path())
            .unwrap()
            .resolve("commit")
            .unwrap()
            .clone();
        let invocation = Invocation {
            operation: "commit".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([
                ("message".into(), Value::Reference("message".into())),
                (
                    "files".into(),
                    Value::List(vec![Value::Reference("files".into())]),
                ),
            ]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(manifest.validate(&invocation).is_ok());
        let values = BTreeMap::from([
            ("message".into(), Value::String("hello; echo unsafe".into())),
            (
                "files".into(),
                Value::List(vec![
                    Value::String("file with spaces.txt".into()),
                    Value::String("--flag".into()),
                ]),
            ),
        ]);
        assert_eq!(
            manifest.build_arguments(&values).unwrap(),
            [
                "commit",
                "-m",
                "hello; echo unsafe",
                "--only",
                "--",
                "file with spaces.txt",
                "--flag"
            ]
        );
        assert!(manifest
            .build_arguments(&BTreeMap::from([
                ("message".into(), Value::String("ok".into())),
                ("files".into(), Value::List(vec![]))
            ]))
            .is_err());
        assert!(manifest
            .build_arguments(&BTreeMap::from([("message".into(), Value::Integer(7))]))
            .is_err());
    }

    #[test]
    fn catches_missing_and_mistyped_invocation_parameters() {
        let dir = tempdir().unwrap();
        write_manifest(
            dir.path(),
            "say.json",
            r#"{"name":"say","binary":"printf","parameters":{"text":{"type":"string","required":true}},"arguments":[{"parameter":"text"}]}"#,
        );
        let manifest = Registry::load(dir.path())
            .unwrap()
            .resolve("say")
            .unwrap()
            .clone();
        let missing = Invocation {
            operation: "say".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::new(),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(manifest.validate(&missing).is_err());
        let wrong = Invocation {
            operation: "say".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([("text".into(), Value::Integer(1))]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(manifest.validate(&wrong).is_err());
    }

    #[test]
    fn list_item_references_are_deferred_until_values_are_resolved() {
        let dir = tempdir().unwrap();
        write_manifest(
            dir.path(),
            "files.json",
            r#"{"name":"files","binary":"cat","parameters":{"paths":{"type":"list","items":"string","required":true}},"arguments":[{"spread":"paths"}]}"#,
        );
        let manifest = Registry::load(dir.path())
            .unwrap()
            .resolve("files")
            .unwrap()
            .clone();
        let invocation = Invocation {
            operation: "files".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([(
                "paths".into(),
                Value::List(vec![Value::Reference("path".into())]),
            )]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(manifest.validate(&invocation).is_ok());
        assert!(manifest
            .build_arguments(&BTreeMap::from([(
                "paths".into(),
                Value::List(vec![Value::Reference("path".into())]),
            )]))
            .is_err());
        assert!(manifest
            .build_arguments(&BTreeMap::from([(
                "paths".into(),
                Value::List(vec![Value::String("valid.txt".into())]),
            )]))
            .is_ok());
    }

    #[test]
    fn references_only_defer_for_string_destinations() {
        let dir = tempdir().unwrap();
        write_manifest(
            dir.path(),
            "typed.json",
            r#"{"name":"typed","binary":"tool","parameters":{"text":{"type":"string"},"number":{"type":"integer"},"flag":{"type":"boolean"},"strings":{"type":"list","items":"string"},"numbers":{"type":"list","items":"integer"}},"arguments":[]}"#,
        );
        let manifest = Registry::load(dir.path())
            .unwrap()
            .resolve("typed")
            .unwrap()
            .clone();
        let invocation = |name: &str, value: Value| Invocation {
            operation: "typed".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([(name.into(), value)]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };

        assert!(manifest
            .validate(&invocation("text", Value::Reference("result".into())))
            .is_ok());
        assert!(manifest
            .validate(&invocation(
                "strings",
                Value::List(vec![Value::Reference("result".into())]),
            ))
            .is_ok());
        for (name, value) in [
            ("number", Value::Reference("result".into())),
            ("flag", Value::Reference("result".into())),
            ("strings", Value::Reference("result".into())),
            (
                "numbers",
                Value::List(vec![Value::Reference("result".into())]),
            ),
        ] {
            assert!(manifest.validate(&invocation(name, value)).is_err());
        }
        assert!(manifest
            .build_arguments(&BTreeMap::from([(
                "text".into(),
                Value::Reference("result".into()),
            )]))
            .is_err());
    }

    #[test]
    fn optional_parameter_must_be_guarded_by_its_own_condition() {
        let dir = tempdir().unwrap();
        let path = write_manifest(
            dir.path(),
            "bad-guard.json",
            r#"{"name":"bad","binary":"tool","parameters":{"first":{"type":"string"},"second":{"type":"string"}},"arguments":[{"when_present":"second","append":[{"parameter":"first"}]}]}"#,
        );
        assert!(Registry::load(&path).is_err());
    }

    #[test]
    fn unix_cli_manifests_build_plain_argv_and_resolve_tail_alias() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry = Registry::load(&manifest_dir).unwrap();

        assert_eq!(registry.resolve("tail").unwrap().name, "tail");
        assert_eq!(registry.resolve("follow file").unwrap().name, "tail.follow");
        assert_eq!(
            registry
                .resolve("tail")
                .unwrap()
                .build_arguments(&BTreeMap::from([(
                    "path".into(),
                    Value::String("file".into()),
                )]))
                .unwrap(),
            ["--", "file"]
        );
        assert_eq!(
            registry
                .resolve("tail")
                .unwrap()
                .build_arguments(&BTreeMap::from([
                    (
                        "flags".into(),
                        Value::List(vec![
                            Value::String("-n".into()),
                            Value::String("0".into()),
                            Value::String("-F".into()),
                        ]),
                    ),
                    ("path".into(), Value::String("file".into())),
                ]))
                .unwrap(),
            ["-n", "0", "-F", "--", "file"]
        );
        assert_eq!(
            registry
                .resolve("tail.follow")
                .unwrap()
                .build_arguments(&BTreeMap::from([(
                    "path".into(),
                    Value::String("file".into()),
                )]))
                .unwrap(),
            ["-n", "0", "-F", "--", "file"]
        );
        assert_eq!(registry.resolve("cd").unwrap().builtin, Some(Builtin::Cd));
        assert_eq!(
            registry
                .resolve("cd")
                .unwrap()
                .build_arguments(&BTreeMap::from([(
                    "path".into(),
                    Value::String("folder with spaces".into()),
                )]))
                .unwrap(),
            ["folder with spaces"]
        );
        assert!(registry
            .resolve("pwd")
            .unwrap()
            .build_arguments(&BTreeMap::new())
            .unwrap()
            .is_empty());
        assert_eq!(
            registry
                .resolve("ls")
                .unwrap()
                .build_arguments(&BTreeMap::from([
                    (
                        "flags".into(),
                        Value::List(vec![Value::String("-a".into())]),
                    ),
                    ("path".into(), Value::String("-leading-name".into()),),
                ]))
                .unwrap(),
            ["-a", "--", "-leading-name"]
        );
        assert_eq!(
            registry
                .resolve("wc")
                .unwrap()
                .build_arguments(&BTreeMap::from([(
                    "flags".into(),
                    Value::List(vec![Value::String("-l".into())]),
                )]))
                .unwrap(),
            ["-l"]
        );
        assert!(!registry.resolve("wc").unwrap().cacheable);
        assert_eq!(
            registry
                .resolve("tr")
                .unwrap()
                .build_arguments(&BTreeMap::from([
                    ("from".into(), Value::String("[:lower:]".into())),
                    ("to".into(), Value::String("[:upper:]".into())),
                ]))
                .unwrap(),
            ["--", "[:lower:]", "[:upper:]"]
        );
    }

    #[test]
    fn cd_builtin_rejects_non_path_argument_mappings() {
        let dir = tempdir().unwrap();
        let path = write_manifest(
            dir.path(),
            "bad-cd.json",
            r#"{"name":"cd","binary":"cd","builtin":"cd","parameters":{"path":{"type":"string","required":true}},"arguments":[{"literal":"ignored"}]}"#,
        );
        assert!(Registry::load(&path).is_err());
    }

    #[test]
    fn cat_path_is_optional_and_is_passed_as_a_positional_argument() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry = Registry::load(&manifest_dir).unwrap();
        let cat = registry.resolve("cat").unwrap();

        assert!(cat.accepts_stdin);
        assert!(!cat.cacheable);
        assert_eq!(
            cat.build_arguments(&BTreeMap::from([(
                "path".into(),
                Value::String("-input.txt".into()),
            )]))
            .unwrap(),
            ["--", "-input.txt"]
        );
        assert_eq!(cat.build_arguments(&BTreeMap::new()).unwrap(), ["--"]);
        assert_eq!(
            cat.build_arguments(&BTreeMap::from([
                ("path".into(), Value::String("first.txt".into())),
                (
                    "files".into(),
                    Value::List(vec![
                        Value::String("-second.txt".into()),
                        Value::String("third.txt".into())
                    ])
                ),
            ]))
            .unwrap(),
            ["--", "first.txt", "-second.txt", "third.txt"]
        );
    }

    #[test]
    fn rejects_nul_in_binary_literals_and_string_values() {
        let dir = tempdir().unwrap();
        for (filename, manifest) in [
            (
                "nul-binary.json",
                r#"{"name":"bad","binary":"tool\u0000bad","arguments":[]}"#,
            ),
            (
                "nul-argument.json",
                r#"{"name":"bad","binary":"tool","arguments":[{"literal":"bad\u0000arg"}]}"#,
            ),
        ] {
            let path = write_manifest(dir.path(), filename, manifest);
            assert!(Registry::load(&path).is_err(), "accepted {filename}");
        }

        let path = write_manifest(
            dir.path(),
            "strings.json",
            r#"{"name":"strings","binary":"tool","parameters":{"text":{"type":"string"},"items":{"type":"list","items":"string"}},"arguments":[]}"#,
        );
        let manifest = Registry::load(&path)
            .unwrap()
            .resolve("strings")
            .unwrap()
            .clone();
        for value in [
            Value::String("bad\0text".into()),
            Value::List(vec![Value::String("bad\0item".into())]),
        ] {
            let parameter = if matches!(value, Value::List(_)) {
                "items"
            } else {
                "text"
            };
            let invocation = Invocation {
                operation: "strings".into(),
                direct: false,
                discard_stderr: false,
                parameters: BTreeMap::from([(parameter.into(), value.clone())]),
                binding: None,
                cache: false,
                sensitive_binding: false,
                status_binding: None,
                result_binding: None,
                retry: None,
                timeout_ms: None,
                kill_after_ms: None,
                timeout_signal: None,
            };
            assert!(manifest.validate(&invocation).is_err());
            assert!(manifest
                .build_arguments(&BTreeMap::from([(parameter.into(), value)]))
                .is_err());
        }
    }
    #[test]
    fn opt_manifest_borrowed_argv_matches_owned_for_all_scalar_and_spread_values() {
        let dir = tempdir().unwrap();
        let path = write_manifest(
            dir.path(),
            "borrowed.json",
            r#"{"name":"check","binary":"tool","parameters":{"text":{"type":"string","required":true},"number":{"type":"integer","required":true},"flag":{"type":"boolean","required":true},"items":{"type":"list","items":"string","required":true},"extra":{"type":"list","items":"string"}},"arguments":[{"literal":"π"},{"parameter":"text"},{"parameter":"number"},{"parameter":"flag"},{"spread":"items"},{"when_present":"extra","append":[{"literal":"extra"},{"spread":"extra"}]}]}"#,
        );
        let registry = Registry::load(&path).unwrap();
        let manifest = registry.resolve("check").unwrap();
        let values = BTreeMap::from([
            ("text".into(), Value::String(String::new())),
            ("number".into(), Value::Integer(-7)),
            ("flag".into(), Value::Bool(false)),
            (
                "items".into(),
                Value::List(vec![
                    Value::String(String::new()),
                    Value::String("雪".into()),
                ]),
            ),
            (
                "extra".into(),
                Value::List(vec![Value::String("🌱".into())]),
            ),
        ]);
        let expected = ["π", "", "-7", "false", "", "雪", "extra", "🌱"];
        assert_eq!(
            manifest.build_arguments(&values).unwrap(),
            expected.map(str::to_owned)
        );
        let borrowed = manifest.build_arguments_borrowed(&values).unwrap();
        let rendered: Vec<&str> = borrowed.iter().map(|argument| argument.as_ref()).collect();
        assert_eq!(rendered, expected);
        assert!(matches!(
            &borrowed[0],
            Cow::Borrowed(value) if *value == "π"
        ));
        assert!(matches!(
            &borrowed[2],
            Cow::Owned(value) if value.as_str() == "-7"
        ));

        let mut invalid = values.clone();
        invalid.insert("text".into(), Value::String("bad\0text".into()));
        assert_eq!(
            manifest.build_arguments(&invalid).unwrap_err().to_string(),
            manifest
                .build_arguments_borrowed(&invalid)
                .unwrap_err()
                .to_string()
        );
    }
}

#[cfg(test)]
mod argument_decoder_compat {
    use super::*;

    // Retain the exact former decoder as an independent accept/reject and
    // variant-selection oracle for legacy nodes. The former deny_unknown_fields
    // setting also rejects sequence-shaped nodes; do not broaden legacy syntax.
    #[derive(Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum LegacyArgument {
        Literal {
            literal: String,
        },
        Parameter {
            parameter: String,
        },
        Spread {
            spread: String,
        },
        WhenPresent {
            when_present: String,
            append: Vec<LegacyArgument>,
        },
    }
    impl From<LegacyArgument> for RawArgument {
        fn from(value: LegacyArgument) -> Self {
            match value {
                LegacyArgument::Literal { literal } => Self::Literal { literal },
                LegacyArgument::Parameter { parameter } => Self::Parameter { parameter },
                LegacyArgument::Spread { spread } => Self::Spread { spread },
                LegacyArgument::WhenPresent {
                    when_present,
                    append,
                } => Self::WhenPresent {
                    when_present,
                    append: append.into_iter().map(Into::into).collect(),
                },
            }
        }
    }
    fn compare(source: &str) {
        let legacy = serde_json::from_str::<LegacyArgument>(source).map(RawArgument::from);
        let current = serde_json::from_str::<RawArgument>(source);
        assert_eq!(
            current.is_ok(),
            legacy.is_ok(),
            "acceptance differs: {source}"
        );
        if let (Ok(current), Ok(legacy)) = (current, legacy) {
            assert_eq!(
                format!("{current:?}"),
                format!("{legacy:?}"),
                "mapping differs: {source}"
            );
        }
    }
    #[test]
    fn argument_decoder_matches_legacy_objects_duplicates_sequences_and_nesting() {
        let keys = [
            "literal",
            "parameter",
            "spread",
            "when_present",
            "append",
            "extra",
        ];
        let values = [
            r#""p""#,
            r#""""#,
            r#""snow 雪\\end""#,
            "null",
            "true",
            "7",
            "1.5",
            "[]",
            r#"[{"literal":"x"}]"#,
            "{}",
        ];
        for key in keys {
            for value in values {
                compare(&format!("{{\"{key}\":{value}}}"));
                for other in keys {
                    for next in values {
                        // Repeating the same key is intentional; do not build
                        // through serde_json::Value, which would erase it.
                        compare(&format!("{{\"{key}\":{value},\"{other}\":{next}}}"));
                    }
                }
            }
        }
        for first in values {
            compare(&format!("[{first}]"));
            for second in values {
                compare(&format!("[{first},{second}]"));
                compare(&format!("[{first},{second},null]"));
            }
        }
        for source in [
            "null",
            "true",
            "7",
            r#""p""#,
            "[]",
            "{}",
            r#"{"literal":"x","parameter":"p","append":[]}"#,
            r#"{"literal":"\u0000"}"#,
            r#"{"lit\u0065ral":"escaped key"}"#,
            r#"{"literal":"x","literal":"x"}"#,
            r#"{"when_present":"p","append":[],"append":[]}"#,
        ] {
            compare(source);
        }
        let mut object = r#"{"literal":"end"}"#.to_owned();
        let mut sequence = r#"["end"]"#.to_owned();
        for _ in 0..70 {
            compare(&object);
            compare(&sequence);
            object = format!("{{\"when_present\":\"p\",\"append\":[{object}]}}");
            sequence = format!("[\"p\",[{sequence}]]");
        }
    }
    #[test]
    fn argument_decoder_matches_all_shipped_catalog_nodes() {
        fn visit(value: &serde_json::Value, extensions: &mut usize) {
            if value.get("json_arguments").is_some() {
                let source = value.to_string();
                assert_eq!(
                    value["json_arguments"], true,
                    "invalid extension node: {source}"
                );
                assert!(
                    serde_json::from_str::<LegacyArgument>(&source).is_err(),
                    "new json_arguments node unexpectedly belongs to the legacy grammar: {source}"
                );
                assert!(matches!(
                    serde_json::from_str::<RawArgument>(&source),
                    Ok(RawArgument::JsonArguments)
                ));
                *extensions += 1;
            } else if value.get("json_parameter").is_some() {
                // Extension nodes are outside the legacy grammar, so the legacy
                // oracle cannot compare them. Check the current decoder directly.
                let source = value.to_string();
                assert!(
                    value["json_parameter"].is_string(),
                    "invalid json_parameter node: {source}"
                );
                assert!(
                    serde_json::from_str::<LegacyArgument>(&source).is_err(),
                    "new json_parameter node unexpectedly belongs to the legacy grammar: {source}"
                );
                assert!(matches!(
                    serde_json::from_str::<RawArgument>(&source),
                    Ok(RawArgument::JsonParameter { .. })
                ));
                *extensions += 1;
            } else if value.get("prefix").is_some() {
                // `{"prefix": ..., "parameter": ...}` is also an extension node.
                let source = value.to_string();
                assert!(
                    value["prefix"].is_string() && value["parameter"].is_string(),
                    "invalid prefix node: {source}"
                );
                assert!(
                    serde_json::from_str::<LegacyArgument>(&source).is_err(),
                    "new prefix node unexpectedly belongs to the legacy grammar: {source}"
                );
                assert!(matches!(
                    serde_json::from_str::<RawArgument>(&source),
                    Ok(RawArgument::PrefixedParameter { .. })
                ));
                *extensions += 1;
            } else if !contains_extension(value) {
                compare(&value.to_string());
            }
            if let Some(children) = value.get("append").and_then(|v| v.as_array()) {
                for child in children {
                    visit(child, extensions);
                }
            }
        }
        // A `when_present` wrapper around an extension node is checked through
        // its children, because the legacy oracle rejects the whole wrapper.
        fn contains_extension(value: &serde_json::Value) -> bool {
            value.get("json_arguments").is_some()
                || value.get("json_parameter").is_some()
                || value.get("prefix").is_some()
                || value
                    .get("append")
                    .and_then(|v| v.as_array())
                    .is_some_and(|children| children.iter().any(contains_extension))
        }
        let mut extensions = 0;
        for entry in
            std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")).unwrap()
        {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let source = std::fs::read_to_string(path).unwrap();
                let manifest: serde_json::Value = serde_json::from_str(&source).unwrap();
                for node in manifest["arguments"].as_array().unwrap() {
                    visit(node, &mut extensions);
                }
            }
        }
        assert!(
            extensions > 0,
            "catalog should exercise the new argument node"
        );
    }
}

#[cfg(test)]
mod first_token_rule_tests {
    use super::*;

    fn deny_exec() -> ParameterSpec {
        ParameterSpec {
            description: None,
            kind: ParameterType::List,
            item_type: Some(ParameterType::String),
            schema: None,
            enum_values: None,
            pattern: None,
            required: true,
            min_items: None,
            minimum: None,
            maximum: None,
            min_length: None,
            nonempty: false,
            allow_first_token: Vec::new(),
            deny_first_token: vec!["exec".into(), "execr".into()],
            forbid_option_items: false,
            fields: None,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
        }
    }

    fn option_spec() -> ParameterSpec {
        let mut spec = deny_exec();
        spec.deny_first_token.clear();
        spec.forbid_option_items = true;
        spec
    }

    #[test]
    fn option_rule_applies_to_every_item_and_allows_plain_numbers() {
        let spec = option_spec();
        let items = |list: &[&str]| -> Vec<Value> {
            list.iter()
                .map(|item| Value::String((*item).into()))
                .collect()
        };
        assert!(check_option_items("a", &spec, &items(&["workspace", "2"]), false).is_ok());
        assert!(
            check_option_items("a", &spec, &items(&["resizeactive", "-10", "0"]), false).is_ok()
        );
        assert!(check_option_items(
            "a",
            &spec,
            &items(&["resizeactive", "-10%", "10.5%"]),
            false
        )
        .is_ok());
        assert!(
            check_option_items("a", &spec, &items(&["workspace", "--batch", "x"]), false).is_err()
        );
        assert!(check_option_items("a", &spec, &items(&["workspace", "-j"]), false).is_err());
        assert!(check_option_items("a", &spec, &items(&["workspace", "1;2"]), false).is_err());
        assert!(check_option_items("a", &spec, &items(&["workspace", "a\nb"]), false).is_err());
        assert!(check_option_items("a", &spec, &items(&["workspace", "a\0b"]), false).is_err());
        assert!(check_option_items("a", &spec, &items(&["-"]), false).is_err());
        assert!(check_option_items("a", &spec, &items(&["-10x"]), false).is_err());
        let reference = [Value::Reference("word".into())];
        assert!(check_option_items("a", &spec, &reference, true).is_ok());
        assert!(check_option_items("a", &spec, &reference, false).is_err());
    }

    #[test]
    fn option_rule_is_off_unless_declared() {
        let spec = deny_exec();
        assert!(check_option_items("a", &spec, &[Value::String("--batch".into())], false).is_ok());
    }

    fn text(value: &str) -> [Value; 1] {
        [Value::String(value.into())]
    }

    #[test]
    fn deny_rule_compares_the_whole_first_item() {
        let spec = deny_exec();
        assert!(check_first_token("arguments", &spec, &[Value::Integer(1)]).is_err());
        assert!(check_first_token("arguments", &spec, &[Value::Reference("word".into())]).is_err());
        assert!(check_first_token("arguments", &spec, &text("EXEC")).is_err());
        assert!(check_first_token("arguments", &spec, &text("execr")).is_err());
        assert!(check_first_token("arguments", &spec, &text("-j")).is_err());
        assert!(check_first_token("arguments", &spec, &text("workspace")).is_ok());
        // Whole-item comparison: a sub-word match is not a refusal, and the
        // deny list is never bypassed by reading only part of the item.
        assert!(check_first_token("arguments", &spec, &text("executive")).is_ok());
        assert!(check_first_token("arguments", &spec, &[]).is_ok());
    }

    #[test]
    fn rules_refuse_blank_and_option_shaped_first_items() {
        let spec = deny_exec();
        for item in ["", "   ", "\t", "-j", " -j", "--exec"] {
            assert!(
                check_first_token("arguments", &spec, &text(item)).is_err(),
                "{item:?}"
            );
        }
    }

    #[test]
    fn allow_list_requires_a_first_item_and_matches_the_whole_item() {
        let mut spec = deny_exec();
        spec.deny_first_token.clear();
        spec.allow_first_token = vec!["workspace".into(), "exec".into()];
        assert!(check_first_token("arguments", &spec, &[]).is_err());
        assert!(check_first_token("arguments", &spec, &text("WORKSPACE")).is_ok());
        assert!(check_first_token("arguments", &spec, &text("workspace 2")).is_err());
        assert!(check_first_token("arguments", &spec, &text("exec,")).is_err());
        assert!(check_first_token("arguments", &spec, &text("unknown")).is_err());
        assert!(check_first_token("arguments", &spec, &text(" exec")).is_err());
    }

    #[test]
    fn shipped_mode_and_hex_patterns_validate_literals_and_defer_references() {
        let mode = parse_manifest(include_str!("../manifests/core.fs_ensure_file.json")).unwrap();
        let hex = parse_manifest(include_str!("../manifests/core.color_parse_rgb.json")).unwrap();
        assert_eq!(
            mode.contract()["parameters_schema"]["properties"]["mode"]["pattern"],
            "^[0-7]{1,4}$"
        );
        assert_eq!(
            hex.contract()["parameters_schema"]["properties"]["default_hex"]["pattern"],
            "^#?[0-9A-Fa-f]{6}$"
        );

        let mode_values = |value: Value| {
            BTreeMap::from([
                ("path".into(), Value::String("/tmp/file".into())),
                ("content".into(), Value::String("x".into())),
                ("mode".into(), value),
            ])
        };
        let validates_literals = |manifest: &Manifest, parameters: BTreeMap<String, Value>| {
            manifest.validate(&Invocation {
                operation: manifest.name.clone(),
                direct: false,
                discard_stderr: false,
                parameters,
                binding: None,
                cache: false,
                sensitive_binding: false,
                status_binding: None,
                result_binding: None,
                retry: None,
                timeout_ms: None,
                kill_after_ms: None,
                timeout_signal: None,
            })
        };
        for valid in ["0", "0644", "7777"] {
            let supplied = mode_values(Value::String(valid.into()));
            assert!(
                validates_literals(&mode, supplied.clone()).is_ok(),
                "{valid}"
            );
            assert!(mode.build_arguments(&supplied).is_ok(), "{valid}");
        }
        for invalid in ["", "8888", "00000", " 644", "６４４"] {
            let supplied = mode_values(Value::String(invalid.into()));
            assert!(
                validates_literals(&mode, supplied.clone()).is_err(),
                "{invalid:?}"
            );
            assert!(mode.build_arguments(&supplied).is_err(), "{invalid:?}");
        }
        for valid in ["12aB34", "#12aB34", "ABCDEF", "#abcdef"] {
            let supplied = BTreeMap::from([("default_hex".into(), Value::String(valid.into()))]);
            assert!(
                validates_literals(&hex, supplied.clone()).is_ok(),
                "{valid}"
            );
            assert!(hex.build_arguments(&supplied).is_ok(), "{valid}");
        }
        for invalid in ["", "#", "zzzzzz", "##12345", "12345", "1234567"] {
            let supplied = BTreeMap::from([("default_hex".into(), Value::String(invalid.into()))]);
            assert!(
                validates_literals(&hex, supplied.clone()).is_err(),
                "{invalid:?}"
            );
            assert!(hex.build_arguments(&supplied).is_err(), "{invalid:?}");
        }

        let dynamic_mode = Invocation {
            operation: mode.name.clone(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([
                ("path".into(), Value::String("/tmp/file".into())),
                ("content".into(), Value::String("x".into())),
                ("mode".into(), Value::Reference("runtime_mode".into())),
            ]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(mode.validate(&dynamic_mode).is_ok());
        let dynamic_hex = Invocation {
            operation: hex.name.clone(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([(
                "default_hex".into(),
                Value::Reference("runtime_color".into()),
            )]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        assert!(hex.validate(&dynamic_hex).is_ok());
    }

    #[test]
    fn arbitrary_shadow_manifests_keep_unrestricted_string_parameters() {
        let custom = parse_manifest(
            r#"{"name":"fs.ensure_file","binary":"custom-helper","parameters":{"mode":{"type":"string","required":true}},"arguments":[{"parameter":"mode"}]}"#,
        )
        .unwrap();
        let supplied = BTreeMap::from([("mode".into(), Value::String("custom-format".into()))]);
        assert!(custom.build_arguments(&supplied).is_ok());
    }
}
