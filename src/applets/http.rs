//! In-process HTTP applets (`http.request`, `http.get`, `http.download`).
//!
//! Live requests delegate to [`crate::remote`] (behind `--features remote`) so
//! URL validation, per-hop origin authorization, SSRF pinning, proxy disabling,
//! cross-origin sensitive-header stripping, bounded `Retry-After` retries, and
//! size limits all share one implementation. `dry_run` and `fixture_response`
//! work in every build without opening a socket, keeping manifest examples and
//! offline replay deterministic.

use super::{
    failed, invalid, io_error, optional_bool, optional_string, optional_u64, required_string,
    AppletError, AppletErrorKind, ExecutionContext,
};
use crate::capabilities::{is_sensitive_http_header_with_extra, REDACTED_HEADER_VALUE};
use crate::contracts::{EffectCertainty, HttpErrorInfo, RemoteError, RemoteErrorKind};
use crate::ssrf;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_REQUEST_MAX_BYTES: usize = 1_048_576;
const DEFAULT_DOWNLOAD_MAX_BYTES: usize = 64 * 1_048_576;
const DEFAULT_MAX_REDIRECTS: u8 = 5;
const MAX_REDIRECTS: u8 = 10;
const MAX_RETRIES: u8 = 5;
const DEFAULT_MAX_RETRY_AFTER_MS: u64 = 30_000;
const MAX_HEADERS: usize = 128;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const ALLOWED_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// Validated HTTP(S) URL with canonical origin extracted without requiring
/// `feature = "remote"`.
struct ParsedUrl {
    url: String,
    origin: String,
    host: String,
}

/// Offline replay payload supplied via `fixture_response`.
struct FixtureResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Parsed request parameters shared by `http.request` and `http.get`.
struct RequestSpec {
    method: String,
    parsed_url: ParsedUrl,
    headers: Vec<(String, String)>,
    secret_headers: Vec<String>,
    body: Option<Vec<u8>>,
    parse_json: bool,
    timeout_ms: u64,
    max_bytes: usize,
    max_redirects: u8,
    max_retries: u8,
    honor_retry_after: bool,
    max_retry_after_ms: u64,
    allow_loopback_http: bool,
    dry_run: bool,
    fixture_response: Option<FixtureResponse>,
}

/// Parsed parameters for `http.download`.
struct DownloadSpec {
    parsed_url: ParsedUrl,
    raw_path: String,
    expected_sha256: Option<String>,
    resume: bool,
    headers: Vec<(String, String)>,
    secret_headers: Vec<String>,
    timeout_ms: u64,
    max_bytes: usize,
    max_redirects: u8,
    max_retries: u8,
    honor_retry_after: bool,
    max_retry_after_ms: u64,
    allow_loopback_http: bool,
    dry_run: bool,
    fixture_response: Option<FixtureResponse>,
}

/// Execute `http.request` using the fail-closed default SSRF authorizer.
pub(super) fn request(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let allow_loopback = optional_bool(args, "allow_loopback_http", false)?;
    let default_auth = default_authorizer(allow_loopback);
    request_with_authorizer(args, input, context, &default_auth)
}

/// Execute `http.request` with a caller-supplied per-hop origin authorizer
/// (typically backed by `capabilities::authorize_http_origin_with_headers`).
pub(super) fn request_with_authorizer(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let method = optional_string(args, "method", "GET")?;
    let spec = parse_request_spec(args, input, method)?;
    execute_request(&spec, context, authorize)
}

/// Execute `http.get` using the fail-closed default SSRF authorizer.
pub(super) fn get(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let allow_loopback = optional_bool(args, "allow_loopback_http", false)?;
    let default_auth = default_authorizer(allow_loopback);
    get_with_authorizer(args, context, &default_auth)
}

/// Execute `http.get` with a caller-supplied per-hop origin authorizer.
pub(super) fn get_with_authorizer(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    if args.contains_key("method") {
        return Err(invalid("http.get does not accept args.method"));
    }
    if args.contains_key("body") || args.contains_key("json_body") {
        return Err(invalid("http.get does not accept a request body"));
    }
    let spec = parse_request_spec(args, b"", "GET")?;
    execute_request(&spec, context, authorize)
}

/// Execute `http.download` using the fail-closed default SSRF authorizer.
pub(super) fn download(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let allow_loopback = optional_bool(args, "allow_loopback_http", false)?;
    let default_auth = default_authorizer(allow_loopback);
    download_with_authorizer(args, cwd, context, &default_auth)
}

/// Execute `http.download` with a caller-supplied per-hop origin authorizer.
pub(super) fn download_with_authorizer(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let spec = parse_download_spec(args)?;
    let request_headers = headers_to_redacted_json(&spec.headers, &spec.secret_headers);

    if spec.dry_run {
        return Ok(json!({
            "dry_run": true,
            "url": spec.parsed_url.url,
            "origin": spec.parsed_url.origin,
            "path": spec.raw_path,
            "status": Value::Null,
            "status_class": Value::Null,
            "error_code": Value::Null,
            "bytes_written": 0,
            "resumed_from": 0,
            "sha256": Value::Null,
            "verified": Value::Null,
            "request_headers": request_headers,
        }));
    }

    let target_path = crate::applets::filesystem::resolve_path(&spec.raw_path, cwd);
    let (parent, part_path) = validate_download_target(&target_path)?;
    if !parent.exists() {
        return Err(super::absence(
            "not_found",
            format!(
                "download destination directory does not exist: {}",
                parent.display()
            ),
        ));
    }

    let mut resumed_from = if spec.resume {
        existing_part_len(&part_path, spec.max_bytes as u64)?
    } else {
        remove_part_if_exists(&part_path)?;
        0
    };

    let (status, bytes_written, effective_resume) = if let Some(fixture) = &spec.fixture_response {
        if !(200..=299).contains(&fixture.status) {
            return Err(http_status_error(fixture.status));
        }
        if fixture.body.len() > spec.max_bytes {
            return Err(failed(
                "response_too_large",
                format!("fixture download body exceeds {} bytes", spec.max_bytes),
            ));
        }
        let mut part_file = create_or_truncate_part(&part_path)?;
        part_file
            .write_all(&fixture.body)
            .map_err(|error| io_error(error, format!("writing {}", part_path.display())))?;
        part_file
            .sync_all()
            .map_err(|error| io_error(error, format!("syncing {}", part_path.display())))?;
        (fixture.status, fixture.body.len() as u64, 0_u64)
    } else {
        stream_download_to_part(&spec, &part_path, &mut resumed_from, context, authorize)?
    };

    context.checkpoint()?;
    let actual_sha256 = sha256_file(&part_path, context)?;
    let verified = if let Some(expected) = &spec.expected_sha256 {
        if actual_sha256 != *expected {
            let _ = fs::remove_file(&part_path);
            return Err(failed(
                "sha256_mismatch",
                format!("downloaded SHA-256 {actual_sha256} does not match expected {expected}"),
            ));
        }
        true
    } else {
        false
    };

    context.checkpoint()?;
    crate::platform::replace_file(&part_path, &target_path).map_err(|error| {
        if error.published {
            failed(
                "uncertain_effect",
                format!(
                    "download published to {} but its directory entry may not be durable: {}",
                    target_path.display(),
                    error.error
                ),
            )
        } else {
            failed(
                "uncertain_effect",
                format!(
                    "could not publish download to {}: {}",
                    target_path.display(),
                    error.error
                ),
            )
        }
    })?;
    sync_parent_dir(parent)?;

    let info = HttpErrorInfo::from_status(status);
    Ok(json!({
        "dry_run": false,
        "url": spec.parsed_url.url,
        "origin": spec.parsed_url.origin,
        "path": spec.raw_path,
        "status": status,
        "status_class": info.class,
        "error_code": info.code,
        "bytes_written": bytes_written,
        "resumed_from": effective_resume,
        "sha256": actual_sha256,
        "verified": verified,
        "request_headers": request_headers,
    }))
}

fn execute_request(
    spec: &RequestSpec,
    context: &ExecutionContext<'_>,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<Value, AppletError> {
    let request_headers = headers_to_redacted_json(&spec.headers, &spec.secret_headers);

    if spec.dry_run {
        return Ok(json!({
            "dry_run": true,
            "method": spec.method,
            "url": spec.parsed_url.url,
            "origin": spec.parsed_url.origin,
            "status": Value::Null,
            "status_class": Value::Null,
            "error_code": Value::Null,
            "ok": Value::Null,
            "headers": json!({}),
            "request_headers": request_headers,
            "body": Value::Null,
            "json": Value::Null,
            "byte_length": 0,
            "truncated": false,
        }));
    }

    let (status, raw_headers, body_bytes) = if let Some(fixture) = &spec.fixture_response {
        if fixture.body.len() > spec.max_bytes {
            return Err(failed(
                "response_too_large",
                format!("fixture response body exceeds {} bytes", spec.max_bytes),
            ));
        }
        (
            fixture.status,
            fixture.headers.clone(),
            fixture.body.clone(),
        )
    } else {
        perform_live_request(spec, context, authorize)?
    };

    context.checkpoint()?;
    let info = HttpErrorInfo::from_status(status);
    let ok = (200..=299).contains(&status);
    let parsed_json = if spec.parse_json && !body_bytes.is_empty() {
        Some(
            serde_json::from_slice::<Value>(&body_bytes).map_err(|error| {
                failed(
                    "invalid_json",
                    format!("response is not valid JSON: {error}"),
                )
            })?,
        )
    } else {
        None
    };
    let response_headers = headers_to_redacted_json(&raw_headers, &spec.secret_headers);
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();

    Ok(json!({
        "dry_run": false,
        "method": spec.method,
        "url": spec.parsed_url.url,
        "origin": spec.parsed_url.origin,
        "status": status,
        "status_class": info.class,
        "error_code": info.code,
        "ok": ok,
        "headers": response_headers,
        "request_headers": request_headers,
        "body": body_text,
        "json": parsed_json.unwrap_or(Value::Null),
        "byte_length": body_bytes.len(),
        "truncated": false,
    }))
}

#[cfg(feature = "remote")]
fn perform_live_request(
    spec: &RequestSpec,
    _context: &ExecutionContext<'_>,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), AppletError> {
    use crate::remote::{http_request, HttpMethod, HttpRequestOptions};
    let method = HttpMethod::parse(&spec.method)
        .ok_or_else(|| invalid(format!("unsupported HTTP method {:?}", spec.method)))?;
    let options = HttpRequestOptions {
        method,
        headers: spec.headers.clone(),
        secret_headers: spec.secret_headers.clone(),
        body: spec.body.clone(),
        timeout_ms: spec.timeout_ms,
        max_bytes: spec.max_bytes,
        max_redirects: spec.max_redirects,
        max_retries: spec.max_retries,
        honor_retry_after: spec.honor_retry_after,
        max_retry_after_ms: spec.max_retry_after_ms,
        retry_non_idempotent: false,
        allow_loopback_http_fixture: spec.allow_loopback_http,
        resolver_helper: std::env::current_exe().ok(),
    };
    let response =
        http_request(&spec.parsed_url.url, &options, authorize).map_err(map_remote_error)?;
    Ok((response.status, response.headers, response.body))
}

#[cfg(not(feature = "remote"))]
fn perform_live_request(
    _spec: &RequestSpec,
    _context: &ExecutionContext<'_>,
    _authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), AppletError> {
    Err(failed(
        "feature_disabled",
        "live HTTP requests require building with --features remote",
    ))
}

#[cfg(feature = "remote")]
fn stream_download_to_part(
    spec: &DownloadSpec,
    part_path: &Path,
    resumed_from: &mut u64,
    context: &ExecutionContext<'_>,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<(u16, u64, u64), AppletError> {
    use crate::remote::{http_download_bytes, HttpMethod, HttpRequestOptions};
    use std::io::{Seek, SeekFrom};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    let options = HttpRequestOptions {
        method: HttpMethod::Get,
        headers: spec.headers.clone(),
        secret_headers: spec.secret_headers.clone(),
        body: None,
        timeout_ms: spec.timeout_ms,
        max_bytes: spec.max_bytes,
        max_redirects: spec.max_redirects,
        max_retries: spec.max_retries,
        honor_retry_after: spec.honor_retry_after,
        max_retry_after_ms: spec.max_retry_after_ms,
        retry_non_idempotent: true,
        allow_loopback_http_fixture: spec.allow_loopback_http,
        resolver_helper: std::env::current_exe().ok(),
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut part_file: Option<File> = None;
    let mut write_error: Option<AppletError> = None;
    let start_offset = *resumed_from;

    let outcome = http_download_bytes(
        &spec.parsed_url.url,
        &options,
        start_offset,
        authorize,
        &cancelled,
        &mut |reset_part, chunk| {
            if let Err(error) = context.checkpoint() {
                write_error = Some(error);
                return Err(RemoteError::new(
                    RemoteErrorKind::Cancelled,
                    EffectCertainty::NotStarted,
                ));
            }
            if part_file.is_none() {
                let opened = if reset_part || start_offset == 0 {
                    create_or_truncate_part(part_path)
                } else {
                    open_append_part(part_path)
                };
                match opened {
                    Ok(file) => part_file = Some(file),
                    Err(error) => {
                        write_error = Some(error);
                        return Err(RemoteError::new(
                            RemoteErrorKind::Transport,
                            EffectCertainty::NotStarted,
                        ));
                    }
                }
            } else if reset_part {
                if let Some(file) = part_file.as_mut() {
                    if let Err(error) = file.set_len(0).and_then(|_| file.seek(SeekFrom::Start(0)))
                    {
                        write_error = Some(io_error(
                            error,
                            format!("truncating {}", part_path.display()),
                        ));
                        return Err(RemoteError::new(
                            RemoteErrorKind::Transport,
                            EffectCertainty::NotStarted,
                        ));
                    }
                }
            }
            if !chunk.is_empty() {
                if let Some(file) = part_file.as_mut() {
                    if let Err(error) = file.write_all(chunk) {
                        write_error =
                            Some(io_error(error, format!("writing {}", part_path.display())));
                        return Err(RemoteError::new(
                            RemoteErrorKind::Transport,
                            EffectCertainty::NotStarted,
                        ));
                    }
                }
            }
            Ok(())
        },
    );

    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            if let Some(write_error) = write_error {
                return Err(write_error);
            }
            return Err(map_remote_error(error));
        }
    };

    if !(200..=299).contains(&outcome.status) {
        return Err(http_status_error(outcome.status));
    }

    let file = match part_file {
        Some(file) => file,
        None => {
            // Empty 200 OK body or already-complete download.
            if outcome.resumed_from == 0 {
                create_or_truncate_part(part_path)?
            } else {
                open_append_part(part_path)?
            }
        }
    };
    file.sync_all()
        .map_err(|error| io_error(error, format!("syncing {}", part_path.display())))?;
    let total_bytes = file
        .metadata()
        .map_err(|error| io_error(error, format!("stat {}", part_path.display())))?
        .len();
    *resumed_from = outcome.resumed_from;
    Ok((outcome.status, total_bytes, outcome.resumed_from))
}

#[cfg(not(feature = "remote"))]
fn stream_download_to_part(
    _spec: &DownloadSpec,
    _part_path: &Path,
    _resumed_from: &mut u64,
    _context: &ExecutionContext<'_>,
    _authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<(u16, u64, u64), AppletError> {
    Err(failed(
        "feature_disabled",
        "live HTTP downloads require building with --features remote",
    ))
}

fn default_authorizer(allow_loopback: bool) -> impl Fn(&str) -> Result<bool, RemoteError> {
    move |url: &str| {
        let parsed = parse_and_validate_url(url, allow_loopback).map_err(|_| {
            RemoteError::new(RemoteErrorKind::InvalidRequest, EffectCertainty::NotStarted)
        })?;
        let granted = BTreeSet::new();
        ssrf::check_endpoint_host(&parsed.host, &parsed.origin, allow_loopback, &granted).map_err(
            |_| {
                RemoteError::new(
                    RemoteErrorKind::InvalidConfiguration,
                    EffectCertainty::NotStarted,
                )
            },
        )?;
        Ok(false)
    }
}

fn parse_request_spec(
    args: &Map<String, Value>,
    input: &[u8],
    method: &str,
) -> Result<RequestSpec, AppletError> {
    let method = method.to_ascii_uppercase();
    if !ALLOWED_METHODS.contains(&method.as_str()) {
        return Err(invalid(format!("args.method {method:?} is not supported")));
    }
    let allow_loopback_http = optional_bool(args, "allow_loopback_http", false)?;
    let url = required_string(args, "url")?;
    let parsed_url = parse_and_validate_url(url, allow_loopback_http)?;
    let secret_headers = parse_secret_headers(args)?;
    let mut headers = parse_headers(args)?;

    let has_body = args.contains_key("body");
    let has_json_body = args.contains_key("json_body");
    if has_body && has_json_body {
        return Err(invalid(
            "args.body and args.json_body are mutually exclusive",
        ));
    }
    let body = if has_body {
        let text = required_string(args, "body")?;
        Some(text.as_bytes().to_vec())
    } else if has_json_body {
        let value = args
            .get("json_body")
            .ok_or_else(|| invalid("args.json_body is missing"))?;
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        let encoded = serde_json::to_vec(value).map_err(|error| {
            invalid(format!("args.json_body cannot serialize to JSON: {error}"))
        })?;
        Some(encoded)
    } else if !input.is_empty() && matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
        Some(input.to_vec())
    } else {
        None
    };

    let timeout_ms = parse_bounded_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS, 1, MAX_TIMEOUT_MS)?;
    let max_bytes = parse_bounded_u64(
        args,
        "max_bytes",
        DEFAULT_REQUEST_MAX_BYTES as u64,
        1,
        DEFAULT_REQUEST_MAX_BYTES as u64,
    )? as usize;
    let max_redirects = parse_bounded_u64(
        args,
        "max_redirects",
        DEFAULT_MAX_REDIRECTS as u64,
        0,
        MAX_REDIRECTS as u64,
    )? as u8;
    let max_retries = parse_bounded_u64(args, "max_retries", 0, 0, MAX_RETRIES as u64)? as u8;
    let honor_retry_after = optional_bool(args, "honor_retry_after", true)?;
    let max_retry_after_ms = parse_bounded_u64(
        args,
        "max_retry_after_ms",
        DEFAULT_MAX_RETRY_AFTER_MS,
        0,
        DEFAULT_MAX_RETRY_AFTER_MS,
    )?;
    let parse_json = optional_bool(args, "parse_json", false)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let fixture_response = parse_fixture_response(args)?;

    if dry_run && fixture_response.is_some() {
        return Err(invalid(
            "args.dry_run and args.fixture_response are mutually exclusive",
        ));
    }

    Ok(RequestSpec {
        method,
        parsed_url,
        headers,
        secret_headers,
        body,
        parse_json,
        timeout_ms,
        max_bytes,
        max_redirects,
        max_retries,
        honor_retry_after,
        max_retry_after_ms,
        allow_loopback_http,
        dry_run,
        fixture_response,
    })
}

fn parse_download_spec(args: &Map<String, Value>) -> Result<DownloadSpec, AppletError> {
    let allow_loopback_http = optional_bool(args, "allow_loopback_http", false)?;
    let url = required_string(args, "url")?;
    let parsed_url = parse_and_validate_url(url, allow_loopback_http)?;
    let raw_path = required_string(args, "path")?.to_owned();
    if raw_path.is_empty() || raw_path.contains('\0') {
        return Err(invalid(
            "args.path must be a non-empty path without NUL bytes",
        ));
    }
    let expected_sha256 = match args.get("expected_sha256") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value
                .as_str()
                .ok_or_else(|| invalid("args.expected_sha256 must be a string"))?;
            let normalized = text.to_ascii_lowercase();
            if normalized.len() != 64 || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(invalid(
                    "args.expected_sha256 must be a 64-character hexadecimal SHA-256 digest",
                ));
            }
            Some(normalized)
        }
    };
    let resume = optional_bool(args, "resume", true)?;
    let headers = parse_headers(args)?;
    let secret_headers = parse_secret_headers(args)?;
    let timeout_ms = parse_bounded_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS, 1, MAX_TIMEOUT_MS)?;
    let max_bytes = parse_bounded_u64(
        args,
        "max_bytes",
        DEFAULT_DOWNLOAD_MAX_BYTES as u64,
        1,
        DEFAULT_DOWNLOAD_MAX_BYTES as u64,
    )? as usize;
    let max_redirects = parse_bounded_u64(
        args,
        "max_redirects",
        DEFAULT_MAX_REDIRECTS as u64,
        0,
        MAX_REDIRECTS as u64,
    )? as u8;
    let max_retries = parse_bounded_u64(args, "max_retries", 0, 0, MAX_RETRIES as u64)? as u8;
    let honor_retry_after = optional_bool(args, "honor_retry_after", true)?;
    let max_retry_after_ms = parse_bounded_u64(
        args,
        "max_retry_after_ms",
        DEFAULT_MAX_RETRY_AFTER_MS,
        0,
        DEFAULT_MAX_RETRY_AFTER_MS,
    )?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let fixture_response = parse_fixture_response(args)?;

    if dry_run && fixture_response.is_some() {
        return Err(invalid(
            "args.dry_run and args.fixture_response are mutually exclusive",
        ));
    }

    Ok(DownloadSpec {
        parsed_url,
        raw_path,
        expected_sha256,
        resume,
        headers,
        secret_headers,
        timeout_ms,
        max_bytes,
        max_redirects,
        max_retries,
        honor_retry_after,
        max_retry_after_ms,
        allow_loopback_http,
        dry_run,
        fixture_response,
    })
}

fn parse_bounded_u64(
    args: &Map<String, Value>,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, AppletError> {
    let value = optional_u64(args, name, default)?;
    if value < min || value > max {
        return Err(invalid(format!(
            "args.{name} must be an integer from {min} through {max}"
        )));
    }
    Ok(value)
}

fn parse_headers(args: &Map<String, Value>) -> Result<Vec<(String, String)>, AppletError> {
    let Some(value) = args.get("headers") else {
        return Ok(Vec::new());
    };
    let object = value
        .as_object()
        .ok_or_else(|| invalid("args.headers must be an object mapping header names to strings"))?;
    if object.len() > MAX_HEADERS {
        return Err(invalid(format!(
            "args.headers exceeds maximum of {MAX_HEADERS} headers"
        )));
    }
    let mut headers = Vec::with_capacity(object.len());
    for (name, val) in object {
        let val_str = val
            .as_str()
            .ok_or_else(|| invalid(format!("args.headers[{name:?}] must be a string")))?;
        validate_header(name, val_str)?;
        headers.push((name.clone(), val_str.to_owned()));
    }
    Ok(headers)
}

fn parse_secret_headers(args: &Map<String, Value>) -> Result<Vec<String>, AppletError> {
    let Some(value) = args.get("secret_headers") else {
        return Ok(Vec::new());
    };
    let list = value
        .as_array()
        .ok_or_else(|| invalid("args.secret_headers must be a list of header names"))?;
    let mut names = Vec::with_capacity(list.len());
    for entry in list {
        let name = entry
            .as_str()
            .ok_or_else(|| invalid("args.secret_headers entries must be strings"))?;
        if !valid_header_name(name) {
            return Err(invalid(format!(
                "args.secret_headers entry {name:?} is not a valid HTTP header name"
            )));
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

fn parse_fixture_response(
    args: &Map<String, Value>,
) -> Result<Option<FixtureResponse>, AppletError> {
    let Some(value) = args.get("fixture_response") else {
        return Ok(None);
    };
    let object = value
        .as_object()
        .ok_or_else(|| invalid("args.fixture_response must be an object"))?;
    for key in object.keys() {
        if !matches!(key.as_str(), "status" | "headers" | "body") {
            return Err(invalid(format!(
                "args.fixture_response contains unknown field {key:?}"
            )));
        }
    }
    let status = object
        .get("status")
        .and_then(Value::as_u64)
        .filter(|status| (100..=599).contains(status))
        .ok_or_else(|| {
            invalid("args.fixture_response.status must be an integer from 100 through 599")
        })? as u16;
    let headers = match object.get("headers") {
        None => Vec::new(),
        Some(Value::Object(map)) => {
            let mut out = Vec::with_capacity(map.len());
            for (name, val) in map {
                let text = val.as_str().ok_or_else(|| {
                    invalid(format!(
                        "args.fixture_response.headers[{name:?}] must be a string"
                    ))
                })?;
                validate_header(name, text)?;
                out.push((name.clone(), text.to_owned()));
            }
            out
        }
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let pair = item.as_array().ok_or_else(|| {
                    invalid(
                        "args.fixture_response.headers array entries must be [name, value] pairs",
                    )
                })?;
                if pair.len() != 2 {
                    return Err(invalid(
                        "args.fixture_response.headers array entries must be [name, value] pairs",
                    ));
                }
                let name = pair[0].as_str().ok_or_else(|| {
                    invalid("args.fixture_response.headers pair name must be a string")
                })?;
                let text = pair[1].as_str().ok_or_else(|| {
                    invalid("args.fixture_response.headers pair value must be a string")
                })?;
                validate_header(name, text)?;
                out.push((name.to_owned(), text.to_owned()));
            }
            out
        }
        Some(_) => {
            return Err(invalid(
                "args.fixture_response.headers must be an object or list of [name, value] pairs",
            ));
        }
    };
    let body = match object.get("body") {
        None => Vec::new(),
        Some(Value::String(text)) => text.as_bytes().to_vec(),
        Some(_) => {
            return Err(invalid("args.fixture_response.body must be a string"));
        }
    };
    Ok(Some(FixtureResponse {
        status,
        headers,
        body,
    }))
}

fn validate_header(name: &str, value: &str) -> Result<(), AppletError> {
    if !valid_header_name(name) {
        return Err(invalid(format!("invalid HTTP header name {name:?}")));
    }
    if name.len().saturating_add(value.len()) > MAX_HEADER_LINE_BYTES {
        return Err(invalid(format!(
            "HTTP header {name:?} exceeds {MAX_HEADER_LINE_BYTES}-byte limit"
        )));
    }
    if value
        .bytes()
        .any(|byte| byte == 0 || byte == b'\r' || byte == b'\n')
    {
        return Err(invalid(format!(
            "HTTP header {name:?} value must not contain CR, LF, or NUL bytes"
        )));
    }
    Ok(())
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn headers_to_redacted_json(headers: &[(String, String)], secret_headers: &[String]) -> Value {
    let mut map = Map::new();
    for (name, value) in headers {
        let key = name.to_ascii_lowercase();
        let redacted = is_sensitive_http_header_with_extra(&key, secret_headers);
        let display_value = if redacted {
            REDACTED_HEADER_VALUE.to_owned()
        } else {
            value.clone()
        };
        match map.get_mut(&key) {
            Some(Value::String(existing)) if !redacted => {
                existing.push_str(", ");
                existing.push_str(&display_value);
            }
            Some(_) => {}
            None => {
                map.insert(key, Value::String(display_value));
            }
        }
    }
    Value::Object(map)
}

fn parse_and_validate_url(raw: &str, allow_loopback_http: bool) -> Result<ParsedUrl, AppletError> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace() || byte == b'\\')
    {
        return Err(invalid("args.url must be a valid HTTP(S) URL"));
    }
    if raw.contains('#') {
        return Err(invalid("args.url must not contain a fragment"));
    }
    let (scheme, remainder) = raw
        .split_once("://")
        .ok_or_else(|| invalid("args.url must be an absolute HTTP(S) URL"))?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err(invalid(
            "args.url scheme must be https (or loopback http with allow_loopback_http)",
        ));
    }
    let authority_end = remainder.find(['/', '?']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    if authority.is_empty() || authority.contains('@') || !authority.is_ascii() {
        return Err(invalid(
            "args.url must have a valid ASCII host without embedded credentials",
        ));
    }
    let (host, port, is_ipv6) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (addr_text, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| invalid("args.url contains an unclosed IPv6 literal"))?;
        let addr = addr_text
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| invalid("args.url contains an invalid IPv6 literal"))?;
        let port = if tail.is_empty() {
            None
        } else {
            let port_str = tail
                .strip_prefix(':')
                .ok_or_else(|| invalid("args.url contains an invalid port"))?;
            Some(parse_port(port_str)?)
        };
        (addr.to_string(), port, true)
    } else {
        if authority.matches(':').count() > 1 {
            return Err(invalid("args.url contains an invalid host or port"));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port_str)) => (host, Some(parse_port(port_str)?)),
            None => (authority, None),
        };
        if host.is_empty()
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        {
            return Err(invalid("args.url contains an invalid host"));
        }
        (host.to_ascii_lowercase(), port, false)
    };
    let loopback = is_loopback_host(&host);
    if scheme != "https" && !(scheme == "http" && allow_loopback_http && loopback) {
        return Err(invalid(
            "plain http:// URLs are refused unless allow_loopback_http is true for a loopback host",
        ));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let origin_host = if is_ipv6 {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let origin = match port {
        Some(port) if port != default_port => format!("{scheme}://{origin_host}:{port}"),
        _ => format!("{scheme}://{origin_host}"),
    };
    Ok(ParsedUrl {
        url: raw.to_owned(),
        origin,
        host,
    })
}

fn parse_port(raw: &str) -> Result<u16, AppletError> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid("args.url contains an invalid port"));
    }
    let port = raw
        .parse::<u16>()
        .map_err(|_| invalid("args.url contains an out-of-range port"))?;
    if port == 0 {
        return Err(invalid("args.url port must be between 1 and 65535"));
    }
    Ok(port)
}

fn is_loopback_host(host: &str) -> bool {
    if let Ok(addr) = host.parse::<std::net::IpAddr>() {
        return addr.is_loopback();
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    trimmed.eq_ignore_ascii_case("localhost")
}

fn validate_download_target(target_path: &Path) -> Result<(&Path, PathBuf), AppletError> {
    let file_name = target_path.file_name().ok_or_else(|| {
        invalid(format!(
            "download path has no file name: {}",
            target_path.display()
        ))
    })?;
    let parent = target_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match fs::symlink_metadata(target_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(invalid(format!(
                "refusing to download through symlink {}",
                target_path.display()
            )));
        }
        Ok(metadata) if metadata.is_dir() => {
            return Err(invalid(format!(
                "download path is a directory: {}",
                target_path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io_error(
                error,
                format!("checking {}", target_path.display()),
            ))
        }
    }
    let mut part_name = file_name.to_os_string();
    part_name.push(".part");
    let part_path = parent.join(part_name);
    match fs::symlink_metadata(&part_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(invalid(format!(
                "refusing to use symlink partial download file {}",
                part_path.display()
            )));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(invalid(format!(
                "partial download path is not a regular file: {}",
                part_path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error, format!("checking {}", part_path.display()))),
    }
    Ok((parent, part_path))
}

fn existing_part_len(part_path: &Path, max_bytes: u64) -> Result<u64, AppletError> {
    match fs::symlink_metadata(part_path) {
        Ok(metadata) => {
            let len = metadata.len();
            if len > max_bytes {
                return Err(failed(
                    "response_too_large",
                    format!(
                        "existing partial download {} exceeds max_bytes ({max_bytes})",
                        part_path.display()
                    ),
                ));
            }
            Ok(len)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(io_error(error, format!("checking {}", part_path.display()))),
    }
}

fn remove_part_if_exists(part_path: &Path) -> Result<(), AppletError> {
    match fs::remove_file(part_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error, format!("removing {}", part_path.display()))),
    }
}

fn apply_no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn create_or_truncate_part(part_path: &Path) -> Result<File, AppletError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    apply_no_follow(&mut options);
    options
        .open(part_path)
        .map_err(|error| io_error(error, format!("creating {}", part_path.display())))
}

#[cfg(feature = "remote")]
fn open_append_part(part_path: &Path) -> Result<File, AppletError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).append(true);
    apply_no_follow(&mut options);
    options
        .open(part_path)
        .map_err(|error| io_error(error, format!("opening {}", part_path.display())))
}

fn sha256_file(path: &Path, context: &ExecutionContext<'_>) -> Result<String, AppletError> {
    let mut options = OpenOptions::new();
    options.read(true);
    apply_no_follow(&mut options);
    let mut file = options
        .open(path)
        .map_err(|error| io_error(error, format!("reading {} for SHA-256", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        context.checkpoint()?;
        let read = file
            .read(&mut buffer)
            .map_err(|error| io_error(error, format!("hashing {}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn sync_parent_dir(parent: &Path) -> Result<(), AppletError> {
    #[cfg(unix)]
    {
        let dir = File::open(parent).map_err(|error| {
            failed(
                "uncertain_effect",
                format!(
                    "download replaced target but failed to open parent directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
        dir.sync_all().map_err(|error| {
            failed(
                "uncertain_effect",
                format!(
                    "download replaced target but failed to sync parent directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
    Ok(())
}

fn http_status_error(status: u16) -> AppletError {
    let info = HttpErrorInfo::from_status(status);
    let code = info.code.unwrap_or("http_error");
    let kind = if matches!(status, 408 | 429 | 502 | 503 | 504) {
        AppletErrorKind::Retryable
    } else {
        AppletErrorKind::Permanent
    };
    AppletError {
        code,
        kind,
        message: format!("HTTP request failed with status {status}"),
    }
}

fn map_remote_error(error: RemoteError) -> AppletError {
    match error.kind {
        RemoteErrorKind::InvalidRequest => invalid("invalid HTTP request"),
        RemoteErrorKind::InvalidConfiguration => failed(
            "origin_denied",
            "HTTP request origin is denied by policy or SSRF guard",
        ),
        RemoteErrorKind::InvalidResponse => failed(
            "invalid_response",
            "invalid HTTP response or redirect limit exceeded",
        ),
        RemoteErrorKind::ResponseTooLarge => failed(
            "response_too_large",
            "HTTP response exceeded configured max_bytes",
        ),
        RemoteErrorKind::Timeout => AppletError::timeout("HTTP request timed out"),
        RemoteErrorKind::Cancelled => AppletError {
            code: "cancelled",
            kind: AppletErrorKind::Cancelled,
            message: "HTTP request cancelled".into(),
        },
        RemoteErrorKind::HttpStatus(status) => http_status_error(status),
        _ => AppletError {
            code: "transport_error",
            kind: AppletErrorKind::Retryable,
            message: "HTTP transport error".into(),
        },
    }
}
