use crate::{PickerRow, TuiApp, UiPrefs};

use super::{Choice, MenuKind};
use crate::{Action, ToolSetting};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) enum Setting {
    GroupTools,
    InlineDiffs,
    Tokens,
    CacheHit,
    ShowThinking,
    AutoCompact,
    Subagents,
    CodeExec,
    WebSearch,
    WebFetch,
    FileSearch,
    Fullscreen,
    Hints,
}

impl Setting {
    const ALL: [(Self, &'static str, &'static str); 13] = [
        (
            Self::GroupTools,
            "Group tool calls",
            "Collapse consecutive tool calls",
        ),
        (
            Self::InlineDiffs,
            "Inline diffs",
            "Show changes below each edit",
        ),
        (
            Self::Tokens,
            "Tokens",
            "Show total input and output tokens in the status bar",
        ),
        (
            Self::CacheHit,
            "Cache hit rate",
            "Show the cached share of the last input in the status bar",
        ),
        (
            Self::ShowThinking,
            "Show thinking",
            "Show model reasoning in the conversation (Ctrl+T)",
        ),
        (
            Self::AutoCompact,
            "Auto-compaction",
            "Summarize older turns when context runs low",
        ),
        (Self::Subagents, "Subagents", "Let the agent delegate tasks"),
        (
            Self::CodeExec,
            "Code Mode",
            "Use Python to combine tool calls",
        ),
        (
            Self::WebSearch,
            "Web search",
            "Search the web with Firecrawl",
        ),
        (
            Self::WebFetch,
            "Read URLs",
            "Read pages directly from public websites",
        ),
        (Self::FileSearch, "File search", "Add grep, find and ls"),
        (
            Self::Fullscreen,
            "Fullscreen",
            "Start in fullscreen next time. F10 switches now.",
        ),
        (
            Self::Hints,
            "Compaction hints",
            "Tell the model how much context remains. Applies next launch.",
        ),
    ];

    fn flag(self, prefs: &mut UiPrefs) -> &mut bool {
        match self {
            Self::GroupTools => &mut prefs.group_tools,
            Self::InlineDiffs => &mut prefs.inline_diffs,
            Self::Tokens => &mut prefs.show_tokens,
            Self::CacheHit => &mut prefs.show_cache_hit,
            Self::ShowThinking => &mut prefs.show_thinking,
            Self::AutoCompact => &mut prefs.auto_compact,
            Self::Subagents => &mut prefs.subagents,
            Self::CodeExec => &mut prefs.code_exec,
            Self::WebSearch => &mut prefs.web_search,
            Self::WebFetch => &mut prefs.web_fetch,
            Self::FileSearch => &mut prefs.file_search,
            Self::Fullscreen => &mut prefs.default_fullscreen,
            Self::Hints => &mut prefs.compaction_hints,
        }
    }

    pub(in crate::app) fn enabled(self, mut prefs: UiPrefs) -> bool {
        if self == Self::Hints
            && let Some(on) = prefs.hints_override
        {
            return on;
        }
        *self.flag(&mut prefs)
    }

    pub(in crate::app) fn lock_reason(self, app: &TuiApp) -> Option<&'static str> {
        match self {
            Self::AutoCompact if app.auto_compact_locked => {
                Some("Auto-compaction disabled by --no-compaction")
            }
            Self::Hints if app.hints_override.is_some() => {
                Some("Compaction hints locked by command-line flags")
            }
            Self::FileSearch if app.file_search_locked => {
                Some("File search fixed by launch options")
            }
            Self::CodeExec if app.code_exec_locked => Some("Code Mode is fixed by launch options"),
            Self::WebSearch if app.web_search_locked => {
                Some("Web search is fixed by launch options")
            }
            Self::WebFetch if app.web_fetch_locked => Some("Read URLs is fixed by launch options"),
            Self::Subagents if app.subagents_locked => Some("Subagents fixed by launch options"),
            _ => None,
        }
    }

    pub(super) fn description(self) -> &'static str {
        Self::ALL[self as usize].2
    }
}

impl TuiApp {
    pub(super) fn settings_menu(&mut self) {
        let mut rows: Vec<_> = Setting::ALL
            .into_iter()
            .map(|(setting, label, _)| PickerRow {
                id: Choice::Setting(setting),
                label: label.into(),
                available: setting.lock_reason(self).is_none(),
            })
            .collect();
        rows.insert(
            Setting::AutoCompact as usize,
            PickerRow {
                id: Choice::SelectedModels,
                label: "Selected models".into(),
                available: true,
            },
        );
        self.status = None;
        self.open_menu(MenuKind::Settings, rows, None);
    }

    pub(in crate::app) fn toggle_setting(&mut self, setting: Setting) {
        if let Some(reason) = setting.lock_reason(self) {
            self.status = Some(reason.into());
            return;
        }
        if let Some(tool) = match setting {
            Setting::Subagents => Some(ToolSetting::Subagents),
            Setting::CodeExec => Some(ToolSetting::CodeExec),
            Setting::WebSearch => Some(ToolSetting::WebSearch),
            Setting::WebFetch => Some(ToolSetting::WebFetch),
            Setting::FileSearch => Some(ToolSetting::FileSearch),
            _ => None,
        } {
            if self.busy() {
                self.status = Some("Change tools when the session is idle".into());
            } else {
                self.actions
                    .push_back(Action::SetTool(tool, !setting.enabled(self.ui_prefs())));
            }
            return;
        }
        let mut prefs = self.ui_prefs();
        let flag = setting.flag(&mut prefs);
        *flag = !*flag;
        self.apply_ui_prefs(prefs);
        self.status = None;
        self.actions
            .retain(|a| !matches!(a, Action::SaveUiPrefs(_)));
        self.actions.push_back(Action::SaveUiPrefs(prefs));
    }
}
