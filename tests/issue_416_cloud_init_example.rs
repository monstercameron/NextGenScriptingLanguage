//! Issue #416: the cloud-init example program parses, validates, and compiles to
//! POSIX sh/dash; the cloud-init guide and cloud-config template match it; both
//! OCI Containerfiles follow their minimal/Ubuntu contracts; and release.yml
//! stays valid YAML with all external actions pinned to 40-char commit SHAs.

use flow::{compile_sh, manifest::Registry, parser, runtime};
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    path::Path,
    process::{Command, Stdio},
};

fn project_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn check_shell_syntax(shell: &str, script: &str) {
    let mut child = match Command::new(shell)
        .arg("-n")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => panic!("spawn {shell} -n: {error}"),
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin
        .write_all(script.as_bytes())
        .unwrap_or_else(|error| panic!("write script to {shell} -n: {error}"));
    drop(stdin);
    let output = child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("wait for {shell} -n: {error}"));
    assert!(
        output.status.success(),
        "{shell} -n failed (status {:?}):\nstderr:\n{}\nscript:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
        script
    );
}

#[test]
fn cloud_init_user_data_program_parses_and_validates() {
    let source = project_file("examples/cloud-init/user-data.program");
    let program = parser::parse(&source).expect("cloud-init example parses");
    runtime::validate_with_arguments(&program, &Registry::default(), &BTreeMap::new())
        .expect("cloud-init example validates");
}

#[test]
fn cloud_init_user_data_program_compiles_to_posix_sh_and_passes_syntax_check() {
    let source = project_file("examples/cloud-init/user-data.program");
    let program = parser::parse(&source).expect("cloud-init example parses");
    let compiled = compile_sh::compile(
        &program,
        &Registry::default(),
        "user-data.program",
        source.as_bytes(),
    )
    .expect("cloud-init example compiles to POSIX sh");
    assert!(
        compiled.starts_with("#!/bin/sh\n"),
        "compiled script must start with POSIX sh shebang"
    );
    assert!(
        compiled.contains("\nset -e\n"),
        "compiled script must enable set -e"
    );
    assert!(
        !compiled.contains("pipefail"),
        "compiled script must remain dash-compatible without pipefail"
    );
    check_shell_syntax("sh", &compiled);
    check_shell_syntax("dash", &compiled);
}

#[test]
fn cloud_init_guide_runs_the_program_with_a_run_record() {
    let guide = project_file("docs/cloud-init.md");
    let run_line = guide
        .lines()
        .find(|line| line.contains("/bin/execute run "))
        .expect("guide has an execute run line");
    assert!(
        run_line.contains("/srv/execute/user-data.program"),
        "run line names the program: {run_line}"
    );
    assert!(
        run_line.contains("--record "),
        "run line keeps a run record: {run_line}"
    );
}

#[test]
fn cloud_init_guide_embeds_the_example_program_text() {
    let guide = project_file("docs/cloud-init.md");
    let source = project_file("examples/cloud-init/user-data.program");
    for line in source.lines().filter(|line| !line.trim().is_empty()) {
        assert!(
            guide.contains(line.trim()),
            "guide write_files is missing example line: {line}"
        );
    }
}

#[test]
fn cloud_init_guide_and_template_cover_apt_oci_and_dash_bootstrap() {
    let guide = project_file("docs/cloud-init.md");
    for expected in [
        "packaging/oci/Containerfile.musl",
        "packaging/oci/Containerfile.ubuntu",
        "examples/cloud-init/cloud-config.yaml",
        "compile --to sh",
        "dash",
        "SHA256SUMS",
        "#417",
    ] {
        assert!(
            guide.contains(expected),
            "docs/cloud-init.md is missing {expected:?}"
        );
    }

    let template = project_file("examples/cloud-init/cloud-config.yaml");
    assert!(
        template.starts_with("#cloud-config\n"),
        "cloud-config template must start with #cloud-config"
    );
    let source = project_file("examples/cloud-init/user-data.program");
    for line in source.lines().filter(|line| !line.trim().is_empty()) {
        assert!(
            template.contains(line.trim()),
            "cloud-config.yaml write_files is missing example line: {line}"
        );
    }
    for expected in ["--record", "--checkpoint", "compile --to sh", "dash -n"] {
        assert!(
            template.contains(expected),
            "cloud-config.yaml is missing {expected:?}"
        );
    }
}

#[test]
fn oci_containerfiles_follow_minimal_and_ubuntu_contracts() {
    let musl = project_file("packaging/oci/Containerfile.musl");
    for expected in [
        "FROM scratch",
        "bin/execute",
        "bin/execute-model",
        "bin/execute-applet",
        "/usr/share/execute/manifests",
        "USER 65532:65532",
        r#"ENTRYPOINT ["/usr/bin/execute"]"#,
    ] {
        assert!(
            musl.contains(expected),
            "Containerfile.musl is missing {expected:?}"
        );
    }
    assert!(
        !musl.contains("apt-get"),
        "Containerfile.musl must stay minimal without apt-get"
    );

    let ubuntu = project_file("packaging/oci/Containerfile.ubuntu");
    for expected in [
        "ubuntu:24.04",
        "dash",
        "bin/execute",
        "/usr/share/execute/manifests",
        "USER 65532:65532",
        r#"ENTRYPOINT ["/usr/bin/execute"]"#,
    ] {
        assert!(
            ubuntu.contains(expected),
            "Containerfile.ubuntu is missing {expected:?}"
        );
    }
}

#[test]
fn release_workflow_oci_job_pins_actions_and_is_valid_yaml() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml");
    let workflow = project_file(".github/workflows/release.yml");
    for expected in [
        "\n  oci:\n",
        "packaging/oci/Containerfile.musl",
        "packaging/oci/Containerfile.ubuntu",
        "compile --to sh",
        "dash -n",
    ] {
        assert!(
            workflow.contains(expected),
            "release.yml is missing {expected:?}"
        );
    }

    for line in workflow.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("- uses:")
            .or_else(|| trimmed.strip_prefix("uses:"))
        else {
            continue;
        };
        let target = rest
            .split('#')
            .next()
            .expect("action reference before comment")
            .trim();
        if target.starts_with("./") {
            continue;
        }
        let (_action, sha) = target
            .split_once('@')
            .unwrap_or_else(|| panic!("unpinned action reference: {target}"));
        assert!(
            sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "action must be pinned to a 40-char lowercase commit SHA: {target}"
        );
    }

    match Command::new("ruby")
        .args([
            "-ryaml",
            "-e",
            "YAML.safe_load_file(ARGV[0], aliases: true)",
        ])
        .arg(&path)
        .output()
    {
        Ok(output) => assert!(
            output.status.success(),
            "release.yml failed YAML validation:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("spawn ruby YAML check: {error}"),
    }
}
