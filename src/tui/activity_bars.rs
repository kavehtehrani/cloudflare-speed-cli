//! Display-only bars for the dashboard's Test Activity panel.
//!
//! Rows are drawn from each line's `LineMetrics` at render time. The stored
//! `LogLine::text` is never touched, so text logs (`--text` output and the
//! stored lines) stay free of bar glyphs.

use super::bar::horizontal_bar;
use super::log_style::{self, LABEL, LATENCY, STALE, TIMEOUT};
use crate::constants::{
    ACTIVITY_COLUMN_GAP as GAP, ACTIVITY_LATENCY_TEXT_WIDTH, ACTIVITY_MBPS_TEXT_WIDTH,
    ACTIVITY_MIN_BAR_CELLS, ACTIVITY_SPEED_BAR_SHARE, THROUGHPUT_LABEL_WIDTH,
};
use crate::event_format::{
    fmt_loaded_latency, fmt_mbps, throughput_label, LineMetrics, LoadedLatency, LogLine,
    IDLE_LATENCY_LABEL,
};
use crate::model::Phase;
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

/// Row cells that are not bars: label, speed text, latency text and the
/// three gaps around the two bars.
const ROW_FIXED: usize =
    THROUGHPUT_LABEL_WIDTH + ACTIVITY_MBPS_TEXT_WIDTH + ACTIVITY_LATENCY_TEXT_WIDTH + 3 * GAP.len();

/// Bar widths for one panel width. Every row with bars uses the same layout,
/// so speed bars and latency bars each start in one column and share one
/// cell budget, whatever the row.
#[derive(Debug, Clone, Copy)]
struct RowLayout {
    speed_cells: usize,
    latency_cells: usize,
}

impl RowLayout {
    /// `None` when `width` is too narrow for bars.
    fn for_width(width: usize) -> Option<Self> {
        let free = width.checked_sub(ROW_FIXED)?;
        if free < 2 * ACTIVITY_MIN_BAR_CELLS {
            return None;
        }
        let speed_cells = ((free as f64 * ACTIVITY_SPEED_BAR_SHARE).floor() as usize)
            .clamp(ACTIVITY_MIN_BAR_CELLS, free - ACTIVITY_MIN_BAR_CELLS);
        Some(Self {
            speed_cells,
            latency_cells: free - speed_cells,
        })
    }

    /// Cells before the latency text: label, speed text, speed bar, and the
    /// gaps on either side of the speed bar.
    fn speed_columns(&self) -> usize {
        THROUGHPUT_LABEL_WIDTH + ACTIVITY_MBPS_TEXT_WIDTH + self.speed_cells + 2 * GAP.len()
    }
}

/// Full-scale values for the bars: the peaks seen in the log so far. Speed
/// has one scale per direction; latency shares one scale across idle,
/// download and upload so loaded bars visibly outgrow idle ones.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct BarScales {
    pub dl_peak_mbps: f64,
    pub ul_peak_mbps: f64,
    pub peak_latency_ms: f64,
}

impl BarScales {
    pub fn from_log(log: &[LogLine]) -> Self {
        let mut s = Self::default();
        for metrics in log.iter().filter_map(|l| l.metrics) {
            match metrics {
                LineMetrics::Throughput {
                    phase,
                    mbps,
                    latency,
                    ..
                } => {
                    match phase {
                        Phase::Download => s.dl_peak_mbps = s.dl_peak_mbps.max(mbps),
                        Phase::Upload => s.ul_peak_mbps = s.ul_peak_mbps.max(mbps),
                        _ => {}
                    }
                    if let Some(LoadedLatency::Ms(ms)) = latency {
                        s.peak_latency_ms = s.peak_latency_ms.max(ms);
                    }
                }
                LineMetrics::IdleLatency { ms } => s.peak_latency_ms = s.peak_latency_ms.max(ms),
            }
        }
        s
    }

    fn speed_peak(&self, phase: Phase) -> f64 {
        match phase {
            Phase::Upload => self.ul_peak_mbps,
            _ => self.dl_peak_mbps,
        }
    }
}

/// The row for `line` with bars, or `None` when the line has no numbers or
/// `width` is too narrow for bars (the caller then shows the styled text).
pub fn render_line(line: &LogLine, scales: &BarScales, width: u16) -> Option<Line<'static>> {
    let metrics = line.metrics?;
    let layout = RowLayout::for_width(usize::from(width))?;
    Some(match metrics {
        LineMetrics::Throughput {
            phase,
            mbps,
            latency,
            latency_fresh,
        } => speed_row(phase, mbps, latency, latency_fresh, scales, layout),
        LineMetrics::IdleLatency { ms } => idle_row(ms, scales, layout),
    })
}

fn speed_row(
    phase: Phase,
    mbps: f64,
    latency: Option<LoadedLatency>,
    latency_fresh: bool,
    scales: &BarScales,
    layout: RowLayout,
) -> Line<'static> {
    let speed_style = Style::default().fg(log_style::speed_color(phase));
    let speed_cells = layout.speed_cells;
    let mut spans = vec![
        Span::styled(
            format!(
                "{:<w$}",
                throughput_label(phase),
                w = THROUGHPUT_LABEL_WIDTH
            ),
            Style::default().fg(LABEL),
        ),
        Span::styled(
            format!("{:>w$}", fmt_mbps(mbps), w = ACTIVITY_MBPS_TEXT_WIDTH),
            speed_style,
        ),
        Span::raw(GAP),
        // Padded so the latency column starts at the same cell on every row.
        Span::styled(
            format!(
                "{:<speed_cells$}",
                horizontal_bar(mbps, scales.speed_peak(phase), speed_cells)
            ),
            speed_style,
        ),
    ];
    if let Some(latency) = latency {
        let color = match (latency, latency_fresh) {
            // Red on every line it shows: a timeout streak is the worst case.
            (LoadedLatency::Timeout, _) => TIMEOUT,
            (LoadedLatency::Ms(_), false) => STALE,
            (LoadedLatency::Ms(_), true) => LATENCY,
        };
        spans.push(Span::raw(GAP));
        spans.extend(latency_spans(latency, color, scales, layout));
    }
    Line::from(spans)
}

/// Idle rows leave the speed columns blank so their latency lines up with,
/// and is drawn at the same scale and width as, the loaded latency on speed
/// rows.
fn idle_row(ms: f64, scales: &BarScales, layout: RowLayout) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!("{:<w$}", IDLE_LATENCY_LABEL, w = layout.speed_columns()),
        Style::default().fg(LABEL),
    )];
    spans.extend(latency_spans(
        LoadedLatency::Ms(ms),
        LATENCY,
        scales,
        layout,
    ));
    Line::from(spans)
}

/// Latency text right-aligned in its column, then its bar (none for a
/// timeout).
fn latency_spans(
    latency: LoadedLatency,
    color: Color,
    scales: &BarScales,
    layout: RowLayout,
) -> Vec<Span<'static>> {
    let style = Style::default().fg(color);
    let mut spans = vec![Span::styled(
        format!(
            "{:>w$}",
            fmt_loaded_latency(latency),
            w = ACTIVITY_LATENCY_TEXT_WIDTH
        ),
        style,
    )];
    if let LoadedLatency::Ms(ms) = latency {
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            horizontal_bar(ms, scales.peak_latency_ms, layout.latency_cells),
            style,
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_format::{LineMetrics, LoadedLatency, LogLine};
    use crate::model::Phase;
    use ratatui::style::Color;

    const BAR_GLYPHS: &[char] = &[
        '\u{2588}', '\u{2589}', '\u{258A}', '\u{258B}', '\u{258C}', '\u{258D}', '\u{258E}',
        '\u{258F}',
    ];

    fn speed(phase: Phase, mbps: f64, latency: Option<LoadedLatency>, fresh: bool) -> LogLine {
        LogLine {
            text: String::new(),
            metrics: Some(LineMetrics::Throughput {
                phase,
                mbps,
                latency,
                latency_fresh: fresh,
            }),
        }
    }

    fn idle(ms: f64) -> LogLine {
        LogLine {
            text: format!("Idle latency: {:.1} ms", ms),
            metrics: Some(LineMetrics::IdleLatency { ms }),
        }
    }

    fn scales() -> BarScales {
        BarScales {
            dl_peak_mbps: 300.0,
            ul_peak_mbps: 50.0,
            peak_latency_ms: 150.0,
        }
    }

    fn plain(line: &ratatui::text::Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn span_with<'a>(line: &'a ratatui::text::Line, text: &str) -> &'a ratatui::text::Span<'a> {
        line.spans
            .iter()
            .find(|s| s.content.trim() == text)
            .unwrap_or_else(|| panic!("no span {text:?} in {:?}", plain(line)))
    }

    #[test]
    fn scales_split_speed_share_latency() {
        let log = vec![
            speed(Phase::Download, 300.0, None, false),
            speed(Phase::Download, 200.0, Some(LoadedLatency::Ms(150.0)), true),
            speed(Phase::Upload, 50.0, Some(LoadedLatency::Timeout), true),
            idle(20.0),
            LogLine::from("== Summary ==".to_string()),
        ];
        assert_eq!(BarScales::from_log(&log), scales());
    }

    #[test]
    fn latency_column_is_aligned() {
        let slow = speed(Phase::Download, 9.5, Some(LoadedLatency::Ms(98.4)), true);
        let fast = speed(
            Phase::Download,
            1234.56,
            Some(LoadedLatency::Ms(98.4)),
            true,
        );
        let slow = plain(&render_line(&slow, &scales(), 60).unwrap());
        let fast = plain(&render_line(&fast, &scales(), 60).unwrap());
        assert!(slow.contains("9.50 Mbps"), "{slow:?}");
        assert!(fast.contains("1234.56 Mbps"), "{fast:?}");
        // Character column, not byte offset: bar glyphs are multi-byte.
        let col = |s: &str| s.find("98.4 ms").map(|b| s[..b].chars().count());
        assert!(col(&slow).is_some());
        assert_eq!(col(&slow), col(&fast));
        assert!(slow.chars().count() <= 60 && fast.chars().count() <= 60);
    }

    #[test]
    fn stale_latency_is_dimmed() {
        let fresh = render_line(
            &speed(Phase::Download, 200.0, Some(LoadedLatency::Ms(98.4)), true),
            &scales(),
            60,
        )
        .unwrap();
        let stale = render_line(
            &speed(Phase::Download, 200.0, Some(LoadedLatency::Ms(98.4)), false),
            &scales(),
            60,
        )
        .unwrap();
        assert_eq!(span_with(&fresh, "98.4 ms").style.fg, Some(Color::Yellow));
        assert_eq!(span_with(&stale, "98.4 ms").style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn timeout_is_red_without_bar() {
        let line = render_line(
            &speed(Phase::Upload, 40.0, Some(LoadedLatency::Timeout), true),
            &scales(),
            60,
        )
        .unwrap();
        assert_eq!(span_with(&line, "timeout").style.fg, Some(Color::Red));
        let text = plain(&line);
        let after = &text[text.find("timeout").unwrap()..];
        assert!(!after.contains(BAR_GLYPHS), "bar after timeout: {text:?}");
    }

    #[test]
    fn speed_without_latency_has_one_bar() {
        let line = render_line(&speed(Phase::Download, 150.0, None, false), &scales(), 60).unwrap();
        let text = plain(&line);
        assert!(text.starts_with("Download:  150.00 Mbps "), "{text:?}");
        assert!(text.contains(BAR_GLYPHS));
        assert!(!text.contains("ms"), "{text:?}");
    }

    /// Character column of the first bar glyph after `after`.
    fn bar_col_after(text: &str, after: &str) -> usize {
        let start = text.find(after).unwrap() + after.len();
        text[..start].chars().count()
            + text[start..]
                .chars()
                .position(|c| BAR_GLYPHS.contains(&c))
                .unwrap()
    }

    #[test]
    fn idle_and_loaded_latency_share_column_and_width() {
        // Bufferbloat must read at a glance: the same ms scale has to map
        // onto the same column and cell budget on idle and loaded rows.
        let idle = plain(&render_line(&idle(30.0), &scales(), 73).unwrap());
        let loaded = plain(
            &render_line(
                &speed(Phase::Download, 200.0, Some(LoadedLatency::Ms(90.0)), true),
                &scales(),
                73,
            )
            .unwrap(),
        );
        assert!(idle.starts_with("Idle latency:"), "{idle:?}");
        let text_col = |s: &str, needle: &str| s.find(needle).map(|b| s[..b].chars().count());
        assert_eq!(text_col(&idle, "30.0 ms"), text_col(&loaded, "90.0 ms"));
        assert_eq!(
            bar_col_after(&idle, "30.0 ms"),
            bar_col_after(&loaded, "90.0 ms")
        );
        let bar_len = |s: &str| s.chars().filter(|c| BAR_GLYPHS.contains(c)).count();
        let loaded_latency_bar = bar_len(&loaded[loaded.find("90.0 ms").unwrap()..]);
        assert!(
            loaded_latency_bar >= 2 * bar_len(&idle),
            "3x the latency should look much longer: idle {idle:?} loaded {loaded:?}"
        );
    }

    #[test]
    fn stale_timeout_stays_red() {
        let line = render_line(
            &speed(Phase::Upload, 40.0, Some(LoadedLatency::Timeout), false),
            &scales(),
            60,
        )
        .unwrap();
        assert_eq!(span_with(&line, "timeout").style.fg, Some(Color::Red));
    }

    #[test]
    fn narrow_panel_falls_back() {
        let tick = speed(Phase::Download, 200.0, Some(LoadedLatency::Ms(98.4)), true);
        assert!(render_line(&tick, &scales(), 30).is_none());
        // Idle rows fall back at the same width as speed rows, so the panel
        // never mixes bar rows and text rows.
        assert!(render_line(&idle(20.0), &scales(), 40).is_none());
        let header = LogLine::from("== Download ==".to_string());
        assert!(render_line(&header, &scales(), 200).is_none());
    }
}
