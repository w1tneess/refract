# STATUS: Refract (file converter)

**Frozen: 2026-12-03** (until March 2027)

## Current state
Local-first file converter: a WASM web app and a native Rust desktop app (Slint). v1.1.0 released 2026-11-18; CI green on `main` (2026-12-03). Phase 3 (Web v1) and Phase 4 (Desktop v1) are done per `docs/phase-3-report.md` and `docs/phase-4-report.md`.

## What works / what's broken
- Works: web app, desktop app, release automation, CI.
- In progress at freeze: the new Refract mark (branding) on branch `brand-refraction-mark`: favicon, web sidebar, desktop sidebar, `apps/desktop/ui/assets/refract-mark-*.svg`. Committed locally with this snapshot.
- **This branch is not on GitHub.** It holds that commit plus one earlier one (`ff4e3c0 fix(refract-core): harden cancel callbacks, limit messages and output naming`). Not pushed during the freeze because pushing would create a new remote branch.

## Remaining work
**Smallest shippable next step**
1. Review the branding commit, push `brand-refraction-mark`, open a PR, merge.

**Later**
- Anything still open in `docs/audit-report.md` and `docs/REA-findings.md`.
- Prune the 13 local phase/feature branches once merged.

## Resume here
`git switch brand-refraction-mark`, run `pnpm build:web` and `pnpm desktop:check`, then `git push -u origin brand-refraction-mark` and open a PR.
