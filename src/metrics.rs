//! Live traffic metrics for the TUI dashboard: request counters, token usage
//! extracted from engine responses (OpenAI `usage` objects, JSON or SSE), and
//! the count of requests currently queued behind an engine switch.

use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const RING_LEN: usize = 120; // one sample per second, 2 minutes of history

pub struct Metrics {
    pub req_total: AtomicU64,
    pub req_ok: AtomicU64,
    pub req_err: AtomicU64,
    pub tok_in: AtomicU64,
    pub tok_out: AtomicU64,
    /// Threads waiting to acquire `switch_lock` (queued behind a switch/launch).
    pub queued_switch: AtomicU64,
    /// Requests started per second, newest last (updated by the TUI sampler).
    pub req_per_sec: Mutex<VecDeque<u64>>,
    /// Client-facing target of the most recently forwarded request.
    pub last_target: Mutex<String>,
}

impl Metrics {
    pub fn new() -> Metrics {
        Metrics {
            req_total: AtomicU64::new(0),
            req_ok: AtomicU64::new(0),
            req_err: AtomicU64::new(0),
            tok_in: AtomicU64::new(0),
            tok_out: AtomicU64::new(0),
            queued_switch: AtomicU64::new(0),
            req_per_sec: Mutex::new(VecDeque::with_capacity(RING_LEN)),
            last_target: Mutex::new(String::new()),
        }
    }

    pub fn note_request(&self, target: &str) {
        self.req_total.fetch_add(1, Ordering::Relaxed);
        *self.last_target.lock().unwrap() = target.to_string();
    }

    pub fn note_result(&self, ok: bool) {
        if ok {
            self.req_ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.req_err.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Push one per-second sample (delta of req_total), called by the TUI sampler.
    pub fn sample_per_sec(&self, delta: u64) {
        let mut ring = self.req_per_sec.lock().unwrap();
        if ring.len() >= RING_LEN {
            ring.pop_front();
        }
        ring.push_back(delta);
    }
}

/// Add the `usage.prompt_tokens` / `usage.completion_tokens` of one response JSON
/// to the counters (absent or non-numeric fields are ignored).
pub fn note_usage(m: &Metrics, v: &Value) {
    let Some(u) = v.get("usage") else { return };
    if let Some(p) = u.get("prompt_tokens").and_then(|x| x.as_u64()) {
        m.tok_in.fetch_add(p, Ordering::Relaxed);
    }
    if let Some(c) = u.get("completion_tokens").and_then(|x| x.as_u64()) {
        m.tok_out.fetch_add(c, Ordering::Relaxed);
    }
}

/// Scans an SSE byte stream for `data:` lines carrying a `usage` object
/// (emitted by engines when the request sets `stream_options.include_usage`).
/// Lines may split across network chunks, so incomplete lines stay buffered.
pub struct SseUsageScanner {
    pending: Vec<u8>,
}

impl SseUsageScanner {
    pub fn new() -> SseUsageScanner {
        SseUsageScanner { pending: Vec::new() }
    }

    pub fn feed(&mut self, chunk: &[u8], m: &Metrics) {
        if !chunk.is_empty() {
            self.pending.extend_from_slice(chunk);
        }
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_string();
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" || !data.contains("\"usage\"") {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                note_usage(m, &v);
            }
        }
        // Safety valve: a stream with no newlines must not grow the buffer forever.
        if self.pending.len() > 256 * 1024 {
            self.pending.clear();
        }
    }
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}
