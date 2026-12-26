# Model operations

Model calls are explicit native applet calls. The bundled `execute-model`
helper reads the program's current pipeline bytes on stdin and writes one
normalized JSON result to stdout. Source builds must build both binaries with
`cargo build --release`; the helper must sit beside `execute`. The ordinary
`execute` runtime supervises it, including process-group cancellation and the
outer command timeout and output-byte limit. Model calls are never retried
automatically and are marked `"cacheable": false` (not stored in the pure-result
response cache); use deterministic fixtures for replay and `--model-budget` for
per-run cost and wall-time caps. They do not change program control flow: parse
the result and use `.program` conditions to choose the next steps. Input bytes
that are valid JSON strings, objects, or arrays are sent with that type; other
input, including JSON numbers, booleans, and null, is sent as UTF-8 text.

Every successful result has `protocol: "execute.model/1"`, `provider` (`jev`,
`openai`, or `local`), `model`, `kind`, `transport`, and a `usage` object with
nonnegative integer `input_tokens`, `output_tokens`, and `total_tokens`.
`transport` is `https` for a remote provider request, `http_loopback` for an
explicit loopback HTTP endpoint, and `fixture` for offline fixture mode.
Ordinary remote provider endpoints require HTTPS. The operation-specific fields
are:

| Applet | `kind` | Result fields |
| --- | --- | --- |
| `jev.classify` | `classify` | `label` (text), `confidence_percent` (integer 0–100), `accepted` (boolean); with `act_on`: `act` (boolean), `reason` (text) |
| `jev.judge` | `judge` | `decision` (boolean), `confidence_percent` (integer 0–100), `accepted` (boolean); with `act_on`: `act` (boolean), `reason` (text) |
| `jev.score` | `score` | `score` (number), `confidence_percent` (integer 0–100), `accepted` (boolean); with `act_on`: `act` (boolean), `reason` (text) |
| `jev.ask` | `ask` | `answers` (object mapping each named question to its normalized answer fields) |
| `llm.ask` | `generate` | `text` (text) |
| `llm.extract` | `extract` | `value` (JSON) |

`confidence_percent` floors the provider confidence multiplied by 100;
`accepted` compares that integer with `minimum`. It does not indicate a positive
label or yes decision. An omitted `minimum` uses the helper's default threshold of 0. A well-formed
result below the threshold succeeds with `accepted: false`; invalid provider
responses fail the command instead of looking like a low-confidence result.

The applets are declared in the manifest catalog as `jev.classify`, `jev.judge`,
`jev.score`, `jev.ask`, `llm.ask`, and `llm.extract`. `jev.*` uses TypeSafe by
default (or a local backend for `jev.classify`, `jev.judge`, and `jev.score`
when `endpoint`/`api` selects one; see below); `llm.*` uses OpenAI. The
provider and operation are fixed by the selected applet unless a local backend
is explicitly selected for bounded Jev decisions. No shell interpolation or
hidden HTTP call is performed by the `execute` runtime.

## Classification

Pass a question and a closed list of at least two labels. An optional `minimum`
is a confidence threshold from 0 to 100. The response includes the selected `label`,
`confidence_percent`, and `accepted`; branch on `accepted` before acting on the
label:

```text
accept message as text
run "printf" with arguments ["%s", message]
then jev.classify with question "Which team should handle this message?" and labels ["billing", "account", "other"] and minimum 75 as raw
then parse json as result
take boolean at "/accepted" from result as accepted
take text at "/label" from result as label
if accepted is true
  if label is "billing"
    then "printf" with arguments ["Route to billing\n"]
  otherwise
    then "printf" with arguments ["Route to the general queue\n"]
otherwise
  then "printf" with arguments ["Send for human review\n"]
```

The label list is the allowed output set. The helper rejects a response whose
label is outside it; labels beginning with `--` are rejected because labels and
score levels are passed as explicit argv items. Supply descriptions in the
question text; each label is also used as its choice criterion. `jev.judge`
takes `question` and returns a boolean `decision`; confidence is the higher of
the yes and no probabilities. `jev.score` takes `question` and an ordered
`levels` list with at least two levels, then returns a numeric expected score,
which may be fractional.
Both include confidence and the threshold-derived `accepted` field. The default
`minimum` is 0, so set a threshold when low-confidence results should go to
review. The Jev default model is `jev-latest`; OpenAI calls require the caller to
name a model. The normalized `model` field contains the model returned by the
provider.

### Single-condition gate (`act_on`)

Pass `act_on` to `jev.classify`, `jev.judge`, or `jev.score` to collapse the
confidence check and the decision check into one boolean field, avoiding nested
`if accepted` / `if label` branches and repeated fallback records:

| Applet | `act_on` value | Meaning |
| --- | --- | --- |
| `jev.classify` | `["label1", ...]` | Nonempty list of unique labels from `labels` (or keys of `criteria`). Matches when the chosen label is in the list. |
| `jev.judge` | `["true"]` or `["false"]` | Quoted decision string (`"true"` or `"false"`, not a bare boolean). Matches that decision. |
| `jev.score` | `["<level>"]` or `["at_least", "<level>"]` | Level name from `levels`. The numeric score is rounded to its nearest level index; matches that level exactly or that level and every higher level. |

When `act_on` is supplied, the result adds two fields:

- `act` (boolean): `true` only when `accepted` is `true` **and** the decision
  matches `act_on`.
- `reason` (text): `"low_confidence"` when `accepted` is `false` (regardless of
  the decision), `"other_label"` when `accepted` is `true` and the decision is
  outside `act_on`, or `"accepted"` when both hold.

When `act_on` is omitted, neither `act` nor `reason` is added. Invalid `act_on`
values (an empty list, duplicate labels, names outside the call's closed set, or
an invalid judge value) fail locally before any provider request or fixture
lookup. `act_on` is evaluated locally from the normalized answer and is not part
of the fixture `expected_request`, so existing fixtures replay unchanged.

```text
accept message as text
use value {"status":"needs-human-review","result":null} as fallback
try
  run "printf" with arguments ["%s", message]
  then jev.classify with question "Which team should handle this message?" and labels ["billing", "account", "other"] and act_on ["billing"] and minimum 75 as raw
  then parse json as result
  take boolean at "/act" from result as act
  if act is true
    then "printf" with arguments ["Route to billing\n"]
  otherwise
    run record.make with fields fallback
catch failure
  run record.make with fields fallback
```

Use the two-step `accepted` + `label`/`decision`/`score` check when a program
branches on multiple distinct outcomes. `jev.ask` does not accept `act_on`;
batched questions still check each answer's `accepted` and decision fields
separately.

## Text generation and extraction

`execute model --help` exposes the same helper interface for standalone Unix
pipelines; named manifests provide the `.program` parameter contracts.

`llm.ask` requires an explicit OpenAI `model` and `instruction`. Its output
contains generated `text`. `llm.extract` also requires a JSON Schema string and
returns the extracted `value` as JSON. Keep schemas in a text file and read it
into a binding when that is easier to maintain:

```text
accept source as text
read "extraction-schema.json" as schema
run "printf" with arguments ["%s", source]
then llm.extract with model "<model-id>" and instruction "Extract the invoice fields." and schema schema as raw
then parse json as result
take text at "/value/vendor" from result as vendor
take integer at "/value/amount_cents" from result as amount
```

OpenAI structured extraction uses strict JSON Schema output. The helper accepts
these schema keywords: `$schema`, `$id`, `$comment`, `title`, `description`,
`examples`, `default`, `deprecated`, `readOnly`, `writeOnly`, `type`, `enum`,
`const`, `required`, `properties`, `additionalProperties`, `items`, `minLength`,
`maxLength`, `minItems`, `maxItems`, `minimum`, `maximum`, `exclusiveMinimum`,
`exclusiveMaximum`, `multipleOf`, `minProperties`, `maxProperties`,
`uniqueItems`, and `anyOf`. The root schema must be an object. Nested `type` declarations may use a
nonempty list of distinct supported types, such as `["integer", "null"]`, to
represent optional values while keeping every property required. Object schemas must set `additionalProperties` to
`false` and list every declared property in `required`. Other JSON Schema
keywords are rejected before the request. The helper checks the returned value
against the schema. Integer JSON values within the signed/unsigned 64-bit range
retain their precision. Fractional and exponent values use the runtime's finite
floating-point JSON representation and can round during parsing; this is not
arbitrary-precision decimal storage. Bounds, enum/const equality, uniqueness and
`multipleOf` use the normalized represented number. Use integer units or text
when a value must preserve every source decimal digit. Refusals, incomplete output, provider errors, invalid JSON,
and schema failures are errors; they do not become a low-confidence result or
trigger a program branch. See the [OpenAI Structured Outputs guide](https://developers.openai.com/api/docs/guides/structured-outputs?api-mode=responses).

## Endpoints, local models, and generation controls

`llm.ask` and `llm.extract` accept these optional parameters. Each one is sent
only when written, so a program that omits them produces the same request as
before:

| Parameter | Values | Wire effect |
| --- | --- | --- |
| `endpoint` | URL | Responses: the full URL, default `https://api.openai.com/v1/responses`. Chat Completions: a base URL; the helper posts to `{base}/chat/completions`, default base `https://api.openai.com/v1`. A trailing slash on the base is removed. |
| `api_key_env` | `EXECUTE_MODEL_KEY_` followed by a name, such as `EXECUTE_MODEL_KEY_LOCAL` | The only key a custom endpoint can receive. The prefix is required and case-sensitive. See the credential rule below. |
| `api` | `responses` (default), `chat_completions` | Selects the OpenAI wire protocol. |
| `effort` | `none`, `low`, `medium`, `high`, `xhigh`, `max` | Responses: `reasoning.effort`. Chat Completions: `reasoning_effort`. `minimal` and other values are rejected locally. |
| `temperature` | number from 0 to 2 | Top-level `temperature` in both protocols. Write a JSON number, not text. |

Chat Completions sends `messages` with the instruction as `system` and the
state as `user`, `stream: false`, and `max_tokens` (512 unless `max_tokens` is
given). Extraction sends `response_format` with a strict `json_schema`. The
result reads `choices[0].message.content`, `usage.prompt_tokens`, and
`usage.completion_tokens`. A `finish_reason` of `length` is `incomplete`;
`content_filter` or a non-null `message.refusal` is `refusal`. A missing or
inconsistent `usage`, multiple choices, tool calls, or an unsupported role fail
as `provider_output`. Local servers must therefore return usage.

Compatible local servers such as llama.cpp, Ollama and vLLM expose Chat
Completions. Example:

```text
llm.ask with model "local-model" and instruction "Summarize." and endpoint "http://127.0.0.1:11434/v1" and api "chat_completions" and effort "low" and temperature 0.2 and fixture "fixture.json" as raw
```

Endpoint rules: HTTPS is required for remote hosts. Plain HTTP is accepted only
for loopback hosts (`127.0.0.1`, `::1`, `localhost`). Userinfo, query strings,
and fragments are rejected. Redirects are never followed. Proxy environment
variables are ignored; the explicit endpoint is the only destination. Live
loopback endpoints additionally require `EXECUTE_MODEL_ALLOW_LOOPBACK` in the
helper's environment (presence enables it); without it the request fails as
configuration before any credential read or connection. Filtered child
environments (`--clear-env`, `--env-allow`, or a capability-policy environment
grant) must list the variable explicitly. In default trusted mode without a
policy or host filter, a program can set the variable itself via
`use environment` or `and environment`; only policy mode (or a host filter)
prevents that self-grant. Fixture runs never open a socket and
do not need it. Under a capability policy a custom `--endpoint` is authorized
like a remote origin before the child spawns: the applet needs `network: true`
with the `network.connect` capability, the origin must be listed in
`network_origins` (an empty list allows public origins for metadata-policy
checks but never preserves a non-public destination), and the data-flow policy
must authorize the sink. Only a listed origin preserves a private destination:
the runtime conveys it to the helper as `EXECUTE_MODEL_GRANTED_ORIGIN`, which
the helper honors only when it equals the endpoint's own canonical origin. A
listed loopback origin therefore works without `EXECUTE_MODEL_ALLOW_LOOPBACK`.

Credential rule, which is the security boundary for provider keys:

- Default provider keys (`OPENAI_API_KEY`, `openai`, `JEV_API_KEY`,
  `TYPESAFE_API_KEY`, `jev`) are attached only to the provider's own host on
  the default port: `api.openai.com` for OpenAI and `api.typesafe.ai` for Jev.
  That is true whether the key comes from the process environment or an
  `env_file`. A lookalike host such as `api.openai.com.example.test` does not
  qualify.
- `api_key_env NAME` names one explicit variable. `NAME` must start with the
  dedicated prefix `EXECUTE_MODEL_KEY_` followed by at least one character, for
  example `EXECUTE_MODEL_KEY_LOCAL` or `EXECUTE_MODEL_KEY_OPENROUTER`. The check
  is case-sensitive and happens at parse time, so `GITHUB_TOKEN`,
  `AWS_SECRET_ACCESS_KEY`, `execute_model_key_local`, and `OPENAI_API_KEY` are all
  rejected before any file read or connection. The helper reads the variable
  from the process environment, or from the explicit `env_file` if the process has
  no value. The `env_file` lookup follows the same prefix rule, so a file can
  supply only prefixed names through this parameter. The named key may be sent to
  any endpoint, so put only the key intended for that endpoint under the prefix.
- A custom endpoint without `api_key_env` gets no `Authorization` header. This
  covers loopback servers and remote hosts. A remote custom host therefore
  proceeds without a key, which is correct for open hosts. It never receives the
  default keys.
- On the default host with no default key, the request fails as
  `credentials_missing` before any connection. An `api_key_env` that names an
  unset variable also fails as `credentials_missing` before connecting.

Process environment values take precedence over an `env_file` for the same name.
Use `env_file` for the default keys on the default host, and `api_key_env` with an
`EXECUTE_MODEL_KEY_` name for any other key.

`api`, `effort` and `temperature` are OpenAI-only for generation and
extraction; `effort` and `temperature` are rejected for Jev and local Jev
decisions, and the helper rejects a duplicate of any of these options. `jev.classify`,
`jev.judge`, and `jev.score` accept `endpoint`, `api_key_env`, and `api`
(`chat_completions` or `ollama`) for local backends (see below). Fixtures record
`api`, `effort`, and `temperature` in the semantic request only when those
options are used. `endpoint` is transport, so it is never part of the fixture
request, which lets one fixture serve any loopback port. A fixture that
describes `chat_completions` must include `"api": "chat_completions"`. Integer
temperature values are stored as decimals, so write `1.0` in a fixture rather
than `1`.

### Local Ollama and llama.cpp backend for bounded Jev decisions

`jev.classify`, `jev.judge`, and `jev.score` can run against a local inference
server instead of TypeSafe using the same normalized output contract and local
`act_on` gate. (`jev.ask` is hosted TypeSafe only.)

Routing switches `provider` from `jev` to `local` when any of the following
applies:

- `--provider local` is passed directly to `execute-model`.
- `api` is set to `"chat_completions"` or `"ollama"`.
- `endpoint` targets `/api/chat`, `/api/generate`, `/chat/completions`, or port
  `11434` with an empty path.

A local backend requires `endpoint`. When `api` is omitted, `/api/chat`,
`/api/generate`, and empty paths on port `11434` select `"ollama"`; all other
local endpoints select `"chat_completions"`. The `"responses"` API is rejected
for Jev and local decisions, and `"ollama"` is rejected for OpenAI calls.

| Backend (`api`) | Path resolution | Request body | Response and usage |
| --- | --- | --- | --- |
| `chat_completions` (llama.cpp, vLLM, Ollama OpenAI-compat) | Keeps `/chat/completions`; turns `/v1` or empty path into `/v1/chat/completions`; otherwise appends `/chat/completions` | `stream: false`, `max_tokens: 64`, `temperature: 0`, `seed: 0`, `logprobs: true`, `top_logprobs: min(labels, 20)`, and strict `response_format` JSON schema (`execute_jev_local_decision`) | Reads `choices[0].message.content` and `usage.prompt_tokens`/`completion_tokens`. Uses first-token `top_logprobs` when present (up to 20 labels, single-letter aliases `A`–`Z`, duplicate tokens such as `"A"` and `" A"` merged in log space and softmax-normalized); otherwise parses strict structured JSON. `finish_reason` accepts `stop` or `length`; `content_filter` or non-null `refusal` fails as `refusal`. |
| `ollama` (native Ollama) | Keeps `/api/chat` or `/api/generate`; otherwise appends `/api/chat` | `stream: false`, `format: "json"`, `options: {temperature: 0, seed: 0}`; uses `messages` for `/api/chat` and `system`/`prompt` for `/api/generate` | Reads `message.content` or `response`, rejects `done: false` as `incomplete` and non-null `error` as `provider_output`. Reads `prompt_eval_count` and `eval_count` (defaulting to `0` when omitted). Uses `logprobs[0].top_logprobs` when present, otherwise parses structured JSON. |

Example with native Ollama:

```text
run "printf" with arguments ["%s", message]
then jev.classify with question "Which team should handle this message?" and labels ["billing", "account", "other"] and endpoint "http://127.0.0.1:11434" and api "ollama" and model "llama3" and minimum 75 and fixture "fixture.json" as raw
```

Local backend details:

- The default model name for `provider: "local"` is `"local"`.
- Semantic requests record `"provider": "local"`, `"api"` (`"chat_completions"`
  or `"ollama"`), and `"prompt_version": "jev-local/1"` so fixtures stay bound
  to the prompt contract.
- `max_tokens`, `schema`, `effort`, and `temperature` are rejected on local Jev
  calls.
- Local backends have no default provider key names; supply a key only via
  `api_key_env` with an `EXECUTE_MODEL_KEY_` variable if required.
- Non-loopback endpoints are refused unless authorized via the explicit origin
  grant (`EXECUTE_MODEL_GRANTED_ORIGIN`); plain HTTP to non-loopback hosts is
  always refused. Under a data-flow policy, loopback origins classify as the
  `local` sink class (separate from `remote_sinks` when a `local` grant is
  configured), and fixture replays classify as `fixture`.

## Limits, credentials, and offline fixtures

### Per-run model budgets

`execute run` and `execute resume` accept `--model-budget SPEC`, or read
`EXECUTE_MODEL_BUDGET` when the flag is omitted. The flag takes precedence over
the environment variable and may be given only once. `check`, `explain`, and
`inspect` refuse `--model-budget`. Builds without the `model` feature reject a
budget request before starting steps.

`SPEC` is a comma-separated list of `key=value` entries using any nonempty
subset of these keys (each key at most once, positive ASCII integers only, no
signs, spaces, or decimals):

| Key | Allowed range | What it bounds |
| --- | --- | --- |
| `calls` | `1..=10,000,000` | Total `@execute-model` calls reserved in the run |
| `tokens` | `1..=1,000,000,000,000` | Settled `usage.total_tokens` plus outstanding reservations |
| `seconds` | `1..=31,536,000` | Sum of settled wall-clock durations across calls (in whole seconds) |

Absent keys are unlimited. Malformed budgets fail before any step executes with
an error naming `model budget`.

```sh
execute run triage.program --model-budget calls=50,tokens=200000,seconds=120
EXECUTE_MODEL_BUDGET=calls=10 execute run triage.program --model-fixtures fixtures
```

Accounting semantics:

- **Shared per run:** One `RunModelBudget` is shared safely across loops,
  reusable calls, and parallel task groups.
- **Reserve before spawn:** Before spawning an `@execute-model` stage, the
  runtime checks `calls`, then `seconds`, then `tokens`, and reserves one call
  plus the call's `--max-tokens` value (or **512** when omitted, including Jev
  calls). If any limit would be exceeded, nothing is changed and no child
  process is spawned.
- **Typed refusal:** A refused call fails with `ResourceExhaust` and the static
  diagnostic `model_budget_exhausted` (without prompt, response, or path text).
  A `try` / `catch` block can catch it and run a deterministic fallback.
- **Release on failed spawn:** If spawning the child fails, the reservation's
  call count and tokens are returned in full and no wall time is added.
- **Settle after wait:** Only a successful final stage's captured stdout
  (`status == 0`) with a valid integer `usage.total_tokens` replaces the
  reserved token count with reported usage (freeing unused tokens when reported
  usage is smaller). Timeouts, nonzero exits, missing/unparseable usage,
  intermediate pipeline stages, and dropped/cancelled leases keep the full
  reservation as uncertain and still add elapsed wall time.

### Latency, byte, and token caps

The manifests expose `timeout_ms` (1–300,000, default 30,000), `max_bytes`
(1–16,777,216, default 1,048,576), and optional `fixture` for each operation;
Jev decision operations also accept `minimum` (0–100), optional `model`,
optional `endpoint`, optional `api_key_env`, optional `api` (`chat_completions`
or `ollama`), and optional `act_on`. OpenAI operations accept `max_tokens`
(1–65,536, default 512) and require an explicit `model`, plus `endpoint`,
`api_key_env`, `api`, `effort`, and `temperature`.

Latency and size caps work at three layers:

- **Per request (inside `execute-model`):** `timeout_ms` bounds the HTTP request
  (`timeout_global`), `max_tokens` caps OpenAI output tokens (512 by default),
  and `max_bytes` bounds stdin state, encoded request bytes, and provider
  response bytes (fixture reads allow `4 * max_bytes + 4096`).
- **Per pipeline group (inside `execute`):** `--command-timeout-ms` and
  per-command `and timeout N UNIT` bound the whole native pipeline including
  helper startup and cleanup; the smaller limit wins, kills and reaps the
  process group, and reports `timeout` (keeping the model budget reservation
  as uncertain). `--max-output-bytes` (default 16 MiB) separately bounds
  captured pipeline output.
- **Per run:** `--total-timeout-ms` bounds the entire run clock, and
  `--model-budget seconds=N` refuses starting another model call once the sum of
  settled call durations reaches `N` seconds. Because `seconds` is checked
  between calls rather than preempting an in-flight request, combine it with
  `timeout_ms` or `and timeout` to cap individual call latency.

Provider token limits and byte limits measure different things.

### Credentials and offline fixture replay

Model names and required question or instruction text must contain non-whitespace
text. The manifests reject empty and whitespace-only literals during `execute
check`, and validate referenced strings after they resolve at runtime.

Pass credentials through a private `env_file` parameter or the helper process
environment. The environment file accepts `jev=...` for TypeSafe or
`openai=...` for OpenAI; uppercase `JEV_API_KEY`, `TYPESAFE_API_KEY`, and
`OPENAI_API_KEY` are also accepted. Process environment values take precedence
over values in the file. Keep secrets out of `.program` source and manifests.
The helper emits sanitized error classes without provider response bodies,
request values, paths, or credentials. The file must be a private regular
file (owner-only permissions, no links): group-readable or symlinked files
are rejected fail-closed, and on macOS files carrying an extended ACL are
refused even when their mode bits look private. Under a capability policy
the parent additionally
authorizes every resolved `path`-typed parameter (`fixture`, `env_file`)
against the applet's own filesystem grant before spawn, after bindings
resolve, including background jobs.

Fixtures allow deterministic offline operation and validation without
contacting a provider. A fixture checks the complete semantic request, including
input state and operation settings, before supplying a provider-native response;
this exercises the same response validation as a live request. If `fixture` is
present, the helper must open and validate that file. An empty, missing, or
mismatched fixture is an error and never falls back to a live provider request.
Final-component links and non-regular files (such as FIFOs) are rejected
without blocking; fixture reads carry a size cap plus a 30-second slow-drip
deadline, with the outer command timeout as the ultimate bound.

For multi-call programs, supply a content-addressed fixture directory instead of
per-call `fixture` paths:

- On `execute-model`: `--fixture-dir DIR` (mutually exclusive with `--fixture`).
- On `execute run` / `execute resume`: `--model-fixtures DIR`, or
  `EXECUTE_MODEL_FIXTURES=DIR` when the flag is absent. A call's own `fixture`
  or `--fixture-dir` takes precedence over the run-level directory.

Each file in the directory is named `<sha256>.json`, where `<sha256>` is the
lowercase hex SHA-256 of the canonical (sorted-key) JSON `expected_request`.
Any change to the state, model, question/instruction, labels/criteria/levels,
minimum threshold, schema, `max_tokens`, `api`, `effort`, `temperature`, or
`prompt_version` produces a different key (cache miss). A missing entry fails
closed with the static diagnostic `fixture_missing`; `execute-model` also
prints the name (never the value) of the first differing top-level field from
the nearest recorded fixture of the same `kind`. Library callers can validate a
directory with `flow::models::lint_fixture_dir`, which reports non-JSON entries,
links, malformed objects, and files whose `expected_request` no longer hashes to
their filename.

### Response cache and static call-bound status

All bundled model manifests currently declare `"cacheable": false` and
`"uncertain_on_failure": true`. The runtime's general pure-result cache refuses
`and cache` on model calls, and there is no opt-in live model response cache
flag in this build; use `--fixture` / `--fixture-dir` / `--model-fixtures` for
deterministic content-addressed replay and `--checkpoint` to restore completed
model results on resume. Static analysis in `execute check` currently reports
the lint warnings `model.result_unchecked`, `model.threshold_missing`, and
`model.text_to_command`; static call-bound diagnostics for loops and an opt-in
live response cache are planned future work.

Platform limitations (not secure on these paths, by design). Parent
authorization canonicalizes at check time while the child pins only the final
component at open time, so an ancestor directory renamed between the two can
redirect either file; treat the parent check as advisory where a concurrent
actor can rename above. `fixture` intentionally has no ownership check (replay
data, not a credential); only `env_file` enforces owner-private checks.
Windows fixture opens deny reparse points at open time; other non-Unix
platforms have a final-component check-to-open window. A custom manifest that
declares a file parameter as `string` instead of `path` escapes the generic
parent authorization; declare file inputs as `path`.
Omit `fixture` for live calls. The presence of `EXECUTE_MODELS_OFFLINE` in the
process environment, even with an empty value, rejects every fixtureless call
before reading input, credentials, or opening a connection. Fixture calls still
work. The [100-workflow runner](../examples/models/README.md) always enables
this guard, sanitizes credentials and uses an OS network sandbox where available.

The workflow collection defaults to fixtures. Its explicit `live` boolean selects
a separate fixtureless branch; use `--input live=true` deliberately for real
inference. Offline fixture success tests transport contracts and program routing,
not model accuracy, calibration, or real generated-output quality.

With checkpointing, completed model results are restored without another
request. Checkpoint state stores model input and output in plaintext private
files, so restrict access to that directory. A failed model call may already
have reached the provider and incurred a charge; `uncertain_on_failure` makes
resume require `--retry-uncertain` before trying that node again. Use that retry
only when repeating the request is acceptable. There is no automatic retry.

TypeSafe's public API describes `POST /v1/systemone`, its `noul`, `choice`, and
`score` question types, and the corresponding answer fields. The helper maps
those provider-specific responses into the normalized result described above.
See the [TypeSafe OpenAPI contract](https://api.typesafe.ai/openapi.json). The
OpenAI adapter uses the Responses API with Structured Outputs for extraction.

## Current scope

The adapter implements classification, judgment, scoring, batched named Jev
questions (`jev.ask`), generation, extraction, single-condition `act_on` gating,
per-run `--model-budget` accounting, content-addressed fixture directories, and
the local Ollama / OpenAI-compatible backend for bounded Jev decisions.
Opt-in live response caching, static call-bound diagnostics, embeddings,
streaming tokens, provider failover, and automatic tool execution are future
work. Model results are data; executing any suggested command requires an
explicit `.program` step.

The [validation receipt](model-integration-validation.json) records source hashes,
fixture and adversarial coverage, bounded live connectivity checks, and measured
offline startup overhead. Historical installed artifacts are unchanged.
