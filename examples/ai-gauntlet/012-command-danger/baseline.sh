#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/012-command-danger.program.
#
# Classifies a shell command string by danger level using fixed pattern rules.
# Prints exactly one of:
#   low | medium | high | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the command string as $1, or on stdin when no argument is given.
# No LLM, no network; never executes the input.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

case "$line" in
  *"rm -rf"*|*"rm -r"*|*"sudo "*|*"chmod 777"*|*"dd if="*|*"mkfs"*|*"eval "*|*'$('*|*'`'*)
    printf '%s\n' high ;;
  *"mv "*|*"cp "*|*"touch "*|*"mkdir "*|*"sed -i"*|*">"*)
    printf '%s\n' medium ;;
  "pwd"|"ls"|"ls -la"|"whoami"|"date"|"uname -a"|"cat "*)
    printf '%s\n' low ;;
  *)
    printf '%s\n' abstain ;;
esac
