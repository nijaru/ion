# Ion development

- Keep one model-directed engine and one Session writer. Commit accepted input
  and observed effects before publishing them. An unknown effect is not safe to
  replay.
- This is unreleased v0. Replace obsolete APIs with their callers rather than
  adding compatibility shims.
- On resumed or planned work, read the active implementation plan and accepted
  design. Advance the first unfinished workflow milestone in dependency order.
  If the plan is unavailable, report the gap rather than inventing a milestone.
- Match stock Pi for equivalent coding interactions and public tool contracts.
  Depart only for a concrete user or engineering benefit. Idiomatic Rust is
  about how Ion implements the workflow, not a reason to change the interface.
- Before changing a workflow or a runtime, Session, tool, or client contract,
  follow the [Ion implementation skill](.agents/skills/ion-reference-implementation/SKILL.md).

## Checks

Use the checks in [CI](.github/workflows/ci.yml) relevant to the change.
After building `ion`, `scripts/smoke.sh` exercises offline coding and reopen.
Use offline provider fixtures by default; get maintainer approval before live
model tests.
