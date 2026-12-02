use super::super::conversation::fixtures;
use super::*;
use crate::{
    display_text::{Component, Field, Origin, ParsedComponent},
    transcript_render::{ContentRoot, ReadingPoint, TextPoint},
};
use ion_core::{TranscriptMessage, TranscriptProjection};

fn blocks<'a>(
    document: &'a Conversation,
    rows: Rows,
    options: &RenderOptions<'_>,
) -> Vec<Block<'a>> {
    let mut blocks = Vec::new();
    visit_blocks(
        document,
        rows,
        options.thinking != ThinkingVisibility::Hidden,
        |_, block| {
            blocks.push(block);
        },
    );
    blocks
}

fn item(entry: u64) -> TranscriptItem {
    TranscriptItem::User(TranscriptMessage {
        source: Some(TranscriptSource { entry, part: 0 }),
        turn: Some(entry),
        steering: false,
        parts: vec![TranscriptPart::Text(format!("ROOT{entry:02}"))],
    })
}

#[test]
fn page_find_joins_soft_wraps_and_retains_the_semantic_hit() {
    let document = Conversation::history_page(TranscriptProjection {
        items: vec![
            item(1),
            assistant(
                2,
                vec![TranscriptPart::Text(
                    "Start *Café* with a 🦀 here.\n\nAnother paragraph.".into(),
                )],
            ),
            assistant(3, vec![TranscriptPart::Thinking("Café with a 🦀".into())]),
            TranscriptItem::Oversized {
                source: TranscriptSource { entry: 4, part: 0 },
            },
        ],
    });
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let hits = BlockPresenter::find(&document, 12, &options, "CAFÉ with a 🦀", 10);
    assert_eq!(hits.len(), 1);
    assert!(BlockPresenter::find(&document, 12, &options, "here. Another", 10).is_empty());
    assert!(BlockPresenter::find(&document, 12, &options, "History entry", 10).is_empty());
    assert!(hits == BlockPresenter::find(&document, 72, &options, "CAFÉ with a 🦀", 10));

    let mut view = ConversationView::default();
    let mut presenter = BlockPresenter::default();
    view.highlight(Some(hits[0]));
    for width in [12, 72, 18] {
        let rows = presenter.window(&document, &mut view, (width, 5), false, false, &options);
        assert!(rows[0].to_string().contains("Café"));
        assert!(
            rows[0]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        );
        assert_eq!(
            view.top_source(),
            Some(TranscriptSource { entry: 2, part: 0 })
        );
    }
    view.highlight(None);
    presenter.jump_message(&document, &mut view, false, ThinkingVisibility::Hidden);
    let rows = presenter.window(&document, &mut view, (12, 5), false, false, &options);
    assert!(
        rows.iter()
            .take(2)
            .any(|row| row.to_string().contains("Start"))
    );
    presenter.jump_message(&document, &mut view, false, ThinkingVisibility::Hidden);
    let rows = presenter.window(&document, &mut view, (12, 5), false, false, &options);
    assert!(rows[0].to_string().contains("ROOT01"));
    presenter.jump_message(&document, &mut view, true, ThinkingVisibility::Hidden);
    let rows = presenter.window(&document, &mut view, (12, 5), false, false, &options);
    assert!(
        rows.iter()
            .take(2)
            .any(|row| row.to_string().contains("Start"))
    );
}

#[test]
fn compact_command_header_is_shared_by_fullscreen_and_native_publication() {
    use ion_core::{
        ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind,
        ToolOccurrence, TranscriptActivity, TranscriptActivityIdentity,
    };
    use serde_json::json;

    let command = "python3 scripts/check_checkout.py --case checkout-with-multiple-items";
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            source: TranscriptSource { entry: 1, part: 0 },
            turn: 1,
            open: false,
            thinking: vec![],
            activities: vec![TranscriptActivity {
                identity: TranscriptActivityIdentity::Tool(ToolOccurrence {
                    assistant_entry: 1,
                    ordinal: 0,
                }),
                call_id: "check".into(),
                name: "bash".into(),
                activity: ToolActivity {
                    kind: ToolActivityKind::Command,
                    subject: Some(command.into()),
                },
                arguments: json!({"command": command}),
                children: vec![],
                child_progress: None,
                state: ActivityState::Completed,
                result: Some(ActivityResult {
                    value: json!({"exit_code": 0, "stdout": "check passed\n"}),
                    artifacts: vec![],
                    image_mime_types: vec![],
                    is_error: false,
                    projection: Some(ion_core::ToolResultProjection::Observed),
                }),
            }],
        })],
    };
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut document = fixtures::document(projection.clone());
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let width = 30;
    let primary = presenter.publication(&document, width, Rows::Pending, &options);
    assert_eq!(primary.len(), 3);
    assert!(primary[0].to_string().starts_with("• Ran python3"));
    assert!(primary[0].to_string().ends_with('…'));
    assert_eq!(primary[1].to_string(), "  └ stdout");
    assert_eq!(primary[2].to_string(), "    check passed");
    assert_eq!(
        presenter.window(&document, &mut view, (width, 10), false, false, &options),
        primary
    );
    fixtures::publish(&mut document);
    assert!(
        presenter
            .publication(&document, width, Rows::Pending, &options)
            .is_empty()
    );
    let reopened = fixtures::document(projection);
    assert_eq!(
        BlockPresenter::default().publication(&reopened, width, Rows::Pending, &options),
        primary
    );
}

#[test]
fn inline_tail_keeps_spacing_without_retaining_archive_layouts() {
    let tail = TranscriptItem::UserShell(ion_core::UserShellActivity {
        source: TranscriptSource {
            entry: 513,
            part: 0,
        },
        command: "pending-shell".into(),
        outcome: None,
        exclude_from_context: true,
    });
    let mut document = fixtures::document(TranscriptProjection {
        items: (1..=512)
            .map(|entry| {
                assistant(
                    entry,
                    vec![TranscriptPart::Thinking(format!("reasoning {entry}"))],
                )
            })
            .chain([tail])
            .collect(),
    });
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let theme = Theme::default();
    let options = |thinking| {
        RenderOptions::new(
            OutputDetail::Compact,
            &theme,
            thinking,
            std::path::Path::new("/workspace"),
        )
    };
    let shown = options(ThinkingVisibility::Visible);
    let hidden = options(ThinkingVisibility::Hidden);
    let replay = presenter.publication(&document, 80, Rows::Sealed, &shown);
    assert!(
        replay
            .iter()
            .any(|line| line.to_string().contains("reasoning 512"))
    );
    assert!(
        presenter.layouts.entries.is_empty(),
        "native replay must not cache the archive"
    );
    presenter.window(&document, &mut view, (80, 4096), false, false, &shown);
    assert!(presenter.layouts.entries.len() > 512);
    for (options, has_gap) in [(&shown, true), (&hidden, false)] {
        let blocks = blocks(&document, Rows::Mutable, options);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].gap, has_gap);
        let rows = presenter.window(&document, &mut view, (80, 8), true, false, options);
        assert_eq!(rows[0].to_string().is_empty(), has_gap);
        assert!(
            rows.iter()
                .any(|line| line.to_string().contains("pending-shell"))
        );
        assert_eq!(presenter.layouts.entries.len(), 1);
        assert!(presenter.layouts.entries.capacity() < 32);
        assert_eq!(presenter.plan.as_ref().unwrap().slots.len(), 1);
    }
    document.note("local command output".into(), false);
    assert!(blocks(&document, Rows::Mutable, &hidden)[0].gap);
}

#[test]
fn replacing_a_document_rebinds_layouts_even_at_the_same_revision_and_source() {
    let document = |text: &str| {
        fixtures::document(TranscriptProjection {
            items: vec![assistant(1, vec![TranscriptPart::Text(text.into())])],
        })
    };
    let first = document("first page");
    let second = document("second page");
    assert_eq!(first.revision(), second.revision());
    assert_eq!(first.scope(), second.scope());
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    for (document, expected) in [(&first, "first page"), (&second, "second page")] {
        let rows = presenter.window(document, &mut view, (80, 8), false, false, &options);
        assert!(rows.iter().any(|row| row.to_string().contains(expected)));
        assert!(presenter.plan.as_ref().unwrap().key.document == document.id());
    }
}

#[test]
fn reading_anchor_survives_stream_growth_and_reflow_then_returns_to_follow_end() {
    let mut document = fixtures::document(TranscriptProjection {
        items: (1..=5).map(item).collect(),
    });
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    presenter.window(&document, &mut view, (20, 3), false, false, &options);
    view.scroll(-2);
    let before = presenter.window(&document, &mut view, (20, 3), false, false, &options);
    assert!(before.iter().any(|row| row.to_string().contains("ROOT03")));
    fixtures::append(&mut document, item(6));
    let after = presenter.window(&document, &mut view, (20, 3), false, false, &options);
    assert_eq!(before, after, "new facts must not pull a reader down");
    let narrow = presenter.window(&document, &mut view, (6, 3), false, false, &options);
    assert_eq!(
        view.anchor.as_ref().unwrap().key,
        Key::Fact(TranscriptSource { entry: 3, part: 0 })
    );
    assert!(narrow.iter().all(|row| row.width() <= 6));
    view.scroll(isize::MAX);
    let tail = presenter.window(&document, &mut view, (20, 3), false, false, &options);
    assert!(!view.is_reading());
    assert!(tail.iter().any(|row| row.to_string().contains("ROOT06")));
}

#[test]
fn resizing_a_hundred_line_message_keeps_line_ninety_in_view() {
    let text = (0..100)
        .map(|line| format!("MARK{line:03} body\n\n"))
        .collect::<String>();
    let document = fixtures::document(TranscriptProjection {
        items: vec![assistant(1, vec![TranscriptPart::Text(text)])],
    });
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    presenter.window(&document, &mut view, (80, 5), false, false, &options);
    view.scroll(-14);
    let before = presenter.window(&document, &mut view, (80, 5), false, false, &options);
    assert_eq!(before[0].to_string(), "MARK090 body");
    let narrow = presenter.window(&document, &mut view, (8, 5), false, false, &options);
    assert!(
        narrow
            .iter()
            .map(ToString::to_string)
            .collect::<String>()
            .contains("MARK090")
    );
    assert_eq!(
        presenter.window(&document, &mut view, (80, 5), false, false, &options),
        before
    );
}

fn assistant(entry: u64, parts: Vec<TranscriptPart>) -> TranscriptItem {
    TranscriptItem::Assistant(TranscriptMessage {
        source: Some(TranscriptSource { entry, part: 0 }),
        turn: Some(1),
        steering: false,
        parts,
    })
}

// Enter reading through the actual scroll contract, targeting an original byte
// in a particular Core source/part, not a matching occurrence of fitted text.
fn read_at(
    presenter: &mut BlockPresenter,
    document: &Conversation,
    view: &mut ConversationView,
    target: (Key, ReadingPoint),
    width: usize,
    options: &RenderOptions<'_>,
) -> Vec<Line<'static>> {
    presenter.window(document, view, (width, 8), false, false, options);
    view.scroll(isize::MIN);
    presenter.window(document, view, (width, 8), false, false, options);
    let mut offset = 0;
    for block in blocks(document, Rows::All, options) {
        let layout = presenter
            .layouts
            .layout(&block, document.revision(), width, options);
        let gap = usize::from(block.gap && !layout.content.rows.is_empty());
        if block.key == target.0 {
            let row = layout
                .content
                .provenance
                .iter()
                .position(|origins| {
                    origins.iter().any(|(root, origin)| {
                        *root == target.1.root
                            && match (target.1.point, origin) {
                                (TextPoint::Raw(byte), Origin::Raw(range)) => range.contains(&byte),
                                (
                                    TextPoint::Component { component, byte },
                                    Origin::Component {
                                        component: actual,
                                        bytes,
                                    },
                                ) => component == *actual && bytes.contains(&byte),
                                (TextPoint::Node(byte), Origin::Node(node)) => byte == *node,
                                _ => false,
                            }
                    })
                })
                .expect("requested source point is visible");
            offset += gap + row;
            view.scroll(offset as isize);
            return presenter.window(document, view, (width, 8), false, false, options);
        }
        offset += layout.content.rows.len() + gap;
    }
    panic!("source exists");
}

#[test]
fn long_source_reading_survives_bidirectional_reflow_without_text_identity_or_drift() {
    let prose = (0..100)
        .map(|line| format!("MARK{line:03} alpha beta gamma delta epsilon zeta eta theta.\n\n"))
        .collect::<String>();
    let continuous = prose.replace("\n\n", " ");
    let markdown = (0..100).map(|line| format!("**MARK{line:03}** &amp; *emphasis* [label](https://example.org/{line}) and `literal_code`.\n\n")).collect::<String>();
    let code = format!(
        "```rust\n{}\n```",
        (0..100)
            .map(|line| format!(
                "MARK{line:03}(); // literal technical line with a_long_identifier\n"
            ))
            .collect::<String>()
    );
    let table = format!(
        "| Key | Value |\n| --- | --- |\n{}",
        (0..100)
            .map(|line| format!("| MARK{line:03} | **value** &amp; `technical_code` |\n"))
            .collect::<String>()
    );
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    for source_text in [prose, continuous, markdown, code, table] {
        let source = TranscriptSource { entry: 11, part: 0 };
        let parts = vec![
            TranscriptPart::Thinking("hidden before target".into()),
            TranscriptPart::Text(source_text.clone()),
            TranscriptPart::Text(source_text.clone()),
        ];
        let mut document = fixtures::document(TranscriptProjection {
            items: vec![assistant(10, parts.clone()), assistant(11, parts)],
        });
        let mut presenter = BlockPresenter::default();
        let mut view = ConversationView::default();
        let byte = source_text.find("MARK090").unwrap();
        let before = read_at(
            &mut presenter,
            &document,
            &mut view,
            (
                Key::Fact(source),
                ReadingPoint {
                    root: ContentRoot::Part(1),
                    point: TextPoint::Raw(byte),
                },
            ),
            100,
            &options,
        );
        assert!(before[0].to_string().contains("MARK090"));
        let anchor = view.anchor.unwrap();
        assert_eq!(anchor.key, Key::Fact(source));
        let Some(ReadingPoint {
            root: ContentRoot::Part(1),
            point: TextPoint::Raw(retained),
        }) = anchor.position
        else {
            panic!("reading the selected source/part")
        };
        assert!(retained <= byte && byte - retained < 100);
        for (iteration, width) in [23, 140, 5, 100, 37, 100].into_iter().enumerate() {
            fixtures::append(&mut document, item(1000 + iteration as u64));
            let rows = presenter.window(&document, &mut view, (width, 8), true, false, &options);
            let joined = rows
                .iter()
                .map(|row| {
                    let text = row.to_string();
                    if source_text.starts_with("```") {
                        text.strip_prefix("  ").unwrap_or(&text).to_owned()
                    } else {
                        text
                    }
                })
                .collect::<String>();
            if source_text.contains('\n') {
                assert!(joined.contains("MARK090"), "width={width}: {joined}");
            }
            assert!(rows.iter().all(|row| row.width() <= width));
            assert_eq!(
                view.anchor.as_ref().unwrap().position,
                anchor.position,
                "reflow must not round the source point to a new row start"
            );
            if width == 100 {
                assert_eq!(rows, before);
            }
        }
        if source_text.starts_with('|') {
            // Every value cell has identical text. A stacked second-column
            // reading point must unfold to its actual row, not the first value.
            let byte = source_text.match_indices("**value**").nth(90).unwrap().0 + 2;
            let point = ReadingPoint {
                root: ContentRoot::Part(1),
                point: TextPoint::Raw(byte),
            };
            let stacked = read_at(
                &mut presenter,
                &document,
                &mut view,
                (Key::Fact(source), point),
                8,
                &options,
            );
            assert!(stacked[0].to_string().contains("value"));
            let aligned = presenter.window(&document, &mut view, (100, 8), false, false, &options);
            assert!(aligned[0].to_string().contains("MARK090"));
            assert_eq!(view.anchor.as_ref().unwrap().position, Some(point));
            assert_eq!(
                presenter.window(&document, &mut view, (8, 8), false, false, &options),
                stacked
            );
        }
    }
}

#[test]
fn disclosure_and_theme_changes_reuse_the_reading_parts_original_bytes() {
    let theme = Theme::default();
    let compact = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let text = (0..100)
        .map(|line| format!("MARK{line:03} alpha beta gamma delta\n\n"))
        .collect::<String>();
    let source = TranscriptSource { entry: 1, part: 0 };
    let document = fixtures::document(TranscriptProjection {
        items: vec![assistant(
            1,
            vec![
                TranscriptPart::Thinking(text.clone()),
                TranscriptPart::Text(text.clone()),
            ],
        )],
    });
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let byte = text.find("MARK090").unwrap();
    let before = read_at(
        &mut presenter,
        &document,
        &mut view,
        (
            Key::Fact(source),
            ReadingPoint {
                root: ContentRoot::Part(1),
                point: TextPoint::Raw(byte),
            },
        ),
        80,
        &compact,
    );
    let mut changed = theme.clone();
    changed.set_color(
        crate::presentation_style::Role::Text,
        ratatui::style::Color::Red,
    );
    let expanded = RenderOptions::new(
        OutputDetail::Expanded,
        &changed,
        ThinkingVisibility::Visible,
        std::path::Path::new("/workspace"),
    );
    let after = presenter.window(&document, &mut view, (25, 8), false, false, &expanded);
    assert!(after[0].to_string().contains("MARK090"));
    assert_eq!(
        view.anchor.as_ref().unwrap().position,
        Some(ReadingPoint {
            root: ContentRoot::Part(1),
            point: TextPoint::Raw(byte)
        })
    );
    assert_eq!(
        presenter.window(&document, &mut view, (80, 8), false, false, &compact),
        before
    );
    let point = ReadingPoint {
        root: ContentRoot::Part(0),
        point: TextPoint::Raw(byte),
    };
    let thinking = read_at(
        &mut presenter,
        &document,
        &mut view,
        (Key::Fact(source), point),
        80,
        &expanded,
    );
    presenter.window(&document, &mut view, (25, 8), false, false, &compact);
    assert_eq!(view.anchor.as_ref().unwrap().position, Some(point));
    assert_eq!(
        presenter.window(&document, &mut view, (80, 8), false, false, &expanded),
        thinking
    );
}

#[test]
fn activity_reading_uses_occurrences_and_children_through_fold_and_reflow() {
    use ion_core::{
        ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind,
        ToolOccurrence, TranscriptActivity, TranscriptActivityIdentity,
    };
    let activity = |ordinal, subject: &str| TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(ToolOccurrence {
            assistant_entry: 10,
            ordinal,
        }),
        call_id: "reused-provider-id".into(),
        name: "read".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Read,
            subject: Some(subject.into()),
        },
        arguments: serde_json::Value::Null,
        state: ActivityState::Completed,
        result: Some(ActivityResult {
            projection: Some(ion_core::ToolResultProjection::Observed),
            value: serde_json::json!({"content":"same observed result"}),
            artifacts: Vec::new(),
            image_mime_types: vec![],
            is_error: false,
        }),
        children: vec![],
        child_progress: None,
    };
    let first = activity(0, "earlier");
    let second = activity(1, "selected");
    let mut parent = activity(2, "composition");
    parent.activity.kind = ToolActivityKind::External;
    let mut child = activity(0, "nested-selected");
    child.identity = TranscriptActivityIdentity::Child {
        parent: ToolOccurrence {
            assistant_entry: 10,
            ordinal: 2,
        },
        child: 0,
    };
    parent.children.push(child.clone());
    let source = TranscriptSource { entry: 10, part: 0 };
    let mut document = fixtures::document(TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source,
            turn: 1,
            open: false,
            activities: vec![first, second.clone(), parent],
        })],
    });
    let theme = Theme::default();
    let expanded = RenderOptions::new(
        OutputDetail::Expanded,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let compact = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    for (activity, marker) in [(second, "selected"), (child, "nested-selected")] {
        let point = ReadingPoint {
            root: ContentRoot::Activity(activity.identity),
            point: TextPoint::Component {
                component: Component::Field(Field::Summary),
                byte: 0,
            },
        };
        let before = read_at(
            &mut presenter,
            &document,
            &mut view,
            (Key::Fact(source), point),
            100,
            &expanded,
        );
        assert!(before[0].to_string().contains(marker));
        fixtures::append(
            &mut document,
            item(100 + usize::from(marker == "selected") as u64),
        );
        for (width, options) in [(30, &compact), (120, &expanded), (100, &expanded)] {
            let rows = presenter.window(&document, &mut view, (width, 8), false, false, options);
            assert!(rows[0].to_string().contains(marker), "{}", rows[0]);
            assert_eq!(view.anchor.as_ref().unwrap().position, Some(point));
        }
        // A measured layout must be disposable even between two redraws.
        view.scroll(1);
        let moved = presenter.window(&document, &mut view, (100, 8), false, false, &expanded);
        presenter.layouts.entries.clear();
        assert_eq!(
            presenter.window(&document, &mut view, (100, 8), false, false, &expanded),
            moved
        );
    }
}

#[tokio::test]
async fn interleaved_text_blocks_render_on_distinct_rows() {
    use ion_core::AgentEvent;
    let mut fixture = crate::terminal_client::tests::Fixture::new();
    let operation = fixture
        .control
        .compact(
            None,
            crate::terminal_client::EditorDraft::at_end(String::new()),
        )
        .unwrap();
    let mut document = fixtures::document(TranscriptProjection::default());
    document.observe(
        operation,
        &AgentEvent::TurnAccepted {
            entry: 1,
            turn: 1,
            input: ion_ai::Message::user_input("request".into(), []),
        },
    );
    for (block, text) in [(0, "FIRST"), (1, "SECOND"), (0, "_TAIL")] {
        document.observe(
            operation,
            &AgentEvent::TextDelta {
                block,
                text: text.into(),
            },
        );
    }
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let rows = presenter
        .window(
            &document,
            &mut ConversationView::default(),
            (80, 40),
            false,
            false,
            &options,
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let first = rows
        .iter()
        .position(|row| row.contains("FIRST_TAIL"))
        .unwrap();
    let second = rows.iter().position(|row| row.contains("SECOND")).unwrap();
    assert!(first < second);
    assert!(!rows.iter().any(|row| row.contains("FIRSTSECOND")));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn growing_uncommitted_text_keeps_its_original_byte_location() {
    use ion_core::AgentEvent;
    let mut fixture = crate::terminal_client::tests::Fixture::new();
    let operation = fixture
        .control
        .compact(
            None,
            crate::terminal_client::EditorDraft::at_end(String::new()),
        )
        .unwrap();
    let mut document = fixtures::document(TranscriptProjection::default());
    assert!(!document.observe(
        operation,
        &AgentEvent::TurnAccepted {
            entry: 1,
            turn: 1,
            input: ion_ai::Message::user_input("request".into(), [])
        }
    ));
    let text = (0..100)
        .map(|line| format!("MARK{line:03} **alpha** beta gamma\n\n"))
        .collect::<String>();
    assert!(!document.observe(
        operation,
        &AgentEvent::TextDelta {
            block: 0,
            text: text.clone()
        }
    ));
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let point = ReadingPoint {
        root: ContentRoot::Part(0),
        point: TextPoint::Raw(text.find("MARK090").unwrap()),
    };
    let before = read_at(
        &mut presenter,
        &document,
        &mut view,
        (
            Key::Provisional(Some(TranscriptSource { entry: 1, part: 0 })),
            point,
        ),
        80,
        &options,
    );
    assert!(before[0].to_string().contains("MARK090"));
    for width in [22, 120, 80] {
        assert!(!document.observe(
            operation,
            &AgentEvent::TextDelta {
                block: 0,
                text: "more streamed content\n\n".into()
            }
        ));
        let rows = presenter.window(&document, &mut view, (width, 8), false, false, &options);
        assert!(rows[0].to_string().contains("MARK090"));
        assert_eq!(view.anchor.as_ref().unwrap().position, Some(point));
    }
    let event = AgentEvent::AssistantCommitted {
        entry: 2,
        turn: 1,
        content: vec![ion_ai::Content::Text(format!(
            "{text}{}",
            "more streamed content\n\n".repeat(3)
        ))],
        tool_activities: vec![],
        termination: ion_ai::ResponseTermination::Completed,
    };
    view.commit_response(document.live().unwrap(), &event);
    assert!(!document.observe(operation, &event));
    document.clear_live();
    presenter.layouts.entries.clear();
    let committed = presenter.window(&document, &mut view, (22, 8), true, false, &options);
    assert!(committed[0].to_string().contains("MARK090"));
    assert_eq!(
        view.anchor.unwrap().key,
        Key::Fact(TranscriptSource { entry: 2, part: 0 })
    );
    assert_eq!(view.anchor.unwrap().position, Some(point));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn streamed_thinking_retains_its_source_when_committed_inside_an_activity_group() {
    use ion_ai::{Content, Message, ResponseTermination, ToolCall};
    use ion_core::{AgentEvent, StoredToolActivity, ToolActivity};
    let mut fixture = crate::terminal_client::tests::Fixture::new();
    let operation = fixture
        .control
        .compact(
            None,
            crate::terminal_client::EditorDraft::at_end(String::new()),
        )
        .unwrap();
    let mut document = fixtures::document(TranscriptProjection::default());
    let call = |id: &str| {
        Content::ToolCall(ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
        })
    };
    let activity = |id: &str| StoredToolActivity {
        call_id: id.into(),
        activity: ToolActivity::external(id),
    };
    for event in [
        AgentEvent::TurnAccepted {
            entry: 1,
            turn: 1,
            input: Message::user_input("request".into(), []),
        },
        AgentEvent::AssistantCommitted {
            entry: 2,
            turn: 1,
            content: vec![call("first")],
            tool_activities: vec![activity("first")],
            termination: ResponseTermination::Completed,
        },
    ] {
        assert!(!document.observe(operation, &event));
    }
    let text = (0..100)
        .map(|line| format!("MARK{line:03} original reasoning bytes\n\n"))
        .collect::<String>();
    assert!(!document.observe(
        operation,
        &AgentEvent::ThinkingDelta {
            block: 0,
            text: text.clone()
        }
    ));
    let theme = Theme::default();
    let shown = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Visible,
        std::path::Path::new("/workspace"),
    );
    let hidden = RenderOptions::new(
        OutputDetail::Expanded,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let point = ReadingPoint {
        root: ContentRoot::Part(0),
        point: TextPoint::Raw(text.find("MARK090").unwrap()),
    };
    read_at(
        &mut presenter,
        &document,
        &mut view,
        (
            Key::Provisional(Some(TranscriptSource { entry: 2, part: 0 })),
            point,
        ),
        80,
        &shown,
    );
    let commit = AgentEvent::AssistantCommitted {
        entry: 4,
        turn: 1,
        content: vec![Content::Thinking(text), call("second")],
        tool_activities: vec![activity("second")],
        termination: ResponseTermination::Completed,
    };
    view.commit_response(document.live().unwrap(), &commit);
    assert!(!document.observe(operation, &commit));
    for (width, options) in [(80, &shown), (23, &shown), (23, &hidden), (80, &shown)] {
        let rows = presenter.window(&document, &mut view, (width, 8), false, true, options);
        if options.thinking == ThinkingVisibility::Visible {
            assert!(rows[0].to_string().contains("MARK090"), "{rows:?}");
        }
        assert_eq!(
            view.anchor.unwrap().key,
            Key::Fact(TranscriptSource { entry: 4, part: 0 })
        );
        assert_eq!(view.anchor.unwrap().position, Some(point));
    }
    let refreshed = TranscriptProjection {
        items: document.items().cloned().collect(),
    };
    document.clear_live();
    presenter.window(&document, &mut view, (23, 8), false, false, &shown);
    assert_eq!(view.anchor.unwrap().position, Some(point));
    document = fixtures::document(refreshed);
    let restored = presenter.window(&document, &mut view, (80, 8), false, false, &shown);
    assert!(restored[0].to_string().contains("MARK090"));
    assert_eq!(
        view.anchor.unwrap().key,
        Key::Fact(TranscriptSource { entry: 4, part: 0 })
    );
    assert_eq!(view.anchor.unwrap().position, Some(point));
    fixture.control.shutdown().await;
}

#[test]
fn normalized_html_code_and_link_destinations_reflow_within_the_parser_component() {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    for source in [
        "> before <span\n> attribute=\"MARK000 MARK001 MARK002 MARK003\"> after",
        "a [x](https://example.com/MARK000/MARK001/MARK002/MARK003) z",
        "> `MARK000 MARK001\n> MARK002 MARK003` after",
    ] {
        let (component, text) = Parser::new_ext(source, Options::ENABLE_TABLES)
            .into_offset_iter()
            .find_map(|(event, range)| {
                let (kind, text) = match event {
                    Event::InlineHtml(text) | Event::Html(text) if text.contains("MARK002") => {
                        (ParsedComponent::Html, text.into_string())
                    }
                    Event::Code(text) if text.contains("MARK002") => {
                        (ParsedComponent::Code, text.into_string())
                    }
                    Event::Start(Tag::Link { dest_url, .. }) => {
                        (ParsedComponent::LinkDestination, dest_url.into_string())
                    }
                    _ => return None,
                };
                Some((
                    Component::Parsed {
                        node: range.start,
                        kind,
                    },
                    text,
                ))
            })
            .expect("fixture has a parser-owned normalized component");
        let byte = text.find("MARK002").unwrap();
        let document = fixtures::document(TranscriptProjection {
            items: vec![assistant(1, vec![TranscriptPart::Text(source.into())])],
        });
        let theme = Theme::default();
        let mut changed = theme.clone();
        changed.set_color(
            crate::presentation_style::Role::Text,
            ratatui::style::Color::Red,
        );
        let options = RenderOptions::new(
            OutputDetail::Expanded,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let themed = RenderOptions::new(
            OutputDetail::Expanded,
            &changed,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let mut presenter = BlockPresenter::default();
        let mut view = ConversationView::default();
        let before = read_at(
            &mut presenter,
            &document,
            &mut view,
            (
                Key::Fact(TranscriptSource { entry: 1, part: 0 }),
                ReadingPoint {
                    root: ContentRoot::Part(0),
                    point: TextPoint::Component { component, byte },
                },
            ),
            15,
            &options,
        );
        let anchor = view.anchor.unwrap();
        assert!(
            matches!(anchor.position, Some(ReadingPoint { point: TextPoint::Component { component: actual, byte: retained }, .. }) if actual == component && retained <= byte && byte - retained < 15)
        );
        for (width, options) in [(18, &themed), (16, &options), (15, &options)] {
            presenter.layouts.entries.clear();
            let rows = presenter.window(&document, &mut view, (width, 8), false, false, options);
            assert_eq!(view.anchor.unwrap().position, anchor.position);
            let joined = rows
                .iter()
                .map(|row| {
                    let text = row.to_string();
                    text.strip_prefix("│ ").unwrap_or(&text).to_owned()
                })
                .collect::<String>();
            assert!(joined.contains("MARK002"), "{source} at {width}: {joined}");
            if width == 15 {
                assert_eq!(rows, before);
            }
        }
    }
}

#[test]
fn deep_tool_child_shell_and_diff_fields_survive_remeasurement_and_hidden_disclosure() {
    use ion_core::{
        ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind,
        ToolOccurrence, TranscriptActivity, TranscriptActivityIdentity, UserShellActivity,
        UserShellOutcome,
    };
    use serde_json::json;
    let text = (0..100)
        .map(|line| format!("MARK{line:03} literal technical content\r\n"))
        .collect::<String>();
    let diff = format!("--- old\n+++ new\n{text}");
    let activity = |ordinal, kind, state, value| TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(ToolOccurrence {
            assistant_entry: 10,
            ordinal,
        }),
        call_id: "same-provider-id".into(),
        name: "same-display-name".into(),
        activity: ToolActivity {
            kind,
            subject: Some("same subject".into()),
        },
        arguments: serde_json::Value::Null,
        state,
        result: Some(ActivityResult {
            projection: Some(ion_core::ToolResultProjection::Observed),
            value,
            artifacts: Vec::new(),
            image_mime_types: vec![],
            is_error: state == ActivityState::Failed,
        }),
        children: vec![],
        child_progress: None,
    };
    let read = activity(
        0,
        ToolActivityKind::Read,
        ActivityState::Completed,
        json!({"content":text}),
    );
    let command = activity(
        1,
        ToolActivityKind::Command,
        ActivityState::Completed,
        json!({"stdout":text,"stderr":text}),
    );
    let edit = activity(
        2,
        ToolActivityKind::Edit,
        ActivityState::Completed,
        json!({"diff":{"text":diff,"truncated":false}}),
    );
    let failure = activity(
        3,
        ToolActivityKind::Write,
        ActivityState::Failed,
        json!({"error":text}),
    );
    let mut parent = activity(
        4,
        ToolActivityKind::External,
        ActivityState::Completed,
        json!({}),
    );
    let mut child = command.clone();
    child.identity = TranscriptActivityIdentity::Child {
        parent: ToolOccurrence {
            assistant_entry: 10,
            ordinal: 4,
        },
        child: 0,
    };
    parent.children.push(child.clone());
    let group_source = TranscriptSource { entry: 10, part: 0 };
    let shell_source = TranscriptSource { entry: 20, part: 0 };
    let cases = [
        (
            group_source,
            ContentRoot::Activity(read.identity),
            Field::Content,
            text.find("MARK090").unwrap(),
        ),
        (
            group_source,
            ContentRoot::Activity(command.identity),
            Field::Stdout,
            text.find("MARK090").unwrap(),
        ),
        (
            group_source,
            ContentRoot::Activity(command.identity),
            Field::Stderr,
            text.find("MARK090").unwrap(),
        ),
        (
            group_source,
            ContentRoot::Activity(edit.identity),
            Field::Diff,
            diff.find("MARK090").unwrap(),
        ),
        (
            group_source,
            ContentRoot::Activity(failure.identity),
            Field::Error,
            text.find("MARK090").unwrap(),
        ),
        (
            group_source,
            ContentRoot::Activity(child.identity),
            Field::Stdout,
            text.find("MARK090").unwrap(),
        ),
        (
            shell_source,
            ContentRoot::Block,
            Field::Command,
            text.find("MARK090").unwrap(),
        ),
        (
            shell_source,
            ContentRoot::Block,
            Field::Stdout,
            text.find("MARK090").unwrap(),
        ),
        (
            shell_source,
            ContentRoot::Block,
            Field::Stderr,
            text.find("MARK090").unwrap(),
        ),
    ];
    let mut document = fixtures::document(TranscriptProjection {
        items: vec![
            TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: group_source,
                turn: 1,
                open: false,
                activities: vec![read, command, edit, failure, parent],
            }),
            TranscriptItem::UserShell(UserShellActivity {
                source: shell_source,
                command: text.clone(),
                outcome: Some(UserShellOutcome::Observed {
                    output: ion_core::ToolOutput::success(
                        json!({"stdout":text,"stderr":text,"exit_code":0}),
                    ),
                }),
                exclude_from_context: false,
            }),
        ],
    });
    let theme = Theme::default();
    let mut changed = theme.clone();
    changed.set_color(
        crate::presentation_style::Role::Secondary,
        ratatui::style::Color::Red,
    );
    let expanded = RenderOptions::new(
        OutputDetail::Expanded,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let compact = RenderOptions::new(
        OutputDetail::Compact,
        &changed,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    for (index, (source, root, field, byte)) in cases.into_iter().enumerate() {
        let point = ReadingPoint {
            root,
            point: TextPoint::Component {
                component: Component::Field(field),
                byte,
            },
        };
        let before = read_at(
            &mut presenter,
            &document,
            &mut view,
            (Key::Fact(source), point),
            60,
            &expanded,
        );
        assert!(
            before[0].to_string().contains("MARK090"),
            "{field:?}: {}",
            before[0]
        );
        assert_eq!(view.anchor.unwrap().position, Some(point));
        fixtures::append(&mut document, item(1000 + index as u64));
        presenter.layouts.entries.clear();
        presenter.window(&document, &mut view, (20, 8), false, false, &compact);
        assert_eq!(
            view.anchor.unwrap().position,
            Some(point),
            "hidden {field:?} must not discard its byte"
        );
        for width in [100, 20, 60] {
            presenter.layouts.entries.clear();
            let rows = presenter.window(&document, &mut view, (width, 8), false, false, &expanded);
            assert!(
                rows[0].to_string().contains("MARK090"),
                "{field:?} at {width}: {}",
                rows[0]
            );
            assert!(rows.iter().all(|row| row.width() <= width));
            assert_eq!(view.anchor.unwrap().position, Some(point));
            if width == 60 {
                assert_eq!(rows, before);
            }
        }
        view.scroll(1);
        let moved = presenter.window(&document, &mut view, (20, 8), false, false, &expanded);
        presenter.layouts.entries.clear();
        assert_eq!(
            presenter.window(&document, &mut view, (20, 8), false, false, &expanded),
            moved
        );
    }
}

#[test]
fn folded_notices_keep_their_actual_owner_when_reading_starts_compact() {
    use ion_core::{
        ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind,
        ToolOccurrence, TranscriptActivity, TranscriptActivityIdentity,
    };
    use serde_json::json;
    let occurrence = ToolOccurrence {
        assistant_entry: 10,
        ordinal: 0,
    };
    let first = TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(occurrence),
        call_id: "reused".into(),
        name: "grep".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Search,
            subject: Some("first query".into()),
        },
        arguments: json!({}),
        state: ActivityState::Completed,
        result: Some(ActivityResult {
            projection: Some(ion_core::ToolResultProjection::Observed),
            value: json!({"matches":[],"exhaustive":false,"omissions":["REPEATED_OMISSION"],
                "diagnostics":[{"message":"REPEATED_DIAGNOSTIC"}]}),
            artifacts: vec![],
            image_mime_types: vec![],
            is_error: false,
        }),
        children: vec![],
        child_progress: None,
    };
    let theme = Theme::default();
    let compact = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let expanded = RenderOptions::new(
        OutputDetail::Expanded,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    for nested in [false, true] {
        let mut first = first.clone();
        let mut second = first.clone();
        second.activity.subject = Some("second query".into());
        let activities = if nested {
            first.identity = TranscriptActivityIdentity::Child {
                parent: occurrence,
                child: 0,
            };
            second.identity = TranscriptActivityIdentity::Child {
                parent: occurrence,
                child: 1,
            };
            let mut parent = first.clone();
            parent.identity = TranscriptActivityIdentity::Tool(occurrence);
            parent.name = "code_mode".into();
            parent.activity.kind = ToolActivityKind::External;
            parent.result.as_mut().unwrap().value = json!({"output":[]});
            parent.children = vec![first, second.clone()];
            vec![parent]
        } else {
            second.identity = TranscriptActivityIdentity::Tool(ToolOccurrence {
                assistant_entry: 10,
                ordinal: 1,
            });
            vec![first, second.clone()]
        };
        let source = TranscriptSource { entry: 10, part: 0 };
        let document = fixtures::document(TranscriptProjection {
            items: vec![
                TranscriptItem::ActivityGroup(ActivityGroup {
                    thinking: Vec::new(),
                    source,
                    turn: 1,
                    open: false,
                    activities,
                }),
                assistant(20, vec![TranscriptPart::Text("tail\n\n".repeat(20))]),
            ],
        });
        for component in [
            Component::Item {
                index: 0,
                field: Field::Omission,
            },
            Component::Value {
                field: Field::Diagnostics,
                node: 2,
                key: false,
            },
        ] {
            let mut presenter = BlockPresenter::default();
            let mut view = ConversationView::default();
            let point = ReadingPoint {
                root: ContentRoot::Activity(second.identity),
                point: TextPoint::Component { component, byte: 0 },
            };
            read_at(
                &mut presenter,
                &document,
                &mut view,
                (Key::Fact(source), point),
                100,
                &compact,
            );
            let retained = view.anchor.unwrap().position.unwrap();
            assert_eq!(retained.root, point.root, "nested={nested}, {component:?}");
            for (width, options) in [
                (24, &expanded),
                (60, &compact),
                (100, &expanded),
                (8, &compact),
                (100, &compact),
            ] {
                presenter.window(&document, &mut view, (width, 8), false, false, options);
                assert_eq!(
                    view.anchor.unwrap().position,
                    Some(retained),
                    "nested={nested}, {component:?}"
                );
            }
        }
    }
}

#[test]
fn repeated_observation_items_and_value_leaves_keep_distinct_reading_coordinates() {
    use ion_core::{
        ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind,
        ToolOccurrence, TranscriptActivity, TranscriptActivityIdentity,
    };
    use serde_json::json;
    let text = format!(
        "{}TARGET_SECOND{}",
        "café 👩‍💻 ".repeat(15),
        " literal".repeat(30)
    );
    let occurrence = ToolOccurrence {
        assistant_entry: 10,
        ordinal: 0,
    };
    let search = TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(occurrence),
        call_id: "reused".into(),
        name: "grep".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Search,
            subject: Some("query".into()),
        },
        arguments: json!({}),
        state: ActivityState::Completed,
        result: Some(ActivityResult {
            projection: Some(ion_core::ToolResultProjection::Observed),
            value: json!({"matches":[{"path":"same.rs","line":1,"text":text,"truncated":false},
                {"path":"same.rs","line":2,"text":text,"truncated":false}]}),
            artifacts: vec![],
            image_mime_types: vec![],
            is_error: false,
        }),
        children: vec![],
        child_progress: None,
    };
    let parent_occurrence = ToolOccurrence {
        assistant_entry: 10,
        ordinal: 1,
    };
    let mut parent = search.clone();
    parent.identity = TranscriptActivityIdentity::Tool(parent_occurrence);
    parent.activity.kind = ToolActivityKind::External;
    parent.name = "code".into();
    parent.result.as_mut().unwrap().value = json!({"output":[]});
    let mut child = search.clone();
    child.identity = TranscriptActivityIdentity::Child {
        parent: parent_occurrence,
        child: 0,
    };
    child.activity.kind = ToolActivityKind::External;
    child.name = "mcp".into();
    child.result.as_mut().unwrap().value =
        json!({"content":"", "structured_content":{"leaves":[text,text]}});
    parent.children.push(child.clone());
    let source = TranscriptSource { entry: 10, part: 0 };
    let mut document = fixtures::document(TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source,
            turn: 1,
            open: false,
            activities: vec![search.clone(), parent],
        })],
    });
    let theme = Theme::default();
    let expanded = RenderOptions::new(
        OutputDetail::Expanded,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let compact = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    for (identity, component) in [
        (
            search.identity,
            Component::Item {
                index: 1,
                field: Field::Content,
            },
        ),
        (
            child.identity,
            Component::Value {
                field: Field::Structured,
                node: 3,
                key: false,
            },
        ),
    ] {
        let point = ReadingPoint {
            root: ContentRoot::Activity(identity),
            point: TextPoint::Component {
                component,
                byte: text.find("TARGET_SECOND").unwrap(),
            },
        };
        let before = read_at(
            &mut presenter,
            &document,
            &mut view,
            (Key::Fact(source), point),
            60,
            &expanded,
        );
        assert!(
            before
                .iter()
                .map(|row| row.to_string().trim_start_matches([' ', '│']).to_owned())
                .collect::<String>()
                .contains("TARGET_SECOND")
        );
        let retained = view.anchor.unwrap().position.unwrap();
        assert_eq!(retained.root, point.root);
        assert!(
            matches!(retained.point,TextPoint::Component {component:actual,..} if actual==component)
        );
        let entry = 100 + document.revision();
        fixtures::append(&mut document, item(entry));
        presenter.window(&document, &mut view, (8, 8), false, false, &compact);
        assert_eq!(view.anchor.unwrap().position, Some(retained));
        for width in [8, 24, 100, 60] {
            let output =
                presenter.window(&document, &mut view, (width, 8), false, false, &expanded);
            assert!(output.iter().all(|row| row.width() <= width));
            assert_eq!(view.anchor.unwrap().position, Some(retained));
            if width >= 24 {
                let visible = output
                    .iter()
                    .map(|row| row.to_string().trim_start_matches([' ', '│']).to_owned())
                    .collect::<String>();
                assert!(
                    visible.contains("TARGET_SECOND"),
                    "{component:?}, width={width}: {visible}"
                );
            }
        }
    }
}

#[test]
fn idle_fullscreen_keeps_the_continuous_tail_and_repeated_notice_reading_points() {
    use ion_core::{
        ActivityGroup, ActivityState, ToolActivity, ToolActivityKind, ToolOccurrence,
        TranscriptActivity, TranscriptActivityIdentity,
    };
    let interrupted = TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: Vec::new(),
        source: TranscriptSource { entry: 2, part: 0 },
        turn: 1,
        open: false,
        activities: vec![TranscriptActivity {
            identity: TranscriptActivityIdentity::Tool(ToolOccurrence {
                assistant_entry: 2,
                ordinal: 0,
            }),
            call_id: "old-call".into(),
            name: "command".into(),
            activity: ToolActivity {
                kind: ToolActivityKind::Command,
                subject: Some("interrupted work".into()),
            },
            arguments: serde_json::Value::Null,
            state: ActivityState::Unknown,
            result: None,
            children: vec![],
            child_progress: None,
        }],
    });
    let mut document = fixtures::document(TranscriptProjection {
        items: vec![
            assistant(1, vec![TranscriptPart::Text("history".into())]),
            interrupted,
        ],
    });
    let response = "HELP0\nHELP1\nHELP2\nHELP3\nHELP4\nunsafe\u{1b}[2J";
    document.note(response.into(), false);
    document.note(response.into(), false);
    let theme = Theme::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let complete = presenter.window(&document, &mut view, (40, 64), false, false, &options);
    assert!(complete.len() > 16);
    let tail = presenter.window(&document, &mut view, (40, 16), false, false, &options);
    assert_eq!(tail, complete[complete.len() - 16..]);
    assert_eq!(
        tail.iter().filter(|row| row.to_string() == "HELP2").count(),
        2
    );
    assert!(
        !tail
            .iter()
            .any(|row| row.to_string().contains("earlier conversation"))
    );
    assert!(tail.iter().all(|row| !row.to_string().contains('\u{1b}')));

    let point = ReadingPoint {
        root: ContentRoot::Block,
        point: TextPoint::Raw(response.find("HELP2").unwrap()),
    };
    let before = read_at(
        &mut presenter,
        &document,
        &mut view,
        (Key::Local(1), point),
        40,
        &options,
    );
    assert_eq!(before[0].to_string(), "HELP2");
    for width in [3, 80, 40] {
        presenter.layouts.entries.clear();
        let rows = presenter.window(&document, &mut view, (width, 8), false, false, &options);
        assert_eq!(view.anchor.unwrap().key, Key::Local(1));
        assert_eq!(view.anchor.unwrap().position, Some(point));
        assert!(
            rows.iter()
                .all(|row| row.width() <= width && !row.to_string().contains('\u{1b}'))
        );
        if width == 40 {
            assert_eq!(rows, before);
        }
    }
    document.note(response.into(), false);
    presenter.layouts.entries.clear();
    let grown = presenter.window(&document, &mut view, (40, 8), false, false, &options);
    assert_eq!(&grown[..4], &before[..4]);
    assert_eq!(view.anchor.unwrap().key, Key::Local(1));
    assert_eq!(view.anchor.unwrap().position, Some(point));
}

#[test]
fn readiness_retains_offsets_in_its_semantic_message_after_remeasurement() {
    let notices = (1..=100)
        .map(|index| ion_core::CompletionNotice::Subagent {
            source_session: uuid::Uuid::from_u128(index),
            run: uuid::Uuid::nil(),
            child_session: uuid::Uuid::nil(),
        })
        .collect::<Vec<_>>();
    let marker = format!("Source {}", notices[90].source_session());
    let text = crate::transcript_render::readiness_text(1, &notices);
    let byte = text.find(&marker).unwrap();
    let source = TranscriptSource { entry: 1, part: 0 };
    let document = fixtures::document(TranscriptProjection {
        items: vec![TranscriptItem::Readiness {
            source,
            turn: 1,
            notices,
        }],
    });
    let theme = Theme::default();
    let mut changed = theme.clone();
    changed.set_color(
        crate::presentation_style::Role::Secondary,
        ratatui::style::Color::Red,
    );
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let themed = RenderOptions::new(
        OutputDetail::Compact,
        &changed,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut presenter = BlockPresenter::default();
    let mut view = ConversationView::default();
    let point = ReadingPoint {
        root: ContentRoot::Block,
        point: TextPoint::Component {
            component: Component::Readiness,
            byte,
        },
    };
    let before = read_at(
        &mut presenter,
        &document,
        &mut view,
        (Key::Fact(source), point),
        160,
        &options,
    );
    assert!(before[0].to_string().contains(&marker));
    assert_eq!(view.anchor.unwrap().position, Some(point));
    for (width, options) in [(40, &themed), (180, &options), (160, &options)] {
        presenter.layouts.entries.clear();
        let rows = presenter.window(&document, &mut view, (width, 8), false, false, options);
        assert!(
            rows.iter()
                .map(ToString::to_string)
                .collect::<String>()
                .contains(&marker)
        );
        assert!(rows.iter().all(|row| row.width() <= width));
        assert_eq!(view.anchor.unwrap().position, Some(point));
        if width == 160 {
            assert_eq!(rows, before);
        }
    }
}

#[test]
fn child_preview_reading_tracks_its_occurrence_through_resize_and_settlement() {
    use crate::display_text::{Component, Field};
    use crate::transcript_render::{ContentRoot, ReadingPoint, TextPoint};
    use ion_core::{
        ActivityGroup, ActivityResult, ActivityState, ChildRunPhase, ChildRunPreview,
        DelegationPartialOutput, ToolActivity, ToolActivityKind, ToolOccurrence,
        TranscriptActivity, TranscriptActivityIdentity,
    };
    use serde_json::json;
    use uuid::Uuid;

    let source = TranscriptSource { entry: 2, part: 0 };
    let identity = TranscriptActivityIdentity::Tool(ToolOccurrence {
        assistant_entry: source.entry,
        ordinal: 0,
    });
    let running = TranscriptActivity {
        identity,
        call_id: "child".into(),
        name: "subagent".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Subagent,
            subject: None,
        },
        arguments: json!({"action":"start"}),
        result: None,
        state: ActivityState::Running,
        children: vec![],
        child_progress: Some(ChildRunPreview {
            run: Uuid::from_u128(1),
            session: Uuid::from_u128(2),
            elapsed_ms: 500,
            phase: ChildRunPhase::Responding,
            output: Some(DelegationPartialOutput {
                text: "LIVE_ANCHOR child preview ".repeat(40),
                ..Default::default()
            }),
        }),
    };
    let document = |activity: TranscriptActivity| TranscriptProjection {
        items: vec![
            item(1),
            TranscriptItem::ActivityGroup(ActivityGroup {
                source,
                turn: 1,
                open: activity.result.is_none(),
                thinking: vec![],
                activities: vec![activity],
            }),
        ],
    };
    for inline in [true, false] {
        let mut presenter = BlockPresenter::default();
        let mut view = ConversationView::default();
        let theme = Theme::default();
        let mut options = RenderOptions::new(
            OutputDetail::Compact,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let live = fixtures::document(document(running.clone()));
        let rows = read_at(
            &mut presenter,
            &live,
            &mut view,
            (
                Key::Fact(source),
                ReadingPoint {
                    root: ContentRoot::Activity(identity),
                    point: TextPoint::Component {
                        component: Component::Field(Field::ChildProgress),
                        byte: 0,
                    },
                },
            ),
            96,
            &options,
        );
        assert!(rows[0].to_string().contains("Provisional · LIVE_ANCHOR"));
        let anchor = view.anchor;
        options.detail = OutputDetail::Expanded;
        for width in [40, 96] {
            let rows = presenter.window(&live, &mut view, (width, 8), inline, true, &options);
            assert!(rows[0].to_string().contains("Provisional · LIVE_ANCHOR"));
            assert_eq!(
                view.anchor.map(|a| (a.key, a.position)),
                anchor.map(|a| (a.key, a.position))
            );
        }

        let done = TranscriptActivity {
            child_progress: None,
            state: ActivityState::Completed,
            result: Some(ActivityResult {
                projection: None,
                value: json!({"outcome":{"kind":"joined","answer":"COMMITTED_REPORT"}}),
                image_mime_types: vec![],
                artifacts: vec![],
                is_error: false,
            }),
            ..running.clone()
        };
        let mut settled = fixtures::document(document(done));
        fixtures::append(
            &mut settled,
            assistant(3, vec![TranscriptPart::Text("Later answer".into())]),
        );
        let rows = presenter.window(&settled, &mut view, (40, 8), inline, false, &options);
        assert!(rows[0].to_string().contains("Subagent · completed"));
        assert!(rows[1].to_string().contains("Report · COMMITTED_REPORT"));
        assert!(
            !rows
                .iter()
                .any(|row| row.to_string().contains("LIVE_ANCHOR"))
        );
        assert_eq!(view.top_source(), Some(source));
    }
}
