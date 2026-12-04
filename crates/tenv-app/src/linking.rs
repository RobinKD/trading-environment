//! Symbol linking: TradingView-style colour groups.
//!
//! Every chart and watchlist panel belongs to one [`LinkGroup`] (or none). The rules:
//! - A chart whose symbol the user changes passes the new symbol (not the timeframe) to every
//!   other chart of its group ([`propagation_targets`]).
//! - Clicking a watchlist row loads the symbol into every chart of the watchlist's group; an
//!   unlinked watchlist loads it into the most recently focused chart; with no such chart, a new
//!   chart is opened ([`watchlist_targets`]). A linked group without charts also gets a new
//!   chart, which joins the group.
//! - Unlinked charts never follow anyone.

use egui::Color32;
use serde::{Deserialize, Serialize};

use crate::panel::PanelId;

/// A link group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum LinkGroup {
    #[default]
    None,
    Red,
    Green,
    Blue,
    Yellow,
    Purple,
}

impl LinkGroup {
    /// All choices, "unlinked" first.
    pub const ALL: [LinkGroup; 6] = [
        LinkGroup::None,
        LinkGroup::Red,
        LinkGroup::Green,
        LinkGroup::Blue,
        LinkGroup::Yellow,
        LinkGroup::Purple,
    ];

    pub fn is_linked(self) -> bool {
        self != LinkGroup::None
    }

    pub fn label(self) -> &'static str {
        match self {
            LinkGroup::None => "Unlinked",
            LinkGroup::Red => "Red group",
            LinkGroup::Green => "Green group",
            LinkGroup::Blue => "Blue group",
            LinkGroup::Yellow => "Yellow group",
            LinkGroup::Purple => "Purple group",
        }
    }

    /// Chip colour; `None` for unlinked.
    pub fn color(self) -> Option<Color32> {
        Some(match self {
            LinkGroup::None => return None,
            LinkGroup::Red => Color32::from_rgb(239, 83, 80),
            LinkGroup::Green => Color32::from_rgb(38, 166, 154),
            LinkGroup::Blue => Color32::from_rgb(66, 133, 244),
            LinkGroup::Yellow => Color32::from_rgb(253, 216, 53),
            LinkGroup::Purple => Color32::from_rgb(171, 71, 188),
        })
    }
}

/// Charts (other than `source`) that follow a symbol change of chart `source` in `group`.
pub fn propagation_targets(
    source: PanelId,
    group: LinkGroup,
    charts: &[(PanelId, LinkGroup)],
) -> Vec<PanelId> {
    if !group.is_linked() {
        return Vec::new();
    }
    charts
        .iter()
        .filter(|(id, g)| *id != source && *g == group)
        .map(|(id, _)| *id)
        .collect()
}

/// Where a watchlist click goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickTarget {
    /// Load into these existing charts.
    Charts(Vec<PanelId>),
    /// Open a new chart in this group.
    NewChart(LinkGroup),
}

/// Charts a click in a watchlist of `group` loads into. `last_focused` is the most recently
/// focused chart (ignored if it no longer exists).
pub fn watchlist_targets(
    group: LinkGroup,
    charts: &[(PanelId, LinkGroup)],
    last_focused: Option<PanelId>,
) -> ClickTarget {
    if group.is_linked() {
        let ids: Vec<PanelId> = charts
            .iter()
            .filter(|(_, g)| *g == group)
            .map(|(id, _)| *id)
            .collect();
        return if ids.is_empty() {
            ClickTarget::NewChart(group)
        } else {
            ClickTarget::Charts(ids)
        };
    }
    match last_focused.filter(|f| charts.iter().any(|(id, _)| id == f)) {
        Some(id) => ClickTarget::Charts(vec![id]),
        None => ClickTarget::NewChart(LinkGroup::None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LinkGroup::*;

    const CHARTS: [(PanelId, LinkGroup); 5] = [(1, Red), (2, Red), (3, None), (4, Blue), (5, Red)];

    #[test]
    fn symbol_changes_propagate_within_the_group_only() {
        assert_eq!(propagation_targets(1, Red, &CHARTS), vec![2, 5]);
        assert_eq!(propagation_targets(4, Blue, &CHARTS), Vec::<PanelId>::new());
        assert!(propagation_targets(3, None, &CHARTS).is_empty());
        assert!(propagation_targets(9, Green, &CHARTS).is_empty());
    }

    #[test]
    fn watchlist_clicks() {
        assert_eq!(
            watchlist_targets(Red, &CHARTS, Some(4)),
            ClickTarget::Charts(vec![1, 2, 5])
        );
        assert_eq!(
            watchlist_targets(Green, &CHARTS, Some(4)),
            ClickTarget::NewChart(Green)
        );
        assert_eq!(
            watchlist_targets(None, &CHARTS, Some(4)),
            ClickTarget::Charts(vec![4])
        );
        // The focused chart was closed, or none was ever focused.
        assert_eq!(
            watchlist_targets(None, &CHARTS, Some(42)),
            ClickTarget::NewChart(None)
        );
        assert_eq!(
            watchlist_targets(None, &[], Option::None),
            ClickTarget::NewChart(None)
        );
    }

    #[test]
    fn groups_have_distinct_colours() {
        let colours: Vec<_> = LinkGroup::ALL.iter().filter_map(|g| g.color()).collect();
        assert_eq!(colours.len(), 5);
        for (i, a) in colours.iter().enumerate() {
            assert!(!colours[i + 1..].contains(a));
        }
        assert!(!LinkGroup::default().is_linked());
    }
}
