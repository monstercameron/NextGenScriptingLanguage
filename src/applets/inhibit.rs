//! The `inhibit.*` applets: acquire, release, and list runtime-owned logind
//! inhibitors backed by `crate::runtime::inhibit::InhibitorRegistry` (#347).

use super::{
    failed, invalid, optional_bool, optional_string, required_string, AppletError, ExecutionContext,
};
use crate::runtime::inhibit::{self, InhibitorInfo};
use serde_json::{json, Map, Value};

const DEFAULT_WHO: &str = "execute";
const DRY_RUN_ID: &str = "dry-run";

fn what_argument(args: &Map<String, Value>) -> Result<Vec<String>, AppletError> {
    let items = args
        .get("what")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.what must be a list of strings"))?;
    let mut raw = Vec::with_capacity(items.len());
    for item in items {
        let value = item
            .as_str()
            .ok_or_else(|| invalid("args.what items must be strings"))?;
        raw.push(value);
    }
    inhibit::validate_what(&raw).map_err(|error| invalid(format!("inhibit.acquire: {error:#}")))
}

pub(super) fn acquire(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let what = what_argument(args)?;
    let what_refs: Vec<&str> = what.iter().map(String::as_str).collect();
    let who = optional_string(args, "who", DEFAULT_WHO)?;
    inhibit::validate_label("who", who)
        .map_err(|error| invalid(format!("inhibit.acquire: {error:#}")))?;
    let why = required_string(args, "why")?;
    inhibit::validate_label("why", why)
        .map_err(|error| invalid(format!("inhibit.acquire: {error:#}")))?;
    let mode_text = optional_string(args, "mode", "block")?;
    let mode = inhibit::validate_mode(mode_text)
        .map_err(|error| invalid(format!("inhibit.acquire: {error:#}")))?;
    let dry_run = optional_bool(args, "dry_run", false)?;

    context.checkpoint()?;
    if dry_run {
        let argv = inhibit::build_hold_argv(&what_refs, who, why, mode)
            .map_err(|error| invalid(format!("inhibit.acquire: {error:#}")))?;
        return Ok(json!({
            "outcome": "planned",
            "acquired": false,
            "dry_run": true,
            "id": DRY_RUN_ID,
            "what": what,
            "who": who,
            "why": why,
            "mode": mode.as_str(),
            "backend": "dry_run",
            "argv": argv,
        }));
    }

    let info = inhibit::global_inhibitors()
        .acquire_systemd_inhibit(&what_refs, who, why, mode)
        .map_err(|error| failed("inhibit_failed", format!("inhibit.acquire: {error:#}")))?;
    context.checkpoint()?;
    Ok(json!({
        "outcome": "ok",
        "acquired": true,
        "dry_run": false,
        "id": info.id,
        "what": info.what,
        "who": info.who,
        "why": info.why,
        "mode": info.mode.as_str(),
        "backend": info.backend,
        "argv": info.argv,
    }))
}

pub(super) fn release(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let id = required_string(args, "id")?;
    inhibit::validate_label("id", id)
        .map_err(|error| invalid(format!("inhibit.release: {error:#}")))?;
    let dry_run = optional_bool(args, "dry_run", false)?;

    context.checkpoint()?;
    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "released": false,
            "dry_run": true,
            "id": id,
        }));
    }

    let released = inhibit::global_inhibitors().release(id);
    context.checkpoint()?;
    Ok(json!({
        "outcome": if released { "ok" } else { "absent" },
        "released": released,
        "dry_run": false,
        "id": id,
    }))
}

pub(super) fn list(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let argv = inhibit::systemd_inhibit_list_argv();

    context.checkpoint()?;
    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "dry_run": true,
            "count": 0,
            "inhibitors": [],
            "argv": argv,
        }));
    }

    let items: Vec<Value> = inhibit::global_inhibitors()
        .list()
        .iter()
        .map(InhibitorInfo::to_json)
        .collect();
    context.checkpoint()?;
    Ok(json!({
        "outcome": "ok",
        "dry_run": false,
        "count": items.len(),
        "inhibitors": items,
        "argv": argv,
    }))
}
