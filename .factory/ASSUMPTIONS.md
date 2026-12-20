# ASSUMPTIONS (unverified; each one has a fallback)

| ID | Assumption | Fallback if false | How it gets verified |
|---|---|---|---|
| A1 | AI Mode's prompt bar takes files through a script-set `input[type=file]`, or synthetic drop/paste events | `ATTACH_RESULT ok:false`, then the full inline prompt is submitted | `RECON_DUMP` plus the first live dispatch (M15) |
| A2 | Notebooks exist in AI Mode for the account (reported rollout Aug 2026, not in the EEA) | Tabs run without a notebook; behaviour matches v13 | `TAB_PRIMED.notebookSelected` |
| A3 | A "new chat/thread" control exists inside a notebook | The tab reloads AI Mode and re-primes, which re-selects the notebook | `THREAD_RESET` content `in-page` vs `reload` |
| A4 | Upload limits are around 10 files and 100 MB (Gemini app figures, not AI Mode) | The cockpit caps itself at 5 files and 8 MB | Recon `accept` list plus live tests |
| A5 | Default selectors in `SELECTORS.json` match the live DOM | Edit `.factory/SELECTORS.json` in the workspace; no rebuild needed | Recon dumps under `.factory/DOM_RECON/` |
| A6 | rustc 1.100 is the real MSRV floor (1.97 fails; 1.98 and 1.99 were not tested) | `rust-toolchain.toml` pins 1.100.1 | Toolchain-canary workflow |
