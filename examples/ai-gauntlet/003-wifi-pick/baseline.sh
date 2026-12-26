#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/003-wifi-pick.program.
#
# Maps a Wi-Fi request to a known network ID using plain keyword rules.
# Prints exactly one of:
#   home | guest | unknown | abstain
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
  *home*|*private\ wifi*|*private\ network*|*wpa\ network*)
    printf '%s\n' home ;;
  *guest*|*visitor*|*public\ hotspot*)
    printf '%s\n' guest ;;
  *no\ match*|*none\ of*|*neither*)
    printf '%s\n' unknown ;;
  *)
    printf '%s\n' abstain ;;
esac
