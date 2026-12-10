use super::*;

// Scrollback-preservation matrix across terminal resize.
//
// Sync points are observable, not timed: the resize dock-clear emits `\x1b[J`
// (nothing else does while gated/idle), the alt-screen viewer re-emits its
// committed transcript on repaint, and the gated stream resumes only on
// SIGUSR2. Negative assertions prove committed rows are never rewritten:
// no scrollback clear (`\x1b[2J`/`\x1b[3J`) and no re-emission of the seed
// transcript outside the alt-screen viewer.

const SEED: &str = "WRAPHEAD";
const SEED_TAIL: &str = "WRAPTAIL";

fn untouched(out: &str) {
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

    // History open (Ctrl-O): the committed transcript renders on the alt
    // screen only; resize while open; closing restores the dock with the
    // draft and re-emits nothing onto the primary screen.
    pty.send("\x0f");
    pty.wait_for("\x1b[?1049h");
    pty.wait_for(SEED_TAIL);
    pty.resize(64, 20);
    pty.wait_for(SEED_TAIL);
    pty.send("\x0f");
    pty.wait_for("\x1b[?1049l");
    let out = pty.wait_for("KEEPDRAFT");
    assert!(!out.contains(SEED) && !out.contains(SEED_TAIL));
    assert!(!out.contains("\x1b[2J") && !out.contains("\x1b[3J"));

    // Streaming with history closed: resize mid-turn, then release the gate.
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

    // Streaming with history open: resize while the viewer is up, close,
    // then release the gate; the turn still settles.
    pty.send("\x15GATE2\r");
    pty.wait_for("HEAD-LIVE");
    pty.send("\x0f");
    pty.wait_for("\x1b[?1049h");
    pty.wait_for(SEED_TAIL);
    pty.resize(48, 22);
    pty.wait_for(SEED_TAIL);
    pty.send("\x0f");
    pty.wait_for("\x1b[?1049l");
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
