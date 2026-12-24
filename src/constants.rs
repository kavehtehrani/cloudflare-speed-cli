//! Project-wide constants. Centralizes magic numbers so they are not
//! duplicated across modules.

use std::time::Duration;

/// Timeout for non-critical startup requests (/meta, /locations, /cdn-cgi/trace).
pub const META_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Overall timeout for each external IP probe request (`cf-meta-ip` lookup).
pub const EXTERNAL_IP_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-connection TCP connect timeout for the speed-test HTTP client. Kept
/// short so that when a family is pinned via `--ipv4-only` / `--ipv6-only` and
/// that family has no working route, connects fail fast instead of stalling on
/// the overall request timeout.
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Fraction of a throughput phase treated as ramp-up (TCP slow start / buffer
/// fill) and excluded from steady-state reporting and stability CV.
pub const STEADY_STATE_RAMP_FRACTION: f64 = 0.20;

/// Minimum ramp-up exclusion regardless of phase length.
pub const STEADY_STATE_MIN_RAMP: Duration = Duration::from_secs(1);

/// Poll cadence while a phase or worker waits for a pause to lift.
pub const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Backoff after a failed throughput request so an unreachable server does
/// not turn the workers into a hot loop.
pub const WORKER_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// Per-probe response deadline for the UDP loss probe.
pub const UDP_PROBE_TIMEOUT: Duration = Duration::from_millis(600);

/// Delay between UDP loss probes.
pub const UDP_PROBE_INTERVAL: Duration = Duration::from_millis(80);

/// STUN server the UDP loss probe sends binding requests to. This is
/// Cloudflare's dedicated STUN endpoint rather than its TURN relay
/// (turn.cloudflare.com): firewalls that block TURN relays, common on
/// corporate and coworking networks, usually still pass plain STUN, and the
/// probe only needs binding responses.
pub const UDP_PROBE_STUN_HOST: &str = "stun.cloudflare.com";

/// Standard STUN port (RFC 5389), also the default for `stun:` URLs without one.
pub const STUN_PORT: u16 = 3478;

/// Unanswered UDP probes, with no response received at all, after which the
/// probe stops and reports the target as unreachable instead of 100% loss.
pub const UDP_PROBE_UNREACHABLE_AFTER: u64 = 10;

/// Latency probes per family in the IPv4-vs-IPv6 comparison (median reported).
pub const IP_COMPARISON_LATENCY_PROBES: usize = 5;

/// Waveform-style bufferbloat thresholds: (max latency increase in ms, grade).
/// The first row whose threshold the measured value is <= to wins.
/// `f64::INFINITY` serves as the catch-all for F.
pub const BUFFERBLOAT_THRESHOLDS: &[(f64, &str)] = &[
    (5.0, "A+"),
    (30.0, "A"),
    (60.0, "B"),
    (200.0, "C"),
    (400.0, "D"),
    (f64::INFINITY, "F"),
];

/// Stability thresholds: (max coefficient of variation in percent, grade).
/// First matching row wins. Calibrated against typical observed CV ranges
/// (wired fiber ~2-4%, decent Wi-Fi ~8-15%, congested ~20%+).
pub const STABILITY_THRESHOLDS: &[(f64, &str)] = &[
    (5.0, "A"),
    (10.0, "B"),
    (20.0, "C"),
    (35.0, "D"),
    (f64::INFINITY, "F"),
];

/// Sentinel grade used in `ConnectionQuality` when one half (bufferbloat
/// or stability) cannot be computed but the other can. Single-character
/// hyphen, never the em dash.
pub const GRADE_UNAVAILABLE: &str = "-";

/// Minimum number of throughput samples required to compute a CV
/// (stddev of fewer than 3 samples is meaningless).
pub const MIN_STABILITY_SAMPLES: usize = 3;

/// Cadence at which the download/upload loops sample cumulative bytes and emit
/// a `ThroughputTick`. Also serves as the minimum steady-state window length:
/// a window shorter than one full interval carries too little signal to report.
pub const THROUGHPUT_SAMPLE_INTERVAL: Duration = Duration::from_millis(200);

/// Minimum number of additional history entries fetched per lazy-load request
/// when the History tab selection nears the end of the loaded window.
pub const HISTORY_LOAD_CHUNK_MIN: usize = 20;

/// Trigger history lazy-loading when the selection is within this many rows of
/// the end of the visible (filtered) list.
pub const HISTORY_LAZY_LOAD_THRESHOLD: usize = 10;

/// Rows PageUp/PageDown jump by in the History tab.
pub const HISTORY_PAGE_SIZE: usize = 20;

/// Width the "Download:" / "Upload:" labels are padded to, so values line up
/// in a column (summary lines and the dashboard's speed rows).
pub const THROUGHPUT_LABEL_WIDTH: usize = 10;

// Dashboard Test Activity panel layout (character cells). Speed rows read
// `label | speed text | speed bar | latency text | latency bar`; idle latency
// rows leave the speed columns blank so every latency bar shares one column
// and one cell budget. Gated on the
// `tui` feature because text-only builds never draw the panel.

/// Speed text column: fits "1234.56 Mbps".
#[cfg(feature = "tui")]
pub const ACTIVITY_MBPS_TEXT_WIDTH: usize = 12;
/// Latency text column on speed rows: fits "1234.5 ms" and "timeout".
#[cfg(feature = "tui")]
pub const ACTIVITY_LATENCY_TEXT_WIDTH: usize = 9;
/// Separator between columns.
#[cfg(feature = "tui")]
pub const ACTIVITY_COLUMN_GAP: &str = " ";
/// Narrowest bar worth drawing; below this the row falls back to plain text.
#[cfg(feature = "tui")]
pub const ACTIVITY_MIN_BAR_CELLS: usize = 4;
/// Share of a speed row's free width given to the speed bar; the latency bar
/// gets the rest.
#[cfg(feature = "tui")]
pub const ACTIVITY_SPEED_BAR_SHARE: f64 = 0.6;
