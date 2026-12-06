use std::collections::HashSet;

use super::{Choice, MenuKind};
use crate::{PickerRow, TuiApp};

impl TuiApp {
    pub(in crate::app) fn start_models(&mut self, query: &str) {
        let active = self
            .footer
            .settings
            .as_ref()
            .map(|s| Choice::Model(format!("{}/{}", s.model.provider.0, s.model.model.0)));
        self.status = None;
        self.open_menu(MenuKind::Model, Vec::new(), active);
        if let Some(menu) = &mut self.menu {
            menu.paste(query);
        }
    }

    pub(in crate::app) fn models_request(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|menu| menu.kind == MenuKind::Model && menu.loading)
            .map(|menu| menu.token)
    }

    pub(in crate::app) fn model_rows(
        &mut self,
        token: u64,
        rows: Vec<PickerRow<String>>,
        done: bool,
    ) {
        let Some(menu) = self
            .menu
            .as_mut()
            .filter(|menu| menu.kind == MenuKind::Model && menu.loading && menu.token == token)
        else {
            return;
        };
        let n = menu.all_rows.len();
        let mut seen: HashSet<_> = menu
            .all_rows
            .iter()
            .filter_map(|row| match &row.id {
                Choice::Model(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        let rows = rows
            .into_iter()
            .filter(|row| seen.insert(row.id.clone()))
            .collect();
        menu.all_rows.extend(Choice::rows(rows, Choice::Model));
        if menu.all_rows.len() != n {
            let preferred = if n == 0 {
                menu.active.clone()
            } else {
                menu.picker.selected().map(|row| row.id.clone())
            };
            menu.filter(preferred);
        }
        menu.loading = !done;
        self.scheduler.immediate();
    }
}

pub(super) fn rank(rows: &[PickerRow<Choice>], query: &str) -> Vec<PickerRow<Choice>> {
    let mut ranked: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let Choice::Model(id) = &row.id else {
                return None;
            };
            let id = id.to_lowercase();
            let model = id.split_once('/').map_or(id.as_str(), |(_, model)| model);
            let score = score(&id, query)
                .into_iter()
                .chain(score(model, query))
                .min()?;
            Some((score, row))
        })
        .collect();
    ranked.sort_by_key(|(score, _)| *score);
    ranked.into_iter().map(|(_, row)| row.clone()).collect()
}

fn score(text: &str, query: &str) -> Option<(u8, usize, usize)> {
    if text == query {
        return Some((0, 0, 0));
    }
    if let Some(i) = text.find(query) {
        return Some((if i == 0 { 1 } else { 2 }, i, text.len()));
    }
    let mut chars = text.char_indices();
    let mut query = query.chars();
    let first = query.next()?;
    let (start, _) = chars.find(|&(_, c)| c == first)?;
    let mut end = start;
    for c in query {
        end = chars.find(|&(_, ch)| ch == c)?.0;
    }
    Some((3, end - start, start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Key;

    fn row(id: &str) -> PickerRow<String> {
        PickerRow {
            id: id.into(),
            label: id.into(),
            available: true,
        }
    }

    #[test]
    fn fuzzy_query_ranks_exact_prefix_substring_then_subsequence() {
        let rows = Choice::rows(
            [
                "local/q-w-e-n",
                "local/fast-qwen",
                "local/qwen4",
                "local/Qwen",
                "local/llama",
            ]
            .map(row)
            .to_vec(),
            Choice::Model,
        );
        let ranked = rank(&rows, "qwen");
        assert_eq!(
            ranked.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            [
                "local/Qwen",
                "local/qwen4",
                "local/fast-qwen",
                "local/q-w-e-n"
            ]
        );
        assert_eq!(rank(&rows, "l/qw").len(), 4);
    }

    #[test]
    fn refresh_keeps_the_highlight_but_typing_selects_the_best_match() {
        let mut app = TuiApp::new(80, 24);
        app.start_models("qw");
        let token = app.models_request().unwrap();
        app.model_rows(
            token,
            ["local/qwen-a", "local/qwen-b"].map(row).to_vec(),
            false,
        );
        app.key(Key::Down);
        app.model_rows(token, ["local/qwen-b", "local/qw"].map(row).to_vec(), true);
        let select = |app: &TuiApp| {
            app.menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .unwrap()
                .label
                .clone()
        };
        assert_eq!(select(&app), "local/qwen-b");
        assert_eq!(app.menu.as_ref().unwrap().picker.len(), 3);
        app.key(Key::Char('e'));
        assert_eq!(select(&app), "local/qwen-a");
        app.key(Key::Escape);
        app.start_models("");
        app.model_rows(token, vec![row("late")], true);
        assert_eq!(app.menu.as_ref().unwrap().picker.len(), 0);
    }
}
