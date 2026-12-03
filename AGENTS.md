# Ion development

- Keep one model-directed engine and one Session writer. Commit accepted input
  and observed effects before publishing them. An unknown effect is not safe to
  replay.
- This is unreleased v0. Replace obsolete APIs with their callers rather than
  adding compatibility shims.
- Ion is not complete until its everyday coding workflows match stock Pi
  within the agreed scope and its Rust embedding works. Match observable
  behavior and usability, not Pi's internals or ABI. Use Pi by default;
  justify departures with a concrete benefit.
- Follow the [Ion implementation skill](.agents/skills/ion-reference-implementation/SKILL.md)
  when resuming, selecting, changing, or assessing a workflow. Read the active
  plan and accepted design. Keep unverified in-scope behavior open: green CI or
  a successful task is progress, not completion. If the plan is unavailable,
  report the gap.

## Checks

Use the checks in [CI](.github/workflows/ci.yml) relevant to the change.
After building `ion`, `scripts/smoke.sh` exercises offline coding and reopen.
Use offline provider fixtures by default; get maintainer approval before live
model tests.
