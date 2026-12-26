#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/007-stderr-explain.program.
#
# Checks whether saved stderr names a recognized concrete failure or only a
# vague error phrase. Prints exactly one of:
#   explainable | insufficient | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the stderr snippet as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

case "$line" in
  *"permission denied"*|*"no such file or directory"*|*"command not found"*|*"connection refused"*|*"address already in use"*)
    printf '%s\n' explainable ;;
  *"unknown error"*|*"failed"*|*"something went wrong"*|*"exit status 1"*)
    printf '%s\n' insufficient ;;
  *)
    printf '%s\n' abstain ;;
esac
