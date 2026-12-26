# Ubuntu 24.04 LTS Target Corpus

This document summarizes the pinned Ubuntu 24.04 LTS (`noble`) target corpus in
[ubuntu-inventory.json](ubuntu-inventory.json) for issue #415. It pairs with
[tools/ubuntu_inventory.py](../tools/ubuntu_inventory.py), which both walks
local script trees for deterministic SHA-256 and lexical-signal inventories and
validates/reports the curated target catalog.

> [!IMPORTANT]
> **Provenance status: `spec-pinned-unexecuted`.** Every entry in
> [ubuntu-inventory.json](ubuntu-inventory.json) is a curated specification of a
> real Ubuntu 24.04 LTS shell script path, source package, shell dialect,
> required Execute applets, and porting readiness. No Ubuntu 24.04 root
> filesystem was hashed or executed in this environment, so `sha256` and
> `package_version` are intentionally `null`, `live_container_verified` is
> `false`, and `0` of `20` compared `case.json` ports have been completed.

## Corpus Snapshot

| Metric | Count |
| --- | ---: |
| Total Ubuntu 24.04 LTS (`noble`) targets | 65 |
| Families | 13 |
| Source packages | 32 |
| Stratified first sample (`first_sample: true`) | 20 |
| Live Ubuntu container verified | 0 |
| Compared `case.json` ports completed | 0 |
| Readiness: `ready` | 23 |
| Readiness: `partial` | 27 |
| Readiness: `blocked` | 15 |
| Shell dialect: `dash` | 60 |
| Shell dialect: `bash` | 5 |
| Surface: `server` | 20 |
| Surface: `desktop` | 12 |
| Surface: `shared` | 33 |

Note on `netplan.io` and non-shell Ubuntu tools: Ubuntu ships several important
admin tools in Python, Perl, or compiled binaries rather than POSIX `sh`/`bash`
(for example `netplan` in `netplan.io`, `unattended-upgrade` in
`unattended-upgrades`, `add-apt-repository`, `apt-check`, `dpkg-reconfigure`,
`pam-auth-update`, and `gnome-extensions`). Those are intentionally excluded
from the shell-script denominator here rather than mislabeled as `dash`/`bash`
scripts.

## Family Stratification

Every family is represented by at least one target in the 20-script stratified
first sample.

| Family | Total | Ready | Partial | Blocked | First Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| `apt-dpkg-hooks` | 6 | 1 | 3 | 2 | 1 |
| `cloud-init` | 5 | 1 | 3 | 1 | 2 |
| `cron` | 6 | 2 | 4 | 0 | 2 |
| `firewall-network` | 4 | 0 | 0 | 4 | 1 |
| `gnome-desktop` | 6 | 2 | 4 | 0 | 1 |
| `kernel-boot` | 5 | 0 | 1 | 4 | 1 |
| `network-dispatchers` | 5 | 1 | 4 | 0 | 2 |
| `shell-profile-bootstrap` | 5 | 3 | 0 | 2 | 1 |
| `snap` | 4 | 1 | 1 | 2 | 2 |
| `system-maintenance` | 4 | 3 | 1 | 0 | 1 |
| `systemd-admin` | 5 | 4 | 1 | 0 | 1 |
| `update-motd` | 6 | 4 | 2 | 0 | 3 |
| `xdg-desktop` | 4 | 1 | 3 | 0 | 2 |

## Stratified First Sample (20 Targets)

| ID | Path | Family | Package | Dialect | Readiness |
| --- | --- | --- | --- | --- | --- |
| `apt-systemd-daily` | `/usr/lib/apt/apt.systemd.daily` | `apt-dpkg-hooks` | `apt` | `dash` | `partial` |
| `cloud-init-ds-identify` | `/usr/lib/cloud-init/ds-identify` | `cloud-init` | `cloud-init` | `dash` | `partial` |
| `cloud-init-per` | `/usr/bin/cloud-init-per` | `cloud-init` | `cloud-init` | `dash` | `ready` |
| `cron-daily-apt-compat` | `/etc/cron.daily/apt-compat` | `cron` | `apt` | `dash` | `partial` |
| `cron-daily-dpkg` | `/etc/cron.daily/dpkg` | `cron` | `dpkg` | `dash` | `ready` |
| `fw-ufw-init` | `/lib/ufw/ufw-init` | `firewall-network` | `ufw` | `dash` | `blocked` |
| `gnome-xsession-gnomerc` | `/etc/X11/Xsession.d/55gnome-session_gnomerc` | `gnome-desktop` | `gnome-session-common` | `dash` | `partial` |
| `kernel-postinst-apt-autoremoval` | `/etc/kernel/postinst.d/apt-auto-removal` | `kernel-boot` | `apt` | `dash` | `partial` |
| `maint-update-ca-certs` | `/usr/sbin/update-ca-certificates` | `system-maintenance` | `ca-certificates` | `dash` | `partial` |
| `motd-00-header` | `/etc/update-motd.d/00-header` | `update-motd` | `base-files` | `dash` | `ready` |
| `motd-50-motd-news` | `/etc/update-motd.d/50-motd-news` | `update-motd` | `base-files` | `dash` | `partial` |
| `motd-98-reboot-required` | `/etc/update-motd.d/98-reboot-required` | `update-motd` | `update-notifier-common` | `dash` | `ready` |
| `net-ifup-openssh-server` | `/etc/network/if-up.d/openssh-server` | `network-dispatchers` | `openssh-server` | `dash` | `ready` |
| `net-nm-dispatcher-ifupdown` | `/etc/NetworkManager/dispatcher.d/01-ifupdown` | `network-dispatchers` | `network-manager` | `dash` | `partial` |
| `profile-cloud-locale-test` | `/etc/profile.d/Z99-cloud-locale-test.sh` | `shell-profile-bootstrap` | `cloud-init` | `dash` | `ready` |
| `snap-apps-bin-path` | `/etc/profile.d/apps-bin-path.sh` | `snap` | `snapd` | `dash` | `ready` |
| `snap-mgmt` | `/usr/lib/snapd/snap-mgmt` | `snap` | `snapd` | `bash` | `partial` |
| `systemd-service-wrapper` | `/usr/sbin/service` | `systemd-admin` | `init-system-helpers` | `dash` | `ready` |
| `xdg-screensaver` | `/usr/bin/xdg-screensaver` | `xdg-desktop` | `xdg-utils` | `dash` | `partial` |
| `xdg-settings` | `/usr/bin/xdg-settings` | `xdg-desktop` | `xdg-utils` | `dash` | `partial` |

First-sample readiness distribution: 8 `ready`, 11 `partial`, 1 `blocked`.

## Applet Coverage

Every `required_applets` entry in [ubuntu-inventory.json](ubuntu-inventory.json)
resolves to a checked-in manifest under `manifests/`. Across the 65 targets,
65 distinct manifests are referenced. The Ubuntu-focused applet groups below
reflect what exists in `manifests/` today and what those manifests actually do:

| Applet Group | Manifests Present | Corpus Targets Referencing Group | Notes and Limitations |
| --- | --- | ---: | --- |
| `apt.*` | `apt.autoremove`, `apt.ensure`, `apt.policy` | 4 (`apt.autoremove`: 2, `apt.ensure`: 1, `apt.policy`: 2) | Planner/parser applets: parse `dpkg` status fixtures, `apt-get -s`, and `apt-cache policy` output and emit argv vectors. They do not execute privileged `apt` mutations directly. |
| `dpkg.list` | `dpkg.list` | 4 | Reads `var/lib/dpkg/status` or parses `dpkg-query -W -f` output, flagging packages needing `dpkg --configure -a`. Does not replace `dpkg-maintscript-helper` conffile state transitions. |
| `snap.*` | `snap.ensure`, `snap.list`, `snap.refresh_plan` | 2 (`snap.list`: 2, `snap.refresh_plan`: 1; `snap.ensure` unused by pinned shell targets) | Planner/parser applets over `snap list --color=never` and `snap refresh --list`. Do not execute privileged snap install/remove or loop-device unmounts. |
| `systemd.*` & `system.*` | `systemd.daemon_reload`, `systemd.ensure`, `systemd.list_failed`, `systemd.list_timers`, `systemd.reload`, `systemd.reset_failed`, `systemd.try_restart`, `systemd.unit_state`, `systemd.user.*`, `system.install_dropin`, `system.restart_required` | 20 (`systemd.unit_state`: 16, `systemd.reload`: 5, `systemd.ensure`: 4, `system.restart_required`: 3, `systemd.daemon_reload`: 2, `systemd.list_failed`: 2, `systemd.try_restart`: 2) | Strongest Ubuntu server-management coverage. `system.restart_required` already has a helper rewrite in [examples/omarchy-rewrites/helpers/restart-required/](../examples/omarchy-rewrites/helpers/restart-required/helper.program). |
| `gsettings.*` | `gsettings.get`, `gsettings.list`, `gsettings.reset`, `gsettings.set` | 2 (`gsettings.get`: 2, `gsettings.reset`: 1, `gsettings.set`: 1) | Schema/key validation and typed GVariant decoding exist; live desktop verification on Ubuntu GNOME is still pending. |
| `dconf.*` | `dconf.dump`, `dconf.load` | 2 (`dconf.dump`: 2, `dconf.load`: 1) | Directory-prefix validation and canonical INI stanza handling exist; live Ubuntu session verification is pending. |
| `gnome.extensions` | `gnome.extensions` | 0 (available in `manifests/core.gnome_extensions.json`) | Present for GNOME Shell extension list/enable/disable with UUID validation. Ubuntu's shell corpus targets in `/etc/` do not invoke `gnome-extensions` directly (extension defaults are shipped via gsettings overrides and the JS/C CLI). |
| `http.*` | `http.download`, `http.get`, `http.request` | 1 (`http.get`: 1, `motd-50-motd-news`) | Bounded HTTP(S) client with SSRF pinning and origin authorization exists. System CA trust integration matching Ubuntu's `ca-certificates` bundle still needs verification in Ubuntu CI. |
| `inhibit.*` | `inhibit.acquire`, `inhibit.list`, `inhibit.release` | 1 (`xdg-screensaver` references all 3) | Process-owned logind inhibitor handles via `systemd-inhibit`; X11 screensaver fallbacks remain outside scope. |
| `cloud-init` integration | See [Running Execute from cloud-init](cloud-init.md) | 7 (5 in `cloud-init` family + 2 `profile-cloud*` login scripts) | Release tarball install, OCI Containerfiles (`Containerfile.musl`, `Containerfile.ubuntu`), and `execute compile --to sh` (`dash -n`) exist; see [cloud-config.yaml](../examples/cloud-init/cloud-config.yaml). Signed apt repo (#417) and live LXD/multipass cloud-image boot CI are still external. |

For the complete per-applet counts across all 65 referenced manifests, run:

```sh
python3 tools/ubuntu_inventory.py --markdown docs/ubuntu-inventory.json
```

## Open Gaps

1. **No live Ubuntu 24.04 file hashes or package versions:** Populating `sha256`,
   `package_version`, and `execution_status: "verified"` requires running
   `tools/ubuntu_inventory.py --root` against an extracted Ubuntu 24.04 LTS
   container or VM rootfs and capturing `dpkg-query` output.
2. **No compared Ubuntu `case.json` ports yet:** The stratified first sample of
   20 targets is defined and classified, but `0` compared ports have been
   written or executed in Ubuntu CI.
3. **No Ubuntu package-manager example programs yet:** Aside from
   `examples/cloud-init/user-data.program` and the `system.restart_required`
   helper rewrite, `examples/` does not yet contain `.program` files exercising
   `apt.*`, `dpkg.list`, `snap.*`, `gsettings.*`, `dconf.*`,
   `gnome.extensions`, or `inhibit.*`.
4. **Planner/parser vs mutation boundary:** `apt.ensure`, `apt.autoremove`,
   `snap.ensure`, `snap.list`, and `snap.refresh_plan` safely parse and emit
   argv vectors without executing privileged package mutations. Scripts such as
   `apt.systemd.daily`, `apt-compat`, and `snap-mgmt` therefore remain
   `partial` until paired with an explicit execution/approval runner.
5. **Unimplemented subsystem capabilities (37 distinct gaps):** Key clusters
   blocking full porting are firewall/netfilter (`ufw.rule-apply`,
   `netfilter.iptables-nft-apply`), boot/kernel hooks
   (`grub.mkconfig-generation`, `initramfs.image-build`), partition resizing
   (`block.gpt-mbr-resize`), desktop session handshakes
   (`x11.session-exec-handshake`, `desktop.portal-uri-open`,
   `desktop.screensaver-x11-fallback`), bash interactive runtimes
   (`bash.programmable-completion-runtime`, `bash.interactive-rc-runtime`), and
   network dispatcher event contracts (`networkmanager.dispatcher-event-model`,
   `networkd.dispatcher-env-contract`).
6. **External provisioning items:** A hosted signed apt repository (#417) and
   booting an Ubuntu cloud image in CI are still outside this repository.

## Tooling Usage

Validate the curated inventory against its schema and `manifests/*.json`:

```sh
python3 tools/ubuntu_inventory.py --check docs/ubuntu-inventory.json
```

Generate the Markdown summary report deterministically:

```sh
python3 tools/ubuntu_inventory.py --markdown docs/ubuntu-inventory.json
```

Scan a real extracted Ubuntu 24.04 script tree for deterministic SHA-256 hashes,
byte sizes, shebangs, and lexical signals:

```sh
python3 tools/ubuntu_inventory.py --root /path/to/ubuntu-24.04-scripts --json ubuntu-scan.json
```
