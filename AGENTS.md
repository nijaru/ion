# Ion development

- Keep one model-directed engine and one Session writer. Commit accepted input
  and observed effects before publishing them. An unknown effect is not safe to
  replay.
- This is unreleased v0. Replace obsolete APIs with their callers rather than
  adding compatibility shims.
- Aim to be competitive with stock Pi for everyday terminal and headless
  coding and offer a first-class Rust embedding. Prefer stock Pi conventions
  for equivalent work; depart for a concrete benefit.
- Follow the [Ion implementation skill](.agents/skills/ion-reference-implementation/SKILL.md)
  when resuming, selecting, changing, or assessing a workflow. The active plan
  and accepted design govern work selection and completion, not the latest patch
  or green CI alone. If the plan is unavailable, report the gap.

## Checks

Use the checks in [CI](.github/workflows/ci.yml) relevant to the change.
After building `ion`, `scripts/smoke.sh` exercises offline coding and reopen.
Use offline provider fixtures by default; get maintainer approval before live
model tests.
