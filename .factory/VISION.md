# VISION

GOOGLE-DAGI turns Google AI Mode tabs into a verified build swarm. A local Rust cockpit plans
a file-level DAG, dispatches each node to an AI Mode tab through a Chrome extension, and accepts
an answer only once the local gates pass: JSON Schema, tree-sitter, the compiler, and the holdout scenarios.

## Principles
1. **Local truth.** The model proposes; the gates decide. Nothing reaches disk unverified.
2. **Three memory layers.** Notebooks are long-term (role instructions plus sources), attachments
   carry one task, threads are thrown away.
3. **Never worse than v13.** Every new path (attachments, notebooks, fresh threads) falls back
   to the plain inline prompt when it fails.
4. **The page is hostile and changing.** DOM selectors are data (`SELECTORS.json`), measured by recon, never hard-coded.
5. **The repository runs itself.** Agents pick up `agent-ready` issues, CI gates every change,
   spec changes are separated from implementation, and humans are optional.

## Non-goals
- Chrome DevTools Protocol, headless scraping, or anything that hides automation from the user.
- Bypassing Google rate limits or terms. Pace the swarm like a person would use it.
