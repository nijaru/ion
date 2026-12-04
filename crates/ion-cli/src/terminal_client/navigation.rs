//! Saved-Session browsing and committed-Turn fork boundaries.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ion_ai::Message;
use ion_app::{SessionBrowseEntry, SessionControl, SessionSummary};
use ion_core::{ForkPoint, TurnEndReason, TurnSummary};

use super::session_search::MessageSearch;
use super::{
    EditorDraft, Frontend, picker::Picker, picker::PickerItem, picker::PickerValue,
    short_session_id,
};
use crate::display_text::fit_line;

const MAX_MODEL_METADATA_WIDTH: usize = 96;

pub(super) struct ContextPickerValue {
    expected: ion_core::ContextPosition,
    head_entry: u64,
    restore: Option<Message>,
}

impl ContextPickerValue {
    fn new(expected: ion_core::ContextPosition, point: ion_core::ContextPoint) -> Self {
        Self {
            expected,
            head_entry: point.head_entry,
            restore: point.restore_input.then_some(point.message),
        }
    }
}

pub(super) fn apply_context(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    value: ContextPickerValue,
) -> Result<()> {
    super::session_io::start_binding(
        runtime,
        ui,
        ion_app::BindingChange::NavigateContext {
            expected: value.expected,
            head_entry: value.head_entry,
        },
        value.restore,
    )
}

pub(super) fn tree(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    args: &str,
) -> Result<()> {
    let entry = (!args.is_empty())
        .then(|| args.parse::<u64>().context("use /tree [ENTRY]"))
        .transpose()?;
    let reader = runtime.session().reader()?;
    if let Some(entry) = entry {
        ui.session_io
            .start_binding_read(runtime.session(), async move {
                reader
                    .map_context_points(Some(entry), ContextPickerValue::new, |_, mut targets| {
                        let target = targets.pop().context(
                            "selected message does not exist or is not a complete boundary",
                        )?;
                        Ok(super::session_io::ReadOutput::Context(target))
                    })
                    .await?
            })
    } else {
        ui.session_io.start(runtime.session(), async move {
            reader
                .map_context_points(None, context_item, tree_picker)
                .await?
        })
    }
}

fn context_item(expected: ion_core::ContextPosition, point: ion_core::ContextPoint) -> PickerItem {
    let metadata = format!(
        "{} entry {} · {}",
        if point.selected_path {
            "[path]"
        } else {
            "[alternative]"
        },
        point.entry,
        if point.restore_input {
            "edit before"
        } else if point.message.role == ion_ai::Role::Tool {
            "after tool group"
        } else {
            "continue after"
        },
    );
    PickerItem {
        label: format!(
            "{metadata} · {}",
            plain(&crate::preview_input(&point.message))
        ),
        detail: Some("Changes model context only; workspace files remain current".into()),
        value: PickerValue::Context {
            search: MessageSearch::new(&point.message, &metadata),
            target: ContextPickerValue::new(expected, point),
        },
    }
}

fn tree_picker(
    expected: ion_core::ContextPosition,
    mut items: Vec<PickerItem>,
) -> Result<super::session_io::ReadOutput> {
    anyhow::ensure!(!items.is_empty(), "no messages to explore");
    items.reverse();
    // A message boundary can precede the selected head's metadata. Keeping the
    // current context must not navigate to that boundary or rebind the runtime.
    items.insert(
        0,
        PickerItem {
            label: "Current context · keep selection".into(),
            detail: Some(format!(
                "Opened at head entry {}; accepting leaves context and workspace files unchanged",
                expected.head_entry,
            )),
            value: PickerValue::KeepContext,
        },
    );
    Ok(super::session_io::ReadOutput::Picker(Box::new(Picker {
        title: "Explore context (files unchanged)",
        query: String::new(),
        selected: 0,
        items,
    })))
}

pub(super) struct ForkPickerValue {
    pub point: ForkPoint,
    pub restore: Option<Message>,
}

pub(super) fn apply_fork(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    value: ForkPickerValue,
) -> Result<()> {
    super::session_io::start_binding(
        runtime,
        ui,
        ion_app::BindingChange::ForkSession(value.point),
        value.restore,
    )
}

pub(super) fn resume(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    args: &str,
) -> Result<()> {
    anyhow::ensure!(
        runtime.session().is_persisted(),
        "cannot reopen a saved Session in a nonpersistent invocation"
    );
    if args.is_empty() {
        let catalog = runtime.catalog().clone();
        let current = runtime.session().id().to_string();
        ui.pickers
            .open_sessions(catalog, super::picker::SessionBrowser::Active(current));
    } else {
        let catalog = runtime.catalog().clone();
        let value = if args.starts_with('"') {
            serde_json::from_str::<String>(args)
                .context("invalid JSON-quoted Session path")?
                .into()
        } else {
            std::path::PathBuf::from(args)
        };
        let io = runtime.session().io()?;
        let stop = ui.termination.child_token();
        ui.session_io
            .start_binding_read(runtime.session(), async move {
                io.run(move |_| {
                    Ok((|| {
                        let (path, id) = catalog.resolve_launch(value, &stop)?;
                        let path = path.canonicalize()?;
                        let id = match id {
                            Some(id) => id,
                            None => ion_core::Session::inspect_id(&path)?,
                        };
                        Ok(super::session_io::ReadOutput::Switch { path, id })
                    })())
                })
                .await?
            })?;
    }
    Ok(())
}

pub(super) fn fork(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    args: &str,
) -> Result<()> {
    read_fork(runtime, ui, args, false)
}

pub(super) fn fork_after(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    args: &str,
) -> Result<()> {
    read_fork(runtime, ui, args, true)
}

fn read_fork(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    args: &str,
    after: bool,
) -> Result<()> {
    let turn = (!args.is_empty())
        .then(|| args.parse::<u64>().context("use /fork[-after] [TURN]"))
        .transpose()?;
    if let Some(turn) = turn {
        if after {
            // Binding preflight resolves the exact closure; no draft is needed.
            return apply_fork(
                runtime,
                ui,
                ForkPickerValue {
                    point: ForkPoint::AfterTurn(turn),
                    restore: None,
                },
            );
        }
        let reader = runtime.session().reader()?;
        ui.session_io
            .start_binding_read(runtime.session(), async move {
                reader
                    .map_turns(
                        Some(turn),
                        false,
                        |turn| turn.input,
                        move |mut inputs| {
                            let input = inputs.pop().context("selected Turn does not exist")?;
                            Ok(super::session_io::ReadOutput::Fork(ForkPickerValue {
                                point: ForkPoint::BeforeTurn(turn),
                                restore: Some(input),
                            }))
                        },
                    )
                    .await?
            })
    } else {
        let reader = runtime.session().reader()?;
        ui.session_io.start(runtime.session(), async move {
            reader
                .map_turns(
                    None,
                    after,
                    move |turn| fork_item(turn, after),
                    move |items| fork_picker(items.into_iter().flatten().collect(), after),
                )
                .await?
        })
    }
}

fn fork_picker(items: Vec<PickerItem>, after: bool) -> Result<super::session_io::ReadOutput> {
    anyhow::ensure!(!items.is_empty(), "no complete Turn boundaries to fork");
    Ok(super::session_io::ReadOutput::Picker(Box::new(Picker {
        title: if after {
            "Fork after Turn"
        } else {
            "Fork before Turn"
        },
        query: String::new(),
        selected: items.len() - 1,
        items,
    })))
}

fn fork_item(item: TurnSummary, after: bool) -> Option<PickerItem> {
    let (metadata, point) = if after {
        let end = item.end.as_ref()?;
        (
            format!("Turn {}  ended {}", item.turn, turn_end_label(end)),
            ForkPoint::AfterTurn(item.turn),
        )
    } else {
        (
            format!("Turn {}", item.turn),
            ForkPoint::BeforeTurn(item.turn),
        )
    };
    Some(PickerItem {
        label: format!("{metadata}  {}", plain(&crate::preview_input(&item.input))),
        detail: None,
        value: PickerValue::Fork {
            search: MessageSearch::new(&item.input, &metadata),
            target: ForkPickerValue {
                point,
                restore: (!after).then_some(item.input),
            },
        },
    })
}

pub(super) fn session_items(
    sessions: Vec<SessionBrowseEntry>,
    current_id: Option<&str>,
    show_cwd: bool,
    now: SystemTime,
) -> Vec<PickerItem> {
    let current_id = current_id.and_then(|id| id.parse::<uuid::Uuid>().ok());
    sessions
        .into_iter()
        .map(
            |SessionBrowseEntry {
                 summary: session,
                 conversation,
             }| {
                let is_current = current_id == Some(session.id);
                let mut label = session_label(&session, is_current);
                let mut detail = session_detail(&session, is_current, now);
                if show_cwd && let Some(cwd) = &session.cwd {
                    let cwd = plain(&cwd.display().to_string());
                    label.push_str(&format!("  {cwd}"));
                    detail.push_str(&format!("\nfolder {cwd}"));
                }
                PickerItem {
                    label,
                    detail: Some(detail),
                    value: PickerValue::Session {
                        search: super::session_search::SessionSearch::new(&session, conversation),
                        path: session.path,
                        id: session.id,
                        updated: session.updated,
                    },
                }
            },
        )
        .collect()
}

fn session_label(session: &SessionSummary, current: bool) -> String {
    let mut parts = vec![short_session_id(&session.id.to_string()).to_owned()];
    if let Some(name) = session.name.as_deref().filter(|name| !name.is_empty()) {
        parts.push(plain(name));
    }
    if let Some(preview) = session
        .preview
        .as_deref()
        .filter(|preview| !preview.is_empty())
    {
        parts.push(plain(preview));
    }
    format!(
        "{}{}",
        if current { "[current] " } else { "" },
        parts.join("  ")
    )
}

fn session_detail(session: &SessionSummary, current: bool, now: SystemTime) -> String {
    let model = session.model.as_ref().map_or_else(
        || "unknown".to_owned(),
        |model| {
            let identity = format!("{}/{}", plain(&model.provider), plain(&model.model));
            fit_line(&identity, MAX_MODEL_METADATA_WIDTH)
        },
    );
    let mut detail = format!(
        "id {}{} · {} turn(s)\nmodel {} · {}",
        session.id,
        if current { " · current Session" } else { "" },
        session.turns,
        model,
        activity_label(session.updated, now)
    );
    if let Some(prompt) = session.latest_prompt.as_deref()
        && Some(prompt) != session.preview.as_deref()
    {
        detail.push_str("\nlatest prompt: ");
        detail.push_str(&plain(prompt));
    }
    detail
}

fn activity_label(updated: SystemTime, now: SystemTime) -> String {
    let relative = match updated.duration_since(now) {
        Ok(ahead) => format!("in {}", duration_label(ahead)),
        Err(error) => format!("{} ago", duration_label(error.duration())),
    };
    let Ok(since_epoch) = updated.duration_since(UNIX_EPOCH) else {
        return format!("file activity time unknown ({relative})");
    };
    let Some(timestamp) = utc_timestamp(since_epoch.as_secs()) else {
        return format!("file activity time unknown ({relative})");
    };
    format!("file activity {timestamp} UTC ({relative})")
}

fn duration_label(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0 => "under 1s".into(),
        1..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

pub(super) fn utc_timestamp(seconds: u64) -> Option<String> {
    let days = i64::try_from(seconds / 86_400).ok()?;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600;
    let minute = remainder % 3_600 / 60;
    let second = remainder % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
    ))
}

// Howard Hinnant's proleptic Gregorian conversion, with day zero at 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

fn turn_end_label(end: &TurnEndReason) -> String {
    match end {
        TurnEndReason::Completed => "completed".into(),
        TurnEndReason::Cancelled => "cancelled".into(),
        TurnEndReason::Interrupted => "interrupted".into(),
        TurnEndReason::Failed(error) => format!("failed: {}", plain(error)),
    }
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ion_ai::{Content, ModelRef, Reasoning, Role};

    use super::*;

    fn input(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![Content::Text(text.into())],
            provider_replay: None,
        }
    }

    fn fork_items(turns: Vec<TurnSummary>, after: bool) -> Vec<PickerItem> {
        turns
            .into_iter()
            .filter_map(|turn| fork_item(turn, after))
            .collect()
    }

    fn turn(turn: u64, end: Option<TurnEndReason>) -> TurnSummary {
        TurnSummary {
            turn,
            reasoning: Reasoning::ProviderDefault,
            input: input(&format!("request {turn}")),
            model: ModelRef {
                provider: "smoke".into(),
                model: "model".into(),
            },
            end,
        }
    }

    fn summary(name: &str, model: Option<ModelRef>, updated: SystemTime) -> SessionSummary {
        SessionSummary {
            id: "019abcde-f012-3456-789a-bcdef0123456".parse().unwrap(),
            path: "/state/session.sqlite".into(),
            cwd: Some("/workspace".into()),
            name: Some(name.into()),
            preview: Some("first prompt\nsecond line".into()),
            latest_prompt: None,
            model,
            turns: 3,
            updated,
        }
    }

    #[test]
    fn fork_pickers_open_on_the_newest_eligible_turn() {
        for (after, expected) in [(false, 3), (true, 2)] {
            let turns = vec![
                turn(1, Some(TurnEndReason::Completed)),
                turn(2, Some(TurnEndReason::Cancelled)),
                turn(3, None),
            ];
            let super::super::session_io::ReadOutput::Picker(picker) =
                fork_picker(fork_items(turns, after), after).unwrap()
            else {
                panic!("expected a fork picker");
            };
            assert!(picker.items[0].label.starts_with("Turn 1 "));
            let PickerValue::Fork { target, .. } = &picker.items[picker.selected].value else {
                panic!("expected a fork target");
            };
            if after {
                assert!(matches!(target.point, ForkPoint::AfterTurn(turn) if turn == expected));
                assert!(target.restore.is_none());
            } else {
                assert!(matches!(target.point, ForkPoint::BeforeTurn(turn) if turn == expected));
                assert_eq!(target.restore.as_ref(), Some(&input("request 3")));
            }
        }
    }

    #[test]
    fn fork_search_finds_full_multiline_inputs_instead_of_only_preview_labels() {
        let mut source = turn(1, Some(TurnEndReason::Completed));
        source.input = input(&format!(
            "{}\nRésumé TARGET_α\nlast line",
            "common heading ".repeat(16)
        ));
        let original = source.input.clone();
        for items in [
            fork_items(vec![source.clone()], false),
            fork_items(vec![source], true),
        ] {
            let picker = super::super::picker::Picker {
                title: "Fork fixture",
                query: "résumé target_α".into(),
                selected: 0,
                items,
            };
            assert_eq!(
                picker.matches(false, None),
                vec![0],
                "search must not stop at the first preview line"
            );
            assert!(
                !picker.items[0].label.contains("TARGET_α"),
                "compact preview remains bounded"
            );
            let PickerValue::Fork { target, .. } = &picker.items[0].value else {
                panic!("expected a fork target");
            };
            match target.point {
                ForkPoint::BeforeTurn(1) => assert_eq!(target.restore.as_ref(), Some(&original)),
                ForkPoint::AfterTurn(1) => assert!(target.restore.is_none()),
                _ => panic!("search changed the captured fork boundary"),
            }
        }
    }

    #[test]
    fn saved_session_presentation_marks_current_and_reports_existing_facts() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let recent = now - Duration::from_secs(125);
        let item = session_items(
            vec![SessionBrowseEntry {
                summary: summary("Named\u{1b}[31m task", None, recent),
                conversation: String::new(),
            }],
            Some("019abcde-f012-3456-789a-bcdef0123456"),
            false,
            now,
        )
        .pop()
        .unwrap();
        assert!(item.label.starts_with("[current] 019abcde-f01"));
        assert!(item.label.contains("Named [31m task"));
        assert!(!item.label.contains('\u{1b}'));
        let detail = item.detail.as_deref().unwrap();
        assert!(detail.contains("id 019abcde-f012-3456-789a-bcdef0123456 · current Session"));
        assert!(detail.contains("3 turn(s)"));
        assert!(detail.contains("model unknown"));
        assert!(detail.contains("file activity 2023-11-14 22:11:15 UTC (2m ago)"));
    }

    #[test]
    fn saved_session_detail_bounds_model_metadata_but_not_session_identity() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let huge_model = "m".repeat(4_096);
        let summary = summary(
            "Large model",
            Some(ModelRef {
                provider: "provider\u{1b}[31m".into(),
                model: huge_model.clone(),
            }),
            now,
        );
        let detail = session_detail(&summary, false, now);
        assert!(detail.contains("id 019abcde-f012-3456-789a-bcdef0123456"));
        assert!(detail.contains('…'));
        assert!(!detail.contains(&huge_model));
        assert!(!detail.contains('\u{1b}'));
        assert!(
            detail.len() < 512,
            "metadata display is unbounded: {detail:?}"
        );
        assert_eq!(summary.model.as_ref().unwrap().model, huge_model);
    }

    #[test]
    fn activity_time_keeps_future_mtime_truthful() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let future = now + Duration::from_secs(3_600);
        let detail = session_detail(
            &summary(
                "Future",
                Some(ModelRef {
                    provider: "p".into(),
                    model: "m".into(),
                }),
                future,
            ),
            false,
            now,
        );
        assert!(detail.contains("model p/m"));
        assert!(detail.contains("file activity 2023-11-14 23:13:20 UTC (in 1h)"));
        assert!(!detail.contains("just now"));
        assert!(!detail.contains("current Session"));
    }

    #[test]
    fn fork_after_picker_requires_a_recorded_end_and_keeps_reasons() {
        let items = fork_items(
            vec![
                turn(1, Some(TurnEndReason::Completed)),
                turn(2, None),
                turn(3, Some(TurnEndReason::Cancelled)),
                turn(4, Some(TurnEndReason::Failed("provider\tfailed".into()))),
            ],
            true,
        );
        assert_eq!(items.len(), 3);
        assert!(items[0].label.contains("ended completed"));
        assert!(items[1].label.contains("ended cancelled"));
        assert!(items[2].label.contains("ended failed: provider failed"));
        let before = fork_items(vec![turn(1, None), turn(2, None)], false);
        assert_eq!(before.len(), 2);
        assert!(before.iter().all(|item| item.label.starts_with("Turn ")));
    }
}
