#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/005-config-risk.program.
#
# Screens a proposed config change for risky keywords versus reversible editor
# formatting settings. Prints exactly one of:
#   safe_formatting | needs_review | abstain
# "abstain" means no rule matched; a human or a model would have to decide.
# Input: the change description as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

case "$line" in
  *chmod*|*sudo*|*permission*|*delete*|*rm\ -rf*|*firewall*|*network*|*0.0.0.0*|*token*|*secret*)
    printf '%s\n' needs_review ;;
  *format_on_save*|*indent*|*tab_size*|*line_width*|*prettier*|*trailing\ whitespace*)
    printf '%s\n' safe_formatting ;;
  *)
    printf '%s\n' abstain ;;
esac
