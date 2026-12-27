use super::{Choice, Command, PickerRow};
use crate::app::keys::*;

pub(super) fn rows() -> Vec<PickerRow<Choice>> {
    let help = |key, description: &str| format!("{} · {description}", label(key));
    [
        help(INBOX, "Answer questions and review actions across tasks"),
        help(TOOLS, "Expand/collapse tools"),
        help(FULLSCREEN, "Toggle Fullscreen"),
        format!(
            "{} · Choose a model; {} again for providers, {} to edit the list",
            label(MODELS),
            label(PROVIDERS),
            label(EDIT_LIST)
        ),
        help(NEXT_MODEL, "Next model"),
        format!(
            "/model · {} choose provider · {} selected/all · {} back",
            label(SCOPE),
            label(ALL),
            label(BACK)
        ),
        format!(
            "/selected-models · {} toggle · {} / {} reorder · {} save",
            label(ACCEPT),
            label(MOVE_UP),
            label(MOVE_DOWN),
            label(SAVE)
        ),
        format!(
            "/selected-models · {} all · {} clear · {} provider",
            label(ALL),
            label(CLEAR_LIST),
            label(PROVIDER)
        ),
        format!(
            "{} / {} · Previous model",
            label(PREV_MODEL),
            label(ALT_PREV_MODEL)
        ),
        help(EFFORT, "Choose thinking effort"),
        help(SAVE, "Pin or unpin the default model"),
        help(COPY_REPLY, "Copy the last assistant reply"),
        help(THINKING, "Show or hide thinking"),
        help(
            COMMANDS,
            "Inspect shell command outcomes and captured output",
        ),
        format!(
            "{} · Review recorded edits and writes; {} drafts a revision",
            label(CHANGES),
            label(REVISE)
        ),
        format!(
            "{} · Search prompt history; {} recalls without sending",
            label(PROMPTS),
            label(ACCEPT)
        ),
        help(EDIT, "Edit draft externally"),
        format!(
            "{} · Attach or remove a local image; {} sends with text",
            label(IMAGE),
            label(SEND_IMAGE)
        ),
        "Ctrl+- · Undo".into(),
        #[cfg(unix)]
        help(SUSPEND, "Suspend Ion; run fg to resume"),
        help(SEND, "Send or steer"),
        help(QUEUE, "Queue follow-up"),
        "!command · Run a shell command without a model request".into(),
        "!!command · Run without adding to model context".into(),
        help(DEQUEUE, "Recall queued drafts"),
        help(TASKS, "Switch open tasks without stopping work"),
        "Shift+Enter / Ctrl+J / backslash then Enter · New line".into(),
        help(COMPLETE, "Accept completion"),
        format!(
            "/resume: {} · Named sessions only; {} · Switch folder scope",
            label(NAMED),
            label(SCOPE)
        ),
        format!("/resume: {} · Show or hide journal path", label(PATH)),
        format!(
            "/resume: {} · Sort by recent activity or newest created",
            label(SORT)
        ),
        help(BACK, "Dismiss completion or picker, then stop turn"),
        "Esc Esc · Open /fork when idle with an empty draft".into(),
        help(CANCEL, "Clear draft; double press exits"),
        help(EXIT, "Delete ahead or exit if idle and empty"),
        "Ctrl+B / Ctrl+F · Move left or right".into(),
        "Ctrl+] / Ctrl+Alt+] · Jump forward or backward to a character".into(),
        "Ctrl+A / Ctrl+E · Hard-line start or end".into(),
        "Home / End · Visual-line start or end".into(),
        "PageUp / PageDown · Page through the inline draft or fullscreen history".into(),
        "Ctrl+U / Ctrl+K · Cut to start or end of line".into(),
        "Ctrl+W / Alt+D · Cut previous or next word".into(),
        "Ctrl+Y / Alt+Y · Restore cut text or cycle earlier cuts".into(),
        "History / Fullscreen / Output: Drag over text · Copy selection (terminal clipboard)"
            .into(),
        "// · Send a literal leading slash".into(),
    ]
    .into_iter()
    .chain(super::super::history::shortcuts::help())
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
