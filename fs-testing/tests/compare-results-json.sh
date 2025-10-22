#!/usr/bin/env bash

set -u

if [[ $# -ne 2 ]]; then
  echo >&2 "Compare JSON output of multiple Suvi pipeline runs (suvi run --json)."
  echo >&2 "Usage: $0 <file 1> <file 2>"
  exit 1
fi

file1=$1
file2=$2
tmp=$(mktemp -d)

RESULT_COLUMNS="pmem_fences, nvme_flushes, crash_images, semantic_states"
results_to_table() {
  jq -rs '
    [.[] | {vm, test, '"$RESULT_COLUMNS"'}] |
    sort_by(.vm, .test) |
    [first | to_entries[] | .key], (.[] | [.[]]) |
    @tsv' "$1" | \
  column -t
}

table1=$(basename "$file1").txt
table2=$(basename "$file2").txt
results_to_table "$file1" > "$tmp/$table1"
results_to_table "$file2" > "$tmp/$table2"

pushd >/dev/null "$tmp"
diff -sa -U 64 --color "$table1" "$table2" 
popd >/dev/null

rm -r "$tmp"

RESULT_COLUMNS="semantic_states"
if [[ "$(results_to_table "$file1")" != "$(results_to_table "$file2")" ]]; then
  echo >&2 "Number of semantic states differs!"
  exit 2
fi
