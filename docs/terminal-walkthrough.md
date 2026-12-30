# Terminal walkthrough

Use a fresh terminal tab. From the checkout root, build Ion and point it at an approved, keyless Chat Completions endpoint. `BASE_URL` includes the API prefix, usually `/v1`.

```sh
cargo build --locked -p ion
bash scripts/walkthrough.sh "$BASE_URL" "$MODEL"
```

The script creates a disposable Python cart project, config and session. It sends no prompts. Each prompt you submit uses the chosen model. Use a test machine or isolated account: `--workspace-write` restricts writes and shell commands, but native reads can still access host files. Web access and delegation are intentionally out of scope.

Run `bash scripts/walkthrough.sh --check` to check the starting failure without Ion or inference. Pass `--keep` **before** the URL for a run you want to investigate. This retains the entire directory printed at startup, including files, configuration and journal. A nonzero exit from the interactive Ion process also retains it. `run.txt` records UTC time, checkout, executable checksum and size, OS, terminal type, starting dimensions and model. Rebuild before testing: the checkout alone doesn't identify the binary. Keep the directory private and delete it after review.

## Choose the run before starting

For a regression check, repeat the same steps below on the original and fixed revisions, using a fresh fixture each time. Run the coding loop first, then pick one interaction to stress. Don't mark the other interactions as checked.

For exploratory use, skip the recipe. Give Ion a goal, for example: *“Add a second coupon type to the cart and make the checkout rules clear to the next maintainer.”* Let it choose its approach. Change a requirement after seeing the first result, continue through a real handoff or interruption, and check the files and tests yourself. Rotate projects and goals: passing this small fixture says little about a long repair in an unfamiliar repository.

## One coding loop

1. Run `!python3 -m unittest -v`. Expect two tests and one failure. Press `Ctrl+O` to expand the output. Type a draft, find `-3 != 0` with `Ctrl+Shift+F`, then press `Esc` to close Find. Collapse with `Ctrl+O` and check that the draft survived. Clear it with `Ctrl+U`.
2. Open `/settings`. Filter for `thinking`, press `Ctrl+T` and check the highlighted value. `Esc` clears the filter; a second `Esc` closes Settings. Try the following prompts one at a time.

> Inspect this cart project, reproduce the failing test, then fix the bug without changing the existing tests. Add one new boundary test. Run the full suite and summarize the change and results in two bullets.

Watch the transition from running tools to grouped results. If the model requests several calls together, check that the next response starts a separate group even without intervening prose. Compare the visible commands and failures before and after the final answer, then again after reopening. Check `/changes` for the fix and the new test. With tools expanded, toggle `Ctrl+T`: collapsed reasoning should show `Thinking…`. Neither toggle should switch terminal modes, hide the answer or duplicate tool calls. In inline mode only the recent visible portion can expand. Use `F10` to review older reasoning in fullscreen, then return to inline and check the shell scrollback. Some models don't send separate reasoning.

> Use Code Mode to read cart.py and test_cart.py together. Write CHECK.md with the test command and one worked example of an oversized discount. Keep it under five lines. Reply with just the path.

Check for two actual nested reads, not just a claim. Inspect the file with `!cat CHECK.md`. Run `!python3 -m unittest -v` yourself: expect three passing tests. The original assertions must still be present. Use `Ctrl+R` to recall a command without running it.

## Interrupt and resume

Run `!echo started; sleep 15; echo finished`. Press `Esc` after `started`. Verify the command settles and its output never includes a standalone `finished` line. Type a multiline draft, narrow the tab, then widen it and delete the draft. Check the cursor, reclaimed rows and last visible reply. Repeat in fullscreen with `F10`.

Quit with `/quit` and answer `y` to reopen. Use the script’s prompt, not the printed `ion --session` command: the command identifies the journal but omits the isolated environment, workspace-write restriction and tool allowlist. Confirm that the failed test, later fix and successful check are distinguishable, and that no commands run again. Then ask:

> Without changing files, check whether the example in CHECK.md agrees with the implementation. Give the input, expected result and actual result in a small table.

For a longer run, use `/compact` before that last question. To check queueing, send a follow-up with `Alt+Enter` while the model is working. Confirm it runs once after a successful turn. In a separate run, stop the turn and check that the follow-up returns to the draft instead of running. Quit and answer `n` to finish. Unless retained, the fixture and journal are deleted.

## Interaction checks

| Exercise | What to verify |
| --- | --- |
| Steer and fork | During a model-run command, send a correction with Enter. Once idle, clear the draft, press Esc twice and select the correction. Only that draft returns. Earlier settled turns remain, no part of the selected turn is replayed, and files stay as they were. Check the original session separately. |
| Session switch | While a shell command runs, try `/new`. Confirm Ion refuses the switch and the command finishes normally. |
| Managed command | Ask Ion to start a slow check in the background and leave it running. Open `/commands` to check its output. When idle, collect the finished result and verify the exit status. Reopening the result must not rerun it. |
| Model and effort | Filter the picker by family and version, dismiss and reopen. Check the selected model and draft before and after selection. Use only approved routes. |
| Long context | Carry an early requirement through several repairs and a natural auto-compaction. Check the next request, tool output and final files. Manual compaction alone doesn't cover this. |
| Slow or failed request | While waiting, type a draft. Observe retry or stop, then reopen. Compare committed tool intents and outcomes before retrying anything. Never infer that an uncertain operation didn't run. |

The walkthrough disables questions and Bash review. Check them separately
with `cargo test --locked -p ion --test cli -- terminal::decisions`. These
loopback terminal tests cover reply and draft isolation, denial without side
effects, and one-shot approval. They don't contact a model.

To check terminal integration offline, run
`cargo test --locked -p ion --test cli -- program_status program_resume`.
These tests check the wire reports, not a terminal's trust rules.

## Record the result

Record the revision and local changes, OS, terminal and dimensions, model/route, task, intervention and outcome. Separate live observations from scripted PTY checks. Mark partial or untested steps explicitly. For a failure, capture the frame, session ID and last known effect **before** retrying. Inspect a retained run with `target/debug/ion inspect /path/to/session.db`. Compare the journal with workspace changes; a completed turn can contain a failed command. Don't publish raw transcripts or configuration.

Reduce a reproducible bug to a regression at the owning boundary. Rerun the failing interaction on the fix and record the revision. Keep an open-ended run in the rotation even when all regressions pass.
