use super::*;

// Scrollback-preservation matrix across terminal resize.
//
// Synchronize on draft and status changes without switching buffers.

const SEED: &str = "WRAPHEAD";
const SEED_TAIL: &str = "WRAPTAIL";

fn untouched(out: &str) {
    assert!(!out.contains("\x1b[?1049"));
    assert!(!out.contains(SEED) && !out.contains(SEED_TAIL) && !out.contains("SEEDWRAP"));
    assert!(!out.contains("\x1b[2J") && !out.contains("\x1b[3J"));
}

#[test]
fn resize_matrix_keeps_native_scrollback_draft_and_live_tail() {
    let mut pty = Pty::open("resize");
    pty.wait_for("ion\x1b[0m");

    // Commit a wrapped and an unwrapped row into native scrollback, then
    // park an unsent draft.
    pty.send("SEEDWRAP\r");
    let out = pty.wait_for(SEED_TAIL);
    assert!(out.contains(SEED));
    pty.send("KEEPDRAFT");
    pty.wait_for("KEEPDRAFT");

    // Width shrink: the dock repositions, scrollback rows stay untouched.
    pty.resize(60, 24);
    untouched(&pty.wait_for("\x1b[J"));
    untouched(&pty.wait_for("KEEPDRAFT"));

    // Width grow: same guarantee.
    pty.resize(100, 24);
    untouched(&pty.wait_for("\x1b[J"));
    untouched(&pty.wait_for("KEEPDRAFT"));

    // Disclosure never switches buffers or reprints unrelated prompts.
    pty.send("\x0f");
    untouched(&pty.wait_for("Tool output expanded"));
    pty.resize(64, 20);
    untouched(&pty.wait_for("KEEPDRAFT"));
    pty.send("\x0f");
    pty.wait_visible("Tool output collapsed");

    // Streaming with compact tools: resize mid-turn, then release the gate.
    // Ctrl-U drops the parked draft so the prompt itself carries the gate.
    pty.send("\x15GATE\r");
    pty.wait_for("HEAD-LIVE");
    pty.send("MIDRAFT");
    pty.wait_for("MIDRAFT");
    pty.resize(44, 24);
    untouched(&pty.wait_for("\x1b[J"));
    let out = pty.wait_for("\x1b[?25h");
    untouched(&out);
    assert!(out.contains("MIDRAFT"));
    pty.signal("-USR2");
    pty.wait_for("TAIL-LIVE");
    pty.signal("-USR2");
    let out = pty.wait_for("STREAMFULL");
    untouched(&out);

    // Streaming with expanded tools: resize while expanded, collapse,
    // then release the gate; the turn still settles.
    pty.send("\x15GATE2\r");
    pty.wait_for("HEAD-LIVE");
    pty.send("\x0f");
    untouched(&pty.wait_for("Tool output expanded"));
    pty.resize(48, 22);
    untouched(&pty.wait_for("HEAD-LIVE"));
    pty.send("\x0f");
    pty.wait_visible("Tool output collapsed");
    pty.send("KEPT2");
    let out = pty.wait_for("KEPT2");
    assert!(!out.contains(SEED) && !out.contains(SEED_TAIL));
    pty.signal("-USR2");
    pty.wait_for("TAIL-LIVE");
    pty.signal("-USR2");
    let out = pty.wait_for("STREAMFULL");
    untouched(&out);

    pty.send("\x15/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
