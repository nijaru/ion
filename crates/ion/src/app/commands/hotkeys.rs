use super::{Choice, Command, PickerRow};

const KEYS: &[&str] = &[
    "Ctrl+O · Toggle History with expanded tool output",
    "F10 · Toggle Fullscreen",
    "Ctrl+L · Choose a model; Ctrl+L again for providers, Ctrl+E to edit the list",
    "Ctrl+P · Next model",
    "/selected-models · Enter toggle · Alt+↑↓ reorder · Ctrl+S save",
    "/selected-models · Ctrl+A all · Ctrl+X clear · Ctrl+P provider",
    "Ctrl+Shift+P / Alt+P · Previous model",
    "Shift+Tab · Cycle thinking effort",
    "Ctrl+S · Save the selection in /model or /thinking as default",
    "Ctrl+X · Copy the last assistant reply",
    "Ctrl+T · Show or hide thinking",
    "Alt+E · Inspect shell command outcomes and captured output",
    "Alt+C · Review recorded edits and writes; Ctrl+R drafts a revision",
    "Ctrl+R · Search prompt history; Enter recalls without sending",
    "Ctrl+G · Edit draft externally",
    "Ctrl+- · Undo",
    #[cfg(unix)]
    "Ctrl+Z · Suspend Ion; run fg to resume",
    "Enter · Send or steer",
    "Alt+Enter · Queue follow-up",
    "!command · Run a shell command without a model request",
    "!!command · Run without adding to model context",
    "Alt+Up · Recall queued drafts",
    "Shift+Enter / Ctrl+J / backslash then Enter · New line",
    "Tab · Accept completion",
    "/resume: Ctrl+N · Named sessions only; Tab · Switch folder scope",
    "/resume: Ctrl+P · Show or hide journal path",
    "/resume: Ctrl+S · Sort by recent activity or newest created",
    "Esc · Dismiss completion or picker, then stop turn",
    "Ctrl+C · Clear draft; double press exits",
    "Ctrl+D · Delete ahead or exit if idle and empty",
    "Ctrl+B / Ctrl+F · Move left or right",
    "Ctrl+] / Ctrl+Alt+] · Jump forward or backward to a character",
    "Ctrl+A / Ctrl+E · Hard-line start or end",
    "Home / End · Visual-line start or end",
    "PageUp / PageDown · Page through the inline draft or fullscreen history",
    "Ctrl+U / Ctrl+K · Cut to start or end of line",
    "Ctrl+W / Alt+D · Cut previous or next word",
    "Ctrl+Y / Alt+Y · Restore cut text or cycle earlier cuts",
    "History / Fullscreen: Ctrl+Shift+F · Find",
    "Find: Enter / Ctrl+G · Next match",
    "Find: Shift+Enter / Ctrl+Shift+G · Previous match",
    "History: o · Open captured output",
    "History: [ / ] · Earlier / later change (in output: earlier / later capture)",
    "History / Fullscreen / Captured output: Drag over text · Copy selection (terminal clipboard)",
    "History / Fullscreen: Ctrl+Up / Ctrl+Down · Previous / next message (also with Shift)",
    "History / Fullscreen: Ctrl+Home / Ctrl+End · Top / follow latest output",
    "// · Send a literal leading slash",
];

pub(super) fn rows() -> Vec<PickerRow<Choice>> {
    KEYS.iter()
        .map(|&s| s.into())
        .chain(
            Command::ALL
                .iter()
                .map(|cmd| format!("{} · {}", cmd.name, cmd.description)),
        )
        .enumerate()
        .map(|(i, label)| PickerRow {
            id: Choice::Shortcut(i),
            label,
            available: true,
        })
        .collect()
}
