use crate::{PickerRow, TuiApp, UiPrefs};

use super::{Choice, MenuKind};
use crate::Action;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) enum Setting {
    GroupTools,
    InlineDiffs,
    Tokens,
    CacheHit,
    ShowThinking,
    AutoCompact,
    Subagents,
    Fullscreen,
    Hints,
}

impl Setting {
    const ALL: [(Self, &'static str, &'static str); 9] = [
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

    pub(super) fn startup(self) -> bool {
        matches!(self, Self::Fullscreen | Self::Hints)
    }

    fn flag(self, prefs: &mut UiPrefs) -> &mut bool {
        match self {
            Self::GroupTools => &mut prefs.group_tools,
            Self::InlineDiffs => &mut prefs.inline_diffs,
            Self::Tokens => &mut prefs.show_tokens,
            Self::CacheHit => &mut prefs.show_cache_hit,
            Self::ShowThinking => &mut prefs.show_thinking,
            Self::AutoCompact => &mut prefs.auto_compact,
            Self::Subagents => &mut prefs.subagents,
            Self::Fullscreen => &mut prefs.default_fullscreen,
            Self::Hints => &mut prefs.compaction_hints,
        }
    }

    pub fn value(self, mut prefs: UiPrefs) -> &'static str {
        if self == Self::Hints
            && let Some(on) = prefs.hints_override
        {
            return if on { "on" } else { "off" };
        }
        if *self.flag(&mut prefs) { "on" } else { "off" }
    }

    pub(super) fn description(self) -> &'static str {
        Self::ALL[self as usize].2
    }
}

impl TuiApp {
    pub(super) fn settings_menu(&mut self) {
        let rows = Setting::ALL
            .into_iter()
            .map(|(setting, label, _)| PickerRow {
                id: Choice::Setting(setting),
                label: if setting == Setting::Hints && self.hints_override.is_some() {
                    format!("{label} (CLI locked {})", setting.value(self.ui_prefs()))
                } else {
                    label.into()
                },
                available: match setting {
                    Setting::AutoCompact => !self.auto_compact_locked,
                    Setting::Subagents => !self.subagents_locked,
                    _ => true,
                },
            })
            .collect();
        self.status = None;
        self.open_menu(MenuKind::Settings, rows, None);
        if let Some(menu) = &mut self.menu {
            menu.filter(None);
        }
    }

    pub(in crate::app) fn toggle_setting(&mut self, setting: Setting) {
        if setting == Setting::AutoCompact && self.auto_compact_locked {
            self.status = Some("Auto-compaction disabled by --no-compaction".into());
            return;
        }
        if setting == Setting::Hints && self.hints_override.is_some() {
            self.status = Some("Compaction hints locked by command-line flags".into());
            return;
        }
        if setting == Setting::Subagents {
            if self.subagents_locked {
                self.status = Some("Subagents are unavailable in this session".into());
            } else if self.busy() {
                self.status = Some("Change subagents when the session is idle".into());
            } else {
                self.actions
                    .push_back(Action::SetSubagents(!self.subagents));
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
