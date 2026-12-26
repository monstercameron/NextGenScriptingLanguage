use flow::manifest::{CapabilityProviderMap, CapabilityWhen, Manifest, Registry, ResolutionSource};
use flow::packages::{
    resolve_distro_package_plan, DistroPackageRequest, PackageNameMap, PackageOperation,
    PackageProvider, PackagesError,
};
use flow::sysfacts::{
    AudioStack, DisplayServer, DistroFamily, Facts, HostCapabilityProfile, HostProbeHints,
    NotificationDaemon, Os, PackageManager, ServiceManager, SysFacts,
};
use std::fs;
use tempfile::tempdir;

fn facts_for_os(id: &str, id_like: &[&str]) -> SysFacts {
    Facts {
        os: Os {
            id: Some(id.to_string()),
            id_like: if id_like.is_empty() {
                None
            } else {
                Some(id_like.iter().map(|s| (*s).to_string()).collect())
            },
            version_id: None,
            codename: None,
        },
        ..Facts::default()
    }
}

fn omarchy_profile() -> HostCapabilityProfile {
    let facts = facts_for_os("omarchy", &["arch"]);
    let hints = HostProbeHints::new()
        .with_binaries(["pacman", "systemctl", "wpctl", "hyprctl", "makoctl"])
        .with_env("HYPRLAND_INSTANCE_SIGNATURE", "fixture-sig")
        .with_env("WAYLAND_DISPLAY", "wayland-1");
    HostCapabilityProfile::from_facts_with_hints(&facts, &hints)
}

fn arch_swaync_profile() -> HostCapabilityProfile {
    let facts = facts_for_os("arch", &[]);
    let hints = HostProbeHints::new()
        .with_binaries(["pacman", "systemctl", "wpctl", "swaync-client"])
        .with_env("XDG_SESSION_TYPE", "wayland");
    HostCapabilityProfile::from_facts_with_hints(&facts, &hints)
}

fn ubuntu_apt_snap_profile() -> HostCapabilityProfile {
    let facts = facts_for_os("ubuntu", &["debian"]);
    let hints = HostProbeHints::new()
        .with_binaries(["apt-get", "snap", "systemctl", "pactl", "notify-send"])
        .with_env("XDG_SESSION_TYPE", "x11")
        .with_env("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")
        .with_env("DISPLAY", ":0");
    HostCapabilityProfile::from_facts_with_hints(&facts, &hints)
}

fn ubuntu_snap_only_profile() -> HostCapabilityProfile {
    let facts = facts_for_os("ubuntu", &["debian"]);
    let hints = HostProbeHints::new()
        .with_binaries(["snap", "systemctl", "wpctl", "notify-send"])
        .with_env("XDG_SESSION_TYPE", "wayland");
    HostCapabilityProfile::from_facts_with_hints(&facts, &hints)
}

fn alpine_profile() -> HostCapabilityProfile {
    let facts = facts_for_os("alpine", &[]);
    let hints = HostProbeHints::new().with_binaries(["apk", "openrc"]);
    HostCapabilityProfile::from_facts_with_hints(&facts, &hints)
}

fn minimal_manifest(name: &str, binary: &str) -> String {
    serde_json::json!({
        "name": name,
        "binary": binary,
        "arguments": []
    })
    .to_string()
}

fn provider_manifest(name: &str, binary: &str, provides: &str, when: serde_json::Value) -> String {
    serde_json::json!({
        "name": name,
        "binary": binary,
        "provides": provides,
        "when": when,
        "arguments": []
    })
    .to_string()
}

fn cross_distro_registry() -> Registry {
    Registry::from_sources(&[
        minimal_manifest("pkg.ensure", "@execute-applet"),
        minimal_manifest("pkg.info", "@execute-applet"),
        minimal_manifest("pkg.list", "@execute-applet"),
        minimal_manifest("apt.ensure", "@execute-applet"),
        minimal_manifest("apt.policy", "@execute-applet"),
        minimal_manifest("dpkg.list", "@execute-applet"),
        minimal_manifest("snap.ensure", "@execute-applet"),
        minimal_manifest("snap.list", "@execute-applet"),
        minimal_manifest("systemd.ensure", "@execute-applet"),
        minimal_manifest("systemd.try_restart", "@execute-applet"),
        minimal_manifest("osd.volume", "swayosd-client"),
        minimal_manifest("hypr.monitors", "hyprctl"),
        minimal_manifest("notify.send", "notify-send"),
        minimal_manifest("notify.dismiss", "makoctl"),
    ])
    .expect("fixture registry loads")
}

#[test]
fn profile_detection_covers_arch_omarchy_and_ubuntu_debian() {
    let omarchy = omarchy_profile();
    assert!(omarchy.is_supported());
    assert_eq!(omarchy.distro_family, DistroFamily::Arch);
    assert_eq!(omarchy.package_manager, PackageManager::Pacman);
    assert_eq!(omarchy.service_manager, ServiceManager::Systemd);
    assert_eq!(omarchy.audio_stack, AudioStack::Pipewire);
    assert_eq!(omarchy.display_server, DisplayServer::Hyprland);
    assert_eq!(omarchy.notification_daemon, NotificationDaemon::Mako);
    assert!(omarchy.supports_os_id("omarchy"));
    assert!(omarchy.supports_os_id("arch"));
    assert!(!omarchy.supports_os_id("ubuntu"));

    let arch_swaync = arch_swaync_profile();
    assert_eq!(arch_swaync.distro_family, DistroFamily::Arch);
    assert_eq!(arch_swaync.display_server, DisplayServer::Wayland);
    assert_eq!(arch_swaync.notification_daemon, NotificationDaemon::Swaync);

    let ubuntu = ubuntu_apt_snap_profile();
    assert!(ubuntu.is_supported());
    assert_eq!(ubuntu.distro_family, DistroFamily::Debian);
    assert_eq!(ubuntu.package_manager, PackageManager::Apt);
    assert_eq!(ubuntu.service_manager, ServiceManager::Systemd);
    assert_eq!(ubuntu.audio_stack, AudioStack::Pulseaudio);
    assert_eq!(ubuntu.display_server, DisplayServer::X11);
    assert_eq!(ubuntu.notification_daemon, NotificationDaemon::Gnome);
    assert!(ubuntu.has_binary("snap"));
    assert!(ubuntu.supports_os_id("ubuntu"));
    assert!(ubuntu.supports_os_id("debian"));
    assert!(!ubuntu.supports_os_id("arch"));

    let snap_only = ubuntu_snap_only_profile();
    assert_eq!(snap_only.distro_family, DistroFamily::Debian);
    assert_eq!(snap_only.package_manager, PackageManager::Snap);
    assert_eq!(snap_only.audio_stack, AudioStack::Pipewire);
    assert_eq!(snap_only.display_server, DisplayServer::Wayland);
    assert_eq!(
        snap_only.notification_daemon,
        NotificationDaemon::NotifySend
    );
}

#[test]
fn profile_detection_supports_id_like_and_fails_closed_on_unknown() {
    let cachy = HostCapabilityProfile::from_facts(&facts_for_os("cachyos", &["arch"]));
    assert_eq!(cachy.distro_family, DistroFamily::Arch);
    assert_eq!(cachy.package_manager, PackageManager::Pacman);

    let pop = HostCapabilityProfile::from_facts(&facts_for_os("pop", &["ubuntu", "debian"]));
    assert_eq!(pop.distro_family, DistroFamily::Debian);
    assert_eq!(pop.package_manager, PackageManager::Apt);

    let alpine = alpine_profile();
    assert!(!alpine.is_supported());
    assert_eq!(alpine.distro_family, DistroFamily::Unknown);
    assert_eq!(alpine.package_manager, PackageManager::Unknown);
    assert_eq!(alpine.service_manager, ServiceManager::Unknown);
    assert_eq!(alpine.audio_stack, AudioStack::Unknown);
    assert_eq!(alpine.display_server, DisplayServer::Unknown);
    assert_eq!(alpine.notification_daemon, NotificationDaemon::Unknown);

    let empty = HostCapabilityProfile::from_facts(&Facts::default());
    assert!(!empty.is_supported());
    assert_eq!(empty, HostCapabilityProfile::default());
}

#[test]
fn profile_from_root_reads_only_fixture_os_release() {
    let dir = tempdir().expect("tempdir");
    let etc = dir.path().join("etc");
    fs::create_dir_all(&etc).expect("mkdir etc");
    fs::write(
        etc.join("os-release"),
        "ID=ubuntu\nID_LIKE=debian\nVERSION_ID=\"24.04\"\n",
    )
    .expect("write os-release");

    let profile = HostCapabilityProfile::from_root(dir.path());
    assert_eq!(profile.os_id.as_deref(), Some("ubuntu"));
    assert_eq!(profile.os_id_like, vec!["debian"]);
    assert_eq!(profile.distro_family, DistroFamily::Debian);
    assert_eq!(profile.package_manager, PackageManager::Apt);
    assert!(profile.available_binaries.is_empty());
}

#[test]
fn package_plan_translates_abstract_requests_across_arch_and_ubuntu() {
    let mappings = PackageNameMap::default_mappings();
    let request = DistroPackageRequest::ensure(["fd", "build-essential", "pipewire", "ripgrep"]);

    let arch_plan = resolve_distro_package_plan(&omarchy_profile(), &request, &mappings)
        .expect("arch plan resolves");
    assert_eq!(arch_plan.provider, PackageProvider::Pacman);
    assert_eq!(arch_plan.operation, PackageOperation::Ensure);
    assert_eq!(arch_plan.actions[0].resolved_packages, vec!["fd"]);
    assert_eq!(arch_plan.actions[1].resolved_packages, vec!["base-devel"]);
    assert_eq!(
        arch_plan.actions[2].resolved_packages,
        vec!["pipewire", "wireplumber"]
    );
    assert_eq!(arch_plan.actions[3].resolved_packages, vec!["ripgrep"]);
    assert_eq!(arch_plan.actions[0].invocations[0].program, "pacman");
    assert!(arch_plan.actions[0].invocations[0]
        .args
        .contains(&"--needed".to_string()));

    let ubuntu_plan = resolve_distro_package_plan(&ubuntu_apt_snap_profile(), &request, &mappings)
        .expect("ubuntu plan resolves");
    assert_eq!(ubuntu_plan.provider, PackageProvider::Apt);
    assert_eq!(ubuntu_plan.actions[0].resolved_packages, vec!["fd-find"]);
    assert_eq!(
        ubuntu_plan.actions[1].resolved_packages,
        vec!["build-essential"]
    );
    assert_eq!(ubuntu_plan.actions[0].invocations[0].program, "apt-get");
    assert!(ubuntu_plan.actions[0].invocations[0]
        .args
        .contains(&"install".to_string()));

    let query_plan = resolve_distro_package_plan(
        &ubuntu_apt_snap_profile(),
        &DistroPackageRequest::query(["notify-send"]),
        &mappings,
    )
    .expect("ubuntu query resolves");
    assert_eq!(
        query_plan.actions[0].resolved_packages,
        vec!["libnotify-bin"]
    );
    assert_eq!(query_plan.actions[0].invocations[0].program, "dpkg-query");

    let remove_plan = resolve_distro_package_plan(
        &omarchy_profile(),
        &DistroPackageRequest::remove(["fd"]),
        &mappings,
    )
    .expect("arch remove resolves");
    assert_eq!(remove_plan.actions[0].invocations[0].program, "pacman");
    assert_eq!(remove_plan.actions[0].invocations[0].args[0], "-R");
}

#[test]
fn package_plan_supports_snap_and_flatpak_fallbacks_and_refuses_invalid_targets() {
    let mappings = PackageNameMap::default_mappings();

    let snap_plan = resolve_distro_package_plan(
        &ubuntu_snap_only_profile(),
        &DistroPackageRequest::ensure(["firefox"]),
        &mappings,
    )
    .expect("snap plan resolves");
    assert_eq!(snap_plan.provider, PackageProvider::Snap);
    assert_eq!(snap_plan.actions[0].invocations[0].program, "snap");
    assert_eq!(snap_plan.actions[0].resolved_packages, vec!["firefox"]);

    let facts = facts_for_os("ubuntu", &["debian"]);
    let hints = HostProbeHints::new().with_binaries(["apt-get", "flatpak", "systemctl"]);
    let ubuntu_with_flatpak = HostCapabilityProfile::from_facts_with_hints(&facts, &hints);
    let custom_map = PackageNameMap::new()
        .with_mapping("curl", PackageProvider::Apt, ["curl"])
        .with_mapping(
            "obsidian",
            PackageProvider::Flatpak,
            ["md.obsidian.Obsidian"],
        );
    let mixed = resolve_distro_package_plan(
        &ubuntu_with_flatpak,
        &DistroPackageRequest::ensure(["curl", "obsidian"])
            .with_fallbacks([PackageProvider::Flatpak]),
        &custom_map,
    )
    .expect("mixed fallback plan resolves");
    assert_eq!(mixed.actions[0].provider, PackageProvider::Apt);
    assert_eq!(mixed.actions[0].invocations[0].program, "apt-get");
    assert_eq!(mixed.actions[1].provider, PackageProvider::Flatpak);
    assert_eq!(mixed.actions[1].invocations[0].program, "flatpak");
    assert_eq!(
        mixed.actions[1].resolved_packages,
        vec!["md.obsidian.Obsidian"]
    );

    assert!(matches!(
        resolve_distro_package_plan(
            &ubuntu_apt_snap_profile(),
            &DistroPackageRequest::ensure(["curl"]).with_provider(PackageProvider::Pacman),
            &mappings,
        ),
        Err(PackagesError::UnsupportedProvider { .. })
    ));

    assert!(matches!(
        resolve_distro_package_plan(
            &alpine_profile(),
            &DistroPackageRequest::ensure(["curl"]),
            &mappings,
        ),
        Err(PackagesError::UnsupportedDistro { .. })
    ));

    assert_eq!(
        resolve_distro_package_plan(
            &omarchy_profile(),
            &DistroPackageRequest::ensure::<[&str; 0], &str>([]),
            &mappings,
        ),
        Err(PackagesError::NoNames)
    );

    assert!(matches!(
        resolve_distro_package_plan(
            &ubuntu_with_flatpak,
            &DistroPackageRequest::ensure(["curl"]).with_provider(PackageProvider::Flatpak),
            &PackageNameMap::new(),
        ),
        Err(PackagesError::MissingPackageMapping { .. })
    ));

    let bad_flatpak_map =
        PackageNameMap::new().with_mapping("bad", PackageProvider::Flatpak, ["not-an-app-id"]);
    assert!(matches!(
        resolve_distro_package_plan(
            &ubuntu_with_flatpak,
            &DistroPackageRequest::ensure(["bad"]).with_provider(PackageProvider::Flatpak),
            &bad_flatpak_map,
        ),
        Err(PackagesError::InvalidFlatpakSpec { .. })
    ));
}

#[test]
fn registry_resolve_for_profile_selects_expected_cross_distro_backends() {
    let registry = cross_distro_registry();
    let omarchy = omarchy_profile();
    let ubuntu = ubuntu_apt_snap_profile();
    let snap_only = ubuntu_snap_only_profile();

    assert_eq!(
        registry
            .resolve_for_profile("package.ensure", &omarchy)
            .unwrap()
            .name,
        "pkg.ensure"
    );
    assert_eq!(
        registry
            .resolve_for_profile("package.ensure", &ubuntu)
            .unwrap()
            .name,
        "apt.ensure"
    );
    assert_eq!(
        registry
            .resolve_for_profile("package.ensure", &snap_only)
            .unwrap()
            .name,
        "snap.ensure"
    );
    assert_eq!(
        registry
            .resolve_for_profile("package.query", &omarchy)
            .unwrap()
            .name,
        "pkg.info"
    );
    assert_eq!(
        registry
            .resolve_for_profile("package.query", &ubuntu)
            .unwrap()
            .name,
        "apt.policy"
    );
    assert_eq!(
        registry
            .resolve_for_profile("service.ensure", &omarchy)
            .unwrap()
            .name,
        "systemd.ensure"
    );
    assert_eq!(
        registry
            .resolve_for_profile("service.ensure", &ubuntu)
            .unwrap()
            .name,
        "systemd.ensure"
    );
    assert_eq!(
        registry
            .resolve_for_profile("display.monitors", &omarchy)
            .unwrap()
            .name,
        "hypr.monitors"
    );
    assert_eq!(
        registry
            .resolve_for_profile("notification.send", &omarchy)
            .unwrap()
            .name,
        "notify.send"
    );
    assert_eq!(
        registry
            .resolve_for_profile("notification.send", &ubuntu)
            .unwrap()
            .name,
        "notify.send"
    );
    assert_eq!(
        registry
            .resolve_for_profile("notification.dismiss", &omarchy)
            .unwrap()
            .name,
        "notify.dismiss"
    );
    assert_eq!(
        registry
            .resolve_for_profile("audio.volume.osd", &omarchy)
            .unwrap()
            .name,
        "osd.volume"
    );

    let direct = registry
        .resolve_for_profile_explained("pkg.ensure", &ubuntu)
        .expect("direct concrete applet lookup remains backwards-compatible");
    assert_eq!(direct.manifest.name, "pkg.ensure");
    assert_eq!(direct.source, ResolutionSource::DirectName);
}

#[test]
fn registry_resolve_for_profile_fails_closed_with_diagnostics_on_unsupported_platforms() {
    let registry = cross_distro_registry();
    let alpine = alpine_profile();
    let ubuntu = ubuntu_apt_snap_profile();

    let err = registry
        .resolve_for_profile_explained("package.ensure", &alpine)
        .expect_err("alpine must fail closed")
        .to_string();
    assert!(err.contains("unsupported platform"), "got: {err}");
    assert!(err.contains("package.ensure"), "got: {err}");
    assert!(err.contains("pkg.ensure"), "got: {err}");
    assert!(err.contains("apt.ensure"), "got: {err}");
    assert!(err.contains("snap.ensure"), "got: {err}");

    let hypr_err = registry
        .resolve_for_profile("display.monitors", &ubuntu)
        .expect_err("ubuntu x11 has no hyprland monitors backend")
        .to_string();
    assert!(hypr_err.contains("unsupported platform"), "got: {hypr_err}");
    assert!(hypr_err.contains("hypr.monitors"), "got: {hypr_err}");

    let dismiss_err = registry
        .resolve_for_profile("notification.dismiss", &ubuntu)
        .expect_err("gnome lacks mako notification dismiss")
        .to_string();
    assert!(
        dismiss_err.contains("unsupported platform"),
        "got: {dismiss_err}"
    );
    assert!(dismiss_err.contains("notify.dismiss"), "got: {dismiss_err}");

    let audio_err = registry
        .resolve_for_profile("audio.volume.osd", &ubuntu)
        .expect_err("pulseaudio profile does not match pipewire osd.volume")
        .to_string();
    assert!(
        audio_err.contains("unsupported platform"),
        "got: {audio_err}"
    );
}

#[test]
fn manifest_provides_and_when_rules_support_tie_breaking_and_reject_ambiguity() {
    let registry = Registry::from_sources(&[
        provider_manifest(
            "custom.arch_pkg",
            "pacman",
            "custom.pkg",
            serde_json::json!({
                "distro_family": "arch",
                "binaries": ["pacman"],
                "priority": 10
            }),
        ),
        provider_manifest(
            "custom.omarchy_pkg",
            "pacman",
            "custom.pkg",
            serde_json::json!({
                "os_id": ["omarchy"],
                "distro_family": "arch",
                "binaries": ["pacman"],
                "priority": 10
            }),
        ),
        provider_manifest(
            "custom.wayland_display",
            "wlr-randr",
            "custom.display",
            serde_json::json!({
                "display_server": "wayland"
            }),
        ),
        provider_manifest(
            "custom.notify_fallback",
            "notify-send",
            "custom.notify",
            serde_json::json!({
                "notification_daemon": "notify-send"
            }),
        ),
    ])
    .expect("manifests with provides/when parse");

    let omarchy_res = registry
        .resolve_for_profile_explained("custom.pkg", &omarchy_profile())
        .expect("specificity breaks tie for omarchy");
    assert_eq!(omarchy_res.manifest.name, "custom.omarchy_pkg");
    assert_eq!(omarchy_res.source, ResolutionSource::ManifestProvides);
    assert_eq!(omarchy_res.candidates_considered.len(), 2);
    assert!(omarchy_res.reason.contains("custom.omarchy_pkg"));

    let arch_res = registry
        .resolve_for_profile("custom.pkg", &arch_swaync_profile())
        .expect("plain arch picks generic arch rule");
    assert_eq!(arch_res.name, "custom.arch_pkg");

    let wayland_on_hypr = registry
        .resolve_for_profile("custom.display", &omarchy_profile())
        .expect("wayland rule matches hyprland");
    assert_eq!(wayland_on_hypr.name, "custom.wayland_display");
    assert!(registry
        .resolve_for_profile("custom.display", &ubuntu_apt_snap_profile())
        .is_err());

    let hyphen_notify = registry
        .resolve_for_profile("custom.notify", &ubuntu_snap_only_profile())
        .expect("hyphenated notify-send matches NotifySend");
    assert_eq!(hyphen_notify.name, "custom.notify_fallback");

    let ambiguous = Registry::from_sources(&[
        provider_manifest(
            "tie.a",
            "tool-a",
            "custom.tie",
            serde_json::json!({ "distro_family": "arch", "priority": 5 }),
        ),
        provider_manifest(
            "tie.b",
            "tool-b",
            "custom.tie",
            serde_json::json!({ "distro_family": "arch", "priority": 5 }),
        ),
    ])
    .expect("tie manifests parse");
    let tie_err = ambiguous
        .resolve_for_profile("custom.tie", &omarchy_profile())
        .expect_err("equal priority and specificity must fail closed")
        .to_string();
    assert!(tie_err.contains("ambiguous"), "got: {tie_err}");
    assert!(tie_err.contains("tie.a"), "got: {tie_err}");
    assert!(tie_err.contains("tie.b"), "got: {tie_err}");

    assert!(Registry::from_sources(&[serde_json::json!({
        "name": "bad.when_only",
        "binary": "tool",
        "when": { "distro_family": "arch" },
        "arguments": []
    })
    .to_string()])
    .is_err());

    let plain_manifest: &Manifest = registry.resolve("custom.arch_pkg").expect("manifest");
    assert_eq!(plain_manifest.provides(), Some("custom.pkg"));
    assert!(plain_manifest.when().is_some());

    let legacy_json = minimal_manifest("legacy.tool", "echo");
    let legacy_reg = Registry::from_sources(&[legacy_json]).expect("legacy manifest loads");
    let legacy = legacy_reg.resolve("legacy.tool").expect("legacy resolved");
    assert_eq!(legacy.provides(), None);
    assert_eq!(legacy.when(), None);
    let serialized = serde_json::to_value(legacy).expect("serialize");
    assert!(serialized.get("provides").is_none());
    assert!(serialized.get("when").is_none());
}

#[test]
fn capability_provider_map_resolves_names_and_rejects_ties() {
    let map = CapabilityProviderMap::new()
        .with_rule(
            "cap.demo",
            "demo.arch",
            CapabilityWhen {
                distro_family: Some("arch".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        )
        .with_rule(
            "cap.demo",
            "demo.debian",
            CapabilityWhen {
                distro_family: Some("debian".into()),
                priority: 10,
                ..CapabilityWhen::default()
            },
        );
    let picked = map
        .resolve_name("cap.demo", &ubuntu_apt_snap_profile())
        .expect("debian selects demo.debian");
    assert_eq!(picked.applet, "demo.debian");
    assert!(picked.reason.contains("demo.debian"));
    assert!(map.resolve_name("cap.demo", &alpine_profile()).is_err());
    assert!(map.resolve_name("cap.missing", &omarchy_profile()).is_err());
}
