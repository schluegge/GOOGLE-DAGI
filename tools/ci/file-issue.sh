#!/usr/bin/env bash
# Opens an issue, or comments on the open one with the same title (deduplicated).
# Usage: tools/ci/file-issue.sh "<title>" <body-file> [label,label...]
set -euo pipefail
title="${1:?title}"
body_file="${2:?body file}"
labels="${3:-agent-ready}"
existing=$(gh issue list --state open --search "in:title \"$title\"" --json number,title \
  --jq ".[] | select(.title == \"$title\") | .number" | head -n1)
if [[ -n "$existing" ]]; then
  gh issue comment "$existing" --body-file "$body_file"
  echo "commented on #$existing"
else
  gh issue create --title "$title" --body-file "$body_file" --label "$labels"
fi
