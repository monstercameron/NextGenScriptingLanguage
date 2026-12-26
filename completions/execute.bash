# bash completion for execute
_execute_program_file() {
    local i word skip=0
    for ((i = 1; i < COMP_CWORD; i++)); do
        word="${COMP_WORDS[i]}"
        if ((skip)); then
            skip=0
            continue
        fi
        case "$word" in
            --) break ;;
            check|explain|inspect|run|resume|help) continue ;;
            --input|--manifest-dir|--manifest-catalog|--capability-policy|--data-flow-policy|--cache-dir|--checkpoint|--from-record|--answers|--record|--confirm|--confirm-report|--model-budget|--model-fixtures|--execution-mode|--allow|--format|--explain|--explain-version|--single-instance|--break-at|--max-output-bytes|--max-loop-iterations|--max-runs|--missed-ticks|--max-catch-up|--calendar-dedup|--command-timeout-ms|--drain-timeout-ms|--total-timeout-ms|--kill-grace-ms|--max-record-bytes|--to|--out)
                skip=1 ;;
            -*) continue ;;
            *)
                if [[ -f "$word" ]]; then
                    printf '%s\n' "$word"
                    return 0
                fi ;;
        esac
    done
    return 1
}

_execute_query_inputs() {
    local prog="$1" mode="$2" target="${3-}"
    command -v execute >/dev/null 2>&1 || return 1
    command -v python3 >/dev/null 2>&1 || return 1
    [[ -f "$prog" ]] || return 1
    execute help --json "$prog" 2>/dev/null | python3 -c '
import json, sys
mode = sys.argv[1]
target = sys.argv[2] if len(sys.argv) > 2 else ""
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(1)
inputs = data.get("inputs") or []
if mode == "names":
    for item in inputs:
        name = item.get("name")
        if name:
            print(name + "=")
elif mode == "type":
    for item in inputs:
        if item.get("name") == target:
            print(item.get("type") or "")
            break
elif mode == "spellings":
    for item in inputs:
        spelling = item.get("spelling") or ""
        for part in spelling.split(","):
            tok = part.strip().split()[0] if part.strip() else ""
            if tok.startswith("-"):
                print(tok)
elif mode == "option-type":
    for item in inputs:
        spelling = item.get("spelling") or ""
        for part in spelling.split(","):
            tok = part.strip().split()[0] if part.strip() else ""
            if tok == target:
                print(item.get("type") or "")
                sys.exit(0)
' "$mode" "$target" 2>/dev/null
}

_execute() {
    local cur prev commands options command after_dd=0 i prog kind name val candidate
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    commands="check explain inspect run resume test run-parts show-run replay repl repair compile checkpoint help attach dap daemon applets modules service live model lsp"
    command="${COMP_WORDS[1]}"

    for ((i = 1; i < COMP_CWORD; i++)); do
        if [[ "${COMP_WORDS[i]}" == "--" ]]; then
            after_dd=1
            break
        fi
    done

    if ((after_dd)); then
        if prog="$(_execute_program_file)"; then
            if [[ "$cur" == -* ]]; then
                mapfile -t COMPREPLY < <(compgen -W "$(_execute_query_inputs "$prog" spellings) --help -h" -- "$cur")
                return 0
            fi
            kind="$(_execute_query_inputs "$prog" option-type "$prev")"
            case "$kind" in
                directory)
                    compopt -o filenames
                    mapfile -t COMPREPLY < <(compgen -d -- "$cur")
                    return 0 ;;
                file|path)
                    compopt -o filenames
                    mapfile -t COMPREPLY < <(compgen -f -- "$cur")
                    return 0 ;;
                boolean)
                    return 0 ;;
            esac
        fi
        compopt -o filenames
        mapfile -t COMPREPLY < <(compgen -f -- "$cur")
        return 0
    fi

    options="--help -h"
    case "$command" in
        check) options="--json --json=compact --explain --deny-warnings --resolve --fix --input --manifest-dir --manifest-catalog --execution-mode --capability-policy --data-flow-policy --format --help -h" ;;
        explain) options="--json --explain-version --input --manifest-dir --manifest-catalog --execution-mode --capability-policy --data-flow-policy --allow --policy-header --format --help -h" ;;
        inspect) options="--input --manifest-dir --manifest-catalog --execution-mode --capability-policy --data-flow-policy --help -h" ;;
        resume) options="--input --manifest-dir --manifest-catalog --execution-mode --capability-policy --data-flow-policy --cache-dir --checkpoint --from-record --retry-uncertain --model-budget --model-fixtures --trace --max-output-bytes --max-loop-iterations --command-timeout-ms --total-timeout-ms --kill-grace-ms --max-record-bytes --help -h" ;;
        test) options="--answers --json --help -h" ;;
        run-parts) options="--once --continue --json --manifest-dir --help -h" ;;
        compile) options="--to --out --manifest-dir --manifest-catalog --help -h" ;;
        help) options="--json --format --help -h" ;;
        *) options="--input --manifest-dir --manifest-catalog --execution-mode --capability-policy --data-flow-policy --cache-dir --checkpoint --answers --record --what-if --confirm --confirm-report --model-budget --model-fixtures --single-instance --control --break-at --daemon --json-errors --explain-version --headless --once --init --trace --max-output-bytes --max-loop-iterations --max-runs --missed-ticks --max-catch-up --calendar-dedup --command-timeout-ms --drain-timeout-ms --total-timeout-ms --kill-grace-ms --max-record-bytes --help -h" ;;
    esac
    case "$prev" in
        --manifest-dir|--cache-dir|--checkpoint|--from-record|--record|--model-fixtures)
            compopt -o filenames
            mapfile -t COMPREPLY < <(compgen -d -- "$cur")
            return 0 ;;
        --manifest-catalog|--capability-policy|--data-flow-policy|--answers|--single-instance|--confirm-report|--out)
            compopt -o filenames
            mapfile -t COMPREPLY < <(compgen -f -- "$cur")
            return 0 ;;
        --confirm|--model-budget|--break-at)
            return 0 ;;
        --format)
            if [[ "$command" == "help" ]]; then
                mapfile -t COMPREPLY < <(compgen -W "omarchy-metadata" -- "$cur")
            else
                mapfile -t COMPREPLY < <(compgen -W "github json" -- "$cur")
            fi
            return 0 ;;
        --execution-mode)
            mapfile -t COMPREPLY < <(compgen -W "trusted untrusted" -- "$cur")
            return 0 ;;
        --explain-version)
            mapfile -t COMPREPLY < <(compgen -W "1 2" -- "$cur")
            return 0 ;;
        --missed-ticks)
            mapfile -t COMPREPLY < <(compgen -W "skip coalesce catch-up" -- "$cur")
            return 0 ;;
        --calendar-dedup)
            mapfile -t COMPREPLY < <(compgen -W "instant local" -- "$cur")
            return 0 ;;
        --input)
            if prog="$(_execute_program_file)"; then
                if [[ "$cur" == *=* ]]; then
                    name="${cur%%=*}"
                    val="${cur#*=}"
                    kind="$(_execute_query_inputs "$prog" type "$name")"
                    COMPREPLY=()
                    case "$kind" in
                        directory)
                            compopt -o filenames -o nospace
                            while IFS= read -r candidate; do
                                [[ -n "$candidate" ]] && COMPREPLY+=("${name}=${candidate}")
                            done < <(compgen -d -- "$val")
                            return 0 ;;
                        file|path)
                            compopt -o filenames
                            while IFS= read -r candidate; do
                                [[ -n "$candidate" ]] && COMPREPLY+=("${name}=${candidate}")
                            done < <(compgen -f -- "$val")
                            return 0 ;;
                        boolean)
                            while IFS= read -r candidate; do
                                [[ -n "$candidate" ]] && COMPREPLY+=("${name}=${candidate}")
                            done < <(compgen -W "true false" -- "$val")
                            return 0 ;;
                    esac
                else
                    compopt -o nospace
                    mapfile -t COMPREPLY < <(compgen -W "$(_execute_query_inputs "$prog" names)" -- "$cur")
                    return 0
                fi
            fi
            return 0 ;;
    esac
    if [[ $COMP_CWORD -eq 1 ]]; then
        compopt -o filenames
        mapfile -t COMPREPLY < <(compgen -W "$commands --help -h --version -V" -- "$cur")
        while IFS= read -r candidate; do COMPREPLY+=("$candidate"); done < <(compgen -f -- "$cur")
    elif [[ "$cur" == -* ]]; then
        mapfile -t COMPREPLY < <(compgen -W "$options" -- "$cur")
    else
        compopt -o filenames
        mapfile -t COMPREPLY < <(compgen -f -- "$cur")
    fi
    return 0
}
complete -F _execute execute
