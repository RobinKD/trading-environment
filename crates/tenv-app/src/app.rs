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
use crate::confirm::{Answer, Choice, Confirm, Confirmation, PendingAction};
use crate::connection::{self, ConnectionForm, ConnectionSetup};
use crate::layout::{self, Layout};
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
    /// The destructive action waiting for the user's confirmation, if any.
    confirm: Confirm,
    /// The layout as last saved or loaded (with the current panel ids), to tell whether
    /// replacing it would discard changes. `None`: nothing could be captured.
    clean_layout: Option<Layout>,
    /// The backend behind the app (TWS or the mock).
    backend_kind: BackendKind,
    /// Settings of the current (or last requested) TWS connection.
    connection: ConnectionConfig,
    /// The connection menu's fields.
    connection_form: ConnectionForm,
    /// Last message of the connection menu (`true`: an error).
    connection_message: Option<(String, bool)>,
}

/// Result of a command that may need confirmation first: `None` while it waits for the user's
/// answer (or when there is nothing to report), else the message for the status bar (`Err` for
/// failures).
pub type Outcome = Option<Result<String, String>>;

impl TradingApp {
    /// Builds the app: seeds the default watchlist on first start, opens the start-up layout
    /// (`--chart` arguments, else the last used layout, else the default) and connects the
    /// backend. `store_error` is shown in the status bar when `store` is an in-memory fallback.
    ///
    /// For the mock backend; see [`with_connection`](Self::with_connection) for TWS.
    pub fn new(
        backend: BackendHandle,
        store: Store,
        store_error: Option<String>,
        charts: &[ChartSpec],
        always_open: bool,
    ) -> Self {
        Self::with_connection(
            backend,
            store,
            store_error,
            charts,
            always_open,
            ConnectionSetup::mock(),
        )
    }

    /// Like [`new`](Self::new), connecting the backend with `setup` (TWS host, port, client
    /// id). The connection is started right away; the TWS backend keeps retrying until TWS
    /// answers.
    pub fn with_connection(
        backend: BackendHandle,
        mut store: Store,
        store_error: Option<String>,
        charts: &[ChartSpec],
        always_open: bool,
        setup: ConnectionSetup,
    ) -> Self {
        if let Err(e) = store.seed_default_watchlist() {
            tracing::warn!("cannot create the default watchlist: {e}");
        }
        let mut state = AppState::new(always_open);
        let start = layout::startup(&mut state, &store, charts, &backend);
        CommandSink::send(&backend, Command::Connect(setup.config.clone()));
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
            confirm: Confirm::default(),
            clean_layout: None,
            backend_kind: setup.backend,
            connection_form: ConnectionForm::from_config(&setup.config),
            connection: setup.config,
            connection_message: None,
        };
        app.mark_layout_clean();
        app.refresh_lists();
        app
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// The app state, e.g. to queue panel actions (applied by [`after_changes`](Self::after_changes)).
    pub fn state_mut(&mut self) -> &mut AppState {
        &mut self.state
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

    /// The backend behind the app.
    pub fn backend_kind(&self) -> BackendKind {
        self.backend_kind
    }

    /// Settings of the current (or last requested) connection.
    pub fn connection_config(&self) -> &ConnectionConfig {
        &self.connection
    }

    /// The connection menu's fields.
    pub fn connection_form_mut(&mut self) -> &mut ConnectionForm {
        &mut self.connection_form
    }

    /// "Connect" in the connection menu: checks the typed settings, saves them and (re)connects
    /// with them. TWS only (the mock has nothing to configure).
    pub fn connect_from_form(&mut self) -> Result<String, String> {
        if self.backend_kind != BackendKind::Tws {
            return Err("the mock backend has no connection settings".to_owned());
        }
        let config = self.connection_form.parse()?;
        self.connection_form = ConnectionForm::from_config(&config);
        let saved = connection::save_config(&self.store, &config);
        self.connection = config.clone();
        CommandSink::send(&self.backend, Command::Connect(config.clone()));
        match saved {
            Ok(()) => Ok(format!("Connecting to {}", config.address())),
            Err(e) => {
                tracing::warn!("{e}");
                Ok(format!("Connecting to {} ({e})", config.address()))
            }
        }
    }

    /// "Disconnect": closes the TWS connection and stops retrying until Connect.
    pub fn disconnect(&mut self) {
        CommandSink::send(&self.backend, Command::Disconnect);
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

    /// Linking and watchlist changes queued by events or the UI. Destructive watchlist
    /// actions are held back for confirmation.
    pub fn after_changes(&mut self) {
        self.state.propagate_links(&self.backend);
        let had_actions = self.state.watchlists().any(|w| w.has_actions());
        if had_actions {
            for id in self
                .state
                .process_watchlist_actions(&mut self.store, &self.backend)
            {
                self.dock.push_to_focused_leaf(id);
            }
            for c in self.state.take_confirmation_requests() {
                self.confirm.request(c);
            }
            self.refresh_lists();
        }
    }

    /// The action waiting for the user's confirmation, with its question.
    pub fn pending_confirmation(&self) -> Option<&Confirmation> {
        self.confirm.pending()
    }

    /// The user confirmed the pending action: carries it out and returns its outcome.
    pub fn confirm_pending(&mut self) -> Outcome {
        let action = self.confirm.confirm()?;
        self.execute(action)
    }

    /// The user took the pending question's preferred choice (e.g. "Save, then load"): carries
    /// it out and returns its outcome. `None`, with the question still open, if no choice is
    /// offered or it is unavailable.
    pub fn choose_preferred_pending(&mut self) -> Outcome {
        let action = self.confirm.choose_preferred()?;
        self.execute(action)
    }

    /// The user cancelled the pending action: nothing changes.
    pub fn cancel_pending(&mut self) {
        self.confirm.cancel();
    }

    fn execute(&mut self, action: PendingAction) -> Outcome {
        match action {
            PendingAction::RemoveWatchlistItem { .. } | PendingAction::DeleteWatchlist { .. } => {
                self.state
                    .apply_confirmed(&action, &mut self.store, &self.backend);
                self.refresh_lists();
                None
            }
            PendingAction::DeleteLayout { name } => Some(self.delete_layout(&name)),
            PendingAction::LoadLayout { name } => Some(
                self.load_layout(&name)
                    .map(|()| format!("Layout `{name}` loaded")),
            ),
            PendingAction::SaveThenLoadLayout { save, load } => {
                Some(self.save_then_load(&save, &load))
            }
            PendingAction::SaveLayoutAs { name } => Some(
                self.save_layout_as(&name)
                    .map(|()| format!("Layout `{name}` saved")),
            ),
        }
    }

    /// Remembers the current layout as the saved state (no unsaved changes).
    fn mark_layout_clean(&mut self) {
        self.clean_layout = layout::capture(&self.state, &self.dock);
    }

    /// Whether the current layout differs from the one last saved or loaded (see
    /// [`layout::has_changes`]). Captures the layout, so it is meant for menu actions rather
    /// than every frame.
    pub fn layout_has_changes(&self) -> bool {
        match (&self.clean_layout, layout::capture(&self.state, &self.dock)) {
            (Some(clean), Some(current)) => layout::has_changes(clean, &current),
            (None, Some(_)) => true,
            (_, None) => false,
        }
    }

    /// Saves the current layout as `name` (and makes it the layout saved on exit), replacing a
    /// stored layout of that name without asking; the menu goes through
    /// [`request_save_layout_as`](Self::request_save_layout_as).
    pub fn save_layout_as(&mut self, name: &str) -> Result<(), String> {
        let name = tenv_store::validate_name(name).map_err(|e| e.to_string())?;
        layout::save_named(&self.state, &self.dock, &self.store, &name)?;
        self.layout_name = Some(name);
        self.mark_layout_clean();
        Ok(())
    }

    /// "Save layout as": saves right away unless another stored layout has that name, which is
    /// only replaced after confirmation. The open layout's own name is a plain save.
    pub fn request_save_layout_as(&mut self, name: &str) -> Outcome {
        let name = match tenv_store::validate_name(name) {
            Ok(n) => n,
            Err(e) => return Some(Err(e.to_string())),
        };
        let own = self.layout_name.as_deref() == Some(name.as_str());
        let exists = match self.layout_exists(&name) {
            Ok(e) => e,
            Err(e) => return Some(Err(e)),
        };
        if exists && !own {
            self.confirm.request(Confirmation::new(
                PendingAction::SaveLayoutAs { name: name.clone() },
                "Overwrite layout",
                format!(
                    "A layout named {name} already exists. Replace it with the current layout?"
                ),
                "Overwrite",
            ));
            return None;
        }
        Some(
            self.save_layout_as(&name)
                .map(|()| format!("Layout `{name}` saved")),
        )
    }

    fn layout_exists(&self, name: &str) -> Result<bool, String> {
        self.store
            .layouts()
            .map(|l| l.iter().any(|l| l.name == name))
            .map_err(|e| e.to_string())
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

    /// Replaces the panels with stored layout `name`, discarding unsaved changes without
    /// asking; the menu goes through [`request_load_layout`](Self::request_load_layout).
    pub fn load_layout(&mut self, name: &str) -> Result<(), String> {
        let dock = layout::load_named(&mut self.state, &self.store, name, &self.backend)?;
        self.dock = dock;
        self.layout_name = Some(name.to_owned());
        self.mark_layout_clean();
        Ok(())
    }

    /// Saves the current layout under `save` (its own name), then loads stored layout `load`.
    /// If the save fails nothing is loaded and the unsaved changes stay.
    fn save_then_load(&mut self, save: &str, load: &str) -> Result<String, String> {
        if self.layout_name.as_deref() != Some(save) {
            return Err(format!(
                "the open layout is no longer `{save}`: nothing saved, `{load}` not loaded"
            ));
        }
        self.save_layout_as(save)
            .map_err(|e| format!("layout `{save}` not saved, so `{load}` was not loaded: {e}"))?;
        self.load_layout(load)
            .map(|()| format!("Layout `{save}` saved, `{load}` loaded"))
            .map_err(|e| format!("layout `{save}` saved, but `{load}` could not be loaded: {e}"))
    }

    /// Loads stored layout `name` (the open one too, to revert to it): right away if the
    /// current layout has no unsaved changes, else after the user chose "Save, then load"
    /// (only offered when the layout has a name) or "Discard and load".
    pub fn request_load_layout(&mut self, name: &str) -> Outcome {
        if self.layout_has_changes() {
            // Re-loading the open layout is usually a revert: Enter then discards (owner
            // decision); loading another layout defaults to "Save, then load".
            let reload = self.layout_name.as_deref() == Some(name);
            let message = match self.layout_name.as_deref() {
                Some(current) if current == name => format!(
                    "The layout {name} has unsaved changes. Discard them and reload {name}?"
                ),
                Some(current) => format!(
                    "The layout {current} has unsaved changes. Discard them and load {name}?"
                ),
                None => format!("The current layout is not saved. Discard it and load {name}?"),
            };
            // "Save, then load" saves under the current name, so it needs one: a session
            // without a name (e.g. `--chart`) is never saved implicitly.
            let save = match &self.layout_name {
                Some(current) => Choice {
                    action: PendingAction::SaveThenLoadLayout {
                        save: current.clone(),
                        load: name.to_owned(),
                    },
                    label: "Save, then load",
                    unavailable: None,
                    default: !reload,
                },
                None => Choice {
                    action: PendingAction::LoadLayout {
                        name: name.to_owned(),
                    },
                    label: "Save, then load",
                    unavailable: Some(
                        "This layout has no name, so it cannot be saved here. \
                         Use Layout > Save as first to keep it."
                            .to_owned(),
                    ),
                    default: true,
                },
            };
            self.confirm.request(
                Confirmation::new(
                    PendingAction::LoadLayout {
                        name: name.to_owned(),
                    },
                    "Unsaved layout changes",
                    message,
                    if reload {
                        "Discard and reload"
                    } else {
                        "Discard and load"
                    },
                )
                .with_preferred(save),
            );
            return None;
        }
        Some(
            self.load_layout(name)
                .map(|()| format!("Layout `{name}` loaded")),
        )
    }

    /// Asks to delete stored layout `name` (the open layout cannot be deleted).
    pub fn request_delete_layout(&mut self, name: &str) -> Outcome {
        if self.layout_name.as_deref() == Some(name) {
            return Some(Err("the open layout cannot be deleted".to_owned()));
        }
        self.confirm.request(Confirmation::new(
            PendingAction::DeleteLayout {
                name: name.to_owned(),
            },
            "Delete layout",
            format!("Delete the saved layout {name}? This cannot be undone."),
            "Delete",
        ));
        None
    }

    fn delete_layout(&mut self, name: &str) -> Result<String, String> {
        if self.layout_name.as_deref() == Some(name) {
            return Err("the open layout cannot be deleted".to_owned());
        }
        match self.store.delete_layout(name) {
            Ok(true) => Ok(format!("Layout `{name}` deleted")),
            Ok(false) => Err(format!("layout `{name}` not found")),
            Err(e) => Err(e.to_string()),
        }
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
    pub fn new_chart(&mut self) {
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

    /// Opens a new watchlist panel on the first list.
    pub fn new_watchlist(&mut self) {
        let id = self
            .state
            .add_watchlist_panel(None, LinkGroup::None, &self.store, &self.backend);
        self.dock.push_to_focused_leaf(id);
    }

    fn report_outcome(&mut self, outcome: Outcome) {
        if let Some(r) = outcome {
            self.report(r);
        }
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
            if self.backend_kind == BackendKind::Tws {
                ui.separator();
                self.connection_menu(ui);
            }
            if let Some((text, color, tip)) = connection::account_badge(
                self.backend_kind,
                &self.connection,
                self.state.trading_mode(),
                self.state.connection(),
            ) {
                solid_badge(ui, text, color).on_hover_text(tip);
            }
        });
    }

    fn connection_menu(&mut self, ui: &mut Ui) {
        let (_, color) = connection_label(self.state.connection());
        let title = RichText::new(format!("TWS {}", self.connection.address())).color(color);
        let config = egui::containers::menu::MenuConfig::new()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::new(title)
            .config(config)
            .ui(ui, |ui| {
                ui.set_min_width(300.0);
                ui.set_max_width(420.0);
                let (text, color) = connection_label(self.state.connection());
                ui.horizontal(|ui| {
                    status_dot(ui, color);
                    ui.label(text);
                });
                if let Some(e) = self.state.last_error() {
                    ui.label(RichText::new(e).color(Color32::from_rgb(239, 83, 80)));
                }
                ui.separator();
                let (host_max, number_max) = ConnectionForm::limits();
                let mut enter = false;
                egui::Grid::new("connection-form")
                    .num_columns(2)
                    .show(ui, |ui| {
                        let form = &mut self.connection_form;
                        for (label, value, max, width) in [
                            ("Host", &mut form.host, host_max, 160.0),
                            ("Port", &mut form.port, number_max, 70.0),
                            ("Client id", &mut form.client_id, number_max, 70.0),
                        ] {
                            ui.label(label);
                            let resp = ui.add(
                                egui::TextEdit::singleline(value)
                                    .desired_width(width)
                                    .char_limit(max),
                            );
                            enter |=
                                resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.end_row();
                        }
                    });
                ui.label(
                    RichText::new("Port 7497 = TWS paper, 7496 = TWS live")
                        .weak()
                        .small(),
                );
                ui.horizontal(|ui| {
                    if ui.button("Connect").clicked() || enter {
                        self.connection_message = Some(match self.connect_from_form() {
                            Ok(m) => (m, false),
                            Err(e) => (e, true),
                        });
                    }
                    let active = !matches!(self.state.connection(), ConnectionState::Disconnected);
                    if ui
                        .add_enabled(active, egui::Button::new("Disconnect"))
                        .clicked()
                    {
                        self.disconnect();
                        self.connection_message = None;
                    }
                });
                if let Some((msg, is_error)) = &self.connection_message {
                    let color = if *is_error {
                        Color32::from_rgb(239, 83, 80)
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.label(RichText::new(msg).color(color));
                }
                ui.separator();
                ui.label(
                    RichText::new(
                        "Read-only: this app only requests market data and never places, \
                         modifies or cancels orders. Enabling \"Read-Only API\" in TWS \
                         (Global Configuration > API > Settings) is still recommended.",
                    )
                    .weak()
                    .small(),
                );
            });
    }

    fn layout_menu(&mut self, ui: &mut Ui) {
        let title = match &self.layout_name {
            Some(n) => format!("Layout: {n}"),
            None => "Layout: (unsaved)".to_owned(),
        };
        // egui menus close on any click inside by default, which made the "Save as" field
        // impossible to click into; every action below closes the menu itself.
        let config = egui::containers::menu::MenuConfig::new()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::new(title)
            .config(config)
            .ui(ui, |ui| {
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
                    if (ui.button("Save as").clicked() || enter) && !self.save_as.trim().is_empty()
                    {
                        let name = self.save_as.trim().to_owned();
                        let outcome = self.request_save_layout_as(&name);
                        if !matches!(outcome, Some(Err(_))) {
                            self.save_as.clear();
                        }
                        self.report_outcome(outcome);
                        ui.close();
                    }
                });
                // Captured only while the menu is open.
                if self.layout_has_changes() {
                    ui.label(RichText::new("Unsaved changes").weak().italics());
                }
                ui.separator();
                let layouts = match self.store.layouts() {
                    Ok(l) => l,
                    Err(e) => {
                        ui.label(
                            RichText::new(e.to_string()).color(Color32::from_rgb(239, 83, 80)),
                        );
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
                    let outcome = self.request_load_layout(&name);
                    self.report_outcome(outcome);
                    ui.close();
                }
                if let Some(name) = delete {
                    let outcome = self.request_delete_layout(&name);
                    self.report_outcome(outcome);
                    ui.close();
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

/// A badge with a solid background (LIVE / PAPER), hard to overlook.
fn solid_badge(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color)
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(Color32::WHITE).strong())
        })
        .response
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
        ConnectionState::LinkLost { .. } => (
            "TWS connected, but TWS lost its connection to IB".into(),
            AMBER,
        ),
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
        if let Some(Answer::Confirmed(action)) = self.confirm.ui(ui.ctx()) {
            let outcome = self.execute(action);
            self.report_outcome(outcome);
        }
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
