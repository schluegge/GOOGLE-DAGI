#!/usr/bin/env bash
# Fails when the cargo-mutants kill rate is below the threshold.
# Kill rate = (caught + timeout) / (caught + timeout + missed); unviable mutants are excluded.
# Usage: tools/ci/mutation-gate.sh <mutants.out dir> [threshold-percent]
set -euo pipefail
out="${1:?usage: mutation-gate.sh <mutants.out> [threshold]}"
threshold="${2:-85}"
outcomes="$out/outcomes.json"
[[ -f "$outcomes" ]] || { echo "::error::$outcomes not found"; exit 2; }
read -r caught missed < <(jq -r '
  [.outcomes[] | select(.scenario != "Baseline") | .summary] as $s
  | [($s | map(select(. == "CaughtMutant" or . == "Timeout")) | length),
     ($s | map(select(. == "MissedMutant")) | length)] | @tsv' "$outcomes")
total=$((caught + missed))
if ((total == 0)); then echo "::error::no viable mutants"; exit 2; fi
rate=$((100 * caught / total))
echo "mutation kill rate: ${rate}% (caught=$caught missed=$missed, threshold=${threshold}%)"
if ((rate < threshold)); then
  echo "::error::Mutation kill rate ${rate}% is below ${threshold}%. Survivors: $out/missed.txt"
  exit 1
fi
