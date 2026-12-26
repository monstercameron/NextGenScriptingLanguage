//! Local, integrity-checked packages for finite and persistent `.program` applet modules.
//!
//! This module deliberately performs no installation or network access. A
//! package is loaded from an explicit manifest path, all paths are resolved
//! relative to the file that declares them, and optional lock data is verified
//! against the complete local dependency graph.

use crate::ast::{
    InputDeclaration, InputType, Invocation, OutputDeclaration, OutputType as AstOutputType,
    Program, ReusableProgram, Step, StepKind, Trigger,
};
pub use crate::contracts::ProgramModule;
use crate::contracts::{
    deserialize_present, AppletBackend, AppletContract, AppletPorts, Lifecycle, OutcomeKind,
    OutcomeSpec, OutputSchema, OutputType, PortDelivery, ValueSchema,
};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const PROGRAM_MODULE_INTERFACE_VERSION: u32 = 1;
/// Persistent service exports use an explicit v2 boundary. V1 continues to
/// describe finite reusable definitions and is never reinterpreted.
pub const PROGRAM_MODULE_SERVICE_INTERFACE_VERSION: u32 = 2;
/// Reserved root selector for a v2 persistent source; it is not a definition.
pub const PROGRAM_MODULE_SERVICE_ROOT_ENTRY: &str = "main";
pub const PROGRAM_MODULE_PACKAGE_FORMAT: u32 = 1;
pub const PROGRAM_MODULE_LOCK_FORMAT: u32 = 1;
pub const MODULE_PACKAGE_DIR: &str = "package";
pub const MODULE_PACKAGE_MANIFEST_FILE: &str = "program.modules.json";
pub const MODULE_PACKAGE_LOCK_FILE: &str = "program.modules.lock.json";
pub const MODULE_INTERFACE_DRIFT_CODE: &str = "module.interface.drift";
pub const MAX_PROGRAM_MODULE_DEPTH: usize = 16;
pub const MAX_PROGRAM_MODULE_PACKAGES: usize = 128;
pub const MAX_PROGRAM_MODULES_PER_RUN: usize = 128;
pub const MAX_PROGRAM_MODULE_GRAPH_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_PROGRAM_MODULE_RUN_BYTES: usize = 16 * 1024 * 1024;
const MAX_MODULE_MANIFEST_BYTES: usize = 1024 * 1024;

pub const fn supports_program_module_finite_interface(version: u32) -> bool {
    version == PROGRAM_MODULE_INTERFACE_VERSION
}

pub const fn supports_program_module_service_interface(version: u32) -> bool {
    version == PROGRAM_MODULE_SERVICE_INTERFACE_VERSION
}

pub const fn supports_program_module_interface(version: u32) -> bool {
    supports_program_module_finite_interface(version)
        || supports_program_module_service_interface(version)
}

/// Strict JSON package manifest format. `source_sha256` pins the `.program`
/// source bytes. Every dependency pins its manifest bytes, exact local path,
/// package source, package version requirement, and interface-version range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramModulePackageManifest {
    pub format_version: u32,
    pub name: String,
    pub version: String,
    pub interface_version: u32,
    pub source: PathBuf,
    pub source_sha256: String,
    pub exports: BTreeMap<String, ProgramModuleExport>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, ProgramModuleDependency>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramModuleExport {
    pub entry: String,
    pub interface_version: u32,
    pub inputs: Vec<ProgramModuleInput>,
    pub output: OutputSchema,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<OutcomeSpec>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub result_envelope: bool,
    pub lifecycle: ModuleLifecycle,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<String>,
    /// Typed graph ports are optional for legacy finite exports. When present
    /// on a persistent service, inputs describe startup bindings and one event
    /// port describes the value emitted by each handler run.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ports: Option<AppletPorts>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramModuleInputType {
    Text,
    Integer,
    Boolean,
    TextList,
    Json,
}

impl From<ProgramModuleInputType> for InputType {
    fn from(value: ProgramModuleInputType) -> Self {
        match value {
            ProgramModuleInputType::Text => InputType::Text,
            ProgramModuleInputType::Integer => InputType::Integer,
            ProgramModuleInputType::Boolean => InputType::Boolean,
            ProgramModuleInputType::TextList => InputType::TextList,
            ProgramModuleInputType::Json => InputType::Json,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramModuleInput {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ProgramModuleInputType,
    pub required: bool,
    /// Relative schema path from `matching "PATH"` on a `json` input (#512).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_path: Option<String>,
}

/// Lifecycle vocabulary is intentionally broader than the finite runtime so
/// unsupported package declarations produce a useful validation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModuleLifecycle {
    OneShot,
    Listener,
    Schedule,
    PersistentWorker,
    UiComponent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramModuleDependency {
    /// Relative path to the dependency's package manifest.
    pub manifest: PathBuf,
    /// SHA-256 of the dependency `.program` source bytes.
    pub source_sha256: String,
    /// SHA-256 of the dependency manifest bytes, pinning its export metadata.
    pub manifest_sha256: String,
    /// SemVer range. The supported forms are an exact version or a caret range.
    pub version: String,
    pub interface_min: u32,
    /// Exclusive upper bound on the stable module interface version.
    pub interface_max_exclusive: u32,
}

/// A generated, deterministic lock snapshot. Loading verifies that it exactly
/// describes the reachable package graph; it never rewrites the lock file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramModuleLock {
    pub lock_version: u32,
    pub root: String,
    pub packages: BTreeMap<String, LockedProgramModule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedProgramModule {
    /// Canonical package-manifest path relative to the module root.
    #[serde(with = "portable_module_path")]
    pub manifest: PathBuf,
    pub version: String,
    pub interface_version: u32,
    pub manifest_sha256: String,
    pub source_sha256: String,
}

mod portable_module_path {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::path::{Component, Path, PathBuf};

    pub fn serialize<S>(path: &Path, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(value) => parts.push(
                    value
                        .to_str()
                        .ok_or_else(|| serde::ser::Error::custom("module path is not UTF-8"))?,
                ),
                _ => {
                    return Err(serde::ser::Error::custom(
                        "module lock path is not relative",
                    ));
                }
            }
        }
        serializer.serialize_str(&parts.join("/"))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
    where
        D: Deserializer<'de>,
    {
        let path = String::deserialize(deserializer)?;
        let portable = path.replace('\\', "/");
        let parsed = Path::new(&portable);
        if parsed.as_os_str().is_empty()
            || parsed
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(serde::de::Error::custom(
                "module lock path must be relative",
            ));
        }
        Ok(parsed.to_path_buf())
    }
}

#[derive(Debug, Clone)]
pub struct LoadedProgramModule {
    pub reference: ProgramModule,
    pub package_name: String,
    pub package_version: String,
    pub manifest_path: PathBuf,
    pub source_path: PathBuf,
    pub source_sha256: String,
    pub manifest_sha256: String,
    pub program: Arc<Program>,
    pub entry: LoadedProgramEntry,
    pub export: ProgramModuleExport,
    /// Bytes in this package and its verified transitive package graph.
    pub expanded_bytes: usize,
    /// Stable, sorted fingerprints for the root package and every dependency.
    pub transitive_fingerprints: Vec<ModuleFingerprint>,
}

#[derive(Debug, Clone)]
pub struct LoadedProgramSource {
    pub reference: ProgramModule,
    pub source_path: PathBuf,
    pub source_sha256: String,
    pub program: Arc<Program>,
    pub entry: LoadedProgramEntry,
    /// The package export declaration, when this source came from a package.
    pub export: Option<ProgramModuleExport>,
    /// The source and every package manifest/source in the resolved graph.
    pub transitive_fingerprints: Vec<ModuleFingerprint>,
    /// Bytes read for this source and its complete verified package graph.
    pub expanded_bytes: usize,
    /// The verified package graph, when this export was declared by a package.
    /// Retaining it lets preflight build a package-local alias scope without
    /// re-reading paths once execution has started.
    pub package: Option<Arc<LoadedProgramModulePackage>>,
    /// Stable digest for checkpoint identity, including the selected entry.
    pub checkpoint_fingerprint: String,
}

/// The selected executable unit in a loaded module. Persistent services use
/// the source's top-level `Program`; the `ProgramService` variant deliberately
/// carries no copied/fabricated finite definition.
#[derive(Debug, Clone)]
pub enum LoadedProgramEntry {
    Finite(ReusableProgram),
    ProgramService,
}

impl LoadedProgramSource {
    pub fn finite_definition(&self) -> Option<&ReusableProgram> {
        match &self.entry {
            LoadedProgramEntry::Finite(definition) => Some(definition),
            LoadedProgramEntry::ProgramService => None,
        }
    }

    pub fn is_program_service(&self) -> bool {
        matches!(&self.entry, LoadedProgramEntry::ProgramService)
    }

    pub fn input_declarations(&self) -> &[InputDeclaration] {
        match &self.entry {
            LoadedProgramEntry::Finite(definition) => &definition.inputs,
            LoadedProgramEntry::ProgramService => &self.program.inputs,
        }
    }

    pub fn body_steps(&self) -> &[Step] {
        match &self.entry {
            LoadedProgramEntry::Finite(definition) => &definition.steps,
            LoadedProgramEntry::ProgramService => &self.program.steps,
        }
    }
}

impl LoadedProgramModule {
    pub fn finite_definition(&self) -> Option<&ReusableProgram> {
        match &self.entry {
            LoadedProgramEntry::Finite(definition) => Some(definition),
            LoadedProgramEntry::ProgramService => None,
        }
    }
}

impl LoadedProgramSource {
    /// Ensure the applet manifest publishes the same stable interface as its
    /// selected package export. Direct modules rely on the outer applet
    /// manifest as their interface declaration.
    pub fn validate_contract(&self, contract: &AppletContract) -> Result<()> {
        contract.validate_interface()?;
        if contract.backend != AppletBackend::ProgramModule
            || contract.program.as_ref() != Some(&self.reference)
        {
            bail!("program module descriptor does not match the applet contract");
        }
        let expected_lifecycle = match self.reference.interface_version {
            PROGRAM_MODULE_INTERFACE_VERSION => Lifecycle::OneShot,
            PROGRAM_MODULE_SERVICE_INTERFACE_VERSION => Lifecycle::ProgramService,
            version => bail!("unsupported program module interface version {version}"),
        };
        if contract.lifecycle != expected_lifecycle {
            bail!("program module lifecycle does not match its interface version");
        }
        if let Some(export) = &self.export {
            let ports_must_match = export.ports.is_some()
                || export.interface_version == PROGRAM_MODULE_SERVICE_INTERFACE_VERSION;
            if contract.output.as_ref() != Some(&export.output)
                || contract.outcomes != export.outcomes
                || contract.result_envelope != export.result_envelope
                || contract.capabilities != export.capabilities
                || contract.effects != export.effects
                || (ports_must_match && contract.ports != export.ports)
            {
                bail!("applet contract does not match package export interface metadata");
            }
        }
        if self.is_program_service() {
            let output = contract.output.as_ref().ok_or_else(|| {
                anyhow!("program module service requires a typed output contract")
            })?;
            validate_service_ports(
                "applet contract",
                self.input_declarations(),
                output,
                contract.result_envelope,
                contract.ports.as_ref(),
            )?;
        }
        Ok(())
    }

    /// Validate the full applet boundary before the caller starts effects.
    /// The manifest owns public parameter types; the selected definition owns
    /// the module's internal input declarations.
    pub fn validate_applet_manifest(&self, manifest: &crate::manifest::Manifest) -> Result<()> {
        let contract = manifest.execution_contract().ok_or_else(|| {
            anyhow!("program module applet requires a versioned execution contract")
        })?;
        self.validate_contract(contract)?;
        if self.is_program_service() && manifest.accepts_stdin {
            bail!("program module services cannot accept ambient stdin");
        }
        let inputs = self
            .input_declarations()
            .iter()
            .map(|input| (input.name.clone(), input.kind, input.default.is_none()))
            .collect::<Vec<_>>();
        manifest.validate_program_module_inputs(&inputs)
    }
}

/// Immutable per-execution snapshot of every module directly reachable from
/// a program or graph invocation list. Sources and package metadata are loaded
/// once during preflight and retained for execution, so the runtime never
/// resolves module paths after caller effects have started.
#[derive(Clone, Default)]
pub struct ProgramModuleSession {
    modules: BTreeMap<ModuleKey, Arc<LoadedProgramSource>>,
    child_registries: BTreeMap<ModuleKey, crate::manifest::Registry>,
    fingerprints: BTreeMap<String, String>,
    body_invocations: Vec<(String, Invocation)>,
    scoped_body_invocations: Vec<(crate::manifest::Registry, Invocation)>,
    unpinned_body_calls: Vec<String>,
    expanded_bytes: usize,
}

impl std::fmt::Debug for ProgramModuleSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgramModuleSession")
            .field("module_count", &self.modules.len())
            .field("fingerprints", &self.fingerprints)
            .field("body_call_count", &self.body_invocations.len())
            .field("unpinned_body_calls", &self.unpinned_body_calls)
            .field("expanded_bytes", &self.expanded_bytes)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ModuleKey {
    scope: Option<String>,
    origin: PathBuf,
    name: String,
}

impl ModuleKey {
    fn new(
        registry: &crate::manifest::Registry,
        manifest: &crate::manifest::Manifest,
    ) -> Result<Self> {
        Ok(Self {
            scope: registry.scope_identity().map(str::to_owned),
            origin: manifest
                .origin()
                .ok_or_else(|| anyhow!("program module manifest has no file origin"))?
                .to_path_buf(),
            name: manifest.name.clone(),
        })
    }

    fn fingerprint_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.scope.as_deref().unwrap_or("catalog"),
            self.origin.display(),
            self.name
        )
    }
}

impl ProgramModuleSession {
    /// Preload modules referenced by a parsed finite program. All reusable
    /// definitions are scanned as well as top-level statements, matching the
    /// runtime's whole-source preflight behavior.
    pub fn preload_program(
        program: &Program,
        registry: &crate::manifest::Registry,
    ) -> Result<Self> {
        let calls = program_invocations(program);
        for call in &calls {
            let manifest = registry
                .resolve_call(call)
                .with_context(|| format!("preflighting module call {:?}", call.operation))?;
            if manifest_is_program_service(manifest) {
                bail!(
                    "persistent `.program` service {:?} can run only as a graph service node, not as a finite program call",
                    manifest.name
                );
            }
        }
        Self::preload_invocations(registry, calls)
    }

    /// Preload modules referenced by an already extracted invocation list,
    /// such as a graph plan. The iterator is resolved through the same
    /// registry used for execution; there is no package discovery or fetch.
    pub fn preload_invocations<'a>(
        registry: &crate::manifest::Registry,
        calls: impl IntoIterator<Item = &'a Invocation>,
    ) -> Result<Self> {
        let mut session = Self::default();
        let mut ancestry = Vec::new();
        for call in calls {
            let manifest = registry
                .resolve_call(call)
                .with_context(|| format!("preflighting module call {:?}", call.operation))?;
            if manifest.execution_backend() == AppletBackend::ProgramModule {
                session.preload_manifest(registry, manifest, 0, &mut ancestry)?;
            }
        }
        Ok(session)
    }

    fn preload_manifest(
        &mut self,
        registry: &crate::manifest::Registry,
        manifest: &crate::manifest::Manifest,
        depth: usize,
        ancestry: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let key = ModuleKey::new(registry, manifest)?;
        if self.modules.contains_key(&key) {
            return Ok(());
        }
        let contract = manifest.execution_contract().ok_or_else(|| {
            anyhow!(
                "program module applet {:?} requires an execution contract",
                manifest.name
            )
        })?;
        let reference = contract.program.as_ref().ok_or_else(|| {
            anyhow!(
                "program module applet {:?} has no program descriptor",
                manifest.name
            )
        })?;
        let origin = manifest.origin().ok_or_else(|| {
            anyhow!(
                "program module applet {:?} has no file manifest origin",
                manifest.name
            )
        })?;
        let root = registry.module_root().ok_or_else(|| {
            anyhow!(
                "program module applet {:?} has no configured module root",
                manifest.name
            )
        })?;
        let loaded = Arc::new(
            load_program_module(reference, origin, root)
                .with_context(|| format!("preloading program module applet {:?}", manifest.name))?,
        );
        self.preload_loaded(registry, manifest, key, loaded, depth, ancestry)
    }

    fn preload_loaded(
        &mut self,
        registry: &crate::manifest::Registry,
        manifest: &crate::manifest::Manifest,
        key: ModuleKey,
        loaded: Arc<LoadedProgramSource>,
        depth: usize,
        ancestry: &mut Vec<PathBuf>,
    ) -> Result<()> {
        if self.modules.contains_key(&key) {
            return Ok(());
        }
        if depth >= MAX_PROGRAM_MODULE_DEPTH {
            bail!("program module import depth exceeds {MAX_PROGRAM_MODULE_DEPTH}");
        }
        if self.modules.len() >= MAX_PROGRAM_MODULES_PER_RUN {
            bail!("program execution reaches more than {MAX_PROGRAM_MODULES_PER_RUN} modules");
        }
        loaded.validate_applet_manifest(manifest)?;

        if let Some(package) = &loaded.package {
            if ancestry.contains(&package.manifest_path) {
                bail!(
                    "program module import cycle reaches {}",
                    package.manifest_path.display()
                );
            }
            ancestry.push(package.manifest_path.clone());
        }

        let (child_registry, imported) = match &loaded.package {
            Some(package) => build_dependency_scope(registry, package)?,
            None => (registry.clone(), BTreeMap::new()),
        };
        if loaded.is_program_service() {
            validate_program_module_listener_source(&loaded.program, &child_registry)
                .with_context(|| {
                    format!(
                        "preflighting listener source for module {:?}",
                        manifest.name
                    )
                })?;
        }
        self.modules.insert(key.clone(), Arc::clone(&loaded));
        self.child_registries
            .insert(key.clone(), child_registry.clone());
        self.fingerprints
            .insert(key.fingerprint_key(), loaded.checkpoint_fingerprint.clone());
        self.expanded_bytes = self
            .expanded_bytes
            .checked_add(loaded.expanded_bytes)
            .ok_or_else(|| anyhow!("program module source size overflow"))?;
        if self.expanded_bytes > MAX_PROGRAM_MODULE_RUN_BYTES {
            bail!(
                "program module sources exceed {MAX_PROGRAM_MODULE_RUN_BYTES} bytes for one execution"
            );
        }

        match &loaded.entry {
            LoadedProgramEntry::Finite(definition) => {
                let child_program = Program {
                    definitions: loaded.program.definitions.clone(),
                    inputs: definition.inputs.clone(),
                    steps: definition.steps.clone(),
                    output: None,
                    trigger: None,
                };
                crate::runtime::validate(&child_program, &child_registry)
                    .with_context(|| format!("validating module applet {:?}", manifest.name))?;
            }
            LoadedProgramEntry::ProgramService => {
                crate::runtime::validate(&loaded.program, &child_registry)
                    .with_context(|| format!("validating module service {:?}", manifest.name))?;
            }
        }

        for call in program_invocations_for_source(&loaded.program, &loaded.entry) {
            if let (Some(package), Some((alias, export))) =
                (&loaded.package, call.operation.rsplit_once('.'))
            {
                if package.manifest.dependencies.contains_key(alias) {
                    let child = package.dependencies.get(alias).ok_or_else(|| {
                        anyhow!("verified module dependency {alias:?} was not retained")
                    })?;
                    if !child.manifest.exports.contains_key(export) {
                        bail!(
                            "program module dependency alias {alias:?} does not export {export:?}"
                        );
                    }
                }
            }
            let child_manifest = child_registry.resolve_call(&call).with_context(|| {
                format!(
                    "preflighting call {:?} in module {:?}",
                    call.operation, manifest.name
                )
            })?;
            if manifest_is_program_service(child_manifest) {
                bail!(
                    "persistent `.program` service {:?} can run only as a graph service node; module {:?} invokes it as a finite applet",
                    child_manifest.name,
                    manifest.name
                );
            }
            self.body_invocations
                .push((manifest.name.clone(), call.clone()));
            self.scoped_body_invocations
                .push((child_registry.clone(), call.clone()));
            if child_manifest.execution_backend() == AppletBackend::ProgramModule {
                if !imported.contains_key(&call.operation) || child_manifest.name != call.operation
                {
                    bail!(
                        "program module {:?} invokes ambient program module {:?}; only declared package dependency alias.export imports are allowed",
                        manifest.name,
                        call.operation
                    );
                }
                let imported_loaded = imported
                    .get(&call.operation)
                    .cloned()
                    .ok_or_else(|| anyhow!("declared program module import was not preloaded"))?;
                let imported_key = ModuleKey::new(&child_registry, child_manifest)?;
                self.preload_loaded(
                    &child_registry,
                    child_manifest,
                    imported_key,
                    imported_loaded,
                    depth + 1,
                    ancestry,
                )?;
            }
        }
        if loaded.package.is_some() {
            ancestry.pop();
        }
        Ok(())
    }

    /// Return the preloaded source for a manifest in its exact catalog scope.
    pub fn get_for_manifest(
        &self,
        registry: &crate::manifest::Registry,
        manifest: &crate::manifest::Manifest,
    ) -> Option<&Arc<LoadedProgramSource>> {
        ModuleKey::new(registry, manifest)
            .ok()
            .and_then(|key| self.modules.get(&key))
    }

    /// Registry to use for this module's child calls. Package aliases are
    /// visible only in this immutable, per-module scope.
    pub fn registry_for(
        &self,
        registry: &crate::manifest::Registry,
        manifest: &crate::manifest::Manifest,
    ) -> Option<&crate::manifest::Registry> {
        ModuleKey::new(registry, manifest)
            .ok()
            .and_then(|key| self.child_registries.get(&key))
    }

    /// Deterministic module source identity to include in checkpoint identity.
    pub fn fingerprints(&self) -> &BTreeMap<String, String> {
        &self.fingerprints
    }

    /// Add runtime identities for ordinary applets called by module bodies.
    /// The callback resolves paths and effective environments using the same
    /// runtime rules as execution. Unpinned or dynamically discovered
    /// backends are remembered so checkpointed callers can reject before
    /// replaying completed effects.
    pub(crate) fn fingerprint_body_calls<F>(&mut self, cwd: &Path, mut fingerprint: F) -> Result<()>
    where
        F: FnMut(&crate::manifest::Registry, &Invocation, &Path) -> Result<Option<String>>,
    {
        // The runtime callback receives the caller's initial cwd. A module
        // body can change its scoped cwd before a child invocation, and a
        // relative executable may then resolve to different bytes. Until the
        // loader tracks cwd per call, do not claim a checkpoint identity for
        // ordinary child calls in such a module.
        let mut body_changes_cwd = self.modules.values().any(|loaded| {
            let has_folder_step = |steps: &[Step]| {
                steps
                    .iter()
                    .any(|step| matches!(&step.kind, StepKind::UseFolder { .. }))
            };
            has_folder_step(loaded.body_steps())
                || loaded
                    .program
                    .definitions
                    .values()
                    .any(|definition| has_folder_step(&definition.steps))
        });
        for (registry, invocation) in &self.scoped_body_invocations {
            if registry.resolve_call(invocation)?.builtin == Some(crate::manifest::Builtin::Cd) {
                body_changes_cwd = true;
                break;
            }
        }

        for (index, (registry, invocation)) in self.scoped_body_invocations.iter().enumerate() {
            let manifest = registry.resolve_call(invocation)?;
            if manifest.execution_backend() == AppletBackend::ProgramModule {
                // Imported module sources and their transitive package graphs
                // are already represented by `checkpoint_fingerprint`.
                continue;
            }
            if body_changes_cwd {
                self.unpinned_body_calls.push(manifest.name.clone());
                continue;
            }
            match fingerprint(registry, invocation, cwd)? {
                Some(identity) => {
                    let key = format!(
                        "body-call-v1:{index}:{}:{}",
                        registry.scope_identity().unwrap_or("catalog"),
                        manifest.name
                    );
                    self.fingerprints.insert(key, identity);
                }
                None => self.unpinned_body_calls.push(manifest.name.clone()),
            }
        }
        self.unpinned_body_calls.sort();
        self.unpinned_body_calls.dedup();
        Ok(())
    }

    /// Ensure checkpoint identities cover every ordinary applet called by a
    /// module body. Fresh non-checkpointed runs may still use dynamic backends.
    pub fn validate_checkpoint_identity(&self) -> Result<()> {
        if !self.unpinned_body_calls.is_empty() {
            bail!(
                "checkpointed program module calls have unpinned body applets: {}",
                self.unpinned_body_calls.join(", ")
            );
        }
        Ok(())
    }

    /// Whether any preloaded module source or reusable definition contains a
    /// finite-scope background job operation. Persistent callers use this to
    /// reject handles whose lifetime cannot be owned by the service or UI.
    pub(crate) fn has_background_job_operations(&self) -> bool {
        fn contains_job(steps: &[Step]) -> bool {
            steps.iter().any(|step| {
                matches!(
                    step.kind,
                    StepKind::SpawnJob { .. }
                        | StepKind::InspectJob { .. }
                        | StepKind::AwaitJob { .. }
                        | StepKind::CancelJob { .. }
                )
            })
        }

        self.modules.values().any(|loaded| {
            contains_job(&loaded.program.steps)
                || loaded
                    .program
                    .definitions
                    .values()
                    .any(|definition| contains_job(&definition.steps))
        })
    }

    /// Calls inside preloaded module bodies, for runtime capability preflight.
    pub fn body_invocations(&self) -> &[(String, Invocation)] {
        &self.body_invocations
    }

    /// Module-body calls paired with the exact scoped catalog that resolved
    /// them, for capability and backend preflight before caller effects.
    pub fn scoped_body_invocations(&self) -> &[(crate::manifest::Registry, Invocation)] {
        &self.scoped_body_invocations
    }
}

fn build_dependency_scope(
    parent_registry: &crate::manifest::Registry,
    package: &LoadedProgramModulePackage,
) -> Result<(
    crate::manifest::Registry,
    BTreeMap<String, Arc<LoadedProgramSource>>,
)> {
    let export_count = package
        .dependencies
        .values()
        .try_fold(0usize, |count, dependency| {
            count.checked_add(dependency.manifest.exports.len())
        })
        .ok_or_else(|| anyhow!("program module dependency export count overflow"))?;
    if export_count > MAX_PROGRAM_MODULES_PER_RUN {
        bail!(
            "program module scope exports more than {MAX_PROGRAM_MODULES_PER_RUN} dependency applets"
        );
    }
    let mut sources = Vec::new();
    let mut loaded_by_alias = BTreeMap::new();
    for (alias, dependency) in &package.dependencies {
        for export_name in dependency.manifest.exports.keys() {
            let exported = dependency.export(export_name)?;
            let source_entry =
                if supports_program_module_service_interface(exported.export.interface_version) {
                    PROGRAM_MODULE_SERVICE_ROOT_ENTRY.to_owned()
                } else {
                    exported.export.entry.clone()
                };
            let relative_source = dependency_source_from_parent(
                &package.manifest,
                alias,
                &dependency.manifest.source,
            )?;
            let reference = ProgramModule {
                source: relative_source,
                entry: source_entry,
                interface_version: exported.export.interface_version,
                source_sha256: Some(exported.source_sha256.clone()),
                allow_unpinned: false,
                package_manifest: None,
                package_lock: None,
                package_manifest_sha256: None,
                package_lock_sha256: None,
            };
            reference.validate()?;
            let identity = format!("{alias}.{export_name}");
            let input_schemas = dependency.input_schemas(export_name)?;
            let manifest_json =
                generated_export_manifest(&identity, &reference, &exported.export, &input_schemas)?;
            if loaded_by_alias.contains_key(&identity) {
                bail!("duplicate module import alias {identity:?}");
            }
            let fingerprint = checkpoint_fingerprint(
                &reference,
                &exported.source_path,
                &exported.source_sha256,
                &exported.transitive_fingerprints,
            )?;
            let loaded = LoadedProgramSource {
                reference,
                source_path: exported.source_path,
                source_sha256: exported.source_sha256,
                program: Arc::clone(&exported.program),
                entry: exported.entry,
                export: Some(exported.export),
                transitive_fingerprints: exported.transitive_fingerprints,
                expanded_bytes: 0,
                package: Some(Arc::clone(dependency)),
                checkpoint_fingerprint: fingerprint,
            };
            sources.push(manifest_json);
            loaded_by_alias.insert(identity, Arc::new(loaded));
        }
    }
    let origin = &package.manifest_path;
    let scoped = parent_registry.with_scoped_manifest_sources(&sources, origin)?;
    for identity in loaded_by_alias.keys() {
        let generated = scoped.resolve(identity)?;
        if generated.name != *identity {
            bail!("module import {identity:?} did not resolve to its canonical alias.export name");
        }
    }
    Ok((scoped, loaded_by_alias))
}

fn dependency_source_from_parent(
    parent: &ProgramModulePackageManifest,
    alias: &str,
    source: &Path,
) -> Result<PathBuf> {
    let dependency = parent
        .dependencies
        .get(alias)
        .ok_or_else(|| anyhow!("missing package dependency {alias:?}"))?;
    let dependency_parent = dependency
        .manifest
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let path = dependency_parent.join(source);
    if path.is_absolute() {
        bail!("dependency source path unexpectedly became absolute");
    }
    Ok(path)
}

fn generated_export_manifest(
    name: &str,
    reference: &ProgramModule,
    export: &ProgramModuleExport,
    input_schemas: &BTreeMap<String, ValueSchema>,
) -> Result<String> {
    let parameters = export
        .inputs
        .iter()
        .map(|input| {
            let (kind, items) = match input.kind {
                ProgramModuleInputType::Text => ("string", None),
                ProgramModuleInputType::Integer => ("integer", None),
                ProgramModuleInputType::Boolean => ("boolean", None),
                ProgramModuleInputType::TextList => ("list", Some("scalar")),
                ProgramModuleInputType::Json => ("json", None),
            };
            let mut schema = serde_json::Map::new();
            schema.insert("type".into(), kind.into());
            schema.insert("required".into(), input.required.into());
            if let Some(items) = items {
                schema.insert("items".into(), items.into());
            }
            if input.kind == ProgramModuleInputType::Json {
                if let Some(parsed) = input_schemas.get(&input.name) {
                    if let Some(parameter_schema) = value_schema_to_parameter_schema_json(parsed) {
                        schema.insert("schema".into(), parameter_schema);
                    }
                }
            }
            (input.name.clone(), serde_json::Value::Object(schema))
        })
        .collect::<serde_json::Map<_, _>>();
    let mut contract = serde_json::json!({
        "version": 1,
        "backend": "program_module",
        "program": reference,
        "lifecycle": if matches!(
            export.lifecycle,
            ModuleLifecycle::Schedule | ModuleLifecycle::Listener
        ) {
            serde_json::json!({ "kind": "program_service" })
        } else {
            serde_json::json!({ "kind": "oneshot" })
        },
        "output": export.output,
        "outcomes": export.outcomes,
        "result_envelope": export.result_envelope,
        "capabilities": export.capabilities,
        "effects": export.effects
    });
    if let Some(ports) = &export.ports {
        contract
            .as_object_mut()
            .expect("contract is an object")
            .insert("ports".into(), serde_json::to_value(ports)?);
    }
    Ok(serde_json::to_string(&serde_json::json!({
        "name": name,
        "phrases": [],
        "binary": "@program-module",
        "accepts_stdin": false,
        "parameters": parameters,
        "arguments": [],
        "contract": contract
    }))?)
}

/// Every applet invocation the program can make: its steps, its definitions and a listen
/// trigger's source call. `check` uses it to report deprecated applets (#498).
pub fn program_invocations(program: &Program) -> Vec<&Invocation> {
    let mut calls = Vec::new();
    collect_step_invocations(&program.steps, &mut calls);
    for definition in program.definitions.values() {
        collect_step_invocations(&definition.steps, &mut calls);
    }
    if let Some(Trigger::Listen {
        source: crate::ast::ListenSource::Applet(call),
        ..
    }) = &program.trigger
    {
        calls.push(call);
    }
    calls
}

fn manifest_is_program_service(manifest: &crate::manifest::Manifest) -> bool {
    manifest.execution_backend() == AppletBackend::ProgramModule
        && manifest
            .execution_contract()
            .is_some_and(|contract| contract.lifecycle.is_program_service())
}

fn program_invocations_for_source(
    program: &Program,
    selected: &LoadedProgramEntry,
) -> Vec<Invocation> {
    let mut calls = Vec::new();
    match selected {
        LoadedProgramEntry::Finite(definition) => {
            collect_step_invocations_owned(&definition.steps, &mut calls)
        }
        LoadedProgramEntry::ProgramService => {
            collect_step_invocations_owned(&program.steps, &mut calls)
        }
    }
    // Include any local helper that the parser retained as a definition. The
    // selected body is expanded for ordinary calls, while scanning retained
    // helpers closes over definitions reachable only through a helper call.
    for definition in program.definitions.values() {
        collect_step_invocations_owned(&definition.steps, &mut calls);
    }
    if matches!(selected, LoadedProgramEntry::ProgramService) {
        if let Some(Trigger::Listen {
            source: crate::ast::ListenSource::Applet(call),
            ..
        }) = &program.trigger
        {
            // The listener producer belongs to the same package-scoped
            // preflight, sensitivity, and invocation inventory as its handler.
            calls.push(call.clone());
        }
    }
    calls
}

fn collect_step_invocations<'a>(steps: &'a [Step], calls: &mut Vec<&'a Invocation>) {
    for step in steps {
        match &step.kind {
            StepKind::Invoke { call, .. } => calls.push(call),
            StepKind::TaskGroup { tasks, .. } => calls.extend(tasks),
            StepKind::IfCommand { call, .. }
            | StepKind::Loop {
                kind: crate::ast::LoopKind::WhileCommand { call, .. },
                ..
            } => calls.push(call),
            _ => {}
        }
    }
}

fn collect_step_invocations_owned(steps: &[Step], calls: &mut Vec<Invocation>) {
    for step in steps {
        match &step.kind {
            StepKind::Invoke { call, .. } => calls.push(call.clone()),
            StepKind::TaskGroup { tasks, .. } => calls.extend(tasks.iter().cloned()),
            StepKind::IfCommand { call, .. }
            | StepKind::Loop {
                kind: crate::ast::LoopKind::WhileCommand { call, .. },
                ..
            } => calls.push(call.clone()),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleFingerprint {
    pub name: String,
    pub version: String,
    pub interface_version: u32,
    pub manifest_sha256: String,
    pub source_sha256: String,
}

#[derive(Debug, Clone)]
pub struct LoadedProgramModulePackage {
    pub manifest_path: PathBuf,
    pub manifest_sha256: String,
    pub source_path: PathBuf,
    pub source_sha256: String,
    pub manifest: ProgramModulePackageManifest,
    pub program: Arc<Program>,
    pub dependencies: BTreeMap<String, Arc<LoadedProgramModulePackage>>,
    /// Total manifest and source bytes in this resolved package graph.
    pub expanded_bytes: usize,
    fingerprints: Vec<ModuleFingerprint>,
    /// Validated JSON input schemas keyed by `export.inputs[].schema_path`.
    input_schemas: BTreeMap<String, ValueSchema>,
}

impl LoadedProgramModulePackage {
    /// Return validated input schemas keyed by input name for the given export.
    pub fn input_schemas(&self, export_name: &str) -> Result<BTreeMap<String, ValueSchema>> {
        let export = self.manifest.exports.get(export_name).ok_or_else(|| {
            anyhow!(
                "program module {:?} does not export {export_name:?}",
                self.manifest.name
            )
        })?;
        let mut schemas = BTreeMap::new();
        for input in &export.inputs {
            if let Some(schema_path) = &input.schema_path {
                let schema = self.input_schemas.get(schema_path).ok_or_else(|| {
                    anyhow!(
                        "program module export {export_name:?} input {:?} schema {schema_path:?} was not loaded",
                        input.name
                    )
                })?;
                schemas.insert(input.name.clone(), schema.clone());
            }
        }
        Ok(schemas)
    }

    pub fn export(&self, name: &str) -> Result<LoadedProgramModule> {
        let export = self.manifest.exports.get(name).ok_or_else(|| {
            anyhow!(
                "program module {:?} does not export {name:?}",
                self.manifest.name
            )
        })?;
        if export.interface_version != self.manifest.interface_version {
            bail!(
                "export {name:?} declares interface version {}, but package {:?} declares {}",
                export.interface_version,
                self.manifest.name,
                self.manifest.interface_version
            );
        }
        if !supports_program_module_interface(export.interface_version) {
            bail!(
                "unsupported program module interface version {}; supported versions are {} and {}",
                export.interface_version,
                PROGRAM_MODULE_INTERFACE_VERSION,
                PROGRAM_MODULE_SERVICE_INTERFACE_VERSION
            );
        }
        validate_output_schema(&export.output)?;
        let entry = match (export.interface_version, export.lifecycle) {
            (PROGRAM_MODULE_INTERFACE_VERSION, ModuleLifecycle::OneShot) => {
                let definition = self
                    .program
                    .definitions
                    .get(&export.entry)
                    .cloned()
                    .ok_or_else(|| {
                        anyhow!(
                            "program module {:?} has no entry {:?}",
                            self.manifest.name,
                            export.entry
                        )
                    })?;
                validate_export_inputs(name, &export.inputs, &definition.inputs)?;
                LoadedProgramEntry::Finite(definition)
            }
            (
                PROGRAM_MODULE_SERVICE_INTERFACE_VERSION,
                lifecycle @ (ModuleLifecycle::Schedule | ModuleLifecycle::Listener),
            ) => {
                validate_service_source(&self.program, name, Some(lifecycle))?;
                if export.entry != PROGRAM_MODULE_SERVICE_ROOT_ENTRY {
                    bail!(
                        "program module service export {name:?} must select reserved root entry {:?}",
                        PROGRAM_MODULE_SERVICE_ROOT_ENTRY
                    );
                }
                validate_export_inputs(name, &export.inputs, &self.program.inputs)?;
                validate_service_ports(
                    name,
                    &self.program.inputs,
                    &export.output,
                    export.result_envelope,
                    export.ports.as_ref(),
                )?;
                LoadedProgramEntry::ProgramService
            }
            (PROGRAM_MODULE_INTERFACE_VERSION, lifecycle) => {
                bail!(
                    "program module export {name:?} uses unsupported {:?} lifecycle for finite interface version 1",
                    lifecycle
                )
            }
            (PROGRAM_MODULE_SERVICE_INTERFACE_VERSION, lifecycle) => {
                bail!(
                    "program module export {name:?} uses unsupported {:?} lifecycle for service interface version 2",
                    lifecycle
                )
            }
            (version, _) => bail!("unsupported program module interface version {version}"),
        };
        Ok(LoadedProgramModule {
            reference: ProgramModule {
                source: self.manifest.source.clone(),
                // `ProgramModule.entry` names the package's public export;
                // `export.entry` names its private definition in source.
                entry: name.to_owned(),
                interface_version: export.interface_version,
                source_sha256: Some(self.source_sha256.clone()),
                allow_unpinned: false,
                package_manifest: None,
                package_lock: None,
                package_manifest_sha256: None,
                package_lock_sha256: None,
            },
            package_name: self.manifest.name.clone(),
            package_version: self.manifest.version.clone(),
            manifest_path: self.manifest_path.clone(),
            source_path: self.source_path.clone(),
            source_sha256: self.source_sha256.clone(),
            manifest_sha256: self.manifest_sha256.clone(),
            program: Arc::clone(&self.program),
            entry,
            export: export.clone(),
            expanded_bytes: self.expanded_bytes,
            transitive_fingerprints: self.fingerprints.clone(),
        })
    }

    pub fn lock_snapshot(&self, root: &Path) -> Result<ProgramModuleLock> {
        let root = canonical_directory(root, "module root")?;
        self.manifest_path
            .strip_prefix(&root)
            .context("root package manifest is outside module root")?;
        let mut packages = BTreeMap::new();
        self.collect_lock_entries(&root, &mut packages)?;
        Ok(ProgramModuleLock {
            lock_version: PROGRAM_MODULE_LOCK_FORMAT,
            root: self.manifest.name.clone(),
            packages,
        })
    }

    fn collect_lock_entries(
        &self,
        root: &Path,
        output: &mut BTreeMap<String, LockedProgramModule>,
    ) -> Result<()> {
        let manifest = self
            .manifest_path
            .strip_prefix(root)
            .with_context(|| format!("package {} is outside module root", self.manifest.name))?
            .to_path_buf();
        // The portable lock joins components with "/" and reads "\" back as a
        // separator, so a Unix filename containing a backslash cannot round-trip.
        if manifest.components().any(|component| {
            matches!(component, Component::Normal(value) if value.to_string_lossy().contains('\\'))
        }) {
            bail!(
                "package {} manifest path {} has a backslash in a filename; the portable module lock cannot represent it, so rename that file or directory",
                self.manifest.name,
                manifest.display()
            );
        }
        let entry = LockedProgramModule {
            manifest,
            version: self.manifest.version.clone(),
            interface_version: self.manifest.interface_version,
            manifest_sha256: self.manifest_sha256.clone(),
            source_sha256: self.source_sha256.clone(),
        };
        if let Some(previous) = output.insert(self.manifest.name.clone(), entry.clone()) {
            if previous != entry {
                bail!(
                    "two different module packages use the name {:?}",
                    self.manifest.name
                );
            }
        }
        for dependency in self.dependencies.values() {
            dependency.collect_lock_entries(root, output)?;
        }
        Ok(())
    }
}

/// Load the full local package graph. The optional lock file is checked if
/// supplied; manifest SHA-256 pins remain mandatory for every dependency.
pub fn load_program_module_package(
    manifest_path: &Path,
    allowed_root: &Path,
    lock_path: Option<&Path>,
) -> Result<LoadedProgramModulePackage> {
    load_program_module_package_with_pins(manifest_path, allowed_root, lock_path, None, None)
}

fn load_program_module_package_with_pins(
    manifest_path: &Path,
    allowed_root: &Path,
    lock_path: Option<&Path>,
    expected_manifest_sha256: Option<&str>,
    expected_lock_sha256: Option<&str>,
) -> Result<LoadedProgramModulePackage> {
    reject_overly_broad_module_root(allowed_root)?;
    let root = canonical_directory(allowed_root, "module root")?;
    let mut state = LoadState {
        root: root.clone(),
        active: Vec::new(),
        loaded_packages: BTreeMap::new(),
        loaded_names: BTreeMap::new(),
        packages: 0,
        total_bytes: 0,
    };
    let mut loaded = load_package_inner(manifest_path, &mut state, 0, expected_manifest_sha256)?;
    if let Some(lock_path) = lock_path {
        verify_lock(lock_path, &root, &loaded, expected_lock_sha256)?;
    }
    loaded.expanded_bytes = state.total_bytes;
    Ok(loaded)
}

/// Load the source selected by an applet manifest's `program` descriptor.
/// The source path is based at the declaring manifest's directory, never the
/// caller's working directory.
pub fn load_program_module(
    reference: &ProgramModule,
    applet_manifest_path: &Path,
    allowed_root: &Path,
) -> Result<LoadedProgramSource> {
    reference.validate()?;
    reject_overly_broad_module_root(allowed_root)?;
    let root = canonical_directory(allowed_root, "module root")?;
    let applet_manifest_path = resolve_inside_root(applet_manifest_path, &root, "applet manifest")?;
    let source_path = resolve_relative_file(
        &applet_manifest_path,
        &reference.source,
        &root,
        "program module source",
    )?;
    let (program, entry, source_sha256, transitive_fingerprints, export, expanded_bytes, package) =
        match (&reference.package_manifest, &reference.package_lock) {
            (None, None) => {
                let source_bytes = read_limited(
                    &source_path,
                    MAX_PROGRAM_MODULE_GRAPH_BYTES,
                    "program module source",
                )?;
                let source_sha256 = sha256_hex(&source_bytes);
                match &reference.source_sha256 {
                    Some(pinned) => {
                        if !pinned.eq_ignore_ascii_case(&source_sha256) {
                            bail!(
                                "program module source {} hash mismatch: pinned source_sha256 {pinned} does not match actual {source_sha256}",
                                source_path.display()
                            );
                        }
                    }
                    None if !reference.allow_unpinned => {
                        bail!(
                            "program module source {} is unpinned: set source_sha256 to {source_sha256} in the applet manifest, use package mode with a lock, or explicitly set allow_unpinned",
                            source_path.display()
                        );
                    }
                    None => {}
                }
                let source = std::str::from_utf8(&source_bytes).with_context(|| {
                    format!(
                        "program module source {} is not UTF-8",
                        source_path.display()
                    )
                })?;
                let (program, entry) = match reference.interface_version {
                    PROGRAM_MODULE_INTERFACE_VERSION => {
                        let program = parse_module_source(source, &source_path)?;
                        let definition = program
                            .definitions
                            .get(&reference.entry)
                            .cloned()
                            .ok_or_else(|| {
                                anyhow!(
                                    "program module source does not export entry {:?}",
                                    reference.entry
                                )
                            })?;
                        (program, LoadedProgramEntry::Finite(definition))
                    }
                    PROGRAM_MODULE_SERVICE_INTERFACE_VERSION => {
                        if reference.entry != PROGRAM_MODULE_SERVICE_ROOT_ENTRY {
                            bail!(
                            "program module service source must select reserved root entry {:?}",
                            PROGRAM_MODULE_SERVICE_ROOT_ENTRY
                        );
                        }
                        let program = crate::parser::parse(source).with_context(|| {
                            format!("parsing program module source {}", source_path.display())
                        })?;
                        validate_service_source(&program, "direct source", None)?;
                        (program, LoadedProgramEntry::ProgramService)
                    }
                    version => bail!("unsupported program module interface version {version}"),
                };
                let expanded_bytes = source_bytes.len();
                (
                    Arc::new(program),
                    entry,
                    source_sha256,
                    Vec::new(),
                    None,
                    expanded_bytes,
                    None,
                )
            }
            (Some(package_manifest), Some(package_lock)) => {
                let package_manifest_path = resolve_relative_file(
                    &applet_manifest_path,
                    package_manifest,
                    &root,
                    "program module package manifest",
                )?;
                let package_lock_path = resolve_relative_file(
                    &applet_manifest_path,
                    package_lock,
                    &root,
                    "program module package lock",
                )?;
                let package = load_program_module_package_with_pins(
                    &package_manifest_path,
                    &root,
                    Some(&package_lock_path),
                    reference.package_manifest_sha256.as_deref(),
                    reference.package_lock_sha256.as_deref(),
                )?;
                let export = package.export(&reference.entry)?;
                if export.source_path != source_path {
                    bail!(
                        "program module source {} does not match package export source {}",
                        source_path.display(),
                        export.source_path.display()
                    );
                }
                if let Some(pinned) = &reference.source_sha256 {
                    if !pinned.eq_ignore_ascii_case(&export.source_sha256) {
                        bail!(
                            "program module source {} hash mismatch: pinned source_sha256 {pinned} does not match locked package source {}",
                            source_path.display(),
                            export.source_sha256
                        );
                    }
                }
                if export.reference.interface_version != reference.interface_version {
                    bail!(
                    "program module descriptor interface version {} does not match package export version {}",
                    reference.interface_version,
                    export.reference.interface_version
                );
                }
                (
                    export.program,
                    export.entry,
                    export.source_sha256,
                    export.transitive_fingerprints,
                    Some(export.export),
                    export.expanded_bytes,
                    Some(Arc::new(package)),
                )
            }
            _ => unreachable!("ProgramModule::validate checks paired package paths"),
        };
    let checkpoint_fingerprint = checkpoint_fingerprint(
        reference,
        &source_path,
        &source_sha256,
        &transitive_fingerprints,
    )?;
    Ok(LoadedProgramSource {
        reference: reference.clone(),
        source_path,
        source_sha256,
        program,
        entry,
        export,
        transitive_fingerprints,
        expanded_bytes,
        package,
        checkpoint_fingerprint,
    })
}

/// Generate the strict JSON package manifest for one finite `.program` entry,
/// so an author does not hand-write the export or its digests. The entry's
/// `accept` declarations become the export inputs, and `source_sha256` is the
/// SHA-256 of the source bytes. The export is named after its entry, uses the
/// one-shot finite interface, and declares a `json` output because programs
/// cannot yet declare an output schema (#365). Capabilities and effects are
/// left empty (#216). `source` is written relative to `manifest_dir`, the
/// directory the returned JSON is saved into.
pub fn generate_program_module_manifest(
    source_path: &Path,
    manifest_dir: &Path,
    name: &str,
    version: &str,
    entry: &str,
) -> Result<String> {
    let source_bytes = read_limited(
        source_path,
        MAX_PROGRAM_MODULE_GRAPH_BYTES,
        "program module source",
    )?;
    let source_sha256 = sha256_hex(&source_bytes);
    let source = std::str::from_utf8(&source_bytes).with_context(|| {
        format!(
            "program module source {} is not UTF-8",
            source_path.display()
        )
    })?;
    let program = parse_module_source(source, source_path)?;
    let definition = program.definitions.get(entry).ok_or_else(|| {
        anyhow!(
            "program module source {} does not define entry {entry:?}",
            source_path.display()
        )
    })?;
    let inputs = derive_export_inputs(&definition.inputs)?;
    let source_dir = source_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for input in &inputs {
        if let Some(schema_path) = &input.schema_path {
            validate_input_schema_path(entry, &input.name, schema_path)?;
            ensure_no_symlink_components(source_dir, Path::new(schema_path), "input schema")?;
            let schema_file = source_dir.join(schema_path);
            let schema_bytes =
                read_limited(&schema_file, MAX_MODULE_MANIFEST_BYTES, "input schema")?;
            validate_input_schema_bytes(&schema_bytes, &schema_file)?;
        }
    }
    let output = derive_output_schema(None)?;
    let source_name = relative_source_path(manifest_dir, source_path)?;
    let manifest = ProgramModulePackageManifest {
        format_version: PROGRAM_MODULE_PACKAGE_FORMAT,
        name: name.to_owned(),
        version: version.to_owned(),
        interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
        source: PathBuf::from(source_name),
        source_sha256,
        exports: BTreeMap::from([(
            entry.to_owned(),
            ProgramModuleExport {
                entry: entry.to_owned(),
                interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
                inputs,
                output,
                outcomes: Vec::new(),
                result_envelope: false,
                lifecycle: ModuleLifecycle::OneShot,
                capabilities: Vec::new(),
                effects: Vec::new(),
                ports: None,
            },
        )]),
        dependencies: BTreeMap::new(),
    };
    validate_package_manifest(&manifest)?;
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    Ok(text)
}

/// Options controlling [`init_module_package`].
#[derive(Debug, Clone)]
pub struct ModuleInitOptions {
    pub version: String,
    pub entry: Option<String>,
    pub export_name: Option<String>,
    pub applet_name: Option<String>,
}

impl Default for ModuleInitOptions {
    fn default() -> Self {
        Self {
            version: "0.1.0".into(),
            entry: None,
            export_name: None,
            applet_name: None,
        }
    }
}

/// Options controlling [`export_program_module`].
#[derive(Debug, Clone)]
pub struct ModuleExportOptions {
    pub root_dir: Option<PathBuf>,
    pub package_name: Option<String>,
    pub version: String,
    pub entry: Option<String>,
    pub export_name: Option<String>,
    pub applet_name: Option<String>,
    pub output_override: Option<OutputSchema>,
    pub manifest_path: Option<PathBuf>,
    pub lock_path: Option<PathBuf>,
    pub applet_manifest_path: Option<PathBuf>,
}

impl Default for ModuleExportOptions {
    fn default() -> Self {
        Self {
            root_dir: None,
            package_name: None,
            version: "0.1.0".into(),
            entry: None,
            export_name: None,
            applet_name: None,
            output_override: None,
            manifest_path: None,
            lock_path: None,
            applet_manifest_path: None,
        }
    }
}

/// Deterministic paths and digests written by [`init_module_package`] or
/// [`export_program_module`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModulePackageArtifacts {
    pub package_name: String,
    pub version: String,
    pub export_name: String,
    pub entry: String,
    pub applet_name: String,
    pub source_path: PathBuf,
    pub manifest_path: PathBuf,
    pub lock_path: PathBuf,
    pub applet_manifest_path: PathBuf,
    pub source_sha256: String,
    pub manifest_sha256: String,
    pub lock_sha256: String,
    pub capabilities: Vec<String>,
    pub effects: Vec<String>,
}

/// A single digest or metadata update recorded by [`relock_module_package`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleRelockChange {
    pub package: String,
    pub field: String,
    pub previous: Option<String>,
    pub current: String,
}

/// Summary of a [`relock_module_package`] operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleRelockReport {
    pub root: String,
    pub manifest_path: PathBuf,
    pub lock_path: PathBuf,
    pub packages: usize,
    pub manifest_updated: bool,
    pub lock_updated: bool,
    pub changes: Vec<ModuleRelockChange>,
}

/// A structured `module.interface.drift` finding reported by
/// [`check_module_interface_drift`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleInterfaceDrift {
    pub code: String,
    pub message: String,
    pub path: PathBuf,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<String>,
    pub field: String,
}

/// Scaffold a local program-module package in `dir`, generating
/// `package/program.modules.json`, `package/program.modules.lock.json`, and an
/// applet manifest JSON.
///
/// If `dir` already contains a valid finite module `.program` file, that file
/// is reused instead of being overwritten (so deleting the three JSON files and
/// re-running `init` regenerates them from source). Otherwise a minimal 3-line
/// `.program` defining the package's entry is created first.
pub fn init_module_package(
    dir: &Path,
    name: &str,
    options: &ModuleInitOptions,
) -> Result<ModulePackageArtifacts> {
    if !valid_package_name(name) {
        bail!("invalid program module package name {name:?}");
    }
    parse_semver(&options.version)?;
    fs::create_dir_all(dir)
        .with_context(|| format!("creating module package directory {}", dir.display()))?;
    let root_dir = canonical_directory(dir, "module package directory")?;

    let mut candidates = Vec::new();
    let mut entries = fs::read_dir(&root_dir)
        .with_context(|| format!("reading module package directory {}", root_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("listing module package directory {}", root_dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("program") {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = read_limited(&path, MAX_PROGRAM_MODULE_GRAPH_BYTES, "program source")
        else {
            continue;
        };
        let Ok(source) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if let Ok(program) = parse_module_source(source, &path) {
            if !program.definitions.is_empty() {
                candidates.push((path, program));
            }
        }
    }

    let (source_path, selected_entry) = match (&options.entry, candidates.len()) {
        (Some(requested), _) if !candidates.is_empty() => {
            if let Some((path, _)) = candidates
                .iter()
                .find(|(_, program)| program.definitions.contains_key(requested))
            {
                (path.clone(), requested.clone())
            } else {
                bail!(
                    "no finite `.program` module in {} defines entry {requested:?}",
                    root_dir.display()
                );
            }
        }
        (None, 1) => {
            let (path, program) = candidates.remove(0);
            let entry = if program.definitions.len() == 1 {
                program
                    .definitions
                    .keys()
                    .next()
                    .cloned()
                    .ok_or_else(|| anyhow!("module source has no definitions"))?
            } else {
                let names = program
                    .definitions
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "program module source {} defines multiple entries ({names}); specify --entry NAME",
                    path.display()
                );
            };
            (path, entry)
        }
        (None, count) if count > 1 => {
            let files = candidates
                .iter()
                .filter_map(|(path, _)| path.file_name().and_then(|n| n.to_str()))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "multiple finite `.program` files found in {} ({files}); specify --entry NAME",
                root_dir.display()
            );
        }
        _ => {
            let slug = sanitize_module_identifier(name);
            let entry = options.entry.clone().unwrap_or_else(|| slug.clone());
            if !valid_identifier(&entry) {
                bail!("module entry name {entry:?} must be an identifier");
            }
            let scaffold_path = root_dir.join(format!("{slug}.program"));
            if !scaffold_path.exists() {
                let scaffold = format!(
                    "define a program named {entry}\n  accept payload as json\n  then encode payload as json\n"
                );
                write_module_file_atomically(&scaffold_path, scaffold.as_bytes())?;
            }
            (scaffold_path, entry)
        }
    };

    let export_options = ModuleExportOptions {
        root_dir: Some(root_dir),
        package_name: Some(name.to_owned()),
        version: options.version.clone(),
        entry: Some(selected_entry),
        export_name: options.export_name.clone(),
        applet_name: options.applet_name.clone(),
        output_override: None,
        manifest_path: None,
        lock_path: None,
        applet_manifest_path: None,
    };
    let empty_registry = crate::manifest::Registry::from_sources(&[] as &[&str])?;
    export_program_module(&source_path, &export_options, &empty_registry)
}

/// Export a finite reusable definition from `program_path`, deriving its
/// inputs from `accept` declarations, its output schema from `produce` (or
/// `json` when absent), its capabilities and effects from applets called in
/// `registry`, and all SHA-256 digests. Writes `program.modules.json`,
/// `program.modules.lock.json`, and the pinned applet manifest JSON
/// deterministically and atomically.
pub fn export_program_module(
    program_path: &Path,
    options: &ModuleExportOptions,
    registry: &crate::manifest::Registry,
) -> Result<ModulePackageArtifacts> {
    parse_semver(&options.version)?;
    let source_path = fs::canonicalize(program_path)
        .with_context(|| format!("resolving program module source {}", program_path.display()))?;
    if fs::symlink_metadata(program_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        bail!(
            "program module source {} is a symbolic link; pass the real path",
            program_path.display()
        );
    }

    let root_dir = match &options.root_dir {
        Some(dir) => {
            fs::create_dir_all(dir)
                .with_context(|| format!("creating module root directory {}", dir.display()))?;
            canonical_directory(dir, "module root")?
        }
        None => {
            let parent = source_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            canonical_directory(parent, "module root")?
        }
    };
    reject_overly_broad_module_root(&root_dir)?;
    if !source_path.starts_with(&root_dir) {
        bail!(
            "program module source {} is outside module root {}",
            source_path.display(),
            root_dir.display()
        );
    }

    let source_bytes = read_limited(
        &source_path,
        MAX_PROGRAM_MODULE_GRAPH_BYTES,
        "program module source",
    )?;
    let source_sha256 = sha256_hex(&source_bytes);
    let source = std::str::from_utf8(&source_bytes).with_context(|| {
        format!(
            "program module source {} is not UTF-8",
            source_path.display()
        )
    })?;
    let program = parse_module_source(source, &source_path)?;

    let entry = match &options.entry {
        Some(name) => {
            if !program.definitions.contains_key(name) {
                bail!(
                    "program module source {} does not define entry {name:?}",
                    source_path.display()
                );
            }
            name.clone()
        }
        None if program.definitions.len() == 1 => program
            .definitions
            .keys()
            .next()
            .cloned()
            .ok_or_else(|| anyhow!("program module source has no definitions"))?,
        None if program.definitions.is_empty() => {
            bail!(
                "program module source {} has no reusable program definitions to export",
                source_path.display()
            );
        }
        None => {
            let names = program
                .definitions
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "program module source {} defines multiple entries ({names}); specify --entry NAME",
                source_path.display()
            );
        }
    };
    let definition = program
        .definitions
        .get(&entry)
        .ok_or_else(|| anyhow!("program module source does not define entry {entry:?}"))?;

    let manifest_path = options.manifest_path.clone().unwrap_or_else(|| {
        root_dir
            .join(MODULE_PACKAGE_DIR)
            .join(MODULE_PACKAGE_MANIFEST_FILE)
    });
    let lock_path = options.lock_path.clone().unwrap_or_else(|| {
        manifest_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(&root_dir)
            .join(MODULE_PACKAGE_LOCK_FILE)
    });
    let manifest_parent = manifest_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "module manifest path {} has no parent",
                manifest_path.display()
            )
        })?;
    fs::create_dir_all(manifest_parent).with_context(|| {
        format!(
            "creating module manifest directory {}",
            manifest_parent.display()
        )
    })?;
    let lock_parent = lock_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("module lock path {} has no parent", lock_path.display()))?;
    fs::create_dir_all(lock_parent)
        .with_context(|| format!("creating module lock directory {}", lock_parent.display()))?;

    let manifest_dir = canonical_directory(manifest_parent, "module manifest directory")?;
    let source_rel = relative_source_path(&manifest_dir, &source_path)?;

    let existing_manifest: Option<ProgramModulePackageManifest> = if manifest_path.is_file() {
        read_json_file::<ProgramModulePackageManifest>(
            &manifest_path,
            MAX_MODULE_MANIFEST_BYTES,
            "program module manifest",
        )
        .ok()
        .map(|(parsed, _)| parsed)
    } else {
        None
    };

    let package_name = match &options.package_name {
        Some(name) => name.clone(),
        None => existing_manifest
            .as_ref()
            .map(|manifest| manifest.name.clone())
            .unwrap_or_else(|| {
                let stem = source_path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("module");
                sanitize_module_identifier(stem)
            }),
    };
    if !valid_package_name(&package_name) {
        bail!("invalid program module package name {package_name:?}");
    }

    let export_name = match (&options.export_name, &options.applet_name) {
        (Some(explicit), _) => explicit.clone(),
        (None, Some(applet)) => applet
            .strip_prefix(&format!("{package_name}."))
            .filter(|suffix| valid_identifier(suffix))
            .map(str::to_owned)
            .or_else(|| valid_identifier(applet).then(|| applet.clone()))
            .unwrap_or_else(|| entry.clone()),
        (None, None) => entry.clone(),
    };
    if !valid_identifier(&export_name) {
        bail!("program module export name {export_name:?} must be an identifier");
    }

    let applet_name = options
        .applet_name
        .clone()
        .unwrap_or_else(|| format!("{package_name}.{export_name}"));
    if !valid_package_name(&applet_name) {
        bail!("invalid program module applet name {applet_name:?}");
    }

    let applet_manifest_path = options
        .applet_manifest_path
        .clone()
        .unwrap_or_else(|| root_dir.join(format!("{applet_name}.json")));
    let applet_manifest_parent = applet_manifest_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "applet manifest path {} has no parent",
                applet_manifest_path.display()
            )
        })?;
    fs::create_dir_all(applet_manifest_parent).with_context(|| {
        format!(
            "creating applet manifest directory {}",
            applet_manifest_parent.display()
        )
    })?;

    let inputs = derive_export_inputs(&definition.inputs)?;
    let output = match &options.output_override {
        Some(schema) => {
            validate_output_schema(schema)?;
            schema.clone()
        }
        None => derive_output_schema(program.output.as_ref())?,
    };
    let (capabilities, effects) = derive_capabilities_and_effects(definition, registry)?;
    let staged_schemas =
        read_and_validate_export_schemas(&source_path, &root_dir, &export_name, &inputs)?;

    let export = ProgramModuleExport {
        entry: entry.clone(),
        interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
        inputs: inputs.clone(),
        output,
        outcomes: Vec::new(),
        result_envelope: false,
        lifecycle: ModuleLifecycle::OneShot,
        capabilities: capabilities.clone(),
        effects: effects.clone(),
        ports: None,
    };

    let (mut exports, dependencies) = match existing_manifest {
        Some(existing)
            if existing.name == package_name
                && existing.source == Path::new(&source_rel)
                && existing.interface_version == PROGRAM_MODULE_INTERFACE_VERSION =>
        {
            (existing.exports, existing.dependencies)
        }
        _ => (BTreeMap::new(), BTreeMap::new()),
    };
    exports.insert(export_name.clone(), export.clone());

    let package_manifest = ProgramModulePackageManifest {
        format_version: PROGRAM_MODULE_PACKAGE_FORMAT,
        name: package_name.clone(),
        version: options.version.clone(),
        interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
        source: PathBuf::from(&source_rel),
        source_sha256: source_sha256.clone(),
        exports,
        dependencies,
    };
    validate_package_manifest(&package_manifest)?;
    validate_export_declaration(&export_name, &export, &package_manifest)?;
    copy_export_input_schemas(&manifest_dir, &root_dir, &staged_schemas)?;

    let mut manifest_json = serde_json::to_string_pretty(&package_manifest)?;
    manifest_json.push('\n');
    let manifest_sha256 = sha256_hex(manifest_json.as_bytes());
    write_module_file_atomically(&manifest_path, manifest_json.as_bytes())
        .with_context(|| format!("writing module manifest {}", manifest_path.display()))?;

    let loaded_package = load_program_module_package(&manifest_path, &root_dir, None)?;
    let lock_snapshot = loaded_package.lock_snapshot(&root_dir)?;
    let mut lock_json = serde_json::to_string_pretty(&lock_snapshot)?;
    lock_json.push('\n');
    let lock_sha256 = sha256_hex(lock_json.as_bytes());
    write_module_file_atomically(&lock_path, lock_json.as_bytes())
        .with_context(|| format!("writing module lock {}", lock_path.display()))?;

    let applet_manifest_dir =
        canonical_directory(applet_manifest_parent, "applet manifest directory")?;
    let applet_source_rel = relative_source_path(&applet_manifest_dir, &source_path)?;
    let applet_manifest_rel = relative_source_path(&applet_manifest_dir, &manifest_path)?;
    let applet_lock_rel = relative_source_path(&applet_manifest_dir, &lock_path)?;

    let reference = ProgramModule {
        source: PathBuf::from(applet_source_rel),
        entry: export_name.clone(),
        interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
        source_sha256: Some(source_sha256.clone()),
        allow_unpinned: false,
        package_manifest: Some(PathBuf::from(applet_manifest_rel)),
        package_lock: Some(PathBuf::from(applet_lock_rel)),
        package_manifest_sha256: Some(manifest_sha256.clone()),
        package_lock_sha256: Some(lock_sha256.clone()),
    };
    reference.validate()?;

    let input_schemas = loaded_package.input_schemas(&export_name)?;
    let compact_applet =
        generated_export_manifest(&applet_name, &reference, &export, &input_schemas)?;
    let applet_value: serde_json::Value = serde_json::from_str(&compact_applet)?;
    let mut applet_json = serde_json::to_string_pretty(&applet_value)?;
    applet_json.push('\n');
    write_module_file_atomically(&applet_manifest_path, applet_json.as_bytes())
        .with_context(|| format!("writing applet manifest {}", applet_manifest_path.display()))?;

    Ok(ModulePackageArtifacts {
        package_name,
        version: options.version.clone(),
        export_name,
        entry,
        applet_name,
        source_path,
        manifest_path: fs::canonicalize(&manifest_path).unwrap_or(manifest_path),
        lock_path: fs::canonicalize(&lock_path).unwrap_or(lock_path),
        applet_manifest_path: fs::canonicalize(&applet_manifest_path)
            .unwrap_or(applet_manifest_path),
        source_sha256,
        manifest_sha256,
        lock_sha256,
        capabilities,
        effects,
    })
}

/// Recompute and atomically update all source and dependency SHA-256 digests
/// in `program.modules.json` and `program.modules.lock.json` for `package_dir`.
///
/// Accepts either the module root directory (containing
/// `package/program.modules.json`) or the `package` directory directly
/// (containing `program.modules.json`). Applet manifests carrying pinned
/// `package_manifest_sha256` / `package_lock_sha256` values are deliberately
/// left untouched so their trust anchor is never silently rewritten; re-run
/// [`export_program_module`] to refresh them.
pub fn relock_module_package(package_dir: &Path) -> Result<ModuleRelockReport> {
    let (root_dir, manifest_path, lock_path) = locate_package_manifest_and_root(package_dir)?;
    reject_overly_broad_module_root(&root_dir)?;
    let root_dir = canonical_directory(&root_dir, "module root")?;
    let manifest_path = resolve_inside_root(&manifest_path, &root_dir, "module manifest")?;

    let previous_lock: Option<ProgramModuleLock> = if lock_path.is_file() {
        read_json_file::<ProgramModuleLock>(
            &lock_path,
            MAX_MODULE_MANIFEST_BYTES,
            "program module lock",
        )
        .ok()
        .map(|(parsed, _)| parsed)
    } else {
        None
    };

    let mut active = Vec::new();
    let mut visited = BTreeMap::new();
    let mut changes = Vec::new();
    let mut any_manifest_updated = false;
    relock_manifest_recursive(
        &manifest_path,
        &root_dir,
        0,
        &mut active,
        &mut visited,
        &mut changes,
        &mut any_manifest_updated,
    )?;

    let loaded = load_program_module_package(&manifest_path, &root_dir, None)?;
    for name in loaded.manifest.exports.keys() {
        loaded.export(name)?;
    }
    let snapshot = loaded.lock_snapshot(&root_dir)?;

    if let Some(previous) = &previous_lock {
        if previous.root != snapshot.root {
            changes.push(ModuleRelockChange {
                package: snapshot.root.clone(),
                field: "lock.root".into(),
                previous: Some(previous.root.clone()),
                current: snapshot.root.clone(),
            });
        }
        for (pkg_name, current_entry) in &snapshot.packages {
            match previous.packages.get(pkg_name) {
                None => changes.push(ModuleRelockChange {
                    package: pkg_name.clone(),
                    field: "lock.package".into(),
                    previous: None,
                    current: current_entry.manifest_sha256.clone(),
                }),
                Some(prev_entry) => {
                    if prev_entry.version != current_entry.version {
                        changes.push(ModuleRelockChange {
                            package: pkg_name.clone(),
                            field: "lock.version".into(),
                            previous: Some(prev_entry.version.clone()),
                            current: current_entry.version.clone(),
                        });
                    }
                    if prev_entry.interface_version != current_entry.interface_version {
                        changes.push(ModuleRelockChange {
                            package: pkg_name.clone(),
                            field: "lock.interface_version".into(),
                            previous: Some(prev_entry.interface_version.to_string()),
                            current: current_entry.interface_version.to_string(),
                        });
                    }
                    if !prev_entry
                        .manifest_sha256
                        .eq_ignore_ascii_case(&current_entry.manifest_sha256)
                    {
                        changes.push(ModuleRelockChange {
                            package: pkg_name.clone(),
                            field: "lock.manifest_sha256".into(),
                            previous: Some(prev_entry.manifest_sha256.clone()),
                            current: current_entry.manifest_sha256.clone(),
                        });
                    }
                    if !prev_entry
                        .source_sha256
                        .eq_ignore_ascii_case(&current_entry.source_sha256)
                    {
                        changes.push(ModuleRelockChange {
                            package: pkg_name.clone(),
                            field: "lock.source_sha256".into(),
                            previous: Some(prev_entry.source_sha256.clone()),
                            current: current_entry.source_sha256.clone(),
                        });
                    }
                }
            }
        }
        for removed in previous.packages.keys() {
            if !snapshot.packages.contains_key(removed) {
                changes.push(ModuleRelockChange {
                    package: removed.clone(),
                    field: "lock.package".into(),
                    previous: Some("present".into()),
                    current: "removed".into(),
                });
            }
        }
    } else {
        for (pkg_name, current_entry) in &snapshot.packages {
            changes.push(ModuleRelockChange {
                package: pkg_name.clone(),
                field: "lock.package".into(),
                previous: None,
                current: current_entry.manifest_sha256.clone(),
            });
        }
    }

    let mut lock_json = serde_json::to_string_pretty(&snapshot)?;
    lock_json.push('\n');
    let previous_lock_bytes = fs::read(&lock_path).ok();
    let lock_updated = previous_lock_bytes.as_deref() != Some(lock_json.as_bytes());
    if lock_updated {
        write_module_file_atomically(&lock_path, lock_json.as_bytes())
            .with_context(|| format!("writing module lock {}", lock_path.display()))?;
    }

    Ok(ModuleRelockReport {
        root: snapshot.root,
        manifest_path,
        lock_path,
        packages: snapshot.packages.len(),
        manifest_updated: any_manifest_updated,
        lock_updated,
        changes,
    })
}

fn relock_manifest_recursive(
    manifest_path: &Path,
    root_dir: &Path,
    depth: usize,
    active: &mut Vec<PathBuf>,
    visited: &mut BTreeMap<PathBuf, (String, String)>,
    changes: &mut Vec<ModuleRelockChange>,
    any_manifest_updated: &mut bool,
) -> Result<(String, String)> {
    if depth >= MAX_PROGRAM_MODULE_DEPTH {
        bail!("program module dependency depth exceeds {MAX_PROGRAM_MODULE_DEPTH}");
    }
    let manifest_path = resolve_inside_root(manifest_path, root_dir, "module manifest")?;
    if active.contains(&manifest_path) {
        let cycle = active
            .iter()
            .chain(std::iter::once(&manifest_path))
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        bail!("program module dependency cycle: {cycle}");
    }
    if let Some(cached) = visited.get(&manifest_path) {
        return Ok(cached.clone());
    }
    if visited.len() >= MAX_PROGRAM_MODULE_PACKAGES {
        bail!("program module dependency graph exceeds {MAX_PROGRAM_MODULE_PACKAGES} packages");
    }

    active.push(manifest_path.clone());
    let result = (|| -> Result<(String, String)> {
        let (mut manifest, original_bytes) = read_json_file::<ProgramModulePackageManifest>(
            &manifest_path,
            MAX_MODULE_MANIFEST_BYTES,
            "program module manifest",
        )?;
        validate_package_manifest(&manifest)?;
        let source_path =
            resolve_relative_file(&manifest_path, &manifest.source, root_dir, "program source")?;
        let source_bytes = read_limited(
            &source_path,
            MAX_PROGRAM_MODULE_GRAPH_BYTES,
            "program source",
        )?;
        let actual_source_sha256 = sha256_hex(&source_bytes);
        let mut modified = false;
        if !manifest
            .source_sha256
            .eq_ignore_ascii_case(&actual_source_sha256)
        {
            changes.push(ModuleRelockChange {
                package: manifest.name.clone(),
                field: "source_sha256".into(),
                previous: Some(manifest.source_sha256.clone()),
                current: actual_source_sha256.clone(),
            });
            manifest.source_sha256 = actual_source_sha256.clone();
            modified = true;
        }

        for (alias, dependency) in &mut manifest.dependencies {
            validate_dependency(alias, dependency)?;
            let dep_manifest_path = resolve_relative_file(
                &manifest_path,
                &dependency.manifest,
                root_dir,
                "dependency manifest",
            )?;
            let (dep_manifest_sha256, dep_source_sha256) = relock_manifest_recursive(
                &dep_manifest_path,
                root_dir,
                depth + 1,
                active,
                visited,
                changes,
                any_manifest_updated,
            )?;
            if !dependency
                .manifest_sha256
                .eq_ignore_ascii_case(&dep_manifest_sha256)
            {
                changes.push(ModuleRelockChange {
                    package: manifest.name.clone(),
                    field: format!("dependencies.{alias}.manifest_sha256"),
                    previous: Some(dependency.manifest_sha256.clone()),
                    current: dep_manifest_sha256.clone(),
                });
                dependency.manifest_sha256 = dep_manifest_sha256;
                modified = true;
            }
            if !dependency
                .source_sha256
                .eq_ignore_ascii_case(&dep_source_sha256)
            {
                changes.push(ModuleRelockChange {
                    package: manifest.name.clone(),
                    field: format!("dependencies.{alias}.source_sha256"),
                    previous: Some(dependency.source_sha256.clone()),
                    current: dep_source_sha256.clone(),
                });
                dependency.source_sha256 = dep_source_sha256;
                modified = true;
            }
        }

        let manifest_sha256 = if modified {
            let mut updated_json = serde_json::to_string_pretty(&manifest)?;
            updated_json.push('\n');
            write_module_file_atomically(&manifest_path, updated_json.as_bytes())
                .with_context(|| format!("writing module manifest {}", manifest_path.display()))?;
            *any_manifest_updated = true;
            sha256_hex(updated_json.as_bytes())
        } else {
            sha256_hex(&original_bytes)
        };
        Ok((manifest_sha256, actual_source_sha256))
    })();
    active.pop();
    if let Ok(digests) = &result {
        visited.insert(manifest_path, digests.clone());
    }
    result
}

/// Detect `module.interface.drift` between `.program` sources and their
/// exported `program.modules.json` / `program.modules.lock.json` contracts.
///
/// Checks source SHA-256 digests, exported `accept` input names/types/required
/// flags, declared `produce` output types (when present), and lockfile hashes.
pub fn check_module_interface_drift(package_dir: &Path) -> Result<Vec<ModuleInterfaceDrift>> {
    let (root_dir, manifest_path, lock_path) = locate_package_manifest_and_root(package_dir)?;
    reject_overly_broad_module_root(&root_dir)?;
    let root_dir = canonical_directory(&root_dir, "module root")?;
    let manifest_path = resolve_inside_root(&manifest_path, &root_dir, "module manifest")?;
    let (manifest, manifest_bytes) = read_json_file::<ProgramModulePackageManifest>(
        &manifest_path,
        MAX_MODULE_MANIFEST_BYTES,
        "program module manifest",
    )?;
    validate_package_manifest(&manifest)?;
    let actual_manifest_sha256 = sha256_hex(&manifest_bytes);

    let source_path = resolve_relative_file(
        &manifest_path,
        &manifest.source,
        &root_dir,
        "program source",
    )?;
    let source_bytes = read_limited(
        &source_path,
        MAX_PROGRAM_MODULE_GRAPH_BYTES,
        "program source",
    )?;
    let actual_source_sha256 = sha256_hex(&source_bytes);
    let mut drifts = Vec::new();

    if !actual_source_sha256.eq_ignore_ascii_case(&manifest.source_sha256) {
        drifts.push(ModuleInterfaceDrift {
            code: MODULE_INTERFACE_DRIFT_CODE.into(),
            message: format!(
                "source SHA-256 mismatch for {}: manifest records {}, source is {actual_source_sha256}",
                source_path.display(),
                manifest.source_sha256
            ),
            path: source_path.clone(),
            line: 1,
            export: None,
            field: "source_sha256".into(),
        });
    }

    let source = std::str::from_utf8(&source_bytes)
        .with_context(|| format!("program source {} is not UTF-8", source_path.display()))?;
    let program = crate::parser::parse(source)
        .with_context(|| format!("parsing program module source {}", source_path.display()))?;

    for (export_name, export) in &manifest.exports {
        let (source_inputs, fallback_line) = match export.interface_version {
            PROGRAM_MODULE_INTERFACE_VERSION => match program.definitions.get(&export.entry) {
                Some(definition) => (&definition.inputs[..], definition.line),
                None => {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "export {export_name:?} references missing entry {:?}",
                            export.entry
                        ),
                        path: source_path.clone(),
                        line: 1,
                        export: Some(export_name.clone()),
                        field: "entry".into(),
                    });
                    continue;
                }
            },
            PROGRAM_MODULE_SERVICE_INTERFACE_VERSION => (&program.inputs[..], 1),
            other => {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "export {export_name:?} uses unsupported interface version {other}"
                    ),
                    path: manifest_path.clone(),
                    line: 1,
                    export: Some(export_name.clone()),
                    field: "interface_version".into(),
                });
                continue;
            }
        };

        let source_input_map = source_inputs
            .iter()
            .map(|input| (input.name.as_str(), input))
            .collect::<BTreeMap<_, _>>();
        let mut exported_names = BTreeSet::new();
        for declared in &export.inputs {
            exported_names.insert(declared.name.as_str());
            let Some(actual) = source_input_map.get(declared.name.as_str()) else {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "export {export_name:?} declares input {:?} missing from source",
                        declared.name
                    ),
                    path: source_path.clone(),
                    line: fallback_line,
                    export: Some(export_name.clone()),
                    field: format!("inputs.{}", declared.name),
                });
                continue;
            };
            let declared_kind = InputType::from(declared.kind);
            if declared_kind != actual.kind {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "export {export_name:?} input {:?} declares type {declared_kind}, source declares {}",
                        declared.name, actual.kind
                    ),
                    path: source_path.clone(),
                    line: actual.line,
                    export: Some(export_name.clone()),
                    field: format!("inputs.{}.type", declared.name),
                });
            }
            let actual_required = actual.default.is_none();
            if declared.required != actual_required {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "export {export_name:?} input {:?} declares required={}, source has required={actual_required}",
                        declared.name, declared.required
                    ),
                    path: source_path.clone(),
                    line: actual.line,
                    export: Some(export_name.clone()),
                    field: format!("inputs.{}.required", declared.name),
                });
            }
            if declared.schema_path != actual.schema_path {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "export {export_name:?} input {:?} declares schema_path={:?}, source declares schema_path={:?}",
                        declared.name, declared.schema_path, actual.schema_path
                    ),
                    path: source_path.clone(),
                    line: actual.line,
                    export: Some(export_name.clone()),
                    field: format!("inputs.{}.schema_path", declared.name),
                });
            } else if let Some(schema_path) = &declared.schema_path {
                if declared.kind != ProgramModuleInputType::Json {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "export {export_name:?} input {:?} declares schema_path, which applies only to json inputs",
                            declared.name
                        ),
                        path: manifest_path.clone(),
                        line: actual.line,
                        export: Some(export_name.clone()),
                        field: format!("inputs.{}.schema_path", declared.name),
                    });
                } else if let Err(error) =
                    validate_input_schema_path(export_name, &declared.name, schema_path)
                {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!("{error:#}"),
                        path: manifest_path.clone(),
                        line: actual.line,
                        export: Some(export_name.clone()),
                        field: format!("inputs.{}.schema_path", declared.name),
                    });
                } else {
                    let pkg_schema_result = resolve_relative_file(
                        &manifest_path,
                        Path::new(schema_path),
                        &root_dir,
                        "input schema",
                    )
                    .and_then(|path| {
                        let bytes = read_limited(&path, MAX_MODULE_MANIFEST_BYTES, "input schema")?;
                        validate_input_schema_bytes(&bytes, &path)?;
                        Ok((path, bytes))
                    });
                    match pkg_schema_result {
                        Err(error) => drifts.push(ModuleInterfaceDrift {
                            code: MODULE_INTERFACE_DRIFT_CODE.into(),
                            message: format!(
                                "export {export_name:?} input {:?} package schema {schema_path:?} is invalid: {error:#}",
                                declared.name
                            ),
                            path: manifest_path.clone(),
                            line: actual.line,
                            export: Some(export_name.clone()),
                            field: format!("inputs.{}.schema_path", declared.name),
                        }),
                        Ok((pkg_schema_path, pkg_schema_bytes)) => {
                            let src_schema_result = resolve_relative_file(
                                &source_path,
                                Path::new(schema_path),
                                &root_dir,
                                "input schema",
                            )
                            .and_then(|path| {
                                let bytes =
                                    read_limited(&path, MAX_MODULE_MANIFEST_BYTES, "input schema")?;
                                validate_input_schema_bytes(&bytes, &path)?;
                                Ok((path, bytes))
                            });
                            match src_schema_result {
                                Err(error) => drifts.push(ModuleInterfaceDrift {
                                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                                    message: format!(
                                        "export {export_name:?} input {:?} source schema {schema_path:?} is invalid: {error:#}",
                                        declared.name
                                    ),
                                    path: source_path.clone(),
                                    line: actual.line,
                                    export: Some(export_name.clone()),
                                    field: format!("inputs.{}.schema_path", declared.name),
                                }),
                                Ok((src_schema_path, src_schema_bytes))
                                    if src_schema_path != pkg_schema_path
                                        && src_schema_bytes != pkg_schema_bytes =>
                                {
                                    drifts.push(ModuleInterfaceDrift {
                                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                                        message: format!(
                                            "export {export_name:?} input {:?} copied schema {} differs from source schema {}",
                                            declared.name,
                                            pkg_schema_path.display(),
                                            src_schema_path.display()
                                        ),
                                        path: pkg_schema_path,
                                        line: actual.line,
                                        export: Some(export_name.clone()),
                                        field: format!("inputs.{}.schema_path", declared.name),
                                    });
                                }
                                Ok(_) => {}
                            }
                        }
                    }
                }
            }
        }
        for actual in source_inputs {
            if !exported_names.contains(actual.name.as_str()) {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "source declares input {:?} missing from export {export_name:?}",
                        actual.name
                    ),
                    path: source_path.clone(),
                    line: actual.line,
                    export: Some(export_name.clone()),
                    field: format!("inputs.{}", actual.name),
                });
            }
        }

        if let Some(output_decl) = &program.output {
            if let Some(expected_kind) = ast_output_type_to_contract_type(output_decl.kind) {
                if export.output.kind != expected_kind {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "export {export_name:?} declares output type {:?}, source declares produce {}",
                            export.output.kind,
                            output_decl.kind.label()
                        ),
                        path: source_path.clone(),
                        line: output_decl.line,
                        export: Some(export_name.clone()),
                        field: "output.type".into(),
                    });
                }
            }
        }
    }

    if lock_path.is_file() {
        let lock_path = resolve_inside_root(&lock_path, &root_dir, "program module lock")?;
        let (lock, _) = read_json_file::<ProgramModuleLock>(
            &lock_path,
            MAX_MODULE_MANIFEST_BYTES,
            "program module lock",
        )?;
        if lock.root != manifest.name {
            drifts.push(ModuleInterfaceDrift {
                code: MODULE_INTERFACE_DRIFT_CODE.into(),
                message: format!(
                    "lockfile root {:?} does not match package manifest {:?}",
                    lock.root, manifest.name
                ),
                path: lock_path.clone(),
                line: 1,
                export: None,
                field: "lock.root".into(),
            });
        }
        match lock.packages.get(&manifest.name) {
            None => drifts.push(ModuleInterfaceDrift {
                code: MODULE_INTERFACE_DRIFT_CODE.into(),
                message: format!("lockfile is missing entry for package {:?}", manifest.name),
                path: lock_path.clone(),
                line: 1,
                export: None,
                field: "lock.packages".into(),
            }),
            Some(entry) => {
                if !entry
                    .source_sha256
                    .eq_ignore_ascii_case(&actual_source_sha256)
                {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "lockfile source_sha256 {} does not match source {actual_source_sha256}",
                            entry.source_sha256
                        ),
                        path: lock_path.clone(),
                        line: 1,
                        export: None,
                        field: "lock.source_sha256".into(),
                    });
                }
                if !entry
                    .manifest_sha256
                    .eq_ignore_ascii_case(&actual_manifest_sha256)
                {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "lockfile manifest_sha256 {} does not match manifest {actual_manifest_sha256}",
                            entry.manifest_sha256
                        ),
                        path: lock_path.clone(),
                        line: 1,
                        export: None,
                        field: "lock.manifest_sha256".into(),
                    });
                }
                if entry.version != manifest.version {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "lockfile version {} does not match manifest version {}",
                            entry.version, manifest.version
                        ),
                        path: lock_path.clone(),
                        line: 1,
                        export: None,
                        field: "lock.version".into(),
                    });
                }
                if entry.interface_version != manifest.interface_version {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "lockfile interface_version {} does not match manifest interface_version {}",
                            entry.interface_version, manifest.interface_version
                        ),
                        path: lock_path.clone(),
                        line: 1,
                        export: None,
                        field: "lock.interface_version".into(),
                    });
                }
            }
        }
        for (alias, dep) in &manifest.dependencies {
            let dep_manifest_path = resolve_relative_file(
                &manifest_path,
                &dep.manifest,
                &root_dir,
                "dependency manifest",
            )?;
            let (dep_manifest, dep_manifest_bytes) = read_json_file::<ProgramModulePackageManifest>(
                &dep_manifest_path,
                MAX_MODULE_MANIFEST_BYTES,
                "dependency manifest",
            )?;
            let dep_manifest_sha256 = sha256_hex(&dep_manifest_bytes);
            if !dep
                .manifest_sha256
                .eq_ignore_ascii_case(&dep_manifest_sha256)
            {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "dependency {alias:?} manifest_sha256 {} does not match {dep_manifest_sha256}",
                        dep.manifest_sha256
                    ),
                    path: dep_manifest_path.clone(),
                    line: 1,
                    export: None,
                    field: format!("dependencies.{alias}.manifest_sha256"),
                });
            }
            let dep_source_path = resolve_relative_file(
                &dep_manifest_path,
                &dep_manifest.source,
                &root_dir,
                "dependency source",
            )?;
            let dep_source_bytes = read_limited(
                &dep_source_path,
                MAX_PROGRAM_MODULE_GRAPH_BYTES,
                "dependency source",
            )?;
            let dep_source_sha256 = sha256_hex(&dep_source_bytes);
            if !dep.source_sha256.eq_ignore_ascii_case(&dep_source_sha256) {
                drifts.push(ModuleInterfaceDrift {
                    code: MODULE_INTERFACE_DRIFT_CODE.into(),
                    message: format!(
                        "dependency {alias:?} source_sha256 {} does not match {dep_source_sha256}",
                        dep.source_sha256
                    ),
                    path: dep_source_path,
                    line: 1,
                    export: None,
                    field: format!("dependencies.{alias}.source_sha256"),
                });
            }
            if let Some(locked_dep) = lock.packages.get(&dep_manifest.name) {
                if !locked_dep
                    .manifest_sha256
                    .eq_ignore_ascii_case(&dep_manifest_sha256)
                {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "lockfile manifest_sha256 for dependency {:?} does not match {dep_manifest_sha256}",
                            dep_manifest.name
                        ),
                        path: lock_path.clone(),
                        line: 1,
                        export: None,
                        field: format!("lock.dependencies.{alias}.manifest_sha256"),
                    });
                }
                if !locked_dep
                    .source_sha256
                    .eq_ignore_ascii_case(&dep_source_sha256)
                {
                    drifts.push(ModuleInterfaceDrift {
                        code: MODULE_INTERFACE_DRIFT_CODE.into(),
                        message: format!(
                            "lockfile source_sha256 for dependency {:?} does not match {dep_source_sha256}",
                            dep_manifest.name
                        ),
                        path: lock_path.clone(),
                        line: 1,
                        export: None,
                        field: format!("lock.dependencies.{alias}.source_sha256"),
                    });
                }
            }
        }
    }

    Ok(drifts)
}

/// CLI dispatcher ready for `execute modules {inspect,verify,lock,init,export,relock,check}`.
pub fn modules_cli(arguments: &[String]) -> Result<()> {
    let mut stdout = std::io::stdout();
    modules_cli_with_output(arguments, &mut stdout)
}

/// Testable variant of [`modules_cli`] that writes its output to `out`.
pub fn modules_cli_with_output(arguments: &[String], out: &mut impl Write) -> Result<()> {
    const HELP: &str = "Usage: execute modules init DIR --name NAME [--version X.Y.Z] [--entry NAME] [--as APPLET]\n       execute modules export FILE [--entry NAME] [--as APPLET] [--name PKG] [--version X.Y.Z] [--root DIR] [--manifest-dir DIR]\n       execute modules relock [DIR]\n       execute modules check [DIR]\n       execute modules inspect MANIFEST [--root DIR] [--lock FILE]\n       execute modules verify MANIFEST --lock FILE [--root DIR]\n       execute modules lock MANIFEST --output FILE [--root DIR]\n\nAuthor and validate local program-module packages. No packages are fetched or installed.";
    if arguments == ["--help"] || arguments == ["-h"] {
        writeln!(out, "{HELP}")?;
        return Ok(());
    }
    let command = arguments.first().context(HELP)?.as_str();
    match command {
        "init" => {
            let mut dir = None;
            let mut name = None;
            let mut options = ModuleInitOptions::default();
            let mut index = 1;
            while index < arguments.len() {
                let argument = &arguments[index];
                match argument.as_str() {
                    "--name" => {
                        name = Some(
                            take_cli_option_value(
                                arguments,
                                &mut index,
                                "--name",
                                "a package name",
                            )?
                            .to_owned(),
                        );
                    }
                    "--version" => {
                        options.version = take_cli_option_value(
                            arguments,
                            &mut index,
                            "--version",
                            "a SemVer version",
                        )?
                        .to_owned();
                    }
                    "--entry" => {
                        options.entry = Some(
                            take_cli_option_value(
                                arguments,
                                &mut index,
                                "--entry",
                                "a program entry name",
                            )?
                            .to_owned(),
                        );
                    }
                    "--as" => {
                        options.applet_name = Some(
                            take_cli_option_value(arguments, &mut index, "--as", "an applet name")?
                                .to_owned(),
                        );
                    }
                    value if value.starts_with('-') => {
                        bail!("unsupported modules init option {value}")
                    }
                    _ => {
                        if dir.replace(PathBuf::from(argument)).is_some() {
                            bail!("modules init accepts one target directory");
                        }
                    }
                }
                index += 1;
            }
            let dir = dir.context("modules init requires a target directory")?;
            let name = name.context("modules init requires --name NAME")?;
            let artifacts = init_module_package(&dir, &name, &options)?;
            write_cli_json(
                out,
                &serde_json::json!({
                    "protocol": "execute.modules/1",
                    "ok": true,
                    "command": "init",
                    "artifacts": artifacts
                }),
            )
        }
        "export" => {
            let mut file = None;
            let mut options = ModuleExportOptions::default();
            let mut manifest_dir = None;
            let mut index = 1;
            while index < arguments.len() {
                let argument = &arguments[index];
                match argument.as_str() {
                    "--entry" => {
                        options.entry = Some(
                            take_cli_option_value(
                                arguments,
                                &mut index,
                                "--entry",
                                "a program entry name",
                            )?
                            .to_owned(),
                        );
                    }
                    "--as" => {
                        options.applet_name = Some(
                            take_cli_option_value(arguments, &mut index, "--as", "an applet name")?
                                .to_owned(),
                        );
                    }
                    "--name" => {
                        options.package_name = Some(
                            take_cli_option_value(
                                arguments,
                                &mut index,
                                "--name",
                                "a package name",
                            )?
                            .to_owned(),
                        );
                    }
                    "--version" => {
                        options.version = take_cli_option_value(
                            arguments,
                            &mut index,
                            "--version",
                            "a SemVer version",
                        )?
                        .to_owned();
                    }
                    "--root" => {
                        options.root_dir = Some(PathBuf::from(take_cli_option_value(
                            arguments,
                            &mut index,
                            "--root",
                            "a module root directory",
                        )?));
                    }
                    "--manifest-dir" => {
                        manifest_dir = Some(PathBuf::from(take_cli_option_value(
                            arguments,
                            &mut index,
                            "--manifest-dir",
                            "an applet manifest directory",
                        )?));
                    }
                    value if value.starts_with('-') => {
                        bail!("unsupported modules export option {value}")
                    }
                    _ => {
                        if file.replace(PathBuf::from(argument)).is_some() {
                            bail!("modules export accepts one .program file");
                        }
                    }
                }
                index += 1;
            }
            let file = file.context("modules export requires a .program file")?;
            let registry = match manifest_dir {
                Some(dir) => crate::manifest::Registry::load(&dir)?,
                None => crate::manifest::Registry::from_sources(&[] as &[&str])?,
            };
            let artifacts = export_program_module(&file, &options, &registry)?;
            write_cli_json(
                out,
                &serde_json::json!({
                    "protocol": "execute.modules/1",
                    "ok": true,
                    "command": "export",
                    "artifacts": artifacts
                }),
            )
        }
        "relock" => {
            let mut dir = None;
            let mut index = 1;
            while index < arguments.len() {
                let argument = &arguments[index];
                if argument.starts_with('-') {
                    bail!("unsupported modules relock option {argument}");
                }
                if dir.replace(PathBuf::from(argument)).is_some() {
                    bail!("modules relock accepts at most one package directory");
                }
                index += 1;
            }
            let dir = dir.unwrap_or_else(|| PathBuf::from("."));
            let report = relock_module_package(&dir)?;
            write_cli_json(
                out,
                &serde_json::json!({
                    "protocol": "execute.modules/1",
                    "ok": true,
                    "command": "relock",
                    "root": report.root,
                    "manifest": report.manifest_path,
                    "lock": report.lock_path,
                    "packages": report.packages,
                    "manifest_updated": report.manifest_updated,
                    "lock_updated": report.lock_updated,
                    "changes": report.changes
                }),
            )
        }
        "check" => {
            let mut dir = None;
            let mut index = 1;
            while index < arguments.len() {
                let argument = &arguments[index];
                if argument.starts_with('-') {
                    bail!("unsupported modules check option {argument}");
                }
                if dir.replace(PathBuf::from(argument)).is_some() {
                    bail!("modules check accepts at most one package directory");
                }
                index += 1;
            }
            let dir = dir.unwrap_or_else(|| PathBuf::from("."));
            let diagnostics = check_module_interface_drift(&dir)?;
            write_cli_json(
                out,
                &serde_json::json!({
                    "protocol": "execute.modules/1",
                    "ok": diagnostics.is_empty(),
                    "command": "check",
                    "diagnostics": diagnostics
                }),
            )?;
            if let Some(first) = diagnostics.first() {
                bail!(
                    "{} ({} issue(s)): {}",
                    MODULE_INTERFACE_DRIFT_CODE,
                    diagnostics.len(),
                    first.message
                );
            }
            Ok(())
        }
        "inspect" | "verify" | "lock" => {
            let mut manifest = None;
            let mut root = None;
            let mut lock = None;
            let mut output = None;
            let mut index = 1;
            while index < arguments.len() {
                let argument = &arguments[index];
                match argument.as_str() {
                    "--root" => {
                        if root.is_some() {
                            bail!("--root may be specified once");
                        }
                        root = Some(PathBuf::from(take_cli_option_value(
                            arguments,
                            &mut index,
                            "--root",
                            "a module root directory",
                        )?));
                    }
                    "--lock" => {
                        if lock.is_some() {
                            bail!("--lock may be specified once");
                        }
                        lock = Some(PathBuf::from(take_cli_option_value(
                            arguments,
                            &mut index,
                            "--lock",
                            "a lock file",
                        )?));
                    }
                    "--output" if command == "lock" => {
                        if output.is_some() {
                            bail!("--output may be specified once");
                        }
                        output = Some(PathBuf::from(take_cli_option_value(
                            arguments,
                            &mut index,
                            "--output",
                            "a lock output file",
                        )?));
                    }
                    value if value.starts_with('-') => bail!("unsupported modules option {value}"),
                    _ => {
                        if manifest.replace(PathBuf::from(argument)).is_some() {
                            bail!("modules command accepts one package manifest");
                        }
                    }
                }
                index += 1;
            }
            let manifest = manifest.context("modules command requires a package manifest")?;
            let root = root
                .or_else(|| {
                    manifest
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map(Path::to_path_buf)
                        .or_else(|| Some(PathBuf::from(".")))
                })
                .context("could not derive module root from manifest path")?;
            match command {
                "inspect" => {
                    if output.is_some() {
                        bail!("--output applies only to modules lock");
                    }
                    let package = load_program_module_package(&manifest, &root, lock.as_deref())?;
                    let mut exports = Vec::with_capacity(package.manifest.exports.len());
                    for (name, specification) in &package.manifest.exports {
                        let loaded = package.export(name)?;
                        let input_schemas = package.input_schemas(name)?;
                        let mut entry = serde_json::json!({
                            "name": name,
                            "entry": specification.entry,
                            "interface_version": specification.interface_version,
                            "inputs": specification.inputs,
                            "output": specification.output,
                            "outcomes": specification.outcomes,
                            "result_envelope": specification.result_envelope,
                            "lifecycle": specification.lifecycle,
                            "capabilities": specification.capabilities,
                            "effects": specification.effects,
                            "source_sha256": loaded.source_sha256
                        });
                        if !input_schemas.is_empty() {
                            entry.as_object_mut().expect("export is object").insert(
                                "input_schemas".into(),
                                serde_json::to_value(&input_schemas)?,
                            );
                        }
                        exports.push(entry);
                    }
                    write_cli_json(
                        out,
                        &serde_json::json!({
                            "protocol": "execute.modules/1",
                            "validation": if lock.is_some() { "package_and_lock" } else { "package" },
                            "name": package.manifest.name,
                            "version": package.manifest.version,
                            "interface_version": package.manifest.interface_version,
                            "manifest": package.manifest_path,
                            "source": package.source_path,
                            "manifest_sha256": package.manifest_sha256,
                            "source_sha256": package.source_sha256,
                            "dependencies": package.dependencies.keys().collect::<Vec<_>>(),
                            "exports": exports
                        }),
                    )
                }
                "verify" => {
                    if output.is_some() {
                        bail!("--output applies only to modules lock");
                    }
                    let lock = lock.context("modules verify requires --lock FILE")?;
                    let package = load_program_module_package(&manifest, &root, Some(&lock))?;
                    for name in package.manifest.exports.keys() {
                        package.export(name)?;
                    }
                    let snapshot = package.lock_snapshot(&root)?;
                    write_cli_json(
                        out,
                        &serde_json::json!({
                            "protocol": "execute.modules/1",
                            "ok": true,
                            "validation": "package_and_lock",
                            "name": package.manifest.name,
                            "version": package.manifest.version,
                            "packages": snapshot.packages.len(),
                            "lock": lock
                        }),
                    )
                }
                "lock" => {
                    if lock.is_some() {
                        bail!("--lock applies only to modules inspect or verify");
                    }
                    let output = output.context("modules lock requires --output FILE")?;
                    let package = load_program_module_package(&manifest, &root, None)?;
                    for name in package.manifest.exports.keys() {
                        package.export(name)?;
                    }
                    let snapshot = package.lock_snapshot(&root)?;
                    let bytes = serde_json::to_vec_pretty(&snapshot)?;
                    write_module_file_atomically(&output, &bytes)
                        .with_context(|| format!("writing module lock {}", output.display()))?;
                    write_cli_json(
                        out,
                        &serde_json::json!({
                            "protocol": "execute.modules/1",
                            "ok": true,
                            "created": output,
                            "packages": snapshot.packages.len()
                        }),
                    )
                }
                _ => unreachable!(),
            }
        }
        other => bail!("unknown modules command {other:?}\n{HELP}"),
    }
}

fn derive_export_inputs(source_inputs: &[InputDeclaration]) -> Result<Vec<ProgramModuleInput>> {
    source_inputs
        .iter()
        .map(|input| {
            let kind = match input.kind {
                InputType::Text => ProgramModuleInputType::Text,
                InputType::Integer => ProgramModuleInputType::Integer,
                InputType::Boolean => ProgramModuleInputType::Boolean,
                InputType::TextList => ProgramModuleInputType::TextList,
                InputType::Json => ProgramModuleInputType::Json,
                other => bail!(
                    "program module input {:?} has type {other:?}, which interface version {PROGRAM_MODULE_INTERFACE_VERSION} cannot express",
                    input.name
                ),
            };
            if let Some(schema_path) = &input.schema_path {
                if kind != ProgramModuleInputType::Json {
                    bail!(
                        "program module input {:?} declares schema_path, which applies only to json inputs",
                        input.name
                    );
                }
                validate_input_schema_path("source", &input.name, schema_path)?;
            }
            Ok(ProgramModuleInput {
                name: input.name.clone(),
                kind,
                required: input.default.is_none(),
                schema_path: input.schema_path.clone(),
            })
        })
        .collect()
}

fn validate_input_schema_path(
    export_name: &str,
    input_name: &str,
    schema_path: &str,
) -> Result<()> {
    if schema_path.is_empty() || schema_path.contains('\0') {
        bail!(
            "program module export {export_name:?} input {input_name:?} schema_path must be nonempty and contain no NUL bytes"
        );
    }
    if schema_path.contains('\\') {
        bail!(
            "program module export {export_name:?} input {input_name:?} schema_path {schema_path:?} must use `/` separators"
        );
    }
    if !is_manifest_relative_path(Path::new(schema_path)) {
        bail!(
            "program module export {export_name:?} input {input_name:?} schema_path {schema_path:?} must be a relative path without `..` or root components"
        );
    }
    Ok(())
}

fn validate_input_schema_bytes(bytes: &[u8], path: &Path) -> Result<ValueSchema> {
    let schema: ValueSchema = serde_json::from_slice(bytes)
        .with_context(|| format!("decoding input schema {}", path.display()))?;
    schema
        .validate()
        .with_context(|| format!("validating input schema {}", path.display()))?;
    Ok(schema)
}

fn value_schema_to_parameter_schema_json(schema: &ValueSchema) -> Option<serde_json::Value> {
    if schema.nullable
        || schema.scalar_only
        || schema.additional_properties.is_some()
        || schema.min_properties.is_some()
        || schema.max_properties.is_some()
        || schema.nonempty
        || schema.single_line
        || schema.minimum.is_some()
        || schema.pattern.is_some()
    {
        return None;
    }
    let kind = match schema.kind {
        OutputType::Bytes => return None,
        OutputType::Text => "string",
        OutputType::Path => "path",
        OutputType::Integer => "integer",
        OutputType::UnsignedInteger | OutputType::Usize => "unsigned_integer",
        OutputType::Number => "number",
        OutputType::Boolean => "boolean",
        OutputType::Json => "json",
        OutputType::Record => "record",
        OutputType::List => "list",
    };
    let mut node = serde_json::Map::new();
    node.insert("type".into(), kind.into());
    if let Some(items) = &schema.items {
        node.insert(
            "items".into(),
            value_schema_to_parameter_schema_json(items)?,
        );
    }
    if let Some(min_items) = schema.min_items {
        node.insert("min_items".into(), min_items.into());
    }
    if !schema.fields.is_empty() {
        let mut fields = serde_json::Map::new();
        for (name, field) in &schema.fields {
            fields.insert(name.clone(), value_schema_to_parameter_schema_json(field)?);
        }
        node.insert("fields".into(), serde_json::Value::Object(fields));
    }
    if !schema.required.is_empty() {
        node.insert(
            "required".into(),
            serde_json::to_value(&schema.required).ok()?,
        );
    }
    if let Some(enum_values) = &schema.enum_values {
        node.insert("enum".into(), serde_json::to_value(enum_values).ok()?);
    }
    Some(serde_json::Value::Object(node))
}

struct StagedInputSchema {
    rel_path: String,
    source_path: PathBuf,
    bytes: Vec<u8>,
}

fn read_and_validate_export_schemas(
    source_path: &Path,
    root_dir: &Path,
    export_name: &str,
    inputs: &[ProgramModuleInput],
) -> Result<Vec<StagedInputSchema>> {
    let mut staged = Vec::new();
    let mut seen = BTreeSet::new();
    for input in inputs {
        let Some(rel_path) = &input.schema_path else {
            continue;
        };
        validate_input_schema_path(export_name, &input.name, rel_path)?;
        if !seen.insert(rel_path.clone()) {
            continue;
        }
        let resolved =
            resolve_relative_file(source_path, Path::new(rel_path), root_dir, "input schema")?;
        let bytes = read_limited(&resolved, MAX_MODULE_MANIFEST_BYTES, "input schema")?;
        validate_input_schema_bytes(&bytes, &resolved)?;
        staged.push(StagedInputSchema {
            rel_path: rel_path.clone(),
            source_path: resolved,
            bytes,
        });
    }
    Ok(staged)
}

fn ensure_no_symlink_components(base: &Path, relative: &Path, what: &str) -> Result<()> {
    let mut current = base.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => {
                current.push(segment);
                if let Ok(metadata) = fs::symlink_metadata(&current) {
                    if metadata.file_type().is_symlink() {
                        bail!(
                            "{what} destination {} traverses symbolic link {}",
                            base.join(relative).display(),
                            current.display()
                        );
                    }
                }
            }
            _ => bail!("{what} destination path must be strictly relative"),
        }
    }
    Ok(())
}

fn copy_export_input_schemas(
    manifest_dir: &Path,
    root_dir: &Path,
    staged: &[StagedInputSchema],
) -> Result<()> {
    for schema in staged {
        let rel = Path::new(&schema.rel_path);
        ensure_lexically_inside_root(manifest_dir, rel, root_dir, "input schema")?;
        ensure_no_symlink_components(manifest_dir, rel, "input schema")?;
        let dest = manifest_dir.join(rel);
        if let Ok(existing_canonical) = fs::canonicalize(&dest) {
            if existing_canonical == schema.source_path {
                continue;
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating input schema directory {}", parent.display()))?;
        }
        let parent = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(manifest_dir);
        let canonical_parent = canonical_directory(parent, "input schema directory")?;
        if !canonical_parent.starts_with(root_dir) {
            bail!(
                "input schema destination {} escapes allowed module root {}",
                dest.display(),
                root_dir.display()
            );
        }
        write_module_file_atomically(&dest, &schema.bytes)
            .with_context(|| format!("writing input schema {}", dest.display()))?;
    }
    Ok(())
}

fn ast_output_type_to_contract_type(kind: AstOutputType) -> Option<OutputType> {
    match kind {
        AstOutputType::Text => Some(OutputType::Text),
        AstOutputType::Integer => Some(OutputType::Integer),
        AstOutputType::Boolean => Some(OutputType::Boolean),
        AstOutputType::TextList => Some(OutputType::List),
        AstOutputType::Json => Some(OutputType::Json),
        AstOutputType::None => None,
    }
}

fn derive_output_schema(output: Option<&OutputDeclaration>) -> Result<OutputSchema> {
    let value = match output.map(|decl| decl.kind) {
        Some(AstOutputType::Text) => serde_json::json!({ "type": "text", "encoding": "json" }),
        Some(AstOutputType::Integer) => {
            serde_json::json!({ "type": "integer", "encoding": "json" })
        }
        Some(AstOutputType::Boolean) => {
            serde_json::json!({ "type": "boolean", "encoding": "json" })
        }
        Some(AstOutputType::TextList) => serde_json::json!({
            "type": "list",
            "encoding": "json",
            "items": { "type": "text" }
        }),
        Some(AstOutputType::Json) | Some(AstOutputType::None) | None => {
            serde_json::json!({ "type": "json", "encoding": "json" })
        }
    };
    let schema = serde_json::from_value::<OutputSchema>(value)?;
    validate_output_schema(&schema)?;
    Ok(schema)
}

fn derive_capabilities_and_effects(
    definition: &ReusableProgram,
    registry: &crate::manifest::Registry,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut calls = Vec::new();
    collect_step_invocations(&definition.steps, &mut calls);
    let mut capabilities = BTreeSet::new();
    let mut effects = BTreeSet::new();
    for call in calls {
        if call.direct {
            continue;
        }
        let manifest = registry.resolve_call(call).with_context(|| {
            format!(
                "resolving applet {:?} while deriving module capabilities and effects",
                call.operation
            )
        })?;
        if let Some(contract) = manifest.execution_contract() {
            for capability in contract.capabilities() {
                if !valid_capability_id(capability) {
                    bail!(
                        "applet {:?} declares invalid capability id {capability:?}",
                        manifest.name
                    );
                }
                capabilities.insert(capability.clone());
            }
            for effect in contract.effects() {
                if !valid_capability_id(effect) {
                    bail!(
                        "applet {:?} declares invalid effect id {effect:?}",
                        manifest.name
                    );
                }
                capabilities.insert(effect.clone());
                effects.insert(effect.clone());
            }
        }
    }
    Ok((
        capabilities.into_iter().collect(),
        effects.into_iter().collect(),
    ))
}

fn locate_package_manifest_and_root(dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let direct_manifest = dir.join(MODULE_PACKAGE_MANIFEST_FILE);
    if direct_manifest.is_file() {
        let lock_path = dir.join(MODULE_PACKAGE_LOCK_FILE);
        let parsed: ProgramModulePackageManifest = read_json_file(
            &direct_manifest,
            MAX_MODULE_MANIFEST_BYTES,
            "program module manifest",
        )?
        .0;
        let root_dir = if parsed
            .source
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            dir.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.to_path_buf())
        } else {
            dir.to_path_buf()
        };
        return Ok((root_dir, direct_manifest, lock_path));
    }
    let nested_dir = dir.join(MODULE_PACKAGE_DIR);
    let nested_manifest = nested_dir.join(MODULE_PACKAGE_MANIFEST_FILE);
    if nested_manifest.is_file() {
        let lock_path = nested_dir.join(MODULE_PACKAGE_LOCK_FILE);
        return Ok((dir.to_path_buf(), nested_manifest, lock_path));
    }
    bail!(
        "no {MODULE_PACKAGE_MANIFEST_FILE} found in {} or {}",
        dir.display(),
        nested_dir.display()
    );
}

fn sanitize_module_identifier(name: &str) -> String {
    let last = name.rsplit('.').next().unwrap_or(name);
    let mut slug = String::with_capacity(last.len());
    for byte in last.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            slug.push(byte.to_ascii_lowercase() as char);
        } else {
            slug.push('_');
        }
    }
    let trimmed = slug.trim_matches('_');
    if trimmed.is_empty() || matches!(trimmed, "true" | "false") {
        return "module".into();
    }
    if trimmed.as_bytes()[0].is_ascii_digit() {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

fn take_cli_option_value<'a>(
    arguments: &'a [String],
    index: &mut usize,
    flag: &str,
    what: &str,
) -> Result<&'a str> {
    *index += 1;
    let value = arguments
        .get(*index)
        .ok_or_else(|| anyhow!("{flag} requires {what}"))?;
    if value.is_empty() {
        bail!("{flag} requires a non-empty value for {what}");
    }
    Ok(value.as_str())
}

fn write_cli_json(out: &mut impl Write, value: &serde_json::Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

fn write_module_file_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::ErrorKind;

    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!("refusing to write through symbolic link {}", path.display());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    path.file_name().context("output path must name a file")?;
    let mut temporary_path = None;
    let mut temporary_file = None;
    for attempt in 0..100u32 {
        let candidate = parent.join(format!(
            ".execute-module-{}.{}.tmp",
            std::process::id(),
            attempt
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temporary_path = Some(candidate);
                temporary_file = Some(file);
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("creating temporary module file beside {}", path.display())
                });
            }
        }
    }
    let temporary_path =
        temporary_path.context("could not allocate a unique temporary module file")?;
    let write_result = (|| -> Result<()> {
        let mut file = temporary_file.context("temporary module file was not created")?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary_path, path)
            .with_context(|| format!("atomically replacing {}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    write_result
}

/// Portable (`/`-separated) path from `manifest_dir` to `source_path`, using
/// `..` to climb out of the manifest directory when needed.
fn relative_source_path(manifest_dir: &Path, source_path: &Path) -> Result<String> {
    let manifest_dir = canonical_directory(manifest_dir, "module manifest directory")?;
    let source_path = fs::canonicalize(source_path)
        .with_context(|| format!("resolving program module source {}", source_path.display()))?;
    let base = manifest_dir.components().collect::<Vec<_>>();
    let target = source_path.components().collect::<Vec<_>>();
    let common = base
        .iter()
        .zip(&target)
        .take_while(|(left, right)| left == right)
        .count();
    if common == 0 {
        bail!(
            "program module source {} and manifest directory {} share no root",
            source_path.display(),
            manifest_dir.display()
        );
    }
    let mut parts = vec!["..".to_owned(); base.len() - common];
    for component in &target[common..] {
        match component {
            Component::Normal(value) => parts.push(
                value
                    .to_str()
                    .ok_or_else(|| anyhow!("program module source path is not UTF-8"))?
                    .to_owned(),
            ),
            _ => bail!("program module source path has an unsupported component"),
        }
    }
    Ok(parts.join("/"))
}

fn parse_module_source(source: &str, source_path: &Path) -> Result<Program> {
    let program = crate::parser::parse(source)
        .with_context(|| format!("parsing program module source {}", source_path.display()))?;
    if program.trigger.is_some() {
        bail!("program module source cannot define a service trigger");
    }
    if !program.steps.is_empty() {
        bail!(
            "program module source may contain definitions only; top-level executable statements are not allowed"
        );
    }
    // A module runs as one applet inside its caller. An exit there would have
    // to cross that applet boundary, so it is rejected before any effect.
    for definition in program.definitions.values() {
        if let Some(step) = definition.steps.iter().find(|step| {
            matches!(
                step.kind,
                crate::ast::StepKind::Exit { .. }
                    | crate::ast::StepKind::Fail { .. }
                    | crate::ast::StepKind::Interactive
                    | crate::ast::StepKind::HandOver
                    | crate::ast::StepKind::LaunchDetached { .. }
                    | crate::ast::StepKind::TempScope { .. }
            )
        }) {
            bail!(
                "line {}: program module {} cannot exit, fail, hand over the terminal, or open temporary scopes; return output from the module instead",
                step.line,
                source_path.display()
            );
        }
    }
    Ok(program)
}

fn checkpoint_fingerprint(
    reference: &ProgramModule,
    source_path: &Path,
    source_sha256: &str,
    transitive_fingerprints: &[ModuleFingerprint],
) -> Result<String> {
    let material = serde_json::to_vec(&(
        "program-module-checkpoint-v1",
        reference,
        source_path,
        source_sha256,
        transitive_fingerprints,
    ))?;
    Ok(sha256_hex(&material))
}

struct LoadState {
    root: PathBuf,
    active: Vec<PathBuf>,
    loaded_packages: BTreeMap<PathBuf, LoadedProgramModulePackage>,
    loaded_names: BTreeMap<String, PathBuf>,
    packages: usize,
    total_bytes: usize,
}

fn load_package_inner(
    manifest_path: &Path,
    state: &mut LoadState,
    depth: usize,
    expected_manifest_sha256: Option<&str>,
) -> Result<LoadedProgramModulePackage> {
    if depth >= MAX_PROGRAM_MODULE_DEPTH {
        bail!("program module dependency depth exceeds {MAX_PROGRAM_MODULE_DEPTH}");
    }
    let manifest_path = resolve_inside_root(manifest_path, &state.root, "module manifest")?;
    if state.active.contains(&manifest_path) {
        let cycle = state
            .active
            .iter()
            .chain(std::iter::once(&manifest_path))
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        bail!("program module dependency cycle: {cycle}");
    }
    if let Some(loaded) = state.loaded_packages.get(&manifest_path) {
        return Ok(loaded.clone());
    }
    state.packages += 1;
    if state.packages > MAX_PROGRAM_MODULE_PACKAGES {
        bail!("program module dependency graph exceeds {MAX_PROGRAM_MODULE_PACKAGES} packages");
    }
    state.active.push(manifest_path.clone());
    let result = (|| {
        let manifest_bytes = read_limited(
            &manifest_path,
            MAX_MODULE_MANIFEST_BYTES,
            "program module manifest",
        )?;
        let manifest_sha256 = sha256_hex(&manifest_bytes);
        if let Some(pinned) = expected_manifest_sha256 {
            if !pinned.eq_ignore_ascii_case(&manifest_sha256) {
                bail!(
                    "program module package manifest {} hash mismatch: pinned package_manifest_sha256 {pinned} does not match actual {manifest_sha256}",
                    manifest_path.display()
                );
            }
        }
        let manifest: ProgramModulePackageManifest = serde_json::from_slice(&manifest_bytes)
            .with_context(|| {
                format!(
                    "decoding program module manifest {}",
                    manifest_path.display()
                )
            })?;
        charge_bytes(state, manifest_bytes.len())?;
        validate_package_manifest(&manifest)?;
        if let Some(previous) = state.loaded_names.get(&manifest.name) {
            if previous != &manifest_path {
                bail!(
                    "two different module manifests use the package name {:?}",
                    manifest.name
                );
            }
        } else {
            state
                .loaded_names
                .insert(manifest.name.clone(), manifest_path.clone());
        }

        let source_path = resolve_relative_file(
            &manifest_path,
            &manifest.source,
            &state.root,
            "program source",
        )?;
        let source_bytes = read_limited(
            &source_path,
            MAX_PROGRAM_MODULE_GRAPH_BYTES,
            "program source",
        )?;
        charge_bytes(state, source_bytes.len())?;
        let source_sha256 = sha256_hex(&source_bytes);
        if !source_sha256.eq_ignore_ascii_case(&manifest.source_sha256) {
            bail!(
                "program source SHA-256 mismatch for {}: expected {}, found {}",
                source_path.display(),
                manifest.source_sha256,
                source_sha256
            );
        }
        let source = std::str::from_utf8(&source_bytes)
            .with_context(|| format!("program source {} is not UTF-8", source_path.display()))?;
        let program = crate::parser::parse(source)
            .with_context(|| format!("parsing program module source {}", source_path.display()))?;
        match manifest.interface_version {
            PROGRAM_MODULE_INTERFACE_VERSION => {
                if program.trigger.is_some() {
                    bail!("finite program module source cannot define a service trigger");
                }
                if !program.steps.is_empty() {
                    bail!(
                        "finite program module source may contain definitions only; top-level executable statements are not allowed"
                    );
                }
            }
            PROGRAM_MODULE_SERVICE_INTERFACE_VERSION => {
                validate_service_source(&program, &source_path.display().to_string(), None)?;
            }
            version => bail!("unsupported program module interface version {version}"),
        }
        let mut input_schemas = BTreeMap::new();
        for (export_name, export) in &manifest.exports {
            validate_export_declaration(export_name, export, &manifest)?;
            validate_output_schema(&export.output)?;
            match (manifest.interface_version, export.lifecycle) {
                (PROGRAM_MODULE_INTERFACE_VERSION, ModuleLifecycle::OneShot) => {
                    let definition = program.definitions.get(&export.entry).ok_or_else(|| {
                        anyhow!(
                            "program module {:?} does not define exported entry {:?}",
                            manifest.name,
                            export.entry
                        )
                    })?;
                    validate_export_inputs(export_name, &export.inputs, &definition.inputs)?;
                }
                (
                    PROGRAM_MODULE_SERVICE_INTERFACE_VERSION,
                    lifecycle @ (ModuleLifecycle::Schedule | ModuleLifecycle::Listener),
                ) => {
                    validate_service_source(&program, export_name, Some(lifecycle))?;
                    if export.entry != PROGRAM_MODULE_SERVICE_ROOT_ENTRY {
                        bail!(
                            "program module service export {export_name:?} must select reserved root entry {:?}",
                            PROGRAM_MODULE_SERVICE_ROOT_ENTRY
                        );
                    }
                    validate_export_inputs(export_name, &export.inputs, &program.inputs)?;
                    validate_service_ports(
                        export_name,
                        &program.inputs,
                        &export.output,
                        export.result_envelope,
                        export.ports.as_ref(),
                    )?;
                }
                _ => bail!(
                    "program module export {export_name:?} lifecycle does not match package interface version {}",
                    manifest.interface_version
                ),
            }
            for input in &export.inputs {
                let Some(schema_path) = &input.schema_path else {
                    continue;
                };
                if input_schemas.contains_key(schema_path) {
                    continue;
                }
                let schema_file = resolve_relative_file(
                    &manifest_path,
                    Path::new(schema_path),
                    &state.root,
                    "input schema",
                )?;
                let schema_bytes =
                    read_limited(&schema_file, MAX_MODULE_MANIFEST_BYTES, "input schema")?;
                charge_bytes(state, schema_bytes.len())?;
                let parsed = validate_input_schema_bytes(&schema_bytes, &schema_file)?;
                input_schemas.insert(schema_path.clone(), parsed);
            }
        }

        let mut dependencies = BTreeMap::new();
        for (alias, dependency) in &manifest.dependencies {
            validate_dependency(alias, dependency)?;
            let child_path = resolve_relative_file(
                &manifest_path,
                &dependency.manifest,
                &state.root,
                "dependency manifest",
            )?;
            let child = load_package_inner(
                &child_path,
                state,
                depth + 1,
                Some(&dependency.manifest_sha256),
            )
            .with_context(|| format!("loading program module dependency {alias:?}"))?;
            if !child
                .source_sha256
                .eq_ignore_ascii_case(&dependency.source_sha256)
            {
                bail!(
                    "dependency {alias:?} source SHA-256 mismatch: expected {}, found {}",
                    dependency.source_sha256,
                    child.source_sha256
                );
            }
            if !child
                .manifest_sha256
                .eq_ignore_ascii_case(&dependency.manifest_sha256)
            {
                bail!(
                    "dependency {alias:?} manifest SHA-256 mismatch: expected {}, found {}",
                    dependency.manifest_sha256,
                    child.manifest_sha256
                );
            }
            if !version_requirement_matches(&dependency.version, &child.manifest.version)? {
                bail!(
                    "dependency {alias:?} requires version {:?}, found {}",
                    dependency.version,
                    child.manifest.version
                );
            }
            if !(dependency.interface_min..dependency.interface_max_exclusive)
                .contains(&child.manifest.interface_version)
            {
                bail!(
                    "dependency {alias:?} requires interface version in {}..{}, found {}",
                    dependency.interface_min,
                    dependency.interface_max_exclusive,
                    child.manifest.interface_version
                );
            }
            dependencies.insert(alias.clone(), Arc::new(child));
        }

        let mut fingerprints = vec![ModuleFingerprint {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            interface_version: manifest.interface_version,
            manifest_sha256: manifest_sha256.clone(),
            source_sha256: source_sha256.clone(),
        }];
        for dependency in dependencies.values() {
            fingerprints.extend(dependency.fingerprints.iter().cloned());
        }
        fingerprints.sort_by(|left, right| left.name.cmp(&right.name));
        fingerprints.dedup_by(|left, right| left.name == right.name);

        Ok(LoadedProgramModulePackage {
            manifest_path: manifest_path.clone(),
            manifest_sha256,
            source_path,
            source_sha256,
            manifest,
            program: Arc::new(program),
            dependencies,
            expanded_bytes: 0,
            fingerprints,
            input_schemas,
        })
    })();
    state.active.pop();
    if let Ok(loaded) = &result {
        state.loaded_packages.insert(manifest_path, loaded.clone());
    }
    result
}

fn validate_package_manifest(manifest: &ProgramModulePackageManifest) -> Result<()> {
    if manifest.format_version != PROGRAM_MODULE_PACKAGE_FORMAT {
        bail!(
            "unsupported program module package format {}; supported format is {}",
            manifest.format_version,
            PROGRAM_MODULE_PACKAGE_FORMAT
        );
    }
    if !valid_package_name(&manifest.name) {
        bail!("invalid program module package name {:?}", manifest.name);
    }
    parse_semver(&manifest.version)?;
    if !supports_program_module_interface(manifest.interface_version) {
        bail!(
            "unsupported program module interface version {}; supported versions are {} and {}",
            manifest.interface_version,
            PROGRAM_MODULE_INTERFACE_VERSION,
            PROGRAM_MODULE_SERVICE_INTERFACE_VERSION
        );
    }
    if !is_relative_module_path(&manifest.source) {
        bail!("program module source must be a nonempty relative path");
    }
    validate_sha256(&manifest.source_sha256, "source_sha256")?;
    if manifest.exports.is_empty() {
        bail!("program module package must declare at least one export");
    }
    if supports_program_module_service_interface(manifest.interface_version)
        && manifest.exports.len() != 1
    {
        bail!("program module service package must declare exactly one root export");
    }
    Ok(())
}

fn validate_export_declaration(
    name: &str,
    export: &ProgramModuleExport,
    package: &ProgramModulePackageManifest,
) -> Result<()> {
    if !valid_identifier(name) || !valid_identifier(&export.entry) {
        bail!("program module export names and entries must be identifiers");
    }
    if export.interface_version != package.interface_version {
        bail!(
            "program module export {name:?} interface version {} does not match package version {}",
            export.interface_version,
            package.interface_version
        );
    }
    match (package.interface_version, export.lifecycle) {
        (PROGRAM_MODULE_INTERFACE_VERSION, ModuleLifecycle::OneShot)
        | (
            PROGRAM_MODULE_SERVICE_INTERFACE_VERSION,
            ModuleLifecycle::Schedule | ModuleLifecycle::Listener,
        ) => {}
        (PROGRAM_MODULE_INTERFACE_VERSION, lifecycle) => bail!(
            "program module export {name:?} uses unsupported {:?} lifecycle for finite interface version 1",
            lifecycle
        ),
        (PROGRAM_MODULE_SERVICE_INTERFACE_VERSION, lifecycle) => bail!(
            "program module export {name:?} uses unsupported {:?} lifecycle for service interface version 2",
            lifecycle
        ),
        (version, _) => bail!("unsupported program module interface version {version}"),
    }
    if let Some(ports) = &export.ports {
        ports
            .validate()
            .context("invalid program module export ports")?;
    }
    let mut input_names = BTreeSet::new();
    for input in &export.inputs {
        if !valid_identifier(&input.name) || !input_names.insert(&input.name) {
            bail!(
                "program module export {name:?} has an invalid or duplicate input name {:?}",
                input.name
            );
        }
        if let Some(schema_path) = &input.schema_path {
            if input.kind != ProgramModuleInputType::Json {
                bail!(
                    "program module export {name:?} input {:?} declares schema_path, which applies only to json inputs",
                    input.name
                );
            }
            validate_input_schema_path(name, &input.name, schema_path)?;
        }
    }
    let mut capabilities = BTreeSet::new();
    for capability in &export.capabilities {
        if !valid_capability_id(capability) || !capabilities.insert(capability.clone()) {
            bail!(
                "program module export {name:?} has an invalid or duplicate capability {capability:?}"
            );
        }
    }
    let effects = export.effects.iter().collect::<BTreeSet<_>>();
    if effects.len() != export.effects.len()
        || export
            .effects
            .iter()
            .any(|effect| !valid_capability_id(effect) || !capabilities.contains(effect))
    {
        bail!(
            "program module export {name:?} effects must be unique and included in its capabilities"
        );
    }
    let mut statuses = BTreeSet::new();
    let mut outcome_names = BTreeSet::new();
    let mut has_success = export.outcomes.is_empty();
    for outcome in &export.outcomes {
        if !statuses.insert(outcome.status)
            || !valid_outcome_name(&outcome.name)
            || !outcome_names.insert(&outcome.name)
        {
            bail!("program module export {name:?} has duplicate or invalid outcome declarations");
        }
        has_success |= outcome.kind == OutcomeKind::Success;
    }
    if !has_success {
        bail!("program module export {name:?} must declare a success outcome");
    }
    if export.result_envelope && export.output.kind == OutputType::Bytes {
        bail!("program module export {name:?} result_envelope requires a typed non-bytes output");
    }
    Ok(())
}

fn validate_export_inputs(
    export_name: &str,
    expected: &[ProgramModuleInput],
    source_inputs: &[InputDeclaration],
) -> Result<()> {
    if expected.len() != source_inputs.len() {
        bail!(
            "program module export {export_name:?} declares {} inputs, source entry declares {}",
            expected.len(),
            source_inputs.len()
        );
    }
    let source_input_count = source_inputs.len();
    let source_inputs = source_inputs
        .iter()
        .map(|input| (input.name.as_str(), input))
        .collect::<BTreeMap<_, _>>();
    if source_inputs.len() != source_input_count {
        bail!("program module entry {export_name:?} declares duplicate source inputs");
    }
    for contract in expected {
        let Some(source) = source_inputs.get(contract.name.as_str()) else {
            bail!(
                "program module export {export_name:?} declares input {:?} missing from source entry",
                contract.name
            );
        };
        if InputType::from(contract.kind) != source.kind
            || contract.required != source.default.is_none()
            || contract.schema_path != source.schema_path
        {
            bail!(
                "program module export {export_name:?} input {:?} does not match its source declaration",
                contract.name
            );
        }
    }
    Ok(())
}

fn validate_service_source(
    program: &Program,
    label: &str,
    lifecycle: Option<ModuleLifecycle>,
) -> Result<()> {
    crate::inputs::validate(&program.inputs)
        .with_context(|| format!("validating program module service inputs in {label}"))?;
    match (&program.trigger, lifecycle) {
        (Some(Trigger::Every { .. }), Some(ModuleLifecycle::Listener))
        | (Some(Trigger::Cron { .. }), Some(ModuleLifecycle::Listener)) => {
            bail!("listener program module export {label:?} requires a `listen to` trigger")
        }
        (Some(Trigger::Listen { .. }), Some(ModuleLifecycle::Schedule)) => {
            bail!("scheduled program module export {label:?} requires an `every` or `cron` trigger")
        }
        (Some(Trigger::Every { interval_ms, .. }), _) if *interval_ms > 0 => {}
        (Some(Trigger::Every { .. }), _) => {
            bail!("program module schedule interval must be positive")
        }
        (Some(Trigger::Cron { expression, line }), _) => {
            crate::schedule::CronSchedule::parse(expression)
                .with_context(|| format!("program module schedule trigger at line {line}"))?;
        }
        (Some(Trigger::Listen { source, .. }), _) => {
            if !matches!(source, crate::ast::ListenSource::Applet(_)) {
                bail!("program module listeners cannot read ambient stdin");
            }
        }
        (None, _) => bail!("program module service requires a schedule or applet-listener trigger"),
    }
    Ok(())
}

/// Resolve the trigger producer only after a package-local registry has been
/// constructed. A persistent module may own one external native command
/// producer; other backends have different input and lifetime protocols.
pub(crate) fn validate_program_module_listener_source(
    program: &Program,
    registry: &crate::manifest::Registry,
) -> Result<()> {
    let Some(Trigger::Listen {
        source: crate::ast::ListenSource::Applet(call),
        ..
    }) = &program.trigger
    else {
        if matches!(
            &program.trigger,
            Some(Trigger::Listen {
                source: crate::ast::ListenSource::Stdin,
                ..
            })
        ) {
            bail!("program module listeners cannot read ambient stdin");
        }
        return Ok(());
    };
    if call.direct {
        bail!("program module listener source must name a registered native command applet");
    }
    let manifest = registry
        .resolve_call(call)
        .context("resolving program module listener source in its package scope")?;
    if manifest.execution_backend() != AppletBackend::Command || manifest.builtin.is_some() {
        bail!(
            "program module listener source {:?} must be an external native command applet; remote, worker, builtin, and program-module sources are unsupported",
            manifest.name
        );
    }
    Ok(())
}

fn validate_service_ports(
    name: &str,
    inputs: &[InputDeclaration],
    output: &OutputSchema,
    result_envelope: bool,
    ports: Option<&AppletPorts>,
) -> Result<()> {
    let ports = ports.ok_or_else(|| {
        anyhow!("program module service {name:?} requires typed input and event ports")
    })?;
    if !ports.outputs.is_empty() {
        bail!("program module service {name:?} does not support stdout output ports");
    }
    if ports.events.len() != 1 {
        bail!("program module service {name:?} must declare exactly one event port");
    }
    if ports.inputs.len() != inputs.len() {
        bail!(
            "program module service {name:?} must declare one Single input port for each of its {} startup inputs",
            inputs.len()
        );
    }
    for declaration in inputs {
        if declaration.source.is_some() {
            bail!(
                "program module service {name:?} input {:?} must be supplied as a startup port value",
                declaration.name
            );
        }
        let port = ports.inputs.get(&declaration.name).ok_or_else(|| {
            anyhow!(
                "program module service {name:?} has no input port for {:?}",
                declaration.name
            )
        })?;
        if port.delivery != PortDelivery::Single {
            bail!(
                "program module service {name:?} startup input {:?} must use single delivery",
                declaration.name
            );
        }
        if !port_schema_accepts_input(&port.schema, declaration.kind) {
            bail!(
                "program module service {name:?} input port {:?} is incompatible with its source declaration",
                declaration.name
            );
        }
    }
    let (event_name, event) = ports
        .events
        .iter()
        .next()
        .expect("exactly one event checked");
    let expected = decoded_event_schema(output, result_envelope)?;
    if event.schema != expected {
        bail!(
            "program module service {name:?} event port {event_name:?} schema must match its decoded handler output"
        );
    }
    Ok(())
}

fn port_schema_accepts_input(schema: &ValueSchema, input: InputType) -> bool {
    if input == InputType::Never {
        return true;
    }
    port_schema_accepts_input_with_usize_max(schema, input, usize::MAX as u64)
}

fn port_schema_accepts_input_with_usize_max(
    schema: &ValueSchema,
    input: InputType,
    usize_max: u64,
) -> bool {
    if schema.nullable {
        return input == InputType::Json && schema.kind != OutputType::Bytes;
    }
    match input {
        InputType::Never => true,
        InputType::Text | InputType::Path | InputType::File | InputType::Directory => {
            matches!(schema.kind, OutputType::Text | OutputType::Path)
        }
        InputType::Integer => schema.kind == OutputType::Integer,
        InputType::UnsignedInteger => {
            schema.kind == OutputType::UnsignedInteger || schema.kind == OutputType::Usize
        }
        InputType::Usize => {
            schema.kind == OutputType::Usize
                || (schema.kind == OutputType::UnsignedInteger && usize_max == u64::MAX)
        }
        InputType::Boolean => schema.kind == OutputType::Boolean,
        // Byte captures are never program inputs.
        InputType::Bytes => false,
        InputType::TextList => {
            schema.kind == OutputType::List
                && schema.items.as_deref().is_some_and(|item| {
                    !item.nullable && matches!(item.kind, OutputType::Text | OutputType::Path)
                })
        }
        InputType::IntegerList => {
            schema.kind == OutputType::List
                && schema
                    .items
                    .as_deref()
                    .is_some_and(|item| !item.nullable && item.kind == OutputType::Integer)
        }
        InputType::UnsignedIntegerList => {
            schema.kind == OutputType::List
                && schema.items.as_deref().is_some_and(|item| {
                    !item.nullable
                        && matches!(item.kind, OutputType::UnsignedInteger | OutputType::Usize)
                })
        }
        InputType::UsizeList => {
            schema.kind == OutputType::List
                && schema.items.as_deref().is_some_and(|item| {
                    !item.nullable
                        && (item.kind == OutputType::Usize
                            || (item.kind == OutputType::UnsignedInteger && usize_max == u64::MAX))
                })
        }
        InputType::JsonList => {
            schema.kind == OutputType::List
                && schema
                    .items
                    .as_deref()
                    .is_some_and(|item| item.kind == OutputType::Json)
        }
        InputType::Json => schema.kind != OutputType::Bytes,
    }
}

fn decoded_event_schema(output: &OutputSchema, result_envelope: bool) -> Result<ValueSchema> {
    if output.kind == OutputType::Bytes {
        bail!("program module service event output cannot contain raw bytes");
    }
    let value_schema = ValueSchema {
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
    };
    if !result_envelope {
        return Ok(value_schema);
    }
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
    Ok(ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Record,
        nullable: false,
        items: None,
        fields: BTreeMap::from([
            (
                "value".into(),
                ValueSchema {
                    min_items: None,
                    nullable: true,
                    ..value_schema
                },
            ),
            ("outcome".into(), text_schema()),
            ("kind".into(), text_schema()),
            ("effect_certainty".into(), text_schema()),
            ("status".into(), integer_schema),
        ]),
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

fn validate_output_schema(output: &OutputSchema) -> Result<()> {
    output
        .validate()
        .context("invalid program module output schema")?;
    if output.kind == OutputType::Bytes && output.encoding != crate::contracts::OutputEncoding::Raw
    {
        bail!("program module bytes output requires raw encoding");
    }
    Ok(())
}

fn validate_dependency(alias: &str, dependency: &ProgramModuleDependency) -> Result<()> {
    if !valid_identifier(alias) {
        bail!("program module dependency alias {alias:?} must be an identifier");
    }
    if !is_relative_module_path(&dependency.manifest) {
        bail!("program module dependency manifest must be a nonempty relative path");
    }
    validate_sha256(&dependency.source_sha256, "dependency source_sha256")?;
    validate_sha256(&dependency.manifest_sha256, "dependency manifest_sha256")?;
    let (operator, version) = parse_version_requirement(&dependency.version)?;
    let _ = (operator, version);
    if dependency.interface_min >= dependency.interface_max_exclusive {
        bail!("module interface range must have a lower bound below its exclusive upper bound");
    }
    Ok(())
}

fn verify_lock(
    lock_path: &Path,
    root: &Path,
    loaded: &LoadedProgramModulePackage,
    expected_lock_sha256: Option<&str>,
) -> Result<()> {
    let lock_path = resolve_inside_root(lock_path, root, "program module lock")?;
    let lock_bytes = read_limited(&lock_path, MAX_MODULE_MANIFEST_BYTES, "program module lock")?;
    if let Some(pinned) = expected_lock_sha256 {
        let actual = sha256_hex(&lock_bytes);
        if !pinned.eq_ignore_ascii_case(&actual) {
            bail!(
                "program module package lock {} hash mismatch: pinned package_lock_sha256 {pinned} does not match actual {actual}",
                lock_path.display()
            );
        }
    }
    let lock: ProgramModuleLock = serde_json::from_slice(&lock_bytes)
        .with_context(|| format!("decoding program module lock {}", lock_path.display()))?;
    if lock.lock_version != PROGRAM_MODULE_LOCK_FORMAT {
        bail!(
            "unsupported program module lock version {}; supported version is {}",
            lock.lock_version,
            PROGRAM_MODULE_LOCK_FORMAT
        );
    }
    if lock.root != loaded.manifest.name {
        bail!(
            "program module lock root does not match package {:?}",
            loaded.manifest.name
        );
    }
    let expected = loaded.lock_snapshot(root)?;
    if lock.packages != expected.packages {
        bail!(
            "program module lock does not match the resolved local package graph; regenerate it explicitly"
        );
    }
    Ok(())
}

fn resolve_relative_file(
    manifest_path: &Path,
    relative: &Path,
    root: &Path,
    what: &str,
) -> Result<PathBuf> {
    if !is_relative_module_path(relative) {
        bail!("{what} path must be relative to its declaring manifest");
    }
    let parent = manifest_path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", manifest_path.display()))?;
    if !is_manifest_relative_path(relative) {
        // Allow sibling-relative `..` references only when every lexical step
        // remains inside `root` so escape attempts fail closed before any
        // filesystem canonicalization.
        ensure_lexically_inside_root(parent, relative, root, what)?;
    }
    resolve_inside_root(&parent.join(relative), root, what)
}

fn ensure_lexically_inside_root(
    parent: &Path,
    relative: &Path,
    root: &Path,
    what: &str,
) -> Result<()> {
    if !parent.starts_with(root) {
        bail!(
            "{what} base {} is outside allowed module root {}",
            parent.display(),
            root.display()
        );
    }
    let mut current = parent.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => current.push(segment),
            Component::ParentDir => {
                if current == root || !current.pop() || !current.starts_with(root) {
                    bail!(
                        "{what} {} escapes allowed module root {}",
                        relative.display(),
                        root.display()
                    );
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                bail!("{what} path must be relative to its declaring manifest");
            }
        }
    }
    Ok(())
}

fn resolve_inside_root(path: &Path, root: &Path, what: &str) -> Result<PathBuf> {
    // A symlinked module file would resolve its content outside the trusted
    // root while keeping a trusted-looking name; refuse the link itself.
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "{what} {} is a symbolic link; pass the real path",
            path.display()
        );
    }
    let canonical =
        fs::canonicalize(path).with_context(|| format!("resolving {what} {}", path.display()))?;
    if !canonical.starts_with(root) {
        bail!(
            "{what} {} resolves outside allowed module root {}",
            path.display(),
            root.display()
        );
    }
    let metadata = fs::symlink_metadata(&canonical)
        .with_context(|| format!("reading {what} metadata {}", canonical.display()))?;
    crate::security::verify_trusted_metadata(
        &canonical,
        &metadata,
        crate::security::TrustedInputKind::File,
        what,
    )?;
    // The file's ancestors must pass the gate too: a writable parent lets an
    // attacker replace the verified file before it is read.
    crate::security::verify_trusted_ancestors(&canonical, what)?;
    Ok(canonical)
}

/// Whether `path` is a non-empty relative path with no prefix, root, or NUL
/// byte. Parent segments (`..`) are still accepted here so callers can perform
/// lexical containment checks against the declaring manifest's module root.
fn is_relative_module_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && !path.as_os_str().as_encoded_bytes().contains(&0)
        && !path
            .components()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
}

/// Whether `path` is strictly downward-relative to its declaring manifest:
/// non-empty, non-absolute, and free of `Prefix`, `RootDir`, and `ParentDir`
/// (`..`) components.
fn is_manifest_relative_path(path: &Path) -> bool {
    is_relative_module_path(path)
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

fn canonical_directory(path: &Path, what: &str) -> Result<PathBuf> {
    let canonical =
        fs::canonicalize(path).with_context(|| format!("resolving {what} {}", path.display()))?;
    // The canonical target is the trust boundary: a symlinked root is
    // resolved first, then ownership and writability are verified there.
    crate::security::verify_trusted_input_dir(&canonical, what)?;
    if !canonical.is_dir() {
        bail!("{what} {} is not a directory", canonical.display());
    }
    Ok(canonical)
}

/// Common top-level personal/container folders directly beneath `$HOME` that
/// are too wide to act as an implicit program-module trust root.
const BROAD_HOME_SUBDIRS: &[&str] = &[
    "code",
    "desktop",
    "dev",
    "documents",
    "downloads",
    "library",
    "music",
    "pictures",
    "projects",
    "public",
    "repos",
    "src",
    "templates",
    "videos",
    "work",
    "workspace",
];

/// Reject a module root that would silently trust the whole filesystem, a
/// top-level directory, a temporary directory, the user's home directory, or
/// a broad personal/projects folder directly beneath it. A catalog or
/// single-file manifest selector placed there makes the selector file's parent
/// directory the module root, so a module path could reach anywhere beneath
/// it. Use a dedicated manifest directory so program module files stay
/// confined. Unresolvable paths are left for the loader's canonicalization to
/// report.
fn reject_overly_broad_module_root(allowed_root: &Path) -> Result<()> {
    let Ok(root) = fs::canonicalize(allowed_root) else {
        return Ok(());
    };
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .map(|home| fs::canonicalize(&home).unwrap_or(home));
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    reject_overly_broad_module_root_with(&root, home.as_deref(), &temp)
}

fn reject_overly_broad_module_root_with(
    root: &Path,
    home: Option<&Path>,
    temp_dir: &Path,
) -> Result<()> {
    let normal_count = root
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    if normal_count == 0 {
        bail!(
            "module root {} is the filesystem root; use a dedicated manifest directory so program module files stay confined",
            root.display()
        );
    }
    if normal_count == 1 {
        bail!(
            "module root {} is a top-level directory; use a dedicated manifest directory so program module files stay confined",
            root.display()
        );
    }
    if root == temp_dir || (cfg!(unix) && root == Path::new("/var/tmp")) {
        bail!(
            "module root {} is a temporary directory; use a dedicated manifest directory so program module files stay confined",
            root.display()
        );
    }
    if let Some(home) = home {
        if root == home {
            bail!(
                "module root {} is the home directory; use a dedicated manifest directory so program module files stay confined",
                root.display()
            );
        }
        if home.parent().is_some_and(|parent| root == parent) {
            bail!(
                "module root {} is the home parent directory; use a dedicated manifest directory so program module files stay confined",
                root.display()
            );
        }
        if root.parent() == Some(home) {
            if let Some(name) = root.file_name().and_then(|name| name.to_str()) {
                let lower = name.to_ascii_lowercase();
                if BROAD_HOME_SUBDIRS.contains(&lower.as_str()) {
                    bail!(
                        "module root {} is a broad home subdirectory; use a dedicated manifest directory so program module files stay confined",
                        root.display()
                    );
                }
            }
        }
    }
    Ok(())
}

fn read_json_file<T: for<'de> Deserialize<'de>>(
    path: &Path,
    maximum: usize,
    what: &str,
) -> Result<(T, Vec<u8>)> {
    let bytes = read_limited(path, maximum, what)?;
    let value = serde_json::from_slice(&bytes)
        .with_context(|| format!("decoding {what} {}", path.display()))?;
    Ok((value, bytes))
}

fn read_limited(path: &Path, maximum: usize, what: &str) -> Result<Vec<u8>> {
    // Open without following a trailing link so a file swapped for a symlink
    // after `resolve_inside_root` cannot redirect this read outside the
    // trusted root; the opened file itself must be a regular file.
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(any(unix, windows)))]
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "{what} {} is a symbolic link; pass the real path",
            path.display()
        );
    }
    let file = options
        .open(path)
        .with_context(|| format!("reading {what} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("reading {what} metadata {}", path.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!("{what} {} is not a regular file", path.display());
    }
    // Re-verify ownership, mode, links and ACLs on the opened descriptor so
    // a file swapped between the path-side check and this open fails closed.
    crate::security::verify_trusted_fd(
        path,
        &file,
        &metadata,
        crate::security::TrustedInputKind::File,
        what,
    )?;
    #[cfg(windows)]
    if crate::platform::windows::is_reparse(&metadata) {
        bail!(
            "{what} {} is a reparse point; pass the real path",
            path.display()
        );
    }
    if metadata.len() > maximum as u64 {
        bail!("{what} {} exceeds {maximum} bytes", path.display());
    }
    use std::io::Read as _;
    let mut bytes = Vec::new();
    file.take(maximum as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {what} {}", path.display()))?;
    if bytes.len() > maximum {
        bail!("{what} {} exceeds {maximum} bytes", path.display());
    }
    Ok(bytes)
}

fn charge_bytes(state: &mut LoadState, amount: usize) -> Result<()> {
    state.total_bytes = state
        .total_bytes
        .checked_add(amount)
        .ok_or_else(|| anyhow!("program module package graph size overflow"))?;
    if state.total_bytes > MAX_PROGRAM_MODULE_GRAPH_BYTES {
        bail!("program module package graph exceeds {MAX_PROGRAM_MODULE_GRAPH_BYTES} bytes");
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn validate_sha256(value: &str, description: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{description} must be a 64-character SHA-256 hex digest");
    }
    Ok(())
}

fn valid_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !matches!(value, "true" | "false")
}

fn valid_package_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && value
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
}

fn valid_capability_id(value: &str) -> bool {
    let mut segments = value.split('.');
    let first = segments.next().unwrap_or_default();
    if first.is_empty()
        || !first.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        return false;
    }
    let mut has_namespace = false;
    for segment in segments {
        has_namespace = true;
        if segment.is_empty()
            || !segment.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            })
        {
            return false;
        }
    }
    has_namespace
}

fn valid_outcome_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<PrereleaseIdentifier>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrereleaseIdentifier {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => self.prerelease.cmp(&other.prerelease),
                },
            )
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PrereleaseIdentifier {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        use PrereleaseIdentifier::{AlphaNumeric, Numeric};
        match (self, other) {
            (Numeric(left), Numeric(right)) => left.cmp(right),
            (Numeric(_), AlphaNumeric(_)) => Ordering::Less,
            (AlphaNumeric(_), Numeric(_)) => Ordering::Greater,
            (AlphaNumeric(left), AlphaNumeric(right)) => left.cmp(right),
        }
    }
}

impl PartialOrd for PrereleaseIdentifier {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(value: &str) -> Result<SemVer> {
    let (without_build, build) = value
        .split_once('+')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    if let Some(build) = build {
        validate_identifiers(build, false)
            .with_context(|| format!("invalid SemVer build metadata {value:?}"))?;
    }
    let (core, prerelease) = without_build
        .split_once('-')
        .map_or((without_build, None), |(a, b)| (a, Some(b)));
    let mut core_parts = core.split('.');
    let major = parse_semver_number(core_parts.next(), "major", value)?;
    let minor = parse_semver_number(core_parts.next(), "minor", value)?;
    let patch = parse_semver_number(core_parts.next(), "patch", value)?;
    if core_parts.next().is_some() {
        bail!("invalid SemVer version {value:?}");
    }
    let prerelease = match prerelease {
        None => Vec::new(),
        Some(text) => {
            if text.is_empty() {
                bail!("invalid SemVer prerelease in {value:?}");
            }
            text.split('.')
                .map(|part| {
                    if part.is_empty()
                        || !part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    {
                        bail!("invalid SemVer prerelease in {value:?}");
                    }
                    if part.bytes().all(|byte| byte.is_ascii_digit()) {
                        if part.len() > 1 && part.starts_with('0') {
                            bail!("numeric SemVer prerelease identifiers cannot have leading zeroes: {value:?}");
                        }
                        Ok(PrereleaseIdentifier::Numeric(part.parse().with_context(|| format!("invalid SemVer prerelease number in {value:?}"))?))
                    } else {
                        Ok(PrereleaseIdentifier::AlphaNumeric(part.to_owned()))
                    }
                })
                .collect::<Result<Vec<_>>>()?
        }
    };
    Ok(SemVer {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn parse_semver_number(value: Option<&str>, part: &str, full: &str) -> Result<u64> {
    let value =
        value.ok_or_else(|| anyhow!("SemVer version must include major.minor.patch: {full:?}"))?;
    if value.is_empty()
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("invalid SemVer {part} component in {full:?}");
    }
    value
        .parse()
        .with_context(|| format!("SemVer {part} component is too large in {full:?}"))
}

fn validate_identifiers(value: &str, no_leading_zero: bool) -> Result<()> {
    if value.is_empty() {
        bail!("SemVer identifiers cannot be empty");
    }
    for part in value.split('.') {
        if part.is_empty()
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || (no_leading_zero
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && part.len() > 1
                && part.starts_with('0'))
        {
            bail!("invalid SemVer identifier {part:?}");
        }
    }
    Ok(())
}

fn parse_version_requirement(value: &str) -> Result<(bool, SemVer)> {
    let (caret, version) = match value.strip_prefix('^') {
        Some(version) => (true, version),
        None => (false, value.strip_prefix('=').unwrap_or(value)),
    };
    if version.is_empty() || version.contains(' ') || version.contains(',') {
        bail!(
            "unsupported SemVer requirement {value:?}; use an exact version or a caret range such as ^1.2.3"
        );
    }
    Ok((caret, parse_semver(version)?))
}

fn version_requirement_matches(requirement: &str, candidate: &str) -> Result<bool> {
    let (caret, lower) = parse_version_requirement(requirement)?;
    let candidate = parse_semver(candidate)?;
    if !caret {
        return Ok(candidate == lower);
    }
    if candidate < lower {
        return Ok(false);
    }
    // SemVer range matching excludes prereleases unless the range explicitly
    // names a prerelease with the same major/minor/patch tuple.
    if !candidate.prerelease.is_empty()
        && (lower.prerelease.is_empty()
            || (candidate.major, candidate.minor, candidate.patch)
                != (lower.major, lower.minor, lower.patch))
    {
        return Ok(false);
    }
    let upper = if lower.major > 0 {
        lower.major.checked_add(1).map(|major| SemVer {
            major,
            minor: 0,
            patch: 0,
            prerelease: Vec::new(),
        })
    } else if lower.minor > 0 {
        lower.minor.checked_add(1).map(|minor| SemVer {
            major: 0,
            minor,
            patch: 0,
            prerelease: Vec::new(),
        })
    } else {
        lower.patch.checked_add(1).map(|patch| SemVer {
            major: 0,
            minor: 0,
            patch,
            prerelease: Vec::new(),
        })
    };
    Ok(upper.is_none_or(|upper| candidate < upper))
}

// Applet package index, offline core (#331). Nothing here fetches from the
// network, and every write lands inside a directory the caller passed in.

/// Index document format. Parsing is strict, as for `program.modules.json`:
/// unknown fields are refused.
pub const APPLET_INDEX_FORMAT: u32 = 1;
/// The package manifest every applet package lists at its root. It is the
/// program module package manifest that `load_program_module_package` parses,
/// so the capability review reuses that loader's export validation.
pub const APPLET_PACKAGE_MANIFEST_FILE: &str = "program.modules.json";
/// Supported detached signature algorithm for offline applet index packages.
pub const APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256: &str = "hmac-sha256";
const MAX_APPLET_INDEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_APPLET_INDEX_PACKAGES: usize = 100_000;
const MAX_APPLET_PACKAGE_FILES: usize = 10_000;
const MAX_APPLET_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_APPLET_SOURCE_BYTES: usize = 4096;
const MAX_APPLET_DESCRIPTION_BYTES: usize = 64 * 1024;
const MAX_APPLET_KEY_ID_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletIndex {
    pub format_version: u32,
    pub packages: Vec<AppletIndexPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletIndexPackage {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Where the package is published. Recorded as data only: nothing in this
    /// module fetches it, and the install lock keeps it as provenance.
    pub source: String,
    pub files: Vec<AppletIndexFile>,
    /// Optional detached signature covering the package's canonical metadata
    /// and sorted file digests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<AppletPackageSignature>,
}

/// Detached authentication metadata over an index package entry's canonical
/// payload (`name`, `version`, `source`, and sorted `files`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletPackageSignature {
    /// Identifier selecting the trusted key in the caller's key map.
    pub key_id: String,
    /// Signature algorithm identifier (`"hmac-sha256"`).
    pub algorithm: String,
    /// 64-character hex-encoded signature tag.
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletIndexFile {
    /// Portable path inside the package directory: relative, `/`-separated.
    pub path: String,
    /// SHA-256 of the file bytes, as 64 hexadecimal characters.
    pub sha256: String,
    pub size: u64,
}

/// One installed file as the install lock records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletLockedFile {
    pub sha256: String,
    pub size: u64,
}

/// Provenance and signature verification metadata captured when an applet
/// package is installed from an index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletInstallProvenance {
    /// Canonical SHA-256 digest of the index package payload (`name`,
    /// `version`, `source`, and sorted `files`).
    pub payload_sha256: String,
    /// Trusted key id that verified the signature, when signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    /// Signature algorithm that verified the package, when signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,
    /// Whether a signature was cryptographically verified against a trusted key.
    pub signature_verified: bool,
}

/// The install lock written next to an installed package. It keeps the
/// program module lock fields (`lock_version`, `root`, and `packages`, whose
/// entries come from `lock_snapshot`) and adds `source`, the index URL as
/// data, and `files`, the digest of every installed file, which `remove` uses
/// to detect local edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppletInstallLock {
    pub lock_version: u32,
    pub root: String,
    pub source: String,
    pub packages: BTreeMap<String, LockedProgramModule>,
    pub files: BTreeMap<String, AppletLockedFile>,
    /// Optional provenance and signature verification record from install time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<AppletInstallProvenance>,
}

/// Structured provenance summary derived from an `AppletInstallLock`, ready
/// for `explain` and `applets list` integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppletProvenanceReport {
    pub package: String,
    pub version: String,
    pub interface_version: u32,
    pub source: String,
    pub lock_version: u32,
    pub manifest_sha256: String,
    pub source_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_algorithm: Option<String>,
    pub signature_verified: bool,
    pub packages: Vec<ModuleFingerprint>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub files: Vec<AppletIndexFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppletInstallOutcome {
    Installed,
    /// The package directory already held exactly the verified bytes.
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppletInstall {
    pub outcome: AppletInstallOutcome,
    pub directory: PathBuf,
    pub lock_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppletRemoval {
    pub removed_files: Vec<String>,
    /// False when the package directory still holds files the lock did not list.
    pub directory_removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppletEffectReview {
    pub effect: String,
    /// The category `contracts::effect_category` assigns, shown for approval.
    pub category: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppletExportReview {
    pub name: String,
    pub entry: String,
    pub capabilities: Vec<String>,
    pub effects: Vec<AppletEffectReview>,
}

/// The capability review shown before an install. `refusals` must be empty
/// for an install to proceed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppletReview {
    pub package: String,
    pub version: String,
    pub exports: Vec<AppletExportReview>,
    pub refusals: Vec<String>,
}

/// Parse and validate an index document. Duplicate package names (compared
/// case-insensitively, since they become directory names) are refused.
pub fn parse_applet_index(bytes: &[u8]) -> Result<AppletIndex> {
    if bytes.len() > MAX_APPLET_INDEX_BYTES {
        bail!("applet index exceeds {MAX_APPLET_INDEX_BYTES} bytes");
    }
    let index: AppletIndex = serde_json::from_slice(bytes).context("decoding applet index")?;
    if index.format_version != APPLET_INDEX_FORMAT {
        bail!(
            "unsupported applet index format {}; supported format is {APPLET_INDEX_FORMAT}",
            index.format_version
        );
    }
    if index.packages.len() > MAX_APPLET_INDEX_PACKAGES {
        bail!("applet index lists more than {MAX_APPLET_INDEX_PACKAGES} packages");
    }
    let mut names = BTreeSet::new();
    for package in &index.packages {
        validate_applet_package(package)?;
        if !names.insert(package.name.to_ascii_lowercase()) {
            bail!(
                "applet index lists package {:?} more than once",
                package.name
            );
        }
    }
    Ok(index)
}

/// Read and parse an index file through the trusted-input gate.
pub fn read_applet_index(path: &Path) -> Result<AppletIndex> {
    let bytes = read_limited(path, MAX_APPLET_INDEX_BYTES, "applet index")?;
    parse_applet_index(&bytes)
}

/// Packages whose name or description contains `query` (case-insensitive),
/// sorted by name. An empty query matches every package.
pub fn search_applet_index<'a>(index: &'a AppletIndex, query: &str) -> Vec<&'a AppletIndexPackage> {
    let needle = query.to_lowercase();
    let mut matches = index
        .packages
        .iter()
        .filter(|package| {
            package.name.to_lowercase().contains(&needle)
                || package
                    .description
                    .as_deref()
                    .is_some_and(|description| description.to_lowercase().contains(&needle))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.name.cmp(&right.name));
    matches
}

/// Search an applet package index by name or description (case-insensitive),
/// returning deterministic name-sorted matches.
pub fn search_index<'a>(index: &'a AppletIndex, query: &str) -> Vec<&'a AppletIndexPackage> {
    search_applet_index(index, query)
}

/// Canonical SHA-256 digest of a package's immutable metadata and sorted file
/// list, used as the message for provenance signing and verification.
pub fn applet_package_payload_sha256(package: &AppletIndexPackage) -> Result<String> {
    validate_applet_package(package)?;
    let mut files = package.files.iter().collect::<Vec<_>>();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let canonical_files = files
        .into_iter()
        .map(|file| {
            serde_json::json!({
                "path": file.path,
                "sha256": file.sha256.to_ascii_lowercase(),
                "size": file.size,
            })
        })
        .collect::<Vec<_>>();
    let payload = serde_json::to_vec(&serde_json::json!({
        "domain": "execute-applet-package-v1",
        "name": package.name,
        "version": package.version,
        "source": package.source,
        "files": canonical_files,
    }))?;
    Ok(sha256_hex(&payload))
}

/// Produce an HMAC-SHA256 detached signature over `package`'s canonical payload.
pub fn sign_applet_package(
    package: &AppletIndexPackage,
    key_id: &str,
    key: &[u8],
) -> Result<AppletPackageSignature> {
    validate_key_id(key_id)?;
    if key.is_empty() {
        bail!("signing key must not be empty");
    }
    let payload_sha256 = applet_package_payload_sha256(package)?;
    let mac = crate::agent::what_if_key::hmac_sha256(key, payload_sha256.as_bytes());
    Ok(AppletPackageSignature {
        key_id: key_id.to_owned(),
        algorithm: APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256.to_owned(),
        value: hex_lower(&mac),
    })
}

/// Verify `package.signature` against `trusted_keys` using constant-time tag
/// comparison. Rejects unsigned packages, unknown algorithms, untrusted key
/// ids, empty keys, and mismatched tags.
pub fn verify_applet_package_signature(
    package: &AppletIndexPackage,
    trusted_keys: &BTreeMap<String, Vec<u8>>,
) -> Result<AppletInstallProvenance> {
    let payload_sha256 = applet_package_payload_sha256(package)?;
    let Some(signature) = &package.signature else {
        bail!(
            "applet package {:?} is unsigned; trusted-key verification requires a signature",
            package.name
        );
    };
    validate_package_signature(signature, &package.name)?;
    let Some(key) = trusted_keys.get(&signature.key_id) else {
        bail!(
            "applet package {:?} is signed by untrusted key {:?}",
            package.name,
            signature.key_id
        );
    };
    if key.is_empty() {
        bail!("trusted key {:?} must not be empty", signature.key_id);
    }
    let expected = crate::agent::what_if_key::hmac_sha256(key, payload_sha256.as_bytes());
    let provided = decode_hex_32(&signature.value).ok_or_else(|| {
        anyhow!(
            "applet package {:?} signature value must be a 64-character hex digest",
            package.name
        )
    })?;
    if !constant_time_eq_32(&expected, &provided) {
        bail!(
            "applet package {:?} signature verification failed for key {:?}",
            package.name,
            signature.key_id
        );
    }
    Ok(AppletInstallProvenance {
        payload_sha256,
        key_id: Some(signature.key_id.clone()),
        algorithm: Some(signature.algorithm.clone()),
        signature_verified: true,
    })
}

fn validate_key_id(key_id: &str) -> Result<()> {
    if key_id.is_empty() || key_id.len() > MAX_APPLET_KEY_ID_BYTES || !valid_package_name(key_id) {
        bail!("invalid applet signing key id {key_id:?}");
    }
    Ok(())
}

fn validate_package_signature(
    signature: &AppletPackageSignature,
    package_name: &str,
) -> Result<()> {
    validate_key_id(&signature.key_id)
        .with_context(|| format!("applet package {package_name:?} signature"))?;
    if signature.algorithm != APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256 {
        bail!(
            "applet package {package_name:?} uses unsupported signature algorithm {:?}; supported algorithm is {APPLET_SIGNATURE_ALGORITHM_HMAC_SHA256:?}",
            signature.algorithm
        );
    }
    validate_sha256(&signature.value, "applet package signature value")?;
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn decode_hex_32(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = [0u8; 32];
    for (index, slot) in out.iter_mut().enumerate() {
        let high = decode_hex_nibble(bytes[index * 2])?;
        let low = decode_hex_nibble(bytes[index * 2 + 1])?;
        *slot = (high << 4) | low;
    }
    Some(out)
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn constant_time_eq_32(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for index in 0..32 {
        diff |= left[index] ^ right[index];
    }
    diff == 0
}

fn resolve_local_package_source(package: &AppletIndexPackage) -> Result<PathBuf> {
    let source = package.source.as_str();
    let candidate = if let Some(rest) = source.strip_prefix("file://") {
        if !rest.starts_with('/') {
            bail!(
                "applet package {:?} file URL source {source:?} must use an absolute local path with no host",
                package.name
            );
        }
        #[cfg(windows)]
        let local = {
            let bytes = rest.as_bytes();
            if bytes.len() >= 4
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
                && bytes[3] == b'/'
            {
                &rest[1..]
            } else {
                rest
            }
        };
        #[cfg(not(windows))]
        let local = rest;
        PathBuf::from(local)
    } else if source.contains("://") {
        bail!(
            "applet package {:?} source {source:?} is a remote URL; offline install only accepts local directory paths or file:// URLs",
            package.name
        );
    } else {
        let path = PathBuf::from(source);
        if !path.is_absolute() {
            bail!(
                "applet package {:?} source {source:?} must be an absolute local directory path or file:// URL",
                package.name
            );
        }
        path
    };
    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!(
            "applet package {:?} source {source:?} must not contain parent-directory (`..`) segments",
            package.name
        );
    }
    canonical_directory(&candidate, "applet package source directory")
}

fn validate_applet_package(package: &AppletIndexPackage) -> Result<()> {
    let name = &package.name;
    if !valid_package_name(name) {
        bail!("invalid applet package name {name:?}");
    }
    parse_semver(&package.version)
        .with_context(|| format!("applet package {name:?} has version {:?}", package.version))?;
    if package.source.is_empty()
        || package.source.len() > MAX_APPLET_SOURCE_BYTES
        || package.source.chars().any(char::is_control)
    {
        bail!(
            "applet package {name:?} source must be a nonempty string of at most {MAX_APPLET_SOURCE_BYTES} bytes without control characters"
        );
    }
    if package
        .description
        .as_ref()
        .is_some_and(|description| description.len() > MAX_APPLET_DESCRIPTION_BYTES)
    {
        bail!("applet package {name:?} description exceeds {MAX_APPLET_DESCRIPTION_BYTES} bytes");
    }
    if package.files.is_empty() || package.files.len() > MAX_APPLET_PACKAGE_FILES {
        bail!("applet package {name:?} must list between 1 and {MAX_APPLET_PACKAGE_FILES} files");
    }
    let mut paths = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut total: u64 = 0;
    for file in &package.files {
        if !valid_applet_file_path(&file.path) {
            bail!(
                "applet package {name:?} lists an unsafe path {:?}: listed paths must be relative, use `/`, and contain no `..`, `.`, empty segments, backslashes, drive prefixes or control characters",
                file.path
            );
        }
        if !paths.insert(file.path.to_ascii_lowercase()) {
            bail!(
                "applet package {name:?} lists {:?} more than once",
                file.path
            );
        }
        directories.extend(
            applet_ancestors(&file.path)
                .into_iter()
                .map(|directory| directory.to_ascii_lowercase()),
        );
        validate_sha256(&file.sha256, "applet file sha256")?;
        total = total
            .checked_add(file.size)
            .ok_or_else(|| anyhow!("applet package {name:?} size overflows"))?;
    }
    if paths.iter().any(|path| directories.contains(path)) {
        bail!(
            "applet package {name:?} lists a path that is also a directory of another listed path"
        );
    }
    if total > MAX_APPLET_PACKAGE_BYTES {
        bail!("applet package {name:?} lists {total} bytes, more than {MAX_APPLET_PACKAGE_BYTES}");
    }
    if let Some(signature) = &package.signature {
        validate_package_signature(signature, name)?;
    }
    Ok(())
}

/// Checked before any filesystem access: relative, `/`-separated, and made only
/// of ordinary segments. Backslashes and colons are refused on every platform
/// so a listed path means the same thing everywhere.
fn valid_applet_file_path(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains(['\\', ':', '\0'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn applet_ancestors(path: &str) -> Vec<String> {
    let segments = path.split('/').collect::<Vec<_>>();
    (1..segments.len())
        .map(|count| segments[..count].join("/"))
        .collect()
}

fn join_portable(base: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(base.to_path_buf(), |path, segment| path.join(segment))
}

fn applet_read_limit(size: u64) -> usize {
    usize::try_from(size).unwrap_or(usize::MAX)
}

/// Check that `dir` holds exactly the listed files, with the listed sizes and
/// SHA-256 digests. Links, unlisted files and unlisted directories are refused.
/// A mismatch names the file and both digests.
pub fn verify_applet_package_dir(package: &AppletIndexPackage, dir: &Path) -> Result<()> {
    validate_applet_package(package)?;
    let dir = canonical_directory(dir, "applet package directory")?;
    let listed = package
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect::<BTreeMap<_, _>>();
    let mut found_files = BTreeSet::new();
    let mut found_directories = BTreeSet::new();
    walk_applet_package(&dir, "", &mut found_files, &mut found_directories)?;
    for path in &found_files {
        if !listed.contains_key(path.as_str()) {
            bail!(
                "applet package {:?} contains unlisted file {path:?}",
                package.name
            );
        }
    }
    for path in listed.keys() {
        if !found_files.contains(*path) {
            bail!(
                "applet package {:?} is missing listed file {path:?}",
                package.name
            );
        }
    }
    let ancestors = listed
        .keys()
        .flat_map(|path| applet_ancestors(path))
        .collect::<BTreeSet<_>>();
    for directory in &found_directories {
        if !ancestors.contains(directory) {
            bail!(
                "applet package {:?} contains unlisted directory {directory:?}",
                package.name
            );
        }
    }
    for (path, file) in &listed {
        let full = join_portable(&dir, path);
        let metadata = fs::symlink_metadata(&full)
            .with_context(|| format!("reading applet package file {path:?}"))?;
        if metadata.len() != file.size {
            bail!(
                "applet package file {path:?} is {} bytes, but the index lists {}",
                metadata.len(),
                file.size
            );
        }
        let bytes = read_limited(&full, applet_read_limit(file.size), "applet package file")?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(&file.sha256) {
            bail!(
                "applet package file {path:?} SHA-256 mismatch: the index lists {}, found {actual}",
                file.sha256
            );
        }
    }
    Ok(())
}

fn walk_applet_package(
    dir: &Path,
    prefix: &str,
    files: &mut BTreeSet<String>,
    directories: &mut BTreeSet<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)
        .with_context(|| format!("reading applet package directory {}", dir.display()))?
    {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name
            .to_str()
            .ok_or_else(|| anyhow!("applet package entry in {} is not UTF-8", dir.display()))?;
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let metadata = fs::symlink_metadata(entry.path())
            .with_context(|| format!("reading applet package entry {relative:?}"))?;
        if metadata.file_type().is_symlink() {
            bail!("applet package entry {relative:?} is a symbolic link; links are refused");
        }
        #[cfg(windows)]
        if crate::platform::windows::is_reparse(&metadata) {
            bail!("applet package entry {relative:?} is a reparse point; links are refused");
        }
        if metadata.is_dir() {
            directories.insert(relative.clone());
            walk_applet_package(&entry.path(), &relative, files, directories)?;
        } else if metadata.is_file() {
            files.insert(relative);
        } else {
            bail!("applet package entry {relative:?} is not a regular file or directory");
        }
        if files.len() + directories.len() > 2 * MAX_APPLET_PACKAGE_FILES {
            bail!("applet package directory holds more entries than the index can list");
        }
    }
    Ok(())
}

/// Capability review of a verified package directory. The package manifest is
/// loaded through `load_program_module_package`, which already refuses an
/// export whose effects are not among its capabilities
/// (`validate_export_declaration`). A refusal is reported in `refusals`; the
/// review itself only fails when the directory does not verify.
pub fn review_applet_package(package: &AppletIndexPackage, dir: &Path) -> Result<AppletReview> {
    verify_applet_package_dir(package, dir)?;
    let dir = canonical_directory(dir, "applet package directory")?;
    let mut review = AppletReview {
        package: package.name.clone(),
        version: package.version.clone(),
        exports: Vec::new(),
        refusals: Vec::new(),
    };
    match load_program_module_package(&dir.join(APPLET_PACKAGE_MANIFEST_FILE), &dir, None) {
        Err(error) => review.refusals.push(format!("{error:#}")),
        Ok(loaded) => {
            if loaded.manifest.name != package.name || loaded.manifest.version != package.version {
                review.refusals.push(format!(
                    "package manifest declares {} {}, but the index lists {} {}",
                    loaded.manifest.name, loaded.manifest.version, package.name, package.version
                ));
            }
            for (name, export) in &loaded.manifest.exports {
                review.exports.push(AppletExportReview {
                    name: name.clone(),
                    entry: export.entry.clone(),
                    capabilities: export.capabilities.clone(),
                    effects: export
                        .effects
                        .iter()
                        .map(|effect| AppletEffectReview {
                            effect: effect.clone(),
                            category: crate::contracts::effect_category(effect),
                        })
                        .collect(),
                });
            }
        }
    }
    Ok(review)
}

/// Validate that every capability and effect declared by a reviewed applet
/// package is explicitly approved in `allowed_grants`. Also rejects reviews
/// with refusals, invalid capability identifiers, or effects missing from the
/// export's own declared capabilities.
pub fn validate_package_capabilities(
    pkg: &AppletReview,
    allowed_grants: &BTreeSet<String>,
) -> Result<()> {
    if !pkg.refusals.is_empty() {
        bail!(
            "applet package {:?} is refused: {}",
            pkg.package,
            pkg.refusals.join("; ")
        );
    }
    let mut denied = Vec::new();
    for export in &pkg.exports {
        let mut unapproved = BTreeSet::new();
        let mut declared = BTreeSet::new();
        for capability in &export.capabilities {
            if !valid_capability_id(capability) {
                bail!(
                    "applet package {:?} export {:?} declares invalid capability {capability:?}",
                    pkg.package,
                    export.name
                );
            }
            declared.insert(capability.as_str());
            if !allowed_grants.contains(capability) {
                unapproved.insert(capability.clone());
            }
        }
        for effect in &export.effects {
            if !valid_capability_id(&effect.effect) {
                bail!(
                    "applet package {:?} export {:?} declares invalid effect {:?}",
                    pkg.package,
                    export.name,
                    effect.effect
                );
            }
            if !declared.contains(effect.effect.as_str()) {
                bail!(
                    "applet package {:?} export {:?} declares effect {:?} without declaring it as a capability",
                    pkg.package,
                    export.name,
                    effect.effect
                );
            }
            if !allowed_grants.contains(&effect.effect) {
                unapproved.insert(effect.effect.clone());
            }
        }
        if !unapproved.is_empty() {
            denied.push(format!(
                "export {:?} requires {}",
                export.name,
                unapproved.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if !denied.is_empty() {
        bail!(
            "applet package {:?} declares unapproved capabilities/effects: {}",
            pkg.package,
            denied.join("; ")
        );
    }
    Ok(())
}

/// Look up `name` in `index`, verify its provenance/signature against
/// `trusted_keys`, verify SHA-256 digests and capability declarations against
/// its local or cached package directory, and install into `target_dir/<name>`
/// with its lock at `target_dir/<name>.lock`.
///
/// - When `trusted_keys` is non-empty, the package MUST carry a valid
///   signature from one of those keys.
/// - When a package carries a signature, it is always verified against
///   `trusted_keys` (even if `trusted_keys` is empty).
/// - Unsigned packages are accepted only when `trusted_keys` is empty, and
///   recorded with `signature_verified: false`.
pub fn install_from_index(
    index: &AppletIndex,
    name: &str,
    target_dir: &Path,
    trusted_keys: &BTreeMap<String, Vec<u8>>,
) -> Result<AppletInstall> {
    if !valid_package_name(name) {
        bail!("invalid applet package name {name:?}");
    }
    let package = index
        .packages
        .iter()
        .find(|package| package.name == name)
        .ok_or_else(|| anyhow!("applet package {name:?} not found in index"))?;
    validate_applet_package(package)?;
    let provenance = if package.signature.is_some() || !trusted_keys.is_empty() {
        verify_applet_package_signature(package, trusted_keys)?
    } else {
        AppletInstallProvenance {
            payload_sha256: applet_package_payload_sha256(package)?,
            key_id: None,
            algorithm: None,
            signature_verified: false,
        }
    };
    let source_dir = resolve_local_package_source(package)?;
    let review = review_applet_package(package, &source_dir)?;
    install_applet_package_with_provenance(
        package,
        &source_dir,
        target_dir,
        &review,
        Some(provenance),
    )
}

/// Verify, re-review and install a package into `user_dir/<name>`, with its
/// lock at `user_dir/<name>.lock`. `shown` must equal the review computed now,
/// so the approval covers exactly what was displayed. Staging happens in
/// siblings of the target and is renamed into place. An existing package
/// directory is accepted only when it verifies byte-for-byte against the index.
pub fn install_applet_package(
    package: &AppletIndexPackage,
    source_dir: &Path,
    user_dir: &Path,
    shown: &AppletReview,
) -> Result<AppletInstall> {
    install_applet_package_with_provenance(package, source_dir, user_dir, shown, None)
}

fn install_applet_package_with_provenance(
    package: &AppletIndexPackage,
    source_dir: &Path,
    user_dir: &Path,
    shown: &AppletReview,
    provenance: Option<AppletInstallProvenance>,
) -> Result<AppletInstall> {
    validate_applet_package(package)?;
    let review = review_applet_package(package, source_dir)?;
    if !review.refusals.is_empty() {
        bail!(
            "applet package {:?} is refused: {}",
            package.name,
            review.refusals.join("; ")
        );
    }
    if review != *shown {
        bail!(
            "the capabilities of applet package {:?} differ from the review that was shown; review it again before installing",
            package.name
        );
    }
    let source_dir = canonical_directory(source_dir, "applet package directory")?;
    let user_dir = canonical_directory(user_dir, "user applet directory")?;
    let directory = user_dir.join(&package.name);
    let lock_path = user_dir.join(format!("{}.lock", package.name));
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                bail!(
                    "{} is a symbolic link; refusing to install through it",
                    directory.display()
                );
            }
            verify_applet_package_dir(package, &directory).with_context(|| {
                format!(
                    "{} already exists and is not byte-identical to the package being installed",
                    directory.display()
                )
            })?;
            if !lock_path.is_file() {
                bail!(
                    "{} exists without its install lock {}; refusing to adopt it",
                    directory.display(),
                    lock_path.display()
                );
            }
            return Ok(AppletInstall {
                outcome: AppletInstallOutcome::Unchanged,
                directory,
                lock_path,
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()));
        }
    }
    if fs::symlink_metadata(&lock_path).is_ok() {
        bail!(
            "{} exists without a package directory; refusing to overwrite it",
            lock_path.display()
        );
    }
    let stamp = applet_staging_stamp();
    let staging = user_dir.join(format!(".{}.staging-{stamp}", package.name));
    let staging_lock = user_dir.join(format!(".{}.lock.staging-{stamp}", package.name));
    if let Err(error) =
        stage_applet_package(package, &source_dir, &staging, &staging_lock, provenance)
    {
        remove_applet_staging(&staging, &staging_lock);
        return Err(error);
    }
    if let Err(error) = fs::rename(&staging, &directory) {
        remove_applet_staging(&staging, &staging_lock);
        return Err(error).with_context(|| format!("installing {}", directory.display()));
    }
    if let Err(error) = fs::rename(&staging_lock, &lock_path) {
        let _ = fs::remove_dir_all(&directory);
        remove_applet_staging(&staging, &staging_lock);
        return Err(error).with_context(|| format!("writing {}", lock_path.display()));
    }
    Ok(AppletInstall {
        outcome: AppletInstallOutcome::Installed,
        directory,
        lock_path,
    })
}

fn stage_applet_package(
    package: &AppletIndexPackage,
    source_dir: &Path,
    staging: &Path,
    staging_lock: &Path,
    provenance: Option<AppletInstallProvenance>,
) -> Result<()> {
    fs::create_dir(staging)
        .with_context(|| format!("creating staging directory {}", staging.display()))?;
    for file in &package.files {
        let bytes = read_limited(
            &join_portable(source_dir, &file.path),
            applet_read_limit(file.size),
            "applet package file",
        )?;
        if u64::try_from(bytes.len()).ok() != Some(file.size)
            || !sha256_hex(&bytes).eq_ignore_ascii_case(&file.sha256)
        {
            bail!(
                "applet package file {:?} changed after verification",
                file.path
            );
        }
        let target = join_portable(staging, &file.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        write_new_applet_file(&target, &bytes)?;
    }
    let loaded =
        load_program_module_package(&staging.join(APPLET_PACKAGE_MANIFEST_FILE), staging, None)?;
    let snapshot = loaded.lock_snapshot(staging)?;
    let lock = AppletInstallLock {
        lock_version: PROGRAM_MODULE_LOCK_FORMAT,
        root: package.name.clone(),
        source: package.source.clone(),
        packages: snapshot.packages,
        files: package
            .files
            .iter()
            .map(|file| {
                (
                    file.path.clone(),
                    AppletLockedFile {
                        sha256: file.sha256.to_ascii_lowercase(),
                        size: file.size,
                    },
                )
            })
            .collect(),
        provenance,
    };
    let mut text = serde_json::to_string_pretty(&lock)?;
    text.push('\n');
    write_new_applet_file(staging_lock, text.as_bytes())
}

fn write_new_applet_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("writing {}", path.display()))
}

fn remove_applet_staging(staging: &Path, staging_lock: &Path) {
    let _ = fs::remove_dir_all(staging);
    let _ = fs::remove_file(staging_lock);
}

fn applet_staging_stamp() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{}-{nanos}", std::process::id())
}

/// Remove an installed applet package. Every file the lock lists must still
/// hold its installed digest; otherwise nothing is deleted. Only listed files
/// are deleted. Unlisted files a user added stay, and the directory stays with
/// them.
pub fn remove_applet_package(name: &str, user_dir: &Path) -> Result<AppletRemoval> {
    remove_installed(user_dir, name)
}

/// Atomically remove an installed applet package and its lockfile from
/// `target_dir`. Verifies every locked file still matches its installed digest
/// first, moves the lockfile and listed files aside with rollback on failure,
/// preserves any user-added files, and only deletes staged artifacts after the
/// removal has committed.
pub fn remove_installed(target_dir: &Path, name: &str) -> Result<AppletRemoval> {
    if !valid_package_name(name) {
        bail!("invalid applet package name {name:?}");
    }
    let user_dir = canonical_directory(target_dir, "user applet directory")?;
    let lock_path = user_dir.join(format!("{name}.lock"));
    let (lock, _) = read_json_file::<AppletInstallLock>(
        &lock_path,
        MAX_MODULE_MANIFEST_BYTES,
        "applet install lock",
    )?;
    if lock.lock_version != PROGRAM_MODULE_LOCK_FORMAT
        || lock.root != name
        || !lock.packages.contains_key(name)
    {
        bail!(
            "applet install lock {} does not describe package {name:?}",
            lock_path.display()
        );
    }
    if let Some(path) = lock.files.keys().find(|path| !valid_applet_file_path(path)) {
        bail!("applet install lock lists an unsafe path {path:?}");
    }
    let directory = user_dir.join(name);
    let directory_metadata = fs::symlink_metadata(&directory)
        .with_context(|| format!("reading {}", directory.display()))?;
    if !directory_metadata.is_dir() || directory_metadata.file_type().is_symlink() {
        bail!("{} is not a plain package directory", directory.display());
    }
    let mut changed = Vec::new();
    for (path, locked) in &lock.files {
        let full = join_portable(&directory, path);
        let found = match fs::symlink_metadata(&full) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                Some(read_limited(
                    &full,
                    applet_read_limit(MAX_APPLET_PACKAGE_BYTES),
                    "installed applet file",
                )?)
            }
            _ => None,
        };
        match found {
            Some(bytes)
                if u64::try_from(bytes.len()).ok() == Some(locked.size)
                    && sha256_hex(&bytes).eq_ignore_ascii_case(&locked.sha256) => {}
            Some(bytes) => changed.push(format!(
                "{path:?}: installed as {} ({} bytes), now {} ({} bytes)",
                locked.sha256,
                locked.size,
                sha256_hex(&bytes),
                bytes.len()
            )),
            None => changed.push(format!("{path:?}: missing or not a regular file")),
        }
    }
    if !changed.is_empty() {
        bail!(
            "refusing to remove applet package {name:?}: installed files changed since install, and removing them would discard those edits; nothing was deleted: {}",
            changed.join("; ")
        );
    }

    let stamp = applet_staging_stamp();
    let trash_dir = user_dir.join(format!(".{name}.removing-{stamp}"));
    let lock_backup = user_dir.join(format!(".{name}.lock.removing-{stamp}"));
    fs::rename(&lock_path, &lock_backup)
        .with_context(|| format!("staging removal of {}", lock_path.display()))?;
    if let Err(error) = fs::create_dir(&trash_dir) {
        let _ = fs::rename(&lock_backup, &lock_path);
        return Err(error)
            .with_context(|| format!("creating removal staging dir {}", trash_dir.display()));
    }
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(lock.files.len());
    for path in lock.files.keys() {
        let original = join_portable(&directory, path);
        let trashed = join_portable(&trash_dir, path);
        let result = (|| -> Result<()> {
            if let Some(parent) = trashed.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            fs::rename(&original, &trashed)
                .with_context(|| format!("staging removal of applet file {path:?}"))
        })();
        if let Err(error) = result {
            for (orig, trash) in moved.into_iter().rev() {
                let _ = fs::rename(trash, orig);
            }
            let _ = fs::rename(&lock_backup, &lock_path);
            let _ = fs::remove_dir_all(&trash_dir);
            return Err(error);
        }
        moved.push((original, trashed));
    }

    // Commit point: lockfile and all verified package files have moved aside.
    let mut parents = lock
        .files
        .keys()
        .flat_map(|path| applet_ancestors(path))
        .collect::<Vec<_>>();
    parents.sort_by(|left, right| {
        right
            .matches('/')
            .count()
            .cmp(&left.matches('/').count())
            .then_with(|| right.cmp(left))
    });
    parents.dedup();
    for parent in &parents {
        let _ = fs::remove_dir(join_portable(&directory, parent));
    }
    let _ = fs::remove_dir(&directory);
    let directory_removed = fs::symlink_metadata(&directory).is_err();
    remove_applet_staging(&trash_dir, &lock_backup);
    Ok(AppletRemoval {
        removed_files: lock.files.keys().cloned().collect(),
        directory_removed,
    })
}

/// Build a structured provenance summary from an `AppletInstallLock` for
/// `explain` and `applets list` integration.
pub fn package_provenance_report(lock: &AppletInstallLock) -> Result<AppletProvenanceReport> {
    if lock.lock_version != PROGRAM_MODULE_LOCK_FORMAT {
        bail!(
            "unsupported applet install lock version {}; supported version is {PROGRAM_MODULE_LOCK_FORMAT}",
            lock.lock_version
        );
    }
    let root_entry = lock.packages.get(&lock.root).ok_or_else(|| {
        anyhow!(
            "applet install lock is missing root package entry {:?}",
            lock.root
        )
    })?;
    let mut total_bytes: u64 = 0;
    let mut files = Vec::with_capacity(lock.files.len());
    for (path, file) in &lock.files {
        total_bytes = total_bytes
            .checked_add(file.size)
            .ok_or_else(|| anyhow!("applet install lock file sizes overflow"))?;
        files.push(AppletIndexFile {
            path: path.clone(),
            sha256: file.sha256.clone(),
            size: file.size,
        });
    }
    let packages = lock
        .packages
        .iter()
        .map(|(name, entry)| ModuleFingerprint {
            name: name.clone(),
            version: entry.version.clone(),
            interface_version: entry.interface_version,
            manifest_sha256: entry.manifest_sha256.clone(),
            source_sha256: entry.source_sha256.clone(),
        })
        .collect::<Vec<_>>();
    let (payload_sha256, signature_key_id, signature_algorithm, signature_verified) =
        match &lock.provenance {
            Some(provenance) => (
                Some(provenance.payload_sha256.clone()),
                provenance.key_id.clone(),
                provenance.algorithm.clone(),
                provenance.signature_verified,
            ),
            None => (None, None, None, false),
        };
    Ok(AppletProvenanceReport {
        package: lock.root.clone(),
        version: root_entry.version.clone(),
        interface_version: root_entry.interface_version,
        source: lock.source.clone(),
        lock_version: lock.lock_version,
        manifest_sha256: root_entry.manifest_sha256.clone(),
        source_sha256: root_entry.source_sha256.clone(),
        payload_sha256,
        signature_key_id,
        signature_algorithm,
        signature_verified,
        packages,
        file_count: files.len(),
        total_bytes,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{OutputEncoding, ValueSchema};
    use tempfile::tempdir;

    #[test]
    fn program_module_definitions_cannot_exit_or_fail() {
        // Graph nodes and other callers reach a module only as an applet, and an
        // applet has no channel for an exit. Rejecting at load keeps that invariant.
        for source in [
            "define a program named stop\n  exit with status 2\n",
            "define a program named stop\n  fail with message \"no\"\n",
            "define a program named scratch\n  with temporary file as tmp\n    run text.trim_final_lf with text \"x\"\n",
        ] {
            let error = parse_module_source(source, Path::new("stop.program")).unwrap_err();
            assert!(
                format!("{error:#}").contains(
                    "cannot exit, fail, hand over the terminal, or open temporary scopes"
                ),
                "{error:#}"
            );
        }
    }

    fn schema() -> OutputSchema {
        OutputSchema {
            kind: OutputType::Record,
            encoding: OutputEncoding::Json,
            items: None,
            fields: BTreeMap::from([
                (
                    "text".into(),
                    ValueSchema {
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
                    },
                ),
                (
                    "length".into(),
                    ValueSchema {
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
                    },
                ),
            ]),
            required: vec!["text".into(), "length".into()],
            enum_values: None,
            same_as_parameter: None,
            enum_from_parameter: Default::default(),
            trim_final_lf: false,
        }
    }

    fn manifest(source: &str) -> ProgramModulePackageManifest {
        ProgramModulePackageManifest {
            format_version: PROGRAM_MODULE_PACKAGE_FORMAT,
            name: "example.text".into(),
            version: "1.2.3".into(),
            interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
            source: "src/library.program".into(),
            source_sha256: sha256_hex(source.as_bytes()),
            exports: BTreeMap::from([(
                "describe".into(),
                ProgramModuleExport {
                    entry: "describe".into(),
                    interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
                    inputs: vec![ProgramModuleInput {
                        name: "text".into(),
                        kind: ProgramModuleInputType::Text,
                        required: true,
                        schema_path: None,
                    }],
                    output: schema(),
                    outcomes: Vec::new(),
                    result_envelope: false,
                    lifecycle: ModuleLifecycle::OneShot,
                    capabilities: Vec::new(),
                    effects: Vec::new(),
                    ports: None,
                },
            )]),
            dependencies: BTreeMap::new(),
        }
    }

    fn write_package(dir: &Path, source: &str) -> PathBuf {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/library.program"), source).unwrap();
        let manifest = manifest(source);
        let path = dir.join("program.modules.json");
        fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        path
    }

    #[test]
    fn package_load_is_manifest_relative_and_exports_typed_record_outputs() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let source = "define a program named describe\n  accept text as text\n  run \"printf\" with arguments [\"{\\\"text\\\":\\\"%s\\\",\\\"length\\\":%s}\", text, 4]\n";
        let manifest_path = write_package(&package_dir, source);
        let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
        let export = loaded.export("describe").unwrap();
        assert_eq!(
            export.source_path,
            fs::canonicalize(package_dir.join("src/library.program")).unwrap()
        );
        assert_eq!(export.finite_definition().unwrap().inputs[0].name, "text");
        assert_eq!(export.export.output.kind, OutputType::Record);
        assert_eq!(export.export.output.fields.len(), 2);
        assert_eq!(export.reference.interface_version, 1);
    }

    #[test]
    fn manifest_hash_and_entry_are_checked_before_a_module_can_be_loaded() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let manifest_path = write_package(
            &package_dir,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        );
        let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
        assert!(loaded
            .export("missing")
            .unwrap_err()
            .to_string()
            .contains("does not export"));
        fs::write(package_dir.join("src/library.program"), "run \"false\"\n").unwrap();
        let error = load_program_module_package(&manifest_path, &root, None).unwrap_err();
        assert!(format!("{error:#}").contains("SHA-256 mismatch"));
    }

    #[test]
    fn interface_and_unsupported_lifecycle_fail_closed() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let manifest_path = write_package(
            &package_dir,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        );
        let mut package: ProgramModulePackageManifest =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        package.interface_version = 3;
        fs::write(&manifest_path, serde_json::to_vec(&package).unwrap()).unwrap();
        let error = load_program_module_package(&manifest_path, &root, None).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported program module interface version"));

        package.interface_version = 1;
        package.exports.get_mut("describe").unwrap().lifecycle = ModuleLifecycle::Listener;
        fs::write(&manifest_path, serde_json::to_vec(&package).unwrap()).unwrap();
        let error = load_program_module_package(&manifest_path, &root, None).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported Listener lifecycle"));
    }

    #[test]
    fn lock_snapshot_pins_manifest_and_transitive_source_hashes() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let manifest_path = write_package(
            &package_dir,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        );
        let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
        let lock_path = root.join("program.modules.lock.json");
        fs::write(
            &lock_path,
            serde_json::to_vec_pretty(&loaded.lock_snapshot(&root).unwrap()).unwrap(),
        )
        .unwrap();
        assert!(load_program_module_package(&manifest_path, &root, Some(&lock_path)).is_ok());
        fs::write(package_dir.join("src/library.program"), "\n").unwrap();
        let error =
            load_program_module_package(&manifest_path, &root, Some(&lock_path)).unwrap_err();
        assert!(format!("{error:#}").contains("SHA-256 mismatch"));
    }

    #[cfg(unix)]
    #[test]
    fn lock_refuses_unix_filenames_with_literal_backslashes() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("dep\\child.json");
        let manifest_path = write_package(
            &package_dir,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        );
        let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
        let error = loaded.lock_snapshot(&root).unwrap_err();
        assert!(
            format!("{error:#}").contains("has a backslash in a filename"),
            "{error:#}"
        );
    }

    #[test]
    fn dependency_pins_are_local_and_cycles_are_rejected() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let first_dir = root.join("first");
        let second_dir = root.join("second");
        let first_source =
            "define a program named describe\n  accept text as text\n  run \"true\"\n";
        let second_source =
            "define a program named describe\n  accept text as text\n  run \"true\"\n";
        let first_path = write_package(&first_dir, first_source);
        let second_path = write_package(&second_dir, second_source);
        let first_raw = fs::read(&first_path).unwrap();
        let mut first: ProgramModulePackageManifest = serde_json::from_slice(&first_raw).unwrap();
        first.name = "example.first".into();
        first.dependencies.insert(
            "second".into(),
            ProgramModuleDependency {
                manifest: "../second/program.modules.json".into(),
                source_sha256: sha256_hex(second_source.as_bytes()),
                manifest_sha256: "0".repeat(64),
                version: "^1.2.0".into(),
                interface_min: 1,
                interface_max_exclusive: 2,
            },
        );
        fs::write(&first_path, serde_json::to_vec(&first).unwrap()).unwrap();
        let second_raw = fs::read(&second_path).unwrap();
        let mut second: ProgramModulePackageManifest = serde_json::from_slice(&second_raw).unwrap();
        second.name = "example.second".into();
        second.version = "1.2.4".into();
        second.dependencies.insert(
            "first".into(),
            ProgramModuleDependency {
                manifest: "../first/program.modules.json".into(),
                source_sha256: sha256_hex(first_source.as_bytes()),
                manifest_sha256: sha256_hex(&fs::read(&first_path).unwrap()),
                version: "^1.2.0".into(),
                interface_min: 1,
                interface_max_exclusive: 2,
            },
        );
        fs::write(&second_path, serde_json::to_vec(&second).unwrap()).unwrap();
        let error = load_program_module_package(&second_path, &root, None).unwrap_err();
        assert!(format!("{error:#}").contains("program module dependency cycle"));
    }

    #[test]
    fn semver_caret_ranges_use_semver_precedence_and_bounds() {
        assert!(version_requirement_matches("^1.2.3", "1.9.0").unwrap());
        assert!(!version_requirement_matches("^1.2.3", "2.0.0").unwrap());
        assert!(version_requirement_matches("^0.2.3", "0.2.9").unwrap());
        assert!(!version_requirement_matches("^0.2.3", "0.3.0").unwrap());
        assert!(!version_requirement_matches("^1.2.3", "1.2.3-beta.1").unwrap());
        assert!(version_requirement_matches("^1.2.3-beta.1", "1.2.3-beta.2").unwrap());
        assert!(!version_requirement_matches("^1.2.3-beta.1", "1.2.4-beta.1").unwrap());
        assert!(version_requirement_matches("^1.2.3-beta.1", "1.2.3").unwrap());
        assert!(version_requirement_matches("=1.2.3+local", "1.2.3+other").unwrap());
        assert!(parse_semver("01.2.3").is_err());
        assert!(parse_version_requirement(">=1.0.0, <2.0.0").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_resolving_outside_the_allowed_root_are_rejected() {
        use std::os::unix::fs::symlink;
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let outside = temp.path().join("outside.program");
        fs::create_dir_all(root.join("example/src")).unwrap();
        fs::write(
            &outside,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        )
        .unwrap();
        symlink(&outside, root.join("example/src/library.program")).unwrap();
        let package = manifest("define a program named describe\n  run \"true\"\n");
        let path = root.join("example/program.modules.json");
        fs::write(&path, serde_json::to_vec(&package).unwrap()).unwrap();
        let error = load_program_module_package(&path, &root, None).unwrap_err();
        let rendered = format!("{error:#}");
        // The link itself is refused before its target is even resolved, so a
        // symlinked escape reports the link rather than the outside root.
        assert!(
            rendered.contains("outside allowed module root") || rendered.contains("symbolic link"),
            "{rendered}"
        );
    }

    #[test]
    fn package_manifest_rejects_bad_hash_shape_and_semver() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let path = write_package(
            &package_dir,
            "define a program named describe\n  run \"true\"\n",
        );
        let mut package: ProgramModulePackageManifest =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        package.version = "1.02.3".into();
        fs::write(&path, serde_json::to_vec(&package).unwrap()).unwrap();
        assert!(load_program_module_package(&path, &root, None).is_err());
    }

    #[test]
    fn direct_module_descriptor_requires_relative_path_and_known_interface() {
        assert!(ProgramModule {
            source: PathBuf::from("modules/clean.program"),
            entry: "clean".into(),
            interface_version: 1,
            source_sha256: None,
            allow_unpinned: true,
            package_manifest: None,
            package_lock: None,
            package_manifest_sha256: None,
            package_lock_sha256: None,
        }
        .validate()
        .is_ok());
        assert!(ProgramModule {
            source: PathBuf::from("/tmp/clean.program"),
            entry: "clean".into(),
            interface_version: 1,
            source_sha256: None,
            allow_unpinned: true,
            package_manifest: None,
            package_lock: None,
            package_manifest_sha256: None,
            package_lock_sha256: None,
        }
        .validate()
        .is_err());
        assert!(ProgramModule {
            source: PathBuf::from("clean.program"),
            entry: PROGRAM_MODULE_SERVICE_ROOT_ENTRY.into(),
            interface_version: 2,
            source_sha256: None,
            allow_unpinned: true,
            package_manifest: None,
            package_lock: None,
            package_manifest_sha256: None,
            package_lock_sha256: None,
        }
        .validate()
        .is_ok());
        assert!(ProgramModule {
            source: PathBuf::from("clean.program"),
            entry: PROGRAM_MODULE_SERVICE_ROOT_ENTRY.into(),
            interface_version: 3,
            source_sha256: None,
            allow_unpinned: true,
            package_manifest: None,
            package_lock: None,
            package_manifest_sha256: None,
            package_lock_sha256: None,
        }
        .validate()
        .is_err());
    }

    #[test]
    fn direct_module_source_resolves_from_manifest_origin_and_selects_export() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("packages");
        fs::create_dir_all(root.join("applets")).unwrap();
        fs::create_dir_all(root.join("modules")).unwrap();
        let source = "define a program named normalize\n  accept text as text\n  run \"printf\" with arguments [\"%s\", text]\n";
        fs::write(root.join("modules/text.program"), source).unwrap();
        let applet_manifest_path = root.join("applets/normalize.json");
        fs::write(&applet_manifest_path, "{}").unwrap();
        let loaded = load_program_module(
            &ProgramModule {
                source: PathBuf::from("../modules/text.program"),
                entry: "normalize".into(),
                interface_version: 1,
                source_sha256: None,
                allow_unpinned: true,
                package_manifest: None,
                package_lock: None,
                package_manifest_sha256: None,
                package_lock_sha256: None,
            },
            &applet_manifest_path,
            &root,
        )
        .unwrap();
        assert_eq!(loaded.finite_definition().unwrap().inputs[0].name, "text");
        assert_eq!(loaded.source_sha256, sha256_hex(source.as_bytes()));
        assert!(load_program_module(
            &ProgramModule {
                source: PathBuf::from("../modules/text.program"),
                entry: "missing".into(),
                interface_version: 1,
                source_sha256: None,
                allow_unpinned: true,
                package_manifest: None,
                package_lock: None,
                package_manifest_sha256: None,
                package_lock_sha256: None,
            },
            &applet_manifest_path,
            &root,
        )
        .unwrap_err()
        .to_string()
        .contains("does not export entry"));
    }

    #[test]
    fn direct_module_source_pin_is_verified_and_unpinned_is_refused_by_default() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("packages");
        fs::create_dir_all(root.join("applets")).unwrap();
        fs::create_dir_all(root.join("modules")).unwrap();
        let source = "define a program named normalize\n  accept text as text\n  run \"printf\" with arguments [\"%s\", text]\n";
        let source_path = root.join("modules/text.program");
        fs::write(&source_path, source).unwrap();
        let applet_manifest_path = root.join("applets/normalize.json");
        fs::write(&applet_manifest_path, "{}").unwrap();
        let reference = |source_sha256: Option<String>, allow_unpinned: bool| ProgramModule {
            source: PathBuf::from("../modules/text.program"),
            entry: "normalize".into(),
            interface_version: 1,
            source_sha256,
            allow_unpinned,
            package_manifest: None,
            package_lock: None,
            package_manifest_sha256: None,
            package_lock_sha256: None,
        };
        let pin = sha256_hex(source.as_bytes());

        // A matching pin loads.
        let loaded = load_program_module(
            &reference(Some(pin.clone()), false),
            &applet_manifest_path,
            &root,
        )
        .unwrap();
        assert_eq!(loaded.source_sha256, pin);

        // An unpinned direct-source module is refused by default.
        let error = load_program_module(&reference(None, false), &applet_manifest_path, &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unpinned"), "{error}");

        // Explicitly allowing an unpinned module still loads it.
        load_program_module(&reference(None, true), &applet_manifest_path, &root).unwrap();

        // Editing the body after pinning is a hash mismatch.
        fs::write(
            &source_path,
            "define a program named normalize\n  accept text as text\n  run \"printf\" with arguments [\"changed\"]\n",
        )
        .unwrap();
        let error = load_program_module(&reference(Some(pin), false), &applet_manifest_path, &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains("hash mismatch"), "{error}");
    }

    #[test]
    fn package_lock_pin_anchors_the_lock_and_tampering_is_refused() {
        // The applet manifest names the lock pin under its JSON key.
        let pinned: ProgramModule = serde_json::from_value(serde_json::json!({
            "source": "src/library.program",
            "entry": "describe",
            "interface_version": 1,
            "package_manifest": "program.modules.json",
            "package_lock": "program.modules.lock.json",
            "package_lock_sha256": "1".repeat(64),
        }))
        .unwrap();
        assert!(pinned.validate().is_ok());
        // A lock pin on a direct-source descriptor is rejected.
        let direct: ProgramModule = serde_json::from_value(serde_json::json!({
            "source": "src/library.program",
            "entry": "describe",
            "interface_version": 1,
            "package_lock_sha256": "1".repeat(64),
        }))
        .unwrap();
        assert!(
            format!("{:#}", direct.validate().unwrap_err()).contains("requires package_manifest"),
            "direct-source lock pin"
        );
        // A malformed lock pin is rejected.
        let malformed: ProgramModule = serde_json::from_value(serde_json::json!({
            "source": "src/library.program",
            "entry": "describe",
            "interface_version": 1,
            "package_manifest": "program.modules.json",
            "package_lock": "program.modules.lock.json",
            "package_lock_sha256": "not-a-digest",
        }))
        .unwrap();
        assert!(
            format!("{:#}", malformed.validate().unwrap_err())
                .contains("package_lock_sha256 must be a 64-character"),
            "malformed lock pin"
        );

        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let manifest_path = write_package(
            &package_dir,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        );
        let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
        let lock_path = root.join("program.modules.lock.json");
        let lock_bytes = serde_json::to_vec_pretty(&loaded.lock_snapshot(&root).unwrap()).unwrap();
        fs::write(&lock_path, &lock_bytes).unwrap();
        let applet_manifest_path = root.join("applet.json");
        fs::write(&applet_manifest_path, "{}").unwrap();
        let reference = |package_lock_sha256: Option<String>| ProgramModule {
            source: PathBuf::from("example/src/library.program"),
            entry: "describe".into(),
            interface_version: 1,
            source_sha256: Some(loaded.source_sha256.clone()),
            allow_unpinned: false,
            package_manifest: Some(PathBuf::from("example/program.modules.json")),
            package_lock: Some(PathBuf::from("program.modules.lock.json")),
            package_manifest_sha256: None,
            package_lock_sha256,
        };

        // A matching lock pin loads.
        let first = load_program_module(
            &reference(Some(sha256_hex(&lock_bytes))),
            &applet_manifest_path,
            &root,
        )
        .unwrap();
        assert_eq!(first.source_sha256, loaded.source_sha256);

        // Editing the lock file after pinning refuses the run.
        fs::write(&lock_path, b"{}\n").unwrap();
        let error = load_program_module(
            &reference(Some(sha256_hex(&lock_bytes))),
            &applet_manifest_path,
            &root,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("package_lock_sha256"), "{error}");

        // A wrong pin never matches the lock on disk.
        fs::write(&lock_path, &lock_bytes).unwrap();
        let error = load_program_module(
            &reference(Some("0".repeat(64))),
            &applet_manifest_path,
            &root,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("hash mismatch"), "{error}");
    }

    #[test]
    fn filesystem_root_and_home_directory_module_roots_are_rejected() {
        // The filesystem root would trust every module path on the machine.
        let error =
            load_program_module_package(Path::new("/nonexistent.json"), Path::new("/"), None)
                .unwrap_err()
                .to_string();
        assert!(error.contains("filesystem root"), "{error}");

        // A home directory root would trust all of $HOME, which is exactly
        // what a catalog or single-file selector placed there would produce.
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        let Some(home) = home else {
            return;
        };
        let error = load_program_module_package(Path::new("nonexistent.json"), &home, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("home directory"), "{error}");

        // A dedicated directory keeps loading.
        let temp = tempdir().unwrap();
        assert!(reject_overly_broad_module_root(temp.path()).is_ok());
        assert!(
            reject_overly_broad_module_root(Path::new("/definitely-not-a-module-root")).is_ok()
        );
    }

    #[test]
    fn manifest_relative_path_rejects_parent_dir_and_lexical_escapes_fail_closed() {
        assert!(is_manifest_relative_path(Path::new("src/library.program")));
        assert!(is_manifest_relative_path(Path::new("./library.program")));
        assert!(!is_manifest_relative_path(Path::new("")));
        assert!(!is_manifest_relative_path(Path::new(
            "/abs/library.program"
        )));
        assert!(!is_manifest_relative_path(Path::new("../escape.program")));
        assert!(!is_manifest_relative_path(Path::new(
            "sub/../escape.program"
        )));

        let root = Path::new("/tmp/module-root");
        let nested = root.join("applets");
        assert!(ensure_lexically_inside_root(
            &nested,
            Path::new("../libs/mod.program"),
            root,
            "program module source"
        )
        .is_ok());
        assert!(ensure_lexically_inside_root(
            &nested,
            Path::new("../../outside.program"),
            root,
            "program module source"
        )
        .unwrap_err()
        .to_string()
        .contains("escapes allowed module root"));
        assert!(ensure_lexically_inside_root(
            &nested,
            Path::new("../../module-root/inside.program"),
            root,
            "program module source"
        )
        .unwrap_err()
        .to_string()
        .contains("escapes allowed module root"));
        assert!(ensure_lexically_inside_root(
            root,
            Path::new("../outside.program"),
            root,
            "program module source"
        )
        .unwrap_err()
        .to_string()
        .contains("escapes allowed module root"));
    }

    #[test]
    fn broad_home_subdirectories_and_temp_roots_are_rejected() {
        let home = Path::new("/home/tester");
        let temp = Path::new("/tmp");
        assert!(reject_overly_broad_module_root_with(Path::new("/"), Some(home), temp).is_err());
        assert!(reject_overly_broad_module_root_with(Path::new("/opt"), Some(home), temp).is_err());
        assert!(reject_overly_broad_module_root_with(temp, Some(home), temp).is_err());
        assert!(reject_overly_broad_module_root_with(home, Some(home), temp).is_err());
        assert!(
            reject_overly_broad_module_root_with(Path::new("/home"), Some(home), temp).is_err()
        );
        assert!(
            reject_overly_broad_module_root_with(&home.join("projects"), Some(home), temp)
                .unwrap_err()
                .to_string()
                .contains("broad home subdirectory")
        );
        assert!(
            reject_overly_broad_module_root_with(&home.join("Documents"), Some(home), temp)
                .is_err()
        );
        assert!(reject_overly_broad_module_root_with(
            &home.join("projects/my-tool/manifests"),
            Some(home),
            temp
        )
        .is_ok());
        assert!(reject_overly_broad_module_root_with(
            &temp.join("dedicated-catalog"),
            Some(home),
            temp
        )
        .is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn canonical_drive_paths_are_confined_but_drive_relative_paths_are_rejected() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        fs::create_dir_all(&root).unwrap();
        let inside = root.join("inside.program");
        let outside = temp.path().join("outside.program");
        fs::write(&inside, "inside").unwrap();
        fs::write(&outside, "outside").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let inside = fs::canonicalize(inside).unwrap();
        let outside = fs::canonicalize(outside).unwrap();

        assert_eq!(
            resolve_inside_root(&inside, &root, "module source").unwrap(),
            inside
        );
        assert!(resolve_inside_root(&outside, &root, "module source")
            .unwrap_err()
            .to_string()
            .contains("outside allowed module root"));

        let drive_relative = PathBuf::from(r"C:outside.program");
        assert!(!drive_relative.is_absolute());
        assert!(!is_manifest_relative_path(&drive_relative));
    }

    #[test]
    fn lock_and_loader_do_not_modify_package_files() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("modules");
        let package_dir = root.join("example");
        let manifest_path = write_package(
            &package_dir,
            "define a program named describe\n  accept text as text\n  run \"true\"\n",
        );
        let manifest_before = fs::read(&manifest_path).unwrap();
        let source_before = fs::read(package_dir.join("src/library.program")).unwrap();
        let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
        let lock = serde_json::to_vec_pretty(&loaded.lock_snapshot(&root).unwrap()).unwrap();
        assert!(!lock.is_empty());
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
        assert_eq!(
            fs::read(package_dir.join("src/library.program")).unwrap(),
            source_before
        );
    }

    #[test]
    fn listener_sources_require_a_named_external_command_or_are_rejected() {
        let source = "listen to test.source\nwhenever a line arrives as record\n  then cat\n";
        let program = crate::parser::parse(source).unwrap();
        let command = serde_json::json!({
            "name": "test.source",
            "binary": "/bin/cat",
            "parameters": {},
            "arguments": [],
            "contract": {"version": 1, "output": {"type": "bytes", "encoding": "raw"}}
        });
        let registry = crate::manifest::Registry::from_sources(&[command.to_string()]).unwrap();
        validate_program_module_listener_source(&program, &registry).unwrap();

        let remote = serde_json::json!({
            "name": "test.source",
            "binary": "@remote-applet",
            "parameters": {},
            "arguments": [],
            "contract": {
                "version": 1,
                "backend": "remote",
                "remote": {
                    "endpoint": "http://127.0.0.1:1",
                    "allow_loopback_http_fixture": true
                },
                "ports": {
                    "events": {
                        "line": {"schema": {"type": "text"}, "delivery": "events"}
                    }
                }
            }
        });
        let remote_registry =
            crate::manifest::Registry::from_sources(&[remote.to_string()]).unwrap();
        let error =
            validate_program_module_listener_source(&program, &remote_registry).unwrap_err();
        assert!(format!("{error:#}").contains("external native command applet"));

        let stdin = crate::parser::parse(
            "listen to stdin\nwhenever a line arrives as record\n  then cat\n",
        )
        .unwrap();
        let error = validate_program_module_listener_source(&stdin, &registry).unwrap_err();
        assert!(format!("{error:#}").contains("cannot read ambient stdin"));

        let direct = crate::parser::parse(
            "listen to \"cat\"\nwhenever a line arrives as record\n  then cat\n",
        )
        .unwrap();
        let error = validate_program_module_listener_source(&direct, &registry).unwrap_err();
        assert!(format!("{error:#}").contains("must name a registered native command applet"));
    }

    #[test]
    fn path_ports_supply_program_text_inputs() {
        let path_schema = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Path,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        assert!(port_schema_accepts_input(&path_schema, InputType::Text));
        assert!(port_schema_accepts_input(&path_schema, InputType::Never));

        let path_list_schema = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::List,
            nullable: false,
            items: Some(Box::new(path_schema)),
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        assert!(port_schema_accepts_input(
            &path_list_schema,
            InputType::TextList
        ));

        let signed = ValueSchema {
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
        let unsigned = ValueSchema {
            min_items: None,
            kind: OutputType::UnsignedInteger,
            ..signed.clone()
        };
        let usize_schema = ValueSchema {
            min_items: None,
            kind: OutputType::Usize,
            ..signed.clone()
        };
        let unsigned_list = ValueSchema {
            min_items: None,
            kind: OutputType::List,
            items: Some(Box::new(unsigned.clone())),
            ..signed.clone()
        };
        let usize_list = ValueSchema {
            min_items: None,
            kind: OutputType::List,
            items: Some(Box::new(usize_schema.clone())),
            ..signed.clone()
        };
        assert!(!port_schema_accepts_input(
            &signed,
            InputType::UnsignedInteger
        ));
        assert!(!port_schema_accepts_input(&unsigned, InputType::Integer));
        assert!(port_schema_accepts_input(
            &unsigned,
            InputType::UnsignedInteger
        ));
        assert!(!port_schema_accepts_input(
            &usize_schema,
            InputType::Integer
        ));
        assert!(port_schema_accepts_input(&usize_schema, InputType::Usize));
        assert!(port_schema_accepts_input(
            &usize_schema,
            InputType::UnsignedInteger
        ));
        assert_eq!(
            port_schema_accepts_input(&unsigned, InputType::Usize),
            usize::MAX as u128 == u64::MAX as u128
        );
        assert_eq!(
            port_schema_accepts_input(&unsigned_list, InputType::UsizeList),
            usize::MAX as u128 == u64::MAX as u128
        );
        assert!(port_schema_accepts_input(&usize_list, InputType::UsizeList));
        assert!(port_schema_accepts_input(
            &usize_list,
            InputType::UnsignedIntegerList
        ));
        assert_eq!(
            port_schema_accepts_input(&unsigned_list, InputType::UsizeList),
            usize::MAX as u128 == u64::MAX as u128
        );

        let narrow_usize_max = u32::MAX as u64;
        assert!(port_schema_accepts_input_with_usize_max(
            &usize_schema,
            InputType::UnsignedInteger,
            narrow_usize_max
        ));
        assert!(!port_schema_accepts_input_with_usize_max(
            &unsigned,
            InputType::Usize,
            narrow_usize_max
        ));
        assert!(port_schema_accepts_input_with_usize_max(
            &usize_schema,
            InputType::UnsignedInteger,
            u64::MAX
        ));
        assert!(port_schema_accepts_input_with_usize_max(
            &unsigned,
            InputType::Usize,
            u64::MAX
        ));
        assert!(port_schema_accepts_input_with_usize_max(
            &usize_list,
            InputType::UnsignedIntegerList,
            narrow_usize_max
        ));
        assert!(!port_schema_accepts_input_with_usize_max(
            &unsigned_list,
            InputType::UsizeList,
            narrow_usize_max
        ));
        assert!(port_schema_accepts_input_with_usize_max(
            &usize_list,
            InputType::UnsignedIntegerList,
            u64::MAX
        ));
        assert!(port_schema_accepts_input_with_usize_max(
            &unsigned_list,
            InputType::UsizeList,
            u64::MAX
        ));
    }

    #[test]
    fn generated_package_manifest_loads_through_package_loader() {
        let temp = tempdir().unwrap();
        let source = "define a program named echo_record\n  accept payload as json\n  then encode payload as json\n";
        let source_path = temp.path().join("echo.program");
        fs::write(&source_path, source).unwrap();
        let package_dir = temp.path().join("package");
        fs::create_dir(&package_dir).unwrap();

        let manifest = generate_program_module_manifest(
            &source_path,
            &package_dir,
            "examples.echo",
            "1.0.0",
            "echo_record",
        )
        .unwrap();
        let manifest_path = package_dir.join("program.modules.json");
        fs::write(&manifest_path, &manifest).unwrap();

        let loaded = load_program_module_package(&manifest_path, temp.path(), None).unwrap();
        assert_eq!(loaded.manifest.source, PathBuf::from("../echo.program"));
        assert_eq!(loaded.source_sha256, sha256_hex(source.as_bytes()));
        assert_eq!(loaded.manifest.source_sha256, loaded.source_sha256);
        let export = loaded.export("echo_record").unwrap();
        assert_eq!(
            export.export.inputs,
            vec![ProgramModuleInput {
                name: "payload".into(),
                kind: ProgramModuleInputType::Json,
                required: true,
                schema_path: None,
            }]
        );
        assert_eq!(export.export.output.kind, OutputType::Json);
        assert_eq!(export.export.lifecycle, ModuleLifecycle::OneShot);
        assert!(export.export.capabilities.is_empty());
    }

    #[test]
    fn generated_package_manifest_rejects_unknown_entry() {
        let temp = tempdir().unwrap();
        let source_path = temp.path().join("echo.program");
        fs::write(
            &source_path,
            "define a program named echo_record\n  accept payload as json\n  then encode payload as json\n",
        )
        .unwrap();
        let error = generate_program_module_manifest(
            &source_path,
            temp.path(),
            "examples.echo",
            "1.0.0",
            "missing",
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("does not define entry \"missing\""));
    }
}
