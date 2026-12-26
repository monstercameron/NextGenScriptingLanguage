# Running Execute from cloud-init

This page shows how an Ubuntu server can install Execute and run one `.program`
file during unattended provisioning with cloud-init, build or run the OCI
container images, and compile a portable POSIX `sh`/`dash` bootstrap script.

## What exists today

- **Release tarball install (works today):** download the static musl tarball,
  check it against `SHA256SUMS` (and `SHA256SUMS.sigstore.json` on releases
  that publish it) before extraction. See
  [Releases and installation](releases.md).
- **Signed apt repository (tracked in issue #417):** a public apt repository for
  cloud-init `apt:` / `packages:` is not published yet. See
  [Apt repository template (pending #417)](#apt-repository-template-pending-417)
  below for the expected configuration once hosted.
- **OCI container images:** defined under `packaging/oci/` and built,
  smoke-verified (including `dash -n`), and published to GHCR on tagged releases
  by `.github/workflows/release.yml`:
  - `packaging/oci/Containerfile.musl`: minimal `FROM scratch` image containing
    the static `execute`, `execute-model`, and `execute-applet` binaries (plus
    `.sha256` sidecars) under `/usr/bin/`, manifests under
    `/usr/share/execute/manifests/`, and running as non-root UID `65532:65532`.
  - `packaging/oci/Containerfile.ubuntu`: `ubuntu:24.04` image with `dash` and
    common server utilities (`coreutils`, `curl`, `gawk`, `git`, `grep`, `gzip`,
    `jq`, `procps`, `sed`, `tar`, `ca-certificates`), running as non-root UID
    `65532:65532`.
- **Example program and template:** `examples/cloud-init/user-data.program` and
  `examples/cloud-init/cloud-config.yaml`.
- **Records and checkpoints:** `execute run` supports `--record` together with
  `--checkpoint` for finite programs (`record_cli::run_recorded_checkpointed` in
  `src/main.rs`). The record directory must be new or empty. See
  [Record a run](guide.md#record-a-run-show-what-failed-and-replay-it).

## User-data

The user-data below writes `examples/cloud-init/user-data.program` to
`/srv/execute/user-data.program`, installs the release tarball with checksum
verification, runs it with `--record` and `--checkpoint`, and optionally
compiles a POSIX `sh`/`dash` bootstrap script. Replace `0.9.0-rc.5` with the
published release tag you want (`v0.9.0-rc.4` is the latest published tag prior
to `0.9.0-rc.5`). The `SHA256SUMS` file must come from the same release as the
tarball. The complete template is also checked in as
`examples/cloud-init/cloud-config.yaml`.

```yaml
#cloud-config
write_files:
  - path: /srv/execute/user-data.program
    permissions: "0644"
    content: |
      # Purpose: Record a first-boot snapshot of an Ubuntu server during unattended provisioning.
      # Input: none; reads the kernel name and the root filesystem usage of this host.
      # Output: One kernel line and one disk usage table on standard output, kept in the run record.
      run "uname" with arguments ["-a"]
      then "df" with arguments ["-h", "/"]
runcmd:
  - [ sh, -c, "set -eu; VERSION=0.9.0-rc.5; BASE=https://github.com/monstercameron/NextGenScriptingLanguage/releases/download/v$VERSION; cd /tmp; curl -fsSLO $BASE/execute-$VERSION-linux-x64.tar.gz; curl -fsSLO $BASE/SHA256SUMS; sha256sum --check SHA256SUMS --ignore-missing; tar -xzf execute-$VERSION-linux-x64.tar.gz -C /opt" ]
  - [ sh, -c, "set -eu; VERSION=0.9.0-rc.5; mkdir -p /var/lib/execute; /opt/execute-$VERSION/bin/execute run /srv/execute/user-data.program --record /var/lib/execute/record --checkpoint /var/lib/execute/checkpoint" ]
  - [ sh, -c, "set -eu; VERSION=0.9.0-rc.5; /opt/execute-$VERSION/bin/execute compile --to sh /srv/execute/user-data.program > /srv/execute/user-data.sh; dash -n /srv/execute/user-data.sh" ]
```

The record directory must be new or empty. `execute run` refuses an existing
non-empty record directory, so a second cloud-init run on the same instance needs
a new directory name.

## POSIX `sh` / `dash` compiled bootstrap path

On Ubuntu servers, `/bin/sh` is `dash`, which does not implement
`set -o pipefail`. `execute compile --to sh` emits POSIX `sh` without
`pipefail`, recording pipeline stage exit statuses in a private temporary
directory instead. You can verify and run the compiled script without keeping
Execute installed on the target host:

```sh
execute compile --to sh /srv/execute/user-data.program > /srv/execute/user-data.sh
dash -n /srv/execute/user-data.sh
dash /srv/execute/user-data.sh
```

Not every Execute construct compiles to `sh` (for example triggers, declared
inputs, or bindings); `execute compile --to sh` refuses unsupported statements
with an explicit line number and message.

## Apt repository template (pending #417)

A hosted signed apt repository is tracked separately in issue #417. Once it is
published, cloud-init can replace the tarball download step with:

```yaml
#cloud-config
apt:
  sources:
    execute.list:
      source: "deb [signed-by=/etc/apt/keyrings/execute.gpg] https://REPO_HOST/apt stable main"
      key: |
        -----BEGIN PGP PUBLIC KEY BLOCK-----
        ...replace with the published repository signing key once #417 ships...
        -----END PGP PUBLIC KEY BLOCK-----
packages:
  - execute
```

Do not copy the placeholder URL or key block until issue #417 publishes the
repository and signing key.

## Building and running the OCI images locally

Extract a Linux musl release tarball into a staging directory, then build either
Containerfile:

```sh
VERSION=0.9.0-rc.5
mkdir -p stage
tar -xzf "dist/execute-${VERSION}-linux-x64.tar.gz" -C stage --strip-components=1

docker build -f packaging/oci/Containerfile.musl --build-arg "VERSION=${VERSION}" \
  -t "execute:${VERSION}" stage
docker build -f packaging/oci/Containerfile.ubuntu --build-arg "VERSION=${VERSION}" \
  -t "execute-ubuntu:${VERSION}" stage

docker run --rm "execute:${VERSION}" --version
docker run --rm -v "$PWD/examples/cloud-init:/work:ro" "execute:${VERSION}" \
  check /work/user-data.program
```

On tagged releases, `.github/workflows/release.yml` builds both `amd64` and
`arm64` variants, smoke-verifies them (including `execute compile --to sh`
checked under `dash -n` in the Ubuntu image), pushes multi-arch manifests to
`ghcr.io/monstercameron/nextgenscriptinglanguage/execute` and
`ghcr.io/monstercameron/nextgenscriptinglanguage/execute-ubuntu`, and signs the
pushed digests with Cosign.

## Checks

- **Checksum:** `sha256sum --check SHA256SUMS --ignore-missing` must report `OK`
  for the tarball before extraction. A checksum shows integrity, not origin. For
  releases that publish `SHA256SUMS.sigstore.json`, verify the signature first
  as described in [Releases and installation](releases.md).
- **Record:** the run writes `run.json`, `program.program`, `trace.jsonl`, and
  `blobs/` under `/var/lib/execute/record`. Read it with `execute show-run` (see
  the guide link above).
- **POSIX `sh` / `dash` syntax:** `dash -n /srv/execute/user-data.sh` (or
  `sh -n`) validates the compiled bootstrap script without executing it.

## Still external to this repository

- Hosted signed apt repository for `packages:` (issue #417).
- Booting a full Ubuntu cloud image (LXD/multipass) in CI to execute
  `examples/cloud-init/cloud-config.yaml` end to end.
