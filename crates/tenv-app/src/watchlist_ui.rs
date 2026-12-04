//! egui view of a watchlist panel: toolbar (link chip, list selector, list menu, add-symbol
//! field, badges), an optional inline prompt, the column header and the rows.
//!
//! The view only changes view state (selection, sort, prompts, link group) and queues
//! [`WatchlistAction`]s; the stored list changes in
//! [`crate::state::AppState::process_watchlist_actions`].

use egui::{Align2, Color32, FontId, Key, Popup, PopupCloseBehavior, Rect, RichText, Sense, Ui};
use tenv_charts::ticks::{default_price_decimals, format_price, format_volume};
use tenv_store::{WatchlistId, WatchlistSummary};

use crate::panel::MAX_SYMBOL_INPUT;
use crate::sink::CommandSink;
use crate::watchlist::{
    display_order, Column, EditPrompt, RowKind, SortState, SymbolRow, WatchlistAction,
    WatchlistPanel,
};
use crate::widgets::{badge, link_chip, DELAYED, DOWN, ERROR, UP};

const ROW_HEIGHT: f32 = 20.0;
/// Column widths as shares of the panel width.
const WIDTHS: [f32; 5] = [0.28, 0.19, 0.16, 0.16, 0.21];

/// Horizontal extent `[x0, x1)` of column `i` in `rect`.
fn column_span(rect: Rect, i: usize) -> (f32, f32) {
    let w = rect.width();
    let x0 = rect.left() + WIDTHS[..i].iter().sum::<f32>() * w;
    (x0, x0 + WIDTHS[i] * w)
}

impl WatchlistPanel {
    /// Draws the panel. `lists` are the stored watchlists (for the selector); `focused` tells
    /// whether this tab has keyboard focus in the dock (for the Delete key).
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        sink: &dyn CommandSink,
        lists: &[WatchlistSummary],
        focused: bool,
    ) {
        ui.horizontal_wrapped(|ui| {
            let mut link = self.link();
            if link_chip(ui, &mut link) {
                self.set_link(link);
            }
            self.list_selector(ui, lists);
            self.list_menu(ui);
            self.add_field(ui, sink);
            if self.any_delayed() {
                badge(ui, "Delayed", DELAYED)
                    .on_hover_text("Some quotes are delayed (no real-time entitlement)");
            }
        });
        if let Some(msg) = self.status().map(str::to_owned) {
            ui.horizontal(|ui| {
                ui.label(RichText::new(msg).color(ERROR).small());
                if ui.small_button("x").on_hover_text("Dismiss").clicked() {
                    self.set_status(None);
                }
            });
        }
        self.prompt_ui(ui);
        if self.list_id().is_none() {
            ui.add_space(8.0);
            ui.label(RichText::new("No watchlist. Create one from the ... menu.").weak());
            return;
        }
        self.header(ui);
        self.rows_ui(ui, focused);
    }

    fn list_selector(&mut self, ui: &mut Ui, lists: &[WatchlistSummary]) {
        let current = self.list_id();
        let mut chosen: Option<WatchlistId> = None;
        let text = if self.name().is_empty() {
            "(none)".to_owned()
        } else {
            self.name().to_owned()
        };
        egui::ComboBox::from_id_salt(("wl-list", self.id()))
            .selected_text(text)
            .width(100.0)
            .show_ui(ui, |ui| {
                for l in lists {
                    if ui
                        .selectable_label(current == Some(l.id), l.name.as_str())
                        .clicked()
                    {
                        chosen = Some(l.id);
                    }
                }
            });
        if let Some(id) = chosen.filter(|id| Some(*id) != current) {
            self.push_action(WatchlistAction::SelectList(id));
        }
    }

    fn list_menu(&mut self, ui: &mut Ui) {
        let has_list = self.list_id().is_some();
        ui.menu_button("...", |ui| {
            if ui.button("New list...").clicked() {
                self.prompt = Some(EditPrompt::NewList(String::new()));
                ui.close();
            }
            if ui
                .add_enabled(has_list, egui::Button::new("Rename list..."))
                .clicked()
            {
                self.prompt = Some(EditPrompt::RenameList(self.name().to_owned()));
                ui.close();
            }
            if ui
                .add_enabled(has_list, egui::Button::new("Add section..."))
                .clicked()
            {
                self.prompt = Some(EditPrompt::AddSection(String::new()));
                ui.close();
            }
            ui.separator();
            if ui
                .add_enabled(has_list, egui::Button::new("Delete list"))
                .clicked()
            {
                self.prompt = Some(EditPrompt::ConfirmDeleteList);
                ui.close();
            }
        })
        .response
        .on_hover_text("Watchlist menu");
    }

    fn add_field(&mut self, ui: &mut Ui, sink: &dyn CommandSink) {
        if self.list_id().is_none() {
            return;
        }
        let edit = egui::TextEdit::singleline(&mut self.search.text)
            .hint_text("Add symbol")
            .desired_width(80.0)
            .char_limit(MAX_SYMBOL_INPUT);
        let resp = ui.add(edit);
        if resp.changed() {
            self.search_changed(sink);
        }
        if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            self.request_add(sink);
            return;
        }
        if ui.input(|i| i.key_pressed(Key::Escape)) {
            self.search.open = false;
        }
        if !self.search.open || self.search.results.is_empty() {
            return;
        }
        let mut chosen = None;
        let popup = Popup::from_response(&resp)
            .open(true)
            .close_behavior(PopupCloseBehavior::IgnoreClicks)
            .width(320.0)
            .show(|ui| {
                for (i, r) in self.search.results.iter().enumerate().take(12) {
                    let description: String = r.description.chars().take(24).collect();
                    let text = format!(
                        "{:<10} {:<8} {description}",
                        r.contract.display_name(),
                        r.contract.sec_type,
                    );
                    if ui
                        .selectable_label(false, RichText::new(text).monospace())
                        .clicked()
                    {
                        chosen = Some(i);
                    }
                }
            });
        if let Some(c) = chosen.and_then(|i| self.search.results.get(i).cloned()) {
            self.add_contract(c.contract);
            return;
        }
        let popup_rect = popup.map(|p| p.response.rect);
        let clicked_outside = ui.input(|i| {
            i.pointer.any_pressed()
                && i.pointer.interact_pos().is_some_and(|p| {
                    !resp.rect.contains(p) && !popup_rect.is_some_and(|r| r.contains(p))
                })
        });
        if clicked_outside {
            self.search.open = false;
        }
    }

    fn prompt_ui(&mut self, ui: &mut Ui) {
        let Some(mut prompt) = self.prompt.take() else {
            return;
        };
        let mut keep = true;
        ui.horizontal(|ui| {
            let (label, text) = match &mut prompt {
                EditPrompt::NewList(t) => ("New list:", Some(t)),
                EditPrompt::RenameList(t) => ("Rename list:", Some(t)),
                EditPrompt::AddSection(t) => ("Section:", Some(t)),
                EditPrompt::RenameSection(_, t) => ("Rename section:", Some(t)),
                EditPrompt::ConfirmDeleteList => ("Delete this watchlist?", None),
            };
            ui.label(label);
            let mut submit = false;
            if let Some(t) = text {
                let resp = ui.add(
                    egui::TextEdit::singleline(t)
                        .desired_width(140.0)
                        .char_limit(tenv_store::MAX_NAME_LEN),
                );
                if !resp.has_focus() && !resp.lost_focus() {
                    resp.request_focus();
                }
                submit = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            }
            let ok = if matches!(prompt, EditPrompt::ConfirmDeleteList) {
                "Delete"
            } else {
                "OK"
            };
            if ui.button(ok).clicked() || submit {
                if let Some(action) = prompt_action(&prompt) {
                    self.push_action(action);
                }
                keep = false;
            }
            if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                keep = false;
            }
        });
        if keep {
            self.prompt = Some(prompt);
        }
    }

    fn header(&mut self, ui: &mut Ui) {
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, ROW_HEIGHT), Sense::hover());
        let sort = self.sort();
        for (i, col) in Column::ALL.into_iter().enumerate() {
            let (x0, x1) = column_span(rect, i);
            let cell = Rect::from_x_y_ranges(x0..=x1, rect.y_range());
            let resp = ui
                .interact(
                    cell,
                    ui.scope_id().with(("wl-head", self.id(), i)),
                    Sense::click(),
                )
                .on_hover_text("Sort (click again to reverse, a third time for the list order)");
            let arrow = match sort {
                SortState::By { column, descending } if column == col => {
                    if descending {
                        " v"
                    } else {
                        " ^"
                    }
                }
                _ => "",
            };
            let color = if resp.hovered() {
                ui.visuals().strong_text_color()
            } else {
                ui.visuals().weak_text_color()
            };
            paint_cell(
                ui,
                cell,
                &format!("{}{arrow}", col.label()),
                col != Column::Symbol,
                color,
            );
            if resp.clicked() {
                self.set_sort(sort.clicked(col));
            }
        }
        ui.painter().hline(
            rect.x_range(),
            rect.bottom(),
            ui.visuals().widgets.noninteractive.bg_stroke,
        );
    }

    fn rows_ui(&mut self, ui: &mut Ui, focused: bool) {
        let order = display_order(self.rows(), self.sort());
        let manual = self.sort() == SortState::Manual;
        let mut clicked: Option<usize> = None;
        let mut menu_action: Option<WatchlistAction> = None;
        let mut rename: Option<EditPrompt> = None;
        let selected = self.selected();
        let mut buf = String::new();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, ROW_HEIGHT, order.len(), |ui, range| {
                for k in range {
                    let Some(&i) = order.get(k) else { continue };
                    let Some(row) = self.rows().get(i) else {
                        continue;
                    };
                    let w = ui.available_width();
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(w, ROW_HEIGHT), Sense::click());
                    let is_selected = selected == Some(row.item);
                    if is_selected {
                        ui.painter()
                            .rect_filled(rect, 0.0, ui.visuals().selection.bg_fill);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(
                            rect,
                            0.0,
                            ui.visuals().widgets.hovered.weak_bg_fill,
                        );
                    }
                    let item = row.item;
                    match &row.kind {
                        RowKind::Section(name) => {
                            ui.painter().rect_filled(
                                rect,
                                0.0,
                                ui.visuals().faint_bg_color.gamma_multiply(1.5),
                            );
                            ui.painter().text(
                                rect.left_center() + egui::vec2(4.0, 0.0),
                                Align2::LEFT_CENTER,
                                name.to_uppercase(),
                                FontId::proportional(11.0),
                                ui.visuals().weak_text_color(),
                            );
                            if resp.clicked() {
                                clicked = Some(i);
                            }
                            let name = name.clone();
                            resp.context_menu(|ui| {
                                if ui.button("Rename section...").clicked() {
                                    rename = Some(EditPrompt::RenameSection(item, name.clone()));
                                    ui.close();
                                }
                                move_buttons(ui, manual, item, k, &mut menu_action);
                                if ui.button("Remove section").clicked() {
                                    menu_action = Some(WatchlistAction::RemoveItem(item));
                                    ui.close();
                                }
                            });
                        }
                        RowKind::Symbol(s) => {
                            paint_symbol_row(ui, rect, s, &mut buf);
                            let resp = match &s.error {
                                Some(e) => resp.on_hover_text(e.as_str()),
                                None => resp,
                            };
                            if resp.clicked() {
                                clicked = Some(i);
                            }
                            let contract = s.contract.clone();
                            resp.context_menu(|ui| {
                                if ui.button("Open in chart").clicked() {
                                    menu_action = Some(WatchlistAction::Open(contract.clone()));
                                    ui.close();
                                }
                                move_buttons(ui, manual, item, k, &mut menu_action);
                                if ui.button("Remove").clicked() {
                                    menu_action = Some(WatchlistAction::RemoveItem(item));
                                    ui.close();
                                }
                            });
                        }
                    }
                }
            });
        if let Some(i) = clicked {
            if let Some(row) = self.rows().get(i).cloned() {
                self.select(Some(row.item));
                if let RowKind::Symbol(s) = row.kind {
                    self.push_action(WatchlistAction::Open(s.contract));
                }
            }
        }
        if let Some(a) = menu_action {
            self.push_action(a);
        }
        if rename.is_some() {
            self.prompt = rename;
        }
        let delete = focused
            && !ui.ctx().egui_wants_keyboard_input()
            && ui.input(|i| i.key_pressed(Key::Delete));
        if delete {
            if let Some(sel) = self.selected() {
                self.push_action(WatchlistAction::RemoveItem(sel));
                self.select(None);
            }
        }
    }
}

/// "Move up" / "Move down" (only in the manual order, where positions are meaningful).
fn move_buttons(
    ui: &mut Ui,
    manual: bool,
    item: tenv_store::ItemId,
    position: usize,
    out: &mut Option<WatchlistAction>,
) {
    if !manual {
        return;
    }
    if ui
        .add_enabled(position > 0, egui::Button::new("Move up"))
        .clicked()
    {
        *out = Some(WatchlistAction::MoveItem(item, position.saturating_sub(1)));
        ui.close();
    }
    if ui.button("Move down").clicked() {
        *out = Some(WatchlistAction::MoveItem(item, position + 1));
        ui.close();
    }
}

/// The action an accepted prompt queues (`None` for an empty name).
pub fn prompt_action(prompt: &EditPrompt) -> Option<WatchlistAction> {
    let named = |t: &String| {
        let t = t.trim();
        (!t.is_empty()).then(|| t.to_owned())
    };
    match prompt {
        EditPrompt::NewList(t) => named(t).map(WatchlistAction::CreateList),
        EditPrompt::RenameList(t) => named(t).map(WatchlistAction::RenameList),
        EditPrompt::AddSection(t) => named(t).map(WatchlistAction::AddSection),
        EditPrompt::RenameSection(id, t) => {
            named(t).map(|n| WatchlistAction::RenameSection(*id, n))
        }
        EditPrompt::ConfirmDeleteList => Some(WatchlistAction::DeleteList),
    }
}

fn paint_cell(ui: &Ui, cell: Rect, text: &str, right: bool, color: Color32) {
    let font = FontId::proportional(12.0);
    let (pos, align) = if right {
        (
            cell.right_center() - egui::vec2(4.0, 0.0),
            Align2::RIGHT_CENTER,
        )
    } else {
        (
            cell.left_center() + egui::vec2(4.0, 0.0),
            Align2::LEFT_CENTER,
        )
    };
    ui.painter()
        .with_clip_rect(cell)
        .text(pos, align, text, font, color);
}

fn paint_symbol_row(ui: &Ui, rect: Rect, s: &SymbolRow, buf: &mut String) {
    let text = ui.visuals().text_color();
    let weak = ui.visuals().weak_text_color();
    let q = &s.quote;
    let change = q.change();
    let dir_color = match change {
        Some(c) if c > 0.0 => UP,
        Some(c) if c < 0.0 => DOWN,
        _ => text,
    };
    // Symbol (with a "D" marker for delayed data, red when the subscription failed).
    let (x0, x1) = column_span(rect, 0);
    let cell = Rect::from_x_y_ranges(x0..=x1, rect.y_range());
    let name_color = if s.error.is_some() { ERROR } else { text };
    paint_cell(ui, cell, &s.contract.display_name(), false, name_color);
    if s.market_data_type.is_some_and(|m| m.is_delayed()) {
        ui.painter().text(
            cell.right_center() - egui::vec2(4.0, 0.0),
            Align2::RIGHT_CENTER,
            "D",
            FontId::proportional(10.0),
            DELAYED,
        );
    }
    let decimals = q.last.or(q.prev_close).map_or(2, default_price_decimals);
    let mut cell_at = |i: usize, value: Option<f64>, fmt: &dyn Fn(&mut String, f64), color| {
        let (x0, x1) = column_span(rect, i);
        let cell = Rect::from_x_y_ranges(x0..=x1, rect.y_range());
        match value {
            Some(v) if v.is_finite() => {
                fmt(buf, v);
                paint_cell(ui, cell, buf, true, color);
            }
            _ => paint_cell(ui, cell, "-", true, weak),
        }
    };
    cell_at(1, q.last, &|b, v| format_price(b, v, decimals), text);
    cell_at(
        2,
        change,
        &|b, v| {
            format_price(b, v, decimals);
            if v > 0.0 {
                b.insert(0, '+');
            }
        },
        dir_color,
    );
    cell_at(
        3,
        q.change_pct(),
        &|b, v| {
            b.clear();
            use std::fmt::Write as _;
            let _ = write!(b, "{v:+.2}%");
        },
        dir_color,
    );
    cell_at(4, q.volume, &|b, v| format_volume(b, v), text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Recorder;
    use egui::{pos2, Event, PointerButton, RawInput};
    use tenv_core::{Command, ContractRef, Quote};
    use tenv_store::{Watchlist, WatchlistEntry, WatchlistItem};

    fn frame(ctx: &egui::Context, p: &mut WatchlistPanel, rec: &Recorder, events: Vec<Event>) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(400.0, 600.0))),
            events,
            ..Default::default()
        };
        let lists = [WatchlistSummary {
            id: 1,
            name: "L".into(),
        }];
        ctx.run_ui(input, |ui| p.ui(ui, rec, &lists, true))
            .drop_without_applying_deltas();
    }

    fn panel(rec: &Recorder) -> WatchlistPanel {
        let mut p = WatchlistPanel::new(1);
        p.on_connected(rec);
        let entries = [
            WatchlistItem::Section("Tech".into()),
            WatchlistItem::Symbol(ContractRef::stock("AAPL", "NASDAQ")),
            WatchlistItem::Symbol(ContractRef::stock("MSFT", "NASDAQ")),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, item)| WatchlistEntry {
            id: i as i64 + 10,
            item,
        })
        .collect();
        p.set_list(
            Some(&Watchlist {
                id: 1,
                name: "L".into(),
                entries,
            }),
            rec,
        );
        p
    }

    fn click(at: egui::Pos2) -> Vec<Event> {
        vec![
            Event::PointerMoved(at),
            Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ]
    }

    #[test]
    fn renders_and_row_click_opens_the_symbol() {
        let ctx = egui::Context::default();
        let rec = Recorder::default();
        let mut p = panel(&rec);
        let reqs: Vec<_> = rec
            .take()
            .into_iter()
            .filter_map(|c| match c {
                Command::SubscribeQuotes { req_id, .. } => Some(req_id),
                _ => None,
            })
            .collect();
        p.handle_event(tenv_core::Event::Quote {
            req_id: reqs[0],
            quote: Quote {
                last: Some(101.0),
                prev_close: Some(100.0),
                volume: Some(1e6),
                ..Quote::default()
            },
        });
        frame(&ctx, &mut p, &rec, vec![]);
        // Find the AAPL row: rows start below the toolbar and header; scan downwards.
        let mut opened = None;
        for y in (30..200).step_by(4) {
            frame(&ctx, &mut p, &rec, click(pos2(60.0, y as f32)));
            frame(&ctx, &mut p, &rec, vec![]);
            let actions = p.take_actions();
            if let Some(WatchlistAction::Open(c)) = actions.first() {
                opened = Some(c.symbol.clone());
                break;
            }
        }
        assert_eq!(opened.as_deref(), Some("AAPL"));
        assert_eq!(p.selected(), Some(11));
        // Delete removes the selected row (keyboard focus on the panel).
        frame(
            &ctx,
            &mut p,
            &rec,
            vec![Event::Key {
                key: Key::Delete,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert_eq!(p.take_actions(), [WatchlistAction::RemoveItem(11)]);
        assert!(
            rec.take().is_empty(),
            "the view sends no commands by itself"
        );
    }

    #[test]
    fn prompts_produce_actions() {
        assert_eq!(
            prompt_action(&EditPrompt::NewList("  Swing ".into())),
            Some(WatchlistAction::CreateList("Swing".into()))
        );
        assert_eq!(prompt_action(&EditPrompt::RenameList("  ".into())), None);
        assert_eq!(
            prompt_action(&EditPrompt::RenameSection(3, "Semis".into())),
            Some(WatchlistAction::RenameSection(3, "Semis".into()))
        );
        assert_eq!(
            prompt_action(&EditPrompt::ConfirmDeleteList),
            Some(WatchlistAction::DeleteList)
        );
    }
}
