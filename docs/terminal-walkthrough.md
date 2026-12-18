# Terminal walkthrough

Use a fresh terminal tab. From the checkout root, build Ion and point it at an approved, keyless Chat Completions endpoint. `BASE_URL` includes the API prefix, usually `/v1`.

```sh
cargo build --locked -p ion
bash scripts/walkthrough.sh "$BASE_URL" "$MODEL"
```

The script creates a disposable Python cart project, config and session. It sends no prompts. Each prompt you submit uses the chosen model. Use a test machine or isolated account: `--workspace-write` restricts writes and shell commands, but native reads can still access host files. Web access and delegation are intentionally out of scope.

## One coding loop

1. Run `!python3 -m unittest -v`. Expect two tests and one failure. Press `Ctrl+O` to expand the output. Type a draft, find `-3 != 0` with `Ctrl+Shift+F`, then press `Esc` to close Find. Collapse with `Ctrl+O` and check that the draft survived. Clear it with `Ctrl+U`.
2. Open `/settings`. Filter for `thinking`, press `Ctrl+T` and check the highlighted value. `Esc` clears the filter; a second `Esc` closes Settings. Try the following prompts one at a time.

> Inspect this cart project, reproduce the failing test, then fix the bug without changing the existing tests. Add one new boundary test. Run the full suite and summarize the change and results in two bullets.

Watch the transition from running tools to grouped results. If the model requests several calls together, check that the next response starts a separate group even without intervening prose. Compare the visible commands and failures before and after the final answer, then again after reopening. Check `/changes` for the fix and the new test. With tools expanded, toggle `Ctrl+T`: collapsed reasoning should show `Thinking…`. Neither toggle should switch terminal modes, hide the answer or duplicate tool calls. In inline mode only the recent visible portion can expand. Use `F10` to review older reasoning in fullscreen, then return to inline and check the shell scrollback. Some models don't send separate reasoning.

> Use Code Mode to read cart.py and test_cart.py together. Write CHECK.md with the test command and one worked example of an oversized discount. Keep it under five lines. Reply with just the path.

Check for two actual nested reads, not just a claim. Inspect the file with `!cat CHECK.md`. Run `!python3 -m unittest -v` yourself: expect three passing tests. The original assertions must still be present. Use `Ctrl+R` to recall a command without running it.

## Interrupt and resume

Run `!echo started; sleep 15; echo finished`. Press `Esc` after `started`. Verify the command settles and its output never includes a standalone `finished` line. Type a multiline draft, narrow the tab, then widen it and delete the draft. Check the cursor, reclaimed rows and last visible reply. Repeat in fullscreen with `F10`.

Quit with `/quit` and answer `y` to reopen. Check the resume command printed on exit. The walkthrough reopens the same disposable journal. Confirm that the failed test, later fix and successful check are distinguishable, and that no commands run again. Then ask:

> Without changing files, check whether the example in CHECK.md agrees with the implementation. Give the input, expected result and actual result in a small table.

For a longer run, use `/compact` before that last question. To check queueing, send a follow-up with `Alt+Enter` while the model is working. Confirm it runs once after the current turn. Quit and answer `n` to delete the fixture and journal. Record any failures before exiting.
