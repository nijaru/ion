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
}

impl Setting {
    const ALL: [(Self, &'static str, &'static str); 6] = [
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
    ];

    fn flag(self, prefs: &mut UiPrefs) -> &mut bool {
        match self {
            Self::GroupTools => &mut prefs.group_tools,
            Self::InlineDiffs => &mut prefs.inline_diffs,
            Self::Tokens => &mut prefs.show_tokens,
            Self::CacheHit => &mut prefs.show_cache_hit,
            Self::ShowThinking => &mut prefs.show_thinking,
            Self::AutoCompact => &mut prefs.auto_compact,
        }
    }

    pub fn value(self, mut prefs: UiPrefs) -> &'static str {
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
                label: label.into(),
                available: setting != Setting::AutoCompact || !self.auto_compact_locked,
            })
            .collect();
        self.status = None;
        self.open_menu(MenuKind::Settings, rows, None);
    }

    pub(in crate::app) fn toggle_setting(&mut self, setting: Setting) {
        if setting == Setting::AutoCompact && self.auto_compact_locked {
            self.status = Some("Auto-compaction disabled by --no-compaction".into());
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
