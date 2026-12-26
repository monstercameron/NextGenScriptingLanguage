# Data-flow policy

The opt-in data-flow policy governs which declared sensitivity labels may leave
the host through a remote applet, or persist in a cache, checkpoint or saved
file. It complements the capability policy: capability grants authorize an
applet's declared operations and OS sandbox requests; data-flow grants authorize
labeled information at selected sinks. Neither policy infers labels from
arbitrary content.

Supply a policy with the source-build CLI:

~~~sh
execute report.program --data-flow-policy ./data-flow-policy.json
~~~

The file is strict version-1 JSON. Only the version is required; omitted
sections have no grants. Unknown fields, duplicate keys, invalid labels and
noncanonical origins fail validation. The policy is bounded to 64 KiB. On Unix,
it must be a regular file owned by the effective user with no group/other
permissions and is opened without following symlinks. Windows rejects reparse
points and requires the file owner to be the current user with an explicit,
non-inherited DACL that grants access only to that user, SYSTEM, or local
Administrators.

~~~json
{
  "version": 1,
  "local": {
    "allow": ["public", "internal", "confidential"]
  },
  "remote_sinks": {
    "https://api.example.test": {
      "allow": ["public", "internal"]
    }
  },
  "persistence": {
    "cache": ["internal"],
    "checkpoint": ["confidential"],
    "save": ["internal"]
  },
  "cache_purity": {
    "trusted_applets": ["trusted.formatter"]
  },
  "secrets": {
    "environment": {
      "remote.lookup": ["API_TOKEN"]
    }
  }
}
~~~

## Labels and remote egress

Applet port sensitivity is one of public, internal, confidential, secret or
unknown. An omitted sensitivity is unknown. The runtime retains the distinct
labels that contribute to a flow; unknown does not erase a known Secret label.
These are declarations carried across typed boundaries, not content inspection
or proof that an arbitrary executable behaves as declared. Before finite
workflow effects, the runtime scans the actually invoked applets and task-group
calls, plus transitive program-module bodies, and forms an immutable run-scoped
union of their declared input/output labels and declared secret environment
sources. Referenced inputs add Unknown as well as any declared input label.
This conservative floor prevents a downstream Public declaration from
lowering a Secret producer, but it can include labels from branches or tasks
that do not run. Graphs preserve distinct labels across edges and likewise do
not downgrade a producer label at a Public consumer.

Unlabelled stdin, file reads, listener stdin and caller-supplied initial bytes
are Unknown. Literal parameters are Public unless their input port declares
another label. The runtime does not track a separate label on every finite
binding, inspect payload contents to infer labels, or infer labels for data
transformed outside its typed boundaries.

With an active policy, remote egress requires an exact origin entry whose
allow list contains the effective sensitivity label. Origins use canonical
HTTP(S) scheme, host and optional non-default port only. Do not include a path,
query, fragment, credentials, wildcard or trailing slash. For example, the
policy entry https://api.example.test applies to endpoint paths on that origin,
but not to a different host or port. Unknown data is denied unless the policy
explicitly includes unknown for that origin.

This origin and label check applies to host-managed remote applet requests and
model helper calls (`@execute-model`, covering `jev.*`, `llm.ask` and
`llm.extract`). Model manifests declare `capabilities` (`process.exec`,
`filesystem.read`, `network.connect`) and `effects` (`filesystem.read`,
`network.connect`), and `llm.ask`/`llm.extract` declare conservative `unknown`
sensitivity on `stdin`, `instruction`, `env_file`, `fixture` (plus `schema` on
`llm.extract`) and their output value. Before spawning the helper, the runtime
resolves the effective origin (provider default host or custom `endpoint`) and
checks the run-scoped label union against the data-flow policy.

## Local sink class and model calls

Model destinations fall into three sink classes (`ModelSinkClass`):

- `fixture`: hermetic `--fixture` or `--fixture-dir` replay. Fixture mode has no
  network egress and is always allowed by the data-flow policy (non-public
  non-loopback literal endpoints remain subject to SSRF checks).
- `local`: loopback-only HTTP(S) origins (`127.0.0.0/8`, `::1`, or `localhost`
  case-insensitively, with an optional trailing dot). Non-loopback private or
  metadata addresses (`10.0.0.1`, `169.254.169.254`, `0.0.0.0`) and lookalike
  hostnames (`localhost.evil.test`) are never classified as `local`.
- `remote`: any non-loopback origin, including the provider defaults
  (`https://api.typesafe.ai` and `https://api.openai.com`).

A `local` grant (`{"allow": ["public", "internal", "confidential"]}`) lets a
policy permit sensitive data to reach a loopback model server while denying
remote/external model endpoints. `remote` sinks never inherit `local.allow`;
when a `local` grant is configured without an active `remote_sinks` policy,
remote model egress fails closed with `data_flow_denied`. When no `local` grant
is installed, loopback model endpoints fall back to the `remote_sinks` check.

Default provider credentials (`OPENAI_API_KEY`, `JEV_API_KEY`,
`TYPESAFE_API_KEY`, and their lowercase aliases) are attached only to the
provider's default HTTPS host and are never sent to a custom or loopback
endpoint; a custom endpoint receives a bearer key only when explicitly selected
with `api_key_env` (`EXECUTE_MODEL_KEY_*`). Live loopback requests also require
the explicit loopback opt-in (`EXECUTE_MODEL_ALLOW_LOOPBACK`) or an exact
`network_origins` grant conveyed via `EXECUTE_MODEL_GRANTED_ORIGIN`.

Note: wiring the `"local"` key into `DataFlowPolicy::from_json` in
`src/security.rs` (for `--data-flow-policy` CLI files) and emitting per-call
`origin`, `sink_class`, and `labels` rows from `src/agent/explain.rs` are
separate integration steps; `src/capabilities.rs` exposes `LocalSinkGrant`,
`parse_local_sink_from_policy_json`, `set_local_sink_policy`,
`classify_model_sink`, `is_loopback_origin`, `ModelSinkDecision`, and
`authorize_model_sink` for both.

A data-flow policy does not inspect or mediate network traffic opened directly by
an arbitrary native child process. The in-process HTTP applets (`http.request`,
`http.get`, and `http.download`, under #323) are governed by the same origin
allowlist and data-flow label rules before each connection, including every
redirect hop (`capabilities::authorize_http_origin` and
`capabilities::authorize_http_origin_with_headers`):

- **Origin authorization and SSRF guard:** URLs must be `https://` without
  embedded credentials or fragments; plain `http://` is permitted only to
  loopback hosts when `allow_loopback_http` is explicitly enabled for local
  testing/fixtures. Redirects re-authorize every hop and strip sensitive headers
  on cross-origin redirects. Proxies are always disabled.
- **Secret-header redaction and sensitivity promotion:** Standard
  credential-bearing headers (`Authorization`, `Proxy-Authorization`, `Cookie`,
  `Set-Cookie`, `X-Api-Key`, `Api-Key`, `X-Auth-Token`, `X-Access-Token`,
  `X-Secret`, `X-Session-Token`, `X-CSRF-Token`, `X-XSRF-Token`,
  `Private-Token`, `WWW-Authenticate`, `Proxy-Authenticate`) plus any header
  names supplied in `secret_headers` are matched case-insensitively, replaced
  with `[REDACTED]` in returned `request_headers`/`headers` metadata and `Debug`
  formatting (`capabilities::redact_http_headers`), stripped on cross-origin
  redirects, and promote the request's data-flow sensitivity set to include
  `secret` when checked through `authorize_http_origin_with_headers`.
- **Offline deterministic mode:** `dry_run: true` and `fixture_response` never
  open a socket and work across both lean and `--features remote` builds.
  `http.download` writes to a sibling `.part` file (with `Range` resume when
  enabled), verifies `expected_sha256` before publishing, removes `.part` on
  checksum mismatch, and atomically replaces the destination file.

Note: runtime wiring in `src/applets/mod.rs` (dispatch arms) and
`src/runtime.rs` (passing the active `Registry` into
`authorize_http_origin_with_headers`) is tracked separately; direct calls to
`execute_with_context` still enforce URL validation, plain-HTTP loopback gating,
and connect-time SSRF protection. Without a data-flow policy, legacy
host-managed remote behavior is preserved. A capability policy alone does not
authorize or constrain remote data labels; the CLI warns that remote egress
and persistence are outside data-flow grants when only the capability policy
is configured. See [applet capability policy](../SECURITY.md#applet-contracts-and-optional-capability-policy)
for that separate boundary.

## Persistence

The persistence keys are cache, checkpoint and save. With an active policy,
public data may persist by default. Internal and confidential data require that
label in the grant for that persistence kind. Unknown data is denied by
default. Secret data is always denied as plaintext and cannot be enabled by a
policy entry; this runtime does not encrypt these stores.

When the data-flow policy is absent, existing persistence behavior is retained
except that Secret data is still never written as plaintext. A present policy
also activates the cache-purity checks below.

Model inputs and outputs persisted through `persistence.checkpoint` or
`persistence.cache` follow these same rules via
`capabilities::authorize_checkpoint_persistence` and
`capabilities::authorize_cache_persistence` (delegating to
`security::authorize_persistence_set`): confidential model results are denied
from checkpoints unless `persistence.checkpoint` grants `confidential`, cached
results require `persistence.cache` grants for `internal`/`confidential`,
`unknown` is denied when a policy is active, and `secret` is always denied as
plaintext.

The runtime also treats an applet that declares the `filesystem.write` effect
as a persistence sink and checks the run-scoped labels before launching it.
This covers the declared core file mutators, including `fs.write_atomic`,
`fs.transaction`, `fs.transaction.recover`, `fs.unlink_checked`, `jsonc.set`
and `jsonc.remove`. It cannot guarantee protection from arbitrary native code
that writes files while omitting or lying about its effects, or from
host-managed writes outside these guarded sinks; this is not a universal
data-loss-prevention layer.

## Cache purity

Under an active policy, a cacheable applet must have a version-1 contract and
must either be on the fixed reviewed pure in-process operation list or appear
in cache_purity.trusted_applets. The latter is an explicit operator trust
assertion, not evidence derived from an applet's declarations. A cacheable
flag, a capability list or a contract does not prove that arbitrary native
code is pure or accounts for filesystem, environment, clock and other
dependencies. Without a data-flow policy, the prior cache behavior remains.

## Applet-scoped environment secrets

The secrets.environment map associates canonical applet names with environment
variable names whose effective values should be treated as secrets. It names
values; it does not supply them. The runtime captures only the resolved
environment snapshot passed to that applet after its environment filtering,
removals and overrides. It does not scan the host environment. If any names are
declared for an applet, that applet's outputs are treated as Secret for remote
egress and persistence decisions, including before a cache lookup.

Registered values are redacted by exact byte match in supported diagnostic
surfaces. Redaction is bounded to 256 distinct values, 64 KiB per value and
256 KiB total. Exceeding a bound fails closed rather than emitting an
unredacted diagnostic. This does not recognize transformed, encoded or partial
secret values, and it does not scrub arbitrary program output or persistent
files; Secret sensitivity separately blocks plaintext persistence.

## Limits

Sensitivity declarations describe authored interfaces; they do not prove that
arbitrary native code preserves labels or reveal every secret derived from an
input. A declared Secret environment variable makes that applet's outputs
Secret, while exact-value redaction only covers registered bytes on supported
diagnostic surfaces. Unknown provenance stays unknown, and an active policy
denies unknown remote egress and persistence by default. Review applet manifests, origin
grants, persistence grants and cache-purity assertions as part of deployment.
The policy decision history is bounded and records identifiers, action, origin,
risk and outcome, not request payloads or secret values. `execute run
--record` persists that audit into the run record with the policy in force (each
configured policy named by version and a one-way content digest, never its
contents), so grants and denials stay reviewable after the run;
`execute show-run` prints them. A run with no policy records that no
confinement applied. Each kept decision carries a link in a hash chain headed
by the record's `audit_head`, and the head plus the truncation accounting
carry a keyed seal (`audit_mac`, an HMAC under the per-user key).
`show-run` is warn-open: it always presents the audit and labels anything
short of a fully verified chain and seal as unsealed or untrusted (with an
`audit_error` in JSON output), so a tampered record stays reviewable instead
of hiding its own evidence. The chain evidences edits made without
recomputing it; the seal raises the bar to key holders. Neither stops a
same-user editor who can read the per-user key: rewriting the audit, the head
and the seal together still verifies. Whole-record tamper evidence is separate
record-integrity work.

