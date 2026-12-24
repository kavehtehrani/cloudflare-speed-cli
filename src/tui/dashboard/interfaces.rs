use super::{redact_log_line, UiState};
use ratatui::{
    layout::{Constraint, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Row, Table},
    Frame,
};
pub(super) fn averages(state: &UiState) -> (Option<f64>, Option<f64>) {
    if state.interfaces.is_empty() {
        return (None, None);
    }
    (
        state.interfaces.iter().map(|row| row.download).sum(),
        state.interfaces.iter().map(|row| row.upload).sum(),
    )
}

pub(super) fn height(state: &UiState) -> u16 {
    if state.interfaces.is_empty() {
        return 0;
    }
    state.interfaces.len() as u16 + 4
}

pub(super) fn status(state: &UiState) -> String {
    if state.interfaces.is_empty() {
        state.info.clone()
    } else {
        redact_log_line(&state.info, state).into_owned()
    }
}

fn label(state: &UiState, index: usize) -> String {
    if state.hide_network_info {
        format!("Link {}", index + 1)
    } else {
        state.interfaces[index].name.clone()
    }
}

pub(super) fn network_lines(lines: &mut [Line], state: &UiState) {
    if state.interfaces.is_empty() {
        return;
    }
    let names = (0..state.interfaces.len())
        .map(|i| label(state, i))
        .collect::<Vec<_>>()
        .join(", ");
    lines[1] = Line::from(format!("Interfaces: {names}"));
    lines[2] = Line::from(format!(
        "Latency and packet loss probes: {}",
        label(state, 0)
    ));
}

fn rate(value: Option<f64>, peak: f64, width: usize, color: Color) -> Cell<'static> {
    let Some(mbps) = value else {
        return Cell::from(Line::from("-").right_aligned());
    };
    let mut spans = Vec::new();
    if width > 0 {
        let filled = if peak > 0.0 {
            ((mbps / peak) * width as f64).round() as usize
        } else {
            0
        };
        spans.push(Span::styled("█".repeat(filled), color));
        spans.push(Span::styled("░".repeat(width - filled), Color::DarkGray));
    }
    spans.push(Span::styled(format!("{mbps:>9.1}"), color));
    Cell::from(Line::from(spans).right_aligned())
}

// Reserve space below the existing charts and return the remaining chart area.
pub(super) fn draw_below(mut area: Rect, f: &mut Frame, state: &UiState) -> Rect {
    let rows = &state.interfaces;
    if rows.is_empty() {
        return area;
    }
    let panel_height = height(state);
    if area.height < panel_height || area.width < 40 {
        f.render_widget(
            ratatui::widgets::Paragraph::new(format!(
                "Resize to at least 40 columns and {} rows to see all interfaces.",
                panel_height + 3
            )),
            area,
        );
        area.height = 0;
        return area;
    }
    area.height -= panel_height;
    let panel = Rect::new(area.x, area.bottom(), area.width, panel_height);
    let name_width = (0..rows.len())
        .map(|i| Line::from(label(state, i)).width() as u16)
        .max()
        .unwrap_or_default()
        .max(9)
        .min((panel.width / 3).max(9));
    let workers_width = 7;
    let rate_width = panel.width.saturating_sub(name_width + workers_width + 5) / 2;
    let bars = rate_width.saturating_sub(10) as usize;
    let max_down = rows.iter().filter_map(|r| r.download).fold(0., f64::max);
    let max_up = rows.iter().filter_map(|r| r.upload).fold(0., f64::max);
    let mut data = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        data.push(Row::new([
            Cell::from(label(state, index)),
            Cell::from(Line::from(row.workers.to_string()).right_aligned()),
            rate(row.download, max_down, bars, Color::Green),
            rate(row.upload, max_up, bars, Color::Cyan),
        ]));
    }
    let total_workers: usize = rows.iter().map(|row| row.workers).sum();
    data.push(
        Row::new([
            Cell::from("Combined"),
            Cell::from(Line::from(total_workers.to_string()).right_aligned()),
            rate(
                rows.iter().map(|r| r.download).sum(),
                max_down,
                0,
                Color::Green,
            ),
            rate(rows.iter().map(|r| r.upload).sum(), max_up, 0, Color::Cyan),
        ])
        .style(Style::default().bold()),
    );
    let header = Row::new([
        Line::from("Interface"),
        Line::from("Workers").right_aligned(),
        Line::from("Download").right_aligned(),
        Line::from("Upload").right_aligned(),
    ]);
    let title = format!("Interfaces ({}) | Average Mbps", rows.len());
    let table = Table::new(
        data,
        [
            Constraint::Length(name_width),
            Constraint::Length(workers_width),
            Constraint::Fill(1),
            Constraint::Fill(1),
        ],
    )
    .header(header)
    .block(Block::bordered().title(title));
    f.render_widget(table, panel);
    area
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::InterfaceRow;
    use ratatui::{backend::TestBackend, Terminal};

    fn render(state: &UiState, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| super::super::draw_dashboard(frame.area(), frame, state))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn both_layouts_show_per_interface_rates_and_combined_totals() {
        let mut state = UiState {
            interfaces: InterfaceRow::for_run(&["en9".into(), "en12".into()], 5),
            ..UiState::default()
        };
        state.interfaces[0].download = Some(400.0);
        state.interfaces[0].upload = Some(300.0);
        state.interfaces[1].download = Some(800.0);
        state.interfaces[1].upload = Some(150.0);
        for (width, height) in [(120, 48), (80, 21)] {
            let screen = render(&state, width, height);
            for (name, workers, down, up) in [
                ("en9", "3", "400.0", "300.0"),
                ("en12", "2", "800.0", "150.0"),
                ("Combined", "5", "1200.0", "450.0"),
            ] {
                let line = screen
                    .lines()
                    .find(|line| line.starts_with(&format!("│{name}")))
                    .unwrap();
                assert_eq!(line.split_whitespace().nth(1), Some(workers));
                assert!(line.contains(down) && line.contains(up));
            }
            assert!(screen.contains("Latency and packet loss probes: en9"));
        }

        let small = render(&state, 80, 6);
        assert!(small.contains("en12") && small.contains("Combined"));
        assert!(render(&state, 80, 5).contains("Resize"));

        state.info = "Upload failed on en12".into();
        UiState::push_log_line(
            &mut state.text_log,
            "Download failed on en9, en12".to_string(),
        );
        state.hide_network_info = true;
        let hidden = render(&state, 120, 48);
        assert!(hidden.contains("Link 1") && hidden.contains("Link 2"));
        assert!(!hidden.contains("en9") && !hidden.contains("en12"));
    }

    #[test]
    fn single_interface_keeps_the_original_dashboard_layout() {
        let mut state = UiState::default();
        state.network.interface_name = Some("en9".into());
        for height in [21, 48] {
            let before = render(&state, 120, height);
            state.interfaces = InterfaceRow::for_run(&["en9".into()], 5);
            assert_eq!(render(&state, 120, height), before);
            assert!(before.contains("Interface: en9"));
            assert!(!before.contains("Combined"));
        }
    }
}
