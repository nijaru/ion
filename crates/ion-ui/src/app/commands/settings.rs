use ion_agent::{Session, ToolCatalog};
use ion_harness::{
    SearchStatus,
    config::{SearchRoute, SearchSettings},
};

use super::{Choice, Menu, MenuScreen};
use crate::display::{margin, width};
use crate::list::{SettingValue, SettingsRow, paint_settings};
use crate::{Action, PickerRow, ToolSetting, TuiApp, TuiHost, UiPrefs};

pub(super) enum SearchEdit {
    Save,
    Add,
    Remove(usize),
    Swap(usize, usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) enum Setting {
    Tool(ToolSetting),
    SearchProviders,
    Ui(Preference),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) enum Preference {
    GroupTools,
    InlineDiffs,
    Tokens,
    CacheHit,
    Ttft,
    Tps,
    ShowThinking,
    AutoCompact,
    Fullscreen,
    Hints,
}

use Preference::*;
use Setting::{Tool, Ui};
use ToolSetting::*;

impl Setting {
    const SECTIONS: &'static [(&'static str, &'static [Self])] = &[
        (
            "tools",
            &[
                Tool(CodeExec),
                Tool(Subagents),
                Tool(FileSearch),
                Tool(WebSearch),
                Self::SearchProviders,
                Tool(WebFetch),
            ],
        ),
        (
            "display",
            &[
                Ui(GroupTools),
                Ui(InlineDiffs),
                Ui(ShowThinking),
                Ui(Fullscreen),
            ],
        ),
        ("status", &[Ui(Tokens), Ui(CacheHit), Ui(Ttft), Ui(Tps)]),
        ("context", &[Ui(AutoCompact), Ui(Hints)]),
    ];

    fn all() -> impl Iterator<Item = Self> {
        Self::SECTIONS
            .iter()
            .flat_map(|&(_, rows)| rows.iter().copied())
    }

    pub(super) fn section(query: &str) -> Option<&'static [Self]> {
        Self::SECTIONS
            .iter()
            .find_map(|&(name, settings)| name.eq_ignore_ascii_case(query).then_some(settings))
    }

    fn text(self) -> (&'static str, &'static str) {
        match self {
            Ui(GroupTools) => (
                "Group tool calls",
                "Group calls from the same model response",
            ),
            Ui(InlineDiffs) => (
                "Inline diffs",
                "Show edit and write previews. Ctrl+O expands tool output.",
            ),
            Ui(ShowThinking) => (
                "Show thinking",
                "Show model reasoning in the conversation (Ctrl+T)",
            ),
            Ui(Fullscreen) => ("Fullscreen default", "Save the layout. F10 is temporary."),
            Ui(Tokens) => (
                "Show tokens",
                "Show total input and output tokens in the status bar",
            ),
            Ui(CacheHit) => (
                "Cache hit rate",
                "Show the last request’s cache hit rate in the status bar",
            ),
            Ui(Ttft) => ("TTFT", "Time to first streamed output on the last request"),
            Ui(Tps) => (
                "Throughput",
                "Output tokens per second (tok/s) on the last stream",
            ),
            Ui(AutoCompact) => (
                "Auto-compaction",
                "Summarize older turns when context runs low",
            ),
            Ui(Hints) => (
                "Compaction hints",
                "Tell the model how much context remains. Applies next launch.",
            ),
            Self::SearchProviders => (
                "Search providers",
                "Choose and order routes. Each fallback may receive your query.",
            ),
            Tool(tool) => (
                tool.label(),
                match tool {
                    FileSearch => "Add grep, find and ls to search files without a shell",
                    WebSearch => "Search public sources using configured providers",
                    WebFetch => "Read pages directly from public websites",
                    CodeExec => "Use Python to combine tool calls",
                    Subagents => "Let the agent delegate tasks",
                },
            ),
        }
    }

    pub(in crate::app) fn enabled(self, mut prefs: UiPrefs, catalog: &ToolCatalog) -> Option<bool> {
        match self {
            Self::SearchProviders => None,
            Tool(tool) => tool.enabled(catalog),
            Ui(Hints) => Some(prefs.hints_override.unwrap_or(prefs.compaction_hints)),
            Ui(pref) => Some(*pref.flag(&mut prefs)),
        }
    }

    pub(in crate::app) fn lock_reason(self, app: &TuiApp) -> Option<&'static str> {
        match self {
            Tool(_) | Self::SearchProviders | Ui(AutoCompact | Hints)
                if app.session.snapshot.peer().is_some() =>
            {
                Some("Managed by ACP peer")
            }
            Ui(AutoCompact) if app.ui.auto_compact_locked => {
                Some("Auto-compaction disabled by --no-compaction")
            }
            Ui(Hints) if app.ui.hints_override.is_some() => {
                Some("Compaction hints locked by command-line flags")
            }
            Self::SearchProviders if !app.ui.editable_tools.contains(&WebSearch) => {
                Some("Web search is fixed by launch options")
            }
            Tool(tool) if !app.ui.editable_tools.contains(&tool) => Some(match tool {
                FileSearch => "File search tools fixed by launch options",
                CodeExec => "Code Mode is fixed by launch options",
                WebSearch => "Web search is fixed by launch options",
                WebFetch => "Web fetch is fixed by launch options",
                Subagents => "Subagents fixed by launch options",
            }),
            _ => None,
        }
    }

    pub(super) fn description(self) -> &'static str {
        self.text().1
    }
}

impl ToolSetting {
    // None means an explicit subset of a group is active.
    fn enabled(self, catalog: &ToolCatalog) -> Option<bool> {
        let names = self.names();
        match names
            .iter()
            .filter(|name| catalog.spec(name).is_some())
            .count()
        {
            0 => Some(false),
            n if n == names.len() => Some(true),
            _ => None,
        }
    }
}

impl Preference {
    fn flag(self, prefs: &mut UiPrefs) -> &mut bool {
        match self {
            GroupTools => &mut prefs.group_tools,
            InlineDiffs => &mut prefs.inline_diffs,
            Tokens => &mut prefs.show_tokens,
            CacheHit => &mut prefs.show_cache_hit,
            Ttft => &mut prefs.show_ttft,
            Tps => &mut prefs.show_tps,
            ShowThinking => &mut prefs.show_thinking,
            AutoCompact => &mut prefs.auto_compact,
            Fullscreen => &mut prefs.default_fullscreen,
            Hints => &mut prefs.compaction_hints,
        }
    }
}

impl Menu {
    // Size against the unfiltered catalog so moving the highlight or typing
    // a query doesn't move the filter and change the page size.
    pub(in crate::app) fn settings_help_rows(&self, w: u16, room: u16) -> u16 {
        let limit = usize::from(room.saturating_sub(3).clamp(1, 5));
        self.all_rows
            .iter()
            .filter_map(|row| {
                let Choice::Setting(setting) = row.id else {
                    return None;
                };
                Some(
                    crate::view::flow(setting.description(), w.max(1))
                        .take(limit)
                        .count() as u16,
                )
            })
            .max()
            .unwrap_or(1)
    }

    pub(in crate::app) fn paint_settings(
        &mut self,
        frame: &mut crate::Frame,
        list: std::ops::Range<u16>,
        ready: bool,
        prefs: UiPrefs,
        catalog: &ToolCatalog,
        search: Option<&SearchStatus>,
    ) {
        let chain = search.map(SearchStatus::chain).unwrap_or_default();
        let w = frame.size().0;
        let pad = margin(w);
        let empty = self.empty_text();
        // Scrolling a locked row out of view must not shift every value.
        let columns = self.all_rows.iter().fold((0, false), |(n, locked), row| {
            (n.max(width(&row.label, w) as u16), locked || !row.available)
        });
        self.picker.paint_with(
            frame,
            pad,
            list,
            Some(empty),
            ready,
            |frame, area, visible, selected| {
                let rows: Vec<_> = visible
                    .iter()
                    .enumerate()
                    .map(|(i, row)| {
                        let Choice::Setting(setting) = row.id else {
                            unreachable!("settings row")
                        };
                        let locked = !row.available;
                        let value = if let (Tool(WebSearch), Some(report)) = (setting, search) {
                            SettingValue::Text(&report.state)
                        } else {
                            match setting.enabled(prefs, catalog) {
                                Some(on) => SettingValue::Toggle { on, locked },
                                None if setting == Setting::SearchProviders => {
                                    SettingValue::Text(&chain)
                                }
                                None => SettingValue::Custom { locked },
                            }
                        };
                        SettingsRow {
                            label: &row.label,
                            value,
                            selected: selected == Some(i),
                        }
                    })
                    .collect();
                paint_settings(frame, area, pad, &rows, columns, Some(empty));
            },
        );
    }
}

impl TuiApp {
    pub(in crate::app) fn attach_tools(&mut self, session: &Session, host: &impl TuiHost) {
        self.ui.catalog = session.catalog().clone();
        self.ui.search_settings = host.search_settings();
        self.ui.editable_tools = Setting::all()
            .filter_map(|setting| match setting {
                Tool(tool) if !host.tool_locked(tool) => Some(tool),
                _ => None,
            })
            .collect();
    }

    pub(super) fn settings_menu(&mut self) {
        let rows = Setting::all()
            .filter(|setting| {
                *setting != Setting::SearchProviders
                    || (self.ui.search_settings.is_some() && self.session.snapshot.peer().is_none())
            })
            .filter(|setting| {
                self.session.snapshot.peer().is_none()
                    || !matches!(setting, Ui(Tokens | CacheHit | Ttft | Tps))
            })
            .map(|setting| PickerRow {
                id: Choice::Setting(setting),
                label: setting.text().0.into(),
                available: setting.lock_reason(self).is_none(),
            })
            .collect();
        self.ui.status = None;
        self.open_menu(MenuScreen::Settings, rows, None);
    }

    pub(in crate::app) fn change_setting(&mut self, setting: Setting, requested: Option<bool>) {
        if let Some(reason) = setting.lock_reason(self) {
            self.ui.status = Some(reason.into());
            return;
        }
        let mut prefs = self.ui_prefs();
        let current = match (setting, &self.ui.search_settings) {
            (Tool(WebSearch), Some(report)) => Some(report.selected),
            _ => setting.enabled(prefs, &self.ui.catalog.active()),
        };
        let enabled = requested.unwrap_or(current != Some(true));
        if current == Some(enabled) {
            return;
        }
        let pref = match setting {
            Tool(tool) => {
                if self.busy() {
                    self.ui.status = Some("Change tools when the session is idle".into());
                } else {
                    self.session
                        .actions
                        .push_back(Action::SetTool(tool, enabled));
                }
                return;
            }
            Setting::SearchProviders => {
                if self.busy() {
                    self.ui.status =
                        Some("Change search providers when the session is idle".into());
                    return;
                }
                if let Some(search) = &self.ui.search_settings {
                    let draft = search.settings.providers().to_vec();
                    let rows = route_rows(&draft, search);
                    self.push_menu(MenuScreen::SearchProviders(draft), rows, None);
                }
                return;
            }
            Ui(pref) => pref,
        };
        *pref.flag(&mut prefs) = enabled;
        self.apply_ui_prefs(prefs);
        self.ui.status = if pref == ShowThinking && self.session.menu.is_none() {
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
        self.session
            .actions
            .retain(|a| !matches!(a, Action::SaveUiPrefs(_)));
        self.session.actions.push_back(Action::SaveUiPrefs(prefs));
    }

    pub(super) fn edit_search(&mut self, edit: SearchEdit) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let MenuScreen::SearchProviders(draft) = &mut menu.screen else {
            return;
        };
        let Some(saved) = &self.ui.search_settings else {
            return;
        };
        let selected = menu.picker.selected().map(|row| row.id.clone());
        match edit {
            SearchEdit::Save => {
                match SearchSettings::new(draft.clone()) {
                    Err(err) => menu.warning = Some(err),
                    Ok(settings) => {
                        if settings != saved.settings {
                            self.session.actions.push_back(Action::SetSearch(settings))
                        }
                        self.return_menu();
                    }
                }
                return;
            }
            SearchEdit::Swap(i, j) => draft.swap(i, j),
            SearchEdit::Remove(i) => {
                draft.remove(i);
            }
            SearchEdit::Add => {
                let Some(Choice::SearchRoute(route)) = &selected else {
                    return;
                };
                draft.push(route.clone());
            }
        }
        menu.all_rows = route_rows(draft, saved);
        menu.filter(selected);
    }
}

#[test]
fn search_picker_offers_implemented_routes_even_without_credentials() {
    let rows = route_rows(&[], &SearchStatus::default());
    let offered = |id| {
        rows.iter().any(|row| {
            row.available && matches!(&row.id, Choice::SearchRoute(r) if r.provider().id() == id)
        })
    };
    let ids = [
        "native",
        "parallel/turbo",
        "parallel/fast",
        "parallel/basic",
        "parallel/advanced",
        "exa/lite",
        "exa/auto",
        "brave",
        "firecrawl",
        "openai-codex",
        "openai",
        "anthropic",
        "gemini",
        "deepseek",
        "openrouter",
    ];
    assert_eq!(rows.len(), ids.len());
    assert!(ids.into_iter().all(offered));
    assert!(rows.iter().all(|row| !row.label.contains("://")));
    assert!(
        rows.iter()
            .any(|row| row.label == "+ OpenAI Codex · subscription · missing credential")
    );
}

fn route_rows(draft: &[SearchRoute], saved: &SearchStatus) -> Vec<PickerRow<Choice>> {
    let mut options = saved.options().to_vec();
    options.sort_by_key(|(route, _)| draft.iter().position(|r| r == route).unwrap_or(usize::MAX));
    options
        .into_iter()
        .enumerate()
        .map(|(i, (route, entry))| {
            let n = if i < draft.len() {
                format!("{}.", i + 1)
            } else {
                "+".into()
            };
            let label = format!("{n} {} · {} · {}", entry.label, entry.billing, entry.status);
            PickerRow {
                id: Choice::SearchRoute(route),
                label,
                available: true,
            }
        })
        .collect()
}
