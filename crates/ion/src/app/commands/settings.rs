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
            "Tool grouping",
            "Fold consecutive tool calls into a compact tree",
        ),
        (
            Self::InlineDiffs,
            "Inline edit diffs",
            "Show colored diff hunks inline under edits",
        ),
        (
            Self::Tokens,
            "Status: tokens",
            "Show cumulative ↑in ↓out tokens in status bar",
        ),
        (
            Self::CacheHit,
            "Status: cache hit %",
            "Show latest prompt cache hit rate in status bar",
        ),
        (
            Self::ShowThinking,
            "Show thinking",
            "Show model reasoning blocks inline (also Ctrl+T)",
        ),
        (
            Self::AutoCompact,
            "Auto-compaction",
            "Automatically compact near context limit",
        ),
        (
            Self::Subagents,
            "Subagents",
            "Allow delegation to child sessions",
        ),
        (
            Self::CodeExec,
            "Code Mode",
            "Run bounded Python with access to enabled tools",
        ),
        (
            Self::WebSearch,
            "Web search",
            "Send public queries to Firecrawl (keyless)",
        ),
        (
            Self::WebFetch,
            "Web fetch",
            "Read public URLs directly, without credentials",
        ),
        (
            Self::FileSearch,
            "File search tools",
            "Add grep, find and ls. Bash can still search when enabled.",
        ),
        (
            Self::Fullscreen,
            "Startup: Default fullscreen",
            "Next launch unless --inline or --fullscreen; F10 is temporary",
        ),
        (
            Self::Hints,
            "Startup: Compaction hints",
            "Send context usage hints to the model on future launches",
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
                Some("File search tools fixed by launch options")
            }
            Self::CodeExec if app.code_exec_locked => Some("Code Mode is fixed by launch options"),
            Self::WebSearch if app.web_search_locked => {
                Some("Web search is fixed by launch options")
            }
            Self::WebFetch if app.web_fetch_locked => Some("Web fetch is fixed by launch options"),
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
