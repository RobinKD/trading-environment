//! Saved layouts: the dock tree plus each panel's state, as versioned JSON in the store.
//!
//! The dock tree is stored in an own, minimal format ([`DockNode`]) rather than egui_dock's
//! serde output, so a layout survives egui_dock upgrades and a damaged layout cannot reach
//! egui_dock's internal invariants: [`build_dock`] rebuilds the tree through egui_dock's public
//! split API from validated data only. Detached windows are not saved; their tabs are put back
//! into the main area.
//!
//! Loading never panics. Unknown versions, corrupt JSON, invalid contracts, unknown panel ids or
//! absurd trees are rejected (or repaired where harmless) and the caller falls back to the
//! default layout.

use std::collections::{BTreeMap, HashSet};

use egui_dock::{DockState, Node, NodeIndex};
use serde::{Deserialize, Serialize};
use tenv_charts::ChartType;
use tenv_core::{ContractRef, Timeframe};
use tenv_store::WatchlistId;

use tenv_store::Store;

use crate::args::ChartSpec;
use crate::linking::LinkGroup;
use crate::panel::{PanelId, MAX_SYMBOL_INPUT};
use crate::sink::CommandSink;
use crate::state::AppState;
use crate::watchlist::SortState;

/// Current layout format version.
pub const LAYOUT_VERSION: u32 = 1;
/// Name of the layout used when none is named yet.
pub const DEFAULT_LAYOUT_NAME: &str = "Default";
/// Maximum panels in a layout.
pub const MAX_PANELS: usize = 64;
/// Maximum depth of the dock tree (egui_dock stores the tree as a complete binary tree, so
/// depth bounds memory: 2^depth nodes).
pub const MAX_DEPTH: usize = 10;

/// Orientation of a split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitDir {
    /// Side by side; `first` is on the left.
    Horizontal,
    /// Stacked; `first` is on top.
    Vertical,
}

/// The dock tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "node")]
pub enum DockNode {
    Leaf {
        tabs: Vec<PanelId>,
        #[serde(default)]
        active: usize,
    },
    Split {
        dir: SplitDir,
        /// Share of `first`, in (0, 1).
        fraction: f32,
        first: Box<DockNode>,
        second: Box<DockNode>,
    },
}

/// Chart type as stored (independent of `tenv_charts` naming).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ChartKind {
    #[default]
    Candles,
    Ohlc,
    Line,
}

impl From<ChartType> for ChartKind {
    fn from(t: ChartType) -> Self {
        match t {
            ChartType::Ohlc => ChartKind::Ohlc,
            ChartType::Line => ChartKind::Line,
            _ => ChartKind::Candles,
        }
    }
}

impl From<ChartKind> for ChartType {
    fn from(k: ChartKind) -> Self {
        match k {
            ChartKind::Candles => ChartType::Candles,
            ChartKind::Ohlc => ChartType::Ohlc,
            ChartKind::Line => ChartType::Line,
        }
    }
}

/// A chart panel's saved state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChartLayout {
    pub id: PanelId,
    /// The resolved contract, if any.
    pub contract: Option<ContractRef>,
    #[serde(default)]
    pub description: String,
    /// Symbol text still to resolve (no contract yet).
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(with = "timeframe_label")]
    pub timeframe: Timeframe,
    #[serde(default)]
    pub rth_only: bool,
    #[serde(default)]
    pub chart_type: ChartKind,
    #[serde(default)]
    pub link: LinkGroup,
}

/// A watchlist panel's saved state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchlistLayout {
    pub id: PanelId,
    pub list: Option<WatchlistId>,
    #[serde(default)]
    pub link: LinkGroup,
    #[serde(default)]
    pub sort: SortState,
}

/// One panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "panel")]
pub enum PanelLayout {
    Chart(Box<ChartLayout>),
    Watchlist(WatchlistLayout),
}

impl PanelLayout {
    pub fn id(&self) -> PanelId {
        match self {
            PanelLayout::Chart(c) => c.id,
            PanelLayout::Watchlist(w) => w.id,
        }
    }
}

/// A saved layout (format version [`LAYOUT_VERSION`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub dock: DockNode,
    pub panels: Vec<PanelLayout>,
}

/// Why a layout was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error("layout has no panels")]
    Empty,
    #[error("layout has too many panels")]
    TooManyPanels,
    #[error("layout has duplicate panel id {0}")]
    DuplicateId(PanelId),
    #[error("layout tree is too deep")]
    TooDeep,
    #[error("invalid contract in layout: {0}")]
    InvalidContract(String),
    #[error("invalid symbol in layout")]
    InvalidSymbol,
}

mod timeframe_label {
    use serde::{de, Deserialize, Deserializer, Serializer};
    use tenv_core::Timeframe;

    pub fn serialize<S: Serializer>(tf: &Timeframe, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(tf.label())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Timeframe, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        s.parse().map_err(de::Error::custom)
    }
}

fn depth(n: &DockNode) -> usize {
    match n {
        DockNode::Leaf { .. } => 1,
        DockNode::Split { first, second, .. } => 1 + depth(first).max(depth(second)),
    }
}

/// Removes tabs not in `keep` (and duplicates), drops empty leaves and collapses splits with an
/// empty side. `None` if nothing is left.
fn prune(n: DockNode, keep: &HashSet<PanelId>, seen: &mut HashSet<PanelId>) -> Option<DockNode> {
    match n {
        DockNode::Leaf { tabs, active } => {
            let tabs: Vec<PanelId> = tabs
                .into_iter()
                .filter(|t| keep.contains(t) && seen.insert(*t))
                .collect();
            if tabs.is_empty() {
                return None;
            }
            let active = active.min(tabs.len() - 1);
            Some(DockNode::Leaf { tabs, active })
        }
        DockNode::Split {
            dir,
            fraction,
            first,
            second,
        } => {
            let a = prune(*first, keep, seen);
            let b = prune(*second, keep, seen);
            match (a, b) {
                (Some(a), Some(b)) => Some(DockNode::Split {
                    dir,
                    fraction: if fraction.is_finite() {
                        fraction.clamp(0.05, 0.95)
                    } else {
                        0.5
                    },
                    first: Box::new(a),
                    second: Box::new(b),
                }),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            }
        }
    }
}

fn first_leaf_tabs(n: &mut DockNode) -> &mut Vec<PanelId> {
    match n {
        DockNode::Leaf { tabs, .. } => tabs,
        DockNode::Split { first, .. } => first_leaf_tabs(first),
    }
}

impl Layout {
    /// Checks and repairs a loaded layout: panel ids unique, at most [`MAX_PANELS`], contracts
    /// and symbols valid, tree not deeper than [`MAX_DEPTH`]. Tabs without a panel are dropped,
    /// panels without a tab are appended to the first leaf.
    pub fn validated(mut self) -> Result<Layout, LayoutError> {
        if self.panels.is_empty() {
            return Err(LayoutError::Empty);
        }
        if self.panels.len() > MAX_PANELS {
            return Err(LayoutError::TooManyPanels);
        }
        if depth(&self.dock) > MAX_DEPTH {
            return Err(LayoutError::TooDeep);
        }
        let mut ids = HashSet::new();
        for p in &self.panels {
            if !ids.insert(p.id()) {
                return Err(LayoutError::DuplicateId(p.id()));
            }
            if let PanelLayout::Chart(c) = p {
                if let Some(contract) = &c.contract {
                    contract
                        .validate()
                        .map_err(|e| LayoutError::InvalidContract(e.to_string()))?;
                }
                if let Some(sym) = &c.symbol {
                    let ok = !sym.trim().is_empty()
                        && sym.len() <= MAX_SYMBOL_INPUT
                        && !sym.chars().any(char::is_control);
                    if !ok {
                        return Err(LayoutError::InvalidSymbol);
                    }
                }
                if c.description.chars().count() > 256
                    || c.description.chars().any(char::is_control)
                {
                    return Err(LayoutError::InvalidSymbol);
                }
            }
        }
        let mut seen = HashSet::new();
        let mut dock = prune(self.dock, &ids, &mut seen);
        let missing: Vec<PanelId> = self
            .panels
            .iter()
            .map(PanelLayout::id)
            .filter(|id| !seen.contains(id))
            .collect();
        match &mut dock {
            Some(d) => first_leaf_tabs(d).extend(missing),
            None => {
                dock = Some(DockNode::Leaf {
                    tabs: missing,
                    active: 0,
                })
            }
        }
        self.dock = dock.ok_or(LayoutError::Empty)?;
        Ok(self)
    }
}

/// Reads the main surface of `dock` into a [`DockNode`]. Tabs of detached windows are added to
/// the first leaf. `None` if there are no tabs.
pub fn capture_dock(dock: &DockState<PanelId>) -> Option<DockNode> {
    let nodes: Vec<&Node<PanelId>> = dock.main_surface().iter().collect();
    fn walk(nodes: &[&Node<PanelId>], i: usize, depth: usize) -> Option<DockNode> {
        if depth > MAX_DEPTH {
            return None;
        }
        let children = |s: &egui_dock::SplitNode, dir| {
            let a = walk(nodes, 2 * i + 1, depth + 1);
            let b = walk(nodes, 2 * i + 2, depth + 1);
            match (a, b) {
                (Some(a), Some(b)) => Some(DockNode::Split {
                    dir,
                    fraction: s.fraction,
                    first: Box::new(a),
                    second: Box::new(b),
                }),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            }
        };
        match nodes.get(i)? {
            Node::Empty => None,
            Node::Leaf(leaf) => (!leaf.tabs.is_empty()).then(|| DockNode::Leaf {
                tabs: leaf.tabs.clone(),
                active: leaf.active.0,
            }),
            Node::Horizontal(s) => children(s, SplitDir::Horizontal),
            Node::Vertical(s) => children(s, SplitDir::Vertical),
        }
    }
    let mut root = walk(&nodes, 0, 1);
    let main: HashSet<PanelId> = dock.main_surface().tabs().copied().collect();
    let detached: Vec<PanelId> = dock
        .iter_all_tabs()
        .map(|(_, t)| *t)
        .filter(|t| !main.contains(t))
        .collect();
    match &mut root {
        Some(r) => first_leaf_tabs(r).extend(detached),
        None if !detached.is_empty() => {
            root = Some(DockNode::Leaf {
                tabs: detached,
                active: 0,
            })
        }
        None => {}
    }
    root
}

fn leftmost(n: &DockNode) -> (&[PanelId], usize) {
    match n {
        DockNode::Leaf { tabs, active } => (tabs, *active),
        DockNode::Split { first, .. } => leftmost(first),
    }
}

/// Builds a dock from a [validated](Layout::validated) tree, renaming tabs with `map` (tabs
/// without a mapping are dropped). Returns `None` if no tab is left.
pub fn build_dock(node: &DockNode, map: &BTreeMap<PanelId, PanelId>) -> Option<DockState<PanelId>> {
    let mut seen = HashSet::new();
    let keep: HashSet<PanelId> = map.keys().copied().collect();
    let node = prune(node.clone(), &keep, &mut seen)?;
    if depth(&node) > MAX_DEPTH {
        return None;
    }
    let tabs_of = |tabs: &[PanelId]| -> Vec<PanelId> {
        tabs.iter().filter_map(|t| map.get(t).copied()).collect()
    };
    let (first_tabs, first_active) = leftmost(&node);
    let mut dock = DockState::new(tabs_of(first_tabs));
    set_active(&mut dock, NodeIndex::root(), first_active);
    // Invariant: the leaf at `at` holds the tabs of `n`'s leftmost leaf.
    fn build(
        dock: &mut DockState<PanelId>,
        at: NodeIndex,
        n: &DockNode,
        tabs_of: &dyn Fn(&[PanelId]) -> Vec<PanelId>,
    ) {
        let DockNode::Split {
            dir,
            fraction,
            first,
            second,
        } = n
        else {
            return;
        };
        let (tabs, active) = leftmost(second);
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.05, 0.95)
        } else {
            0.5
        };
        let surface = dock.main_surface_mut();
        let [old, new] = match dir {
            SplitDir::Horizontal => surface.split_right(at, fraction, tabs_of(tabs)),
            SplitDir::Vertical => surface.split_below(at, fraction, tabs_of(tabs)),
        };
        set_active(dock, new, active);
        build(dock, old, first, tabs_of);
        build(dock, new, second, tabs_of);
    }
    build(&mut dock, NodeIndex::root(), &node, &tabs_of);
    Some(dock)
}

/// The current layout: the dock tree and every panel in it.
pub fn capture(state: &AppState, dock: &DockState<PanelId>) -> Option<Layout> {
    let tree = capture_dock(dock)?;
    let mut panels = Vec::new();
    for (_, id) in dock.iter_all_tabs() {
        if let Some(c) = state.panel(*id) {
            panels.push(PanelLayout::Chart(Box::new(ChartLayout {
                id: *id,
                contract: c.contract().cloned(),
                description: c.description().to_owned(),
                symbol: c.pending_symbol().map(str::to_owned),
                timeframe: c.timeframe(),
                rth_only: c.rth_only(),
                chart_type: c.chart_type().into(),
                link: c.link(),
            })));
        } else if let Some(w) = state.watchlist(*id) {
            panels.push(PanelLayout::Watchlist(WatchlistLayout {
                id: *id,
                list: w.list_id(),
                link: w.link(),
                sort: w.sort(),
            }));
        }
    }
    Some(Layout { dock: tree, panels })
}

/// Split fractions closer than this count as unchanged (egui_dock may nudge a fraction by
/// rounding while laying out; a deliberate drag moves it much further).
const FRACTION_TOLERANCE: f32 = 0.01;

/// Whether `current` differs from `baseline` (the layout as last saved or loaded, captured with
/// the same panel ids) in its structure or settings (owner decision): panels, dock tree and tab
/// order, split positions, chart timeframe, RTH, chart type and link colour, a watchlist
/// panel's list and sort. Ignored: which tab of a leaf is active, split moves below
/// [`FRACTION_TOLERANCE`], and a chart's symbol, contract and description, however they
/// changed (typing, linking, a watchlist click). The symbols are still saved and restored.
pub fn has_changes(baseline: &Layout, current: &Layout) -> bool {
    !same_tree(&baseline.dock, &current.dock)
        || baseline.panels.len() != current.panels.len()
        || baseline
            .panels
            .iter()
            .zip(&current.panels)
            .any(|(a, b)| !same_panel(a, b))
}

fn same_tree(a: &DockNode, b: &DockNode) -> bool {
    match (a, b) {
        (DockNode::Leaf { tabs: ta, .. }, DockNode::Leaf { tabs: tb, .. }) => ta == tb,
        (
            DockNode::Split {
                dir: da,
                fraction: fa,
                first: a1,
                second: a2,
            },
            DockNode::Split {
                dir: db,
                fraction: fb,
                first: b1,
                second: b2,
            },
        ) => {
            da == db
                && (fa - fb).abs() <= FRACTION_TOLERANCE
                && same_tree(a1, b1)
                && same_tree(a2, b2)
        }
        _ => false,
    }
}

fn same_panel(a: &PanelLayout, b: &PanelLayout) -> bool {
    match (a, b) {
        (PanelLayout::Chart(a), PanelLayout::Chart(b)) => {
            a.id == b.id
                && a.timeframe == b.timeframe
                && a.rth_only == b.rth_only
                && a.chart_type == b.chart_type
                && a.link == b.link
        }
        (PanelLayout::Watchlist(a), PanelLayout::Watchlist(b)) => a == b,
        _ => false,
    }
}

/// Creates the panels of a [validated](Layout::validated) layout in `state` (with fresh ids)
/// and returns the dock. Panels subscribe when the backend is (or gets) connected.
pub fn restore(
    state: &mut AppState,
    layout: &Layout,
    store: &Store,
    sink: &dyn CommandSink,
) -> Option<DockState<PanelId>> {
    let mut map = BTreeMap::new();
    for p in &layout.panels {
        let new = match p {
            PanelLayout::Chart(c) => {
                let id = state.add_panel(c.timeframe);
                let connected = state.is_connected();
                if let Some(panel) = state.panel_mut(id) {
                    panel.set_link(c.link);
                    panel.set_chart_type(c.chart_type.into());
                    panel.set_rth_only_quiet(c.rth_only);
                    match (&c.contract, &c.symbol) {
                        (Some(contract), _) => {
                            panel.restore_contract(contract.clone(), &c.description)
                        }
                        (None, Some(sym)) => panel.set_pending_symbol(sym),
                        (None, None) => {}
                    }
                    if connected {
                        panel.on_connected(sink);
                    }
                }
                id
            }
            PanelLayout::Watchlist(w) => {
                let id = state.add_watchlist_panel(w.list, w.link, store, sink);
                if let Some(panel) = state.watchlist_mut(id) {
                    panel.set_sort(w.sort);
                }
                id
            }
        };
        map.insert(p.id(), new);
    }
    let dock = build_dock(&layout.dock, &map);
    if dock.is_none() {
        // Nothing to show: do not leave invisible panels holding subscriptions.
        for id in map.values() {
            state.remove_panel(*id, sink);
        }
    }
    dock
}

/// Saves the current layout as `name` and remembers it as the layout to reopen.
pub fn save_named(
    state: &AppState,
    dock: &DockState<PanelId>,
    store: &Store,
    name: &str,
) -> Result<(), String> {
    let layout = capture(state, dock).ok_or_else(|| "nothing to save".to_owned())?;
    store
        .save_layout(name, LAYOUT_VERSION, &layout)
        .and_then(|()| store.set_last_layout(name))
        .map_err(|e| e.to_string())
}

/// Replaces all panels with stored layout `name` and returns its dock. On any error the
/// current panels are left untouched.
pub fn load_named(
    state: &mut AppState,
    store: &Store,
    name: &str,
    sink: &dyn CommandSink,
) -> Result<DockState<PanelId>, String> {
    let layout = match store.load_layout::<Layout>(name, LAYOUT_VERSION) {
        Ok(Some((_, l))) => l,
        Ok(None) => return Err(format!("layout `{name}` not found")),
        Err(e) => return Err(format!("layout `{name}` could not be read: {e}")),
    };
    let layout = layout
        .validated()
        .map_err(|e| format!("layout `{name}` is invalid: {e}"))?;
    state.remove_all_panels(sink);
    let dock = restore(state, &layout, store, sink)
        .ok_or_else(|| format!("layout `{name}` has no panels"))?;
    if let Err(e) = store.set_last_layout(name) {
        tracing::warn!("cannot remember the last layout: {e}");
    }
    Ok(dock)
}

/// The built-in layout: a watchlist on the left (red link group) and the given charts on the
/// right, the first one in the red group with the watchlist, the others unlinked so they do not
/// follow each other. No charts given: AAPL 5m and SPY 1D.
pub fn default_dock(
    state: &mut AppState,
    store: &Store,
    charts: &[ChartSpec],
    sink: &dyn CommandSink,
) -> DockState<PanelId> {
    let specs = if charts.is_empty() {
        ChartSpec::defaults()
    } else {
        charts.to_vec()
    };
    let watchlist = state.add_watchlist_panel(None, LinkGroup::Red, store, sink);
    let ids: Vec<PanelId> = specs
        .iter()
        .enumerate()
        .map(|(k, s)| {
            let id = state.add_panel_with_symbol(&s.symbol, s.timeframe, sink);
            if let Some(p) = state.panel_mut(id) {
                p.set_chart_type(s.chart_type);
                if k == 0 {
                    p.set_link(LinkGroup::Red);
                }
            }
            id
        })
        .collect();
    let mut dock = DockState::new(vec![watchlist]);
    let surface = dock.main_surface_mut();
    let mut parent = NodeIndex::root();
    for (k, id) in ids.iter().enumerate() {
        let [_, new] = if k == 0 {
            surface.split_right(parent, 0.25, vec![*id])
        } else {
            // Equal heights: the k-th split leaves 1/(n-k+1) of the column to the old node.
            let remaining = (ids.len() - k + 1) as f32;
            surface.split_below(parent, 1.0 / remaining, vec![*id])
        };
        parent = new;
    }
    dock
}

/// What the app opens at start-up.
#[derive(Debug)]
pub struct Startup {
    pub dock: DockState<PanelId>,
    /// Name the layout is saved under on exit (`None`: not saved automatically).
    pub name: Option<String>,
    /// Why the last layout could not be reopened.
    pub error: Option<String>,
}

/// Start-up layout: `--chart` arguments win (shown in the default arrangement, not saved
/// automatically so they do not overwrite the saved layout); else the last used layout; else the
/// built-in default, saved as [`DEFAULT_LAYOUT_NAME`]. A layout that cannot be loaded falls back
/// to the default and is left untouched in the store.
pub fn startup(
    state: &mut AppState,
    store: &Store,
    charts: &[ChartSpec],
    sink: &dyn CommandSink,
) -> Startup {
    if !charts.is_empty() {
        return Startup {
            dock: default_dock(state, store, charts, sink),
            name: None,
            error: None,
        };
    }
    let last = match store.last_layout() {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("cannot read the last layout setting: {e}");
            None
        }
    };
    let Some(name) = last else {
        return Startup {
            dock: default_dock(state, store, &[], sink),
            name: Some(DEFAULT_LAYOUT_NAME.to_owned()),
            error: None,
        };
    };
    match load_named(state, store, &name, sink) {
        Ok(dock) => Startup {
            dock,
            name: Some(name),
            error: None,
        },
        Err(e) => {
            tracing::warn!("{e}; using the default layout");
            Startup {
                dock: default_dock(state, store, &[], sink),
                name: None,
                error: Some(format!("{e}; using the default layout")),
            }
        }
    }
}

fn set_active(dock: &mut DockState<PanelId>, at: NodeIndex, active: usize) {
    if let Ok(leaf) = dock.main_surface_mut().leaf_mut(at) {
        let n = leaf.tabs.len();
        if n > 0 {
            let _ = leaf.set_active_tab(active.min(n - 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(tabs: &[PanelId]) -> DockNode {
        DockNode::Leaf {
            tabs: tabs.to_vec(),
            active: 0,
        }
    }

    fn split(dir: SplitDir, f: f32, a: DockNode, b: DockNode) -> DockNode {
        DockNode::Split {
            dir,
            fraction: f,
            first: Box::new(a),
            second: Box::new(b),
        }
    }

    fn identity(ids: &[PanelId]) -> BTreeMap<PanelId, PanelId> {
        ids.iter().map(|i| (*i, *i)).collect()
    }

    fn chart(id: PanelId) -> PanelLayout {
        PanelLayout::Chart(Box::new(ChartLayout {
            id,
            contract: Some(ContractRef::stock("AAPL", "NASDAQ")),
            description: String::new(),
            symbol: None,
            timeframe: Timeframe::Min5,
            rth_only: false,
            chart_type: ChartKind::Candles,
            link: LinkGroup::Red,
        }))
    }

    #[test]
    fn layout_changes_are_detected() {
        let base = Layout {
            dock: split(SplitDir::Horizontal, 0.3, leaf(&[1, 2]), leaf(&[3])),
            panels: vec![
                chart(1),
                chart(2),
                PanelLayout::Watchlist(WatchlistLayout {
                    id: 3,
                    list: Some(1),
                    link: LinkGroup::Red,
                    sort: SortState::Manual,
                }),
            ],
        };
        assert!(!has_changes(&base, &base.clone()));

        // Not changes: active tab, a split nudged by rounding, descriptions.
        let mut same = base.clone();
        same.dock = split(
            SplitDir::Horizontal,
            0.305,
            DockNode::Leaf {
                tabs: vec![1, 2],
                active: 1,
            },
            leaf(&[3]),
        );
        if let PanelLayout::Chart(c) = &mut same.panels[0] {
            c.description = "APPLE INC".into();
        }
        assert!(!has_changes(&base, &same));

        // A chart's symbol is not a layout setting: a pending symbol, its resolved contract,
        // another contract and no symbol at all count as the same layout.
        let mut pending = base.clone();
        if let PanelLayout::Chart(c) = &mut pending.panels[1] {
            c.contract = None;
            c.symbol = Some("aapl".into());
        }
        let mut msft = base.clone();
        if let PanelLayout::Chart(c) = &mut msft.panels[1] {
            c.contract = Some(ContractRef::stock("MSFT", "NASDAQ"));
            c.description = "MICROSOFT CORP".into();
        }
        let mut no_symbol = base.clone();
        if let PanelLayout::Chart(c) = &mut no_symbol.panels[0] {
            c.contract = None;
            c.symbol = None;
        }
        for (a, b) in [
            (&pending, &base),
            (&base, &pending),
            (&pending, &msft),
            (&base, &msft),
            (&base, &no_symbol),
            (&no_symbol, &msft),
        ] {
            assert!(!has_changes(a, b), "{a:?} vs {b:?}");
        }
        // A symbol change does not hide a settings change made with it.
        let mut msft_hourly = msft.clone();
        if let PanelLayout::Chart(c) = &mut msft_hourly.panels[1] {
            c.timeframe = Timeframe::Hour1;
        }
        assert!(has_changes(&base, &msft_hourly));

        let edits: Vec<fn(&mut Layout)> = vec![
            |l| {
                l.dock = split(SplitDir::Horizontal, 0.5, leaf(&[1, 2]), leaf(&[3]));
            },
            |l| {
                l.dock = split(SplitDir::Vertical, 0.3, leaf(&[1, 2]), leaf(&[3]));
            },
            |l| {
                l.dock = split(SplitDir::Horizontal, 0.3, leaf(&[2, 1]), leaf(&[3]));
            },
            |l| {
                l.dock = split(SplitDir::Horizontal, 0.3, leaf(&[1]), leaf(&[3]));
                l.panels.remove(1);
            },
            |l| {
                if let PanelLayout::Chart(c) = &mut l.panels[0] {
                    c.timeframe = Timeframe::Hour1;
                }
            },
            |l| {
                if let PanelLayout::Chart(c) = &mut l.panels[0] {
                    c.rth_only = true;
                }
            },
            |l| {
                if let PanelLayout::Chart(c) = &mut l.panels[0] {
                    c.chart_type = ChartKind::Line;
                }
            },
            |l| {
                if let PanelLayout::Chart(c) = &mut l.panels[0] {
                    c.link = LinkGroup::None;
                }
            },
            |l| {
                if let PanelLayout::Watchlist(w) = &mut l.panels[2] {
                    w.list = Some(2);
                }
            },
            |l| {
                if let PanelLayout::Watchlist(w) = &mut l.panels[2] {
                    w.sort = SortState::By {
                        column: crate::watchlist::Column::Last,
                        descending: false,
                    };
                }
            },
        ];
        for (k, edit) in edits.iter().enumerate() {
            let mut changed = base.clone();
            edit(&mut changed);
            assert!(has_changes(&base, &changed), "edit {k}");
        }
    }

    #[test]
    fn dock_round_trips_through_egui_dock() {
        let tree = split(
            SplitDir::Horizontal,
            0.25,
            leaf(&[1]),
            split(
                SplitDir::Vertical,
                0.6,
                DockNode::Leaf {
                    tabs: vec![2, 3],
                    active: 1,
                },
                split(SplitDir::Horizontal, 0.5, leaf(&[4]), leaf(&[5])),
            ),
        );
        let dock = build_dock(&tree, &identity(&[1, 2, 3, 4, 5])).unwrap();
        let mut tabs: Vec<PanelId> = dock.iter_all_tabs().map(|(_, t)| *t).collect();
        tabs.sort_unstable();
        assert_eq!(tabs, [1, 2, 3, 4, 5]);
        assert_eq!(capture_dock(&dock), Some(tree));
    }

    #[test]
    fn build_maps_ids_and_drops_unknown_tabs() {
        let tree = split(SplitDir::Vertical, 0.5, leaf(&[1, 9]), leaf(&[2]));
        let map: BTreeMap<PanelId, PanelId> = [(1, 11), (2, 12)].into_iter().collect();
        let dock = build_dock(&tree, &map).unwrap();
        assert_eq!(
            capture_dock(&dock),
            Some(split(SplitDir::Vertical, 0.5, leaf(&[11]), leaf(&[12])))
        );
        assert!(build_dock(&leaf(&[7]), &map).is_none());
    }

    #[test]
    fn validation_repairs_and_rejects() {
        // Unknown and duplicate tabs are dropped, a missing panel is appended, NaN fractions
        // are reset and empty sides collapse.
        let l = Layout {
            dock: split(
                SplitDir::Horizontal,
                f32::NAN,
                leaf(&[1, 1, 99]),
                split(SplitDir::Vertical, 2.0, leaf(&[98]), leaf(&[2])),
            ),
            panels: vec![chart(1), chart(2), chart(3)],
        }
        .validated()
        .unwrap();
        assert_eq!(
            l.dock,
            split(SplitDir::Horizontal, 0.5, leaf(&[1, 3]), leaf(&[2]))
        );
        // No tabs at all: everything goes into one leaf.
        let l = Layout {
            dock: leaf(&[]),
            panels: vec![chart(4)],
        }
        .validated()
        .unwrap();
        assert_eq!(l.dock, leaf(&[4]));
        let bad = |panels: Vec<PanelLayout>, dock: DockNode| Layout { dock, panels }.validated();
        assert_eq!(bad(vec![], leaf(&[1])), Err(LayoutError::Empty));
        assert_eq!(
            bad(vec![chart(1), chart(1)], leaf(&[1])),
            Err(LayoutError::DuplicateId(1))
        );
        let mut deep = leaf(&[1]);
        for _ in 0..MAX_DEPTH {
            deep = split(SplitDir::Vertical, 0.5, deep, leaf(&[1]));
        }
        assert_eq!(bad(vec![chart(1)], deep), Err(LayoutError::TooDeep));
        let mut c = chart(1);
        if let PanelLayout::Chart(ch) = &mut c {
            ch.contract = Some(ContractRef::stock("", "NASDAQ"));
        }
        assert!(matches!(
            bad(vec![c], leaf(&[1])),
            Err(LayoutError::InvalidContract(_))
        ));
        let mut c = chart(1);
        if let PanelLayout::Chart(ch) = &mut c {
            ch.symbol = Some("A\nB".into());
        }
        assert_eq!(bad(vec![c], leaf(&[1])), Err(LayoutError::InvalidSymbol));
        let many: Vec<PanelLayout> = (0..=MAX_PANELS as u64).map(chart).collect();
        assert_eq!(bad(many, leaf(&[0])), Err(LayoutError::TooManyPanels));
    }

    #[test]
    fn json_format_is_stable() {
        let l = Layout {
            dock: split(SplitDir::Horizontal, 0.25, leaf(&[2]), leaf(&[1])),
            panels: vec![
                chart(1),
                PanelLayout::Watchlist(WatchlistLayout {
                    id: 2,
                    list: Some(7),
                    link: LinkGroup::Red,
                    sort: SortState::Manual,
                }),
            ],
        };
        let json = serde_json::to_string(&l).unwrap();
        let expected = concat!(
            r#"{"dock":{"node":"Split","dir":"Horizontal","fraction":0.25,"#,
            r#""first":{"node":"Leaf","tabs":[2],"active":0},"#,
            r#""second":{"node":"Leaf","tabs":[1],"active":0}},"#,
            r#""panels":[{"panel":"Chart","id":1,"contract":{"sec_type":"Stock","symbol":"AAPL","#,
            r#""exchange":"SMART","primary_exchange":"NASDAQ","currency":"USD","expiry":null,"#,
            r#""multiplier":null,"local_symbol":null,"con_id":null},"description":"","symbol":null,"#,
            r#""timeframe":"5m","rth_only":false,"chart_type":"Candles","link":"Red"},"#,
            r#"{"panel":"Watchlist","id":2,"list":7,"link":"Red","sort":"Manual"}]}"#
        );
        assert_eq!(json, expected);
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        // Optional fields may be missing; unknown timeframes are an error.
        let minimal = r#"{"dock":{"node":"Leaf","tabs":[1]},"panels":[{"panel":"Chart","id":1,"contract":null,"timeframe":"1D"}]}"#;
        let l: Layout = serde_json::from_str(minimal).unwrap();
        assert!(matches!(&l.panels[0], PanelLayout::Chart(c) if c.timeframe == Timeframe::Day1));
        assert!(serde_json::from_str::<Layout>(&minimal.replace("1D", "7x")).is_err());
    }
}
