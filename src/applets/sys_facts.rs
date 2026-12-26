//! `sys.*`: applet wrappers over `crate::sysfacts`.
//!
//! The library reads system files only below `root` and executes nothing. The
//! optional `root` argument (absolute, default `/`) lets tests and chroots stand
//! in for the live system.

use super::{failed, invalid, AppletError, ExecutionContext};
use crate::sysfacts::{pci_class_matches, pci_vendor_matches, MatchCriteria};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The optional `root` argument: an absolute directory, `/` when absent.
pub(super) fn root_argument(args: &Map<String, Value>) -> Result<PathBuf, AppletError> {
    match args.get("root") {
        None => Ok(PathBuf::from("/")),
        Some(Value::String(root)) if Path::new(root).is_absolute() => Ok(PathBuf::from(root)),
        Some(_) => Err(invalid("args.root must be an absolute path")),
    }
}

fn opt_string(args: &Map<String, Value>, name: &str) -> Result<Option<String>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn opt_bool(args: &Map<String, Value>, name: &str) -> Result<Option<bool>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(invalid(format!("args.{name} must be a boolean"))),
    }
}

pub(super) fn facts(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = root_argument(args)?;
    let facts = crate::sysfacts::facts(&root);
    context.checkpoint()?;
    serde_json::to_value(facts)
        .map_err(|error| failed("io_error", format!("encoding sys.facts: {error}")))
}

pub(super) fn pci(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = root_argument(args)?;
    let class_filter = opt_string(args, "class")?;
    let vendor_filter = opt_string(args, "vendor")?;
    let devices: Vec<_> = crate::sysfacts::pci_devices(&root)
        .into_iter()
        .filter(|dev| match class_filter.as_deref() {
            Some(filter) => pci_class_matches(dev.class.as_deref(), filter),
            None => true,
        })
        .filter(|dev| match vendor_filter.as_deref() {
            Some(filter) => {
                pci_vendor_matches(dev.vendor.as_deref(), dev.vendor_name.as_deref(), filter)
            }
            None => true,
        })
        .collect();
    context.checkpoint()?;
    serde_json::to_value(devices)
        .map_err(|error| failed("io_error", format!("encoding sys.pci: {error}")))
}

pub(super) fn gpus(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = root_argument(args)?;
    let gpus = crate::sysfacts::gpus(&root);
    context.checkpoint()?;
    serde_json::to_value(gpus)
        .map_err(|error| failed("io_error", format!("encoding sys.gpus: {error}")))
}

pub(super) fn input_devices(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = root_argument(args)?;
    let devices = crate::sysfacts::input_devices(&root);
    context.checkpoint()?;
    serde_json::to_value(devices)
        .map_err(|error| failed("io_error", format!("encoding sys.input_devices: {error}")))
}

pub(super) fn sys_match(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = root_argument(args)?;
    let criteria = MatchCriteria {
        platform: opt_string(args, "platform")?,
        arch: opt_string(args, "arch")?,
        cpu_vendor: opt_string(args, "cpu_vendor")?,
        gpu_vendor: opt_string(args, "gpu_vendor")?,
        is_laptop: opt_bool(args, "is_laptop")?,
        is_vm: opt_bool(args, "is_vm")?,
        os_id: opt_string(args, "os_id")?,
        dmi_vendor: opt_string(args, "dmi_vendor")?,
        dmi_product: opt_string(args, "dmi_product")?,
        pci_vendor: opt_string(args, "pci_vendor")?,
        pci_device: opt_string(args, "pci_device")?,
    };
    let facts = crate::sysfacts::facts(&root);
    let result = crate::sysfacts::match_facts(&facts, &criteria);
    context.checkpoint()?;
    serde_json::to_value(result)
        .map_err(|error| failed("io_error", format!("encoding sys.match: {error}")))
}
