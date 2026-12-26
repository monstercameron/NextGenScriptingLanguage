#!/usr/bin/env bash
# Bash baseline for examples/ai-gauntlet/008-bug-duplicates.program.
#
# Compares two bug reports formatted as "A: <text> | B: <text>" by counting
# shared content words (length >= 4, excluding a small stopword list):
#   >= 3 shared words -> duplicate
#      0 shared words -> distinct
#    1-2 shared words -> abstain
# Prints exactly one of: duplicate | distinct | abstain
# Input: the pair as $1, or on stdin when no argument is given.
# No LLM, no network.

set -f

if [ "$#" -ge 1 ]; then
  line="$1"
else
  line="$(cat)"
fi

side_a="${line%% | *}"
side_b="${line#* | }"
side_a="${side_a#A: }"
side_b="${side_b#B: }"

words_a="$(printf '%s\n' "$side_a" | tr '[:upper:]' '[:lower:]' | tr -cs '[:alnum:]' '\n')"
words_b="$(printf '%s\n' "$side_b" | tr '[:upper:]' '[:lower:]' | tr -cs '[:alnum:]' '\n')"

is_stop() {
  case "$1" in
    the|and|for|with|when|that|this|from|into|onto|after|before) return 0 ;;
    *) return 1 ;;
  esac
}

seen=" "
shared=0
for w in $words_a; do
  [ "${#w}" -ge 4 ] || continue
  is_stop "$w" && continue
  case "$seen" in *" $w "*) continue ;; esac
  seen="${seen}${w} "
  for wb in $words_b; do
    if [ "$w" = "$wb" ]; then
      shared=$((shared + 1))
      break
    fi
  done
done

if [ "$shared" -ge 3 ]; then
  printf '%s\n' duplicate
elif [ "$shared" -eq 0 ]; then
  printf '%s\n' distinct
else
  printf '%s\n' abstain
fi
