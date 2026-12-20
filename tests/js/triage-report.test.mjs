// Spec for tools/ci/triage-report.mjs (docs/ERROR_REPORTS.md): the free, deterministic triage of
// automatic error reports. Pure functions only; the GitHub calls run in report-triage.yml.
import test from "node:test";
import assert from "node:assert/strict";
import { markerFingerprint, scrub, decide, LABELS } from "../../tools/ci/triage-report.mjs";

const marker = (fp) => `<!-- dagi-auto-report fingerprint=${fp} -->`;

test("reads the fingerprint from the reporter's marker", () => {
  assert.equal(markerFingerprint(`x\n${marker("0123456789ab")}\ny`), "0123456789ab");
  assert.equal(markerFingerprint(marker("0123456789AB")), null);
  assert.equal(markerFingerprint(marker("0123")), null);
  assert.equal(markerFingerprint("no marker"), null);
  assert.equal(markerFingerprint(null), null);
});

test("scrubs token-shaped strings and reports whether it changed anything", () => {
  const gh = `ghp_${"A1b2".repeat(6)}`;
  const pat = `github_pat_${"x".repeat(30)}`;
  const out = scrub(`token ${gh} and ${pat} ok`);
  assert.equal(out.body, "token [redacted] and [redacted] ok");
  assert.equal(out.changed, true);
  assert.deepEqual(scrub("sk-short and plain text"), { body: "sk-short and plain text", changed: false });
  assert.deepEqual(scrub(undefined), { body: "", changed: false });
});

test("maintainer reports become agent-ready, outside reports need triage", () => {
  for (const who of ["OWNER", "MEMBER", "COLLABORATOR"]) {
    assert.deepEqual(decide({ number: 5, author_association: who }, []).labels, ["auto-report", "agent-ready"]);
  }
  for (const who of ["CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR", "NONE", undefined]) {
    assert.deepEqual(decide({ number: 5, author_association: who }, []).labels, ["auto-report", "needs-triage"]);
  }
});

test("a copy of an older open report is a duplicate of the oldest one", () => {
  const issue = { number: 9, author_association: "OWNER" };
  const same = [
    { number: 9, state: "open" },
    { number: 7, state: "open" },
    { number: 4, state: "open" },
    { number: 2, state: "closed" },
    { number: 12, state: "open" },
  ];
  assert.equal(decide(issue, same).duplicateOf, 4);
  assert.equal(decide(issue, [{ number: 9, state: "open" }]).duplicateOf, null);
  assert.equal(decide({ number: 3 }, [{ number: 4, state: "open" }]).duplicateOf, null);
});

test("every label it applies is one it creates", () => {
  const applied = new Set([
    ...decide({ number: 1, author_association: "OWNER" }, []).labels,
    ...decide({ number: 1 }, []).labels,
  ]);
  for (const l of applied) assert.ok(LABELS[l], `label ${l} is created`);
});
