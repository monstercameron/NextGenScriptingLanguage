//! Issue #238: first-class error codes for exit status, signals, errno, HTTP
//! statuses, and applet contract declarations.

use flow::ast::Value;
use flow::contracts::{
    effect_category, exit_status_code, http_error_code, http_status_class, valid_error_code,
    validate_declared_error_codes, validate_error_code_specs, validate_matched_error_code,
    AppletContract, EffectCertainty, ErrorCodeSpec, HttpErrorInfo, RemoteError, RemoteErrorKind,
};
use flow::runtime::execution_result::{errno_name_for_kind, error_value, signal_name};
use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};

fn record(value: Value) -> BTreeMap<String, Value> {
    let Value::Record(fields) = value else {
        panic!("expected a record value, got {value:?}");
    };
    fields
}

fn minimal_contract_with_outcomes(outcomes_json: serde_json::Value) -> AppletContract {
    serde_json::from_value(serde_json::json!({
        "version": 1,
        "outcomes": outcomes_json,
    }))
    .expect("valid minimal applet contract")
}

#[test]
fn http_status_classes_and_symbolic_codes_cover_standard_ranges() {
    assert_eq!(http_status_class(101), Some("informational"));
    assert_eq!(http_status_class(200), Some("success"));
    assert_eq!(http_status_class(204), Some("success"));
    assert_eq!(http_status_class(301), Some("redirect"));
    assert_eq!(http_status_class(404), Some("client_error"));
    assert_eq!(http_status_class(429), Some("client_error"));
    assert_eq!(http_status_class(500), Some("server_error"));
    assert_eq!(http_status_class(503), Some("server_error"));
    assert_eq!(http_status_class(0), None);
    assert_eq!(http_status_class(99), None);
    assert_eq!(http_status_class(600), None);

    let cases = [
        (301, "http_redirect"),
        (302, "http_redirect"),
        (307, "http_redirect"),
        (400, "http_bad_request"),
        (401, "http_unauthorized"),
        (403, "http_forbidden"),
        (404, "http_not_found"),
        (405, "http_method_not_allowed"),
        (408, "http_timeout"),
        (409, "http_conflict"),
        (410, "http_gone"),
        (413, "http_payload_too_large"),
        (422, "http_unprocessable"),
        (429, "http_rate_limited"),
        (418, "http_client_error"),
        (500, "http_server_error"),
        (502, "http_bad_gateway"),
        (503, "http_unavailable"),
        (504, "http_gateway_timeout"),
        (507, "http_server_error"),
    ];
    for (status, expected) in cases {
        assert_eq!(http_error_code(status), Some(expected), "status {status}");
        let info = HttpErrorInfo::from_status(status);
        assert_eq!(info.status, status);
        assert_eq!(info.class, http_status_class(status));
        assert_eq!(info.code, Some(expected));
    }

    for status in [0, 99, 100, 199, 200, 204, 299, 600] {
        assert_eq!(http_error_code(status), None, "status {status}");
    }
}

#[test]
fn remote_http_errors_expose_structured_fields_without_fake_exit_status() {
    for (status, class, code) in [
        (302, "redirect", "http_redirect"),
        (404, "client_error", "http_not_found"),
        (429, "client_error", "http_rate_limited"),
        (500, "server_error", "http_server_error"),
        (503, "server_error", "http_unavailable"),
    ] {
        let err = RemoteError {
            kind: RemoteErrorKind::HttpStatus(status),
            effect_certainty: EffectCertainty::Uncertain,
        };
        assert_eq!(err.http_status(), Some(status));
        assert_eq!(
            err.http_error(),
            Some(HttpErrorInfo {
                status,
                class: Some(class),
                code: Some(code),
            })
        );

        let caught = record(error_value(&anyhow::Error::new(err)));
        assert_eq!(
            caught.get("kind"),
            Some(&Value::String("transport_error".into()))
        );
        assert_eq!(caught.get("status"), Some(&Value::Null));
        assert_eq!(
            caught.get("http_status"),
            Some(&Value::Integer(i64::from(status)))
        );
        assert_eq!(caught.get("http_class"), Some(&Value::String(class.into())));
        assert_eq!(caught.get("code"), Some(&Value::String(code.into())));
        assert_eq!(
            caught.get("message"),
            Some(&Value::String(format!("http_status {status}")))
        );
        assert_eq!(
            caught.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    let timeout = RemoteError {
        kind: RemoteErrorKind::Timeout,
        effect_certainty: EffectCertainty::Uncertain,
    };
    assert_eq!(timeout.http_status(), None);
    assert_eq!(timeout.http_error(), None);
    let caught_timeout = record(error_value(&anyhow::Error::new(timeout)));
    assert_eq!(caught_timeout.get("http_status"), Some(&Value::Null));
    assert_eq!(caught_timeout.get("http_class"), Some(&Value::Null));
    assert_eq!(caught_timeout.get("code"), Some(&Value::Null));
}

#[cfg(all(feature = "remote", not(target_arch = "wasm32")))]
#[test]
fn remote_module_reexports_http_error_helpers() {
    assert_eq!(flow::remote::http_status_class(404), Some("client_error"));
    assert_eq!(flow::remote::http_error_code(404), Some("http_not_found"));
    assert_eq!(
        flow::remote::http_error_code(429),
        Some("http_rate_limited")
    );
    assert_eq!(
        flow::remote::http_error_code(500),
        Some("http_server_error")
    );
}

#[cfg(all(feature = "model", not(target_arch = "wasm32")))]
#[test]
fn model_http_errors_expose_structured_fields_and_keep_diagnostic() {
    for (status, class, code) in [
        (302, "redirect", "http_redirect"),
        (401, "client_error", "http_unauthorized"),
        (404, "client_error", "http_not_found"),
        (429, "client_error", "http_rate_limited"),
        (500, "server_error", "http_server_error"),
        (503, "server_error", "http_unavailable"),
    ] {
        let err = flow::models::http_status_error(status);
        assert_eq!(
            flow::models::diagnostic(&err),
            format!("http_status {status}")
        );
        assert_eq!(flow::models::http_status(&err), Some(status));
        assert_eq!(
            flow::models::http_error(&err),
            Some(HttpErrorInfo {
                status,
                class: Some(class),
                code: Some(code),
            })
        );

        let caught = record(error_value(&err));
        assert_eq!(
            caught.get("kind"),
            Some(&Value::String("transport_error".into()))
        );
        assert_eq!(caught.get("status"), Some(&Value::Null));
        assert_eq!(
            caught.get("http_status"),
            Some(&Value::Integer(i64::from(status)))
        );
        assert_eq!(caught.get("http_class"), Some(&Value::String(class.into())));
        assert_eq!(caught.get("code"), Some(&Value::String(code.into())));
        assert_eq!(
            caught.get("message"),
            Some(&Value::String(format!("http_status {status}")))
        );
        assert_eq!(
            caught.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    let non_http = anyhow::anyhow!("plain failure");
    assert_eq!(flow::models::http_status(&non_http), None);
    assert_eq!(flow::models::http_error(&non_http), None);
}

#[test]
fn exit_status_code_matches_sysexits_and_shell_conventions() {
    let expected = [
        (64, "usage"),
        (65, "data_error"),
        (66, "no_input"),
        (69, "unavailable"),
        (70, "software"),
        (75, "temp_fail"),
        (77, "no_permission"),
        (78, "config"),
        (126, "not_executable"),
        (127, "not_found"),
        (130, "interrupted"),
    ];
    for (status, code) in expected {
        assert_eq!(exit_status_code(status), Some(code), "status {status}");
    }
    for status in [0, 1, 2, 63, 71, 76, 125, 128, 255, -1] {
        assert_eq!(exit_status_code(status), None, "status {status}");
    }
}

#[test]
fn errno_names_and_io_records_are_portable_across_platforms() {
    let mapped = [
        (ErrorKind::NotFound, "ENOENT"),
        (ErrorKind::PermissionDenied, "EACCES"),
        (ErrorKind::AlreadyExists, "EEXIST"),
        (ErrorKind::ConnectionRefused, "ECONNREFUSED"),
        (ErrorKind::ConnectionReset, "ECONNRESET"),
        (ErrorKind::ConnectionAborted, "ECONNABORTED"),
        (ErrorKind::NotConnected, "ENOTCONN"),
        (ErrorKind::AddrInUse, "EADDRINUSE"),
        (ErrorKind::AddrNotAvailable, "EADDRNOTAVAIL"),
        (ErrorKind::BrokenPipe, "EPIPE"),
        (ErrorKind::TimedOut, "ETIMEDOUT"),
        (ErrorKind::Interrupted, "EINTR"),
        (ErrorKind::OutOfMemory, "ENOMEM"),
        (ErrorKind::StorageFull, "ENOSPC"),
        (ErrorKind::ResourceBusy, "EBUSY"),
        (ErrorKind::ExecutableFileBusy, "ETXTBSY"),
        (ErrorKind::IsADirectory, "EISDIR"),
        (ErrorKind::NotADirectory, "ENOTDIR"),
        (ErrorKind::DirectoryNotEmpty, "ENOTEMPTY"),
        (ErrorKind::ReadOnlyFilesystem, "EROFS"),
        (ErrorKind::CrossesDevices, "EXDEV"),
        (ErrorKind::FileTooLarge, "EFBIG"),
        (ErrorKind::ArgumentListTooLong, "E2BIG"),
        (ErrorKind::TooManyLinks, "EMLINK"),
        (ErrorKind::Deadlock, "EDEADLK"),
    ];
    for (kind, name) in mapped {
        assert_eq!(errno_name_for_kind(kind), Some(name), "{kind:?}");
        let caught = record(error_value(&anyhow::Error::new(Error::new(kind, "boom"))));
        assert_eq!(caught.get("errno_name"), Some(&Value::String(name.into())));
        assert_eq!(caught.get("http_status"), Some(&Value::Null));
        assert_eq!(caught.get("http_class"), Some(&Value::Null));
    }

    for ambiguous in [
        ErrorKind::WouldBlock,
        ErrorKind::InvalidInput,
        ErrorKind::InvalidData,
        ErrorKind::Unsupported,
        ErrorKind::UnexpectedEof,
        ErrorKind::Other,
    ] {
        assert_eq!(errno_name_for_kind(ambiguous), None, "{ambiguous:?}");
    }
}

#[cfg(unix)]
#[test]
fn unix_signal_names_map_platform_signal_numbers() {
    assert_eq!(signal_name(libc::SIGHUP), Some("SIGHUP"));
    assert_eq!(signal_name(libc::SIGINT), Some("SIGINT"));
    assert_eq!(signal_name(libc::SIGKILL), Some("SIGKILL"));
    assert_eq!(signal_name(libc::SIGPIPE), Some("SIGPIPE"));
    assert_eq!(signal_name(libc::SIGTERM), Some("SIGTERM"));
    assert_eq!(signal_name(libc::SIGTTIN), Some("SIGTTIN"));
    assert_eq!(signal_name(libc::SIGTTOU), Some("SIGTTOU"));
    assert_eq!(signal_name(0), None);
    assert_eq!(signal_name(999), None);
}

#[cfg(not(unix))]
#[test]
fn windows_signal_names_are_absent_while_io_errno_names_work() {
    for signal in [1, 2, 9, 13, 15] {
        assert_eq!(signal_name(signal), None);
    }
    assert_eq!(errno_name_for_kind(ErrorKind::NotFound), Some("ENOENT"));
    assert_eq!(
        errno_name_for_kind(ErrorKind::PermissionDenied),
        Some("EACCES")
    );
}

#[test]
fn error_code_declaration_validation_and_contract_matching() {
    assert!(valid_error_code("http_not_found"));
    assert!(valid_error_code("http_rate_limited"));
    assert!(valid_error_code("provider.rate-limit_1"));
    assert!(!valid_error_code(""));
    assert!(!valid_error_code("NOT_FOUND"));
    assert!(!valid_error_code("not found"));
    assert!(!valid_error_code("not/found"));
    assert!(!valid_error_code(&"a".repeat(129)));

    validate_declared_error_codes(&[
        "http_not_found".into(),
        "http_rate_limited".into(),
        "http_server_error".into(),
    ])
    .unwrap();
    assert!(
        validate_declared_error_codes(&["http_not_found".into(), "http_not_found".into()]).is_err()
    );
    assert!(validate_declared_error_codes(&["BadCode".into()]).is_err());

    let specs = vec![
        ErrorCodeSpec {
            code: "http_not_found".into(),
            retryable: false,
            http_status: Some(404),
            description: Some("remote resource does not exist".into()),
        },
        ErrorCodeSpec {
            code: "http_rate_limited".into(),
            retryable: true,
            http_status: Some(429),
            description: Some("remote endpoint throttled the request".into()),
        },
    ];
    validate_error_code_specs(&specs).unwrap();

    let bad_status = ErrorCodeSpec {
        code: "ok".into(),
        retryable: false,
        http_status: Some(200),
        description: None,
    };
    assert!(bad_status.validate().is_err());

    let bad_description = ErrorCodeSpec {
        code: "bad_desc".into(),
        retryable: false,
        http_status: None,
        description: Some("   ".into()),
    };
    assert!(bad_description.validate().is_err());

    let nul_description = ErrorCodeSpec {
        code: "nul_desc".into(),
        retryable: false,
        http_status: None,
        description: Some("oops\0".into()),
    };
    assert!(nul_description.validate().is_err());

    let mut duplicate = specs.clone();
    duplicate.push(specs[0].clone());
    assert!(validate_error_code_specs(&duplicate).is_err());

    let contract = minimal_contract_with_outcomes(serde_json::json!([
        {"status": 0, "name": "success", "kind": "success"},
        {"status": 75, "name": "busy", "kind": "retryable"},
        {"status": 127, "name": "missing_tool", "kind": "failure"}
    ]));
    let declared = contract.declared_error_codes();
    assert!(!declared.contains("success"));
    assert!(declared.contains("busy"));
    assert!(declared.contains("temp_fail"));
    assert!(declared.contains("missing_tool"));
    assert!(declared.contains("not_found"));

    assert!(contract.can_return_error_code("temp_fail", &specs));
    assert!(contract.can_return_error_code("busy", &specs));
    assert!(contract.can_return_error_code("not_found", &specs));
    assert!(contract.can_return_error_code("http_rate_limited", &specs));
    assert!(!contract.can_return_error_code("http_unauthorized", &specs));

    validate_matched_error_code(&contract, &specs, "temp_fail").unwrap();
    validate_matched_error_code(&contract, &specs, "missing_tool").unwrap();
    validate_matched_error_code(&contract, &specs, "http_not_found").unwrap();
    assert!(validate_matched_error_code(&contract, &specs, "http_unauthorized").is_err());
    assert!(validate_matched_error_code(&contract, &specs, "InvalidCode").is_err());
}

#[test]
fn privilege_elevate_effect_maps_to_system_category() {
    assert_eq!(effect_category("privilege.elevate"), "system");
}
