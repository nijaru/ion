use crate::{PickerRow, TuiApp, UiPrefs};

use super::{Choice, MenuKind};
use crate::{Action, ToolSetting};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) enum Setting {
    GroupTools,
    InlineDiffs,
    Tokens,
    CacheHit,
    Ttft,
    Tps,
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
    const SECTIONS: &'static [(&'static str, &'static [Self])] = &[
        (
            "tools",
            &[
                Self::CodeExec,
                Self::Subagents,
                Self::FileSearch,
                Self::WebSearch,
                Self::WebFetch,
            ],
        ),
        (
            "display",
            &[
                Self::GroupTools,
                Self::InlineDiffs,
                Self::ShowThinking,
                Self::Fullscreen,
            ],
        ),
        (
            "status",
            &[Self::Tokens, Self::CacheHit, Self::Ttft, Self::Tps],
        ),
        ("context", &[Self::AutoCompact, Self::Hints]),
    ];

    pub(super) fn section(query: &str) -> Option<&'static [Self]> {
        Self::SECTIONS
            .iter()
            .find_map(|&(name, settings)| name.eq_ignore_ascii_case(query).then_some(settings))
    }

    fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::GroupTools => (
                "Group tool calls",
                "Group calls from the same model response",
            ),
            Self::InlineDiffs => (
                "Inline diffs",
                "Show edit and write previews. Ctrl+O expands tool output.",
            ),
            Self::ShowThinking => (
                "Show thinking",
                "Show model reasoning in the conversation (Ctrl+T)",
            ),
            Self::Fullscreen => ("Fullscreen default", "Save the layout. F10 is temporary."),
            Self::Tokens => (
                "Show tokens",
                "Show total input and output tokens in the status bar",
            ),
            Self::CacheHit => (
                "Cache hit rate",
                "Show the last request’s cache hit rate in the status bar",
            ),
            Self::Ttft => ("TTFT", "Time to first streamed output on the last request"),
            Self::Tps => (
                "Throughput",
                "Output tokens per second (tok/s) on the last stream",
            ),
            Self::AutoCompact => (
                "Auto-compaction",
                "Summarize older turns when context runs low",
            ),
            Self::Hints => (
                "Compaction hints",
                "Tell the model how much context remains. Applies next launch.",
            ),
            Self::FileSearch => (
                "File search tools",
                "Add grep, find and ls to search files without a shell",
            ),
            Self::WebSearch => ("Web search", "Search the web with Firecrawl"),
            Self::WebFetch => ("Web fetch", "Read pages directly from public websites"),
            Self::CodeExec => ("Code Mode", "Use Python to combine tool calls"),
            Self::Subagents => ("Subagents", "Let the agent delegate tasks"),
        }
    }

    fn flag(self, prefs: &mut UiPrefs) -> &mut bool {
        match self {
            Self::GroupTools => &mut prefs.group_tools,
            Self::InlineDiffs => &mut prefs.inline_diffs,
            Self::Tokens => &mut prefs.show_tokens,
            Self::CacheHit => &mut prefs.show_cache_hit,
            Self::Ttft => &mut prefs.show_ttft,
            Self::Tps => &mut prefs.show_tps,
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
        self.text().1
    }
}

impl TuiApp {
    pub(super) fn settings_menu(&mut self) {
        let rows: Vec<_> = Setting::SECTIONS
            .iter()
            .flat_map(|&(_, rows)| rows.iter().copied())
            .map(|setting| PickerRow {
                id: Choice::Setting(setting),
                label: setting.text().0.into(),
                available: setting.lock_reason(self).is_none(),
            })
            .collect();
        self.status = None;
        self.open_menu(MenuKind::Settings, rows, None);
    }

    pub(in crate::app) fn change_setting(&mut self, setting: Setting, requested: Option<bool>) {
        if let Some(reason) = setting.lock_reason(self) {
            self.status = Some(reason.into());
            return;
        }
        let mut prefs = self.ui_prefs();
        let current = if setting == Setting::FileSearch {
            self.file_search
        } else {
            Some(setting.enabled(prefs))
        };
        let enabled = requested.unwrap_or(current != Some(true));
        if current == Some(enabled) {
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
                self.actions.push_back(Action::SetTool(tool, enabled));
            }
            return;
        }
        *setting.flag(&mut prefs) = enabled;
        self.apply_ui_prefs(prefs);
        self.status = if setting == Setting::ShowThinking && self.menu.is_none() {
            Some(
                match (enabled, self.inline()) {
                    (true, true) => "Thinking shown · F10 for full history",
                    (true, false) => "Thinking shown",
                    (false, _) => "Thinking hidden",
                }
                .into(),
            )
        } else {
            None
        };
        self.actions
            .retain(|a| !matches!(a, Action::SaveUiPrefs(_)));
        self.actions.push_back(Action::SaveUiPrefs(prefs));
    }
}
