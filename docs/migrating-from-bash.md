# Migrating from Bash

This page maps the Bash idioms that appear most often in shell scripts to their Execute form.
The [documentation index](README.md) and the [language reference](language.md) explain the full
semantics and limits. Use this page to decide, idiom by idiom, whether a port can be written
directly in the grammar, delegated to a shipped applet, or kept outside Execute.

Execute deliberately keeps its grammar thin. Arithmetic, string functions, regex and glob
matching, structured data codecs, package and service control, and interpolation are not grammar
forms. Where Bash uses one of them, this page names the shipped applet (or native command) that
does the work.

## How to read the status column

| Status | Meaning |
| --- | --- |
| supported | The grammar has this form. The example shows it. |
| applet | The grammar has no form on purpose. A shipped applet does the work. Run `execute applets inspect NAME` for its parameters. |
| partial | A form exists, but it behaves differently. The notes say what differs. |
| missing | No form exists in this release. Keep the Bash in a native command, or restructure the program. |
| by design | Execute has no such behaviour and needs no replacement. The notes say why. |

Every ```` ```program ```` block below is parsed by the real parser in
`tests/issue_426_migration_guide.rs`. The test checks syntax only; applet names and parameters
are checked by `execute check FILE`. Blocks marked `bash` show the Bash being replaced and are
not parsed. Blocks marked `text` show constructs that require companion files on disk (for
example `run program file`) or CLI invocations.

Status markers such as `<!-- feature: NAME -->` keep this guide aligned with `FEATURES` in
`tools/omarchy_port_report.py` via `python3 tools/test_omarchy_port_features.py`.

## Strict mode, status, exit and error handling

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `set -e` | Default. A native command that exits nonzero stops the run. | supported | Use `and keep status as rc` to continue after an expected failure, or `try` / `catch err` / `finally` for block recovery. |
| `set -u` | Names come only from `accept`, `as NAME`, and `use value ... as NAME`. | by design | There is no unset-variable state to check. A name is either bound or not written. |
| `set -o pipefail` | A failing stage in a `pipe to` group fails the group. | supported | SIGPIPE from a consumer that exits early is not a failure. |
| `cmd \|\| true` | `run "cmd" ... and keep status as rc`, then ignore `rc`. | supported | See the first example below. |
| `cmd1 && cmd2` | Two statements. The second runs only if the first succeeded, because the run stops otherwise. | supported | Use `if run ... succeeds` when the outcome picks a branch. |
| `$?` | `and keep status as rc`, an integer from 0 to 255. | supported | Native argument lists format the integer in decimal. |
| `exit N` | `exit with status N` | supported | `N` is a literal from 0 to 255, or an integer binding. |
| `die "msg"` or `echo msg >&2; exit 1` | `fail with message "msg"`, optionally `and status N` | supported | Writes the message to stderr, then exits with status 1 unless `and status` says otherwise. |
| `try { cmd; } catch { recover; } finally { clean; }` | `try` / `catch err` / `finally` | supported | `catch` requires a binding name for the error text; `finally` runs whether the body succeeds or fails. |
| `timeout -k 1s 5s cmd` | `and timeout 5 seconds and kill after 1 second` | supported | Also accepts `and then kill after` and `with signal NAME`. |
| `set -x` | `execute run FILE --trace` | partial | Trace records events for each statement and decision. It is not a shell xtrace of every command line. |

```bash
set -euo pipefail
if grep -q "TODO" notes.txt; then
  printf "TODO present\n"
else
  printf "no TODO\n"
fi
```

```program
run "grep" with arguments ["-q", "TODO", "notes.txt"] and keep status as rc
if rc is 0
  run "printf" with arguments ["TODO present\n"]
otherwise
  run "printf" with arguments ["no TODO\n"]
```

`grep` exits 1 for no match and 2 for an error. Both are nonzero. To tell them apart, test the
status for each value, as the [language reference](language.md#native-exit-status) explains.

```program
accept count as integer with default 0
if count is 0
  fail with message "no records" and status 3
run "printf" with arguments ["%s records\n", count]
```

```program
try
  run "tool" with arguments ["--apply"] and timeout 5 seconds and kill after 1 second and keep status as rc
  if rc is not 0
    fail with message "tool returned nonzero"
catch err
  run "printf" with arguments ["recovered: %s\n", err]
finally
  run "printf" with arguments ["cleanup complete\n"]
```

## Quoting, words and globs

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `"text"` | A TEXT literal in double quotes, with the escapes shown in the [grammar](grammar.md). | supported | Single-quoted text has no form. |
| `$name` inside a word | No interpolation. Pass the binding as a list item, or join with `text.concat`. | applet | Interpolation is not in the grammar. See the string example below. |
| Unquoted `$x` splitting into words | Not applicable. Each argument is exact bytes. | by design | Spaces, newlines and empty strings survive. Use a list for several arguments. |
| `IFS=` | None. | by design | Nothing is split, so there is no separator to set. |
| `*.log` globbing in arguments | Use `fs.glob`. Glob patterns are not expanded in `run` arguments. | applet | `*`, `?`, `[...]` and a `**` component work. There is no escape syntax. |
| `$'...'` ANSI-C quoting | TEXT escapes only. | partial | Escapes outside the TEXT form are not provided. <!-- feature: ansi_quote --> |

```program
accept name as text
run text.concat with parts ["hello, ", name, "!"] as greeting
run "printf" with arguments ["%s\n", greeting]
```

```program
accept pattern as text with default "*.log"
run fs.glob with pattern pattern as files
for each f in files
  run "cat" with arguments [f]
```

## Inputs, variables, defaults and flags

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `x=value` | `use value "value" as x` | supported | Text, integer, boolean, list and JSON literals all bind with `as`. |
| `$1` | `accept first as text from argument 1` | supported | Argument 1 is the first. <!-- feature: positional_arguments --> |
| `"$@"` | `accept items as list of text from arguments` | supported | Each item is one argument. |
| `$HOME`, `$VAR` | `accept home as text from environment "HOME"` | supported | Environment values are declared inputs, not ambient names. <!-- feature: environment_variable --> |
| `read -p "prompt" x` | `accept x as text from prompt "..."` | supported | Use `from secret prompt "..."` to hide the answer. |
| `${x:-default}` for an input | `accept x as text with default "default"` | supported | |
| `${x:-default}` for a value | `run text.default_if_empty with text x and default "default" as y` | applet | Returns the default only when the text has zero bytes. A space is not empty. <!-- feature: parameter_expansion --> |
| `local x` | Bindings inside a reusable program. | partial | Scope is the reusable program, not a shell function. <!-- feature: local_variable --> |
| `getopts "vo:" opt` | `accept ... from flag "--verbose" alias "-v"` and `from option "--output" alias "-o"` | partial | Each flag or option is declared explicitly; clustered short flags such as `-vo` are not parsed. <!-- feature: getopts --> |
| `shift` | Declare each argument, or iterate the list. | partial | Positional names are fixed at declaration. |
| `export FOO=bar` for a caller shell | `produce json` with `execute env PROGRAM --format bash` | partial | Execute never mutates a parent shell; see [sourced shell boundaries](#sourced-shell-boundaries). |

```bash
first="$1"
shift
home="${HOME:-/tmp}"
out="out.txt"
while getopts "vo:" opt; do
  case "$opt" in
    v) verbose=1 ;;
    o) out="$OPTARG" ;;
  esac
done
```

```program
accept first as text from argument 1
accept rest as list of text from arguments
accept home as text from environment "HOME" with default "/tmp"
accept verbose as boolean from flag "--verbose" alias "-v"
accept output as text from option "--output" alias "-o" with default "out.txt"
run "printf" with arguments ["first=%s home=%s out=%s\n", first, home, output]
for each file in rest
  run "cat" with arguments [file]
```

```program
accept raw as text with default ""
run text.default_if_empty with text raw and default "fallback" as value
run "printf" with arguments ["%s\n", value]
```

```program
produce json described as "Computed environment variables"
accept lang as text with default "C.UTF-8"
use value {"LANG": lang} as exports
then encode exports as json
```

Run `execute env env.program --format bash` from a shell to apply the emitted `export` lines.

## Arrays, lists and associative arrays

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `arr=(a b c)` | `use value ["a", "b", "c"] as arr`, or `run list.make with items [...] as arr` | partial | Lists are immutable values; mutate by binding a new list with `list.append`. <!-- feature: array_assign --> |
| `"${arr[@]}"` | `for each item in arr`, or pass a declared list of text as `arguments`. | partial | No word splitting; each element stays exact bytes. <!-- feature: array_expansion --> |
| `${#arr[@]}` | `run list.count with items arr as n` or `run json.length with document arr as n` | applet | Returns an integer count. |
| `arr+=("d")` | `run list.append with list arr and item "d" as next_arr` | applet | Also see `list.concat`, `list.slice`, `list.first`, `list.last`, `list.rest`, `list.reverse`. |
| `sort -u` over an array | `run list.sort with items arr as sorted` and `run list.unique with items sorted as uniq` | applet | In-process; avoids spawning `sort` or `uniq`. |
| `declare -A map` | None for Bash associative-array syntax; use JSON objects with `record.*` / `json.*` applets. | missing | Bash `declare -A` syntax has no grammar form. Structured maps use the applet row below. <!-- feature: associative_array --> |
| `map[k]=v` / `${map[$k]}` | `run record.make` / `run record.set` and `run json.get` / `json.set` / `json.has` / `json.keys` / `json.merge` / `json.delete` | applet | Keys come back in sorted order; `record.set` returns a new copy without mutating the input. |

```bash
arr=("alpha" "beta")
arr+=("gamma")
printf "count=%d\n" "${#arr[@]}"
declare -A cfg=(["host"]="example.test" ["port"]="8080")
cfg["port"]="9090"
printf "%s\n" "${cfg[port]}"
```

```program
run list.make with items ["alpha", "beta"] as arr
run list.append with list arr and item "gamma" as bigger
run list.count with items bigger as count
run list.sort with items bigger as sorted
run list.unique with items sorted as unique_items
run "printf" with arguments ["count=%s\n", count]
for each item in unique_items
  run "printf" with arguments ["item=%s\n", item]
```

```program
run record.make with fields {"host": "example.test", "port": 8080} as cfg
run record.set with record cfg and key "port" and value 9090 as updated
run json.get with document updated and pointer "/port" as port
run json.has with document updated and path "/host" as has_host
run json.keys with document updated as keys
run json.merge with left updated and right {"tls": true} as merged
run json.delete with document merged and path "/host" as without_host
then encode without_host as json
```

## Tests, conditionals, regex and glob matching

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `[[ -f p ]]`, `[ -d p ]`, `[ -r p ]` | `run fs.test with path p and kind "file" as is_file`, or `if run "test" with arguments ["-f", p] succeeds` | applet | `fs.test` kinds are exists, file, directory, symlink, readable, writable, executable and empty. |
| `[[ a == b ]]` | `if a is b` | supported | Exact text, integer or boolean equality. There is no truthiness. |
| `[[ a != b ]]` | `if a is not b` | supported | |
| `[ -z "$x" ]` | `if x is ""` | supported | |
| `[ -n "$x" ]` | `if x is not ""` | supported | |
| `[[ a < b ]]`, `(( a < b ))`, `[ "$a" -lt "$b" ]` | `run number.compare with left a and right b as cmp` | applet | Returns `-1`, `0`, or `1`. Test `cmp is -1` / `cmp is 0` / `cmp is 1`. |
| `[[ s == pat* ]]` | `run text.glob_match with pattern "pat*" and text s as matched` | applet | Returns boolean `true` or `false`. Use `if s contains "text"` for a plain substring check. |
| `[[ s =~ regex ]]` | `run text.regex_match with pattern "..." and text s as match` | applet | Returns a record with `matches`, `groups`, `named_groups`, and `offsets`. Also see `text.regex_find_all`, `text.regex_replace`, and `text.regex_split`. <!-- feature: regex_match --> |
| `if cmd; then ... elif ...; fi` | `if run "cmd" ... succeeds` with `otherwise if` | supported | <!-- feature: conditional --> |
| `case $x in ...` | `accept x as text one of [...]` with an `if` / `otherwise if` / `otherwise` chain | partial | No `case` statement; use `text.glob_match` in branches when arms need wildcard patterns. |
| `command -v tool` | `run exec.which with name "tool" as found` or `run exec.require with names ["tool"] as ok` | applet | Returns `{"found": bool, "path": ..., "all": [...]}` without failing when missing. |
| `while [[ a == b ]]` | `while a is b` | supported | Scalar operands only (`is` or `is not`). |

```bash
if (( a < b )); then
  printf "less\n"
elif [[ "$line" =~ ^([a-z]+)=([0-9]+)$ ]]; then
  printf "key=%s\n" "${BASH_REMATCH[1]}"
fi
```

```program
accept left as integer with default 9
accept right as integer with default 10
run number.compare with left left and right right as cmp
if cmp is -1
  run "printf" with arguments ["less\n"]
otherwise if cmp is 0
  run "printf" with arguments ["equal\n"]
otherwise
  run "printf" with arguments ["greater\n"]
```

```program
accept line as text with default "port=8080"
run text.regex_match with pattern "^(?P<key>[a-z]+)=([0-9]+)$" and text line as match
take boolean at "/matches" from match as matched
if matched is true
  take text at "/named_groups/key" from match as key
  run "printf" with arguments ["key=%s\n", key]
run text.regex_find_all with pattern "[0-9]+" and text line as digits
run text.regex_replace with pattern "[0-9]+" and replacement "N" and text line as masked
run text.regex_split with pattern "=" and text line as parts
run text.glob_match with pattern "port=*" and text line as is_port
```

```program
accept mode as text one of ["start", "stop", "status"]
if mode is "start"
  run "printf" with arguments ["starting\n"]
otherwise if mode is "stop"
  run "printf" with arguments ["stopping\n"]
otherwise
  run "printf" with arguments ["status\n"]
```

```program
run exec.which with name "git" as git_info
take boolean at "/found" from git_info as has_git
if has_git is true
  take text at "/path" from git_info as git_path
  run "printf" with arguments ["git=%s\n", git_path]
```

## Loops, lines and concurrency

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `for x in a b c` | `for each x in ["a", "b", "c"]` | supported | <!-- feature: loop --> |
| `for x in $(cmd)` | `run text.lines with text listing as items`, then `for each`. | applet | `text.lines` splits on LF and drops one final terminator. |
| `for ((i=0; i<n; i++))` | `repeat N times`, or `for each` over `list.range`. | partial | `repeat` has no counter binding; use `list.range` when an index is needed. |
| `while read line; do ...; done < file` | `read "file"`, `then text.lines as lines`, `for each line in lines`. | applet | Whole-file read. For a large or unbounded stream, use `listen`. <!-- feature: read_builtin --> |
| `while read line` from stdin | `listen to stdin` and `whenever a line arrives as message` | supported | Runs the body once per record. |
| `xargs -P 4 ...` / bounded fan-out | `parallel for each item in items at most 4 as results` | supported | Body takes one `run` command with no `as`, status, result, cache, retry or `and discard stderr`. |
| `break`, `continue` | `break`, `continue` | supported | Valid only inside a loop. |
| `while true; do ...; sleep 5; done` | `every 5 seconds` | supported | A persistent service with a monotonic interval. |
| cron entry | `on schedule "0 9 * * 1-5"` | supported | Runs on matching local minutes. |
| `sleep 5` | `run "sleep" with arguments [5]` or `run time.sleep` | supported | Direct executable or in-process applet. |

```program
repeat 2 times
  run "printf" with arguments ["tick\n"]
```

```program
use value "running" as state
while state is "running"
  run "printf" with arguments ["done\n"]
  use value "stopped" as state
```

```program
read "input.txt"
then text.lines as lines
for each line in lines
  run "printf" with arguments ["%s\n", line]
```

```program
accept hosts as list of text
parallel for each host in hosts at most 4 as results
  run "ssh" with arguments [host, "uptime"]
then encode results as json
```

```program
listen to stdin
whenever a line arrives as message
  then "cat"
```

```program
every 5 seconds
  run "printf" with arguments ["heartbeat\n"]
```

## Functions and reusable modules

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `f() { ...; }` | `define a program named f` with its own `accept` lines. | supported | Declare it before the root statements. <!-- feature: function_definition --> |
| `f arg` | `run program f with name arg` | supported | Inputs are explicit. There are no ambient variables. |
| `result=$(f arg)` | `run program f with name arg as result` | supported | |
| `return N` | `return VALUE` in a reusable program. | partial | `return` is valid only in a program defined in the same file. |
| Shared helper library (`source lib.sh`) | `# execute-modules: ./catalog` leading comment header | partial | Loads a relative, hash-pinned `.program` module catalog with no `..` traversal or shadowing; see [program modules](program-modules.md). |

```program
# execute-modules: ./catalog
define a program named greet
  accept name as text
  run "printf" with arguments ["hello %s\n", name]
run program greet with name "world"
```

```program
define a program named label
  accept name as text
  run "printf" with arguments ["build: %s\n", name]
  return
run program label with name "app"
```

## Strings and numbers

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `$((a + b))` | `run number.add with left a and right b as sum` | applet | No arithmetic operators in the grammar, on purpose. Operands are JSON numbers. <!-- feature: arithmetic --> |
| `$((a - b))`, `$((a * b))`, `$((a / b))` | `number.subtract`, `number.multiply`, `number.divide` | applet | Division by zero fails. Fractional results use binary64. |
| `((i++))` | `run number.add with left i and right 1 as next_i` | applet | Rebind the result to a new name. |
| `${x#prefix}`, `${x%suffix}` | `text.strip_prefix`, `text.strip_suffix` | applet | Removes one literal matching end. There are no glob patterns. |
| `${x/old/new}` | `text.replace` with `old` and `new` | applet | Replaces every literal occurrence. Use `text.regex_replace` for regex. |
| `${x^^}`, `${x,,}` | `text.upper`, `text.lower` | applet | Unicode default case mapping. |
| `${x:offset:len}` | `run text.substring with text x and start offset and length len as part` | applet | Character-indexed substring slice. |
| `${#x}` | `run text.length with text x and unit "bytes" as len` | applet | Also accepts other length units via `execute applets inspect text.length`. |
| `basename`, `dirname` | `path.basename`, `path.dirname` | applet | String transforms. They do not touch the filesystem. |
| `printf "%s\n" x` | `run "printf" with arguments ["%s\n", x]` | supported | Output follows the platform's `printf`. |
| `x=$(cmd)` then trimming | `run "cmd" ... as x`, then `run text.trim_final_lf with text x as y` | applet | A command's bound output keeps its trailing newline. |

```program
accept name as text
run text.strip_suffix with text name and suffix ".log" as stem
run text.replace with text stem and old "-" and new "_" as safe
run text.upper with text safe as shout
run text.length with text shout and unit "bytes" as byte_len
run text.substring with text shout and start 0 and length 4 as prefix
run "printf" with arguments ["%s len=%s prefix=%s\n", shout, byte_len, prefix]
```

```program
accept a as integer with default 6
accept b as integer with default 7
run number.add with left a and right b as sum
run number.multiply with left a and right b as product
run "printf" with arguments ["sum=%s product=%s\n", sum, product]
```

## Command substitution and temporary files

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `x=$(cmd)` | `run "cmd" with arguments [...] as x` | supported | The binding is the stdout text, including its trailing newline. <!-- feature: command_substitution --> |
| Nested `$(...)` | One binding per command, in statement order. | supported | Execute has no nested expression. |
| `mktemp` | `with temporary file as tmp` | supported | The file is removed when the block ends, even after a failure. |
| `mktemp -d` | `with temporary directory as dir` | supported | Owner-only and removed on exit. |
| `<(cmd)` process substitution | Save each stream to a temporary file, then pass the paths. | missing | There is no FIFO form. See the example below. <!-- feature: process_substitution --> |

```program
run "git" with arguments ["rev-parse", "HEAD"] as head
run text.trim_final_lf with text head as commit
run "printf" with arguments ["%s\n", commit]
```

```program
with temporary file as scratch
  run "printf" with arguments ["draft\n"]
  then save to scratch
  run "cat" with arguments [scratch]
```

```program
with temporary directory as workdir
  run path.join with parts [workdir, "report.txt"] as out_path
  run "printf" with arguments ["ok\n"]
  then save to out_path
  run "cat" with arguments [out_path]
```

```program
with temporary file as left
  with temporary file as right
    run "sort" with arguments ["a"]
    then save to left
    run "sort" with arguments ["b"]
    then save to right
    run "diff" with arguments [left, right]
```

## Redirection and pipes

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `cmd1 \| cmd2` | `run "cmd1" ...`, then `pipe to "cmd2" ...` | supported | Both stages run at once, connected by an OS pipe. <!-- feature: pipeline --> |
| `cmd1 \| cmd2` where `cmd2` needs the text | `then "cmd2" ...` | supported | `then` waits for success and passes complete output as stdin. |
| `cmd > file` | `then save to "file"` | supported | Atomically replaces the file with the pipeline value. <!-- feature: redirection --> |
| `cmd >> file` | `then append to "file"` | supported | |
| `cmd 2> file` | `and stderr to "file"` | supported | |
| `cmd 2>/dev/null` | `and discard stderr` | supported | Direct executables only. |
| `cmd 2>&1` | `and stderr merged` | supported | Captured in memory, up to 64 MiB. |
| `cmd >&2` | `and stdout to stderr` | supported | |
| `cmd < file` | `and stdin from "file"` | supported | |
| `cmd <<< "text"` | `use value "text"`, then the command. | supported | |
| `cat <<EOF` with a quoted body | `use value """`, body, `"""`, then the command. | partial | The body is literal. Values that Bash would expand must be bound separately. <!-- feature: heredoc --> |
| `exec 3>file` and numbered descriptors | None. | missing | Use `stderr` and `stdout` suffixes instead. |
| `PIPESTATUS` | None. | missing | Each stage's status is not bound. |

```program
run "printf" with arguments ["a\nb\n"]
pipe to "wc" with arguments ["-l"]
```

```program
run "printf" with arguments ["hello\n"]
then save to "out.txt"
run "printf" with arguments ["again\n"]
then append to "out.txt"
run "tool" with arguments ["-v"] and stderr to "err.log"
run "tool" with arguments ["-q"] and discard stderr
run "wc" with arguments ["-l"] and stdin from "input.txt"
```

```program
use value """
server {
  listen 8080;
}
"""
then "tee" with arguments ["server.conf"]
```

```program
run "sed" with arguments ["s/old/new/", "config.txt"]
then save to "config.txt"
```

## Structured data and configuration formats

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `jq '.name'` / `jq` edits | `json.parse`, `json.get`, `json.set`, `json.has`, `json.keys`, `json.values`, `json.entries`, `json.merge`, `json.delete`, `json.filter`, `json.map`, `json.stringify` | applet | In-process JSON handling. Call `jq` directly for arbitrary jq queries. |
| Line-delimited JSON (`jq -c`) | `jsonl.parse`, `jsonl.stringify` | applet | Converts between NDJSON text and JSON arrays. |
| `awk -F'\t'` / `cut -f` | `tsv.parse`, `tsv.stringify` | applet | Header-aware table conversion. |
| CSV parsing/formatting | `csv.parse`, `csv.stringify` | applet | RFC 4180 quoting and headers. See [csv.md](csv.md). |
| TOML configs (`Cargo.toml`, `starship.toml`) | `toml.parse`, `toml.stringify` | applet | Preserves typed values. |
| YAML configs | `yaml.parse`, `yaml.stringify` | applet | Round-trips structured mappings and lists. |
| INI configs | `ini.parse`, `ini.stringify` | applet | Sectioned key/value configuration. |
| JSONC settings (VS Code, Cursor) | `jsonc.edit_content`, `jsonc.set`, `jsonc.remove` | applet | Edits root keys while preserving comments and trailing commas; `jsonc.set`/`remove` use CAS hashes and locks. |
| `.env` / `/etc/os-release` | `env.load`, `env.stringify` | applet | Reads `KEY=VALUE` files as data without executing them as shell code. |
| `sed` / `awk` config edits | `conf.set`, `conf.ensure_block`, `conf.remove_block`, `conf.ensure_line_near`, `conf.remove_matching` | applet | Dialect-aware (`generic`, `ini`, `shell_env`, `hyprlang`, `lua_local`, `limine`, `pam`). |

```program
run jsonl.parse with text "{\"name\":\"Ada\"}\n{\"name\":\"Lin\"}\n" as records
run jsonl.stringify with value records as ndjson
run tsv.parse with text "name\tcity\nAda\tLondon\n" as tsv_table
run tsv.stringify with table tsv_table as tsv_out
run csv.parse with text "name,city\nAda,London\n" as csv_table
run csv.stringify with table csv_table as csv_out
```

```program
run toml.parse with text "name = \"Ada\"\nactive = true" as toml_doc
run toml.stringify with value toml_doc as toml_out
run yaml.parse with text "name: Ada\nactive: true" as yaml_doc
run yaml.stringify with value yaml_doc as yaml_out
run ini.parse with text "port=8080\n[server]\nhost=localhost\n" as ini_doc
run ini.stringify with value ini_doc as ini_out
run jsonc.edit_content with content "{}" and action "set" and key "theme" and value "dark" as jsonc_out
```

```program
read "/etc/os-release"
then env.load as osrelease
take text at "/ID" from osrelease as distro
run env.stringify with value {"DISTRO": distro} as env_text
run "printf" with arguments ["%s\n", env_text]
```

## Working directory

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `cd dir` | `use folder "dir"` | supported | Applies to the statements that follow. |
| `( cd dir && make )` subshell | None. | partial | There is no subshell block. Set the folder before the statements that need it. |
| `pwd` | `run pwd` | supported | |

```program
use folder "build"
run pwd
```

## Processes, jobs, waits and signals

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `cmd &` | `spawn as name` with the command, then `await name` | partial | The job is owned by the run and must be awaited or cancelled before scope exit. <!-- feature: background_job --> |
| `wait $pid` | `await name` | supported | Returns the captured stdout and the status when kept. |
| `kill $pid` for an owned job | `cancel name` | supported | Cancels only that job. |
| `jobs`, `$!`, process ids | `inspect name as state` | supported | The record includes each stage's pid, state and status. |
| `nohup cmd &` | `launch detached "cmd" with arguments [...]` | partial | The run does not wait for or own the child. It produces no pipeline data. |
| `exec cmd` | `hand over to "cmd" with arguments [...]` | partial | Must be the last statement. On Windows the child runs in a job object. <!-- feature: exec_builtin --> |
| `timeout 5 cmd` | `and timeout 5 seconds` | supported | Add `and kill after 1 second` or `with signal INT` for graceful escalation. |
| Retry loop around a command | `and retry up to 3 times with backoff 2 seconds doubling` | supported | Retries only retry-safe commands unless `even if uncertain` is given. |
| `VAR=x cmd` | `and environment {"VAR": "x"}` | supported | |
| `env -u VAR cmd` | `and without environment ["VAR"]` | supported | |
| `pgrep` / `pidof` / `pkill` | `proc.find`, `proc.identity`, `proc.signal`, `proc.wait_exit` | applet | Checks start-time identity before signaling to avoid PID reuse races. |
| `while [ ! -f f ]; do sleep 0.1; done` | `wait.until` | applet | Probes: `file_exists`, `file_readable`, `file_changed`, `socket_exists`, `tcp_port_open`, `process_exited`. |
| `bg`, `fg`, stopped jobs | None. | by design | Jobs have no stop, continue or terminal handoff states. |

```program
spawn as build
  run "make" with arguments ["all"]
  pipe to "tee" with arguments ["build.log"]
await build and keep status as build_status
run "printf" with arguments ["make exit %s\n", build_status]
```

```program
spawn as watcher
  run "sleep" with arguments [60]
inspect watcher as watcher_state
cancel watcher
```

```program
run "curl" with arguments ["-fsS", "https://example.test/health"] and timeout 10 seconds and kill after 2 seconds and retry up to 3 times with backoff 2 seconds doubling
run "tool" with arguments ["--check"] and environment {"LOG_LEVEL": "debug"}
```

```program
run proc.find with name "nginx" as procs
run wait.until with probe "file_exists" and path "/tmp/ready" and interval_ms 100 and timeout_ms 5000 as ready
then encode ready as json
```

```program
launch detached "sleep" with arguments [60]
```

```program
run "printf" with arguments ["preparing\n"]
hand over to "tail" with arguments ["-f", "app.log"]
```

## Traps and cleanup

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `trap cmd EXIT` | `on exit` with an indented body | supported | Runs on normal completion, `exit`, `fail` and error. |
| `trap cmd INT`, `TERM`, `HUP`, `QUIT` | `on interrupt` with an indented body | partial | Covers SIGINT, SIGTERM, SIGQUIT and SIGHUP on Unix, and Ctrl-C on Windows. Other signals have no form. <!-- feature: trap --> |
| `trap '' SIGPIPE` and other ignores | None. | missing | |
| Cleanup after a failing block | `try` / `catch err` / `finally` | supported | The `finally` body runs after a failure in the block. |

```program
on exit
  run "printf" with arguments ["cleanup\n"]
run "printf" with arguments ["working\n"]
```

## System and desktop idioms

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `systemctl status/enable/restart` | `systemd.unit_state`, `systemd.ensure`, `systemd.reload`, `systemd.daemon_reload`, `systemd.try_restart`, `systemd.list_failed`, `systemd.reset_failed`, `systemd.list_timers` | applet | Structured unit state and declarative ensure with `dry_run`. |
| `apt install` / `apt-cache policy` / `dpkg -l` | `apt.ensure`, `apt.policy`, `apt.autoremove`, `dpkg.list` | applet | Debian/Ubuntu package operations with lock handling and simulation support. |
| `snap list` / `snap install` | `snap.list`, `snap.ensure`, `snap.refresh_plan` | applet | Structured snap inventory and desired-state management. |
| `pacman -S` / `paru` / `yay` / `checkupdates` | `pkg.ensure`, `pkg.list`, `pkg.info`, `pkg.owner`, `pkg.upgrade_plan`, `pkg.set_load`, `pkg.sync_set` | applet | Arch package operations with dry-run plans. |
| `busctl` / `dbus-send` / `gdbus` | `dbus.call`, `dbus.wait_name` | applet | Typed session/system bus calls without shell quoting hazards. |
| `gsettings get/set/list/reset` | `gsettings.get`, `gsettings.set`, `gsettings.list`, `gsettings.reset`, `dconf.dump`, `dconf.load`, `gnome.extensions` | applet | Structured GNOME settings management. |
| `hyprctl` / `socat` Hyprland IPC | `hypr.request`, `hypr.events`, `hypr.dispatch`, `hypr.monitors`, `hypr.workspaces` | applet | Direct Hyprland socket communication. |
| `curl` / `wget` HTTP requests | `http.get`, `http.download`, `http.request` | applet | Bounded sizes, redirects, retries, SSRF checks, and optional SHA-256 verification. |
| `systemd-inhibit` | `inhibit.acquire`, `inhibit.list`, `inhibit.release` | applet | Prevents sleep or idle while long updates run. |
| `uwsm app --` / launching desktop apps | `app.launch`, `app.list`, `app.stop` | applet | Launches desktop units with explicit argv and unit names. |
| `sudo -v` / `sudo -k` / credential checks | `sudo.status`, `sudo.authorize`, `sudo.revoke`, `sudo.withhold` | applet | Explicit privilege lifecycle without implicit prompts. |
| Marker files (`touch ~/.state/flag`, `rm`, `cat`) | `state.flag_set`, `state.flag_clear`, `state.flag_is_set`, `state.flag_list`, `state.toggle`, `state.value_load`, `state.value_store`, `state.delete`, `state.debounce` | applet | Namespaced state flags, values, toggles, and debounce timers. |
| `logger` / `journalctl` | `log.emit`, `log.query` | applet | Structured logging and journal queries. |
| `sha256sum` | `hash.sha256`, `hash.sha512`, `hash.hmac_sha256` | applet | In-process hashing. |
| `mkdir -p`, `ln -sf`, `grep -qxF ... >> f` | `fs.ensure_dir`, `fs.ensure_line`, `fs.ensure_symlink`, `fs.write_atomic`, `fs.transaction` | applet | Idempotent filesystem primitives with optional CAS and journaling. |

```program
run systemd.unit_state with unit "nginx.service" and scope "user" and dry_run true as unit_info
run apt.ensure with packages ["curl", "git"] and dry_run true as apt_plan
run snap.list as snaps
run pkg.ensure with present ["git", "curl"] as pkg_plan
run sudo.status as sudo_info
```

```program
run dbus.call with bus "session" and destination "org.freedesktop.Notifications" and path "/org/freedesktop/Notifications" and interface "org.freedesktop.Notifications" and method "GetServerInformation" and dry_run true as dbus_info
run gsettings.get with schema "org.gnome.desktop.interface" and key "color-scheme" and dry_run true as scheme
run hypr.request with verb "monitors" and json true and dry_run true as monitors
run http.get with url "https://api.example.test/status" and dry_run true as reply
```

```program
run inhibit.acquire with what ["sleep", "idle"] and who "execute" and why "update running" and mode "block" and dry_run true as guard
take text at "/id" from guard as guard_id
run app.launch with argv ["spotify"] and unit_name "app-spotify-1" and dry_run true as app_info
run state.flag_set with name "maintenance" as flag_state
run inhibit.release with id guard_id and dry_run true as released
```

## Sourcing, eval, locks and privilege

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| `source file`, `. file` | `run program file "file" with name value as result` | partial | Runs in process with explicit inputs. Shell variables do not cross the boundary. <!-- feature: source --> |
| `source /etc/os-release` | `read "/etc/os-release"`, `then env.load as osrelease`, `take text at "/ID" from osrelease as distro` | applet | `env.load` reads `KEY=VALUE` files without running them. |
| `eval` | None. | missing | Write the command as a program. <!-- feature: eval --> |
| `flock file cmd` | `execute run FILE --single-instance LOCK`, or `lock.try` / `lock.acquire` / `lock.release` | partial | `--single-instance` guards the whole run; `lock.*` applets guard a section. |
| `sudo cmd` | `run "sudo" with arguments ["-n", ...] and keep status as rc` | partial | Privileged steps are flagged. A capability policy with `deny_privileged` refuses them. Closed stdin means a password prompt cannot be answered. |
| Capability & effect manifest (`sudo`, `systemctl`, `apt`, `pacman`) | Declare effects and capabilities in the applet manifest and run with `--capability-policy`. | supported | Policy checks run before effects start. <!-- feature: privileged_command --> |

```text
accept theme as text with default "light"
run program file "config/fonts.program" with theme theme as fonts
```

The file form loads the named `.program` file while the caller is parsed, so it needs that file to
exist. It is shown as text here and is not part of the parse test.

```program
run "sudo" with arguments ["-n", "systemctl", "is-active", "nginx"] and keep status as active
if active is 0
  run "printf" with arguments ["nginx is running\n"]
```

```program
accept token as text from secret prompt "API token: "
```

## Sourced shell boundaries

Execute programs always run as child processes and never mutate a parent shell's environment
variables, options, aliases, functions, completion tables, or working directory. Keep the following
intentionally in `.bashrc` or interactive shell functions:

- Aliases (`ls`, `eza`, `ff`, `git` shortcuts) and `shopt` / `set +h` history options
- Readline bindings (`inputrc`), completion handlers (`complete -F`), and prompt hooks (`PS0`, `PROMPT_COMMAND`)
- Directory-changing helpers that must `cd` the caller shell (`zd`, `..`, `ga`, `gd`)
- Lazy shell init caches (`mise`, `starship`, `zoxide`) that `eval` shell code into the live session

When a finite program computes environment variables for a shell or service manager, declare
`produce json` emitting a flat object of text values and export it via `execute env` (the reverse
direction of `env.load`):

```bash
eval "$(execute env locale.program --format bash)"
```

See the [sourced shell integration contract](sourced-shell.md) for the full format table
(`sh`, `bash`, `zsh`, `fish`, `systemd`, `systemd-env-file`, `dotenv`, `json`), quoting and
injection-resistance rules, and the file-by-file Omarchy `default/bash/*` classification.

## Idioms without a form

These idioms are absent by design or not yet implemented. The Execute route is in the notes.

| Bash idiom | Execute form | Status | Notes |
| --- | --- | --- | --- |
| Arithmetic in expressions | `number.*` applets | applet | Listed above. |
| `select` menus | None. | missing | Use `menu.gum_choose`, `menu.fuzzel`, or `menu.walker` for interactive picking. |
| Associative arrays with computed keys | JSON objects via `record.*` / `json.*` | applet | Listed above. Bash `declare -A` syntax remains `missing`. |
| Coprocesses (`coproc`) | `listen` or stream forms | missing | <!-- feature: coproc --> |
| Process substitution as FIFOs | Temporary files | partial | Listed above. |

## Walkthroughs

These three before/after pairs come from the pinned Omarchy rewrite fixtures under
`tests/fixtures/omarchy-rewrites/` and `examples/omarchy-rewrites/`.

| Script | Bash lines (total / non-comment) | Execute lines (total / non-comment) | Why the count shifts |
| --- | --- | --- | --- |
| `omarchy-theme-current` | 12 / 6 | 11 / 8 | Explicit `HOME` input and `and keep status` replace implicit `$HOME` and `[[ -f ]]`. |
| `omarchy-update-analyze-logs` | 13 / 7 | 11 / 7 | Same length; explicit input default replaces hardcoded path. |
| `omarchy-webapp-remove` | 61 / 43 | 75 / 67 | Typed JSON/list checks, `path.*` applets, and explicit fallback bindings replace Bash arrays and parameter expansion. |
| `omarchy-audio-output-volume` | 86 / 63 | 191 / 175 | Same-file helper programs, explicit integer parsing, one-sided clamps, and `fs.snapshot` + `fs.write_atomic` debounce CAS replace Bash arithmetic and raw `/tmp` writes. |
| `omarchy-theme-set-vscode` | full upstream + license | 382 / 358 | Structural JSONC edits, CAS conflict handling, transaction journals, and symlink-safe cleanup replace ad-hoc regex/`sed` mutations. |

### Small: `omarchy-theme-current`

Before (`tests/fixtures/omarchy-rewrites/02-theme-current/upstream.sh`, 12 total / 6 non-comment lines):

```bash
THEME_NAME_PATH="$HOME/.local/state/omarchy/current/theme.name"
if [[ -f $THEME_NAME_PATH ]]; then
  sed -E 's/(^|-)([a-z])/\1\u\2/g; s/-/ /g' "$THEME_NAME_PATH"
else
  echo "Unknown"
fi
```

After (`examples/omarchy-rewrites/02-theme-current.program`, 11 total / 8 non-comment lines):

```program
accept home as text from public environment "HOME" with default ""
accept arguments as list of text from arguments
run "printf" with arguments ["%s/.local/state/omarchy/current/theme.name", home] as theme_path
run "test" with arguments ["-f", theme_path] and keep status as theme_status
if theme_status is 0
  run "sed" with arguments ["-E", "s/(^|-)([a-z])/\\1\\u\\2/g; s/-/ /g", theme_path]
otherwise
  run "printf" with arguments ["%s\n", "Unknown"]
```

### Small-medium: `omarchy-update-analyze-logs`

Before (`tests/fixtures/omarchy-rewrites/03-update-analyze-logs/upstream.sh`, 13 total / 7 non-comment lines):

```bash
update_log="/tmp/omarchy-update.log"
if grep -q "Updating linux initcpios" "$update_log"; then
  if ! grep -q "Initcpio image generation successful" "$update_log"; then
    echo -e '\e[31mError: Initramfs generation may have failed. Review logs before restart.\e[0m'
    echo
  fi
fi
```

After (`examples/omarchy-rewrites/03-update-analyze-logs.program`, 11 total / 7 non-comment lines):

```program
accept update_log as text with default "/tmp/omarchy-update.log"
accept ignored_arguments as list of text from arguments
run "grep" with arguments ["-q", "Updating linux initcpios", update_log] and keep status as update_seen
if update_seen is 0
  run "grep" with arguments ["-q", "Initcpio image generation successful", update_log] and keep status as generation_ok
  if generation_ok is not 0
    run "printf" with arguments ["\u001b[31mError: Initramfs generation may have failed. Review logs before restart.\u001b[0m\n\n"]
```

### Larger: `omarchy-webapp-remove`

Before (`tests/fixtures/omarchy-rewrites/08-webapp-remove/upstream.sh`, 61 total / 43 non-comment lines):

```bash
set -e
DESKTOP_DIR="$HOME/.local/share/applications/"
ICON_DIR="$HOME/.local/share/icons/hicolor/256x256/apps"
OLD_ICON_DIR="$HOME/.local/share/applications/icons"
WEB_APP_PATHS=()
while IFS= read -r -d '' file; do
  if grep -q '^Exec=.*\(omarchy-launch-webapp\|omarchy-webapp-handler\).*' "$file"; then
    WEB_APPS+=("$(basename "${file%.desktop}")")
    WEB_APP_PATHS+=("$file")
  fi
done < <(find "$DESKTOP_DIR" -name '*.desktop' -print0 2>/dev/null)
# ... menu selection, icon slug normalization, rm -f, optional notification ...
update-desktop-database "$DESKTOP_DIR" &>/dev/null
```

After (key excerpt from `examples/omarchy-rewrites/08-webapp-remove.program`, 75 total / 67 non-comment lines):

```program
accept home as text from public environment "HOME"
accept arguments as list of text from arguments
accept notify as text from environment "OMARCHY_REMOVE_NOTIFY" with default "true"
run "printf" with arguments ["%s/.local/share/applications/", home] as desktop_dir
run "test" with arguments ["-d", desktop_dir] and keep status as directory_status
if directory_status is 0
  run "find" with arguments [desktop_dir, "-name", "*.desktop", "-exec", "grep", "-q", "^Exec=.*\\(omarchy-launch-webapp\\|omarchy-webapp-handler\\).*", "{}", ";", "-print0"]
  pipe to "jq" with arguments ["-Rs", "split(\"\\u0000\") | map(select(length > 0))"]
otherwise
  run "printf" with arguments ["[]"]
then parse json as paths_json
take list of text at "" from paths_json as paths
if notify is not "false"
  run "omarchy-notification-send" with arguments ["-g", "icon", "Web app removed", "demo"]
run "update-desktop-database" with arguments [desktop_dir] as database_output and discard stderr
```

Small scripts are roughly the same length as Bash. Larger scripts grow where Bash hides control
flow and error policy inside implicit subshells, globbing, and parameter expansion, while Execute
makes inputs, failures, JSON parsing, and atomic state updates explicit.
