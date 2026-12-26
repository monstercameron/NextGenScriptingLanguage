//! Integration tests for GitHub issue #322: comment-preserving `conf.*` line
//! edits across dialect presets, section-scoped updates, quoting modes,
//! realistic desktop/system config fixtures, and symlink preservation.

use flow::applets::{execute_in_cwd, AppletError};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn run(operation: &str, arguments: Value, cwd: &Path) -> Result<Value, AppletError> {
    execute_in_cwd(operation, &args(arguments), &[], cwd)
}

fn changed(value: &Value) -> bool {
    value["changed"].as_bool().expect("changed is a boolean")
}

#[test]
fn alacritty_toml_font_size_section_scoped_and_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
# Alacritty configuration
[colors.primary]
background = \"#1e1e2e\"
size = 99

[font]
# base font size
size = 11.0

[font.normal]
family = \"JetBrains Mono\"
style = \"Regular\"
";
    let path = dir.path().join("alacritty.toml");
    fs::write(&path, fixture).unwrap();

    let first = run(
        "conf.set",
        json!({
            "path": "alacritty.toml",
            "dialect": "ini",
            "section": "font",
            "key": "size",
            "value": "12.5"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&first));
    let expected = fixture.replace("size = 11.0", "size = 12.5");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);

    // Second run with bracketed section form is a no-op.
    let second = run(
        "conf.set",
        json!({
            "path": "alacritty.toml",
            "dialect": "ini",
            "section": "[font]",
            "key": "size",
            "value": "12.5"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(!changed(&second));

    // Updating a quoted key inside [font.normal] leaves [colors.primary] and [font] intact.
    let family = run(
        "conf.set",
        json!({
            "path": "alacritty.toml",
            "dialect": "ini",
            "section": "[font.normal]",
            "key": "family",
            "value": "Fira Code",
            "quote": "double"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&family));
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.contains("# Alacritty configuration\n"));
    assert!(after.contains("size = 99\n"));
    assert!(after.contains("# base font size\nsize = 12.5\n"));
    assert!(after.contains("family = \"Fira Code\"\n"));
    assert!(after.contains("style = \"Regular\"\n"));

    let family_again = run(
        "conf.set",
        json!({
            "path": "alacritty.toml",
            "dialect": "ini",
            "section": "font.normal",
            "key": "family",
            "value": "Fira Code",
            "quote": "double"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(!changed(&family_again));
}

#[test]
fn ghostty_font_size_preserves_comments_and_uncomments_default() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
# Ghostty config
theme = tokyonight
# font-size = 11
window-padding-x = 8
";
    let path = dir.path().join("config");
    fs::write(&path, fixture).unwrap();

    let first = run(
        "conf.set",
        json!({
            "path": "config",
            "dialect": "ini",
            "key": "font-size",
            "value": "13",
            "uncomment": true
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&first));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\
# Ghostty config
theme = tokyonight
font-size = 13
window-padding-x = 8
"
    );

    let second = run(
        "conf.set",
        json!({
            "path": "config",
            "dialect": "ini",
            "key": "font-size",
            "value": "13",
            "uncomment": true
        }),
        dir.path(),
    )
    .unwrap();
    assert!(!changed(&second));
}

#[test]
fn foot_ini_updates_section_and_creates_missing_section() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
# foot terminal configuration
[main]
font=monospace:size=10
dpi-aware=yes

[colors]
alpha=0.95
";
    let path = dir.path().join("foot.ini");
    fs::write(&path, fixture).unwrap();

    let first = run(
        "conf.set",
        json!({
            "path": "foot.ini",
            "dialect": "ini",
            "section": "main",
            "key": "font",
            "value": "JetBrains Mono:size=12",
            "spaced": false
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&first));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\
# foot terminal configuration
[main]
font=JetBrains Mono:size=12
dpi-aware=yes

[colors]
alpha=0.95
"
    );

    let second = run(
        "conf.set",
        json!({
            "path": "foot.ini",
            "dialect": "ini",
            "section": "main",
            "key": "font",
            "value": "JetBrains Mono:size=12",
            "spaced": false
        }),
        dir.path(),
    )
    .unwrap();
    assert!(!changed(&second));

    let added_section = run(
        "conf.set",
        json!({
            "path": "foot.ini",
            "dialect": "ini",
            "section": "text-bindings",
            "key": "scrollback",
            "value": "none",
            "spaced": false
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&added_section));
    let final_text = fs::read_to_string(&path).unwrap();
    assert!(final_text.ends_with("\n\n[text-bindings]\nscrollback=none\n"));
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "foot.ini",
                "dialect": "ini",
                "section": "text-bindings",
                "key": "scrollback",
                "value": "none",
                "spaced": false
            }),
            dir.path(),
        )
        .unwrap()
    ));
}

#[test]
fn shell_env_dialect_ufw_locale_and_grub() {
    let dir = tempfile::tempdir().unwrap();
    let ufw = dir.path().join("ufw.conf");
    fs::write(&ufw, "# /etc/ufw/ufw.conf\nENABLED=no\nLOGLEVEL=low\n").unwrap();

    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "ufw.conf",
                "dialect": "shell_env",
                "key": "ENABLED",
                "value": "yes"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_eq!(
        fs::read_to_string(&ufw).unwrap(),
        "# /etc/ufw/ufw.conf\nENABLED=yes\nLOGLEVEL=low\n"
    );
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "ufw.conf",
                "dialect": "shell_env",
                "key": "ENABLED",
                "value": "yes"
            }),
            dir.path(),
        )
        .unwrap()
    ));

    let locale = dir.path().join("locale.conf");
    fs::write(&locale, "LANG=C\n").unwrap();
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "locale.conf",
                "dialect": "shell_env",
                "key": "LANG",
                "value": "en_US.UTF-8"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_eq!(fs::read_to_string(&locale).unwrap(), "LANG=en_US.UTF-8\n");

    let grub = dir.path().join("grub");
    fs::write(
        &grub,
        "# GRUB defaults\nGRUB_TIMEOUT=5\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet\"\n",
    )
    .unwrap();
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "grub",
                "dialect": "shell_env",
                "key": "GRUB_CMDLINE_LINUX_DEFAULT",
                "value": "quiet splash"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_eq!(
        fs::read_to_string(&grub).unwrap(),
        "# GRUB defaults\nGRUB_TIMEOUT=5\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n"
    );
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "grub",
                "dialect": "shell_env",
                "key": "GRUB_CMDLINE_LINUX_DEFAULT",
                "value": "quiet splash"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    // Already-quoted caller value stays idempotent as well.
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "grub",
                "dialect": "shell_env",
                "key": "GRUB_CMDLINE_LINUX_DEFAULT",
                "value": "\"quiet splash\""
            }),
            dir.path(),
        )
        .unwrap()
    ));
}

#[test]
fn hyprlang_dialect_sets_and_appends_with_spaced_equals() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
# Hyprland layout
gaps_in = 5
gaps_out = 20
# border_size = 1
";
    let path = dir.path().join("hyprland.conf");
    fs::write(&path, fixture).unwrap();

    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "hyprland.conf",
                "dialect": "hyprlang",
                "key": "gaps_in",
                "value": "8"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "hyprland.conf",
                "dialect": "hyprlang",
                "key": "border_size",
                "value": "2",
                "uncomment": true
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "hyprland.conf",
                "dialect": "hyprlang",
                "key": "rounding",
                "value": "10"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\
# Hyprland layout
gaps_in = 8
gaps_out = 20
border_size = 2
rounding = 10
"
    );
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "hyprland.conf",
                "dialect": "hyprlang",
                "key": "rounding",
                "value": "10"
            }),
            dir.path(),
        )
        .unwrap()
    ));
}

#[test]
fn lua_local_dialect_edits_monitors_lua_and_preserves_lua_comments() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
-- Hyprland monitors configuration
local omarchy_monitor_scale = 1.0
-- local omarchy_monitor_name = \"DP-1\"
";
    let path = dir.path().join("monitors.lua");
    fs::write(&path, fixture).unwrap();

    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "monitors.lua",
                "dialect": "lua_local",
                "key": "omarchy_monitor_scale",
                "value": "1.5"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "monitors.lua",
                "dialect": "lua_local",
                "key": "omarchy_monitor_name",
                "value": "eDP-1",
                "uncomment": true
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "monitors.lua",
                "dialect": "lua_local",
                "key": "omarchy_hdr",
                "value": "false"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\
-- Hyprland monitors configuration
local omarchy_monitor_scale = 1.5
local omarchy_monitor_name = \"eDP-1\"
local omarchy_hdr = false
"
    );

    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "monitors.lua",
                "dialect": "lua_local",
                "key": "omarchy_monitor_scale",
                "value": "1.5"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "monitors.lua",
                "dialect": "lua_local",
                "key": "omarchy_monitor_name",
                "value": "eDP-1"
            }),
            dir.path(),
        )
        .unwrap()
    ));

    // Lua managed block uses `--` comments.
    assert!(changed(
        &run(
            "conf.ensure_block",
            json!({
                "path": "monitors.lua",
                "id": "extra",
                "content": "local x = 1\n",
                "comment": "--"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    let with_block = fs::read_to_string(&path).unwrap();
    assert!(with_block.contains(
        "-- BEGIN execute managed block: extra\nlocal x = 1\n-- END execute managed block: extra\n"
    ));
    assert!(!changed(
        &run(
            "conf.ensure_block",
            json!({
                "path": "monitors.lua",
                "id": "extra",
                "content": "local x = 1\n",
                "comment": "--"
            }),
            dir.path(),
        )
        .unwrap()
    ));
}

#[test]
fn limine_conf_timeout_and_quiet_edits() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
# /boot/limine.conf
timeout: 5
interface_branding_color: 6
";
    let path = dir.path().join("limine.conf");
    fs::write(&path, fixture).unwrap();

    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "limine.conf",
                "dialect": "limine",
                "key": "timeout",
                "value": "1"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "limine.conf",
                "dialect": "limine",
                "key": "quiet",
                "value": "yes"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\
# /boot/limine.conf
timeout: 1
interface_branding_color: 6
quiet: yes
"
    );
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "limine.conf",
                "dialect": "limine",
                "key": "timeout",
                "value": "1"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "limine.conf",
                "dialect": "limine",
                "key": "quiet",
                "value": "yes"
            }),
            dir.path(),
        )
        .unwrap()
    ));
}

#[test]
fn pam_fprintd_insert_remove_pair_and_pam_dialect() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "\
#%PAM-1.0
# sudo PAM stack
auth sufficient pam_unix.so
account required pam_unix.so
session required pam_unix.so
";
    let path = dir.path().join("sudo");
    fs::write(&path, fixture).unwrap();

    let fprintd = "auth sufficient pam_fprintd.so";
    let inserted = run(
        "conf.ensure_line_near",
        json!({
            "path": "sudo",
            "line": fprintd,
            "anchor": "auth sufficient pam_unix.so",
            "position": "before"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&inserted));
    let expected_with_fprintd = "\
#%PAM-1.0
# sudo PAM stack
auth sufficient pam_fprintd.so
auth sufficient pam_unix.so
account required pam_unix.so
session required pam_unix.so
";
    assert_eq!(fs::read_to_string(&path).unwrap(), expected_with_fprintd);

    let inserted_again = run(
        "conf.ensure_line_near",
        json!({
            "path": "sudo",
            "line": fprintd,
            "anchor": "auth sufficient pam_unix.so",
            "position": "before"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(!changed(&inserted_again));

    let removed = run(
        "conf.remove_matching",
        json!({
            "path": "sudo",
            "line": fprintd,
            "match": "line"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&removed));
    assert_eq!(fs::read_to_string(&path).unwrap(), fixture);

    let removed_again = run(
        "conf.remove_matching",
        json!({
            "path": "sudo",
            "line": fprintd,
            "match": "line"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(!changed(&removed_again));

    // `dialect: "pam"` updates space-separated directives idempotently.
    let updated = run(
        "conf.set",
        json!({
            "path": "sudo",
            "dialect": "pam",
            "key": "account",
            "value": "sufficient pam_unix.so"
        }),
        dir.path(),
    )
    .unwrap();
    assert!(changed(&updated));
    assert!(fs::read_to_string(&path)
        .unwrap()
        .contains("account sufficient pam_unix.so\n"));
    assert!(!changed(
        &run(
            "conf.set",
            json!({
                "path": "sudo",
                "dialect": "pam",
                "key": "account",
                "value": "sufficient pam_unix.so"
            }),
            dir.path(),
        )
        .unwrap()
    ));
}

#[test]
fn quoting_modes_single_double_auto_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.env");
    fs::write(&path, "").unwrap();

    run(
        "conf.set",
        json!({
            "path": "app.env",
            "dialect": "shell_env",
            "key": "PLAIN",
            "value": "alpha_1"
        }),
        dir.path(),
    )
    .unwrap();
    run(
        "conf.set",
        json!({
            "path": "app.env",
            "dialect": "shell_env",
            "key": "RAW",
            "value": "a b",
            "quote": "none"
        }),
        dir.path(),
    )
    .unwrap();
    run(
        "conf.set",
        json!({
            "path": "app.env",
            "dialect": "shell_env",
            "key": "SINGLE",
            "value": "it's here",
            "quote": "single"
        }),
        dir.path(),
    )
    .unwrap();
    run(
        "conf.set",
        json!({
            "path": "app.env",
            "dialect": "shell_env",
            "key": "DOUBLE",
            "value": "hello world",
            "quote": "double"
        }),
        dir.path(),
    )
    .unwrap();
    run(
        "conf.set",
        json!({
            "path": "app.env",
            "dialect": "shell_env",
            "key": "AUTO_DOLLAR",
            "value": "cost $5",
            "quote": "auto"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\
PLAIN=alpha_1
RAW=a b
SINGLE='it'\\''s here'
DOUBLE=\"hello world\"
AUTO_DOLLAR='cost $5'
"
    );
}

#[cfg(unix)]
#[test]
fn all_conf_operations_preserve_symlinks_and_permissions() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("real.conf");
    let link = dir.path().join("link.conf");
    fs::write(&target, "[font]\nsize = 10\nanchor\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    symlink("real.conf", &link).unwrap();

    let assert_link_intact = || {
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("real.conf"));
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
    };

    assert!(changed(
        &run(
            "conf.set",
            json!({
                "path": "link.conf",
                "dialect": "ini",
                "section": "font",
                "key": "size",
                "value": "12"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_link_intact();

    assert!(changed(
        &run(
            "conf.ensure_line_near",
            json!({
                "path": "link.conf",
                "line": "inserted",
                "anchor": "anchor",
                "position": "after"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_link_intact();

    assert!(changed(
        &run(
            "conf.ensure_block",
            json!({
                "path": "link.conf",
                "id": "managed",
                "content": "k = v\n"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_link_intact();

    assert!(changed(
        &run(
            "conf.remove_block",
            json!({
                "path": "link.conf",
                "id": "managed"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_link_intact();

    assert!(changed(
        &run(
            "conf.remove_matching",
            json!({
                "path": "link.conf",
                "line": "inserted"
            }),
            dir.path(),
        )
        .unwrap()
    ));
    assert_link_intact();
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "[font]\nsize = 12\nanchor\n"
    );
}
