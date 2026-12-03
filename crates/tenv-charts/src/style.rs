//! Chart types and colours.

use egui::Color32;

/// How bars are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChartType {
    #[default]
    Candles,
    /// OHLC bars (vertical range with open tick left, close tick right).
    Ohlc,
    /// Line through the closes.
    Line,
}

impl ChartType {
    pub const ALL: [ChartType; 3] = [ChartType::Candles, ChartType::Ohlc, ChartType::Line];

    pub fn label(self) -> &'static str {
        match self {
            ChartType::Candles => "Candles",
            ChartType::Ohlc => "OHLC",
            ChartType::Line => "Line",
        }
    }
}

/// Colours and sizes of a chart.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartStyle {
    pub background: Color32,
    pub grid: Color32,
    pub axis_text: Color32,
    pub axis_line: Color32,
    pub up: Color32,
    pub down: Color32,
    pub line: Color32,
    /// Volume bars (alpha is applied on top of up/down).
    pub volume_alpha: u8,
    /// Extended-hours background shading.
    pub extended_hours: Color32,
    pub crosshair: Color32,
    pub label_bg: Color32,
    pub label_text: Color32,
    pub legend_text: Color32,
    pub pane_separator: Color32,
    /// Font size of axis labels and the legend, in points.
    pub font_size: f32,
}

impl ChartStyle {
    /// TradingView-like dark theme.
    pub fn dark() -> Self {
        Self {
            background: Color32::from_rgb(19, 23, 34),
            grid: Color32::from_rgb(36, 41, 54),
            axis_text: Color32::from_rgb(178, 181, 190),
            axis_line: Color32::from_rgb(54, 58, 69),
            up: Color32::from_rgb(38, 166, 154),
            down: Color32::from_rgb(239, 83, 80),
            line: Color32::from_rgb(41, 98, 255),
            volume_alpha: 110,
            extended_hours: Color32::from_rgba_unmultiplied(80, 100, 160, 44),
            crosshair: Color32::from_rgb(120, 123, 134),
            label_bg: Color32::from_rgb(54, 58, 69),
            label_text: Color32::from_rgb(230, 232, 238),
            legend_text: Color32::from_rgb(209, 212, 220),
            pane_separator: Color32::from_rgb(42, 46, 57),
            font_size: 11.5,
        }
    }

    /// Light theme.
    pub fn light() -> Self {
        Self {
            background: Color32::WHITE,
            grid: Color32::from_rgb(240, 243, 250),
            axis_text: Color32::from_rgb(19, 23, 34),
            axis_line: Color32::from_rgb(209, 212, 220),
            up: Color32::from_rgb(8, 153, 129),
            down: Color32::from_rgb(242, 54, 69),
            line: Color32::from_rgb(41, 98, 255),
            volume_alpha: 90,
            extended_hours: Color32::from_rgba_unmultiplied(120, 150, 220, 30),
            crosshair: Color32::from_rgb(149, 152, 161),
            label_bg: Color32::from_rgb(19, 23, 34),
            label_text: Color32::WHITE,
            legend_text: Color32::from_rgb(19, 23, 34),
            pane_separator: Color32::from_rgb(224, 227, 235),
            font_size: 11.5,
        }
    }

    pub fn direction_color(&self, up: bool) -> Color32 {
        if up {
            self.up
        } else {
            self.down
        }
    }

    pub fn volume_color(&self, up: bool) -> Color32 {
        let c = self.direction_color(up);
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), self.volume_alpha)
    }
}

impl Default for ChartStyle {
    fn default() -> Self {
        Self::dark()
    }
}
