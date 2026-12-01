# Ion development

- Keep one model-directed engine and one Session writer. Commit accepted input
  and observed effects before publishing them. An unknown effect is not safe to
  replay.
- This is unreleased v0. Replace obsolete APIs with their callers rather than
  adding compatibility shims.
- On resumed or planned work, read the current implementation plan and accepted
  design before selecting a slice. If the plan is unavailable, report the gap
  instead of inventing a new milestone.
- Before changing an established workflow or a runtime, Session, tool, or client
  contract, follow the [Ion implementation skill](.agents/skills/ion-reference-implementation/SKILL.md).
  Pi is the default workflow reference, not a feature checklist.

## Checks

Use the checks in [CI](.github/workflows/ci.yml) relevant to the change.
After building `ion`, `scripts/smoke.sh` exercises offline coding and reopen.
Use offline provider fixtures by default; get maintainer approval before live
model tests.
