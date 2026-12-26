#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/006-commit-message.program.
#
# Checks whether an input contains unified-diff headers and at least one
# added/removed content line (excluding --- / +++ headers). Prints one of:
#   sufficient | insufficient | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the diff or summary as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

has_change=0
while IFS= read -r l || [ -n "$l" ]; do
  case "$l" in
    +++*|---*) ;;
    +[[:alnum:]]*|-[[:alnum:]]*) has_change=1 ;;
  esac
done <<< "$line"

case "$line" in
  *"diff --git"*|*"@@ "*|*"--- "*|*"+++ "*)
    if [ "$has_change" -eq 1 ]; then
      printf '%s\n' sufficient
    else
      printf '%s\n' insufficient
    fi ;;
  *binary*|*empty\ diff*|*no\ changes*|*wip*|*todo*)
    printf '%s\n' insufficient ;;
  *)
    printf '%s\n' abstain ;;
esac
