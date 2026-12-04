//! The eframe application: dock layout of chart panels, menu bar and status bar.

use egui::{Color32, RichText, Ui, WidgetText};
use egui_dock::tab_viewer::OnCloseResponse;
use egui_dock::{DockArea, DockState, NodeIndex, NodePath, Style, TabViewer};
use tenv_core::{
    BackendHandle, BackendKind, Command, ConnectionConfig, ConnectionState, Event, LineUsage,
    Timeframe,
};

use crate::args::ChartSpec;
use crate::panel::PanelId;
use crate::sink::CommandSink;
use crate::state::{AppState, MAX_EVENTS_PER_FRAME};

/// The application.
pub struct TradingApp {
    backend: BackendHandle,
    state: AppState,
    dock: DockState<PanelId>,
    /// Reused buffer for draining events.
    events: Vec<Event>,
}

impl TradingApp {
    /// Builds the app, connects the backend and opens the start-up charts.
    pub fn new(backend: BackendHandle, charts: &[ChartSpec], always_open: bool) -> Self {
        let mut state = AppState::new(always_open);
        let specs = if charts.is_empty() {
            ChartSpec::defaults()
        } else {
            charts.to_vec()
        };
        let ids: Vec<PanelId> = specs
            .iter()
            .map(|s| {
                let id = state.add_panel_with_symbol(&s.symbol, s.timeframe, &backend);
                if let Some(p) = state.panel_mut(id) {
                    p.set_chart_type(s.chart_type);
                }
                id
            })
            .collect();
        CommandSink::send(&backend, Command::Connect(ConnectionConfig::default()));
        Self {
            dock: initial_layout(&ids),
            backend,
            state,
            events: Vec::new(),
        }
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Applies pending backend events (bounded per frame). Returns `true` if more are waiting.
    pub fn drain_events(&mut self) -> bool {
        self.events.extend(self.backend.drain(MAX_EVENTS_PER_FRAME));
        let more = self.events.len() == MAX_EVENTS_PER_FRAME;
        for ev in self.events.drain(..) {
            self.state.apply(ev, &self.backend);
        }
        more
    }

    /// Opens a new chart: a copy of the focused chart's symbol and timeframe, or SPY daily.
    fn new_chart(&mut self) {
        let focused = self
            .dock
            .find_active_focused()
            .map(|(_, id)| *id)
            .and_then(|id| self.state.panel(id))
            .and_then(|p| {
                p.contract()
                    .map(|c| (c.clone(), p.description().to_owned(), p.timeframe()))
            });
        let id = match focused {
            Some((contract, description, tf)) => {
                let id = self.state.add_panel(tf);
                if let Some(p) = self.state.panel_mut(id) {
                    p.load(contract, &description, &self.backend);
                }
                id
            }
            None => self
                .state
                .add_panel_with_symbol("SPY", Timeframe::Day1, &self.backend),
        };
        self.dock.push_to_focused_leaf(id);
    }

    fn menu_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Trading Environment").strong());
            ui.separator();
            if ui.button("+ New chart").clicked() {
                self.new_chart();
            }
        });
    }

    fn status_bar(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let (text, color) = connection_label(self.state.connection());
            status_dot(ui, color);
            ui.label(text);
            ui.separator();
            match self.state.lines() {
                Some(l) => {
                    let color = if near_line_limit(l) {
                        Color32::from_rgb(255, 152, 0)
                    } else {
                        ui.visuals().text_color()
                    };
                    ui.label(RichText::new(format!("Lines {}/{}", l.used, l.limit)).color(color))
                        .on_hover_text("Market-data lines in use / limit");
                }
                None => {
                    ui.label("Lines -");
                }
            }
            let dropped = self.backend.dropped_events();
            if dropped > 0 {
                ui.separator();
                ui.label(RichText::new(format!("{dropped} updates coalesced")).weak())
                    .on_hover_text("Quote/forming-bar updates skipped because newer ones followed");
            }
            if let Some(e) = self.state.last_error() {
                ui.separator();
                ui.label(RichText::new(e).color(Color32::from_rgb(239, 83, 80)));
            }
        });
    }
}

/// At least 90 % of the market-data lines are in use. Widened to `u128` so counts reported by
/// the backend cannot overflow (a panic in debug builds).
fn near_line_limit(l: LineUsage) -> bool {
    (l.used as u128) * 10 >= (l.limit as u128) * 9
}

/// A small filled circle (the default fonts have no bullet glyph).
fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn connection_label(state: &ConnectionState) -> (String, Color32) {
    const GREEN: Color32 = Color32::from_rgb(38, 166, 154);
    const AMBER: Color32 = Color32::from_rgb(255, 152, 0);
    const RED: Color32 = Color32::from_rgb(239, 83, 80);
    match state {
        ConnectionState::Disconnected => ("Disconnected".into(), RED),
        ConnectionState::Connecting => ("Connecting…".into(), AMBER),
        ConnectionState::Connected {
            backend: BackendKind::Mock,
            ..
        } => ("Connected (mock data)".into(), GREEN),
        ConnectionState::Connected {
            backend: BackendKind::Tws,
            server_version,
        } => (format!("Connected to TWS (server {server_version})"), GREEN),
        ConnectionState::Reconnecting { attempt } => {
            (format!("Reconnecting (attempt {attempt})…"), AMBER)
        }
    }
}

/// First chart on the left, the others stacked on the right.
fn initial_layout(ids: &[PanelId]) -> DockState<PanelId> {
    let Some((first, rest)) = ids.split_first() else {
        return DockState::new(Vec::new());
    };
    let mut dock = DockState::new(vec![*first]);
    let surface = dock.main_surface_mut();
    let mut parent = NodeIndex::root();
    for (k, id) in rest.iter().enumerate() {
        let [_, new] = if k == 0 {
            surface.split_right(parent, 0.55, vec![*id])
        } else {
            // Equal heights: the k-th split leaves 1/(n-k) of the column to the new node.
            let remaining = (rest.len() - k + 1) as f32;
            surface.split_below(parent, 1.0 / remaining, vec![*id])
        };
        parent = new;
    }
    dock
}

struct Viewer<'a> {
    state: &'a mut AppState,
    sink: &'a dyn CommandSink,
    add_requested: bool,
}

impl TabViewer for Viewer<'_> {
    type Tab = PanelId;

    fn id(&mut self, tab: &mut PanelId) -> egui::Id {
        egui::Id::unique(("chart-panel", *tab))
    }

    fn title(&mut self, tab: &mut PanelId) -> WidgetText {
        self.state
            .panel(*tab)
            .map_or_else(|| "Chart".to_owned(), |p| p.title())
            .into()
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut PanelId) {
        if let Some(p) = self.state.panel_mut(*tab) {
            p.ui(ui, self.sink);
        }
    }

    fn on_close(&mut self, tab: &mut PanelId) -> OnCloseResponse {
        self.state.remove_panel(*tab, self.sink);
        OnCloseResponse::Close
    }

    fn on_add(&mut self, _path: NodePath) {
        self.add_requested = true;
    }

    fn scroll_bars(&self, _tab: &PanelId) -> [bool; 2] {
        [false, false]
    }
}

impl eframe::App for TradingApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if self.drain_events() {
            ui.ctx().request_repaint();
        }
        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        let mut add = false;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let mut viewer = Viewer {
                    state: &mut self.state,
                    sink: &self.backend,
                    add_requested: false,
                };
                DockArea::new(&mut self.dock)
                    .style(Style::from_egui(ui.style().as_ref()))
                    .show_add_buttons(true)
                    .show_leaf_collapse_buttons(false)
                    .show_inside(ui, &mut viewer);
                add = viewer.add_requested;
            });
        if add {
            self.new_chart();
        }
        ui.ctx().output_mut(drop_unsafe_open_urls);
    }
}

/// Whether `url` may be handed to the system browser: only absolute `http`/`https` URLs without
/// whitespace or control characters. Anything else (`file:`, `javascript:`, custom URL handlers,
/// bare paths) could open local files or launch other programs through `xdg-open`.
pub fn is_openable_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    let scheme_ok = lower.starts_with("http://") || lower.starts_with("https://");
    let rest_ok = !url.chars().any(|c| c.is_control() || c.is_whitespace());
    scheme_ok && rest_ok && url.len() > "https://".len()
}

/// Removes `OpenUrl` commands for URLs that are not [openable](is_openable_url), whatever
/// widget (a hyperlink in news text, a markdown link, ...) emitted them. Runs at the end of each
/// frame, before eframe acts on the output.
pub fn drop_unsafe_open_urls(output: &mut egui::PlatformOutput) {
    output.commands.retain(|c| match c {
        egui::OutputCommand::OpenUrl(o) => {
            let ok = is_openable_url(&o.url);
            if !ok {
                tracing::warn!("refused to open a non-http(s) link");
            }
            ok
        }
        _ => true,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_has_one_leaf_per_chart() {
        for n in 0..5u64 {
            let ids: Vec<PanelId> = (1..=n).collect();
            let dock = initial_layout(&ids);
            let mut tabs: Vec<PanelId> = dock.iter_all_tabs().map(|(_, t)| *t).collect();
            tabs.sort_unstable();
            assert_eq!(tabs, ids);
        }
    }

    #[test]
    fn only_http_links_are_opened() {
        for ok in [
            "https://www.interactivebrokers.com/",
            "http://example.com/a?b=c",
            "HTTPS://EXAMPLE.COM",
        ] {
            assert!(is_openable_url(ok), "{ok}");
        }
        for bad in [
            "file:///etc/passwd",
            "/home/user/.bashrc",
            "javascript:alert(1)",
            "smb://host/share",
            "ftp://example.com",
            "https://",
            "https://example.com/\nfile:///x",
            "https://exa mple.com",
            "",
            "httpsx://example.com",
        ] {
            assert!(!is_openable_url(bad), "{bad:?}");
        }
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            for url in ["file:///etc/passwd", "https://example.com", "x-scheme:run"] {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
            ui.ctx().copy_text("kept".into());
            ui.ctx().output_mut(drop_unsafe_open_urls);
        });
        let commands = std::mem::take(&mut out.platform_output.commands);
        // No renderer: discard texture uploads.
        out.drop_without_applying_deltas();
        let urls: Vec<&str> = commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::OpenUrl(o) => Some(o.url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, ["https://example.com"]);
        assert_eq!(commands.len(), 2, "other commands kept");
    }

    #[test]
    fn line_usage_warning_never_overflows() {
        let l = |used, limit| LineUsage { used, limit };
        assert!(!near_line_limit(l(89, 100)));
        assert!(near_line_limit(l(90, 100)));
        assert!(near_line_limit(l(usize::MAX, usize::MAX)));
        assert!(!near_line_limit(l(1, usize::MAX)));
        assert!(near_line_limit(l(usize::MAX, 0)));
    }

    #[test]
    fn connection_labels() {
        assert_eq!(
            connection_label(&ConnectionState::Reconnecting { attempt: 2 }).0,
            "Reconnecting (attempt 2)…"
        );
        assert!(connection_label(&ConnectionState::Connected {
            server_version: 187,
            backend: BackendKind::Tws
        })
        .0
        .contains("187"));
    }
}
