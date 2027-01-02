use super::{Choice, Command, Menu, MenuScreen, PickerRow};
use crate::app::keys::*;

impl Menu {
    pub(super) fn enter_label(&self) -> Option<&'static str> {
        let id = &self.picker.selected()?.id;
        Some(match id {
            Choice::Agent(..) => "switch",
            Choice::Pick(pick) => pick.enter_label(),
            Choice::Session(_) if Some(id) == self.active.as_ref() => "return",
            Choice::Session(_) => "resume",
            Choice::MoreSessions => "load more",
            Choice::Navigate(target) => target.enter_label(),
            Choice::Recall(_) => "recall",
            Choice::Template(_) => "insert",
            Choice::Command(_) | Choice::ReportedChange(_) | Choice::PublishedChange { .. } => {
                "inspect"
            }
            Choice::Job(_) | Choice::Provider(_) => "manage",
            Choice::SendLine(_) if matches!(self.screen, MenuScreen::ControlInput) => "send",
            Choice::SendLine(_) => "compose",
            Choice::Login(_) => "sign in",
            Choice::Logout(_) => "remove",
            Choice::Browse(_) => "browse",
            Choice::Connect(_) => "connect",
            Choice::ModelProvider(_) => "filter",
            Choice::AddProvider => "add",
            _ => "select",
        })
    }
}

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
        help(
            EFFORT,
            "Thinking: press again to cycle, or confirm after moving",
        ),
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
        "/model: Enter · Use saved defaults or choose available options".into(),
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
        "/changes: ← / → · Inspect the nearest Bash result recorded before / after, not proof of verification".into(),
        format!(
            "/changes: {} · Draft a revision for published paths",
            label(REVISE)
        ),
    ];
    let editing = [
        "Ctrl+- · Undo",
        "Ctrl+B / Ctrl+F · Move left or right",
        "Ctrl+] / Ctrl+Alt+] · Jump forward or backward to a character",
        "Ctrl+A / Ctrl+E · Hard-line start or end",
        "Home/End or Cmd+←/→ · Visual-line start or end",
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
