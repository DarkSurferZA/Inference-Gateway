//! Tiny timestamped logging helpers (UTC, no external time crate).
//!
//! Every line also goes into a small in-memory ring buffer; the TUI dashboard
//! renders that ring instead of printing lines when it is active.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn utc_string(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, hh, mm, ss)
}

pub fn timestamp() -> String {
    utc_string(unix_now())
}

/// True while the TUI owns the terminal: log lines then go only to the ring
/// buffer (printing would corrupt the dashboard).
static TUI_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_tui_active(on: bool) {
    TUI_ACTIVE.store(on, Ordering::Relaxed);
}

fn log_ring() -> &'static Mutex<VecDeque<String>> {
    static RING: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(200)))
}

/// Record one line; also print it unless the TUI owns the terminal.
pub fn record(line: String, to_stderr: bool) {
    {
        let ring = log_ring();
        let mut r = ring.lock().unwrap();
        if r.len() >= 200 {
            r.pop_front();
        }
        r.push_back(line.clone());
    }
    if !TUI_ACTIVE.load(Ordering::Relaxed) {
        if to_stderr {
            eprintln!("{}", line);
        } else {
            println!("{}", line);
        }
    }
}

/// The newest `n` recorded log lines, oldest first (for the TUI log panel).
pub fn tail(n: usize) -> Vec<String> {
    let ring = log_ring();
    let r = ring.lock().unwrap();
    let start = r.len().saturating_sub(n);
    r.iter().skip(start).cloned().collect()
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        $crate::log::record(
            format!("{} {}", $crate::log::timestamp(), format_args!($($arg)*)),
            false,
        );
    }};
}

#[macro_export]
macro_rules! warnlog {
    ($($arg:tt)*) => {{
        $crate::log::record(
            format!("{} WARN {}", $crate::log::timestamp(), format_args!($($arg)*)),
            true,
        );
    }};
}
