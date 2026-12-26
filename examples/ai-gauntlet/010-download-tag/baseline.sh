#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/010-download-tag.program.
#
# Tags a downloaded file excerpt by content keywords. Prints exactly one of:
#   invoice | notes | source | unknown | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the excerpt as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

case "$line" in
  *invoice*|*"amount due"*|*"net 30"*|*"tax total"*|*"subtotal"*)
    printf '%s\n' invoice ;;
  *"meeting notes"*|*"action items"*|*attendees*|*agenda*|*minutes*)
    printf '%s\n' notes ;;
  *"def "*|*"function "*|*"import "*|*"fn "*|*"#include"*)
    printf '%s\n' source ;;
  *)
    printf '%s\n' abstain ;;
esac
