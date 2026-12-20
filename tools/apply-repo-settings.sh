#!/usr/bin/env bash
# Applies the repository configuration that cannot live in files (INFRA-003).
# Idempotent; needs `gh` authenticated with admin rights on the repository.
# Usage: tools/apply-repo-settings.sh <owner/repo>
set -euo pipefail
repo="${1:?usage: apply-repo-settings.sh <owner/repo>}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "== merge settings: squash only, auto-merge on, delete merged branches"
gh repo edit "$repo" --enable-auto-merge --delete-branch-on-merge \
  --enable-squash-merge --enable-merge-commit=false --enable-rebase-merge=false \
  --enable-wiki=false --enable-projects=false

echo "== security: secret scanning + push protection, Dependabot alerts and security updates"
gh api -X PATCH "repos/$repo" --input - <<'JSON' >/dev/null
{ "security_and_analysis": {
    "secret_scanning": { "status": "enabled" },
    "secret_scanning_push_protection": { "status": "enabled" } } }
JSON
gh api -X PUT "repos/$repo/vulnerability-alerts" >/dev/null
gh api -X PUT "repos/$repo/automated-security-fixes" >/dev/null

echo "== Actions may open PRs (agent loop), default token read-only"
gh api -X PUT "repos/$repo/actions/permissions/workflow" \
  -f default_workflow_permissions=read -F can_approve_pull_request_reviews=false >/dev/null

echo "== labels"
while IFS='|' read -r name color desc; do
  gh label create "$name" --repo "$repo" --color "$color" --description "$desc" --force >/dev/null
done <<'LABELS'
agent-ready|0e8a16|An agent may pick this up and open a PR
needs-human|d93f0b|Blocked on something CI cannot provide (see .factory/INFRA_REQUESTS.json)
spec-change|fbca04|Changes holdout scenarios or tests only; never auto-merged
nightly|5319e7|Filed automatically by the nightly self-maintenance workflow
selector-drift|c5def5|AI Mode DOM changed; SELECTORS.json needs recalibration
LABELS

echo "== ruleset for the default branch"
existing=$(gh api "repos/$repo/rulesets" --jq '.[] | select(.name == "main-protection") | .id' || true)
if [[ -n "$existing" ]]; then
  gh api -X PUT "repos/$repo/rulesets/$existing" --input "$here/.github/rulesets/main.json" >/dev/null
else
  gh api -X POST "repos/$repo/rulesets" --input "$here/.github/rulesets/main.json" >/dev/null
fi
echo "done: $repo"
