//! Desktop Entry and `mimeapps.list` applets over `crate::desktop_entry`:
//!
//! Pure text operations:
//! - `desktop.entry_get`
//! - `desktop.entry_set`
//! - `desktop.exec_argv`
//!
//! Filesystem operations (bounded non-blocking reads, sibling advisory locks,
//! atomic compare-and-swap writes):
//! - `desktop.entry_read`
//! - `desktop.entry_write`
//! - `desktop.default_for`
//! - `desktop.set_default`

use super::filesystem::{
    atomic_replace_locked, default_lock_path, hash, resolve_path, with_path_lock,
};
use super::{invalid, io_error, optional_bool, required_string, AppletError, ExecutionContext};
use crate::desktop_entry::{self, FieldContext, MimeApps, DESKTOP_ENTRY_GROUP};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Reads one key, unescaped, or returns null when the key is absent. `group` defaults
/// to `Desktop Entry` and may name any valid group (for example `Desktop Action new-window`).
/// With `locale`, localized keys are tried in POSIX specification order before the plain key.
pub(super) fn entry_get(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let text = required_string(args, "text")?;
    let key = required_key(args)?;
    let group = optional_group(args)?;
    let localized = match args.get("locale") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(locale)) => localized_keys(key, locale)?,
        Some(_) => return Err(invalid("args.locale must be a string")),
    };
    for candidate in &localized {
        if let Some(value) =
            desktop_entry::get_string_in(text, group, candidate).map_err(entry_error)?
        {
            context.checkpoint()?;
            return Ok(Value::String(value));
        }
    }
    let value = desktop_entry::get_string_in(text, group, key).map_err(entry_error)?;
    context.checkpoint()?;
    Ok(value.map_or(Value::Null, Value::String))
}

/// Sets one key to `value` in `group` (default `Desktop Entry`). A missing named group
/// is created at the end of the text. The reply holds the new text, or the original text
/// unchanged when the key already had that value.
pub(super) fn entry_set(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let text = required_string(args, "text")?;
    let key = required_key(args)?;
    let value = required_string(args, "value")?;
    let group = optional_group(args)?;
    let reply = match desktop_entry::set_string_in(text, group, key, value).map_err(entry_error)? {
        Some(updated) => json!({"changed": true, "text": updated}),
        None => json!({"changed": false, "text": text}),
    };
    context.checkpoint()?;
    Ok(reply)
}

/// Parses an unescaped `Exec` value (or, when `group` is supplied, reads `Exec` from that
/// group in full `.desktop` file `text`) and expands its field codes: `%f`, `%F`, `%u`, `%U`,
/// `%i` (via `icon` or entry `Icon`), `%c` (via `name` or localized entry `Name`), and `%k`
/// (via `location`). Substituted text is never re-parsed or split.
pub(super) fn exec_argv(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let text = required_string(args, "text")?;
    let files = string_list(args, "files")?;
    let urls = string_list(args, "urls")?;
    let explicit_icon = optional_nullable_string(args, "icon")?;
    let explicit_name = optional_nullable_string(args, "name")?;
    let location = optional_nullable_string(args, "location")?;
    let locale = optional_nullable_string(args, "locale")?;
    let explicit_group = optional_nullable_string(args, "group")?;

    let (exec_owned, entry_icon, entry_name);
    let exec_value = if let Some(group) = explicit_group {
        exec_owned = desktop_entry::get_string_in(text, group, "Exec")
            .map_err(entry_error)?
            .ok_or_else(|| invalid(format!("no Exec key in group {group:?}")))?;
        entry_icon = if explicit_icon.is_none() {
            desktop_entry::localized_string(text, "Icon", locale).map_err(entry_error)?
        } else {
            None
        };
        entry_name = if explicit_name.is_none() {
            desktop_entry::localized_string(text, "Name", locale).map_err(entry_error)?
        } else {
            None
        };
        exec_owned.as_str()
    } else {
        entry_icon = None;
        entry_name = None;
        text
    };

    let icon = explicit_icon
        .or(entry_icon.as_deref())
        .filter(|value| !value.is_empty());
    let name = explicit_name.or(entry_name.as_deref());
    let file_refs: Vec<&str> = files.iter().map(String::as_str).collect();
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let field_context = FieldContext {
        files: &file_refs,
        urls: &url_refs,
        icon,
        name,
        desktop_file: location,
    };
    let parsed = desktop_entry::parse_exec(exec_value).map_err(entry_error)?;
    let argv = desktop_entry::expand_exec(&parsed, &field_context).map_err(entry_error)?;
    context.checkpoint()?;
    Ok(json!(argv))
}

/// Reads a `.desktop` file by explicit `path` or by desktop file `id` searched across
/// `search_dirs` (or XDG applications directories). Validates line syntax and returns a
/// structured record including the expanded `exec_argv` (with `%i`, `%c`, `%k` filled from
/// the entry and resolved path).
pub(super) fn entry_read(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let explicit_path = optional_nullable_string(args, "path")?;
    let explicit_id = optional_nullable_string(args, "id")?;
    let group = optional_group(args)?;
    let locale = optional_nullable_string(args, "locale")?;
    let files = string_list(args, "files")?;
    let urls = string_list(args, "urls")?;

    let (resolved_path, resolved_id) = match (explicit_path, explicit_id) {
        (Some(_), Some(_)) => {
            return Err(invalid("pass only one of args.path or args.id"));
        }
        (None, None) => {
            return Err(invalid("args.path or args.id is required"));
        }
        (Some(raw_path), None) => {
            let path = resolve_path(raw_path, cwd);
            let id = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| desktop_entry::is_valid_desktop_id(name))
                .map(str::to_string);
            (path, id)
        }
        (None, Some(id)) => {
            if !desktop_entry::is_valid_desktop_id(id) {
                return Err(invalid(format!(
                    "args.id {id:?} is not a valid desktop file id"
                )));
            }
            let dirs = resolve_search_dirs(args, cwd)?;
            let found = desktop_entry::find_entry_file(id, &dirs)
                .map_err(entry_error)?
                .ok_or_else(|| {
                    super::absence("not_found", format!("desktop entry not found: {id}"))
                })?;
            (found, Some(id.to_string()))
        }
    };

    let bytes = read_regular_bytes(&resolved_path, context)?.ok_or_else(|| {
        super::absence(
            "not_found",
            format!("desktop entry does not exist: {}", resolved_path.display()),
        )
    })?;
    let text = String::from_utf8(bytes)
        .map_err(|error| invalid(format!("desktop entry is not UTF-8 text: {error}")))?;
    desktop_entry::validate(&text).map_err(entry_error)?;

    let entry_type = desktop_entry::get_string(&text, "Type").map_err(entry_error)?;
    let name = desktop_entry::localized_string(&text, "Name", locale).map_err(entry_error)?;
    let comment = desktop_entry::localized_string(&text, "Comment", locale).map_err(entry_error)?;
    let icon = desktop_entry::localized_string(&text, "Icon", locale).map_err(entry_error)?;
    let exec = desktop_entry::get_string_in(&text, group, "Exec").map_err(entry_error)?;
    let try_exec = desktop_entry::get_string(&text, "TryExec").map_err(entry_error)?;
    let mime_types = desktop_entry::get_list(&text, "MimeType")
        .map_err(entry_error)?
        .unwrap_or_default();
    let categories = desktop_entry::get_list(&text, "Categories")
        .map_err(entry_error)?
        .unwrap_or_default();
    let terminal = parse_optional_bool_key(&text, "Terminal")?;
    let no_display = parse_optional_bool_key(&text, "NoDisplay")?;
    let hidden = parse_optional_bool_key(&text, "Hidden")?;
    let startup_wm_class =
        desktop_entry::get_string(&text, "StartupWMClass").map_err(entry_error)?;
    let groups = desktop_entry::group_names(&text).map_err(entry_error)?;

    let path_text = resolved_path.to_string_lossy().into_owned();
    let exec_argv = match exec.as_deref() {
        Some(raw_exec) => {
            let file_refs: Vec<&str> = files.iter().map(String::as_str).collect();
            let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
            let icon_ref = icon.as_deref().filter(|value| !value.is_empty());
            let ctx = FieldContext {
                files: &file_refs,
                urls: &url_refs,
                icon: icon_ref,
                name: name.as_deref(),
                desktop_file: Some(path_text.as_str()),
            };
            let parsed = desktop_entry::parse_exec(raw_exec).map_err(entry_error)?;
            Some(desktop_entry::expand_exec(&parsed, &ctx).map_err(entry_error)?)
        }
        None => None,
    };

    context.checkpoint()?;
    Ok(json!({
        "path": path_text,
        "id": resolved_id,
        "type": entry_type,
        "name": name,
        "comment": comment,
        "icon": icon,
        "exec": exec,
        "exec_argv": exec_argv,
        "try_exec": try_exec,
        "mime_types": mime_types,
        "categories": categories,
        "terminal": terminal,
        "no_display": no_display,
        "hidden": hidden,
        "startup_wm_class": startup_wm_class,
        "groups": groups,
        "text": text,
    }))
}

/// Constructs or updates a spec-valid `.desktop` file from an `entries` map and/or typed
/// fields, validates it against the freedesktop specification, and writes it atomically
/// (mode `0755` on Unix when `executable` is true, else `0644`).
pub(super) fn entry_write(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let explicit_path = optional_nullable_string(args, "path")?;
    let explicit_id = optional_nullable_string(args, "id")?;
    let group = optional_group(args)?;
    let executable = optional_bool(args, "executable", false)?;
    let validate = optional_bool(args, "validate", true)?;
    let create_parents = optional_bool(args, "create_parents", true)?;

    if let Some(id) = explicit_id {
        if !desktop_entry::is_valid_desktop_id(id) {
            return Err(invalid(format!(
                "args.id {id:?} is not a valid desktop file id"
            )));
        }
    }
    let path = match (explicit_path, explicit_id) {
        (Some(raw_path), _) => resolve_path(raw_path, cwd),
        (None, Some(id)) => desktop_entry::default_search_dirs()
            .into_iter()
            .next()
            .ok_or_else(|| {
                invalid("neither XDG_DATA_HOME nor HOME is set; pass args.path explicitly")
            })?
            .join(id),
        (None, None) => {
            return Err(invalid("args.path or args.id is required"));
        }
    };

    let current = read_current(&path, context)?;
    let mut text = match current.as_ref() {
        Some(existing) => String::from_utf8(existing.bytes.clone())
            .map_err(|error| invalid(format!("existing desktop entry is not UTF-8: {error}")))?,
        None => String::new(),
    };
    if !text.is_empty() {
        desktop_entry::validate(&text).map_err(entry_error)?;
    }

    let entries_has_type = args
        .get("entries")
        .and_then(Value::as_object)
        .is_some_and(|map| map.contains_key("Type"));
    let args_has_type = matches!(args.get("type"), Some(Value::String(_)));
    if current.is_none() && group == DESKTOP_ENTRY_GROUP && !entries_has_type && !args_has_type {
        if let Some(updated) = desktop_entry::set_string_in(&text, group, "Type", "Application")
            .map_err(entry_error)?
        {
            text = updated;
        }
    }

    if let Some(entries_value) = args.get("entries") {
        let Some(entries) = entries_value.as_object() else {
            return Err(invalid("args.entries must be a record"));
        };
        for (key, value) in entries {
            if !desktop_entry::is_valid_key(key) {
                return Err(invalid(format!(
                    "args.entries key {key:?} is not a valid key name"
                )));
            }
            match value {
                Value::String(item) => {
                    if let Some(updated) = desktop_entry::set_string_in(&text, group, key, item)
                        .map_err(entry_error)?
                    {
                        text = updated;
                    }
                }
                Value::Bool(flag) => {
                    let encoded = if *flag { "true" } else { "false" };
                    if let Some(updated) = desktop_entry::set_string_in(&text, group, key, encoded)
                        .map_err(entry_error)?
                    {
                        text = updated;
                    }
                }
                Value::Array(items) => {
                    let mut strings = Vec::with_capacity(items.len());
                    for item in items {
                        let Some(raw) = item.as_str() else {
                            return Err(invalid(format!(
                                "args.entries.{key} must be a list of strings"
                            )));
                        };
                        if key == "MimeType" && !desktop_entry::is_valid_mime_type(raw) {
                            return Err(invalid(format!("invalid MIME type in MimeType: {raw:?}")));
                        }
                        strings.push(raw);
                    }
                    if let Some(updated) = desktop_entry::set_list_in(&text, group, key, &strings)
                        .map_err(entry_error)?
                    {
                        text = updated;
                    }
                }
                _ => {
                    return Err(invalid(format!(
                        "args.entries.{key} must be a string, boolean, or list of strings"
                    )));
                }
            }
        }
    }

    for (arg_name, key_name) in [
        ("type", "Type"),
        ("name", "Name"),
        ("icon", "Icon"),
        ("comment", "Comment"),
        ("startup_wm_class", "StartupWMClass"),
        ("try_exec", "TryExec"),
    ] {
        if let Some(value) = optional_nullable_string(args, arg_name)? {
            if let Some(updated) =
                desktop_entry::set_string_in(&text, group, key_name, value).map_err(entry_error)?
            {
                text = updated;
            }
        }
    }

    if let Some(exec_value) = args.get("exec") {
        if !exec_value.is_null() {
            let argv = string_list(args, "exec")?;
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let encoded = desktop_entry::exec_text(&refs);
            if let Some(updated) =
                desktop_entry::set_string_in(&text, group, "Exec", &encoded).map_err(entry_error)?
            {
                text = updated;
            }
        }
    }

    if let Some(mime_value) = args.get("mime_types") {
        if !mime_value.is_null() {
            let items = string_list(args, "mime_types")?;
            for mime in &items {
                if !desktop_entry::is_valid_mime_type(mime) {
                    return Err(invalid(format!(
                        "args.mime_types contains invalid MIME type {mime:?}"
                    )));
                }
            }
            let refs: Vec<&str> = items.iter().map(String::as_str).collect();
            if let Some(updated) =
                desktop_entry::set_list_in(&text, group, "MimeType", &refs).map_err(entry_error)?
            {
                text = updated;
            }
        }
    }

    if let Some(cat_value) = args.get("categories") {
        if !cat_value.is_null() {
            let items = string_list(args, "categories")?;
            let refs: Vec<&str> = items.iter().map(String::as_str).collect();
            if let Some(updated) = desktop_entry::set_list_in(&text, group, "Categories", &refs)
                .map_err(entry_error)?
            {
                text = updated;
            }
        }
    }

    for (arg_name, key_name) in [("terminal", "Terminal"), ("no_display", "NoDisplay")] {
        if let Some(flag) = optional_nullable_bool(args, arg_name)? {
            let encoded = if flag { "true" } else { "false" };
            if let Some(updated) = desktop_entry::set_string_in(&text, group, key_name, encoded)
                .map_err(entry_error)?
            {
                text = updated;
            }
        }
    }

    if validate {
        desktop_entry::validate_entry_semantic(&text).map_err(entry_error)?;
    } else {
        desktop_entry::validate(&text).map_err(entry_error)?;
    }

    let target_mode = if executable { 0o755 } else { 0o644 };
    let content_matches = current
        .as_ref()
        .is_some_and(|existing| existing.bytes == text.as_bytes());
    let mode_matches = if cfg!(unix) {
        current
            .as_ref()
            .and_then(|existing| existing.mode)
            .is_some_and(|actual| actual == target_mode)
    } else {
        true
    };
    let changed = !(content_matches && mode_matches);
    if changed {
        if create_parents {
            ensure_parent_dir(&path)?;
        }
        let expected = expected_hash(current.as_ref());
        let mode = cfg!(unix).then_some(target_mode);
        write_locked(&path, text.as_bytes(), &expected, mode, context)?;
    }

    context.checkpoint()?;
    Ok(json!({
        "path": path.to_string_lossy().into_owned(),
        "changed": changed,
        "validated": validate,
        "mode_applied": cfg!(unix),
        "text": text,
    }))
}

/// Looks up the default `.desktop` file id and ordered associations for `mime_type`
/// across `mimeapps_paths` (or the XDG `mimeapps.list` precedence list).
pub(super) fn default_for(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let mime_type = required_string(args, "mime_type")?;
    if !desktop_entry::is_valid_mime_type(mime_type) {
        return Err(invalid(format!(
            "args.mime_type {mime_type:?} is not a valid MIME type"
        )));
    }
    let paths = resolve_mimeapps_paths(args, cwd)?;
    let mut loaded: Vec<(PathBuf, MimeApps)> = Vec::new();
    for path in &paths {
        context.checkpoint()?;
        let Some(bytes) = read_regular_bytes(path, context)? else {
            continue;
        };
        let text = String::from_utf8(bytes).map_err(|error| {
            invalid(format!(
                "mimeapps file {} is not UTF-8 text: {error}",
                path.display()
            ))
        })?;
        let parsed = desktop_entry::parse_mimeapps(&text).map_err(entry_error)?;
        loaded.push((path.clone(), parsed));
    }
    let lists: Vec<MimeApps> = loaded.iter().map(|(_, list)| list.clone()).collect();
    let mut default = None;
    let mut source = None;
    for (index, (path, _)) in loaded.iter().enumerate() {
        if let Some(id) = desktop_entry::default_for(mime_type, &lists[..=index]) {
            default = Some(id);
            source = Some(path.to_string_lossy().into_owned());
            break;
        }
    }
    let associations = desktop_entry::associations_for(mime_type, &lists);
    context.checkpoint()?;
    Ok(json!({
        "mime_type": mime_type,
        "default": default,
        "associations": associations,
        "source": source,
    }))
}

/// Atomically updates `[Default Applications]` in `path` (default
/// `$XDG_CONFIG_HOME/mimeapps.list` or `$HOME/.config/mimeapps.list`) so `desktop_id`
/// is the first default for `mime_type`.
pub(super) fn set_default(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let mime_type = required_string(args, "mime_type")?;
    if !desktop_entry::is_valid_mime_type(mime_type) {
        return Err(invalid(format!(
            "args.mime_type {mime_type:?} is not a valid MIME type"
        )));
    }
    let desktop_id = required_string(args, "desktop_id")?;
    if !desktop_entry::is_valid_desktop_id(desktop_id) {
        return Err(invalid(format!(
            "args.desktop_id {desktop_id:?} is not a valid desktop file id"
        )));
    }
    let path = match optional_nullable_string(args, "path")? {
        Some(raw_path) => resolve_path(raw_path, cwd),
        None => desktop_entry::default_user_mimeapps_path().ok_or_else(|| {
            invalid("neither XDG_CONFIG_HOME nor HOME is set; pass args.path explicitly")
        })?,
    };
    let current = read_current(&path, context)?;
    let existing = match current.as_ref() {
        Some(state) => String::from_utf8(state.bytes.clone())
            .map_err(|error| invalid(format!("existing mimeapps.list is not UTF-8: {error}")))?,
        None => String::new(),
    };
    let updated =
        desktop_entry::set_default_text(&existing, mime_type, desktop_id).map_err(entry_error)?;
    let changed = if let Some(new_text) = updated {
        ensure_parent_dir(&path)?;
        let expected = expected_hash(current.as_ref());
        let mode = cfg!(unix).then_some(0o644);
        write_locked(&path, new_text.as_bytes(), &expected, mode, context)?;
        true
    } else {
        false
    };
    context.checkpoint()?;
    Ok(json!({
        "path": path.to_string_lossy().into_owned(),
        "mime_type": mime_type,
        "desktop_id": desktop_id,
        "changed": changed,
    }))
}

struct Current {
    bytes: Vec<u8>,
    mode: Option<u32>,
}

fn read_regular_bytes(
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Option<Vec<u8>>, AppletError> {
    context.checkpoint()?;
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
    };
    if !metadata.is_file() {
        return Err(invalid(format!(
            "path is not a regular file: {}",
            path.display()
        )));
    }
    let mut file = super::open_regular_input(path, path, false, context)?;
    let mut bytes = Vec::new();
    let limit = (MAX_FILE_BYTES + 1) as u64;
    file.by_ref()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(error, format!("reading {}", path.display())))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "file exceeds the {MAX_FILE_BYTES}-byte limit: {}",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

fn read_current(
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Option<Current>, AppletError> {
    let Some(bytes) = read_regular_bytes(path, context)? else {
        return Ok(None);
    };
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    Ok(Some(Current { bytes, mode }))
}

fn expected_hash(current: Option<&Current>) -> String {
    current.map_or_else(|| "missing".to_owned(), |state| hash(&state.bytes))
}

fn ensure_parent_dir(path: &Path) -> Result<(), AppletError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|error| io_error(error, format!("creating {}", parent.display())))?;
    }
    Ok(())
}

fn write_locked(
    path: &Path,
    content: &[u8],
    expected: &str,
    mode: Option<u32>,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let lock = default_lock_path(path)?;
    with_path_lock(&lock, LOCK_TIMEOUT, context, || {
        let (policy, mode) = match mode {
            Some(mode) if cfg!(unix) => ("exact", Some(mode)),
            _ => ("preserve", None),
        };
        atomic_replace_locked(path, content, expected, "preserve", policy, mode, context)
            .map(|_| ())
    })
}

fn resolve_search_dirs(args: &Map<String, Value>, cwd: &Path) -> Result<Vec<PathBuf>, AppletError> {
    match args.get("search_dirs") {
        None | Some(Value::Null) => Ok(desktop_entry::default_search_dirs()),
        Some(_) => {
            let dirs = string_list(args, "search_dirs")?;
            Ok(dirs
                .into_iter()
                .map(|dir| resolve_path(&dir, cwd))
                .collect())
        }
    }
}

fn resolve_mimeapps_paths(
    args: &Map<String, Value>,
    cwd: &Path,
) -> Result<Vec<PathBuf>, AppletError> {
    match args.get("mimeapps_paths") {
        None | Some(Value::Null) => Ok(desktop_entry::default_mimeapps_paths()),
        Some(_) => {
            let paths = string_list(args, "mimeapps_paths")?;
            Ok(paths
                .into_iter()
                .map(|path| resolve_path(&path, cwd))
                .collect())
        }
    }
}

fn parse_optional_bool_key(text: &str, key: &str) -> Result<Option<bool>, AppletError> {
    match desktop_entry::get_string(text, key).map_err(entry_error)? {
        None => Ok(None),
        Some(value) if value == "true" => Ok(Some(true)),
        Some(value) if value == "false" => Ok(Some(false)),
        Some(other) => Err(invalid(format!(
            "desktop entry: {key} must be true or false; got {other:?}"
        ))),
    }
}

fn entry_error(error: desktop_entry::DesktopError) -> AppletError {
    invalid(format!("desktop entry: {error}"))
}

fn required_key(args: &Map<String, Value>) -> Result<&str, AppletError> {
    let key = required_string(args, "key")?;
    if desktop_entry::is_valid_key(key) {
        Ok(key)
    } else {
        Err(invalid(format!("args.key {key:?} is not a valid key name")))
    }
}

fn optional_group(args: &Map<String, Value>) -> Result<&str, AppletError> {
    match args.get("group") {
        None | Some(Value::Null) => Ok(DESKTOP_ENTRY_GROUP),
        Some(Value::String(group)) => Ok(group.as_str()),
        Some(_) => Err(invalid("args.group must be a string")),
    }
}

fn optional_nullable_string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn optional_nullable_bool(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<bool>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("args.{name} must be a boolean"))),
    }
}

/// The localized keys to try for `locale`, most specific first, following the
/// Desktop Entry specification order.
fn localized_keys(key: &str, locale: &str) -> Result<Vec<String>, AppletError> {
    if key.contains('[') {
        return Err(invalid(
            "args.key must be a plain key when args.locale is given",
        ));
    }
    desktop_entry::locale_candidates(locale)
        .into_iter()
        .map(|suffix| {
            let candidate = format!("{key}[{suffix}]");
            if desktop_entry::is_valid_key(&candidate) {
                Ok(candidate)
            } else {
                Err(invalid(format!(
                    "args.locale {locale:?} is not a valid locale"
                )))
            }
        })
        .collect()
}

/// An optional list of strings. Absent or null is an empty list.
fn string_list(args: &Map<String, Value>, name: &str) -> Result<Vec<String>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid(format!("args.{name} must be a list of strings")))
            })
            .collect(),
        Some(_) => Err(invalid(format!("args.{name} must be a list of strings"))),
    }
}
