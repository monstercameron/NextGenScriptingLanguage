#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/002-receipt-json.program.
#
# Checks whether a receipt snippet explicitly contains a customer label,
# ISO date, decimal amount, and USD currency marker. Prints exactly one of:
#   extractable | insufficient | abstain
# "abstain" means the pattern rules cannot decide; a human or model is needed.
# Input: the snippet as $1, or on stdin when no argument is given.
# No LLM, no network.

shopt -s nocasematch

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

re_incomplete='missing|incomplete|tbd|illegible|blurry|unreadable|no receipt'
re_date='[0-9]{4}-[0-9]{2}-[0-9]{2}'
re_amt='[0-9]+\.[0-9]{2}'
re_cur='USD|\$'
re_name='customer:|billed to|paid by|buyer:'

if [[ "$line" =~ $re_incomplete ]]; then
  printf '%s\n' insufficient
elif [[ "$line" =~ $re_date && "$line" =~ $re_amt && "$line" =~ $re_cur && "$line" =~ $re_name ]]; then
  printf '%s\n' extractable
else
  printf '%s\n' abstain
fi
