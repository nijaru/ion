# Ion development

- Keep one model-directed engine and one Session writer. Commit accepted input
  and observed effects before publishing them. An unknown effect is not safe to
  replay.
- This is unreleased v0. Replace obsolete APIs with their callers rather than
  adding compatibility shims.
- On resumed or planned work, read the active implementation plan and accepted
  design. Advance the selected fix for an everyday workflow, not the first
  unchecked historical item. If the plan is unavailable, report the gap.
- Aim for correct, complete everyday coding comparable to Pi across terminal,
  headless and Rust clients. Prefer stock Pi conventions for equivalent work;
  depart for a concrete benefit. Judge a change by what works at the real
  entry point, not feature counts, drop-in compatibility or an adoption trial.
- Before changing a workflow or a runtime, Session, tool, or client contract,
  follow the [Ion implementation skill](.agents/skills/ion-reference-implementation/SKILL.md).

## Checks

Use the checks in [CI](.github/workflows/ci.yml) relevant to the change.
After building `ion`, `scripts/smoke.sh` exercises offline coding and reopen.
Use offline provider fixtures by default; get maintainer approval before live
model tests.
