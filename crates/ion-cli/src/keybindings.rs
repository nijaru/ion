//! Application keys over decoded terminal events; never secret or raw-program input.
use std::path::Path;

use anyhow::{Context, Result, bail};
use ion_terminal::{KeyCode, KeyEvent, Modifiers};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

mod chord;
use chord::Chord;

pub(crate) const COMPOSER: u16 = 1;
pub(crate) const COMPLETION: u16 = 2;
pub(crate) const PICKER: u16 = 4;
pub(crate) const CHOICE: u16 = 8;
pub(crate) const TEXT: u16 = 16;
pub(crate) const DETAILS: u16 = 32;
pub(crate) const HISTORY: u16 = 64;
pub(crate) const MODEL_SCOPE: u16 = 128;
pub(crate) const REASONING_PICKER: u16 = 256;
pub(crate) const FIND: u16 = 512;
const PICK_LIST: u16 = PICKER | MODEL_SCOPE | REASONING_PICKER;
const GLOBAL: u16 = COMPOSER | COMPLETION | PICK_LIST | CHOICE | TEXT | DETAILS | HISTORY | FIND;
const EDIT: u16 = COMPOSER | TEXT;
const SELECT: u16 = COMPLETION | PICK_LIST | CHOICE | TEXT;

macro_rules! actions {
    ($($action:ident, $id:literal, $contexts:expr, [$($key:literal),*], $description:literal;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum KeyAction { $($action),* }
        const DEFINITIONS: &[Definition] = &[$(Definition {
            action: KeyAction::$action, id: $id, contexts: $contexts,
            defaults: &[$($key),*], description: $description,
        }),*];
    };
}

actions! {
    Interrupt, "app.interrupt", GLOBAL, ["ctrl+c"], "Stop work or cancel a clipboard read; clear an idle draft, or press twice on an empty composer to exit";
    Suspend, "app.suspend", GLOBAL, ["ctrl+z"], "Suspend the terminal job";
    Exit, "app.exit", EDIT, ["ctrl+d"], "Delete forward or exit an empty composer";
    CycleReasoning, "app.thinking.cycle", COMPOSER, ["shift+tab"], "Cycle this route's generation effort";
    ReasoningSave, "app.thinking.save", REASONING_PICKER, ["ctrl+s"], "Set the default generation effort";
    Model, "app.model.select", COMPOSER, ["ctrl+l"], "Choose Session model";
    ModelForward, "app.model.cycleForward", COMPOSER, ["ctrl+p"], "Cycle to next locally ready model";
    ModelBackward, "app.model.cycleBackward", COMPOSER, ["ctrl+shift+p"], "Cycle to previous locally ready model";
    ScopeSave, "app.models.save", PICKER | MODEL_SCOPE, ["ctrl+s"], "Save the model selection or ordered model scope";
    ScopeEnable, "app.models.enableAll", MODEL_SCOPE, ["ctrl+a"], "Enable all models matching the search";
    ScopeClear, "app.models.clearAll", MODEL_SCOPE, ["ctrl+x"], "Clear all models matching the search";
    ScopeProvider, "app.models.toggleProvider", MODEL_SCOPE, ["ctrl+p"], "Toggle all known models for the selected provider";
    ScopeMoveUp, "app.models.reorderUp", MODEL_SCOPE, ["alt+up"], "Move an enabled model up in the full cycle order";
    ScopeMoveDown, "app.models.reorderDown", MODEL_SCOPE, ["alt+down"], "Move an enabled model down in the full cycle order";
    ScopeReset, "app.models.reset", MODEL_SCOPE, ["ctrl+r"], "Reset scope to all current and future models";
    External, "app.editor.external", EDIT, ["ctrl+g"], "Open external editor";
    Paste, "app.clipboard.pasteImage", COMPOSER, ["ctrl+v"], "Paste clipboard file paths, an image, or text";
    Attachments, "app.attachments.manage", COMPOSER, ["alt+i"], "Inspect or remove a draft attachment";
    Copy, "app.message.copy", COMPOSER | DETAILS, ["ctrl+x"], "Copy answer or selected tool evidence";
    Transcript, "app.transcript.open", COMPOSER | HISTORY | FIND, ["alt+t"], "Open or close the read-only transcript";
    TranscriptPrevious, "tui.altScreen.previousPrompt", COMPOSER | HISTORY, ["ctrl+shift+up", "ctrl+up"], "Jump to the previous message in fullscreen or transcript history";
    TranscriptNext, "tui.altScreen.nextPrompt", COMPOSER | HISTORY, ["ctrl+shift+down", "ctrl+down"], "Jump to the next message in fullscreen or transcript history";
    TranscriptTail, "tui.altScreen.bottom", COMPOSER | HISTORY | FIND, ["ctrl+end"], "Follow the fullscreen transcript or return to the latest history page";
    TranscriptFind, "tui.altScreen.search", COMPOSER | HISTORY | FIND, ["ctrl+shift+f"], "Find text within a committed transcript page";
    FindNext, "tui.altScreen.searchNext", FIND, ["enter", "ctrl+g"], "Find on this page or select the next match";
    FindPrevious, "tui.altScreen.searchPrevious", FIND, ["shift+enter", "ctrl+shift+g"], "Select the previous page match";
    ExpandTools, "app.tools.expand", COMPOSER | HISTORY, ["ctrl+o"], "Open or close expanded tool output in the transcript";
    ToggleThinking, "app.thinking.toggle", COMPOSER, ["ctrl+t"], "Show or hide thinking in chat";
    InspectOutput, "app.tools.inspect", COMPOSER | DETAILS | HISTORY | FIND, ["alt+o"], "Inspect output, inspect the current transcript position, or close inspection";
    FollowUp, "app.message.followUp", COMPOSER, ["alt+enter"], "Queue a follow-up while busy; submit normally when idle";
    Dequeue, "app.message.dequeue", COMPOSER, ["alt+up"], "Withdraw queued steering and follow-ups; cycle returned drafts";
    Scope, "tui.select.toggleScope", PICKER, ["tab"], "Toggle model shortlist/all routes or Session folder scope";
    Resume, "app.session.resume", COMPOSER, [], "Resume a saved Session";
    NamedSessions, "app.session.toggleNamedFilter", PICKER, ["ctrl+n"], "Toggle named Sessions only";
    Submit, "tui.input.submit", EDIT, ["enter"], "Submit composer or custom answer";
    NewLine, "tui.input.newLine", EDIT, ["shift+enter", "ctrl+enter", "ctrl+j"], "Insert newline";
    Tab, "tui.input.tab", EDIT | COMPLETION, ["tab"], "Complete a path/command; otherwise insert tab";
    Confirm, "tui.select.confirm", COMPLETION | PICK_LIST | CHOICE, ["enter"], "Accept the visible selected item";
    Cancel, "tui.select.cancel", GLOBAL, ["escape"], "Dismiss local UI or stop work; press twice on an empty composer to open the Session tree";
    SelectUp, "tui.select.up", SELECT, ["up"], "Move up in completion or modal input";
    SelectDown, "tui.select.down", SELECT, ["down"], "Move down in completion or modal input";
    SelectPageUp, "tui.select.pageUp", PICK_LIST, ["pageup"], "Move up one visible picker page";
    SelectPageDown, "tui.select.pageDown", PICK_LIST, ["pagedown"], "Move down one visible picker page";
    Toggle, "tui.select.toggle", PICK_LIST | CHOICE, ["space"], "Toggle a setting or multi-select option";
    QuestionCollapse, "tui.question.toggleCollapsed", CHOICE | TEXT, ["ctrl+]"], "Hide/reopen the pending question without releasing input";
    QuestionNext, "tui.question.next", CHOICE, ["tab", "right"], "Next question or batch review";
    QuestionPrevious, "tui.question.previous", CHOICE, ["shift+tab", "left"], "Previous question or batch review";
    CursorUp, "tui.editor.cursorUp", COMPOSER, ["up"], "Move up or to draft start; browse older prompts";
    CursorDown, "tui.editor.cursorDown", COMPOSER, ["down"], "Move down or to draft end; return toward the current draft";
    Left, "tui.editor.cursorLeft", EDIT | FIND, ["left", "ctrl+b"], "Move left by grapheme";
    Right, "tui.editor.cursorRight", EDIT | FIND, ["right", "ctrl+f"], "Move right by grapheme";
    WordLeft, "tui.editor.cursorWordLeft", EDIT, ["ctrl+left", "alt+left", "alt+b"], "Move left by word";
    WordRight, "tui.editor.cursorWordRight", EDIT, ["ctrl+right", "alt+right", "alt+f"], "Move right by word";
    LineStart, "tui.editor.cursorLineStart", EDIT | FIND, ["home", "ctrl+a"], "Move to line start";
    LineEnd, "tui.editor.cursorLineEnd", EDIT | FIND, ["end", "ctrl+e"], "Move to line end";
    Backspace, "tui.editor.deleteCharBackward", EDIT | PICK_LIST | FIND, ["backspace"], "Delete previous grapheme";
    Delete, "tui.editor.deleteCharForward", EDIT | FIND, ["delete"], "Delete next grapheme";
    KillWordBackward, "tui.editor.deleteWordBackward", EDIT, ["ctrl+w", "alt+backspace"], "Kill previous word";
    KillWordForward, "tui.editor.deleteWordForward", EDIT, ["alt+d", "alt+delete"], "Kill next word";
    KillLineBackward, "tui.editor.deleteToLineStart", EDIT, ["ctrl+u"], "Kill to line start";
    KillLineForward, "tui.editor.deleteToLineEnd", EDIT, ["ctrl+k"], "Kill to line end";
    Undo, "tui.editor.undo", COMPOSER, ["ctrl+-"], "Undo composer edit";
    Redo, "tui.editor.redo", COMPOSER, ["ctrl+alt+-"], "Redo composer edit";
    Yank, "tui.editor.yank", COMPOSER, ["ctrl+y"], "Yank last kill";
    YankPop, "tui.editor.yankPop", COMPOSER, ["alt+y"], "Cycle directly preceding yank";
    PageUp, "tui.editor.pageUp", COMPOSER | DETAILS | CHOICE | HISTORY | FIND, ["pageup"], "Scroll up or load the previous find page";
    PageDown, "tui.editor.pageDown", COMPOSER | DETAILS | CHOICE | HISTORY | FIND, ["pagedown"], "Scroll down or load the next find page";
    DetailUp, "app.details.up", DETAILS | HISTORY, ["up"], "Scroll details or transcript up one row";
    DetailDown, "app.details.down", DETAILS | HISTORY, ["down"], "Scroll details or transcript down one row";
    SaveOutput, "app.details.saveOutput", DETAILS, ["s"], "Save the selected capture or the first visible capture summary";
    BrowseOutput, "app.details.browseOutput", DETAILS, ["o"], "Browse retained command output";
    ChildTasks, "app.details.childTasks", DETAILS, ["t"], "Open the child run in /tasks";
    PreviousHunk, "app.details.previousHunk", DETAILS, ["["], "Jump to the previous recorded diff hunk on this detail page";
    NextHunk, "app.details.nextHunk", DETAILS, ["]"], "Jump to the next recorded diff hunk on this detail page";
    InspectEntry, "app.details.inspectEntry", DETAILS, ["enter"], "Expand omitted evidence at the top of an archived page";
    DetailStart, "app.details.start", DETAILS, ["home"], "Jump to the start of the current detail page";
    DetailEnd, "app.details.end", DETAILS | HISTORY, ["end"], "Jump to the end of details or follow the transcript tail";
    Earlier, "app.details.previousPage", DETAILS, ["left"], "Show earlier detail page";
    Later, "app.details.nextPage", DETAILS, ["right"], "Show later detail page";
}

impl KeyAction {
    /// Unconditional activations; widgets own conditional Tab, Toggle and Exit behavior.
    pub(crate) fn requires_fresh_press(self) -> bool {
        matches!(
            self,
            Self::Confirm
                | Self::Cancel
                | Self::Submit
                | Self::FollowUp
                | Self::External
                | Self::Transcript
                | Self::TranscriptFind
                | Self::Attachments
                | Self::ExpandTools
                | Self::ToggleThinking
                | Self::InspectOutput
                | Self::SaveOutput
                | Self::BrowseOutput
                | Self::ChildTasks
                | Self::InspectEntry
                | Self::CycleReasoning
                | Self::ReasoningSave
                | Self::QuestionCollapse
                | Self::Scope
                | Self::ScopeSave
                | Self::NamedSessions
        )
    }
}

struct Definition {
    action: KeyAction,
    id: &'static str,
    contexts: u16,
    defaults: &'static [&'static str],
    description: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) struct KeyBindings {
    keys: Vec<Vec<Chord>>,
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            keys: DEFINITIONS
                .iter()
                .map(|definition| {
                    definition
                        .defaults
                        .iter()
                        .map(|key| Chord::parse(key).expect("valid built-in binding"))
                        .collect()
                })
                .collect(),
        }
    }
}

impl KeyBindings {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        let bytes = match ion_app::file_io::read_bounded(&root.join("keybindings.json"), 64 * 1024)
        {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).context("read keybindings.json"),
        };
        Self::parse(&bytes)
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        let overrides: Overrides = serde_json::from_slice(bytes).map_err(|error| {
            // JSON type errors can contain private values. Report location only.
            anyhow::anyhow!("invalid keybindings.json at line {}, column {}: expected known action IDs and a key string or array of key strings", error.line(), error.column())
        })?;
        let mut result = Self::default();
        for (index, values) in overrides.0 {
            let mut keys = Vec::new();
            for chord in values {
                if !keys.contains(&chord) {
                    keys.push(chord);
                }
            }
            result.keys[index] = keys;
        }
        result.validate()?;
        Ok(result)
    }

    fn validate(&self) -> Result<()> {
        for (index, definition) in DEFINITIONS.iter().enumerate() {
            for (other, second) in DEFINITIONS.iter().enumerate().skip(index + 1) {
                if definition.contexts & second.contexts != 0
                    && self.keys[index]
                        .iter()
                        .any(|key| self.keys[other].contains(key))
                {
                    bail!(
                        "conflicting keybindings for {} and {} in the same input context; remove the shared key from one action",
                        definition.id,
                        second.id
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn action(&self, context: u16, event: KeyEvent) -> Option<KeyAction> {
        let event = Chord::from_event(event);
        DEFINITIONS
            .iter()
            .zip(&self.keys)
            .find_map(|(definition, keys)| {
                (definition.contexts & context != 0 && keys.contains(&event))
                    .then_some(definition.action)
            })
    }

    pub(crate) fn matches(&self, action: KeyAction, event: KeyEvent) -> bool {
        self.keys[action as usize].contains(&Chord::from_event(event))
    }

    pub(crate) fn hint(&self, action: KeyAction) -> String {
        self.bound_hint(action).unwrap_or_else(|| "unbound".into())
    }

    pub(crate) fn bound_hint(&self, action: KeyAction) -> Option<String> {
        self.keys[action as usize].first().map(ToString::to_string)
    }

    pub(crate) fn label(&self, action: KeyAction) -> String {
        if self.keys[action as usize].is_empty() {
            "unbound".into()
        } else {
            self.keys[action as usize]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }

    pub(crate) fn help(&self) -> String {
        let mut output = String::from(
            "Keys · user keybindings.json · /reload applies changes\nMissing actions keep defaults; a string/array replaces them; [] disables.\nKeys may repeat across focused contexts, not within one context.\nSecret entry and attached raw programs retain their physical controls.\n",
        );
        for definition in DEFINITIONS {
            output.push_str(&format!(
                "\n{} · {}\n  {}",
                definition.id,
                self.label(definition.action),
                definition.description
            ));
        }
        output
    }
}

struct ConfiguredKeys(Vec<Chord>);

impl<'de> Deserialize<'de> for ConfiguredKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct KeysVisitor;
        impl<'de> Visitor<'de> for KeysVisitor {
            type Value = ConfiguredKeys;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a key string or array of key strings")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Chord::parse(value)
                    .map(|key| ConfiguredKeys(vec![key]))
                    .map_err(de::Error::custom)
            }
            fn visit_seq<S: SeqAccess<'de>>(
                self,
                mut sequence: S,
            ) -> std::result::Result<Self::Value, S::Error> {
                let mut keys = Vec::new();
                while let Some(key) = sequence.next_element()? {
                    keys.push(key);
                }
                Ok(ConfiguredKeys(keys))
            }
        }
        deserializer.deserialize_any(KeysVisitor)
    }
}

struct Overrides(Vec<(usize, Vec<Chord>)>);
impl<'de> Deserialize<'de> for Overrides {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct BindingsVisitor;
        impl<'de> Visitor<'de> for BindingsVisitor {
            type Value = Overrides;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("keybinding action object")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut entries = Vec::new();
                while let Some(id) = map.next_key::<String>()? {
                    let index = DEFINITIONS
                        .iter()
                        .position(|definition| definition.id == id)
                        .ok_or_else(|| de::Error::custom("unknown action"))?;
                    if entries.iter().any(|(found, _)| *found == index) {
                        return Err(de::Error::custom("duplicate action"));
                    }
                    let ConfiguredKeys(values) = map.next_value()?;
                    entries.push((index, values));
                }
                Ok(Overrides(entries))
            }
        }
        deserializer.deserialize_map(BindingsVisitor)
    }
}

pub(crate) fn key_label(key: KeyEvent) -> String {
    Chord::from_event(key).to_string()
}

pub(crate) fn printable(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(ch)
            if !ch.is_control()
                && !key.modifiers.contains(Modifiers::CONTROL)
                && !key.modifiers.contains(Modifiers::ALT) =>
        {
            Some(ch)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hunk_bindings_are_detail_only_and_validate_overrides() {
        let defaults = KeyBindings::default();
        defaults.validate().unwrap();
        for (ch, action) in [('[', KeyAction::PreviousHunk), (']', KeyAction::NextHunk)] {
            let key = KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE);
            assert_eq!(defaults.action(DETAILS, key), Some(action));
            assert_eq!(defaults.action(GLOBAL ^ DETAILS, key), None);
        }
        for key in ["up", "right", "ctrl+x", "s", "o", "enter", "alt+o", "["] {
            let config = format!(r#"{{"app.details.nextHunk":"{key}"}}"#);
            let error = KeyBindings::parse(config.as_bytes()).unwrap_err();
            assert!(error.to_string().contains("conflicting keybindings"));
        }
    }

    #[test]
    fn child_tasks_binding_is_detail_only_and_conflict_checked() {
        let keys = KeyBindings::default();
        keys.validate().unwrap();
        let t = KeyEvent::new(KeyCode::Char('t'), Modifiers::NONE);
        assert_eq!(keys.action(DETAILS, t), Some(KeyAction::ChildTasks));
        assert_eq!(keys.action(GLOBAL ^ DETAILS, t), None);
        for key in ["esc", "o", "[", "enter", "right"] {
            let config = format!(r#"{{"app.details.childTasks":"{key}"}}"#);
            assert!(
                KeyBindings::parse(config.as_bytes())
                    .unwrap_err()
                    .to_string()
                    .contains("conflicting keybindings")
            );
        }
    }

    #[test]
    fn provider_toggle_and_model_cycle_share_a_key_not_a_context() {
        let keys = KeyBindings::default();
        let p = KeyEvent::new(KeyCode::Char('p'), Modifiers::CONTROL);
        assert_eq!(keys.action(COMPOSER, p), Some(KeyAction::ModelForward));
        assert_eq!(keys.action(MODEL_SCOPE, p), Some(KeyAction::ScopeProvider));
        assert!(
            KeyBindings::parse(br#"{"tui.select.up":"ctrl+p"}"#)
                .unwrap_err()
                .to_string()
                .contains("app.models.toggleProvider")
        );
        let custom =
            KeyBindings::parse(br#"{"app.models.toggleProvider":[],"tui.select.up":"ctrl+p"}"#)
                .unwrap();
        assert_eq!(custom.action(MODEL_SCOPE, p), Some(KeyAction::SelectUp));
        assert_eq!(custom.action(COMPOSER, p), Some(KeyAction::ModelForward));
    }

    #[test]
    fn effort_and_model_defaults_have_independent_save_keys() {
        let save = KeyEvent::new(KeyCode::Char('s'), Modifiers::CONTROL);
        let keys = KeyBindings::default();
        assert_eq!(keys.action(MODEL_SCOPE, save), Some(KeyAction::ScopeSave));
        assert_eq!(
            keys.action(REASONING_PICKER, save),
            Some(KeyAction::ReasoningSave)
        );
        let remapped = KeyBindings::parse(br#"{"app.thinking.save":"ctrl+g"}"#).unwrap();
        assert_eq!(remapped.action(PICKER, save), Some(KeyAction::ScopeSave));
        assert_eq!(remapped.action(REASONING_PICKER, save), None);
        let g = KeyEvent::new(KeyCode::Char('g'), Modifiers::CONTROL);
        assert_eq!(
            remapped.action(REASONING_PICKER, g),
            Some(KeyAction::ReasoningSave)
        );
        assert_eq!(remapped.action(COMPOSER, g), Some(KeyAction::External));
    }

    #[test]
    fn replacements_disabling_and_focused_aliases_are_unambiguous() {
        KeyBindings::default().validate().unwrap();
        let keys = KeyBindings::parse(br#"{"app.model.select":["alt+m","alt+M"],"tui.editor.undo":[],"tui.select.confirm":"ctrl+g"}"#).unwrap();
        assert_eq!(keys.label(KeyAction::Model), "Alt-M");
        assert_eq!(keys.label(KeyAction::Undo), "unbound");
        let event = KeyEvent::new(KeyCode::Char('g'), Modifiers::CONTROL);
        assert_eq!(keys.action(PICKER, event), Some(KeyAction::Confirm));
        assert_eq!(keys.action(COMPOSER, event), Some(KeyAction::External));
        assert!(!keys.matches(
            KeyAction::Model,
            KeyEvent::new(KeyCode::Char('l'), Modifiers::CONTROL)
        ));
        assert!(
            KeyBindings::parse(br#"{"app.model.select":"ctrl+g"}"#)
                .unwrap_err()
                .to_string()
                .contains("conflicting")
        );
    }
    #[test]
    fn repeats_match_the_same_default_and_remapped_editing_chords() {
        for keys in [
            KeyBindings::default(),
            KeyBindings::parse(br#"{"tui.select.pageDown":"ctrl+f"}"#).unwrap(),
        ] {
            for (context, press) in [
                (COMPOSER, KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
                (COMPOSER, KeyEvent::new(KeyCode::Backspace, Modifiers::NONE)),
                (PICKER, KeyEvent::new(KeyCode::PageDown, Modifiers::NONE)),
                (
                    PICKER,
                    KeyEvent::new(KeyCode::Char('f'), Modifiers::CONTROL),
                ),
            ] {
                let repeat = KeyEvent {
                    repeat: true,
                    ..press
                };
                assert_eq!(keys.action(context, press), keys.action(context, repeat));
                assert_eq!(key_label(press), key_label(repeat));
            }
        }
    }

    #[test]
    fn file_loading_is_bounded_and_missing_is_the_only_default_fallback() {
        let root = std::env::temp_dir().join(format!("ion-key-config-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(
            KeyBindings::load(&root).unwrap().label(KeyAction::Model),
            "Ctrl-L"
        );
        let path = root.join("keybindings.json");
        std::fs::write(&path, b"\xef\xbb\xbf{\"app.model.select\":\"alt+m\"}").unwrap();
        assert_eq!(
            KeyBindings::load(&root).unwrap().label(KeyAction::Model),
            "Alt-M"
        );
        std::fs::write(&path, "{\n  \"app.model.select\": true\n}").unwrap();
        let error = KeyBindings::load(&root).err().unwrap().to_string();
        assert!(error.contains("line 2"), "{error}");
        std::fs::write(&path, vec![b' '; 64 * 1024 + 1]).unwrap();
        let error = KeyBindings::load(&root).err().unwrap();
        assert!(format!("{error:#}").contains("65536-byte read bound"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_configuration_does_not_expose_private_values() {
        for bytes in [
            br#"[]"#.as_slice(),
            br#"{"private-secret": "foo"}"#,
            br#"{"app.model.select":42}"#,
            br#"{"app.model.select":"alt+m","app.model.select":[]}"#,
            br#"{"app.model.select":"private-secret"}"#,
        ] {
            let error = KeyBindings::parse(bytes).err().unwrap().to_string();
            assert!(!error.contains("private-secret"));
        }
    }
}
