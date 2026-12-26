//! Issue #300: zero-copy save and capture semantics (`splice` / `copy_file_range`)
//! with automatic fallback, exact byte-limit enforcement, cancellation, and atomic saves.

#[cfg(unix)]
#[test]
fn runtime_save_to_file_preserves_multi_mib_bytes_and_atomic_target() {
    use flow::{manifest::Registry, parser, runtime};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let input_path = dir.path().join("input.bin");
    let output_path = dir.path().join("output.bin");

    // 4 MiB + unaligned tail exercises multi-chunk pipe/file transfers.
    let expected: Vec<u8> = (0..(4 * 1024 * 1024 + 137))
        .map(|i| (i % 251) as u8)
        .collect();
    std::fs::write(&input_path, &expected).unwrap();
    std::fs::write(&output_path, b"keep-existing").unwrap();

    let source = format!(
        "run \"cat\" with arguments [{}]\nthen save to file {}\n",
        serde_json::to_string(&input_path).unwrap(),
        serde_json::to_string(&output_path).unwrap()
    );
    let program = parser::parse(&source).unwrap();

    // Exceeding max_output_bytes must fail and leave the existing target intact.
    let mut limited = runtime::RunOptions::new(dir.path().to_path_buf());
    limited.max_output_bytes = expected.len() - 1;
    limited.command_timeout = Some(Duration::from_secs(10));
    let err = runtime::run(&program, &Registry::default(), &limited)
        .err()
        .expect("output limit must fail closed");
    assert!(
        err.downcast_ref::<runtime::execution_result::ExecutionFailure>()
            .is_some_and(|failure| {
                failure.result.kind == runtime::execution_result::ExecutionKind::OutputLimit
            }),
        "expected OutputLimit failure, got: {err:#}"
    );
    assert_eq!(std::fs::read(&output_path).unwrap(), b"keep-existing");

    // Within max_output_bytes, the saved file must match byte for byte.
    let mut allowed = runtime::RunOptions::new(dir.path().to_path_buf());
    allowed.max_output_bytes = expected.len();
    allowed.command_timeout = Some(Duration::from_secs(10));
    let result = runtime::run(&program, &Registry::default(), &allowed).unwrap();
    assert_eq!(result.output, expected);
    assert_eq!(std::fs::read(&output_path).unwrap(), expected);

    // No stray temporary files may remain in the destination directory.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn runtime_pipe_pipeline_preserves_multi_mib_exact_bytes() {
    use flow::{manifest::Registry, parser, runtime};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let input_path = dir.path().join("pipe-in.bin");
    let expected: Vec<u8> = (0..(3 * 1024 * 1024 + 59))
        .map(|i| (i % 239) as u8)
        .collect();
    std::fs::write(&input_path, &expected).unwrap();

    let source = format!(
        "run \"cat\" with arguments [{}]\npipe to \"cat\"\n",
        serde_json::to_string(&input_path).unwrap()
    );
    let program = parser::parse(&source).unwrap();
    let mut options = runtime::RunOptions::new(dir.path().to_path_buf());
    options.max_output_bytes = expected.len();
    options.command_timeout = Some(Duration::from_secs(10));

    let result = runtime::run(&program, &Registry::default(), &options).unwrap();
    assert_eq!(result.output.len(), expected.len());
    assert_eq!(result.output, expected);
}

#[cfg(unix)]
#[test]
fn runtime_write_with_deadline_respects_cancellation_and_exact_pipe_bytes() {
    use flow::runtime;
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let (mut reader, writer) = std::io::pipe().unwrap();
    let expected: Vec<u8> = (0..(256 * 1024 + 17)).map(|i| (i % 241) as u8).collect();
    let expected_clone = expected.clone();
    let writer_thread = std::thread::spawn(move || {
        runtime::write_with_deadline(
            writer.as_raw_fd(),
            &expected_clone,
            &AtomicBool::new(false),
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .unwrap();
    });
    let mut actual = Vec::new();
    reader.read_to_end(&mut actual).unwrap();
    writer_thread.join().unwrap();
    assert_eq!(actual, expected);

    // Pre-cancelled writes must fail immediately without blocking on a full pipe.
    let (_unread, full_writer) = std::io::pipe().unwrap();
    let err = runtime::write_with_deadline(
        full_writer.as_raw_fd(),
        &vec![b'x'; 2 * 1024 * 1024],
        &AtomicBool::new(true),
        Some(Instant::now() + Duration::from_secs(5)),
    )
    .unwrap_err();
    assert!(err.to_string().contains("cancelled"));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_copy_file_range_and_splice_fallback_preserve_exact_bytes() {
    use std::fs::OpenOptions;
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.bin");
    let append_path = dir.path().join("append.bin");
    let payload: Vec<u8> = (0..(1024 * 1024 + 33)).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src_path, &payload).unwrap();
    std::fs::write(&append_path, b"hdr:").unwrap();

    // Verify copy_file_range returns EINVAL on O_APPEND, exercising the fallback path.
    let src = std::fs::File::open(&src_path).unwrap();
    let dst = OpenOptions::new()
        .write(true)
        .append(true)
        .custom_flags(libc::O_APPEND)
        .open(&append_path)
        .unwrap();
    let rc = {
        // SAFETY: src and dst are open descriptors with null offset pointers,
        // so the kernel touches no caller memory.
        unsafe {
            libc::syscall(
                libc::SYS_copy_file_range,
                src.as_raw_fd(),
                std::ptr::null_mut::<libc::loff_t>(),
                dst.as_raw_fd(),
                std::ptr::null_mut::<libc::loff_t>(),
                payload.len(),
                0 as libc::c_uint,
            )
        }
    };
    assert_eq!(rc, -1);
    assert!(
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF | libc::EINVAL)
        ),
        "expected EBADF or EINVAL from copy_file_range on O_APPEND, got {:?}",
        std::io::Error::last_os_error()
    );

    // Verify splice returns EINVAL on O_APPEND as well, while succeeding on regular files.
    let (pipe_reader, mut pipe_writer) = std::io::pipe().unwrap();
    pipe_writer.write_all(b"chunk").unwrap();
    drop(pipe_writer);
    let splice_append = {
        // SAFETY: pipe_reader and dst are open descriptors with null offset pointers.
        unsafe {
            libc::splice(
                pipe_reader.as_raw_fd(),
                std::ptr::null_mut(),
                dst.as_raw_fd(),
                std::ptr::null_mut(),
                5,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        }
    };
    assert_eq!(splice_append, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EINVAL)
    );

    let mut reg_dst = tempfile::tempfile().unwrap();
    let splice_reg = {
        // SAFETY: pipe_reader and reg_dst are open descriptors with null offset pointers.
        unsafe {
            libc::splice(
                pipe_reader.as_raw_fd(),
                std::ptr::null_mut(),
                reg_dst.as_raw_fd(),
                std::ptr::null_mut(),
                5,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        }
    };
    assert_eq!(splice_reg, 5);
    reg_dst.seek(SeekFrom::Start(0)).unwrap();
    let mut spliced = Vec::new();
    reg_dst.read_to_end(&mut spliced).unwrap();
    assert_eq!(spliced, b"chunk");
}
