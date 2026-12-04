//! The eframe application: dock layout of chart and watchlist panels, menu bar (new panels,
//! layouts) and status bar.

use egui::{Color32, RichText, Ui, WidgetText};
use egui_dock::tab_viewer::OnCloseResponse;
use egui_dock::{DockArea, DockState, NodePath, Style, TabViewer};
use tenv_core::{
    BackendHandle, BackendKind, Command, ConnectionConfig, ConnectionState, Event, LineUsage,
    Timeframe,
};
use tenv_store::{Store, WatchlistSummary};

use crate::args::ChartSpec;
use crate::layout;
use crate::linking::LinkGroup;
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
    store: Store,
    /// Why the database file is not used (the app runs on an in-memory store then).
    store_error: Option<String>,
    /// Name the layout is saved under (on exit and by "Save layout"); `None` until the user
    /// names one (e.g. a `--chart` session).
    layout_name: Option<String>,
    /// Last layout operation's message (error or confirmation).
    layout_message: Option<(String, bool)>,
    /// Stored watchlists, for the watchlist panels' selectors.
    lists: Vec<WatchlistSummary>,
    /// Text of the "Save layout as" field.
    save_as: String,
}

impl TradingApp {
    /// Builds the app: seeds the default watchlist on first start, opens the start-up layout
    /// (`--chart` arguments, else the last used layout, else the default) and connects the
    /// backend. `store_error` is shown in the status bar when `store` is an in-memory fallback.
    pub fn new(
        backend: BackendHandle,
        mut store: Store,
        store_error: Option<String>,
        charts: &[ChartSpec],
        always_open: bool,
    ) -> Self {
        if let Err(e) = store.seed_default_watchlist() {
            tracing::warn!("cannot create the default watchlist: {e}");
        }
        let mut state = AppState::new(always_open);
        let start = layout::startup(&mut state, &store, charts, &backend);
        CommandSink::send(&backend, Command::Connect(ConnectionConfig::default()));
        let mut app = Self {
            backend,
            state,
            dock: start.dock,
            events: Vec::new(),
            store,
            store_error,
            layout_name: start.name,
            layout_message: start.error.map(|e| (e, true)),
            lists: Vec::new(),
            save_as: String::new(),
        };
        app.refresh_lists();
        app
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    pub fn dock(&self) -> &DockState<PanelId> {
        &self.dock
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Name the layout is saved under on exit, if any.
    pub fn layout_name(&self) -> Option<&str> {
        self.layout_name.as_deref()
    }

    fn refresh_lists(&mut self) {
        match self.store.watchlists() {
            Ok(l) => self.lists = l,
            Err(e) => tracing::warn!("cannot list watchlists: {e}"),
        }
    }

    /// Applies pending backend events (bounded per frame) and passes chart symbol changes on to
    /// linked charts. Returns `true` if more events are waiting.
    pub fn drain_events(&mut self) -> bool {
        self.events.extend(self.backend.drain(MAX_EVENTS_PER_FRAME));
        let more = self.events.len() == MAX_EVENTS_PER_FRAME;
        for ev in self.events.drain(..) {
            self.state.apply(ev, &self.backend);
        }
        self.after_changes();
        more
    }

    /// Linking and watchlist changes queued by events or the UI.
    fn after_changes(&mut self) {
        self.state.propagate_links(&self.backend);
        let had_actions = self.state.watchlists().any(|w| w.has_actions());
        if had_actions {
            for id in self
                .state
                .process_watchlist_actions(&mut self.store, &self.backend)
            {
                self.dock.push_to_focused_leaf(id);
            }
            self.refresh_lists();
        }
    }

    /// Saves the current layout as `name` (and makes it the layout saved on exit).
    pub fn save_layout_as(&mut self, name: &str) -> Result<(), String> {
        let name = tenv_store::validate_name(name).map_err(|e| e.to_string())?;
        layout::save_named(&self.state, &self.dock, &self.store, &name)?;
        self.layout_name = Some(name);
        Ok(())
    }

    /// Saves the current layout under its name; `Err` if it has none yet.
    pub fn save_layout(&mut self) -> Result<String, String> {
        let name = self
            .layout_name
            .clone()
            .ok_or_else(|| "this layout has no name yet: use Save layout as".to_owned())?;
        self.save_layout_as(&name)?;
        Ok(name)
    }

    /// Replaces the panels with stored layout `name`.
    pub fn load_layout(&mut self, name: &str) -> Result<(), String> {
        let dock = layout::load_named(&mut self.state, &self.store, name, &self.backend)?;
        self.dock = dock;
        self.layout_name = Some(name.to_owned());
        Ok(())
    }

    /// Saves the layout under its name, if it has one (app exit).
    pub fn save_on_exit(&mut self) {
        if let Some(name) = self.layout_name.clone() {
            if let Err(e) = self.save_layout_as(&name) {
                tracing::warn!("layout not saved on exit: {e}");
            }
        }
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

    fn new_watchlist(&mut self) {
        let id = self
            .state
            .add_watchlist_panel(None, LinkGroup::None, &self.store, &self.backend);
        self.dock.push_to_focused_leaf(id);
    }

    fn report(&mut self, r: Result<String, String>) {
        self.layout_message = Some(match r {
            Ok(msg) => (msg, false),
            Err(e) => {
                tracing::warn!("{e}");
                (e, true)
            }
        });
    }

    fn menu_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Trading Environment").strong());
            ui.separator();
            if ui.button("+ New chart").clicked() {
                self.new_chart();
            }
            if ui.button("+ Watchlist").clicked() {
                self.new_watchlist();
            }
            ui.separator();
            self.layout_menu(ui);
        });
    }

    fn layout_menu(&mut self, ui: &mut Ui) {
        let title = match &self.layout_name {
            Some(n) => format!("Layout: {n}"),
            None => "Layout: (unsaved)".to_owned(),
        };
        ui.menu_button(title, |ui| {
            if ui
                .add_enabled(self.layout_name.is_some(), egui::Button::new("Save layout"))
                .clicked()
            {
                let r = self.save_layout().map(|n| format!("Layout `{n}` saved"));
                self.report(r);
                ui.close();
            }
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.save_as)
                        .hint_text("Name")
                        .desired_width(120.0)
                        .char_limit(tenv_store::MAX_NAME_LEN),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.button("Save as").clicked() || enter) && !self.save_as.trim().is_empty() {
                    let name = self.save_as.trim().to_owned();
                    let r = self
                        .save_layout_as(&name)
                        .map(|()| format!("Layout `{name}` saved"));
                    if r.is_ok() {
                        self.save_as.clear();
                    }
                    self.report(r);
                    ui.close();
                }
            });
            ui.separator();
            let layouts = match self.store.layouts() {
                Ok(l) => l,
                Err(e) => {
                    ui.label(RichText::new(e.to_string()).color(Color32::from_rgb(239, 83, 80)));
                    Vec::new()
                }
            };
            if layouts.is_empty() {
                ui.label(RichText::new("No saved layouts").weak());
            }
            let mut load = None;
            let mut delete = None;
            for l in &layouts {
                let current = self.layout_name.as_deref() == Some(l.name.as_str());
                ui.horizontal(|ui| {
                    if ui.selectable_label(current, l.name.as_str()).clicked() {
                        load = Some(l.name.clone());
                    }
                    if ui
                        .add_enabled(!current, egui::Button::new("x").small())
                        .on_hover_text("Delete this layout")
                        .on_disabled_hover_text("The open layout cannot be deleted")
                        .clicked()
                    {
                        delete = Some(l.name.clone());
                    }
                });
            }
            if let Some(name) = load {
                let r = self
                    .load_layout(&name)
                    .map(|()| format!("Layout `{name}` loaded"));
                self.report(r);
                ui.close();
            }
            if let Some(name) = delete {
                let r = self
                    .store
                    .delete_layout(&name)
                    .map(|_| format!("Layout `{name}` deleted"))
                    .map_err(|e| e.to_string());
                self.report(r);
            }
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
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
                        .on_hover_text(
                            "Market-data lines in use / limit (chart bars and watchlist quotes)",
                        );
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
            if let Some(e) = &self.store_error {
                ui.separator();
                ui.label(
                    RichText::new("Storage: in memory only").color(Color32::from_rgb(239, 83, 80)),
                )
                .on_hover_text(format!(
                    "{e}\nWatchlists and layouts will not be kept after exit."
                ));
            }
            if let Some((msg, is_error)) = &self.layout_message {
                ui.separator();
                let color = if *is_error {
                    Color32::from_rgb(239, 83, 80)
                } else {
                    ui.visuals().weak_text_color()
                };
                let resp = ui.label(RichText::new(msg).color(color));
                if resp.on_hover_text("Click to dismiss").clicked() {
                    self.layout_message = None;
                }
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

struct Viewer<'a> {
    state: &'a mut AppState,
    sink: &'a dyn CommandSink,
    lists: &'a [WatchlistSummary],
    /// The tab with keyboard focus in the dock.
    focused: Option<PanelId>,
    add_requested: bool,
}

impl TabViewer for Viewer<'_> {
    type Tab = PanelId;

    fn id(&mut self, tab: &mut PanelId) -> egui::Id {
        egui::Id::unique(("dock-panel", *tab))
    }

    fn title(&mut self, tab: &mut PanelId) -> WidgetText {
        if let Some(p) = self.state.panel(*tab) {
            return p.title().into();
        }
        self.state
            .watchlist(*tab)
            .map_or_else(|| "Panel".to_owned(), |w| w.title())
            .into()
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut PanelId) {
        let focused = self.focused == Some(*tab);
        if let Some(p) = self.state.panel_mut(*tab) {
            p.ui(ui, self.sink);
        } else if let Some(w) = self.state.watchlist_mut(*tab) {
            w.ui(ui, self.sink, self.lists, focused);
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
        let focused = self.dock.find_active_focused().map(|(_, id)| *id);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let mut viewer = Viewer {
                    state: &mut self.state,
                    sink: &self.backend,
                    lists: &self.lists,
                    focused,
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
        if let Some((_, id)) = self.dock.find_active_focused() {
            let id = *id;
            self.state.set_last_chart(id);
        }
        // Symbol changes and watchlist actions made in this frame's UI.
        self.after_changes();
        ui.ctx().output_mut(drop_unsafe_open_urls);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_on_exit();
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
