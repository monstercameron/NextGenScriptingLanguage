# fish completion for execute
function __execute_program_file
    set -l tokens (commandline -opc)
    set -l skip 0
    for i in (seq 2 (count $tokens))
        set -l word $tokens[$i]
        if test $skip -eq 1
            set skip 0
            continue
        end
        switch $word
            case --
                break
            case check explain inspect run resume help
                continue
            case --input --manifest-dir --manifest-catalog --capability-policy --data-flow-policy --cache-dir --checkpoint --from-record --answers --record --confirm --confirm-report --model-budget --model-fixtures --execution-mode --allow --format --explain --explain-version --single-instance --break-at --max-output-bytes --max-loop-iterations --max-runs --missed-ticks --max-catch-up --calendar-dedup --command-timeout-ms --drain-timeout-ms --total-timeout-ms --kill-grace-ms --max-record-bytes --to --out
                set skip 1
            case '-*'
                continue
            case '*'
                if test -f "$word"
                    echo "$word"
                    return 0
                end
        end
    end
    return 1
end

function __execute_complete_input
    set -l prog (__execute_program_file)
    or return 1
    command -q execute; or return 1
    command -q python3; or return 1
    set -l cur (commandline -ct)
    if string match -q '*=*' -- "$cur"
        set -l name (string split -m 1 '=' -- "$cur")[1]
        set -l val (string split -m 1 '=' -- "$cur")[2]
        set -l kind (execute help --json "$prog" 2>/dev/null | python3 -c '
import json, sys
target = sys.argv[1]
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(1)
for item in data.get("inputs") or []:
    if item.get("name") == target:
        print(item.get("type") or "")
        break
' "$name" 2>/dev/null)
        switch "$kind"
            case directory
                for entry in (__fish_complete_directories "$val")
                    printf '%s=%s\n' "$name" "$entry"
                end
            case file path
                for entry in (__fish_complete_path "$val")
                    printf '%s=%s\n' "$name" "$entry"
                end
            case boolean
                printf '%s=true\n%s=false\n' "$name" "$name"
        end
    else
        execute help --json "$prog" 2>/dev/null | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(1)
for item in data.get("inputs") or []:
    name = item.get("name")
    desc = (item.get("description") or item.get("type") or "").replace("\t", " ")
    if name:
        print(name + "=\t" + desc)
' 2>/dev/null
    end
end

complete -c execute -n '__fish_use_subcommand' -a 'check explain inspect run resume test run-parts show-run replay repl repair compile checkpoint help attach dap daemon applets modules service live model lsp'
complete -c execute -n '__fish_use_subcommand' -F
complete -c execute -l input -r -f -a '(__execute_complete_input)' -d 'Supply a declared program input'
complete -c execute -l json -d 'Structured result for check, explain, and help'
complete -c execute -l explain -r -d 'Explain a diagnostic code'
complete -c execute -l deny-warnings -d 'Treat warnings as errors in check'
complete -c execute -l resolve -d 'Resolve inputs during check'
complete -c execute -l fix -d 'Apply safe fixes during check'
complete -c execute -l explain-version -r -f -a '1 2' -d 'Explain schema version'
complete -c execute -l manifest-dir -r -f -a '(__fish_complete_directories)' -d 'Applet manifest directory'
complete -c execute -l manifest-catalog -r -F -d 'Packed manifest catalog'
complete -c execute -l execution-mode -r -f -a 'trusted untrusted' -d 'Execution trust mode'
complete -c execute -l capability-policy -r -F -d 'Versioned applet policy'
complete -c execute -l data-flow-policy -r -F -d 'Origin and persistence grants'
complete -c execute -l cache-dir -r -f -a '(__fish_complete_directories)' -d 'Cache directory'
complete -c execute -l checkpoint -r -f -a '(__fish_complete_directories)' -d 'Durable checkpoint directory'
complete -c execute -l from-record -r -f -a '(__fish_complete_directories)' -d 'Replay a record prefix on resume'
complete -c execute -l retry-uncertain -d 'Retry an uncertain invocation'
complete -c execute -l answers -r -F -d 'Test answer file'
complete -c execute -l record -r -f -a '(__fish_complete_directories)' -d 'Record a run'
complete -c execute -l what-if -d 'Print the plan without running'
complete -c execute -l confirm -r -f -d 'Confirm plan fingerprint'
complete -c execute -l confirm-report -r -F -d 'What-if report file'
complete -c execute -l model-budget -r -f -d 'Model usage budget'
complete -c execute -l model-fixtures -r -f -a '(__fish_complete_directories)' -d 'Model fixtures directory'
complete -c execute -l allow -r -d 'Grant a capability'
complete -c execute -l policy-header -d 'Include capability policy header in explain output'
complete -c execute -n 'not __fish_seen_subcommand_from help' -l format -r -f -a 'github json' -d 'Output format'
complete -c execute -n '__fish_seen_subcommand_from help' -l format -r -f -a 'omarchy-metadata' -d 'Output format'
complete -c execute -l to -r -d 'Compile target'
complete -c execute -l out -r -F -d 'Compile output file'
complete -c execute -l single-instance -r -F -d 'Prevent concurrent runs'
complete -c execute -l control -d 'Enable live control socket'
complete -c execute -l break-at -r -d 'Pause at source line'
complete -c execute -l daemon -d 'Forward through daemon'
complete -c execute -l json-errors -d 'Structured error on stderr'
complete -c execute -l version -s V -d 'Show version'
complete -c execute -l headless -d 'Run UI once'
complete -c execute -l once -d 'Run one activation'
complete -c execute -l init -d 'Supervise as PID 1'
complete -c execute -l trace -d 'Print execution details to stderr'
complete -c execute -l max-output-bytes -r -d 'Maximum captured output'
complete -c execute -l max-loop-iterations -r -d 'Maximum iterations per loop'
complete -c execute -l max-runs -r -d 'Maximum trigger runs'
complete -c execute -l missed-ticks -r -f -a 'skip coalesce catch-up' -d 'Trigger backlog policy'
complete -c execute -l max-catch-up -r -d 'Catch-up run bound'
complete -c execute -l calendar-dedup -r -f -a 'instant local' -d 'Calendar fold policy'
complete -c execute -l command-timeout-ms -r -d 'Native pipeline lifetime'
complete -c execute -l total-timeout-ms -r -d 'Workflow lifetime'
complete -c execute -l drain-timeout-ms -r -d 'Interrupt drain budget'
complete -c execute -l kill-grace-ms -r -d 'Polite kill grace'
complete -c execute -l max-record-bytes -r -d 'Listener record limit'
complete -c execute -l help -s h -d 'Show help'
