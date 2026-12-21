//! Display-only bars for the dashboard's Test Activity panel.
//!
//! Rows are drawn from each line's `LineMetrics` at render time. The stored
//! `LogLine::text` is never touched, so text logs (`--text` output and the
//! stored lines) stay free of bar glyphs.

use super::bar::horizontal_bar;
use super::log_style::{self, LABEL, LATENCY, STALE, TIMEOUT};
use crate::constants::{
    ACTIVITY_IDLE_TEXT_WIDTH, ACTIVITY_LATENCY_TEXT_WIDTH, ACTIVITY_MBPS_TEXT_WIDTH,
    ACTIVITY_MIN_BAR_CELLS, ACTIVITY_SPEED_BAR_SHARE, THROUGHPUT_LABEL_WIDTH,
};
use crate::event_format::{
    fmt_loaded_latency, fmt_mbps, throughput_label, LineMetrics, LoadedLatency, LogLine,
};
use crate::model::Phase;
use ratatui::{
    style::Style,
    text::{Line, Span},
};

/// Separator between columns.
const GAP: &str = " ";

/// Speed row cells that are not bars: label, speed text, latency text and the
/// three gaps around the two bars.
const SPEED_ROW_FIXED: usize =
    THROUGHPUT_LABEL_WIDTH + ACTIVITY_MBPS_TEXT_WIDTH + ACTIVITY_LATENCY_TEXT_WIDTH + 3 * GAP.len();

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
    let width = usize::from(width);
    match line.metrics? {
        LineMetrics::Throughput {
            phase,
            mbps,
            latency,
            latency_fresh,
        } => speed_row(phase, mbps, latency, latency_fresh, scales, width),
        LineMetrics::IdleLatency { ms } => idle_row(&line.text, ms, scales, width),
    }
}

fn speed_row(
    phase: Phase,
    mbps: f64,
    latency: Option<LoadedLatency>,
    latency_fresh: bool,
    scales: &BarScales,
    width: usize,
) -> Option<Line<'static>> {
    let free = width.checked_sub(SPEED_ROW_FIXED)?;
    if free < 2 * ACTIVITY_MIN_BAR_CELLS {
        return None;
    }
    let speed_cells = ((free as f64 * ACTIVITY_SPEED_BAR_SHARE).floor() as usize)
        .clamp(ACTIVITY_MIN_BAR_CELLS, free - ACTIVITY_MIN_BAR_CELLS);
    let latency_cells = free - speed_cells;

    let speed_style = Style::default().fg(log_style::speed_color(phase));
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
            (_, false) => STALE,
            (LoadedLatency::Timeout, true) => TIMEOUT,
            (LoadedLatency::Ms(_), true) => LATENCY,
        };
        let style = Style::default().fg(color);
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            format!(
                "{:>w$}",
                fmt_loaded_latency(latency),
                w = ACTIVITY_LATENCY_TEXT_WIDTH
            ),
            style,
        ));
        if let LoadedLatency::Ms(ms) = latency {
            spans.push(Span::raw(GAP));
            spans.push(Span::styled(
                horizontal_bar(ms, scales.peak_latency_ms, latency_cells),
                style,
            ));
        }
    }

    Some(Line::from(spans))
}

fn idle_row(text: &str, ms: f64, scales: &BarScales, width: usize) -> Option<Line<'static>> {
    let cells = width.checked_sub(ACTIVITY_IDLE_TEXT_WIDTH + GAP.len())?;
    if cells < ACTIVITY_MIN_BAR_CELLS {
        return None;
    }
    let mut line = log_style::style_log_line(text);
    let pad = ACTIVITY_IDLE_TEXT_WIDTH.saturating_sub(text.chars().count());
    line.spans
        .push(Span::raw(format!("{}{GAP}", " ".repeat(pad))));
    line.spans.push(Span::styled(
        horizontal_bar(ms, scales.peak_latency_ms, cells),
        Style::default().fg(LATENCY),
    ));
    Some(line)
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

    #[test]
    fn idle_row_has_aligned_bar() {
        let line = render_line(&idle(75.0), &scales(), 60).unwrap();
        let text = plain(&line);
        assert!(text.starts_with("Idle latency: 75.0 ms"), "{text:?}");
        // Bar starts right after the padded text column and its gap.
        let bar_col = text.chars().position(|c| BAR_GLYPHS.contains(&c));
        assert_eq!(bar_col, Some(24));
    }

    #[test]
    fn narrow_panel_falls_back() {
        let tick = speed(Phase::Download, 200.0, Some(LoadedLatency::Ms(98.4)), true);
        assert!(render_line(&tick, &scales(), 30).is_none());
        assert!(render_line(&idle(20.0), &scales(), 20).is_none());
        let header = LogLine::from("== Download ==".to_string());
        assert!(render_line(&header, &scales(), 200).is_none());
    }
}
