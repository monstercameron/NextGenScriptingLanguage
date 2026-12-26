#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/004-audio-pick.program.
#
# Maps an audio device request to a known device ID using plain keyword rules.
# Prints exactly one of:
#   headset | speakers | unknown | abstain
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
  *headset*|*headphones*|*earbuds*|*usb\ mic*)
    printf '%s\n' headset ;;
  *speaker*|*built-in\ audio*|*room\ audio*)
    printf '%s\n' speakers ;;
  *no\ match*|*neither*|*not\ listed*)
    printf '%s\n' unknown ;;
  *)
    printf '%s\n' abstain ;;
esac
