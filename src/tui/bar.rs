//! Horizontal bars drawn with Unicode block characters, shared by the
//! traceroute view and the dashboard's Test Activity panel.

use ratatui::symbols::block;

/// Render a horizontal bar for `value` on a `0..=max` scale.
///
/// `width` is the cell budget. Uses Unicode 1/8 block
/// characters for sub-cell granularity. Returns an empty string when `value`
/// is non-positive or `max` is non-positive; any positive value gets at least
/// the thinnest (1/8) glyph.
pub(super) fn horizontal_bar(value: f64, max: f64, width: usize) -> String {
    if value <= 0.0 || max <= 0.0 || width == 0 {
        return String::new();
    }
    let total_steps = (width as f64) * 8.0;
    let filled_steps = ((value / max) * total_steps).round() as usize;
    // At least one eighth: a positive value never renders as an empty bar.
    let filled_steps = filled_steps.clamp(1, width * 8);
    let full_cells = filled_steps / 8;
    let remainder = filled_steps % 8;
    // Indexed by eighths - 1.
    let partials = [
        block::ONE_EIGHTH,
        block::ONE_QUARTER,
        block::THREE_EIGHTHS,
        block::HALF,
        block::FIVE_EIGHTHS,
        block::THREE_QUARTERS,
        block::SEVEN_EIGHTHS,
    ];
    let mut out = block::FULL.repeat(full_cells);
    if remainder > 0 && full_cells < width {
        out.push_str(partials[remainder - 1]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_zero_value_is_empty() {
        assert_eq!(horizontal_bar(0.0, 100.0, 20), "");
    }

    #[test]
    fn bar_zero_max_is_empty() {
        assert_eq!(horizontal_bar(50.0, 0.0, 20), "");
    }

    #[test]
    fn bar_full_value_fills_width() {
        let bar = horizontal_bar(100.0, 100.0, 20);
        assert_eq!(bar.chars().count(), 20);
        assert!(bar.chars().all(|c| c == '\u{2588}'));
    }

    #[test]
    fn bar_half_value_is_half_width() {
        let bar = horizontal_bar(50.0, 100.0, 20);
        assert_eq!(bar.chars().count(), 10);
    }

    #[test]
    fn bar_clamps_overlarge_value_to_width() {
        let bar = horizontal_bar(500.0, 100.0, 20);
        assert_eq!(bar.chars().count(), 20);
    }

    #[test]
    fn bar_subcell_partial() {
        let bar = horizontal_bar(1.0, 16.0, 2);
        assert_eq!(bar.chars().count(), 1);
        assert_ne!(bar.chars().next(), Some('\u{2588}'));
    }

    #[test]
    fn bar_tiny_positive_value_shows_a_sliver() {
        // 1 on a 0..1000 scale rounds to zero eighths; it still gets the
        // thinnest glyph so a non-zero reading never looks like zero.
        assert_eq!(horizontal_bar(1.0, 1000.0, 4), "\u{258F}");
    }

    #[test]
    fn bar_uses_exact_partial_glyphs() {
        // 5/8 of one cell, and 1 full + 3/8 of two cells.
        assert_eq!(horizontal_bar(5.0, 8.0, 1), "\u{258B}");
        assert_eq!(horizontal_bar(11.0, 16.0, 2), "\u{2588}\u{258D}");
    }
}
