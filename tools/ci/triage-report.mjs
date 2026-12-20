// Triage for automatic error reports (docs/ERROR_REPORTS.md), run by
// .github/workflows/report-triage.yml on the free GitHub-hosted runner. Deterministic: no model,
// no paid service, only the workflow's GITHUB_TOKEN.
//
// For an issue whose body carries the reporter's marker it:
//   1. removes token-shaped strings the client-side redaction might have missed (backstop);
//   2. closes it as a duplicate when an older open issue has the same fingerprint, and points the
//      older issue at it;
//   3. labels it `auto-report`, plus `agent-ready` when a maintainer filed it (the cockpit's
//      "Pull next work" then picks it up) or `needs-triage` when anyone else did: an outside
//      report is untrusted text and must not reach the build swarm before a maintainer reads it.
//
// Usage (in Actions): GITHUB_TOKEN=... GITHUB_EVENT_PATH=... GITHUB_REPOSITORY=o/r node tools/ci/triage-report.mjs
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

export const MARKER_PREFIX = "<!-- dagi-auto-report fingerprint=";
export const LABELS = {
  "auto-report": ["5319e7", "Filed automatically by the launcher or cockpit after a failure"],
  "agent-ready": ["0e8a16", "Ready for an agent (or the cockpit's Pull next work) to pick up"],
  "needs-triage": ["fbca04", "Outside report: a maintainer reads it before adding agent-ready"],
};
const TRUSTED = new Set(["OWNER", "MEMBER", "COLLABORATOR"]);
// Same prefixes as dagi_core::error_report::TOKEN_PREFIXES, each followed by 16+ token characters.
const TOKEN_RE = /\b(?:ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|sk-|AIza|xoxb-|xoxp-|glpat-|AKIA|hf_|npm_)[A-Za-z0-9_\-+=]{16,}/g;

/** The fingerprint in an issue body, or null. */
export function markerFingerprint(body) {
  const at = (body ?? "").indexOf(MARKER_PREFIX);
  if (at < 0) return null;
  const fp = body.slice(at + MARKER_PREFIX.length).split(/\s/)[0];
  return /^[0-9a-f]{12}$/.test(fp) ? fp : null;
}

/** Body with token-shaped strings replaced, and whether anything changed. */
export function scrub(body) {
  const out = (body ?? "").replace(TOKEN_RE, "[redacted]");
  return { body: out, changed: out !== (body ?? "") };
}

/**
 * What to do with `issue` given the other open issues that carry the same fingerprint.
 * Returns { duplicateOf, labels }.
 */
export function decide(issue, sameFingerprint) {
  const older = sameFingerprint
    .filter((o) => o.number !== issue.number && o.state === "open" && o.number < issue.number)
    .map((o) => o.number)
    .sort((a, b) => a - b);
  const labels = ["auto-report", TRUSTED.has(issue.author_association) ? "agent-ready" : "needs-triage"];
  return { duplicateOf: older[0] ?? null, labels };
}

async function main() {
  const token = process.env.GITHUB_TOKEN;
  const repo = process.env.GITHUB_REPOSITORY;
  const api = process.env.GITHUB_API_URL || "https://api.github.com";
  const event = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, "utf8"));
  const issue = event.issue;
  const fp = markerFingerprint(issue?.body);
  if (!issue || issue.pull_request || !fp) {
    console.log("not an automatic error report; nothing to do");
    return;
  }
  const gh = async (method, path, body) => {
    const res = await fetch(`${api}${path}`, {
      method,
      headers: {
        authorization: `Bearer ${token}`,
        accept: "application/vnd.github+json",
        "x-github-api-version": "2026-03-10",
        "content-type": "application/json",
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    if (!res.ok && res.status !== 422) throw new Error(`${method} ${path}: ${res.status} ${text.slice(0, 200)}`);
    return text ? JSON.parse(text) : {};
  };

  for (const [name, [color, description]] of Object.entries(LABELS)) {
    await gh("POST", `/repos/${repo}/labels`, { name, color, description }); // 422 = exists
  }

  const cleaned = scrub(issue.body);
  if (cleaned.changed) {
    await gh("PATCH", `/repos/${repo}/issues/${issue.number}`, { body: cleaned.body });
    console.log("removed token-shaped strings from the body");
  }

  const q = encodeURIComponent(`repo:${repo} is:issue is:open in:body "fingerprint=${fp}"`);
  const found = await gh("GET", `/search/issues?q=${q}&per_page=50`);
  const same = (found.items ?? []).filter((i) => markerFingerprint(i.body) === fp);
  const { duplicateOf, labels } = decide(issue, same);

  await gh("POST", `/repos/${repo}/issues/${issue.number}/labels`, { labels });
  if (duplicateOf !== null) {
    await gh("POST", `/repos/${repo}/issues/${duplicateOf}/comments`, {
      body: `The same failure (fingerprint \`${fp}\`) was reported again in #${issue.number}.`,
    });
    await gh("POST", `/repos/${repo}/issues/${issue.number}/comments`, {
      body: `Same failure as #${duplicateOf} (fingerprint \`${fp}\`); closing this copy. Repeats are tracked there.`,
    });
    await gh("PATCH", `/repos/${repo}/issues/${issue.number}`, { state: "closed", state_reason: "duplicate" });
    console.log(`closed #${issue.number} as a duplicate of #${duplicateOf}`);
  } else if (labels.includes("needs-triage") && event.action === "opened") {
    await gh("POST", `/repos/${repo}/issues/${issue.number}/comments`, {
      body: "Thanks, this automatic error report is queued for a maintainer. Once they add `agent-ready`, the build swarm picks it up.",
    });
  }
  console.log(`#${issue.number}: fingerprint ${fp}, labels ${labels.join(", ")}`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  main().catch((e) => {
    console.error(e.message);
    process.exit(1);
  });
}
