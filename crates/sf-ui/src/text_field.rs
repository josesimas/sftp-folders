//! Single-line text fields with a right-click menu: Cut, Copy, Paste and
//! Select all. egui's text fields take Ctrl+X, Ctrl+C and Ctrl+V but have
//! no menu of their own.

use eframe::egui;
use egui::text::{CCursor, CCursorRange};

/// Adds a single-line field for `text`, shaped by `build` (hint text,
/// width, ...). Password fields get only Paste and Select all: what is in
/// them is never copied out.
pub fn text_field(
    ui: &mut egui::Ui,
    text: &mut String,
    password: bool,
    build: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> egui::Response {
    let mut output = build(egui::TextEdit::singleline(text).password(password)).show(ui);
    let response = output.response.response.clone();
    // The selection survives the field losing focus to the menu.
    let mut selection = output
        .state
        .cursor
        .char_range()
        .unwrap_or_else(|| CCursorRange::one(CCursor::new(text.chars().count())));
    // egui moves the cursor to where any click lands, so the right-click
    // that opens the menu would lose the selection: put back the one from
    // before it, as other programs keep it.
    let before_key = response.id.with("selection before right-click");
    let right_clicked = response.hovered() && ui.input(|input| input.pointer.secondary_pressed());
    let before = ui
        .ctx()
        .data(|data| data.get_temp::<CCursorRange>(before_key));
    match before {
        Some(before) if right_clicked && !before.is_empty() => {
            selection = before;
            output.state.cursor.set_char_range(Some(before));
            output.state.clone().store(ui.ctx(), response.id);
        }
        _ => {
            ui.ctx()
                .data_mut(|data| data.insert_temp(before_key, selection));
        }
    }
    // Clicking in the menu takes the focus from the field, which drops its
    // selection: the menu works on the one there was when it opened.
    let menu_key = response.id.with("selection in menu");
    if right_clicked {
        ui.ctx()
            .data_mut(|data| data.insert_temp(menu_key, selection));
    } else if let Some(at_open) = ui
        .ctx()
        .data(|data| data.get_temp::<CCursorRange>(menu_key))
    {
        selection = at_open;
    }
    let selected = selection.as_sorted_char_range();
    let selected = selected.start.0..selected.end.0;
    let has_selection = !selected.is_empty();

    let mut action = None;
    response.context_menu(|ui| {
        if !password {
            if ui
                .add_enabled(has_selection, egui::Button::new("Cut"))
                .clicked()
            {
                action = Some(Action::Cut);
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Copy"))
                .clicked()
            {
                action = Some(Action::Copy);
            }
        }
        if ui.button("Paste").clicked() {
            action = Some(Action::Paste);
        }
        ui.separator();
        if ui
            .add_enabled(!text.is_empty(), egui::Button::new("Select all"))
            .clicked()
        {
            action = Some(Action::SelectAll);
        }
        if action.is_some() {
            ui.close();
        }
    });
    let Some(action) = action else {
        return response;
    };

    let bytes = byte_index(text, selected.start)..byte_index(text, selected.end);
    let cursor = match action {
        Action::Copy => {
            ui.ctx().copy_text(text[bytes].to_owned());
            selection
        }
        Action::Cut => {
            ui.ctx().copy_text(text[bytes.clone()].to_owned());
            text.replace_range(bytes, "");
            CCursorRange::one(CCursor::new(selected.start))
        }
        Action::Paste => match paste_text() {
            Some(pasted) => {
                text.replace_range(bytes, &pasted);
                CCursorRange::one(CCursor::new(selected.start + pasted.chars().count()))
            }
            None => selection,
        },
        Action::SelectAll => CCursorRange::select_all_str(text),
    };
    output.state.cursor.set_char_range(Some(cursor));
    output.state.store(ui.ctx(), response.id);
    response.request_focus();
    let mut response = response;
    if matches!(action, Action::Cut | Action::Paste) {
        response.mark_changed();
    }
    response
}

#[derive(Clone, Copy)]
enum Action {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// The byte offset of character `index`, or the end of `text`.
fn byte_index(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(byte, _)| byte)
}

/// The clipboard's text, made fit for a single-line field.
fn paste_text() -> Option<String> {
    let text = arboard::Clipboard::new().ok()?.get_text().ok()?;
    let line = single_line(&text);
    (!line.is_empty()).then_some(line)
}

/// Pasted text without line breaks; surrounding blank space, often picked
/// up when copying, is dropped.
fn single_line(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_indices() {
        assert_eq!(byte_index("abc", 0), 0);
        assert_eq!(byte_index("données", 5), 6);
        assert_eq!(byte_index("abc", 3), 3);
        assert_eq!(byte_index("abc", 9), 3);
    }

    #[test]
    fn pasted_text_is_one_line() {
        assert_eq!(single_line("  example.com\r\n"), "example.com");
        assert_eq!(single_line("a\nb"), "ab");
    }
}
