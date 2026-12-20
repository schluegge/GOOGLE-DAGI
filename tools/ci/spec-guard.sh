#!/usr/bin/env bash
# Spec guard: stops an agent from making CI green by weakening the specification.
#
# Rules (BASE..HEAD):
#   1. A change set may touch SPEC paths or IMPL paths, never both.
#   2. The number of tests (Rust #[test], JS test(...)) may not drop unless the change is spec-only.
#   3. Holdout scenarios may not be deleted unless the change is spec-only.
# Spec-only PRs pass this guard but are labelled `spec-change` by CI and are never auto-merged.
#
# Usage: tools/ci/spec-guard.sh <base-ref> [head-ref]
# Writes "kind=spec|impl|other" to $GITHUB_OUTPUT when set.
set -euo pipefail

base="${1:?usage: spec-guard.sh <base-ref> [head-ref]}"
head="${2:-HEAD}"

spec_re='^(\.factory/holdout_scenarios/|tests/)'
impl_re='^(extension/|cockpit/src/|crates/[^/]+/src/|crates/[^/]+/examples/|bootstrap/)'

mapfile -t changed < <(git diff --name-only --no-renames "$base...$head")
spec=0
impl=0
for f in "${changed[@]}"; do
  if [[ "$f" =~ $spec_re ]]; then spec=$((spec + 1)); fi
  if [[ "$f" =~ $impl_re ]]; then impl=$((impl + 1)); fi
done

kind=other
if ((spec > 0 && impl == 0)); then kind=spec; fi
if ((impl > 0 && spec == 0)); then kind=impl; fi
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then echo "kind=$kind" >>"$GITHUB_OUTPUT"; fi
echo "spec-guard: ${#changed[@]} files changed (spec=$spec impl=$impl) -> kind=$kind"

fail=0
if ((spec > 0 && impl > 0)); then
  echo "::error::Change touches both specification and implementation. Split it: spec changes go in their own PR."
  fail=1
fi

count_tests() {
  local ref="$1" total=0 n
  while IFS= read -r path; do
    n=$(git show "$ref:$path" | grep -cE '^\s*#\[test\]' || true)
    total=$((total + n))
  done < <(git ls-tree -r --name-only "$ref" | grep -E '\.rs$' || true)
  while IFS= read -r path; do
    n=$(git show "$ref:$path" | grep -cE '^\s*test\(' || true)
    total=$((total + n))
  done < <(git ls-tree -r --name-only "$ref" | grep -E '^tests/.*\.m?js$' || true)
  echo "$total"
}

merge_base=$(git merge-base "$base" "$head")
before=$(count_tests "$merge_base")
after=$(count_tests "$head")
echo "spec-guard: tests before=$before after=$after"
if ((after < before)) && [[ "$kind" != "spec" ]]; then
  echo "::error::Test count dropped from $before to $after in a non-spec change."
  fail=1
fi

deleted_holdouts=$(git diff --name-only --diff-filter=D "$base...$head" -- .factory/holdout_scenarios | wc -l)
if ((deleted_holdouts > 0)) && [[ "$kind" != "spec" ]]; then
  echo "::error::Holdout scenarios deleted in a non-spec change."
  fail=1
fi

exit "$fail"
