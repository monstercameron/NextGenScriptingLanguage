//! #323: the in-process HTTP applets (`http.request`, `http.get`, `http.download`)
//! are authorized by the capability and data-flow policies before any connection,
//! redirects are re-authorized per hop with cross-origin secret-header stripping,
//! bodies are bounded, `Retry-After` retries are bounded, downloads verify
//! SHA-256 and resume via `.part` files atomically, and all three manifests are
//! validated. Every live test drives a loopback fixture server through the
//! `allow_loopback_http_fixture` switch.

#![cfg(all(feature = "remote", not(target_arch = "wasm32")))]

use flow::capabilities::{
    authorize_http_origin, authorize_http_origin_with_headers, is_sensitive_http_header,
    redact_http_headers, AppletGrant, CapabilityPolicy, FilesystemGrant, REDACTED_HEADER_VALUE,
};
use flow::contracts::{
    effect_category, EffectCertainty, RemoteError, RemoteErrorKind, Sensitivity,
};
use flow::manifest::Registry;
use flow::remote::{
    http_download_bytes, http_get, http_request, parse_retry_after_ms, HttpGetOptions, HttpMethod,
    HttpRequestOptions, HttpResponse,
};
use flow::security::{DataFlowPolicy, SensitivitySet};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const APPLET: &str = "http.get";

fn network_grant(origins: &[String]) -> AppletGrant {
    AppletGrant {
        capabilities: BTreeSet::from(["network.connect".to_owned()]),
        binary_sha256: None,
        environment: BTreeSet::new(),
        filesystem: FilesystemGrant::default(),
        network: true,
        network_origins: origins.iter().cloned().collect(),
        sandbox_required: false,
        resource_limits: None,
    }
}

fn install_policy(registry: &Registry, origins: &[String]) {
    registry.set_host_state(Some(CapabilityPolicy {
        host: None,
        version: 1,
        deny_privileged: false,
        allow_wrappers: Default::default(),
        host_environment: Default::default(),
        applets: BTreeMap::from([(APPLET.into(), network_grant(origins))]),
    }));
}

/// The capability path as the applet dispatch will use it: each URL is
/// authorized before its origin is contacted, and the result says whether the
/// origin is explicitly listed.
fn authorizer(
    registry: &Registry,
    fixture: bool,
) -> impl Fn(&str) -> Result<bool, RemoteError> + '_ {
    move |url: &str| {
        authorize_http_origin(registry, APPLET, url, fixture, &SensitivitySet::default()).map_err(
            |_| RemoteError {
                kind: RemoteErrorKind::InvalidConfiguration,
                effect_certainty: EffectCertainty::NotStarted,
            },
        )
    }
}

fn origin(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// A loopback HTTP/1.1 fixture. `handler` maps the request path to a complete
/// raw response. The returned counter holds the number of accepted
/// connections, so a test can prove that nothing connected.
fn serve<F>(handler: F) -> (SocketAddr, Arc<AtomicUsize>)
where
    F: Fn(&str) -> String + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let path = String::from_utf8_lossy(&request)
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_owned();
            let _ = stream.write_all(handler(&path).as_bytes());
        }
    });
    (address, accepted)
}

fn ok_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A refused request must never reach the socket. The accept loop runs on
/// its own thread, so give it a moment before asserting that nothing arrived.
fn settle() {
    thread::sleep(Duration::from_millis(200));
}

fn options(fixture: bool) -> HttpGetOptions {
    HttpGetOptions {
        allow_loopback_http_fixture: fixture,
        ..HttpGetOptions::default()
    }
}

#[test]
fn granted_get_returns_status_headers_and_body() {
    let (address, accepted) = serve(|_| ok_response("hello"));
    let registry = Registry::default();
    install_policy(&registry, &[origin(address.port())]);
    let url = format!("{}/data", origin(address.port()));
    let response: HttpResponse =
        http_get(&url, &options(true), &authorizer(&registry, true)).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"hello");
    assert!(response
        .headers
        .iter()
        .any(|(name, value)| name == "content-type" && value == "text/plain"));
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn ungranted_origin_is_refused_before_any_connection() {
    let (address, accepted) = serve(|_| ok_response("secret"));
    let registry = Registry::default();
    // The policy grants a different origin; this one is not listed.
    install_policy(&registry, &[origin(address.port().wrapping_add(1))]);
    let url = format!("{}/data", origin(address.port()));
    let result = http_get(&url, &options(true), &authorizer(&registry, true));
    assert!(result.is_err());
    settle();
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[test]
fn cross_origin_redirect_is_refused_before_the_second_connection() {
    let (target, target_accepted) = serve(|_| ok_response("leaked"));
    let target_url = format!("{}/landing", origin(target.port()));
    let (first, first_accepted) = serve(move |_| {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    });
    let registry = Registry::default();
    // Only the first hop's origin is granted.
    install_policy(&registry, &[origin(first.port())]);
    let url = format!("{}/start", origin(first.port()));
    let result = http_get(&url, &options(true), &authorizer(&registry, true));
    assert!(result.is_err());
    settle();
    assert_eq!(first_accepted.load(Ordering::SeqCst), 1);
    assert_eq!(target_accepted.load(Ordering::SeqCst), 0);
}

#[test]
fn same_origin_redirect_is_followed_and_authorized_per_hop() {
    let (address, accepted) = serve(|path| {
        if path == "/start" {
            "HTTP/1.1 301 Moved Permanently\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        } else {
            ok_response("done")
        }
    });
    let registry = Registry::default();
    install_policy(&registry, &[origin(address.port())]);
    let url = format!("{}/start", origin(address.port()));
    let response = http_get(&url, &options(true), &authorizer(&registry, true)).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"done");
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

#[test]
fn body_over_the_limit_is_refused() {
    let (address, _accepted) = serve(|_| ok_response(&"x".repeat(64)));
    let registry = Registry::default();
    install_policy(&registry, &[origin(address.port())]);
    let url = format!("{}/big", origin(address.port()));
    let limited = HttpGetOptions {
        max_bytes: 16,
        ..options(true)
    };
    let error = http_get(&url, &limited, &authorizer(&registry, true)).unwrap_err();
    assert_eq!(error.kind, RemoteErrorKind::ResponseTooLarge);
}

#[test]
fn plain_http_is_refused_without_the_fixture_switch() {
    let (address, accepted) = serve(|_| ok_response("never"));
    let registry = Registry::default();
    install_policy(&registry, &[origin(address.port())]);
    let url = format!("{}/data", origin(address.port()));
    let result = http_get(&url, &options(false), &authorizer(&registry, false));
    assert!(result.is_err());
    settle();
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<CapturedRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    let end = (body_start + content_length).min(buffer.len());
    Some(CapturedRequest {
        method,
        path,
        headers,
        body: buffer[body_start..end].to_vec(),
    })
}

fn serve_full<F>(
    handler: F,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<CapturedRequest>>>,
)
where
    F: Fn(usize, &CapturedRequest) -> String + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::clone(&accepted);
    let log = Arc::clone(&captured);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let Some(request) = read_http_request(&mut stream) else {
                continue;
            };
            log.lock().unwrap().push(request.clone());
            let _ = stream.write_all(handler(index, &request).as_bytes());
        }
    });
    (address, accepted, captured)
}

fn install_policy_for(registry: &Registry, applet: &str, origins: &[String]) {
    registry.set_host_state(Some(CapabilityPolicy {
        host: None,
        version: 1,
        deny_privileged: false,
        allow_wrappers: Default::default(),
        host_environment: Default::default(),
        applets: BTreeMap::from([(applet.into(), network_grant(origins))]),
    }));
}

fn authorizer_for<'a>(
    registry: &'a Registry,
    applet: &'a str,
    fixture: bool,
) -> impl Fn(&str) -> Result<bool, RemoteError> + 'a {
    move |url: &str| {
        authorize_http_origin(registry, applet, url, fixture, &SensitivitySet::default()).map_err(
            |_| RemoteError {
                kind: RemoteErrorKind::InvalidConfiguration,
                effect_certainty: EffectCertainty::NotStarted,
            },
        )
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[test]
fn post_sends_method_headers_and_body() {
    let (address, accepted, captured) = serve_full(|_, req| {
        let echo = format!("{} {}", req.method, String::from_utf8_lossy(&req.body));
        ok_response(&echo)
    });
    let registry = Registry::default();
    install_policy_for(&registry, "http.request", &[origin(address.port())]);
    let request_options = HttpRequestOptions {
        method: HttpMethod::Post,
        headers: vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("X-Custom".to_owned(), "alpha".to_owned()),
            ("Authorization".to_owned(), "Bearer top-secret".to_owned()),
        ],
        body: Some(br#"{"name":"widget"}"#.to_vec()),
        allow_loopback_http_fixture: true,
        ..HttpRequestOptions::default()
    };
    let debug = format!("{request_options:?}");
    assert!(!debug.contains("top-secret"), "{debug}");
    assert!(debug.contains(REDACTED_HEADER_VALUE), "{debug}");

    let url = format!("{}/items", origin(address.port()));
    let response = http_request(
        &url,
        &request_options,
        &authorizer_for(&registry, "http.request", true),
    )
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, br#"POST {"name":"widget"}"#);
    assert_eq!(accepted.load(Ordering::SeqCst), 1);

    let log = captured.lock().unwrap();
    assert_eq!(log[0].method, "POST");
    assert_eq!(log[0].path, "/items");
    assert_eq!(
        log[0].headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        log[0].headers.get("x-custom").map(String::as_str),
        Some("alpha")
    );
    assert_eq!(
        log[0].headers.get("authorization").map(String::as_str),
        Some("Bearer top-secret")
    );
    assert_eq!(log[0].body, br#"{"name":"widget"}"#);
}

#[test]
fn retry_after_429_retries_boundedly_and_404_never_retries() {
    let (address, accepted, _captured) = serve_full(|index, req| {
        if req.path == "/limited" && index == 0 {
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait".to_owned()
        } else if req.path == "/missing" {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope"
                .to_owned()
        } else {
            ok_response("recovered")
        }
    });
    let registry = Registry::default();
    install_policy_for(&registry, "http.request", &[origin(address.port())]);
    let request_options = HttpRequestOptions {
        method: HttpMethod::Get,
        max_retries: 2,
        honor_retry_after: true,
        allow_loopback_http_fixture: true,
        ..HttpRequestOptions::default()
    };

    let ok = http_request(
        &format!("{}/limited", origin(address.port())),
        &request_options,
        &authorizer_for(&registry, "http.request", true),
    )
    .unwrap();
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, b"recovered");
    assert_eq!(accepted.load(Ordering::SeqCst), 2);

    let before_missing = accepted.load(Ordering::SeqCst);
    let not_found = http_request(
        &format!("{}/missing", origin(address.port())),
        &request_options,
        &authorizer_for(&registry, "http.request", true),
    )
    .unwrap();
    assert_eq!(not_found.status, 404);
    assert_eq!(accepted.load(Ordering::SeqCst), before_missing + 1);

    assert_eq!(
        parse_retry_after_ms(&[("Retry-After".into(), "3".into())]),
        Some(3000)
    );
    assert_eq!(
        parse_retry_after_ms(&[("retry-after".into(), " 0 ".into())]),
        Some(0)
    );
    assert_eq!(
        parse_retry_after_ms(&[("Retry-After".into(), "Wed, 21 Oct 2026 07:28:00 GMT".into())]),
        None
    );
}

#[test]
fn cross_origin_redirect_strips_secret_headers_even_when_target_is_granted() {
    let (target, _target_accepted, target_captured) = serve_full(|_, _| ok_response("ok"));
    let target_url = format!("{}/landing", origin(target.port()));
    let (first, _first_accepted, first_captured) = serve_full(move |_, _| {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    });
    let registry = Registry::default();
    install_policy_for(
        &registry,
        "http.request",
        &[origin(first.port()), origin(target.port())],
    );
    let request_options = HttpRequestOptions {
        method: HttpMethod::Get,
        headers: vec![
            ("Authorization".into(), "Bearer secret-token".into()),
            ("Cookie".into(), "sid=abc".into()),
            ("X-Custom-Secret".into(), "custom-val".into()),
            ("X-Trace".into(), "keep-me".into()),
        ],
        secret_headers: vec!["x-custom-secret".into()],
        allow_loopback_http_fixture: true,
        ..HttpRequestOptions::default()
    };
    let response = http_request(
        &format!("{}/start", origin(first.port())),
        &request_options,
        &authorizer_for(&registry, "http.request", true),
    )
    .unwrap();
    assert_eq!(response.status, 200);
    assert!(first_captured.lock().unwrap()[0]
        .headers
        .contains_key("authorization"));
    let target_headers = &target_captured.lock().unwrap()[0].headers;
    assert!(!target_headers.contains_key("authorization"));
    assert!(!target_headers.contains_key("cookie"));
    assert!(!target_headers.contains_key("x-custom-secret"));
    assert_eq!(
        target_headers.get("x-trace").map(String::as_str),
        Some("keep-me")
    );
}

#[test]
fn secret_header_redaction_and_data_flow_promotion() {
    assert!(is_sensitive_http_header("Authorization"));
    assert!(is_sensitive_http_header("x-api-key"));
    assert!(is_sensitive_http_header("Cookie"));
    assert!(!is_sensitive_http_header("Accept"));

    let redacted = redact_http_headers(
        &[
            ("Authorization".into(), "Bearer xyz".into()),
            ("X-Private-Header".into(), "hidden".into()),
            ("Content-Type".into(), "application/json".into()),
        ],
        &["X-Private-Header".into()],
    );
    assert_eq!(
        redacted,
        vec![
            ("Authorization".into(), REDACTED_HEADER_VALUE.into()),
            ("X-Private-Header".into(), REDACTED_HEADER_VALUE.into()),
            ("Content-Type".into(), "application/json".into()),
        ]
    );

    let registry = Registry::default();
    let origin_url = "https://api.example.test";
    install_policy_for(&registry, "http.request", &[origin_url.into()]);
    let policy_json = serde_json::json!({
        "version": 1,
        "remote_sinks": {
            "https://api.example.test": {
                "allow": ["public", "internal"]
            }
        }
    });
    let data_flow = DataFlowPolicy::from_json(policy_json.to_string().as_bytes()).unwrap();
    registry.set_host_state(data_flow);

    let public = SensitivitySet::from_label(Sensitivity::Public);
    assert!(authorize_http_origin_with_headers(
        &registry,
        "http.request",
        "https://api.example.test/ok",
        false,
        &public,
        &[("Accept".into(), "application/json".into())],
        &[],
    )
    .is_ok());
    assert!(authorize_http_origin_with_headers(
        &registry,
        "http.request",
        "https://api.example.test/secret",
        false,
        &public,
        &[("Authorization".into(), "Bearer s".into())],
        &[],
    )
    .is_err());
    assert!(authorize_http_origin_with_headers(
        &registry,
        "http.request",
        "https://api.example.test/custom-secret",
        false,
        &public,
        &[("X-Custom-Key".into(), "k".into())],
        &["x-custom-key".into()],
    )
    .is_err());
}

fn download_into_file(
    url: &str,
    target: &Path,
    expected_sha256: Option<&str>,
    resume: bool,
    authorize: &dyn Fn(&str) -> Result<bool, RemoteError>,
) -> Result<(u16, u64, String), String> {
    let part = target.with_extension("bin.part");
    let resume_from = if resume {
        fs::metadata(&part).map(|m| m.len()).unwrap_or(0)
    } else {
        let _ = fs::remove_file(&part);
        0
    };
    let options = HttpRequestOptions {
        method: HttpMethod::Get,
        allow_loopback_http_fixture: true,
        ..HttpRequestOptions::default()
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut file: Option<File> = None;
    let outcome = http_download_bytes(
        url,
        &options,
        resume_from,
        authorize,
        &cancelled,
        &mut |reset_part, chunk| {
            if file.is_none() {
                let opened = if reset_part || resume_from == 0 {
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&part)
                } else {
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .append(true)
                        .open(&part)
                }
                .map_err(|_| {
                    RemoteError::new(RemoteErrorKind::Transport, EffectCertainty::NotStarted)
                })?;
                file = Some(opened);
            } else if reset_part {
                let f = file.as_mut().unwrap();
                f.set_len(0)
                    .and_then(|_| f.seek(SeekFrom::Start(0)))
                    .map_err(|_| {
                        RemoteError::new(RemoteErrorKind::Transport, EffectCertainty::NotStarted)
                    })?;
            }
            if !chunk.is_empty() {
                file.as_mut().unwrap().write_all(chunk).map_err(|_| {
                    RemoteError::new(RemoteErrorKind::Transport, EffectCertainty::NotStarted)
                })?;
            }
            Ok(())
        },
    )
    .map_err(|e| format!("{:?}", e.kind))?;
    if !(200..=299).contains(&outcome.status) {
        return Err(format!("status {}", outcome.status));
    }
    if let Some(f) = file.as_mut() {
        f.sync_all().unwrap();
    }
    drop(file);
    let data = fs::read(&part).unwrap();
    let digest = sha256_hex(&data);
    if let Some(expected) = expected_sha256 {
        if digest != expected {
            let _ = fs::remove_file(&part);
            return Err("sha256_mismatch".into());
        }
    }
    fs::rename(&part, target).unwrap();
    Ok((outcome.status, outcome.resumed_from, digest))
}

#[test]
fn atomic_download_verifies_sha256_refuses_mismatch_and_resumes_part_file() {
    let full = b"0123456789abcdef-downloaded-payload";
    let expected = sha256_hex(full);
    let payload_full = full.to_vec();
    let (address, _accepted, captured) = serve_full(move |_, req| {
        if let Some(range) = req.headers.get("range") {
            if let Some(start_str) = range
                .strip_prefix("bytes=")
                .and_then(|rest| rest.strip_suffix('-'))
            {
                let start = start_str.parse::<usize>().unwrap();
                let tail = &payload_full[start..];
                return format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload_full.len() - 1,
                    payload_full.len(),
                    tail.len(),
                    String::from_utf8_lossy(tail)
                );
            }
        }
        ok_response(&String::from_utf8_lossy(&payload_full))
    });
    let registry = Registry::default();
    install_policy_for(&registry, "http.download", &[origin(address.port())]);
    let auth = authorizer_for(&registry, "http.download", true);
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/artifact.bin", origin(address.port()));

    // 1. Fresh download verifies SHA-256 and atomically publishes.
    let target_ok = dir.path().join("ok.bin");
    let (status, resumed, digest) =
        download_into_file(&url, &target_ok, Some(&expected), true, &auth).unwrap();
    assert_eq!(status, 200);
    assert_eq!(resumed, 0);
    assert_eq!(digest, expected);
    assert_eq!(fs::read(&target_ok).unwrap(), full);
    assert!(!dir.path().join("ok.bin.part").exists());

    // 2. SHA-256 mismatch refuses publication and removes .part.
    let target_bad = dir.path().join("bad.bin");
    let err = download_into_file(
        &url,
        &target_bad,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
        true,
        &auth,
    )
    .unwrap_err();
    assert_eq!(err, "sha256_mismatch");
    assert!(!target_bad.exists());
    assert!(!dir.path().join("bad.bin.part").exists());

    // 3. Partial .part resumes via Range: bytes=10- and verifies combined SHA-256.
    let target_resume = dir.path().join("resume.bin");
    fs::write(dir.path().join("resume.bin.part"), &full[..10]).unwrap();
    let (status, resumed, digest) =
        download_into_file(&url, &target_resume, Some(&expected), true, &auth).unwrap();
    assert_eq!(status, 206);
    assert_eq!(resumed, 10);
    assert_eq!(digest, expected);
    assert_eq!(fs::read(&target_resume).unwrap(), full);
    let log = captured.lock().unwrap();
    assert_eq!(
        log.last()
            .and_then(|r| r.headers.get("range"))
            .map(String::as_str),
        Some("bytes=10-")
    );
}

#[test]
fn download_resets_part_when_server_ignores_range_and_rejects_bad_content_range() {
    let full = b"fresh-full-body";
    let expected = sha256_hex(full);
    let (address, _accepted, _captured) = serve_full(move |_, req| {
        if req.path == "/bad-range" {
            return "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong".to_owned();
        }
        ok_response("fresh-full-body")
    });
    let registry = Registry::default();
    install_policy_for(&registry, "http.download", &[origin(address.port())]);
    let auth = authorizer_for(&registry, "http.download", true);
    let dir = tempfile::tempdir().unwrap();

    // Server returns 200 OK instead of 206: .part must be truncated and replaced cleanly.
    let reset_target = dir.path().join("reset.bin");
    fs::write(dir.path().join("reset.bin.part"), b"stale-prefix").unwrap();
    let (status, resumed, digest) = download_into_file(
        &format!("{}/ignore-range", origin(address.port())),
        &reset_target,
        Some(&expected),
        true,
        &auth,
    )
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(resumed, 0);
    assert_eq!(digest, expected);
    assert_eq!(fs::read(&reset_target).unwrap(), full);

    // Server lies in Content-Range: refused before corrupting destination.
    let bad_target = dir.path().join("bad-range.bin");
    fs::write(dir.path().join("bad-range.bin.part"), b"012345").unwrap();
    let err = download_into_file(
        &format!("{}/bad-range", origin(address.port())),
        &bad_target,
        None,
        true,
        &auth,
    )
    .unwrap_err();
    assert!(err.contains("InvalidResponse"), "{err}");
    assert!(!bad_target.exists());
}

#[test]
fn http_manifests_validate_contracts_effects_ports_and_dry_run_examples() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let files = [
        "core.http_request.json",
        "core.http_get.json",
        "core.http_download.json",
    ];
    let sources: Vec<String> = files
        .iter()
        .map(|name| fs::read_to_string(manifest_dir.join(name)).unwrap())
        .collect();
    let registry = Registry::from_sources(&sources).unwrap();
    let mut all_phrases = BTreeSet::new();

    for (file, raw_source) in files.iter().zip(sources.iter()) {
        let raw: serde_json::Value = serde_json::from_str(raw_source).unwrap();
        let name = raw["name"].as_str().unwrap();
        let manifest = registry.resolve(name).unwrap();
        let contract = manifest.execution_contract().unwrap();

        // Effects must be a subset of capabilities and placed in a known category.
        let caps: BTreeSet<&str> = contract.capabilities.iter().map(String::as_str).collect();
        for effect in &contract.effects {
            assert!(
                caps.contains(effect.as_str()),
                "{file}: effect {effect} missing from capabilities"
            );
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{file}: effect {effect} is undeclared"
            );
        }

        // Parameters must use "string" (not "text") and include descriptions.
        let params = raw["parameters"].as_object().unwrap();
        let input_ports = raw["contract"]["ports"]["inputs"].as_object().unwrap();
        for (param_name, spec) in params {
            assert_ne!(
                spec["type"].as_str(),
                Some("text"),
                "{file}: parameter {param_name} must use type \"string\""
            );
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{file}: parameter {param_name} missing description"
            );
            assert!(
                input_ports.contains_key(param_name),
                "{file}: contract.ports.inputs missing parameter {param_name}"
            );
        }

        // contract.output and ports.outputs.value.schema must match.
        let mut expected_output_schema = raw["contract"]["output"].clone();
        expected_output_schema
            .as_object_mut()
            .unwrap()
            .remove("encoding");
        assert_eq!(
            raw["contract"]["ports"]["outputs"]["value"]["schema"], expected_output_schema,
            "{file}: output schema mismatch"
        );

        // Phrases must be unique across all three manifests.
        assert!(!manifest.phrases.is_empty(), "{file}: missing phrases");
        for phrase in &manifest.phrases {
            assert!(
                all_phrases.insert(phrase.clone()),
                "{file}: duplicate phrase {phrase:?}"
            );
        }

        // Exactly one deterministic dry_run example that parses and validates.
        assert_eq!(manifest.examples.len(), 1, "{file}: expected 1 example");
        let example = &manifest.examples[0];
        assert!(
            example.program.contains("dry_run true"),
            "{file}: example must use dry_run true"
        );
        assert_eq!(example.expected_output["dry_run"], serde_json::json!(true));
        let parsed = flow::parser::parse(&example.program).unwrap();
        let call = match &parsed.steps[0].kind {
            flow::ast::StepKind::Invoke { call, .. } => call,
            other => panic!("{file}: unexpected step {other:?}"),
        };
        let resolved = registry.resolve_call(call).unwrap();
        assert_eq!(resolved.name, name);
        resolved.validate(call).unwrap();
    }
}
