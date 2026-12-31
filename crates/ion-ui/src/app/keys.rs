use crate::Key;

pub(super) const TOOLS: Key = Key::Ctrl('o');
pub(super) const FULLSCREEN: Key = Key::ToggleFullscreen;
pub(super) const MODELS: Key = Key::Ctrl('l');
pub(super) const NEXT_MODEL: Key = Key::Ctrl('p');
pub(super) const PREV_MODEL: Key = Key::CtrlShift('p');
pub(super) const ALT_PREV_MODEL: Key = Key::AltChar('p');
pub(super) const EFFORT: Key = Key::ShiftTab;
pub(super) const COPY_REPLY: Key = Key::Ctrl('x');
pub(super) const THINKING: Key = Key::Ctrl('t');
pub(super) const COMMANDS: Key = Key::AltChar('e');
pub(super) const CHANGES: Key = Key::AltChar('c');
pub(super) const PROMPTS: Key = Key::Ctrl('r');
pub(super) const EDIT: Key = Key::Ctrl('g');
pub(super) const IMAGE: Key = Key::AltChar('i');
pub(super) const SEND_IMAGE: Key = Key::AltChar('s');
#[cfg(unix)]
pub(super) const SUSPEND: Key = Key::Ctrl('z');
pub(super) const SEND: Key = Key::Enter;
pub(super) const QUEUE: Key = Key::AltEnter;
pub(super) const DEQUEUE: Key = Key::AltUp;
pub(super) const BACK: Key = Key::Escape;
pub(super) const CANCEL: Key = Key::Ctrl('c');
pub(super) const EXIT: Key = Key::Ctrl('d');
pub(super) const SAVE: Key = Key::Ctrl('s');
pub(super) const FAVORITE: Key = Key::Ctrl('f');
pub(super) const EDIT_LIST: Key = Key::Ctrl('e');
pub(super) const COMPLETE: Key = Key::Tab;
pub(super) const SCOPE: Key = COMPLETE;
pub(super) const RESPOND: Key = Key::AltChar('r');
pub(super) const NAMED: Key = Key::Ctrl('n');
pub(super) const ALL: Key = Key::Ctrl('a');
pub(super) const CLEAR: Key = Key::Ctrl('u');
pub(super) const MOVE_DOWN: Key = Key::AltDown;
pub(super) const NEWER: Key = Key::CtrlShift('r');
pub(super) const OFF: Key = Key::Left;
pub(super) const ON: Key = Key::Right;

// The same chord has different meanings on different surfaces.
pub(super) const PROVIDERS: Key = MODELS;
pub(super) const SORT: Key = SAVE;
pub(super) const PATH: Key = NEXT_MODEL;
pub(super) const PROVIDER: Key = NEXT_MODEL;
pub(super) const CLEAR_LIST: Key = COPY_REPLY;
pub(super) const REVISE: Key = PROMPTS;
pub(super) const RETRY_MODELS: Key = PROMPTS;
pub(super) const OLDER: Key = PROMPTS;
pub(super) const MOVE_UP: Key = DEQUEUE;
pub(super) const ACCEPT: Key = SEND;

/// Single-line fields edit at the end, but delete the same units as the composer.
pub(super) fn backspace(text: &mut String) -> bool {
    use unicode_segmentation::UnicodeSegmentation;

    let Some((start, _)) = text.grapheme_indices(true).next_back() else {
        return false;
    };
    text.truncate(start);
    true
}

pub(super) fn label(key: Key) -> String {
    match key {
        Key::Char(c) => c.to_string(),
        Key::Ctrl(c) => format!("Ctrl+{}", c.to_ascii_uppercase()),
        Key::CtrlShift(c) => format!("Ctrl+Shift+{}", c.to_ascii_uppercase()),
        Key::AltChar(c) => format!("Alt+{}", c.to_ascii_uppercase()),
        Key::AltEnter => "Alt+Enter".into(),
        Key::AltUp => "Alt+Up".into(),
        Key::AltDown => "Alt+Down".into(),
        Key::ShiftTab => "Shift+Tab".into(),
        Key::Escape => "Esc".into(),
        Key::ToggleFullscreen => "F10".into(),
        Key::ShiftEnter => "Shift+Enter".into(),
        Key::CtrlHome => "Ctrl+Home".into(),
        Key::CtrlEnd => "Ctrl+End".into(),
        Key::CtrlUp => "Ctrl+Up".into(),
        Key::CtrlDown => "Ctrl+Down".into(),
        _ => format!("{key:?}"),
    }
}
