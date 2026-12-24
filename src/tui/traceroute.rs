//! Traceroute tab rendering.

use crate::tui::bar::horizontal_bar;
use crate::tui::state::UiState;
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Frame,
};

const BAR_WIDTH: usize = 12;
const HOST_WIDTH: usize = 38;

/// Render the Traceroute tab content.
pub fn draw_traceroute(area: Rect, f: &mut Frame, state: &UiState) {
    let destination = state
        .diagnostics
        .traceroute_summary
        .as_ref()
        .map(|s| s.destination.clone())
        .unwrap_or_else(|| "Cloudflare edge".to_string());

    let completed = state
        .diagnostics
        .traceroute_summary
        .as_ref()
        .map(|s| s.completed)
        .unwrap_or(false);
    let status = if completed { "complete" } else { "partial" };

    let received = state.diagnostics.traceroute_hops.len();
    let max = state.diagnostics.traceroute_max_hops as usize;

    let mut lines: Vec<Line> = Vec::with_capacity(received + 3);

    lines.push(Line::from(vec![
        Span::styled("Traceroute to ", Style::default().fg(Color::Gray)),
        Span::raw(destination),
        Span::raw("    "),
        Span::styled(status, Style::default().fg(Color::Gray)),
        Span::raw(format!(" · {}/{}", received, max)),
    ]));
    lines.push(Line::from(""));

    let max_min_rtt = state
        .diagnostics
        .traceroute_hops
        .iter()
        .filter_map(min_rtt)
        .fold(0.0_f64, f64::max);

    for hop in &state.diagnostics.traceroute_hops {
        let idx = format!("{:>2}", hop.hop_number);
        let host_or_ip = format_host_or_ip(hop);
        let host_field = pad_or_truncate(&host_or_ip, HOST_WIDTH);
        let rtt_field = format_rtts(hop);
        let bar = match min_rtt(hop) {
            Some(v) => horizontal_bar(v, max_min_rtt, BAR_WIDTH),
            None => String::new(),
        };
        lines.push(Line::from(vec![
            Span::raw(format!(" {}  ", idx)),
            Span::raw(host_field),
            Span::raw("  "),
            Span::raw(rtt_field),
            Span::raw("  "),
            Span::styled(bar, Style::default().fg(Color::Cyan)),
        ]));
    }

    let widget =
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title("Traceroute"));
    f.render_widget(widget, area);
}

fn min_rtt(hop: &crate::model::TracerouteHop) -> Option<f64> {
    hop.rtt_ms
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .fold(None, |acc, v| match acc {
            None => Some(v),
            Some(prev) => Some(prev.min(v)),
        })
}

fn format_host_or_ip(hop: &crate::model::TracerouteHop) -> String {
    match (&hop.hostname, &hop.ip_address) {
        (Some(h), Some(i)) if h != i => format!("{} ({})", h, i),
        (_, Some(i)) => i.clone(),
        (Some(h), None) => h.clone(),
        (None, None) => "*".to_string(),
    }
}

fn format_rtts(hop: &crate::model::TracerouteHop) -> String {
    if hop.rtt_ms.is_empty() {
        return format!("{:^23}", "*");
    }
    let mut parts: Vec<String> = hop
        .rtt_ms
        .iter()
        .take(3)
        .map(|v| format!("{:>6.1}ms", v))
        .collect();
    while parts.len() < 3 {
        parts.push(format!("{:>8}", "--"));
    }
    parts.join(" ")
}

fn pad_or_truncate(s: &str, width: usize) -> String {
    let count = s.chars().count();
    if count <= width {
        format!("{:<w$}", s, w = width)
    } else if width == 0 {
        String::new()
    } else {
        let truncated: String = s.chars().take(width - 1).collect();
        format!("{}\u{2026}", truncated)
    }
}
