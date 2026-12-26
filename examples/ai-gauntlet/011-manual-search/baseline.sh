#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/011-manual-search.program.
#
# Maps a natural-language ls flag request to a snippet ID using keyword rules.
# Prints exactly one of:
#   all | long | unknown | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the request as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

case "$line" in
  *hidden*|*dotfiles*|*"starting with ."*|*"-a"*)
    printf '%s\n' all ;;
  *"long listing"*|*permissions*|*"file size"*|*"-l"*)
    printf '%s\n' long ;;
  *"no match"*|*"not in"*)
    printf '%s\n' unknown ;;
  *)
    printf '%s\n' abstain ;;
esac
