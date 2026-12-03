//! egui rendering of a chart panel: toolbar (symbol search, timeframe, chart type, RTH toggle,
//! badges) above the chart.

use egui::{Color32, Key, Popup, PopupCloseBehavior, RichText, Ui};
use tenv_charts::ChartType;
use tenv_core::{MarketDataType, Timeframe};

use crate::panel::{ChartPanel, PanelStatus};
use crate::sink::CommandSink;

/// Timeframes offered in the selector (1 minute to 1 month).
pub const TIMEFRAMES: [Timeframe; 13] = [
    Timeframe::Min1,
    Timeframe::Min2,
    Timeframe::Min3,
    Timeframe::Min5,
    Timeframe::Min10,
    Timeframe::Min15,
    Timeframe::Min30,
    Timeframe::Hour1,
    Timeframe::Hour2,
    Timeframe::Hour4,
    Timeframe::Day1,
    Timeframe::Week1,
    Timeframe::Month1,
];

const DELAYED: Color32 = Color32::from_rgb(255, 152, 0);
const FROZEN: Color32 = Color32::from_rgb(120, 144, 156);
const ERROR: Color32 = Color32::from_rgb(239, 83, 80);

impl ChartPanel {
    /// Toolbar plus chart, filling `ui`.
    pub fn ui(&mut self, ui: &mut Ui, sink: &dyn CommandSink) {
        ui.horizontal(|ui| {
            self.symbol_field(ui, sink);
            if !self.description().is_empty() {
                ui.label(RichText::new(self.description()).weak().small());
            }
            ui.separator();
            self.timeframe_selector(ui, sink);
            self.chart_type_selector(ui);
            let mut rth = self.rth_only();
            if ui
                .toggle_value(&mut rth, "RTH")
                .on_hover_text("Regular trading hours only (off: include extended hours)")
                .changed()
            {
                self.set_rth_only(rth, sink);
            }
            self.badges(ui);
        });
        let out = self.chart.ui(ui);
        if let Some(before) = out.need_older {
            self.request_older(before, sink);
        }
    }

    fn symbol_field(&mut self, ui: &mut Ui, sink: &dyn CommandSink) {
        let edit = egui::TextEdit::singleline(&mut self.search.text)
            .hint_text("Symbol")
            .desired_width(110.0)
            .char_limit(crate::panel::MAX_SYMBOL_INPUT);
        let resp = ui.add(edit);
        if resp.changed() {
            self.search_changed(sink);
        }
        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if enter {
            let text = self.search.text.clone();
            self.request_symbol(&text, sink);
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
            .width(360.0)
            .show(|ui| {
                for (i, r) in self.search.results.iter().enumerate().take(12) {
                    let description: String = r.description.chars().take(28).collect();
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
        if let Some(i) = chosen {
            if let Some(r) = self.search.results.get(i).cloned() {
                self.load(r.contract, &r.description, sink);
            }
            return;
        }
        // Close on a click outside the field and the list.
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

    fn timeframe_selector(&mut self, ui: &mut Ui, sink: &dyn CommandSink) {
        let mut tf = self.timeframe();
        egui::ComboBox::from_id_salt(("tf", self.id()))
            .selected_text(tf.label())
            .width(56.0)
            .show_ui(ui, |ui| {
                for t in TIMEFRAMES {
                    ui.selectable_value(&mut tf, t, t.label());
                }
            });
        if tf != self.timeframe() {
            self.set_timeframe(tf, sink);
        }
    }

    fn chart_type_selector(&mut self, ui: &mut Ui) {
        let mut ct = self.chart_type();
        egui::ComboBox::from_id_salt(("ct", self.id()))
            .selected_text(ct.label())
            .width(72.0)
            .show_ui(ui, |ui| {
                for t in ChartType::ALL {
                    ui.selectable_value(&mut ct, t, t.label());
                }
            });
        if ct != self.chart_type() {
            self.set_chart_type(ct);
        }
    }

    fn badges(&self, ui: &mut Ui) {
        match self.market_data_type() {
            Some(m @ (MarketDataType::Delayed | MarketDataType::DelayedFrozen)) => {
                badge(
                    ui,
                    if m.is_frozen() {
                        "Delayed frozen"
                    } else {
                        "Delayed"
                    },
                    DELAYED,
                )
                .on_hover_text("No real-time entitlement: data is delayed");
            }
            Some(MarketDataType::Frozen) => {
                badge(ui, "Frozen", FROZEN).on_hover_text("Market closed: last available data");
            }
            Some(MarketDataType::RealTime) | None => {}
        }
        match self.status() {
            PanelStatus::Idle => {}
            PanelStatus::Loading => {
                ui.add(egui::Spinner::new().size(12.0));
            }
            PanelStatus::Error(msg) => {
                ui.label(RichText::new(msg).color(ERROR).small());
            }
        }
    }
}

fn badge(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.25))
        .stroke(egui::Stroke::new(1.0, color))
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).small().strong())
        })
        .response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Recorder;
    use egui::{pos2, Event, RawInput, Rect};
    use tenv_core::{Bar, Command, ContractRef, HistoryRange};

    fn frame(ctx: &egui::Context, panel: &mut ChartPanel, rec: &Recorder, events: Vec<Event>) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(900.0, 600.0))),
            events,
            ..Default::default()
        };
        // No renderer: discard texture uploads.
        ctx.run_ui(input, |ui| panel.ui(ui, rec))
            .drop_without_applying_deltas();
    }

    #[test]
    fn panel_renders_and_zoom_out_requests_older_bars() {
        let ctx = egui::Context::default();
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Min5, false);
        p.load(ContractRef::stock("AAPL", "NASDAQ"), "APPLE INC", &rec);
        let (history, live) = match &rec.take()[..] {
            [Command::RequestHistory { req_id: h, .. }, Command::SubscribeBars { req_id: l, .. }] => {
                (*h, *l)
            }
            c => panic!("{c:?}"),
        };
        let t0 = jiff::Timestamp::from_second(1_767_000_000).unwrap();
        let bars = (0..200)
            .map(|k| {
                Bar::new(
                    t0 + jiff::SignedDuration::from_mins(5 * k),
                    10.0,
                    11.0,
                    9.0,
                    10.5,
                    100.0,
                )
            })
            .collect();
        p.handle_event(
            tenv_core::Event::HistoricalBars {
                req_id: history,
                timeframe: Timeframe::Min5,
                bars,
                start: t0,
                end: t0,
            },
            &rec,
        );
        p.handle_event(
            tenv_core::Event::MarketDataType {
                req_id: live,
                market_data_type: MarketDataType::Delayed,
            },
            &rec,
        );
        frame(&ctx, &mut p, &rec, vec![]);
        assert!(rec.take().is_empty());
        frame(
            &ctx,
            &mut p,
            &rec,
            vec![Event::PointerMoved(pos2(400.0, 300.0)), Event::Zoom(0.2)],
        );
        let cmds = rec.take();
        match &cmds[..] {
            [Command::RequestHistory { req_id, request }] => {
                assert!(matches!(
                    request.range,
                    HistoryRange::Before { before, .. } if before == t0
                ));
                assert!(p.owns(*req_id));
            }
            c => panic!("{c:?}"),
        }
    }
}
