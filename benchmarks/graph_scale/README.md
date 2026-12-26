# Graph Scale Benchmark Harness (Issue #372)

Generates 100-, 300-, and 1,000-node persistent `.program` graphs and measures
idle CPU %, resident memory (total and per applet), event latency (`p50`/`p99`),
open file descriptor counts and leaks, child process leaks, and startup/shutdown
times against explicit JSON budgets.

Like [`benchmarks/stress_evidence.py`](../stress_evidence.py), this script never
invokes Cargo or compiles binaries; supply a prebuilt binary with `--flow-bin`.

## Admission Limits

The default runtime and parser limits are defined in `GraphRunOptions::default()`
(`src/graph/transport.rs`):

| Limit | Default | Notes |
| --- | --- | --- |
| `max_nodes` | `64` | Applies to both static validation (`GraphPlan::validate_with_registry`) and runtime execution (`start_session`/`run`). |
| `max_edges` | `4096` | Applies to both static validation and runtime execution. |
| `max_parallel` | `64` | Execution-time concurrency cap checked by `start_session`/`run` (not static plan validation). |

There is no separate `max_persistent_nodes` cap: persistent nodes (timers,
listeners, native streams, program services, and renderers) share `max_nodes`.
Embedders validating 100–1,000 persistent nodes pass raised `GraphRunOptions` to
`GraphPlan::validate_with_registry_and_limits` (and raise `max_parallel` when
executing them). Note that `graph::parse` currently validates against the
default 64-node limit; when `flow run` refuses a generated graph for that
reason, `scale_bench.py` records `"admission_blocked": true` and exits non-zero
with the diagnostic preserved in JSON.

## Usage

Generate `.program` files for inspection without running them:

```bash
python3 benchmarks/graph_scale/scale_bench.py \
  --generate-only /tmp/graph-scale-programs \
  --sizes 100,300,1000 \
  --topology timers
```

Generate paired timer-to-stage pipeline graphs:

```bash
python3 benchmarks/graph_scale/scale_bench.py \
  --generate-only /tmp/graph-scale-pipelines \
  --sizes 100,300,1000 \
  --topology pipeline \
  --sink-applet scale.sink \
  --sink-input tick \
  --capacity 16 \
  --policy "drop newest"
```

Run against a prebuilt binary (Linux `/proc` measurements):

```bash
python3 benchmarks/graph_scale/scale_bench.py \
  --flow-bin target/release/flow \
  --sizes 100,300,1000 \
  --interval-ms 1000 \
  --duration-s 10 \
  --output benchmarks/graph_scale/report.json
```

Re-evaluate an existing JSON report against custom budgets in CI:

```bash
python3 benchmarks/graph_scale/scale_bench.py \
  --check-report benchmarks/graph_scale/report.json \
  --budgets custom-budgets.json
```

## Default Budgets

| Budget key | Default | Unit |
| --- | --- | --- |
| `max_idle_cpu_percent` | `5.0` | % of one CPU core |
| `max_rss_total_bytes` | `2147483648` | bytes (2 GiB) |
| `max_rss_per_applet_bytes` | `2097152` | bytes (2 MiB) |
| `max_p50_latency_ms` | `50.0` | ms |
| `max_p99_latency_ms` | `250.0` | ms |
| `max_fd_per_applet` | `4.0` | open FDs / applet |
| `max_fd_leaked` | `0` | harness FD delta |
| `max_child_processes_leaked` | `0` | surviving child PIDs |
| `max_startup_ms` | `5000.0` | ms |
| `max_shutdown_ms` | `2000.0` | ms |

## Unit Tests

```bash
python3 -m unittest -v benchmarks/graph_scale/test_scale_bench.py
```
