use super::{Choice, Command, PickerRow};
use crate::app::keys::*;

pub(super) fn rows() -> Vec<PickerRow<Choice>> {
    let help = |key, description: &str| format!("{} · {description}", label(key));
    let draft = [
        help(SEND, "Send or steer a running turn"),
        help(QUEUE, "Queue a follow-up"),
        help(DEQUEUE, "Recall queued drafts"),
        help(TOOLS, "Expand/collapse tools"),
        help(BACK, "Dismiss suggestions or stop work"),
        help(
            CANCEL,
            "Stop work; idle: clear draft, press again within 3s to quit",
        ),
        help(EXIT, "Delete ahead or exit if idle and empty"),
        help(PROMPTS, "Search input history without sending"),
        help(RESPOND, "Answer a pending question or review an action"),
        help(EDIT, "Edit draft externally"),
        format!(
            "{} · Attach or remove a local image; {} sends with text",
            label(IMAGE),
            label(SEND_IMAGE)
        ),
        help(COMPLETE, "Accept completion"),
        "Shift+Enter / Ctrl+J / backslash then Enter · New line".into(),
        "Esc Esc · Open /fork when idle with an empty draft".into(),
        "!command · Run a shell command without a model request".into(),
        "!!command · Run without adding to model context".into(),
        "// · Send a literal leading slash".into(),
        help(FULLSCREEN, "Toggle fullscreen"),
        help(THINKING, "Show or hide thinking"),
        help(EFFORT, "Cycle thinking effort"),
        format!(
            "{} · Choose a model; {} again for providers",
            label(MODELS),
            label(PROVIDERS)
        ),
        help(NEXT_MODEL, "Next model"),
        format!(
            "{} / {} · Previous model",
            label(PREV_MODEL),
            label(ALT_PREV_MODEL)
        ),
        #[cfg(unix)]
        help(SUSPEND, "Suspend Ion; run fg to resume"),
    ];
    let menus = [
        "Search menus: Esc · Clear filter, then go back or close".into(),
        "Search menus: Ctrl+U · Clear filter; Ctrl+C · Go back or close immediately".into(),
        "/model: → · Choose thinking effort and speed when available".into(),
        format!("/model: {} · Pin or unpin the default model", label(SAVE)),
        format!("/model: {} · Toggle favorite", label(FAVORITE)),
        format!(
            "/model: {} / {} · Reorder favorites",
            label(MOVE_UP),
            label(MOVE_DOWN)
        ),
        format!("/model: {} · Edit the model list", label(EDIT_LIST)),
        format!(
            "/model: {} / {} · Toggle provider filter menu",
            label(SCOPE),
            label(PROVIDER)
        ),
        format!(
            "/selected-models: {} / {} · Reorder; {} · Save",
            label(MOVE_UP),
            label(MOVE_DOWN),
            label(SAVE)
        ),
        format!(
            "/selected-models: {} · All; {} · Clear; {} · Provider",
            label(ALL),
            label(CLEAR_LIST),
            label(PROVIDER)
        ),
        format!(
            "/resume: {} · Named sessions only; {} · Switch folder scope",
            label(NAMED),
            label(SCOPE)
        ),
        format!("/resume: {} · Show or hide session file path", label(PATH)),
        format!(
            "/resume: {} · Sort by recent activity or newest created",
            label(SORT)
        ),
        format!("/changes: {} · Draft a revision", label(REVISE)),
    ];
    let editing = [
        "Ctrl+- · Undo",
        "Ctrl+B / Ctrl+F · Move left or right",
        "Ctrl+] / Ctrl+Alt+] · Jump forward or backward to a character",
        "Ctrl+A / Ctrl+E · Hard-line start or end",
        "Home / End · Visual-line start or end",
        "PageUp / PageDown · Page through the inline draft or fullscreen history",
        "Ctrl+U / Ctrl+K · Cut to start or end of line",
        "Ctrl+W / Alt+D · Cut previous or next word",
        "Ctrl+Y / Alt+Y · Restore cut text or cycle earlier cuts",
        "History / Fullscreen / Output: Drag over text · Copy selection (terminal clipboard)",
    ];
    draft
        .into_iter()
        .chain(
            Command::ALL
                .iter()
                .map(|cmd| format!("{} · {}", cmd.name, cmd.description)),
        )
        .chain(menus)
        .chain(editing.map(str::to_owned))
        .chain(super::super::history::shortcuts::help())
        .enumerate()
        .map(|(i, label)| PickerRow {
            id: Choice::Shortcut(i),
            label,
            available: true,
        })
        .collect()
}
