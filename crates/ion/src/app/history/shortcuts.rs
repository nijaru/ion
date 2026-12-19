use crate::Key;
use crate::display::width;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Shortcut {
    Back,
    Cancel,
    Close,
    Follow,
    Find,
    Output,
    Copy,
    Revise,
    Fullscreen,
    Thinking,
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    End,
    Previous,
    Next,
    Left,
    Right,
    NextMatch,
    PreviousMatch,
    Clear,
}
use Shortcut::*;

const BOTH: &[Shortcut] = &[Back, Cancel, Close, Up, Down];
const PAGES: &[Shortcut] = &[PageUp, PageDown, Top];
const TRANSCRIPT: &[Shortcut] = &[Previous, Next, Follow];
const HISTORY: &[Shortcut] = &[Output, Copy, Revise, Fullscreen, Thinking];
const LOG: &[Shortcut] = &[Left, Right, End];
const SEARCH: &[Shortcut] = &[NextMatch, PreviousMatch, Clear];

impl Shortcut {
    fn binding(self) -> (&'static [Key], &'static str) {
        match self {
            Back => (&[Key::Escape], "Back (close find first)"),
            Cancel => (&[Key::Ctrl('c')], "Back (in output, close find first)"),
            Close => (&[Key::Ctrl('o')], "Leave current view"),
            Follow => (&[Key::CtrlEnd], "Follow latest output"),
            Find => (
                &[Key::CtrlShift('f')],
                "Find in the transcript or captured output",
            ),
            Output => (&[Key::Char('o')], "Open captured output"),
            Copy => (&[Key::Char('y')], "Copy top item or tool preview"),
            Revise => (
                &[Key::Char('r')],
                "Draft a revision if the top item is an edit or write",
            ),
            Fullscreen => (&[Key::ToggleFullscreen], "Switch to fullscreen"),
            Thinking => (&[Key::Ctrl('t')], "Show or hide thinking"),
            Up => (&[Key::Up], "Scroll up"),
            Down => (&[Key::Down], "Scroll down"),
            PageUp => (&[Key::PageUp], "Page up"),
            PageDown => (&[Key::PageDown], "Page down"),
            Top => (&[Key::CtrlHome], "Top"),
            End => (&[Key::CtrlEnd], "End"),
            Previous => (&[Key::CtrlUp], "Previous message (also with Shift)"),
            Next => (&[Key::CtrlDown], "Next message (also with Shift)"),
            Left => (&[Key::Left], "Previous capture block"),
            Right => (&[Key::Right], "Next capture block"),
            NextMatch => (&[Key::Enter, Key::Ctrl('g')], "Next match"),
            PreviousMatch => (&[Key::ShiftEnter, Key::CtrlShift('g')], "Previous match"),
            Clear => (&[Key::Ctrl('u')], "Clear query"),
        }
    }

    pub(in crate::app) fn matches(self, key: Key) -> bool {
        self.binding().0.contains(&key)
    }

    fn lookup(group: &[Self], key: Key) -> Option<Self> {
        group.iter().copied().find(|s| s.matches(key))
    }

    pub(in crate::app) fn viewer(key: Key) -> Option<Self> {
        Self::lookup(HISTORY, key).or_else(|| Self::lookup(BOTH, key))
    }

    pub(in crate::app) fn viewport(key: Key) -> Option<Self> {
        Self::lookup(TRANSCRIPT, key).or_else(|| Self::lookup(PAGES, key))
    }

    pub(super) fn log(key: Key) -> Option<Self> {
        Self::lookup(LOG, key)
            .or_else(|| Self::lookup(BOTH, key))
            .or_else(|| Self::lookup(PAGES, key))
            .or_else(|| Find.matches(key).then_some(Find))
    }

    pub(super) fn direction(key: Key) -> Option<isize> {
        match Self::lookup(SEARCH, key)? {
            NextMatch => Some(1),
            PreviousMatch => Some(-1),
            _ => None,
        }
    }

    pub(super) fn primary(self) -> String {
        label(self.binding().0[0])
    }
}

fn label(key: Key) -> String {
    match key {
        Key::Char(c) => c.to_string(),
        Key::Ctrl(c) => format!("Ctrl+{}", c.to_ascii_uppercase()),
        Key::CtrlShift(c) => format!("Ctrl+Shift+{}", c.to_ascii_uppercase()),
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

pub(in crate::app) fn help() -> impl Iterator<Item = String> {
    [
        ("Draft / History / Output", &[Find][..]),
        ("History", HISTORY),
        ("Output", LOG),
        ("History / Output", BOTH),
        ("History / Fullscreen / Output", PAGES),
        ("History / Fullscreen", TRANSCRIPT),
        ("Find", SEARCH),
    ]
    .into_iter()
    .flat_map(|(scope, group)| {
        group.iter().map(move |&action| {
            let (keys, help) = action.binding();
            let keys = keys
                .iter()
                .copied()
                .map(label)
                .collect::<Vec<_>>()
                .join(" / ");
            format!("{scope}: {keys} · {help}")
        })
    })
}

fn append(line: &mut String, w: u16, hint: &str) {
    if width(line, w) + 3 + width(hint, w) <= usize::from(w) {
        line.push_str(" · ");
        line.push_str(hint);
    }
}

fn back_hint(w: u16) -> String {
    let key = Back.primary();
    if width(&key, w) + 5 <= usize::from(w) {
        format!("{key} back")
    } else {
        key
    }
}

pub(in crate::app) fn header(w: u16) -> String {
    let back = back_hint(w);
    let title = format!("History · {back}");
    let mut line = if width(&title, w) <= usize::from(w) {
        title
    } else {
        back
    };
    for (action, verb) in [
        (Copy, "copy"),
        (Output, "output"),
        (Revise, "revise"),
        (Find, "find"),
        (Follow, "follows"),
    ] {
        append(&mut line, w, &format!("{} {verb}", action.primary()));
    }
    line
}

pub(super) fn footer(w: u16) -> String {
    let mut line = back_hint(w);
    append(&mut line, w, &format!("{} find", Find.primary()));
    append(&mut line, w, "Drag to copy");
    append(
        &mut line,
        w,
        &format!("{}/{} blocks", Left.primary(), Right.primary()),
    );
    line
}
