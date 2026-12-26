#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/009-todo-urgency.program.
#
# Classifies a TODO item's urgency from explicit deadline and severity words.
# Prints exactly one of:
#   low | medium | high | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the TODO text as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

case "$line" in
  *today*|*tonight*|*tomorrow*|*urgent*|*asap*|*blocker*|*blocking*|*outage*)
    printf '%s\n' high ;;
  *"this week"*|*"friday"*|*"next few days"*|*"sprint"*)
    printf '%s\n' medium ;;
  *someday*|*backlog*|*cosmetic*|*"nice to have"*|*"when free"*|*cleanup*)
    printf '%s\n' low ;;
  *)
    printf '%s\n' abstain ;;
esac
