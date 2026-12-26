#!/usr/bin/env python3
"""Compare Execute with both bash and dash on the same jobs.

Each scenario pairs a bash (and dash) command line with an Execute program that
does the same work, feeds every arm the same stdin, and reports the median wall
time, speedup/ratio comparisons against both bash and dash, and on POSIX the peak
resident set size of each. Every timed arm also reports a deterministic
bootstrap 95% confidence interval for its median wall time, and on Linux with a
working counter the median instruction count next to wall time: hardware user
instructions (`instructions:u`) via perf when available, otherwise executed
instructions (`I refs`) via cachegrind when valgrind is present and explicitly or
automatically selected. The report records which backend produced the counts plus
counter diagnostics, the measurement-tool hash, and the valgrind provider
version, because baselines are backend-specific. `--source-revision` overrides
the recorded revision when the measured binary was built from a different
checkout than the tool. The report ends with a deterministic summary table and
the size of each binary.
Bash runs with `--norc --noprofile`; nothing is cached between runs except what
the OS caches for both.

The script exits 0 after reporting. `--require-win` makes it exit 1 when Execute
loses any scenario to bash, and `--require-dash-win` makes it exit 1 when Execute
loses any scenario to dash, so CI jobs can track both goals without blocking
until ready. `--md-out` writes the deterministic Markdown comparison table to a
file. Python 3.9+, standard library only.
"""
import argparse
import hashlib
import json
import math
import os
import platform
import random
import re
import signal
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

PIPE_BYTES = 100_000_000
TEXT_BYTES = 1_000_000
LOOP_COUNT = 1000
SPAWN_COUNT = 100
GROUP_ORDER = {name: index for index, name in enumerate(("startup", "processes", "text", "files", "data"))}


@dataclass
class Scenario:
    key: str
    label: str
    bash: str
    program: str
    group: str = "processes"
    stdin: str = ""  # name of a generated input file, or empty for no stdin
    runs_divisor: int = 1
    dash: bool = False
    dash_command: str = ""
    requires: list = field(default_factory=list)  # tools that must be on PATH
    expected_stdout: bytes = b""
    execute_args: list = field(default_factory=list)
    reset_output_dir: bool = False
    expected_file_count: int = 0
    reset_checkpoint: bool = False


def text_input():
    line = b"the quick brown fox jumps over the lazy dog 0123456789\n"
    return line * (TEXT_BYTES // len(line))


def json_input():
    items = ",".join(f'{{"id":{n},"name":"item-{n}","tags":["a","b"]}}' for n in range(5000))
    return f'{{"a":{{"b":[{items}]}},"meta":{{"count":5000}}}}'.encode()


WRITE_FILE_NAMES = ", ".join(json.dumps(f"file-{n:03}.txt") for n in range(100))
WRITE_FILES_PROGRAM = (
    f"for each name in [{WRITE_FILE_NAMES}]\n"
    '  run text.concat with parts ["out/", name] as path\n'
    '  run fs.ensure_file with path path and content "written\\n" as receipt\n'
    'use value "100"\n'
)


SCENARIOS = [
    Scenario("startup", "startup (no work)", ":", 'use value ""\n', group="startup", dash=True),
    Scenario(
        "one_external",
        "one external command",
        "cat /dev/null",
        'run "cat" with arguments ["/dev/null"]\n',
        dash=True,
    ),
    Scenario(
        "pipeline_5",
        "5-stage pipeline",
        "printf 'a\\nb\\n' | cat | cat | cat | awk 'END { print NR }'",
        'run "printf" with arguments ["a\\nb\\n"]\n'
        'pipe to "cat"\npipe to "cat"\npipe to "cat"\n'
        'pipe to "awk" with arguments ["END { print NR }"]\n',
        group="processes",
        dash=True,
        expected_stdout=b"2\n",
    ),
    Scenario(
        "builtin_loop",
        f"{LOOP_COUNT}-iteration builtin loop",
        f'i=0; while [ "$i" -lt {LOOP_COUNT} ]; do x=7; i=$((i + 1)); done',
        f"repeat {LOOP_COUNT} times\n  run number.to_text with value 7 as value\n",
        group="processes",
        dash=True,
    ),
    Scenario(
        "spawn_loop",
        f"{SPAWN_COUNT}-spawn loop",
        f'i=0; while [ "$i" -lt {SPAWN_COUNT} ]; do /bin/true; i=$((i + 1)); done',
        f'repeat {SPAWN_COUNT} times\n  run "true"\n',
        runs_divisor=2,
        dash=True,
    ),
    Scenario(
        "text_upper",
        "uppercase 1 MB (tr vs text.upper)",
        "tr '[:lower:]' '[:upper:]'",
        "read from stdin as text\nrun text.upper with text text\n",
        stdin="text",
        dash=True,
    ),
    Scenario(
        "json_get",
        "JSON pointer lookup (jq vs json.get)",
        "jq -c '.meta.count'",
        'read from stdin\nthen parse json as document\n'
        'run json.get with document document and pointer "/meta/count"\n',
        stdin="json",
        dash=True,
        requires=["jq"],
        expected_stdout=b"5000\n",
    ),
    Scenario(
        "pipe_100mb",
        "100 MB through a pipe",
        f"head -c {PIPE_BYTES} /dev/zero | wc -c | tr -d ' '",
        f'run "head" with arguments ["-c", "{PIPE_BYTES}", "/dev/zero"]\n'
        'pipe to "wc" with arguments ["-c"]\npipe to "tr" with arguments ["-d", " "]\n',
        group="processes",
        runs_divisor=4,
        dash=True,
        expected_stdout=f"{PIPE_BYTES}\n".encode(),
    ),
    Scenario(
        "read_10k_lines",
        "while read 10,000 lines",
        'first=1; printf "["; while IFS= read -r line; do if [ "$first" -eq 0 ]; then printf ","; fi; printf "\\"%s\\"" "$line"; first=0; done; printf "]"',
        "read from stdin as text\nrun text.lines with text text as lines\nthen encode lines as json\n",
        group="text",
        stdin="lines",
        dash=True,
        runs_divisor=2,
    ),
    Scenario(
        "grep_cut_sort_uniq",
        "grep/cut/sort/uniq chain",
        "grep -E '^(error|warn),' | cut -d, -f2 | sort | uniq -c | sed 's/^ *//'",
        'read from stdin\npipe to "grep" with arguments ["-E", "^(error|warn),"]\n'
        'pipe to "cut" with arguments ["-d,", "-f2"]\n'
        'pipe to "sort"\npipe to "uniq" with arguments ["-c"]\n'
        'pipe to "sed" with arguments ["s/^ *//"]\n',
        group="text",
        stdin="events",
        dash=True,
        expected_stdout=b"1 api\n3 worker\n",
    ),
    Scenario(
        "glob_1000",
        "glob count over 1,000 files and one matching directory",
        'count=0; for f in files/*.dat; do count=$((count + 1)); done; printf "%s" "$count"',
        'run fs.glob with pattern "files/*.dat" as paths\n'
        # `list.count` currently requires generic JSON, so normalize the
        # applet's list<text> result before counting it.
        "then encode paths as json\nthen parse json as parsed_paths\n"
        "run list.count with items parsed_paths as count\nthen encode count as json\n",
        group="files",
        dash=True,
        expected_stdout=b"1001",
    ),
    Scenario(
        "file_tests_1000",
        "file-test every match in a 1,000-file glob",
        'count=0; for f in files/*.dat; do if [ -f "$f" ]; then count=$((count + 1)); fi; done; printf "%s" "$count"',
        'run fs.glob with pattern "files/*.dat" as paths\n'
        'run json.parse with text "0" as count\n'
        'for each path in paths\n'
        '  run fs.test with path path and kind "file" as regular\n'
        '  if regular is true\n'
        '    run number.add with left count and right 1 as count\n'
        'then encode count as json\n',
        group="files",
        dash=True,
        runs_divisor=5,
        expected_stdout=b"1000",
    ),
    Scenario(
        "suffix_strip",
        "parameter suffix removal",
        'value="archive-2026.tar.gz"; printf "%s" "${value%.tar.gz}"',
        'run text.strip_suffix with text "archive-2026.tar.gz" and suffix ".tar.gz" as value\n'
        "use value value\n",
        group="text",
        dash=True,
        expected_stdout=b"archive-2026",
    ),
    Scenario(
        "here_string",
        "here-string scalar input",
        'read -r first second <<< "alpha beta"; printf "%s:%s\\n" "$first" "$second"',
        'read from stdin as value\n'
        'run text.split with text value and separator " " as parts\n'
        'run text.join with parts parts and separator ":" as joined\nuse value joined\n',
        group="text",
        stdin="here",
        expected_stdout=b"alpha:beta\n",
        dash=True,
        dash_command='printf "alpha beta\\n" | { IFS=" " read -r first second; printf "%s:%s\\n" "$first" "$second"; }',
    ),
    Scenario(
        "command_substitution_loop",
        "command substitution in a 1,000-iteration loop",
        'i=0; last=""; while [ "$i" -lt 1000 ]; do last=$(printf "%s" "$i"); i=$((i + 1)); done; printf "%s" "$last"',
        'use value "" as last\nrepeat 1000 times\n  run "printf" with arguments ["999"] as last\nuse value last\n',
        group="processes",
        dash=True,
        runs_divisor=2,
        expected_stdout=b"999",
    ),
    Scenario(
        "find_xargs",
        "find piped to xargs",
        "find files -type f -name '*.dat' -print | xargs -P 4 -n 1 basename | sort | head -n 10",
        'run "find" with arguments ["files", "-type", "f", "-name", "*.dat", "-print"]\n'
        'pipe to "xargs" with arguments ["-P", "4", "-n", "1", "basename"]\n'
        'pipe to "sort"\npipe to "head" with arguments ["-n", "10"]\n',
        group="files",
        dash=True,
        expected_stdout=b"item-0000.dat\nitem-0001.dat\nitem-0002.dat\nitem-0003.dat\nitem-0004.dat\nitem-0005.dat\nitem-0006.dat\nitem-0007.dat\nitem-0008.dat\nitem-0009.dat\n",
    ),
    Scenario(
        "capture_1mb",
        "capture 1 MB command output",
        'captured=$(cat capture.input); printf "%s" "${#captured}"',
        'run "cat" with arguments ["capture.input"] as captured\n'
        'run text.length with text captured and unit "bytes" as size\nthen encode size as json\n',
        group="processes",
        runs_divisor=4,
        dash=True,
        expected_stdout=b"1000000",
    ),
    Scenario(
        "csv_parse",
        "parse a 1,000-row CSV file",
        "jq -cjRn '[inputs | split(\",\")] | {headers: .[0], rows: .[1:]}'",
        "read from stdin as text\nrun csv.parse with text text as table\nthen encode table as json\n",
        group="data",
        stdin="csv",
        dash=True,
        requires=["jq"],
    ),
    Scenario(
        "environment",
        "environment variable selection",
        "env -i NAME=execute printenv NAME",
        'run "env" with arguments ["-i", "NAME=execute", "printenv", "NAME"]\n',
        group="data",
        dash=True,
        expected_stdout=b"execute\n",
    ),
    Scenario(
        "text_substitution",
        "string split and rejoin",
        'value="alpha,beta,gamma"; old_ifs=$IFS; IFS=,; set -- $value; IFS=$old_ifs; printf "%s|%s|%s" "$1" "$2" "$3"',
        'run text.split with text "alpha,beta,gamma" and separator "," as parts\n'
        'run text.join with parts parts and separator "|" as joined\nuse value joined\n',
        group="text",
        dash=True,
        expected_stdout=b"alpha|beta|gamma",
    ),
    Scenario(
        "checkpoint_resume",
        "checkpoint creation for a 100-step loop",
        'i=0; while [ "$i" -lt 100 ]; do i=$((i + 1)); done; printf "%s" "$i"',
        'repeat 100 times\n  run number.to_text with value 1 as completed\nuse value "100"\n',
        group="startup",
        dash=True,
        expected_stdout=b"100",
        execute_args=["--checkpoint", "checkpoint-data"],
        reset_checkpoint=True,
    ),
    Scenario(
        "write_small_files",
        "write 100 small files",
        'i=0; while [ "$i" -lt 100 ]; do name=$(printf "%03d" "$i"); printf "written\\n" > "out/file-$name.txt"; i=$((i + 1)); done; printf "100"',
        WRITE_FILES_PROGRAM,
        group="files",
        dash=True,
        expected_stdout=b"100",
        reset_output_dir=True,
        expected_file_count=100,
    ),
    Scenario(
        "text_replace",
        "replace literal substring across 1 MB (sed vs text.replace)",
        "sed 's/fox/cat/g'",
        'read from stdin as text\n'
        'run text.replace with text text and old "fox" and new "cat" as replaced\n'
        'use value replaced\n',
        group="text",
        stdin="text",
        dash=True,
    ),
    Scenario(
        "json_filter_map",
        "JSON filter + map pipeline (jq vs json.filter/json.map)",
        "jq -cj '[.a.b[] | select(.id == 17) | .name]'",
        'read from stdin\nthen parse json as document\n'
        'run json.filter with document document and pointer "/a/b" and where [{"pointer":"/id","equals":17}] as filtered\n'
        'run json.map with document filtered and select "/name" as names\n'
        'then encode names as json\n',
        group="data",
        stdin="json",
        dash=True,
        requires=["jq"],
        expected_stdout=b'["item-17"]',
    ),
    Scenario(
        "jsonl_parse",
        "parse 1,000-line JSONL stream",
        "jq -cjs '.'",
        'read from stdin as text\n'
        'run jsonl.parse with text text as records\n'
        'then encode records as json\n',
        group="data",
        stdin="jsonl",
        dash=True,
        requires=["jq"],
    ),
    Scenario(
        "arithmetic_loop",
        f"sum {LOOP_COUNT} integers (loop vs list.range + json.sum)",
        f'i=0; sum=0; while [ "$i" -lt {LOOP_COUNT} ]; do sum=$((sum + i)); i=$((i + 1)); done; printf "%s" "$sum"',
        f'run list.range with start 0 and stop {LOOP_COUNT} as numbers\n'
        'run json.sum with document numbers as total\n'
        'then encode total as json\n',
        group="processes",
        dash=True,
        expected_stdout=str(LOOP_COUNT * (LOOP_COUNT - 1) // 2).encode(),
    ),
]

def lines_input():
    return b"line\n" * 10_000


def events_input():
    return b"error,api\nwarn,worker\nerror,worker\ninfo,ignored\nwarn,worker\n"


def csv_input():
    return ("name,city\n" + "".join(f"name-{n},city-{n}\n" for n in range(1000))).encode()


def jsonl_input():
    return "".join(f'{{"id":{n},"name":"item-{n}"}}\n' for n in range(1000)).encode()


INPUTS = {"text": text_input, "json": json_input, "lines": lines_input,
          "events": events_input, "csv": csv_input, "jsonl": jsonl_input,
          "here": lambda: b"alpha beta\n", "capture": lambda: b"x" * 1_000_000}

def expected_output(scenario):
    if scenario.key == "text_upper":
        return text_input().upper()
    if scenario.key == "text_replace":
        return text_input().replace(b"fox", b"cat")
    if scenario.key == "csv_parse":
        rows = [[f"name-{n}", f"city-{n}"] for n in range(1000)]
        value = {"headers": ["name", "city"], "rows": rows}
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()
    if scenario.key == "jsonl_parse":
        rows = [{"id": n, "name": f"item-{n}"} for n in range(1000)]
        return json.dumps(rows, separators=(",", ":"), ensure_ascii=False).encode()
    if scenario.key == "read_10k_lines":
        return json.dumps(["line"] * 10_000, separators=(",", ":")).encode()
    return scenario.expected_stdout


def remaining_timeout(deadline):
    if deadline is None:
        return 30
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("bash comparison exceeded its end-to-end time budget")
    return min(30, remaining)


def run_once(command, stdin_path, cwd=None, capture=False, deadline=None):
    """Return elapsed time, status, stderr, and captured stdout when requested."""
    stdin = open(stdin_path, "rb") if stdin_path else subprocess.DEVNULL
    try:
        started = time.perf_counter()
        result = run_process(
            command, stdin=stdin, stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
            stderr=subprocess.PIPE, cwd=cwd, timeout=remaining_timeout(deadline),
        )
        elapsed = (time.perf_counter() - started) * 1000.0
    finally:
        if stdin_path:
            stdin.close()
    return elapsed, result.returncode, result.stderr.decode("utf-8", "replace").strip(), result.stdout if capture else None


def run_process(command, *, stdin, stdout, stderr, cwd, timeout):
    """Run a command tree with a hard timeout, including pipeline descendants."""
    process = subprocess.Popen(
        command, stdin=stdin, stdout=stdout, stderr=stderr, cwd=cwd,
        start_new_session=(os.name == "posix"),
    )
    try:
        out, err = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        if os.name == "posix":
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        else:
            process.kill()
        out, err = process.communicate()
        raise TimeoutError(f"command timed out after {timeout:.3f}s: {command!r}")
    return subprocess.CompletedProcess(command, process.returncode, out, err)


def reset_output_dir(cwd):
    output_dir = Path(cwd) / "out"
    shutil.rmtree(output_dir, ignore_errors=True)
    output_dir.mkdir()


def prepare_scenario(cwd, scenario):
    if scenario.reset_output_dir:
        reset_output_dir(cwd)
    if scenario.reset_checkpoint:
        shutil.rmtree(Path(cwd) / "checkpoint-data", ignore_errors=True)


def execute_command(binary, program, manifest_dir, scenario):
    command = [str(Path(binary).resolve()), "run", str(program)]
    if manifest_dir:
        command.extend(["--manifest-dir", str(Path(manifest_dir).resolve())])
    command.extend(scenario.execute_args)
    return command


def peak_rss_kb(command, stdin_path, time_binary, repeats=3, cwd=None, before_each=None, deadline=None):
    """Peak RSS in KiB through GNU time, or None without it.

    os.wait4 is not used: on Linux a child keeps the high-water mark of the memory
    it was forked from, so every command would report the Python parent's size.
    GNU time forks from a small process, so its %M is the command's own peak.
    """
    if not time_binary:
        return None
    peak = None
    with tempfile.NamedTemporaryFile(prefix="rss-", delete=False) as output:
        path = output.name
    try:
        for _ in range(repeats):
            if before_each:
                before_each()
            stdin = open(stdin_path, "rb") if stdin_path else subprocess.DEVNULL
            try:
                result = run_process([time_binary, "-f", "%M", "-o", path, *command], stdin=stdin,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=cwd,
                                     timeout=remaining_timeout(deadline))
                if result.returncode != 0:
                    raise RuntimeError(f"RSS measurement failed with status {result.returncode}")
            finally:
                if stdin_path:
                    stdin.close()
            value = float(Path(path).read_text().strip().splitlines()[-1])
            peak = value if peak is None else max(peak, value)
    finally:
        os.unlink(path)
    return peak


BOOTSTRAP_RESAMPLES = 1000
BOOTSTRAP_SEED = 0xC10C


def median_confidence_interval(samples, *, resamples=BOOTSTRAP_RESAMPLES, seed=BOOTSTRAP_SEED):
    """Bootstrap 95% confidence interval for the median of wall-time samples.

    Deterministic: a fixed seed drives every resample, so the same samples
    always produce the same interval. Pure standard library.
    """
    if not samples:
        raise ValueError("cannot build a confidence interval without samples")
    if resamples < 1:
        raise ValueError("resample count must be positive")
    rng = random.Random(seed)
    count = len(samples)
    medians = []
    for _ in range(resamples):
        medians.append(statistics.median(samples[rng.randrange(count)] for _ in range(count)))
    medians.sort()
    low = medians[min(len(medians) - 1, max(0, round(0.025 * (len(medians) - 1))))]
    high = medians[min(len(medians) - 1, max(0, round(0.975 * (len(medians) - 1))))]
    return (low, high)


def measure(command, stdin_path, runs, warmup, label, time_binary, cwd=None, before_each=None, deadline=None,
            perf_binary=None, instruction_repeats=3, cachegrind_binary=None):
    for _ in range(warmup):
        if before_each:
            before_each()
        _, returncode, message, _ = run_once(command, stdin_path, cwd=cwd, deadline=deadline)
        if returncode != 0:
            raise RuntimeError(f"{label} warmup failed with status {returncode}: {message}")
    samples = []
    for _ in range(runs):
        if before_each:
            before_each()
        elapsed, returncode, message, _ = run_once(command, stdin_path, cwd=cwd, deadline=deadline)
        if returncode != 0:
            raise RuntimeError(f"{label} failed with status {returncode}: {message}")
        samples.append(elapsed)
    ci_low_ms, ci_high_ms = median_confidence_interval(samples)
    if perf_binary:
        instructions = perf_instructions(
            command, stdin_path, perf_binary, cwd=cwd, before_each=before_each,
            deadline=deadline, repeats=instruction_repeats,
        )
    elif cachegrind_binary:
        instructions = cachegrind_instructions(
            command, stdin_path, cachegrind_binary, cwd=cwd, before_each=before_each,
            deadline=deadline, repeats=instruction_repeats,
        )
    else:
        instructions = None
    return {
        "median_ms": statistics.median(samples),
        "min_ms": min(samples),
        "runs": runs,
        "samples_ms": samples,
        "median_ci_low_ms": ci_low_ms,
        "median_ci_high_ms": ci_high_ms,
        "median_instructions": statistics.median(instructions) if instructions else None,
        "instruction_samples": instructions,
        "max_rss_kb": peak_rss_kb(
            command, stdin_path, time_binary, cwd=cwd, before_each=before_each, deadline=deadline
        ),
    }


def gnu_time():
    candidate = Path("/usr/bin/time")
    if not candidate.is_file():
        return None
    result = subprocess.run([str(candidate), "--version"], capture_output=True, text=True, check=False)
    version_text = f"{result.stdout}\n{result.stderr}".casefold()
    return str(candidate) if result.returncode == 0 and "gnu time" in version_text else None


def perf_stat():
    """Return a perf binary that can count user instructions, or None.

    perf is Linux-only and may be unavailable or forbidden from counting
    (perf_event_paranoid) on shared runners. A failed probe disables
    instruction counts without affecting wall-time or RSS measurement.
    """
    if sys.platform != "linux":
        return None
    candidate = shutil.which("perf")
    if not candidate:
        return None
    try:
        probe = subprocess.run(
            [candidate, "stat", "-e", "instructions:u", "-x,", "--",
             sys.executable, "-c", "pass"],
            capture_output=True, text=True, check=False,
        )
    except OSError:
        return None
    if probe.returncode != 0 or parse_perf_instructions(f"{probe.stdout}\n{probe.stderr}") is None:
        return None
    return candidate


def parse_perf_instructions(output):
    """Parse a user-instruction count from `perf stat -x,` output, or None.

    Lines that report `<not counted>` or `<not supported>` carry no number
    and are skipped, so a restricted counter reads as unavailable, not zero.
    """
    for line in output.splitlines():
        parts = [part.strip() for part in line.split(",")]
        if len(parts) < 2 or not any("instructions" in part for part in parts[1:]):
            continue
        try:
            return int(parts[0])
        except ValueError:
            try:
                return int(float(parts[0]))
            except ValueError:
                continue
    return None


def perf_instructions(command, stdin_path, perf_binary, *, repeats=3, cwd=None, before_each=None, deadline=None):
    """Median user instructions for a command through perf, or None without it.

    Instruction counts are near-deterministic, so a few repeats suffice; the
    median of the successful samples is reported alongside the raw samples.
    Every sample runs the literal command with no shell, and any perf failure
    degrades to None rather than failing the comparison.
    """
    if not perf_binary or repeats < 1:
        return None
    stdin = open(stdin_path, "rb") if stdin_path else subprocess.DEVNULL
    try:
        counts = []
        for _ in range(repeats):
            if before_each:
                before_each()
            if stdin_path:
                stdin.seek(0)
            try:
                result = run_process(
                    [perf_binary, "stat", "-e", "instructions:u", "-x,", "--", *command],
                    stdin=stdin, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                    cwd=cwd, timeout=remaining_timeout(deadline),
                )
            except (OSError, TimeoutError):
                continue
            if result.returncode != 0:
                continue
            count = parse_perf_instructions(result.stderr.decode("utf-8", "replace"))
            if count is not None:
                counts.append(count)
    finally:
        if stdin_path:
            stdin.close()
    return counts or None


INSTRUCTION_BACKENDS = ("auto", "perf", "cachegrind", "none")


def parse_cachegrind_instructions(output):
    """Parse the executed-instruction total from cachegrind stderr, or None.

    Only the `I refs:` total is read; a missing or unparsable total reads as
    unavailable, never zero.
    """
    for line in output.splitlines():
        match = re.search(r"\bI\s+refs:\s*([0-9,]+)", line)
        if match:
            try:
                return int(match.group(1).replace(",", ""))
            except ValueError:
                continue
    return None


def valgrind_version(binary=None):
    """Return `valgrind --version` output, or None when valgrind is absent.

    Recorded verbatim in report metadata so the regression gate can reject
    cross-version cachegrind pairs as incomparable rather than gating on
    numbers produced by different virtual CPUs.
    """
    candidate = binary or shutil.which("valgrind")
    if not candidate:
        return None
    try:
        probe = subprocess.run(
            [candidate, "--version"],
            capture_output=True, text=True, check=False,
        )
    except OSError:
        return None
    if probe.returncode != 0:
        return None
    version = (probe.stdout.strip() or probe.stderr.strip())
    return version or None


def cachegrind_stat():
    """Return a valgrind binary that can count instructions, or None.

    Cachegrind counts executed user-space instructions on its virtual CPU, so
    the total stays deterministic on virtualized CI runners where hardware
    perf counters are unavailable or forbidden from counting. This backend is
    experimental: its output contract still needs Linux validation (issue
    #571). A failed probe disables instruction counts without affecting
    wall-time or RSS measurement.
    """
    if sys.platform != "linux":
        return None
    candidate = shutil.which("valgrind")
    if not candidate:
        return None
    fd, out_path = tempfile.mkstemp(prefix="cachegrind-probe-", suffix=".out")
    os.close(fd)
    try:
        try:
            probe = subprocess.run(
                [candidate, "--tool=cachegrind", f"--cachegrind-out-file={out_path}",
                 sys.executable, "-c", "pass"],
                capture_output=True, text=True, check=False,
            )
        except OSError:
            return None
        if probe.returncode != 0 or parse_cachegrind_instructions(f"{probe.stdout}\n{probe.stderr}") is None:
            return None
        return candidate
    finally:
        try:
            os.unlink(out_path)
        except OSError:
            pass


def cachegrind_instructions(command, stdin_path, valgrind_binary, *, repeats=3, cwd=None,
                            before_each=None, deadline=None):
    """Executed user instructions for a command through cachegrind, or None.

    The median of the successful samples is reported alongside the raw
    samples, and any failure degrades to None rather than failing the
    comparison. Counts cover the leader process only: unlike perf, valgrind
    does not follow forked children, so baselines are backend-specific and
    the regression gate requires both sides to use the same backend.
    """
    if not valgrind_binary or repeats < 1:
        return None
    stdin = open(stdin_path, "rb") if stdin_path else subprocess.DEVNULL
    fd, out_path = tempfile.mkstemp(prefix="cachegrind-", suffix=".out")
    os.close(fd)
    try:
        counts = []
        for _ in range(repeats):
            if before_each:
                before_each()
            if stdin_path:
                stdin.seek(0)
            try:
                result = run_process(
                    [valgrind_binary, "--tool=cachegrind",
                     f"--cachegrind-out-file={out_path}", *command],
                    stdin=stdin, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                    cwd=cwd, timeout=remaining_timeout(deadline),
                )
            except (OSError, TimeoutError):
                continue
            if result.returncode != 0:
                continue
            count = parse_cachegrind_instructions(result.stderr.decode("utf-8", "replace"))
            if count is not None:
                counts.append(count)
    finally:
        if stdin_path:
            stdin.close()
        try:
            os.unlink(out_path)
        except OSError:
            pass
    return counts or None


def resolve_instruction_backend(requested="auto", *, perf_binary=None, cachegrind_binary=None):
    """Pick the instruction backend for a run.

    Returns a (backend, binary) pair where backend is "perf", "cachegrind",
    or None. "auto" prefers perf, then cachegrind, then no counters. An
    explicit backend never falls through to another one; "none" disables
    counters. A probed binary may be passed in to avoid probing twice.
    """
    if requested not in INSTRUCTION_BACKENDS:
        raise ValueError(f"unknown instruction backend: {requested!r}")
    if perf_binary is None and requested in ("auto", "perf"):
        perf = perf_stat()
    else:
        # An explicit path is trusted; an explicit "" disables perf probing.
        perf = perf_binary or None
    cachegrind = None
    if requested in ("auto", "cachegrind") and cachegrind_binary != "":
        if cachegrind_binary or requested == "cachegrind" or not perf:
            cachegrind = cachegrind_binary or cachegrind_stat()
    if requested == "perf":
        return ("perf", perf)
    if requested == "cachegrind":
        return ("cachegrind", cachegrind)
    if requested == "none":
        return (None, None)
    if perf:
        return ("perf", perf)
    if cachegrind:
        return ("cachegrind", cachegrind)
    return (None, None)


def perf_event_paranoid():
    """Return the kernel perf restriction level, or None when unreadable."""
    try:
        with open("/proc/sys/kernel/perf_event_paranoid", "r", encoding="utf-8") as handle:
            return int(handle.read().strip())
    except (OSError, ValueError):
        return None


def counter_diagnostics(*, backend, perf_binary, cachegrind_binary, cachegrind_attempted):
    """One-line explanation of which instruction counter was used and why.

    Never raises: every probe outcome degrades to a plain label so a missing
    counter is always explained, never silent.
    """
    paranoid = perf_event_paranoid()
    parts = [f"backend={backend or 'none'}"]
    parts.append(f"perf_event_paranoid={paranoid if paranoid is not None else 'unknown'}")
    if perf_binary:
        parts.append(f"perf={perf_binary}(probe ok)")
    elif shutil.which("perf"):
        parts.append("perf=present(probe failed)")
    else:
        parts.append("perf=absent")
    if cachegrind_binary:
        parts.append(f"valgrind={cachegrind_binary}(cachegrind probe ok)")
    elif shutil.which("valgrind"):
        parts.append("valgrind=present(cachegrind probe failed)"
                     if cachegrind_attempted else "valgrind=present(cachegrind probe not attempted)")
    else:
        parts.append("valgrind=absent")
    return "; ".join(parts)


def instruction_coverage(results):
    """Count execute arms reporting an instruction count: (with_counts, total)."""
    arms = [row.get("execute") for row in results
            if isinstance(row, dict) and isinstance(row.get("execute"), dict)]
    with_counts = sum(1 for arm in arms if arm.get("median_instructions") is not None)
    return (with_counts, len(arms))


def binary_size(path):
    if path is None:
        return None
    resolved = Path(path).resolve()
    return resolved.stat().st_size if resolved.is_file() else None


def format_ms(value):
    return "-" if value is None else f"{value:.2f}"


def format_kb(value):
    return "-" if value is None else f"{value:.0f}"


def format_instructions(value):
    return "-" if value is None else f"{int(value):,}"


def format_ci(low, high):
    if low is None or high is None:
        return "-"
    return f"{low:.2f}–{high:.2f}"


def ratio(numerator, denominator):
    """Return numerator / denominator for finite non-negative numerator and positive denominator."""
    if numerator is None or denominator is None:
        return None
    try:
        num = float(numerator)
        den = float(denominator)
    except (TypeError, ValueError):
        return None
    if not math.isfinite(num) or not math.isfinite(den) or den <= 0.0 or num < 0.0:
        return None
    return num / den


def geometric_mean(values):
    """Return the geometric mean of positive finite numbers, or None when empty."""
    positive = []
    for value in values:
        if value is None:
            continue
        try:
            number = float(value)
        except (TypeError, ValueError):
            continue
        if math.isfinite(number) and number > 0.0:
            positive.append(number)
    if not positive:
        return None
    return math.exp(math.fsum(math.log(value) for value in positive) / len(positive))


def format_ratio(value):
    return "-" if value is None else f"{value:.2f}x"


def sort_results(results):
    """Sort benchmark result rows deterministically by group order, then scenario key."""
    return sorted(
        results,
        key=lambda row: (GROUP_ORDER.get(row.get("group", ""), len(GROUP_ORDER)), row.get("key", "")),
    )


def row_comparison(row):
    """Compute deterministic Execute vs bash/dash ratio, speedup, and outcome metrics."""
    bash = row.get("bash") if isinstance(row.get("bash"), dict) else {}
    dash = row.get("dash") if isinstance(row.get("dash"), dict) else None
    execute = row.get("execute") if isinstance(row.get("execute"), dict) else {}

    exec_ms = execute.get("median_ms")
    bash_ms = bash.get("median_ms")
    dash_ms = dash.get("median_ms") if dash else None

    def outcome(exec_val, ref_val):
        if exec_val is None or ref_val is None:
            return None
        if exec_val < ref_val:
            return "win"
        if exec_val > ref_val:
            return "loss"
        return "tie"

    return {
        "execute_over_bash": ratio(exec_ms, bash_ms),
        "bash_speedup": ratio(bash_ms, exec_ms),
        "vs_bash": outcome(exec_ms, bash_ms),
        "execute_over_dash": ratio(exec_ms, dash_ms),
        "dash_speedup": ratio(dash_ms, exec_ms),
        "vs_dash": outcome(exec_ms, dash_ms),
        "rss_execute_over_bash": ratio(execute.get("max_rss_kb"), bash.get("max_rss_kb")),
        "rss_execute_over_dash": ratio(execute.get("max_rss_kb"), dash.get("max_rss_kb")) if dash else None,
        "instr_execute_over_bash": ratio(
            execute.get("median_instructions"), bash.get("median_instructions")
        ),
        "instr_execute_over_dash": (
            ratio(execute.get("median_instructions"), dash.get("median_instructions")) if dash else None
        ),
    }


def summarize_results(results):
    """Aggregate win/tie/loss counts and geometric-mean ratios against bash and dash."""

    def aggregate(rows):
        bash_ratios = []
        dash_ratios = []
        bash_speedups = []
        dash_speedups = []
        bash_counts = {"win": 0, "loss": 0, "tie": 0}
        dash_counts = {"win": 0, "loss": 0, "tie": 0}
        for row in rows:
            comp = row_comparison(row)
            if comp["execute_over_bash"] is not None:
                bash_ratios.append(comp["execute_over_bash"])
            if comp["bash_speedup"] is not None:
                bash_speedups.append(comp["bash_speedup"])
            if comp["vs_bash"] in bash_counts:
                bash_counts[comp["vs_bash"]] += 1
            if comp["execute_over_dash"] is not None:
                dash_ratios.append(comp["execute_over_dash"])
            if comp["dash_speedup"] is not None:
                dash_speedups.append(comp["dash_speedup"])
            if comp["vs_dash"] in dash_counts:
                dash_counts[comp["vs_dash"]] += 1
        return {
            "scenarios": len(rows),
            "dash_scenarios": dash_counts["win"] + dash_counts["loss"] + dash_counts["tie"],
            "vs_bash": {
                "win": bash_counts["win"],
                "loss": bash_counts["loss"],
                "tie": bash_counts["tie"],
                "geomean_execute_over_bash": geometric_mean(bash_ratios),
                "geomean_speedup": geometric_mean(bash_speedups),
            },
            "vs_dash": {
                "win": dash_counts["win"],
                "loss": dash_counts["loss"],
                "tie": dash_counts["tie"],
                "geomean_execute_over_dash": geometric_mean(dash_ratios),
                "geomean_speedup": geometric_mean(dash_speedups),
            },
        }

    ordered = sort_results(results)
    groups = {}
    for row in ordered:
        groups.setdefault(row.get("group", ""), []).append(row)
    return {
        "overall": aggregate(ordered),
        "by_group": {group: aggregate(rows) for group, rows in groups.items()},
    }


def render_summary(results):
    """Render a deterministic Markdown summary table comparing Execute against bash and dash."""
    summary = summarize_results(results)
    lines = [
        "| scope | scenarios | vs bash (W/L/T) | geomean exec/bash | geomean bash speedup | vs dash (W/L/T) | geomean exec/dash | geomean dash speedup |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    rows = [("overall", summary["overall"])] + list(summary["by_group"].items())
    for scope, stats in rows:
        vs_bash = stats["vs_bash"]
        vs_dash = stats["vs_dash"]
        dash_wlt = (
            f"{vs_dash['win']}/{vs_dash['loss']}/{vs_dash['tie']}"
            if stats["dash_scenarios"]
            else "-"
        )
        lines.append(
            f"| {scope} | {stats['scenarios']} | "
            f"{vs_bash['win']}/{vs_bash['loss']}/{vs_bash['tie']} | "
            f"{format_ratio(vs_bash['geomean_execute_over_bash'])} | "
            f"{format_ratio(vs_bash['geomean_speedup'])} | "
            f"{dash_wlt} | "
            f"{format_ratio(vs_dash['geomean_execute_over_dash'])} | "
            f"{format_ratio(vs_dash['geomean_speedup'])} |"
        )
    return "\n".join(lines)


def ordered_sizes(sizes):
    """Order binary size entries deterministically with execute, bash, dash first."""
    preferred = ("execute", "bash", "dash")
    keys = [key for key in preferred if key in sizes]
    keys.extend(sorted(key for key in sizes if key not in preferred))
    return {key: sizes[key] for key in keys}


def render(results, sizes):
    ordered = sort_results(results)
    lines = [
        "| group | scenario | bash ms | dash ms | execute ms | execute/bash | bash speedup | execute/dash | dash speedup | bash KiB | dash KiB | execute KiB | bash instr | dash instr | execute instr | exec median 95% CI |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for row in ordered:
        bash = row.get("bash") if isinstance(row.get("bash"), dict) else {}
        dash = row.get("dash") if isinstance(row.get("dash"), dict) else None
        execute = row.get("execute") if isinstance(row.get("execute"), dict) else {}
        comp = row_comparison(row)
        lines.append(
            f"| {row['group']} | {row['label']} | {format_ms(bash.get('median_ms'))} | "
            f"{format_ms(dash.get('median_ms') if dash else None)} | {format_ms(execute.get('median_ms'))} | "
            f"{format_ratio(comp['execute_over_bash'])} | {format_ratio(comp['bash_speedup'])} | "
            f"{format_ratio(comp['execute_over_dash'])} | {format_ratio(comp['dash_speedup'])} | "
            f"{format_kb(bash.get('max_rss_kb'))} | {format_kb(dash.get('max_rss_kb') if dash else None)} | "
            f"{format_kb(execute.get('max_rss_kb'))} | "
            f"{format_instructions(bash.get('median_instructions'))} | "
            f"{format_instructions(dash.get('median_instructions') if dash else None)} | "
            f"{format_instructions(execute.get('median_instructions'))} | "
            f"{format_ci(execute.get('median_ci_low_ms'), execute.get('median_ci_high_ms'))} |"
        )
    if ordered:
        lines += ["", render_summary(ordered)]
    lines += ["", "| binary | bytes |", "|---|---:|"]
    for name, size in ordered_sizes(sizes).items():
        lines.append(f"| {name} | {'-' if size is None else f'{size:,}'} |")
    return "\n".join(lines)


def losses_vs(results, sizes, baseline="bash"):
    """Return scenario/metric keys where Execute loses to the specified shell baseline."""
    if baseline not in ("bash", "dash"):
        raise ValueError(f"unsupported baseline: {baseline!r}")
    ordered = sort_results(results)
    lost = []
    for row in ordered:
        ref = row.get(baseline)
        if not isinstance(ref, dict):
            continue
        exec_ms = row["execute"].get("median_ms")
        ref_ms = ref.get("median_ms")
        if exec_ms is not None and ref_ms is not None and exec_ms > ref_ms:
            lost.append(row["key"])
    for row in ordered:
        ref = row.get(baseline)
        if not isinstance(ref, dict):
            continue
        exec_rss = row["execute"].get("max_rss_kb")
        ref_rss = ref.get("max_rss_kb")
        if exec_rss is not None and ref_rss is not None and exec_rss > ref_rss:
            lost.append(f"{row['key']}_rss")
    if sizes.get("execute") and sizes.get(baseline) and sizes["execute"] > sizes[baseline]:
        lost.append("binary_size")
    return lost


def losses(results, sizes):
    return losses_vs(results, sizes, baseline="bash")


def build_report(metadata, results, sizes):
    """Build a deterministic JSON-serializable report including bash and dash comparisons."""
    ordered = []
    for row in sort_results(results):
        enriched = dict(row)
        enriched["comparison"] = row_comparison(row)
        ordered.append(enriched)
    normalized_sizes = ordered_sizes(sizes)
    return {
        "metadata": dict(metadata),
        "results": ordered,
        "sizes": normalized_sizes,
        "summary": summarize_results(ordered),
        "losses": losses_vs(ordered, normalized_sizes, baseline="bash"),
        "losses_vs_dash": losses_vs(ordered, normalized_sizes, baseline="dash"),
    }


def percentile_nearest_rank(samples, percentile):
    """Return the nearest-rank percentile of a non-empty numeric sequence."""
    if not samples:
        raise ValueError("percentile requires at least one sample")
    if not 0 < percentile <= 1:
        raise ValueError("percentile must be in (0, 1]")
    ordered = sorted(samples)
    index = math.ceil(percentile * len(ordered)) - 1
    return ordered[min(len(ordered) - 1, max(0, index))]


def latency_summary(samples_ms, *, ci_resamples=BOOTSTRAP_RESAMPLES, ci_seed=BOOTSTRAP_SEED):
    """Compute latency percentiles, mean, min/max, and deterministic 95% median CI."""
    if not samples_ms:
        raise ValueError("latency summary requires at least one sample")
    values = [float(sample) for sample in samples_ms]
    ci_low, ci_high = median_confidence_interval(values, resamples=ci_resamples, seed=ci_seed)
    return {
        "sample_count": len(values),
        "min_ms": min(values),
        "p50_ms": float(statistics.median(values)),
        "p95_ms": float(percentile_nearest_rank(values, 0.95)),
        "p99_ms": float(percentile_nearest_rank(values, 0.99)),
        "max_ms": max(values),
        "mean_ms": float(statistics.fmean(values)),
        "ci95_low_ms": float(ci_low),
        "ci95_high_ms": float(ci_high),
    }


def _average_ranks(values):
    """Assign 1-based average ranks for tied positive magnitudes."""
    order = sorted(range(len(values)), key=lambda idx: values[idx])
    ranks = [0.0] * len(values)
    tie_sizes = []
    pos = 0
    while pos < len(order):
        end = pos + 1
        while end < len(order) and values[order[end]] == values[order[pos]]:
            end += 1
        avg_rank = (pos + 1 + end) / 2.0
        for idx in order[pos:end]:
            ranks[idx] = avg_rank
        tie_size = end - pos
        if tie_size > 1:
            tie_sizes.append(tie_size)
        pos = end
    return ranks, tie_sizes


def wilcoxon_signed_rank_summary(baseline_samples, candidate_samples):
    """Paired Wilcoxon signed-rank and exact two-sided sign test summary.

    Differences are defined as ``candidate - baseline`` so negative values
    indicate the candidate is faster. Uses a tie- and continuity-corrected
    normal approximation for the Wilcoxon p-value (pure standard library).
    """
    if len(baseline_samples) != len(candidate_samples):
        raise ValueError("baseline and candidate sample counts must match")
    if not baseline_samples:
        raise ValueError("paired comparison requires at least one sample pair")

    diffs = [float(cand) - float(base) for base, cand in zip(baseline_samples, candidate_samples)]
    positive = sum(1 for diff in diffs if diff > 0.0)
    negative = sum(1 for diff in diffs if diff < 0.0)
    zeros = len(diffs) - positive - negative

    nonzero = [diff for diff in diffs if diff != 0.0]
    n_sign = positive + negative
    if n_sign == 0:
        sign_p_value = 1.0
    else:
        tail = min(positive, negative)
        cumulative = sum(math.comb(n_sign, k) for k in range(tail + 1))
        sign_p_value = min(1.0, (2.0 * cumulative) / float(2 ** n_sign))

    n_nonzero = len(nonzero)
    if n_nonzero == 0:
        return {
            "wilcoxon": {
                "n_nonzero": 0,
                "zeros": zeros,
                "w_plus": 0.0,
                "w_minus": 0.0,
                "w_stat": 0.0,
                "p_value_approx": None,
                "direction": "tie",
                "method": "no_nonzero_pairs",
            },
            "sign_test": {
                "positive": 0,
                "negative": 0,
                "zero": zeros,
                "p_value_exact": sign_p_value,
            },
        }

    abs_diffs = [abs(diff) for diff in nonzero]
    ranks, tie_sizes = _average_ranks(abs_diffs)
    w_plus = sum(rank for rank, diff in zip(ranks, nonzero) if diff > 0.0)
    w_minus = sum(rank for rank, diff in zip(ranks, nonzero) if diff < 0.0)
    w_stat = min(w_plus, w_minus)

    mean_w = n_nonzero * (n_nonzero + 1) / 4.0
    tie_correction = sum(t * t * t - t for t in tie_sizes)
    var_w = (n_nonzero * (n_nonzero + 1) * (2 * n_nonzero + 1) - 0.5 * tie_correction) / 24.0
    if var_w > 0.0:
        z_score = max(0.0, abs(w_stat - mean_w) - 0.5) / math.sqrt(var_w)
        p_value = min(1.0, math.erfc(z_score / math.sqrt(2.0)))
    else:
        p_value = 1.0

    if w_minus > w_plus:
        direction = "candidate_faster"
    elif w_plus > w_minus:
        direction = "candidate_slower"
    else:
        direction = "tie"

    return {
        "wilcoxon": {
            "n_nonzero": n_nonzero,
            "zeros": zeros,
            "w_plus": float(w_plus),
            "w_minus": float(w_minus),
            "w_stat": float(w_stat),
            "p_value_approx": float(p_value),
            "direction": direction,
            "method": "normal_approx_tie_corrected",
        },
        "sign_test": {
            "positive": positive,
            "negative": negative,
            "zero": zeros,
            "p_value_exact": float(sign_p_value),
        },
    }


def paired_comparison_summary(baseline_samples_ms, candidate_samples_ms):
    """Summarize paired latency differences (candidate - baseline) with non-parametric tests."""
    if len(baseline_samples_ms) != len(candidate_samples_ms):
        raise ValueError("baseline and candidate sample counts must match")
    if not baseline_samples_ms:
        raise ValueError("paired comparison requires at least one sample pair")

    base_vals = [float(sample) for sample in baseline_samples_ms]
    cand_vals = [float(sample) for sample in candidate_samples_ms]
    deltas_ms = [cand - base for base, cand in zip(base_vals, cand_vals)]
    delta_pct = [
        ((cand - base) / base) * 100.0
        for base, cand in zip(base_vals, cand_vals)
        if base > 0.0
    ]
    wins = sum(1 for delta in deltas_ms if delta < 0.0)
    losses_count = sum(1 for delta in deltas_ms if delta > 0.0)
    ties = len(deltas_ms) - wins - losses_count
    median_delta_ms = float(statistics.median(deltas_ms))
    if median_delta_ms < 0.0:
        outcome = "win"
    elif median_delta_ms > 0.0:
        outcome = "loss"
    else:
        outcome = "tie"

    tests = wilcoxon_signed_rank_summary(base_vals, cand_vals)
    return {
        "pair_count": len(deltas_ms),
        "deltas_ms": deltas_ms,
        "delta_pct": delta_pct,
        "median_delta_ms": median_delta_ms,
        "mean_delta_ms": float(statistics.fmean(deltas_ms)),
        "median_delta_pct": float(statistics.median(delta_pct)) if delta_pct else None,
        "wins": wins,
        "losses": losses_count,
        "ties": ties,
        "outcome": outcome,
        "wilcoxon": tests["wilcoxon"],
        "sign_test": tests["sign_test"],
    }


def hardware_metadata():
    """Collect read-only host, CPU governor, power state, and desktop session metadata."""
    governor = None
    governor_path = Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
    try:
        if governor_path.is_file():
            governor = governor_path.read_text(encoding="utf-8").strip() or None
    except OSError:
        governor = None

    power_state = None
    power_root = Path("/sys/class/power_supply")
    try:
        if power_root.is_dir():
            supplies = {}
            for entry in sorted(power_root.iterdir()):
                if not entry.is_dir():
                    continue
                info = {}
                for attr in ("type", "online", "status", "capacity"):
                    attr_path = entry / attr
                    try:
                        if attr_path.is_file():
                            info[attr] = attr_path.read_text(encoding="utf-8").strip()
                    except OSError:
                        continue
                if info:
                    supplies[entry.name] = info
            if supplies:
                power_state = supplies
    except OSError:
        power_state = None

    wayland_display = bool(os.environ.get("WAYLAND_DISPLAY"))
    hyprland_signature = bool(os.environ.get("HYPRLAND_INSTANCE_SIGNATURE"))
    omarchy_path_present = bool(os.environ.get("OMARCHY_PATH")) or Path("/usr/share/omarchy").is_dir()

    return {
        "os": platform.system(),
        "os_release": platform.release(),
        "platform": platform.platform(),
        "architecture": platform.machine(),
        "processor": platform.processor() or None,
        "logical_cpu_count": os.cpu_count(),
        "cpu_governor": governor,
        "power_state": power_state,
        "python": sys.version.splitlines()[0],
        "bash": shutil.which("bash"),
        "locale": {name: os.environ.get(name) for name in ("LANG", "LC_ALL", "TZ")},
        "path_sha256": hashlib.sha256(os.environ.get("PATH", "").encode()).hexdigest(),
        "desktop_session": {
            "wayland_display_present": wayland_display,
            "hyprland_signature_present": hyprland_signature,
            "omarchy_path_present": omarchy_path_present,
            "real_omarchy_session": sys.platform == "linux" and hyprland_signature and omarchy_path_present,
        },
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=Path, help="the execute binary")
    # Without --manifest-dir, Execute resolves its default directory the way an
    # installed binary does, which is the path that can use the bundled index.
    parser.add_argument("--manifest-dir", type=Path)
    parser.add_argument("--bash", default=shutil.which("bash"))
    parser.add_argument("--dash", default=shutil.which("dash"))
    parser.add_argument("--time", default=gnu_time(), help="GNU time, for peak RSS")
    parser.add_argument("--perf", default=perf_stat(), help="perf binary, for user instruction counts (empty disables)")
    parser.add_argument("--cachegrind", default=None,
                        help="valgrind binary, for cachegrind instruction counts when perf is "
                             "unavailable (empty disables; default probes when the backend allows it)")
    parser.add_argument("--instructions-backend", choices=INSTRUCTION_BACKENDS, default="auto",
                        help="instruction counter backend: auto prefers perf, then cachegrind, "
                             "then no counters; an explicit backend never falls through (default: auto)")
    parser.add_argument("--instruction-repeats", type=int, default=3,
                        help="instruction samples per arm (default: 3)")
    parser.add_argument("--source-revision", default=None,
                        help="override the source_revision recorded in metadata "
                             "(default: git rev-parse HEAD; pass the built "
                             "revision when measuring a binary built from a "
                             "different checkout with this tool version)")
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--only", action="append", help="run only these scenario keys")
    parser.add_argument("--json-out", type=Path)
    parser.add_argument("--md-out", type=Path, help="write the rendered Markdown comparison table to this path")
    parser.add_argument("--validate-only", action="store_true",
                        help="run all output and filesystem-effect oracles without collecting timings")
    parser.add_argument("--max-runtime-seconds", type=float, default=285,
                        help="hard end-to-end wall-clock cap, at most 300 seconds (default: 285)")
    parser.add_argument("--require-win", action="store_true",
                        help="exit 1 when Execute loses any scenario to bash")
    parser.add_argument("--require-dash-win", action="store_true",
                        help="exit 1 when Execute loses any scenario to dash")
    args = parser.parse_args(argv)

    if not args.binary.is_file():
        print(f"error: {args.binary} is not a built executable", file=sys.stderr)
        return 1
    if not args.bash:
        print("error: bash was not found; pass --bash", file=sys.stderr)
        return 1
    if args.max_runtime_seconds <= 0 or args.max_runtime_seconds > 300:
        parser.error("--max-runtime-seconds must be greater than zero and at most 300")
    try:
        selected_backend, counter_binary = resolve_instruction_backend(
            args.instructions_backend, perf_binary=args.perf, cachegrind_binary=args.cachegrind)
    except ValueError as error:
        parser.error(str(error))
    cachegrind_attempted = args.instructions_backend in ("auto", "cachegrind") and args.cachegrind != ""
    diagnostics = counter_diagnostics(
        backend=selected_backend,
        perf_binary=(args.perf or None) if selected_backend == "perf" else None,
        cachegrind_binary=counter_binary if selected_backend == "cachegrind" else None,
        cachegrind_attempted=cachegrind_attempted,
    )
    perf_binary = (args.perf or None) if selected_backend == "perf" else None
    cachegrind_binary = counter_binary if selected_backend == "cachegrind" else None
    benchmark_started = time.monotonic()
    deadline = benchmark_started + args.max_runtime_seconds

    results = []
    with tempfile.TemporaryDirectory(prefix="execute-vs-bash-") as directory:
        root = Path(directory)
        inputs = {}
        for name, make in INPUTS.items():
            inputs[name] = root / f"{name}.input"
            inputs[name].write_bytes(make())
        files = root / "files"
        files.mkdir()
        for n in range(1000):
            (files / f"item-{n:04}.dat").write_text(f"record-{n}\n", encoding="utf-8")
        # This matching directory makes the file-test scenario exercise its
        # predicate rather than seeing only regular-file glob results.
        (files / "directory-guard.dat").mkdir()
        for scenario in SCENARIOS:
            if args.only and scenario.key not in args.only:
                continue
            missing = [tool for tool in scenario.requires if not shutil.which(tool)]
            if missing:
                print(f"skip {scenario.key}: {', '.join(missing)} not on PATH")
                continue
            program = root / f"{scenario.key}.program"
            program.write_text(scenario.program, encoding="utf-8")
            stdin_path = inputs[scenario.stdin] if scenario.stdin else None
            command_pairs = [
                ("bash", [args.bash, "--norc", "--noprofile", "-c", scenario.bash]),
            ]
            if scenario.dash and args.dash:
                command_pairs.append(("dash", [args.dash, "-c", scenario.dash_command or scenario.bash]))
            command_pairs.append(("execute", execute_command(args.binary, program, args.manifest_dir, scenario)))
            oracle = expected_output(scenario)
            for runtime, command in command_pairs:
                prepare_scenario(root, scenario)
                _, returncode, message, output = run_once(
                    command, stdin_path, cwd=root, capture=True, deadline=deadline
                )
                if returncode:
                    raise RuntimeError(f"{runtime} {scenario.key} oracle preflight failed with status {returncode}: {message}; command={command!r}; stdin={stdin_path!r}; cwd={root!r}")
                if output != oracle:
                    digest = hashlib.sha256(output).hexdigest()
                    expected_digest = hashlib.sha256(oracle).hexdigest()
                    raise RuntimeError(
                        f"{runtime} {scenario.key} output mismatch: expected {len(oracle)} bytes "
                        f"sha256={expected_digest}, got {len(output)} bytes sha256={digest}"
                    )
                if scenario.expected_file_count:
                    output_files = sorted(path.name for path in (root / "out").iterdir())
                    expected_names = [f"file-{n:03}.txt" for n in range(scenario.expected_file_count)]
                    written = sorted((root / "out").glob("file-*.txt"))
                    lockfiles = sorted((root / "out").glob(".*.execute-applet.lock"))
                    expected_locks = (
                        [f".file-{n:03}.txt.execute-applet.lock" for n in range(scenario.expected_file_count)]
                        if runtime == "execute" else []
                    )
                    if output_files != sorted(expected_names + expected_locks) or [path.name for path in written] != expected_names or any(
                        path.read_bytes() != b"written\n" for path in written
                    ) or [path.name for path in lockfiles] != expected_locks or any(
                        path.stat().st_size for path in lockfiles
                    ):
                        raise RuntimeError(f"{runtime} {scenario.key} output-file oracle failed")
            if args.validate_only:
                print(f"{scenario.key}: output oracle passed")
                continue
            runs = max(3, args.runs // scenario.runs_divisor)
            row = {"key": scenario.key, "label": scenario.label, "group": scenario.group}
            reset_before_run = (
                (lambda: prepare_scenario(root, scenario))
                if scenario.reset_output_dir or scenario.reset_checkpoint else None
            )
            row["bash"] = measure(
                [args.bash, "--norc", "--noprofile", "-c", scenario.bash], stdin_path, runs, args.warmup,
                f"bash {scenario.key}", args.time, cwd=root, before_each=reset_before_run, deadline=deadline,
                perf_binary=perf_binary, instruction_repeats=args.instruction_repeats,
                cachegrind_binary=cachegrind_binary
            )
            if scenario.dash and args.dash:
                row["dash"] = measure(
                    [args.dash, "-c", scenario.dash_command or scenario.bash], stdin_path, runs, args.warmup,
                    f"dash {scenario.key}", args.time, cwd=root, before_each=reset_before_run, deadline=deadline,
                    perf_binary=perf_binary, instruction_repeats=args.instruction_repeats,
                    cachegrind_binary=cachegrind_binary
                )
            row["execute"] = measure(
                execute_command(args.binary, program, args.manifest_dir, scenario),
                stdin_path,
                runs,
                args.warmup,
                f"execute {scenario.key}",
                args.time,
                cwd=root,
                before_each=reset_before_run,
                deadline=deadline,
                perf_binary=perf_binary,
                instruction_repeats=args.instruction_repeats,
                cachegrind_binary=cachegrind_binary,
            )
            results.append(row)
            execute_instr = row["execute"]["median_instructions"]
            dash_part = f", dash {row['dash']['median_ms']:.2f} ms" if "dash" in row else ""
            print(f"{scenario.key}: bash {row['bash']['median_ms']:.2f} ms{dash_part}, execute {row['execute']['median_ms']:.2f} ms"
                  + (f", execute instructions {int(execute_instr):,}" if execute_instr is not None else ""))

    if args.validate_only:
        print("All selected output and file oracles passed.")
        return 0

    results = sort_results(results)
    sizes = ordered_sizes({"execute": binary_size(args.binary), "bash": binary_size(args.bash), "dash": binary_size(args.dash)})
    table = render(results, sizes)
    print()
    print(table)
    covered, total = instruction_coverage(results)
    coverage = (f"instruction counters (backend={selected_backend or 'none'}): "
                f"{covered}/{total} execute arms report counts; {diagnostics}")
    print()
    print(coverage)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text("## Execute vs bash and dash\n\n" + table + "\n\n" + coverage + "\n", encoding="utf-8")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as handle:
            handle.write("## Execute vs bash and dash\n\n" + table + "\n\n" + coverage + "\n")
    lost = losses_vs(results, sizes, baseline="bash")
    lost_dash = losses_vs(results, sizes, baseline="dash")
    if args.json_out:
        manifest_location = None
        if args.manifest_dir:
            try:
                manifest_location = str(args.manifest_dir.resolve().relative_to(Path.cwd().resolve()))
            except ValueError:
                manifest_location = "external"
        if args.source_revision:
            source_revision = args.source_revision
        else:
            source_revision = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=Path.cwd(), capture_output=True,
                text=True, check=False,
            )
            source_revision = source_revision.stdout.strip() if source_revision.returncode == 0 else None
        tool_digest = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
        metadata = {
            "source_revision": source_revision,
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "bash_binary": args.bash,
            "dash_binary": args.dash,
            "execute_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
            "runner_sha256": tool_digest,
            "tool_sha256": tool_digest,
            "valgrind_version": valgrind_version(cachegrind_binary) if selected_backend == "cachegrind" else None,
            "manifest_dir": manifest_location,
            "time_binary": args.time,
            "perf_binary": perf_binary,
            "cachegrind_binary": cachegrind_binary,
            "instructions_backend": selected_backend,
            "counter_diagnostics": diagnostics,
            "instruction_repeats": args.instruction_repeats,
            "bootstrap_resamples": BOOTSTRAP_RESAMPLES,
            "bootstrap_seed": BOOTSTRAP_SEED,
            "max_runtime_seconds": args.max_runtime_seconds,
            "elapsed_seconds": round(time.monotonic() - benchmark_started, 3),
        }
        report = build_report(metadata, results, sizes)
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print()
    print("execute loses: " + (", ".join(lost) if lost else "nothing"))
    if any("dash" in row for row in results):
        print("execute loses vs dash: " + (", ".join(lost_dash) if lost_dash else "nothing"))
    failed = (args.require_win and bool(lost)) or (args.require_dash_win and bool(lost_dash))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
