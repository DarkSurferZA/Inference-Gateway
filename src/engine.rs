//! Engine catalog (model discovery), routing resolution and process lifecycle.
//!
//! Every engine listens on its own port. The gateway discovers what is running by
//! probing those ports, drives Strata profiles through the `strata` CLI, and owns
//! the processes it starts (unload + terminate + start the next one). External
//! engines (e.g. the Unsloth Studio desktop app) are attached when already running and
//! launched on demand via their `start_command` when a request needs them; they stay
//! online during inference and are hot-switched by request without restarting. Leaving
//! one unloads its model via API and terminates its process; a launch that was only to
//! probe/list models is terminated again right after.

use crate::config::{Config, EngineMode, GenericEngineConfig};
use crate::error::GatewayError;
use crate::log::unix_now;
use crate::{log, warnlog};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineKind {
    Strata,
    Unsloth,
    Basalt,
}

impl EngineKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EngineKind::Strata => "strata",
            EngineKind::Unsloth => "unsloth",
            EngineKind::Basalt => "basalt",
        }
    }
}

impl EngineMode {
    pub fn allows(&self, kind: EngineKind) -> bool {
        match self {
            EngineMode::Dynamic => true,
            EngineMode::Strata => kind == EngineKind::Strata,
            EngineMode::Unsloth => kind == EngineKind::Unsloth,
            EngineMode::Basalt => kind == EngineKind::Basalt,
        }
    }
}

/// A routing destination: Strata profile name, or raw upstream model id for the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub engine: EngineKind,
    pub target: String,
}

#[derive(Debug, Clone)]
pub struct Active {
    pub engine: EngineKind,
    pub target: String,
    /// Actual model id reported by the engine (Strata `/v1/models`), used for model rewriting.
    pub live_model_id: Option<String>,
    #[allow(dead_code)]
    pub live_aliases: Vec<String>,
    /// True when this gateway spawned the process and holds its child handle.
    pub managed: bool,
    pub started_at: i64,
}

#[derive(Debug, Clone)]
pub struct Upstream {
    pub kind: EngineKind,
    pub base_url: String,
    pub api_key: String,
    /// Strata: profile name; others: raw upstream model id.
    pub target: String,
    pub live_model_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LiveModel {
    pub id: String,
    pub aliases: Vec<String>,
    pub alias_of: Option<String>,
    pub loaded: Option<bool>,
    pub context_length: Option<u64>,
    pub max_output: Option<u64>,
    pub owned_by: Option<String>,
    pub is_text: bool,
}

#[derive(Debug, Clone)]
pub struct ModelEntry {
    /// Canonical client-facing id, always `<engine>/<name>`.
    pub id: String,
    pub engine: EngineKind,
    /// Strata profile name, or raw upstream model id for the other engines.
    pub target: String,
    /// The raw name this entry represents (profile name, strata model name/alias, unsloth/basalt id).
    pub source_id: String,
    pub is_profile: bool,
    /// For Strata: primary model name of the profile (or parent profile id for model-name entries).
    pub root: Option<String>,
    pub status: String,
    pub context_length: Option<u64>,
    pub max_output: Option<u64>,
    pub owned_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedProfile {
    pub id: String,
    #[serde(default)]
    pub source_config: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Cache {
    #[serde(default)]
    pub strata_profiles: Vec<CachedProfile>,
    /// Raw Strata model id / alias -> profile name, learned from live `/v1/models` and source configs.
    #[serde(default)]
    pub strata_model_map: BTreeMap<String, String>,
    #[serde(default)]
    pub unsloth_models: Vec<String>,
    #[serde(default)]
    pub basalt_models: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StrataProfile {
    pub id: String,
    #[allow(dead_code)]
    pub source_config: Option<String>,
    pub model_name: Option<String>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub entries: Vec<ModelEntry>,
    pub strata_profiles: Vec<StrataProfile>,
    pub strata_live_profile: Option<String>,
    pub strata_live: Vec<LiveModel>,
    pub unsloth_live: Vec<LiveModel>,
    pub basalt_live: Vec<LiveModel>,
}

pub struct State {
    pub mode: EngineMode,
    pub active: Option<Active>,
    pub child: Option<Child>,
    pub catalog: Option<Catalog>,
    pub catalog_at: Option<Instant>,
    pub cache: Cache,
}

pub struct Gateway {
    pub cfg: Config,
    pub agent: ureq::Agent,
    pub probe_agent: ureq::Agent,
    pub started_at: i64,
    pub state: Mutex<State>,
    pub switch_lock: Mutex<()>,
    pub catalog_lock: Mutex<()>,
    /// Requests currently being forwarded/streamed to an engine. A switch drains this to 0
    /// (up to `catalog.switch_drain_timeout_seconds`) before stopping the running engine,
    /// so a live response/stream is never cut off by a switch.
    pub serving: Mutex<usize>,
    pub serving_cv: Condvar,
    /// Live traffic counters for the TUI dashboard.
    pub metrics: crate::metrics::Metrics,
}

impl Gateway {
    pub fn new(cfg: Config) -> Result<Gateway, String> {
        let read_timeout = cfg
            .server
            .request_timeout_seconds
            .max(cfg.engines.strata.unload_timeout_seconds)
            .max(cfg.engines.unsloth.unload_timeout_seconds)
            .max(cfg.engines.basalt.unload_timeout_seconds)
            + 30;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(cfg.server.connect_timeout_seconds.max(1)))
            .timeout_read(Duration::from_secs(read_timeout))
            .timeout_write(Duration::from_secs(30))
            .redirects(0)
            .build();
        let probe_agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(1000))
            .timeout_read(Duration::from_secs(cfg.catalog.probe_timeout_seconds.max(1)))
            .timeout_write(Duration::from_millis(1000))
            .redirects(0)
            .build();
        let mode = EngineMode::parse(&cfg.server.engine).unwrap_or(EngineMode::Dynamic);
        let cache = load_cache(&cfg);
        Ok(Gateway {
            cfg,
            agent,
            probe_agent,
            started_at: unix_now(),
            state: Mutex::new(State {
                mode,
                active: None,
                child: None,
                catalog: None,
                catalog_at: None,
                cache,
            }),
            switch_lock: Mutex::new(()),
            catalog_lock: Mutex::new(()),
            serving: Mutex::new(0),
            serving_cv: Condvar::new(),
            metrics: crate::metrics::Metrics::new(),
        })
    }

    pub fn mode(&self) -> EngineMode {
        self.state.lock().unwrap().mode
    }

    pub fn active(&self) -> Option<Active> {
        self.state.lock().unwrap().active.clone()
    }
}

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------

pub fn join_url(base: &str, path: &str) -> String {
    let b = base.trim_end_matches('/');
    if path.is_empty() {
        b.to_string()
    } else if path.starts_with('/') {
        format!("{}{}", b, path)
    } else {
        format!("{}/{}", b, path)
    }
}

pub fn port_of_url(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = hostport.strip_prefix('[') {
        let end = stripped.find(']')?;
        let after = &stripped[end + 1..];
        return match after.strip_prefix(':') {
            Some(p) => p.parse().ok(),
            None => Some(80),
        };
    }
    match hostport.rsplit_once(':') {
        Some((_, p)) => p.parse().ok(),
        None => Some(80),
    }
}

pub fn substitute(argv: &[String], pairs: &[(&str, &str)]) -> Vec<String> {
    argv.iter()
        .map(|a| {
            let mut s = a.clone();
            for (k, v) in pairs {
                s = s.replace(&format!("{{{}}}", k), v);
            }
            s
        })
        .collect()
}

fn merge_ids(existing: &[String], add: &[String]) -> Vec<String> {
    let mut out = existing.to_vec();
    for a in add {
        let a = a.trim();
        if !a.is_empty() && !out.iter().any(|x| x == a) {
            out.push(a.to_string());
        }
    }
    out
}

/// Client-facing model id: `<engine>-<name>` (e.g. `strata-qwen4-35b`, `unsloth-qwen4-35b-a3b`).
/// A hyphen is used instead of `/` so agents and OpenAI-compatible clients that split or reject
/// slashes in model ids treat it as one opaque id.
pub fn model_id(kind: EngineKind, name: &str) -> String {
    format!("{}-{}", kind.as_str(), name)
}

/// Strip this engine's prefix from a raw name: `<engine>-` (canonical) or legacy `<engine>/`.
fn strip_engine_prefix<'a>(raw: &'a str, kind: EngineKind) -> &'a str {
    for sep in ['-', '/'] {
        let prefix = format!("{}{}", kind.as_str(), sep);
        if raw.len() > prefix.len() && raw[..prefix.len()].eq_ignore_ascii_case(&prefix) {
            return &raw[prefix.len()..];
        }
    }
    raw
}

/// Split the legacy `<engine>/<name>` form into engine + name.
fn split_legacy_prefix(req: &str) -> Option<(EngineKind, &str)> {
    for kind in [EngineKind::Strata, EngineKind::Unsloth, EngineKind::Basalt] {
        let prefix = format!("{}/", kind.as_str());
        if req.len() > prefix.len() && req[..prefix.len()].eq_ignore_ascii_case(&prefix) {
            return Some((kind, &req[prefix.len()..]));
        }
    }
    None
}

pub fn engine_conn(cfg: &Config, kind: EngineKind) -> (String, String, String) {
    match kind {
        EngineKind::Strata => (
            cfg.engines.strata.base_url.clone(),
            cfg.engines.strata.api_key.clone(),
            cfg.engines.strata.models_path.clone(),
        ),
        _ => {
            let g = cfg.generic_cfg(kind);
            (g.base_url.clone(), g.api_key.clone(), g.models_path.clone())
        }
    }
}

pub fn engine_label(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Strata => "Strata",
        EngineKind::Unsloth => "Unsloth Studio",
        EngineKind::Basalt => "Basalt",
    }
}

/// True when this engine runs outside the gateway (attach only, hot-switch by request).
pub fn engine_is_external(cfg: &Config, kind: EngineKind) -> bool {
    match kind {
        EngineKind::Strata => false,
        _ => cfg.generic_cfg(kind).external,
    }
}

pub fn engine_enabled(cfg: &Config, kind: EngineKind) -> bool {
    match kind {
        EngineKind::Strata => cfg.engines.strata.enabled,
        _ => cfg.generic_cfg(kind).enabled,
    }
}

fn auth_failed(kind: EngineKind, code: u16) -> GatewayError {
    GatewayError::new(
        502,
        "upstream_auth_failed",
        format!(
            "{} rejected the gateway's API key (HTTP {}); check engines.{}.api_key in the config",
            kind.as_str(),
            code,
            kind.as_str()
        ),
    )
}

// ---------------------------------------------------------------------------
// cache persistence
// ---------------------------------------------------------------------------

fn load_cache(cfg: &Config) -> Cache {
    let path = cfg.cache_path();
    match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            warnlog!("ignoring unreadable cache {}: {}", path.display(), e);
            Cache::default()
        }),
        Err(_) => Cache::default(),
    }
}

fn save_cache(gw: &Gateway, cache: &Cache) {
    let path = gw.cfg.cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let data = match serde_json::to_vec_pretty(cache) {
        Ok(d) => d,
        Err(_) => return,
    };
    let mut tmp_os = path.clone().into_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    if std::fs::write(&tmp, &data).is_ok() {
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            if let Err(e) = std::fs::rename(&tmp, &path) {
                warnlog!("could not save cache {}: {}", path.display(), e);
            }
        }
    } else {
        warnlog!("could not write cache {}", tmp.display());
    }
}

// ---------------------------------------------------------------------------
// command execution and process management
// ---------------------------------------------------------------------------

fn spawn_reader_thread<R: Read + Send + 'static>(reader: Option<R>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut r) = reader {
            let _ = r.read_to_string(&mut s);
        }
        s
    })
}

fn build_command(
    program: &OsStr,
    args: &[String],
    out: Stdio,
    err: Stdio,
    #[allow(unused_variables)] visible_windows: bool,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if !visible_windows {
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
    }
    cmd
}

/// Run a command, capture stdout/stderr, with a timeout. On Windows a missing
/// `.exe` falls back to `cmd /C` so `.cmd` shims such as `strata.cmd` work.
pub fn run_command_capture(argv: &[String], timeout: Duration) -> Result<(i32, String, String), String> {
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Err("empty command".into());
    }
    let mut cmd = build_command(OsStr::new(&argv[0]), &argv[1..], Stdio::piped(), Stdio::piped(), false);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(windows)]
            {
                let mut args = vec!["/C".to_string(), argv[0].clone()];
                args.extend_from_slice(&argv[1..]);
                let mut c2 = build_command(OsStr::new("cmd"), &args, Stdio::piped(), Stdio::piped(), false);
                c2.spawn()
                    .map_err(|e2| format!("cannot start `{}`: {} (fallback cmd /C: {})", argv[0], e, e2))?
            }
            #[cfg(not(windows))]
            {
                return Err(format!("cannot start `{}`: {} (is it on PATH?)", argv[0], e));
            }
        }
        Err(e) => return Err(format!("cannot start `{}`: {}", argv[0], e)),
    };
    let t_out = spawn_reader_thread(child.stdout.take());
    let t_err = spawn_reader_thread(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(format!("waiting for `{}` failed: {}", argv[0], e)),
        }
    };
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    if timed_out {
        return Err(format!(
            "`{}` timed out after {}s",
            argv[0],
            timeout.as_secs()
        ));
    }
    Ok((status.and_then(|s| s.code()).unwrap_or(-1), out, err))
}

fn spawn_with_log(
    program: &OsStr,
    args: &[String],
    log_path: &Path,
    envs: &[(String, String)],
    visible_windows: bool,
) -> std::io::Result<Child> {
    let out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path)?;
    let err = out.try_clone()?;
    let mut cmd = build_command(program, args, Stdio::from(out), Stdio::from(err), visible_windows);
    if !envs.is_empty() {
        cmd.envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    cmd.spawn()
}

/// Spawn a long-running engine process with stdout/stderr going to `log_path`.
/// When `visible_windows` is true (Windows only), the process keeps its console window
/// so you can see the engine's status output and resource graphs.
pub fn spawn_logged(
    argv: &[String],
    log_path: &Path,
    envs: &[(String, String)],
    visible_windows: bool,
) -> Result<Child, String> {
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Err("start_command is empty".into());
    }
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match spawn_with_log(OsStr::new(&argv[0]), &argv[1..], log_path, envs, visible_windows) {
        Ok(c) => Ok(c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(windows)]
            {
                let mut args = vec!["/C".to_string(), argv[0].clone()];
                args.extend_from_slice(&argv[1..]);
                spawn_with_log(OsStr::new("cmd"), &args, log_path, envs, visible_windows)
                    .map_err(|e2| {
                        format!(
                            "cannot start `{}`: {} (fallback cmd /C: {}). Is it on PATH?",
                            argv[0], e, e2
                        )
                    })
            }
            #[cfg(not(windows))]
            {
                Err(format!(
                    "cannot start `{}`: {}. Is it installed and on PATH?",
                    argv[0], e
                ))
            }
        }
        Err(e) => Err(format!("cannot start `{}`: {} (log: {})", argv[0], e, log_path.display())),
    }
}

/// Terminate a child process we own. Unix: SIGTERM, wait, then SIGKILL.
/// Windows: taskkill /T /F (kills the process tree, e.g. cmd shim + python + engine).
pub fn terminate_child(child: &mut Child, timeout: Duration) -> String {
    match child.try_wait() {
        Ok(Some(st)) => return format!("already exited ({})", st),
        Err(_) => {}
        Ok(None) => {}
    }
    let pid = child.id();
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return format!("exited after SIGTERM ({})", st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        "killed after stop timeout".to_string()
    }
    #[cfg(windows)]
    {
        let _ = timeout;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return format!("terminated ({})", st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        "killed".to_string()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = timeout;
        let _ = child.kill();
        let _ = child.wait();
        "killed".to_string()
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(target_os = "linux")]
fn parse_pid_kv(line: &str) -> Option<u32> {
    let idx = line.find("pid=")?;
    let rest = &line[idx + 4..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Best-effort lookup of the process listening on a local TCP port.
pub fn find_pid_on_port(port: u16) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = Command::new("ss")
            .args(["-ltnpH", &format!("sport = :{}", port)])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    if let Some(pid) = parse_pid_kv(line) {
                        return Some(pid);
                    }
                }
            }
        }
        if let Ok(out) = Command::new("lsof")
            .args(["-t", &format!("-iTCP:{}", port), "-sTCP:LISTEN"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    if let Ok(pid) = line.trim().parse::<u32>() {
                        return Some(pid);
                    }
                }
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let out = Command::new("netstat").args(["-ano"]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let suffix = format!(":{}", port);
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 5
                && cols[0].eq_ignore_ascii_case("TCP")
                && cols[3].eq_ignore_ascii_case("LISTENING")
                && cols[1].ends_with(&suffix)
            {
                if let Ok(pid) = cols[4].parse::<u32>() {
                    return Some(pid);
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = port;
        None
    }
}

/// Stop an engine process the gateway did not spawn by finding the PID on its port.
pub fn kill_pid_by_port(port: u16, label: &str) -> bool {
    let Some(pid) = find_pid_on_port(port) else {
        return false;
    };
    log!("stopping {} process on port {} (pid {})", label, port, pid);
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && process_alive(pid) {
            thread::sleep(Duration::from_millis(100));
        }
        if process_alive(pid) {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
            thread::sleep(Duration::from_millis(300));
        }
        true
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        thread::sleep(Duration::from_millis(600));
        true
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

pub fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(data) = std::fs::read(path) else {
        return String::new();
    };
    let start = data.len().saturating_sub(max_bytes);
    String::from_utf8_lossy(&data[start..]).trim().to_string()
}

// ---------------------------------------------------------------------------
// model list parsing and probing
// ---------------------------------------------------------------------------

pub fn parse_live_models(v: &Value) -> Vec<LiveModel> {
    let arr = v
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| v.get("models").and_then(|d| d.as_array()))
        .or_else(|| v.as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => out.push(LiveModel {
                id: s.trim().to_string(),
                is_text: true,
                ..Default::default()
            }),
            Value::Object(_) => {
                let Some(id) = item
                    .get("id")
                    .and_then(|x| x.as_str())
                    .or_else(|| item.get("name").and_then(|x| x.as_str()))
                else {
                    continue;
                };
                let mut lm = LiveModel {
                    id: id.trim().to_string(),
                    is_text: true,
                    ..Default::default()
                };
                lm.loaded = item.get("loaded").and_then(|x| x.as_bool());
                match item.get("status") {
                    Some(Value::String(s)) => {
                        if lm.loaded.is_none() {
                            lm.loaded = Some(s.eq_ignore_ascii_case("loaded"));
                        }
                    }
                    Some(Value::Object(o)) => {
                        if let Some(s) = o.get("value").and_then(|x| x.as_str()) {
                            if lm.loaded.is_none() {
                                lm.loaded = Some(s.eq_ignore_ascii_case("loaded"));
                            }
                        }
                    }
                    _ => {}
                }
                lm.aliases = item
                    .get("aliases")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                lm.alias_of = item
                    .get("alias_of")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                lm.context_length = item
                    .get("context_length")
                    .and_then(|x| x.as_u64())
                    .or_else(|| item.get("max_model_len").and_then(|x| x.as_u64()))
                    .or_else(|| item.get("max_context_length").and_then(|x| x.as_u64()));
                lm.max_output = item
                    .get("limit")
                    .and_then(|l| l.get("output"))
                    .and_then(|x| x.as_u64())
                    .or_else(|| {
                        item.get("meta")
                            .and_then(|m| m.get("llamaswap"))
                            .and_then(|m| m.get("max_output_tokens"))
                            .and_then(|x| x.as_u64())
                    });
                lm.owned_by = item
                    .get("owned_by")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                if let Some(mods) = item
                    .get("architecture")
                    .and_then(|a| a.get("output_modalities"))
                    .and_then(|m| m.as_array())
                {
                    lm.is_text = mods.is_empty() || mods.iter().any(|m| m.as_str() == Some("text"));
                }
                out.push(lm);
            }
            _ => {}
        }
    }
    out
}

fn text_live_summary(live: &[LiveModel]) -> (Option<String>, Vec<String>) {
    let primary = live
        .iter()
        .find(|m| m.is_text && m.alias_of.is_none())
        .or_else(|| live.iter().find(|m| m.is_text));
    let Some(p) = primary else {
        return (None, Vec::new());
    };
    let mut aliases: Vec<String> = Vec::new();
    for a in &p.aliases {
        if a != &p.id && !aliases.contains(a) {
            aliases.push(a.clone());
        }
    }
    for m in live.iter().filter(|m| m.is_text) {
        if m.id != p.id
            && (m.alias_of.is_some() || p.aliases.iter().any(|a| a == &m.id))
            && !aliases.contains(&m.id)
        {
            aliases.push(m.id.clone());
        }
    }
    (Some(p.id.clone()), aliases)
}

/// GET the engine's model list using the short-timeout probe agent.
pub fn probe_models(gw: &Gateway, kind: EngineKind) -> Result<Vec<LiveModel>, GatewayError> {
    let (base, key, path) = engine_conn(&gw.cfg, kind);
    let url = join_url(&base, &path);
    let mut req = gw.probe_agent.get(&url);
    if !key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", key));
    }
    match req.call() {
        Ok(resp) => {
            let mut s = String::new();
            let _ = resp
                .into_reader()
                .take(8 * 1024 * 1024)
                .read_to_string(&mut s);
            let v: Value = serde_json::from_str(&s).map_err(|e| {
                GatewayError::new(
                    502,
                    "bad_upstream_response",
                    format!("{} {} did not return JSON: {}", kind.as_str(), url, e),
                )
            })?;
            Ok(parse_live_models(&v))
        }
        Err(ureq::Error::Status(code, _)) => {
            if code == 401 || code == 403 {
                Err(auth_failed(kind, code))
            } else {
                Err(GatewayError::new(
                    502,
                    "upstream_error",
                    format!("{} at {} returned HTTP {}", kind.as_str(), url, code),
                ))
            }
        }
        Err(ureq::Error::Transport(t)) => Err(GatewayError::new(
            502,
            "upstream_unreachable",
            format!("{} at {} is not reachable: {}", kind.as_str(), url, t),
        )),
    }
}

// ---------------------------------------------------------------------------
// Strata discovery
// ---------------------------------------------------------------------------

const FAMILY_MODEL_NAMES: &[(&str, &str)] = &[
    ("qwen4exp", "qwen3.8-flash-next"),
    ("qwen35moe", "qwen3.6-35b-a3b"),
    ("hy4-flash", "hy4-flash"),
    ("hy_v4_flash", "hy4-flash"),
    ("qwen4exp_q4_lite", "qwen4-35b-a3b"),
    ("nemochonk", "nemochonk-nano-95b-a7b"),
    ("muse-glimmer", "muse-glimmer"),
    ("deepseek41", "deepseek-v4.1-flash-1214"),
];

fn predicted_model_name(cfg: &Value) -> Option<String> {
    if let Some(s) = cfg.get("model_name").and_then(|v| v.as_str()) {
        let s = s.trim();
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    let arch = cfg
        .get("arch")
        .and_then(|v| v.as_str())
        .unwrap_or("qwen4exp");
    Some(
        FAMILY_MODEL_NAMES
            .iter()
            .find(|(k, _)| *k == arch)
            .map(|(_, v)| v.to_string())
            .unwrap_or_else(|| "qwen3.8-flash-next".to_string()),
    )
}

fn read_strata_source(cfg: &Config, cp: &CachedProfile) -> (Option<String>, Vec<String>) {
    let Some(src) = &cp.source_config else {
        return (None, Vec::new());
    };
    let path = cfg.resolve_path(src);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (None, Vec::new());
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return (None, Vec::new());
    };
    let model_name = predicted_model_name(&v);
    // Strata run configs store `aliases` as a comma-separated string ("names" kind),
    // but accept a JSON array too.
    let aliases: Vec<String> = match v.get("aliases") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    (model_name, aliases)
}

fn parse_profile_list(v: &Value) -> Result<Vec<CachedProfile>, String> {
    if let Some(ok) = v.get("ok").and_then(|x| x.as_bool()) {
        if !ok {
            let msg = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("strata reported ok=false");
            return Err(msg.to_string());
        }
    }
    let arr = v
        .get("profiles")
        .and_then(|p| p.as_array())
        .or_else(|| v.as_array());
    let Some(arr) = arr else {
        return Err("response has no `profiles` array".into());
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                let id = s.trim();
                if !id.is_empty() {
                    out.push(CachedProfile {
                        id: id.to_string(),
                        source_config: None,
                    });
                }
            }
            Value::Object(_) => {
                let id = item
                    .get("id")
                    .and_then(|x| x.as_str())
                    .or_else(|| item.get("name").and_then(|x| x.as_str()));
                let Some(id) = id.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let source_config = item
                    .get("source_config")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                out.push(CachedProfile {
                    id: id.to_string(),
                    source_config,
                });
            }
            _ => {}
        }
    }
    Ok(out)
}

fn extract_json(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Some(v);
    }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&text[start..=end]).ok()
}

fn fetch_strata_profiles(gw: &Gateway) -> Result<Vec<CachedProfile>, String> {
    let sc = &gw.cfg.engines.strata;
    if !sc.profiles.is_empty() {
        return Ok(sc
            .profiles
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(|p| CachedProfile {
                id: p.to_string(),
                source_config: None,
            })
            .collect());
    }
    if sc.profiles_command.is_empty() {
        return Err("engines.strata.profiles_command is empty and profiles is empty".into());
    }
    let (code, out, err) = run_command_capture(&sc.profiles_command, Duration::from_secs(20))?;
    let v = extract_json(&out)
        .ok_or_else(|| format!("profiles_command output is not JSON (exit {}): {}", code, first_line(&out, &err)))?;
    let profiles = parse_profile_list(&v).map_err(|e| format!("profiles_command failed: {}", e))?;
    if code != 0 {
        return Err(format!(
            "profiles_command exited with {}: {}",
            code,
            first_line(&out, &err)
        ));
    }
    Ok(profiles)
}

fn first_line(out: &str, err: &str) -> String {
    let s = if err.trim().is_empty() { out } else { err };
    let line = s.lines().map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("");
    if line.len() > 300 {
        format!("{}...", &line[..300])
    } else {
        line.to_string()
    }
}

fn parse_model_ids_from_value(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.trim().to_string()],
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Value::Object(_) => parse_live_models(v).into_iter().map(|m| m.id).collect(),
        _ => Vec::new(),
    }
}

fn discover_models_command(argv: &[String]) -> Vec<String> {
    if argv.is_empty() {
        return Vec::new();
    }
    match run_command_capture(argv, Duration::from_secs(20)) {
        Ok((_, out, _)) => match extract_json(&out) {
            Some(v) => parse_model_ids_from_value(&v),
            None => out
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
        },
        Err(e) => {
            warnlog!("models_command failed: {}", e);
            Vec::new()
        }
    }
}

/// Work out which profile a running Strata is serving from its `/v1/models` output.
/// Pure function of the live models, the known profiles and the cache: never takes
/// `catalog_lock` (it is also called from inside catalog building).
fn identify_live_strata_profile(
    live: &[LiveModel],
    profiles: &[StrataProfile],
    cache: &Cache,
) -> Option<String> {
    let text: Vec<&LiveModel> = live.iter().filter(|m| m.is_text).collect();
    if text.is_empty() {
        return None;
    }
    let raw_ids: Vec<String> = text
        .iter()
        .flat_map(|m| {
            let mut v = vec![m.id.clone()];
            v.extend(m.aliases.iter().cloned());
            v
        })
        .filter(|s| !s.is_empty())
        .collect();
    // 1. learned mapping (live /v1/models from previous runs, source configs)
    for id in &raw_ids {
        if let Some(p) = cache.strata_model_map.get(id) {
            if profiles.is_empty() || profiles.iter().any(|x| &x.id == p) {
                return Some(p.clone());
            }
        }
    }
    // 2. predicted names from the run configs
    let mut hits: Vec<String> = Vec::new();
    for p in profiles {
        let mut names: Vec<String> = Vec::new();
        if let Some(m) = &p.model_name {
            names.push(m.clone());
        }
        names.extend(p.aliases.iter().cloned());
        if raw_ids
            .iter()
            .any(|r| names.iter().any(|n| n.eq_ignore_ascii_case(r)))
        {
            hits.push(p.id.clone());
        }
    }
    hits.sort();
    hits.dedup();
    hits.into_iter().next()
}

// ---------------------------------------------------------------------------
// catalog building
// ---------------------------------------------------------------------------

pub fn get_catalog(gw: &Arc<Gateway>, force: bool) -> Catalog {
    let _guard = gw.catalog_lock.lock().unwrap();
    {
        let st = gw.state.lock().unwrap();
        if !force {
            if let Some(cat) = &st.catalog {
                let ttl = Duration::from_secs(gw.cfg.catalog.ttl_seconds);
                if !ttl.is_zero() && st.catalog_at.map(|t| t.elapsed() < ttl).unwrap_or(false) {
                    return cat.clone();
                }
            }
        }
    }
    let cat = build_catalog(gw);
    {
        let mut st = gw.state.lock().unwrap();
        st.catalog = Some(cat.clone());
        st.catalog_at = Some(Instant::now());
    }
    cat
}

fn build_catalog(gw: &Arc<Gateway>) -> Catalog {
    let cfg = &gw.cfg;
    let (mut cache, active) = {
        let st = gw.state.lock().unwrap();
        (st.cache.clone(), st.active.clone())
    };
    let mut cat = Catalog::default();
    let mut entries: Vec<ModelEntry> = Vec::new();

    // ---------------- Strata ----------------
    if cfg.engines.strata.enabled {
        let profiles_res = fetch_strata_profiles(gw);
        let cached: Vec<CachedProfile> = match profiles_res {
            Ok(p) => {
                cache.strata_profiles = p.clone();
                p
            }
            Err(e) => {
                warnlog!(
                    "could not list strata profiles: {} (using {} cached profiles)",
                    e,
                    cache.strata_profiles.len()
                );
                cache.strata_profiles.clone()
            }
        };
        let mut profiles: Vec<StrataProfile> = cached
            .iter()
            .map(|cp| {
                let (model_name, aliases) = read_strata_source(cfg, cp);
                StrataProfile {
                    id: cp.id.clone(),
                    source_config: cp.source_config.clone(),
                    model_name,
                    aliases,
                }
            })
            .collect();
        profiles.sort_by(|a, b| a.id.cmp(&b.id));
        cat.strata_profiles = profiles.clone();

        // live probe (fails quietly when Strata is not running)
        if let Ok(live) = probe_models(gw, EngineKind::Strata) {
            cat.strata_live = live.clone();
            let mut live_profile: Option<String> = match &active {
                Some(a) if a.engine == EngineKind::Strata && !a.target.is_empty() => {
                    Some(a.target.clone())
                }
                _ => None,
            };
            if live_profile.is_none() {
                // learned map first
                for lm in live.iter().filter(|m| m.is_text) {
                    if let Some(p) = cache.strata_model_map.get(&lm.id) {
                        if profiles.iter().any(|x| &x.id == p) {
                            live_profile = Some(p.clone());
                            break;
                        }
                    }
                }
            }
            if live_profile.is_none() {
                live_profile = identify_live_strata_profile(&live, &profiles, &cache);
            }
            if let Some(p) = &live_profile {
                for lm in live.iter().filter(|m| m.is_text) {
                    let mut names = vec![lm.id.clone()];
                    names.extend(lm.aliases.iter().cloned());
                    for n in names {
                        if !n.is_empty() {
                            cache.strata_model_map.insert(n, p.clone());
                        }
                    }
                }
            }
            cat.strata_live_profile = live_profile;
        }

        // 1. profile entries (sorted, live profile first for display)
        let mut ordered: Vec<&StrataProfile> = profiles.iter().collect();
        ordered.sort_by_key(|p| {
            (
                cat.strata_live_profile.as_deref() != Some(p.id.as_str()),
                p.id.clone(),
            )
        });
        let mut seen_ids: HashSet<String> = HashSet::new();
        for p in &ordered {
            let canonical = model_id(EngineKind::Strata, &p.id);
            let is_live = cat.strata_live_profile.as_deref() == Some(p.id.as_str());
            let live_model = if is_live {
                cat.strata_live
                    .iter()
                    .find(|m| m.is_text && m.alias_of.is_none())
                    .or_else(|| cat.strata_live.iter().find(|m| m.is_text))
            } else {
                None
            };
            let root_model = live_model
                .map(|m| m.id.clone())
                .or_else(|| p.model_name.clone());
            seen_ids.insert(canonical.to_ascii_lowercase());
            entries.push(ModelEntry {
                id: canonical,
                engine: EngineKind::Strata,
                target: p.id.clone(),
                source_id: p.id.clone(),
                is_profile: true,
                root: root_model,
                status: if is_live { "loaded" } else { "unloaded" }.into(),
                context_length: live_model.and_then(|m| m.context_length),
                max_output: live_model.and_then(|m| m.max_output),
                owned_by: "strata".into(),
            });
        }

        // 2. model-name / alias entries pointing at their profile
        let mut claimed: HashSet<String> = HashSet::new();
        for p in &ordered {
            let is_live = cat.strata_live_profile.as_deref() == Some(p.id.as_str());
            let mut candidates: Vec<String> = Vec::new();
            if is_live {
                if let Some(lm) = cat
                    .strata_live
                    .iter()
                    .find(|m| m.is_text && m.alias_of.is_none())
                    .or_else(|| cat.strata_live.iter().find(|m| m.is_text))
                {
                    candidates.push(lm.id.clone());
                    for a in &lm.aliases {
                        candidates.push(a.clone());
                    }
                }
            }
            if let Some(m) = &p.model_name {
                candidates.push(m.clone());
            }
            candidates.extend(p.aliases.iter().cloned());
            for (k, v) in cache.strata_model_map.iter() {
                if v == &p.id {
                    candidates.push(k.clone());
                }
            }
            for raw in candidates {
                let raw = raw.trim().to_string();
                if raw.is_empty() {
                    continue;
                }
                let lower = raw.to_ascii_lowercase();
                let canonical = model_id(EngineKind::Strata, &raw);
                if seen_ids.contains(&canonical.to_ascii_lowercase()) || claimed.contains(&lower) {
                    continue;
                }
                claimed.insert(lower);
                let live_model = if is_live {
                    cat.strata_live
                        .iter()
                        .find(|m| m.is_text && m.alias_of.is_none())
                        .or_else(|| cat.strata_live.iter().find(|m| m.is_text))
                } else {
                    None
                };
                entries.push(ModelEntry {
                    id: canonical,
                    engine: EngineKind::Strata,
                    target: p.id.clone(),
                    source_id: raw,
                    is_profile: false,
                    root: Some(model_id(EngineKind::Strata, &p.id)),
                    status: if is_live { "loaded" } else { "unloaded" }.into(),
                    context_length: live_model.and_then(|m| m.context_length),
                    max_output: live_model.and_then(|m| m.max_output),
                    owned_by: "strata".into(),
                });
            }
        }
    }

    // ---------------- Unsloth ----------------
    if cfg.engines.unsloth.enabled {
        let ecfg = &cfg.engines.unsloth;
        let mut raws: Vec<String> = Vec::new();
        for m in &ecfg.models {
            raws = merge_ids(&raws, std::slice::from_ref(m));
        }
        let live_res = probe_models(gw, EngineKind::Unsloth);
        match &live_res {
            Ok(live) => {
                cat.unsloth_live = live.clone();
                let ids: Vec<String> = live
                    .iter()
                    .filter(|m| m.is_text)
                    .map(|m| m.id.clone())
                    .collect();
                cache.unsloth_models = merge_ids(&cache.unsloth_models, &ids);
                raws = merge_ids(&raws, &ids);
                raws = merge_ids(&raws, &cache.unsloth_models);
            }
            Err(e) => {
                if e.code == "upstream_auth_failed" {
                    warnlog!("{}", e.message);
                }
                raws = merge_ids(&raws, &cache.unsloth_models);
                let found = discover_models_command(&ecfg.models_command);
                if !found.is_empty() {
                    cache.unsloth_models = merge_ids(&cache.unsloth_models, &found);
                    raws = merge_ids(&raws, &found);
                }
            }
        }
        add_generic_entries(cfg, EngineKind::Unsloth, &cat.unsloth_live, &raws, &mut entries);
    }

    // ---------------- Basalt ----------------
    if cfg.engines.basalt.enabled {
        let ecfg = &cfg.engines.basalt;
        let mut raws: Vec<String> = Vec::new();
        for m in &ecfg.models {
            raws = merge_ids(&raws, std::slice::from_ref(m));
        }
        let live_res = probe_models(gw, EngineKind::Basalt);
        match &live_res {
            Ok(live) => {
                cat.basalt_live = live.clone();
                let ids: Vec<String> = live
                    .iter()
                    .filter(|m| m.is_text)
                    .map(|m| m.id.clone())
                    .collect();
                cache.basalt_models = merge_ids(&cache.basalt_models, &ids);
                raws = merge_ids(&raws, &ids);
                raws = merge_ids(&raws, &cache.basalt_models);
            }
            Err(e) => {
                if e.code == "upstream_auth_failed" {
                    warnlog!("{}", e.message);
                }
                raws = merge_ids(&raws, &cache.basalt_models);
                let found = discover_models_command(&ecfg.models_command);
                if !found.is_empty() {
                    cache.basalt_models = merge_ids(&cache.basalt_models, &found);
                    raws = merge_ids(&raws, &found);
                }
            }
        }
        add_generic_entries(cfg, EngineKind::Basalt, &cat.basalt_live, &raws, &mut entries);
    }

    cat.entries = entries;

    {
        let mut st = gw.state.lock().unwrap();
        st.cache = cache.clone();
    }
    save_cache(gw, &cache);
    cat
}

fn add_generic_entries(
    cfg: &Config,
    kind: EngineKind,
    live: &[LiveModel],
    raws: &[String],
    entries: &mut Vec<ModelEntry>,
) {
    let _ = cfg;
    let mut seen: HashSet<String> = entries
        .iter()
        .map(|e| e.id.to_ascii_lowercase())
        .collect();
    for raw in raws {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let stripped = strip_engine_prefix(raw, kind);
        if stripped.is_empty() {
            continue;
        }
        let canonical = model_id(kind, stripped);
        if !seen.insert(canonical.to_ascii_lowercase()) {
            continue;
        }
        let lm = live
            .iter()
            .find(|m| m.id == raw || m.id.eq_ignore_ascii_case(raw));
        // A model reported by a running engine is serving traffic unless the engine
        // explicitly marks it unloaded; configured-but-not-running models are "configured".
        let status = match lm {
            Some(l) if l.loaded == Some(false) => "unloaded",
            Some(_) => "loaded",
            None => "configured",
        };
        entries.push(ModelEntry {
            id: canonical,
            engine: kind,
            target: raw.to_string(),
            source_id: raw.to_string(),
            is_profile: false,
            root: None,
            status: status.into(),
            context_length: lm.and_then(|m| m.context_length),
            max_output: lm.and_then(|m| m.max_output),
            owned_by: kind.as_str().into(),
        });
    }
}

pub fn model_json(gw: &Gateway, e: &ModelEntry) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("id".into(), json!(e.id));
    o.insert("object".into(), json!("model"));
    o.insert("created".into(), json!(gw.started_at));
    o.insert("owned_by".into(), json!(e.owned_by));
    o.insert("engine".into(), json!(e.engine.as_str()));
    o.insert("status".into(), json!(e.status));
    if e.engine == EngineKind::Strata {
        o.insert("profile".into(), json!(e.target));
        if let Some(root) = &e.root {
            o.insert("root".into(), json!(root));
        }
        if !e.is_profile {
            o.insert("alias_of".into(), json!(model_id(EngineKind::Strata, &e.target)));
        }
    } else {
        o.insert("upstream_id".into(), json!(e.target));
    }
    if let Some(c) = e.context_length {
        o.insert("context_length".into(), json!(c));
        o.insert("max_model_len".into(), json!(c));
        if let Some(mo) = e.max_output {
            o.insert("limit".into(), json!({ "context": c, "output": mo }));
            o.insert("max_output_tokens".into(), json!(mo));
        }
    }
    Value::Object(o)
}

// ---------------------------------------------------------------------------
// routing / resolution
// ---------------------------------------------------------------------------

fn raw_matches(e: &ModelEntry, req: &str) -> bool {
    if e.source_id.eq_ignore_ascii_case(req) {
        return true;
    }
    let stripped = strip_engine_prefix(&e.source_id, e.engine);
    stripped.eq_ignore_ascii_case(req)
}

pub fn resolve_model(cat: &Catalog, mode: EngineMode, requested: &str) -> Result<ModelEntry, GatewayError> {
    let req = requested.trim();
    if req.is_empty() {
        return Err(GatewayError::new(400, "invalid_model", "model must not be empty"));
    }
    let allowed: Vec<&ModelEntry> = cat.entries.iter().filter(|e| mode.allows(e.engine)).collect();
    // 1. exact canonical id
    if let Some(e) = allowed.iter().find(|e| e.id == req) {
        return Ok((*e).clone());
    }
    if let Some(e) = allowed.iter().find(|e| e.id.eq_ignore_ascii_case(req)) {
        return Ok((*e).clone());
    }
    // 1b. legacy `<engine>/<name>` id (accepted for compatibility; /v1/models advertises `<engine>-<name>`)
    if let Some((kind, name)) = split_legacy_prefix(req) {
        if let Some(e) = cat.entries.iter().find(|e| {
            e.engine == kind && (e.id.eq_ignore_ascii_case(&model_id(kind, name)) || raw_matches(e, name))
        }) {
            if !mode.allows(kind) {
                return Err(mode_not_allowed_error(req, e, mode));
            }
            return Ok(e.clone());
        }
    }
    // 2. raw / unprefixed name
    let matches: Vec<&ModelEntry> = allowed.iter().filter(|e| raw_matches(e, req)).copied().collect();
    if !matches.is_empty() {
        let mut targets: Vec<(String, String)> = matches
            .iter()
            .map(|e| (e.engine.as_str().to_string(), e.target.clone()))
            .collect();
        targets.sort();
        targets.dedup();
        if targets.len() == 1 {
            let best = matches
                .iter()
                .find(|e| e.is_profile)
                .copied()
                .unwrap_or(matches[0]);
            return Ok(best.clone());
        }
        let mut ids: Vec<String> = matches
            .iter()
            .filter(|e| e.is_profile || e.engine != EngineKind::Strata)
            .map(|e| e.id.clone())
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            ids = matches.iter().map(|e| e.id.clone()).collect();
        }
        return Err(GatewayError::new(
            400,
            "ambiguous_model",
            format!(
                "model '{}' exists on more than one engine/profile ({}); use the full engine-prefixed id",
                requested,
                ids.join(", ")
            ),
        ));
    }
    // 3. known, but not allowed in this engine mode
    if let Some(e) = cat
        .entries
        .iter()
        .find(|e| e.id.eq_ignore_ascii_case(req) || raw_matches(e, req))
    {
        if !mode.allows(e.engine) {
            return Err(mode_not_allowed_error(req, e, mode));
        }
        return Ok(e.clone());
    }
    let avail: Vec<String> = allowed.iter().map(|e| e.id.clone()).collect();
    let shown = if avail.len() > 25 {
        format!("{} ... (+{} more)", avail[..25].join(", "), avail.len() - 25)
    } else {
        avail.join(", ")
    };
    Err(GatewayError::new(
        404,
        "model_not_found",
        format!(
            "model '{}' is not known to the gateway. Available models: {}",
            requested,
            if shown.is_empty() { "(none)".to_string() } else { shown }
        ),
    ))
}

/// Engine indicated by a model id's `<engine>-` (canonical) or `<engine>/` (legacy) prefix.
/// Strata is included; callers that need a launchable generic engine filter it out.
fn engine_from_model_prefix(model: &str) -> Option<EngineKind> {
    let req = model.trim();
    for kind in [EngineKind::Strata, EngineKind::Unsloth, EngineKind::Basalt] {
        for sep in ['-', '/'] {
            let prefix = format!("{}{}", kind.as_str(), sep);
            if req.len() > prefix.len() && req[..prefix.len()].eq_ignore_ascii_case(&prefix) {
                return Some(kind);
            }
        }
    }
    None
}

/// Terminate an external engine that the gateway started ONLY to probe its model list (an
/// inference request for a model that does not exist, or a listing-only probe). Mirrors the
/// external branch of `stop_active`: unload whatever is resident, run `stop_command`, then kill
/// anything still listening on the engine port.
fn stop_external_probe(gw: &Gateway, kind: EngineKind) {
    let ecfg = gw.cfg.generic_cfg(kind);
    unload_external_active(gw, kind, "");
    if !ecfg.stop_command.is_empty() {
        let argv = substitute(&ecfg.stop_command, &[("model", "")]);
        match run_command_capture(&argv, Duration::from_secs(60)) {
            Ok((code, out, err)) => {
                let tail: String = format!("{} {}", out.trim(), err.trim())
                    .trim()
                    .chars()
                    .take(200)
                    .collect();
                log!(
                    "{} probe stop command exited with {}{}",
                    engine_label(kind),
                    code,
                    if tail.is_empty() { String::new() } else { format!(": {}", tail) }
                );
            }
            Err(e) => warnlog!("{} probe stop command failed: {}", engine_label(kind), e),
        }
    }
    let stop_timeout = Duration::from_secs(gw.cfg.catalog.stop_timeout_seconds.max(1));
    let (base, _, _) = engine_conn(&gw.cfg, kind);
    if let Some(port) = port_of_url(&base) {
        if find_pid_on_port(port).is_some() {
            let _ = kill_pid_by_port(port, engine_label(kind));
            if !wait_port_listener_gone(port, stop_timeout) {
                warnlog!(
                    "external {} at {} is still running after a probe-only stop",
                    engine_label(kind),
                    base
                );
            }
        }
    }
}

/// Resolve a model for a request that may need the engine to be started first.
///
/// Normal resolution runs first (with one forced catalog refresh on `model_not_found`). If the
/// model is still unknown and its `<engine>-` prefix points at an enabled EXTERNAL engine with a
/// non-empty `start_command` that is not reachable, the gateway launches that engine (the desktop
/// app), waits for its server, rebuilds the catalog and re-resolves:
/// - found + `keep_on_found` (inference): the entry is returned and the engine stays online;
///   `ensure_target` attaches to it moments later.
/// - found + `!keep_on_found` (listing/probe): the entry is returned and an engine THIS call
///   started is terminated again right away.
/// - not found: an engine THIS call started is terminated (it was started only to probe) and a
///   `model_not_found` error listing what the engine actually serves is returned.
pub fn resolve_model_live(
    gw: &Arc<Gateway>,
    mode: EngineMode,
    model: &str,
    keep_on_found: bool,
) -> Result<ModelEntry, GatewayError> {
    let cat = get_catalog(gw, false);
    let mut res = resolve_model(&cat, mode, model);
    if let Err(e) = &res {
        if e.code == "model_not_found" {
            let cat1 = get_catalog(gw, true);
            res = resolve_model(&cat1, mode, model);
        }
    }
    if res.is_ok() {
        return res;
    }
    // Unknown model: it may live on an external engine that is not running yet but is launchable.
    let Some(kind) = engine_from_model_prefix(model) else {
        return res;
    };
    if kind == EngineKind::Strata {
        return res; // Strata profiles come from the CLI and are started by their own path.
    }
    let ecfg = gw.cfg.generic_cfg(kind).clone();
    if !engine_enabled(&gw.cfg, kind)
        || !engine_is_external(&gw.cfg, kind)
        || ecfg.start_command.is_empty()
    {
        return res;
    }
    if probe_models(gw, kind).is_ok() {
        // Already reachable: a fresh catalog should list the model; just re-resolve.
        let cat1 = get_catalog(gw, true);
        return resolve_model(&cat1, mode, model);
    }
    // Launch it, serialized with other engine operations.
    let mut we_launched = false;
    {
        let _guard = lock_switch(gw);
        if probe_models(gw, kind).is_err() {
            log!(
                "model '{}' is not known yet; launching {} to probe it",
                model,
                engine_label(kind)
            );
            start_external_process(gw, kind, &ecfg, model)?;
            we_launched = true;
        }
    }
    let cat2 = get_catalog(gw, true);
    let res2 = resolve_model(&cat2, mode, model);
    match res2 {
        Ok(entry) => {
            if !keep_on_found && we_launched {
                // Listing-only probe: the engine was started just to see the model; stop it again.
                stop_external_probe(gw, kind);
            }
            Ok(entry)
        }
        Err(_) => {
            if we_launched {
                stop_external_probe(gw, kind);
            }
            let avail: Vec<String> = cat2
                .entries
                .iter()
                .filter(|x| x.engine == kind && mode.allows(x.engine))
                .map(|x| x.id.clone())
                .collect();
            Err(GatewayError::new(
                404,
                "model_not_found",
                format!(
                    "model '{}' is not known to the gateway; {} at {} lists: {}",
                    model,
                    engine_label(kind),
                    ecfg.base_url,
                    if avail.is_empty() { "(none)".to_string() } else { avail.join(", ") }
                ),
            ))
        }
    }
}

fn mode_not_allowed_error(requested: &str, e: &ModelEntry, mode: EngineMode) -> GatewayError {
    GatewayError::new(
        404,
        "model_not_found",
        format!(
            "model '{}' belongs to the {} engine, but the gateway is in '{}' mode; switch with POST /v1/engine {{\"engine\":\"dynamic\"}} or {{\"engine\":\"{}\"}}",
            requested,
            e.engine.as_str(),
            mode.as_str(),
            e.engine.as_str()
        ),
    )
}

pub fn default_target(gw: &Arc<Gateway>, mode: EngineMode, cat: &Catalog) -> Option<Target> {
    let active = gw.state.lock().unwrap().active.clone();
    if let Some(a) = &active {
        if mode.allows(a.engine) && !a.target.is_empty() {
            return Some(Target {
                engine: a.engine,
                target: a.target.clone(),
            });
        }
    }
    let strata_default = || -> Option<Target> {
        if !gw.cfg.engines.strata.enabled {
            return None;
        }
        let p = gw
            .cfg
            .engines
            .strata
            .default_profile
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| cat.strata_profiles.first().map(|p| p.id.clone()))?;
        Some(Target {
            engine: EngineKind::Strata,
            target: p,
        })
    };
    let generic_default = |kind: EngineKind| -> Option<Target> {
        if !engine_enabled(&gw.cfg, kind) {
            return None;
        }
        let ecfg = gw.cfg.generic_cfg(kind);
        let m = ecfg
            .default_model
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                cat.entries
                    .iter()
                    .find(|e| e.engine == kind)
                    .map(|e| e.target.clone())
            })?;
        Some(Target {
            engine: kind,
            target: m,
        })
    };
    match mode {
        EngineMode::Strata => strata_default(),
        EngineMode::Unsloth => generic_default(EngineKind::Unsloth),
        EngineMode::Basalt => generic_default(EngineKind::Basalt),
        EngineMode::Dynamic => strata_default()
            .or_else(|| generic_default(EngineKind::Unsloth))
            .or_else(|| generic_default(EngineKind::Basalt)),
    }
}

// ---------------------------------------------------------------------------
// switching engines
// ---------------------------------------------------------------------------

fn upstream_for_active(gw: &Gateway, a: &Active) -> Upstream {
    let (base_url, api_key, _) = engine_conn(&gw.cfg, a.engine);
    Upstream {
        kind: a.engine,
        base_url,
        api_key,
        target: a.target.clone(),
        live_model_id: a.live_model_id.clone(),
    }
}

/// Replace `{key}` inside every string value of a JSON template, keeping JSON valid.
fn substitute_json(value: &Value, key: &str, repl: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace(&format!("{{{}}}", key), repl)),
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| substitute_json(v, key, repl))
                .collect(),
        ),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), substitute_json(v, key, repl)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Unload the model resident on an external engine through its own HTTP API, and wait for the
/// full response before the caller terminates the process (Unsloth streams keep-alive padding
/// while a big teardown is still running).
fn unload_external_generic(gw: &Gateway, kind: EngineKind, model: &str) {
    let ecfg = gw.cfg.generic_cfg(kind).clone();
    if ecfg.unload_path.trim().is_empty() {
        return;
    }
    let url = join_url(&ecfg.base_url, &ecfg.unload_path);
    let body_value = if ecfg.unload_body.is_null() {
        json!({})
    } else {
        substitute_json(&ecfg.unload_body, "model", model)
    };
    let body = serde_json::to_vec(&body_value).unwrap_or_else(|_| b"{}".to_vec());
    let mut req = gw
        .agent
        .post(&url)
        .timeout(Duration::from_secs(ecfg.unload_timeout_seconds.max(1)))
        .set("Content-Type", "application/json");
    if !ecfg.api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", ecfg.api_key));
    }
    match req.send_bytes(&body) {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.into_string().unwrap_or_default();
            let preview: String = text.trim().chars().take(200).collect();
            if status >= 400 {
                warnlog!(
                    "{} unload of model '{}' at {} returned HTTP {}{}; stopping the engine anyway",
                    engine_label(kind),
                    model,
                    url,
                    status,
                    if preview.is_empty() { String::new() } else { format!(": {}", preview) }
                );
            } else {
                log!(
                    "{} unloaded model '{}' via POST {}{}",
                    engine_label(kind),
                    model,
                    url,
                    if preview.is_empty() { String::new() } else { format!(" (HTTP {}: {})", status, preview) }
                );
            }
        }
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            let preview: String = text.trim().chars().take(200).collect();
            warnlog!(
                "{} unload of model '{}' at {} returned HTTP {}{}; stopping the engine anyway",
                engine_label(kind),
                model,
                url,
                code,
                if preview.is_empty() { String::new() } else { format!(": {}", preview) }
            );
        }
        Err(ureq::Error::Transport(t)) => {
            warnlog!(
                "{} unload of model '{}' at {} failed ({}); stopping the engine anyway",
                engine_label(kind),
                model,
                url,
                t
            );
        }
    }
}

/// Unload every model the external engine reports as loaded; if the list has no loaded flag
/// (or probing fails), fall back to the active target. This matters after `POST /v1/engine`
/// changed the desired target without loading it: the resident model is what must be unloaded.
fn unload_external_active(gw: &Gateway, kind: EngineKind, active_target: &str) {
    let ecfg = gw.cfg.generic_cfg(kind);
    if ecfg.unload_path.trim().is_empty() {
        return;
    }
    let loaded: Vec<String> = match probe_models(gw, kind) {
        Ok(live) => live
            .into_iter()
            .filter(|m| m.is_text && m.loaded == Some(true) && !m.id.trim().is_empty())
            .map(|m| m.id)
            .collect(),
        Err(_) => Vec::new(),
    };
    if loaded.is_empty() {
        if !active_target.trim().is_empty() {
            unload_external_generic(gw, kind, active_target.trim());
        }
    } else {
        for model in loaded {
            unload_external_generic(gw, kind, &model);
        }
    }
}

/// Wait until nothing is listening on the local port (best effort; used after stopping an
/// external engine process).
fn wait_port_listener_gone(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if find_pid_on_port(port).is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn unload_strata(gw: &Gateway) {
    let sc = &gw.cfg.engines.strata;
    if !sc.enabled || sc.unload_path.trim().is_empty() {
        return;
    }
    let url = join_url(&sc.base_url, &sc.unload_path);
    let mut req = gw
        .agent
        .post(&url)
        .set("Content-Type", "application/json");
    if !sc.api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", sc.api_key));
    }
    match req.send_bytes(b"{}") {
        Ok(resp) => log!("strata unload request accepted (HTTP {})", resp.status()),
        Err(ureq::Error::Status(code, _)) => {
            warnlog!("strata unload returned HTTP {}; terminating strata anyway", code)
        }
        Err(ureq::Error::Transport(t)) => {
            warnlog!("strata unload failed ({}); terminating strata anyway", t)
        }
    }
}

/// RAII marker: a request is actively being forwarded/streamed to the engine.
/// Created right before `forward()` and dropped when the response (including a full
/// SSE stream) has been written to the client.
pub struct ServingGuard<'a> {
    gw: &'a Arc<Gateway>,
}

impl Drop for ServingGuard<'_> {
    fn drop(&mut self) {
        let mut n = self.gw.serving.lock().unwrap();
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.gw.serving_cv.notify_all();
        }
    }
}

pub fn begin_serving(gw: &Arc<Gateway>) -> ServingGuard<'_> {
    *gw.serving.lock().unwrap() += 1;
    ServingGuard { gw }
}

/// Acquire the switch lock, counting threads that had to queue behind an
/// ongoing switch/launch (shown on the dashboard).
fn lock_switch<'a>(gw: &'a Arc<Gateway>) -> std::sync::MutexGuard<'a, ()> {
    gw.metrics.queued_switch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let guard = gw.switch_lock.lock().unwrap();
    gw.metrics.queued_switch.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    guard
}

/// Wait until every in-flight forwarded request has finished, so stopping the running
/// engine never cuts off a live response or SSE stream. Returns false if the drain
/// timeout elapsed and the switch proceeds anyway (logged). Caller holds `switch_lock`;
/// new requests cannot start forwarding while it is held, so the count only decreases.
pub fn drain_serving(gw: &Arc<Gateway>) -> bool {
    let timeout = Duration::from_secs(gw.cfg.catalog.switch_drain_timeout_seconds);
    if timeout.is_zero() {
        return true;
    }
    let mut n = gw.serving.lock().unwrap();
    if *n == 0 {
        return true;
    }
    log!(
        "switch: waiting for {} in-flight request(s) to finish before stopping the engine (max {}s)",
        *n,
        timeout.as_secs()
    );
    let deadline = Instant::now() + timeout;
    loop {
        if *n == 0 {
            log!("switch: in-flight requests finished");
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warnlog!(
                "switch: drain timed out after {}s with {} request(s) still in flight; switching anyway",
                timeout.as_secs(),
                *n
            );
            return false;
        }
        let (guard, wait) = gw.serving_cv.wait_timeout(n, remaining).unwrap();
        n = guard;
        if wait.timed_out() && *n > 0 {
            warnlog!(
                "switch: drain timed out after {}s with {} request(s) still in flight; switching anyway",
                timeout.as_secs(),
                *n
            );
            return false;
        }
    }
}

/// Stop whichever engine is currently active. Caller must hold `switch_lock`.
fn stop_active(gw: &Arc<Gateway>) {
    let (active, child) = {
        let mut st = gw.state.lock().unwrap();
        (st.active.take(), st.child.take())
    };
    let stop_timeout = Duration::from_secs(gw.cfg.catalog.stop_timeout_seconds.max(1));
    let Some(a) = active else {
        if let Some(mut c) = child {
            log!("stopping leftover managed process");
            let _ = terminate_child(&mut c, stop_timeout);
        }
        return;
    };
    let external = engine_is_external(&gw.cfg, a.engine);
    if a.engine == EngineKind::Strata {
        unload_strata(gw);
    } else if external {
        // External engine (Unsloth Studio desktop app): unload the resident model through its
        // API first, then stop the app process so VRAM is actually freed before the next engine.
        unload_external_active(gw, a.engine, &a.target);
        let ecfg = gw.cfg.generic_cfg(a.engine);
        if !ecfg.stop_command.is_empty() {
            let argv = substitute(&ecfg.stop_command, &[("model", &a.target)]);
            match run_command_capture(&argv, Duration::from_secs(60)) {
                Ok((code, out, err)) => {
                    let tail: String = format!("{} {}", out.trim(), err.trim())
                        .trim()
                        .chars()
                        .take(200)
                        .collect();
                    log!(
                        "{} stop command exited with {}{}",
                        engine_label(a.engine),
                        code,
                        if tail.is_empty() { String::new() } else { format!(": {}", tail) }
                    );
                }
                Err(e) => warnlog!("{} stop command failed: {}", engine_label(a.engine), e),
            }
        }
    } else {
        let ecfg = gw.cfg.generic_cfg(a.engine);
        if !ecfg.stop_command.is_empty() {
            let argv = substitute(&ecfg.stop_command, &[("model", &a.target)]);
            match run_command_capture(&argv, Duration::from_secs(60)) {
                Ok((code, _, _)) => log!("{} stop command exited with {}", a.engine.as_str(), code),
                Err(e) => warnlog!("{} stop command failed: {}", a.engine.as_str(), e),
            }
        }
    }
    if let Some(mut c) = child {
        let how = terminate_child(&mut c, stop_timeout);
        log!("stopped {} ({}, profile/model {})", a.engine.as_str(), how, a.target);
    } else if external {
        let (base, _, _) = engine_conn(&gw.cfg, a.engine);
        let port = port_of_url(&base);
        let stopped = match port {
            Some(port) => {
                if find_pid_on_port(port).is_some() {
                    let label = engine_label(a.engine);
                    let _ = kill_pid_by_port(port, label);
                    wait_port_listener_gone(port, stop_timeout)
                } else {
                    true
                }
            }
            None => false,
        };
        if stopped {
            log!(
                "stopped external {} at {} (was active model '{}')",
                engine_label(a.engine),
                base,
                a.target
            );
        } else {
            warnlog!(
                "external {} at {} is still running after unload/stop (was active model '{}')",
                engine_label(a.engine),
                base,
                a.target
            );
        }
    } else {
        let (base, _, _) = engine_conn(&gw.cfg, a.engine);
        match port_of_url(&base) {
            Some(port) => {
                if kill_pid_by_port(port, a.engine.as_str()) {
                    thread::sleep(Duration::from_millis(300));
                } else {
                    warnlog!(
                        "{} at {} was not started by the gateway and no process on port {} could be stopped",
                        a.engine.as_str(),
                        base,
                        port
                    );
                }
            }
            None => warnlog!("cannot determine port of {} base_url {}", a.engine.as_str(), base),
        }
    }
}

/// Public shutdown used by the signal handler.
///
/// NOTE: do NOT acquire `switch_lock` here — `ensure_target` holds it during the long
/// readiness poll when starting Strata/Unsloth (can take minutes on first model load).
/// If shutdown blocked on `switch_lock`, Ctrl+C would hang forever. `stop_active`
/// manages `state.lock()` internally, so it's safe to call directly.
pub fn shutdown(gw: &Arc<Gateway>) {
    stop_active(gw);
}

fn wake_child_state(child: &mut Child, log_path: &Path, label: &str) -> Result<(), GatewayError> {
    match child.try_wait() {
        Ok(Some(st)) => {
            let tail = read_log_tail(log_path, 1500);
            Err(GatewayError::new(
                502,
                "engine_start_failed",
                format!(
                    "{} exited during startup ({}){}{}",
                    label,
                    st,
                    if tail.is_empty() { "" } else { "; log: " },
                    tail
                ),
            ))
        }
        Ok(None) => Ok(()),
        Err(e) => Err(GatewayError::new(
            502,
            "engine_start_failed",
            format!("could not check {} process: {}", label, e),
        )),
    }
}

fn strata_loaded_ready(gw: &Gateway) -> Result<bool, GatewayError> {
    let sc = &gw.cfg.engines.strata;
    let url = join_url(&sc.base_url, &sc.ready_path);
    let mut req = gw.probe_agent.get(&url);
    if !sc.api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", sc.api_key));
    }
    match req.call() {
        Ok(resp) => {
            let mut s = String::new();
            let _ = resp
                .into_reader()
                .take(1024 * 1024)
                .read_to_string(&mut s);
            let v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
            let loaded = v.get("loaded").and_then(|x| x.as_bool());
            if loaded == Some(false) && sc.require_loaded {
                // Strata also marks lazy / idle-unloaded models in /v1/models; if listed, it can serve.
                match probe_models(gw, EngineKind::Strata) {
                    Ok(models) => Ok(models.iter().any(|m| m.is_text)),
                    Err(e) => Err(e),
                }
            } else {
                Ok(true)
            }
        }
        Err(ureq::Error::Status(code, _)) => {
            if code == 401 || code == 403 {
                Err(auth_failed(EngineKind::Strata, code))
            } else {
                Ok(false)
            }
        }
        Err(ureq::Error::Transport(_)) => Ok(false),
    }
}

fn remember_strata_live(gw: &Gateway, profile: &str, live_model: &Option<String>, aliases: &[String]) {
    let mut cache = gw.state.lock().unwrap().cache.clone();
    let mut changed = false;
    let mut insert = |name: &str| {
        if !name.is_empty() && cache.strata_model_map.get(name).map(|p| p != profile).unwrap_or(true) {
            cache.strata_model_map.insert(name.to_string(), profile.to_string());
            changed = true;
        }
    };
    if let Some(id) = live_model {
        insert(id);
    }
    for a in aliases {
        insert(a);
    }
    {
        let mut st = gw.state.lock().unwrap();
        st.cache = cache.clone();
        st.catalog = None;
    }
    if changed {
        save_cache(gw, &cache);
    }
}

fn remember_generic_live(gw: &Gateway, kind: EngineKind, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut cache = gw.state.lock().unwrap().cache.clone();
    let field = match kind {
        EngineKind::Unsloth => &mut cache.unsloth_models,
        EngineKind::Basalt => &mut cache.basalt_models,
        EngineKind::Strata => return,
    };
    let before = field.len();
    *field = merge_ids(field, ids);
    let changed = field.len() != before;
    {
        let mut st = gw.state.lock().unwrap();
        st.cache = cache.clone();
        st.catalog = None;
    }
    if changed {
        save_cache(gw, &cache);
    }
}

fn start_strata(gw: &Arc<Gateway>, profile: &str) -> Result<Upstream, GatewayError> {
    let sc = gw.cfg.engines.strata.clone();
    if !sc.enabled {
        return Err(GatewayError::new(
            503,
            "engine_disabled",
            "strata is disabled in the gateway config",
        ));
    }
    let profile = profile.trim();
    if profile.is_empty() {
        return Err(GatewayError::new(
            400,
            "no_profile",
            "no strata profile selected and engines.strata.default_profile is empty",
        ));
    }

    // Is something already listening on the strata port?
    if let Ok(live) = probe_models(gw, EngineKind::Strata) {
        let cat = get_catalog(gw, false);
        let cache = gw.state.lock().unwrap().cache.clone();
        let existing = identify_live_strata_profile(&live, &cat.strata_profiles, &cache);
        if existing.as_deref() == Some(profile) {
            log!("adopting running strata instance for profile '{}'", profile);
            let (live_model, live_aliases) = text_live_summary(&live);
            {
                let mut st = gw.state.lock().unwrap();
                st.active = Some(Active {
                    engine: EngineKind::Strata,
                    target: profile.to_string(),
                    live_model_id: live_model.clone(),
                    live_aliases: live_aliases.clone(),
                    managed: false,
                    started_at: unix_now(),
                });
                st.child = None;
            }
            remember_strata_live(gw, profile, &live_model, &live_aliases);
            let st = gw.state.lock().unwrap();
            return Ok(upstream_for_active(gw, st.active.as_ref().unwrap()));
        }
        warnlog!(
            "strata at {} is serving {} instead of profile '{}'; unloading and stopping it",
            sc.base_url,
            existing.as_deref().unwrap_or("an unknown profile"),
            profile
        );
        unload_strata(gw);
        let port = port_of_url(&sc.base_url);
        let stopped = port.map(|p| kill_pid_by_port(p, "strata")).unwrap_or(false);
        if !stopped {
            return Err(GatewayError::new(
                502,
                "engine_switch_failed",
                format!(
                    "strata is already running at {} (not managed by this gateway) and its process on port {} could not be stopped; stop it manually",
                    sc.base_url,
                    port.unwrap_or(0)
                ),
            ));
        }
        thread::sleep(Duration::from_millis(300));
    }

    if sc.start_command.is_empty() {
        return Err(GatewayError::new(
            502,
            "engine_not_running",
            format!(
                "strata is not running at {} and engines.strata.start_command is empty",
                sc.base_url
            ),
        ));
    }
    let argv = substitute(&sc.start_command, &[("profile", profile)]);
    let log_path = gw.cfg.log_dir().join("strata.log");
    log!("starting strata profile '{}': {}", profile, argv.join(" "));
    // Strata takes its server key from STRATA_API_KEY or the run config's `api_key`.
    // Pass the configured gateway key in the environment so a freshly started server
    // always expects the same key the gateway sends.
    let mut envs: Vec<(String, String)> = Vec::new();
    if !sc.api_key.is_empty() {
        envs.push(("STRATA_API_KEY".to_string(), sc.api_key.clone()));
    }
    // On Windows, start Strata in its OWN visible console window so you can watch its status
    // output / resource graphs (like running `strata serve` from the desktop). Omitting
    // CREATE_NO_WINDOW alone is not enough: the child would share the gateway's console with
    // its stdout redirected to strata.log, so nothing new would be visible. `cmd /C start
    // /WAIT "" ...` creates a real console window for Strata (and resolves .cmd shims); /WAIT
    // keeps cmd as the tracked child so early-exit detection and taskkill /T still work.
    // Strata's output then appears in its window instead of strata.log.
    #[cfg(windows)]
    let spawn_argv: Vec<String> = {
        let mut v = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "start".to_string(),
            "/WAIT".to_string(),
            String::new(),
        ];
        v.extend(argv.iter().cloned());
        v
    };
    #[cfg(not(windows))]
    let spawn_argv: Vec<String> = argv.clone();
    let mut child = spawn_logged(&spawn_argv, &log_path, &envs, false)
        .map_err(|e| GatewayError::new(502, "engine_start_failed", e))?;

    let deadline = Instant::now() + Duration::from_secs(sc.ready_timeout_seconds.max(1));
    let poll = Duration::from_millis(gw.cfg.catalog.ready_poll_ms);
    let mut last_err: Option<String> = None;
    loop {
        wake_child_state(&mut child, &log_path, "strata")?;
        match strata_loaded_ready(gw) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) if e.code == "upstream_auth_failed" => {
                let _ = terminate_child(&mut child, Duration::from_secs(5));
                return Err(e);
            }
            Err(e) => last_err = Some(e.message),
        }
        if Instant::now() >= deadline {
            let _ = terminate_child(&mut child, Duration::from_secs(5));
            let tail = read_log_tail(&log_path, 1500);
            return Err(GatewayError::new(
                504,
                "engine_start_timeout",
                format!(
                    "timed out after {}s waiting for strata profile '{}' to become ready{}{}{}",
                    sc.ready_timeout_seconds,
                    profile,
                    last_err.map(|e| format!(" (last probe: {})", e)).unwrap_or_default(),
                    if tail.is_empty() { "" } else { "; log: " },
                    tail
                ),
            ));
        }
        thread::sleep(poll);
    }

    let (live_model, live_aliases) = match probe_models(gw, EngineKind::Strata) {
        Ok(live) => text_live_summary(&live),
        Err(e) => {
            warnlog!("strata started but /v1/models could not be read: {}", e.message);
            (None, Vec::new())
        }
    };
    log!(
        "strata profile '{}' is ready{}",
        profile,
        live_model
            .as_ref()
            .map(|m| format!(" (model {})", m))
            .unwrap_or_default()
    );
    {
        let mut st = gw.state.lock().unwrap();
        st.active = Some(Active {
            engine: EngineKind::Strata,
            target: profile.to_string(),
            live_model_id: live_model.clone(),
            live_aliases: live_aliases.clone(),
            managed: true,
            started_at: unix_now(),
        });
        st.child = Some(child);
    }
    remember_strata_live(gw, profile, &live_model, &live_aliases);
    let st = gw.state.lock().unwrap();
    Ok(upstream_for_active(gw, st.active.as_ref().unwrap()))
}

fn model_matches_live(kind: EngineKind, model: &str, ids: &[String]) -> bool {
    if model.is_empty() {
        return false;
    }
    let want = strip_engine_prefix(model, kind);
    ids.iter().any(|id| {
        id.eq_ignore_ascii_case(model) || strip_engine_prefix(id, kind).eq_ignore_ascii_case(want)
    })
}

fn generic_ready_probe(
    gw: &Gateway,
    kind: EngineKind,
    ecfg: &GenericEngineConfig,
    model: &str,
) -> Result<(bool, bool, Vec<String>), GatewayError> {
    let path = ecfg
        .ready_path
        .clone()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| ecfg.models_path.clone());
    let url = join_url(&ecfg.base_url, &path);
    let mut req = gw.probe_agent.get(&url);
    if !ecfg.api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", ecfg.api_key));
    }
    match req.call() {
        Ok(resp) => {
            let mut s = String::new();
            let _ = resp
                .into_reader()
                .take(8 * 1024 * 1024)
                .read_to_string(&mut s);
            let ids: Vec<String> = match serde_json::from_str::<Value>(&s) {
                Ok(v) => parse_live_models(&v)
                    .into_iter()
                    .filter(|m| m.is_text)
                    .map(|m| m.id)
                    .collect(),
                Err(_) => Vec::new(),
            };
            let ready = model.is_empty()
                || !ecfg.ready_require_model
                || ids.is_empty()
                || model_matches_live(kind, model, &ids);
            Ok((ready, true, ids))
        }
        Err(ureq::Error::Status(code, _)) => {
            if code == 401 || code == 403 {
                Err(auth_failed(kind, code))
            } else {
                Ok((false, false, Vec::new()))
            }
        }
        Err(ureq::Error::Transport(_)) => Ok((false, false, Vec::new())),
    }
}

/// Launch an external engine that is not currently reachable (e.g. the Unsloth Studio desktop app)
/// using its configured `start_command`, and wait until its HTTP server answers. The spawned process
/// is intentionally left running: it is stopped later (unload API -> `stop_command` -> port-PID kill)
/// when the engine is left, so inference keeps it online until then.
fn start_external_process(
    gw: &Gateway,
    kind: EngineKind,
    ecfg: &GenericEngineConfig,
    model: &str,
) -> Result<(), GatewayError> {
    let argv = substitute(&ecfg.start_command, &[("model", model)]);
    let log_path = gw.cfg.log_dir().join(format!("{}.log", kind.as_str()));
    log!(
        "starting external {}: {}",
        engine_label(kind),
        argv.join(" ")
    );
    // The child handle is dropped on purpose: the desktop app outlives this call and is stopped via
    // stop_command / port-PID kill, not by waiting on the handle.
    let _child = spawn_logged(&argv, &log_path, &[], false)
        .map_err(|e| GatewayError::new(502, "engine_start_failed", e))?;
    let deadline = Instant::now() + Duration::from_secs(ecfg.ready_timeout_seconds.max(1));
    let poll = Duration::from_millis(gw.cfg.catalog.ready_poll_ms.max(50));
    loop {
        if probe_models(gw, kind).is_ok() {
            log!(
                "external {} is up at {}",
                engine_label(kind),
                ecfg.base_url
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            let tail = read_log_tail(&log_path, 1500);
            return Err(GatewayError::new(
                504,
                "engine_start_timeout",
                format!(
                    "timed out after {}s waiting for {} to start at {}{}",
                    ecfg.ready_timeout_seconds,
                    engine_label(kind),
                    ecfg.base_url,
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!("; log: {}", tail)
                    }
                ),
            ));
        }
        thread::sleep(poll);
    }
}

fn start_generic(gw: &Arc<Gateway>, kind: EngineKind, model: &str) -> Result<Upstream, GatewayError> {
    let ecfg = gw.cfg.generic_cfg(kind).clone();
    if !ecfg.enabled {
        return Err(GatewayError::new(
            503,
            "engine_disabled",
            format!("{} is disabled in the gateway config", kind.as_str()),
        ));
    }
    let model = model.trim();
    let port = port_of_url(&ecfg.base_url);

    if ecfg.external {
        // External engine (e.g. the Unsloth Studio desktop app): attach when it is reachable and let
        // it hot-load the requested model on request. When it is NOT reachable and a start_command is
        // configured, the gateway launches it (the desktop app) and waits for the server to come up;
        // with no start_command it asks the user to start it. Leaving this engine calls stop_active():
        // unload API -> stop_command -> port-PID kill. Model changes never restart it.
        let live = match probe_models(gw, kind) {
            Ok(live) => live,
            Err(e) if e.code == "upstream_auth_failed" => return Err(e),
            Err(_) => {
                if ecfg.start_command.is_empty() {
                    return Err(GatewayError::new(
                        502,
                        "engine_not_running",
                        format!(
                            "{} is not reachable at {}; start it yourself, or set engines.{}.start_command so the gateway can launch it",
                            engine_label(kind),
                            ecfg.base_url,
                            kind.as_str()
                        ),
                    ));
                }
                start_external_process(gw, kind, &ecfg, model)?;
                match probe_models(gw, kind) {
                    Ok(live) => live,
                    Err(e2) => return Err(e2),
                }
            }
        };
        let ids: Vec<String> = live
            .iter()
            .filter(|m| m.is_text)
            .map(|m| m.id.clone())
            .collect();
        let loaded = live
            .iter()
            .find(|m| m.is_text && m.loaded == Some(true))
            .or_else(|| live.iter().find(|m| m.is_text))
            .map(|m| m.id.clone())
            .unwrap_or_default();
        if !model.is_empty() && !ids.is_empty() && !model_matches_live(kind, model, &ids) {
            warnlog!(
                "{} at {} does not list model '{}' (listed: {}); forwarding the request so the engine can load it on demand",
                engine_label(kind),
                ecfg.base_url,
                model,
                ids.join(", ")
            );
        }
        let target_model = if model.is_empty() {
            loaded
        } else {
            model.to_string()
        };
        log!(
            "using external {} at {} (model '{}'; listed: {})",
            engine_label(kind),
            ecfg.base_url,
            target_model,
            if ids.is_empty() { "none".to_string() } else { ids.join(", ") }
        );
        let active = Active {
            engine: kind,
            target: target_model.clone(),
            live_model_id: Some(target_model).filter(|s| !s.is_empty()),
            live_aliases: ids.clone(),
            managed: false,
            started_at: unix_now(),
        };
        {
            let mut st = gw.state.lock().unwrap();
            st.active = Some(active.clone());
            st.child = None;
            st.catalog = None;
        }
        remember_generic_live(gw, kind, &ids);
        return Ok(upstream_for_active(gw, &active));
    }

    // Something already listening on this engine's port?
    if let Ok(live) = probe_models(gw, kind) {
        let ids: Vec<String> = live
            .iter()
            .filter(|m| m.is_text)
            .map(|m| m.id.clone())
            .collect();
        if model.is_empty() || model_matches_live(kind, model, &ids) {
            log!("adopting running {} instance at {}", kind.as_str(), ecfg.base_url);
            let active = Active {
                engine: kind,
                target: if model.is_empty() {
                    ids.first().cloned().unwrap_or_default()
                } else {
                    model.to_string()
                },
                live_model_id: Some(model.to_string()).filter(|m| !m.is_empty()),
                live_aliases: ids.clone(),
                managed: false,
                started_at: unix_now(),
            };
            {
                let mut st = gw.state.lock().unwrap();
                st.active = Some(active.clone());
                st.child = None;
            }
            remember_generic_live(gw, kind, &ids);
            return Ok(upstream_for_active(gw, &active));
        }
        warnlog!(
            "{} at {} is running but not serving '{}'; stopping it",
            kind.as_str(),
            ecfg.base_url,
            model
        );
        if !ecfg.stop_command.is_empty() {
            let argv = substitute(&ecfg.stop_command, &[("model", model)]);
            let _ = run_command_capture(&argv, Duration::from_secs(60));
        }
        let stopped = port.map(|p| kill_pid_by_port(p, kind.as_str())).unwrap_or(false);
        if !stopped {
            return Err(GatewayError::new(
                502,
                "engine_switch_failed",
                format!(
                    "{} is already running at {} and its process on port {} could not be stopped",
                    kind.as_str(),
                    ecfg.base_url,
                    port.unwrap_or(0)
                ),
            ));
        }
        thread::sleep(Duration::from_millis(300));
    }

    if ecfg.start_command.is_empty() {
        return Err(GatewayError::new(
            502,
            "engine_not_running",
            format!(
                "{} is not running at {} and engines.{}.start_command is empty",
                kind.as_str(),
                ecfg.base_url,
                kind.as_str()
            ),
        ));
    }
    if ecfg.start_command.iter().any(|a| a.contains("{model}")) && model.is_empty() {
        return Err(GatewayError::new(
            400,
            "no_model",
            format!("no model name given for {}", kind.as_str()),
        ));
    }
    let argv = substitute(&ecfg.start_command, &[("model", model)]);
    let log_path = gw.cfg.log_dir().join(format!("{}.log", kind.as_str()));
    log!("starting {} model '{}': {}", kind.as_str(), model, argv.join(" "));
    let mut child = spawn_logged(&argv, &log_path, &[], false)
        .map_err(|e| GatewayError::new(502, "engine_start_failed", e))?;

    let deadline = Instant::now() + Duration::from_secs(ecfg.ready_timeout_seconds.max(1));
    let poll = Duration::from_millis(gw.cfg.catalog.ready_poll_ms);
    let mut last_http_ok = false;
    let mut last_ids: Vec<String> = Vec::new();
    loop {
        wake_child_state(&mut child, &log_path, kind.as_str())?;
        match generic_ready_probe(gw, kind, &ecfg, model) {
            Ok((true, _, ids)) => {
                last_ids = ids;
                break;
            }
            Ok((false, http_ok, ids)) => {
                last_http_ok = http_ok;
                last_ids = ids;
            }
            Err(e) if e.code == "upstream_auth_failed" => {
                let _ = terminate_child(&mut child, Duration::from_secs(5));
                return Err(e);
            }
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            if last_http_ok {
                warnlog!(
                    "{} is answering but did not list model '{}' within {}s (listed: {}); continuing anyway",
                    kind.as_str(),
                    model,
                    ecfg.ready_timeout_seconds,
                    if last_ids.is_empty() { "none".to_string() } else { last_ids.join(", ") }
                );
                break;
            }
            let _ = terminate_child(&mut child, Duration::from_secs(5));
            let tail = read_log_tail(&log_path, 1500);
            return Err(GatewayError::new(
                504,
                "engine_start_timeout",
                format!(
                    "timed out after {}s waiting for {} model '{}' to become ready{}",
                    ecfg.ready_timeout_seconds,
                    kind.as_str(),
                    model,
                    if tail.is_empty() { String::new() } else { format!("; log: {}", tail) }
                ),
            ));
        }
        thread::sleep(poll);
    }

    log!("{} model '{}' is ready", kind.as_str(), model);
    let live_model_id = if model.is_empty() {
        last_ids.first().cloned()
    } else if last_ids.is_empty() || model_matches_live(kind, model, &last_ids) {
        Some(model.to_string())
    } else {
        Some(model.to_string())
    };
    let active = Active {
        engine: kind,
        target: if model.is_empty() {
            live_model_id.clone().unwrap_or_default()
        } else {
            model.to_string()
        },
        live_model_id,
        live_aliases: last_ids.clone(),
        managed: true,
        started_at: unix_now(),
    };
    {
        let mut st = gw.state.lock().unwrap();
        st.active = Some(active.clone());
        st.child = Some(child);
    }
    remember_generic_live(gw, kind, &last_ids);
    Ok(upstream_for_active(gw, &active))
}

fn probe_alive(gw: &Gateway, kind: EngineKind) -> bool {
    probe_models(gw, kind).is_ok()
}

/// Make sure the requested target (engine + profile/model) is the one loaded; switch if needed.
pub fn ensure_target(gw: &Arc<Gateway>, target: &Target) -> Result<Upstream, GatewayError> {
    let _guard = lock_switch(gw);

    let (active, managed_alive) = {
        let mut st = gw.state.lock().unwrap();
        let alive = st
            .child
            .as_mut()
            .map(|child| matches!(child.try_wait(), Ok(None)))
            .unwrap_or(false);
        (st.active.clone(), alive)
    };

    if let Some(a) = &active {
        if a.engine == target.engine && a.target == target.target {
            let alive = if managed_alive {
                true
            } else {
                probe_alive(gw, a.engine)
            };
            if alive {
                return Ok(upstream_for_active(gw, a));
            }
            if engine_is_external(&gw.cfg, a.engine) {
                warnlog!(
                    "{} ({}) is no longer reachable; re-attaching",
                    a.engine.as_str(),
                    a.target
                );
            } else {
                warnlog!(
                    "{} ({}) is no longer running; restarting it",
                    a.engine.as_str(),
                    a.target
                );
            }
            stop_active(gw);
        } else if a.engine == target.engine && engine_is_external(&gw.cfg, a.engine) {
            if probe_alive(gw, a.engine) {
                // Same external engine, different model: let the engine hot-load it.
                log!(
                    "switching model on external {}: '{}' -> '{}' (hot load, no restart)",
                    engine_label(a.engine),
                    a.target,
                    target.target
                );
                return start_generic(gw, target.engine, &target.target);
            }
            warnlog!(
                "{} ({}) is no longer reachable; re-attaching",
                a.engine.as_str(),
                a.target
            );
            stop_active(gw);
        } else {
            log!(
                "switching engine: {} ({}) -> {} ({})",
                a.engine.as_str(),
                a.target,
                target.engine.as_str(),
                target.target
            );
            // Never cut off live responses: wait for in-flight requests to finish first
            // (bounded by catalog.switch_drain_timeout_seconds).
            drain_serving(gw);
            stop_active(gw);
        }
    } else {
        let orphan = {
            let st = gw.state.lock().unwrap();
            st.child.is_some()
        };
        if orphan {
            log!("cleaning up process left over from a crashed engine");
            stop_active(gw);
        }
    }

    match target.engine {
        EngineKind::Strata => start_strata(gw, &target.target),
        EngineKind::Unsloth | EngineKind::Basalt => start_generic(gw, target.engine, &target.target),
    }
}

/// Stop the active engine (if any) and leave no engine running.
pub fn stop_engine(gw: &Arc<Gateway>) -> Result<(), GatewayError> {
    let _guard = lock_switch(gw);
    drain_serving(gw);
    stop_active(gw);
    let mut st = gw.state.lock().unwrap();
    st.active = None;
    st.catalog = None;
    drop(st);
    log!("active engine stopped by request");
    Ok(())
}

/// Switch the active engine mode, stopping an engine that the new mode does not allow.
pub fn switch_mode(gw: &Arc<Gateway>, mode: EngineMode) -> Result<(), GatewayError> {
    if mode == EngineMode::Basalt && !gw.cfg.engines.basalt.enabled {
        return Err(GatewayError::new(
            400,
            "engine_unavailable",
            "basalt is not configured/enabled in this gateway (not part of v1)",
        ));
    }
    if mode == EngineMode::Strata && !gw.cfg.engines.strata.enabled {
        return Err(GatewayError::new(400, "engine_unavailable", "strata is disabled in the gateway config"));
    }
    if mode == EngineMode::Unsloth && !gw.cfg.engines.unsloth.enabled {
        return Err(GatewayError::new(
            400,
            "engine_unavailable",
            "unsloth is disabled in the gateway config (enable engines.unsloth)",
        ));
    }
    let _guard = lock_switch(gw);
    let active = gw.state.lock().unwrap().active.clone();
    if let Some(a) = &active {
        if !mode.allows(a.engine) {
            log!("engine mode -> {}; stopping {}", mode.as_str(), a.engine.as_str());
            drain_serving(gw);
            stop_active(gw);
        }
    }
    let mut st = gw.state.lock().unwrap();
    st.mode = mode;
    st.catalog = None;
    Ok(())
}

/// Detect already-running engines at startup and adopt the best candidate.
pub fn startup_detect(gw: &Arc<Gateway>) {
    let cat = get_catalog(gw, true);
    let cache = gw.state.lock().unwrap().cache.clone();
    let mut found: Vec<(EngineKind, Vec<LiveModel>, String)> = Vec::new();
    for kind in [EngineKind::Strata, EngineKind::Unsloth, EngineKind::Basalt] {
        if !engine_enabled(&gw.cfg, kind) {
            continue;
        }
        let Ok(live) = probe_models(gw, kind) else {
            continue;
        };
        let live: Vec<LiveModel> = live.into_iter().filter(|m| m.is_text).collect();
        let target = match kind {
            EngineKind::Strata => match identify_live_strata_profile(&live, &cat.strata_profiles, &cache) {
                Some(p) => p,
                None => {
                    warnlog!(
                        "a strata server is running at {} but its profile could not be identified; it will be replaced on the first strata request",
                        gw.cfg.engines.strata.base_url
                    );
                    continue;
                }
            },
            _ => live
                .iter()
                .find(|m| m.loaded == Some(true))
                .map(|m| m.id.clone())
                .or_else(|| live.first().map(|m| m.id.clone()))
                .unwrap_or_default(),
        };
        found.push((kind, live, target));
    }
    if found.is_empty() {
        log!("no running inference engine detected");
        return;
    }
    let mode = gw.mode();
    found.sort_by_key(|(k, _, _)| {
        let pref = match mode {
            EngineMode::Dynamic => match k {
                EngineKind::Strata => 0,
                EngineKind::Unsloth => 1,
                EngineKind::Basalt => 2,
            },
            m => {
                if m.allows(*k) {
                    0
                } else {
                    10
                }
            }
        };
        (pref, k.as_str().to_string())
    });
    if found.len() > 1 {
        let names: Vec<&str> = found.iter().map(|(k, _, _)| k.as_str()).collect();
        warnlog!(
            "multiple engines are running ({}); adopting {} and stopping the others on the next switch",
            names.join(", "),
            found[0].0.as_str()
        );
    }
    let (kind, live, target) = found.remove(0);
    let (live_model, live_aliases) = text_live_summary(&live);
    let ids: Vec<String> = live.iter().map(|m| m.id.clone()).collect();
    let adopted_target = if kind == EngineKind::Strata {
        target
    } else if target.is_empty() {
        live_model.clone().unwrap_or_default()
    } else {
        target
    };
    let active = Active {
        engine: kind,
        target: adopted_target.clone(),
        live_model_id: live_model.clone(),
        live_aliases: live_aliases.clone(),
        managed: false,
        started_at: unix_now(),
    };
    log!(
        "adopted running {} engine at {} (profile/model: {}, models: {})",
        kind.as_str(),
        engine_conn(&gw.cfg, kind).0,
        active.target,
        if ids.is_empty() { "none".to_string() } else { ids.join(", ") }
    );
    {
        let mut st = gw.state.lock().unwrap();
        st.active = Some(active);
        st.child = None;
    }
    match kind {
        EngineKind::Strata => remember_strata_live(gw, &adopted_target, &live_model, &live_aliases),
        _ => remember_generic_live(gw, kind, &ids),
    }
    // remember_* invalidates the catalog after adopting a live engine; rebuild it so
    // the TUI and /v1/models are populated without waiting for the first proxied request.
    get_catalog(gw, true);
}

// ---------------------------------------------------------------------------
// /v1/engine status document
// ---------------------------------------------------------------------------

pub fn engine_status_json(gw: &Arc<Gateway>, cat: &Catalog) -> Value {
    let mode = gw.mode();
    let active = gw.state.lock().unwrap().active.clone();
    let strata_live = if gw.cfg.engines.strata.enabled {
        probe_models(gw, EngineKind::Strata).ok()
    } else {
        None
    };
    let unsloth_live = if gw.cfg.engines.unsloth.enabled {
        probe_models(gw, EngineKind::Unsloth).ok()
    } else {
        None
    };
    let basalt_live = if gw.cfg.engines.basalt.enabled {
        probe_models(gw, EngineKind::Basalt).ok()
    } else {
        None
    };

    let live_ids = |live: &Option<Vec<LiveModel>>| -> Vec<String> {
        live.as_ref()
            .map(|v| {
                v.iter()
                    .filter(|m| m.is_text)
                    .map(|m| m.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    };
    let known = |kind: EngineKind| -> Vec<String> {
        cat.entries
            .iter()
            .filter(|e| e.engine == kind)
            .map(|e| e.id.clone())
            .collect()
    };

    let loaded_profile = if strata_live.is_some() {
        match &active {
            Some(a) if a.engine == EngineKind::Strata && !a.target.is_empty() => Some(a.target.clone()),
            _ => cat.strata_live_profile.clone(),
        }
    } else {
        None
    };

    let mut available: Vec<&str> = Vec::new();
    if gw.cfg.engines.strata.enabled {
        available.push("strata");
    }
    if gw.cfg.engines.unsloth.enabled {
        available.push("unsloth");
    }
    available.push("dynamic");
    if gw.cfg.engines.basalt.enabled {
        available.push("basalt");
    }

    let active_json = match &active {
        Some(a) => json!({
            "engine": a.engine.as_str(),
            "target": a.target,
            "id": (if a.target.is_empty() { String::new() } else { model_id(a.engine, &a.target) }),
            "profile": (if a.engine == EngineKind::Strata { Some(a.target.clone()) } else { None }),
            "model": a.live_model_id.clone().or_else(|| Some(a.target.clone())),
            "managed": a.managed,
            "started_at": a.started_at,
        }),
        None => Value::Null,
    };

    json!({
        "object": "engine",
        "engine": mode.as_str(),
        "available": available,
        "active": active_json,
        "engines": {
            "strata": {
                "enabled": gw.cfg.engines.strata.enabled,
                "base_url": gw.cfg.engines.strata.base_url,
                "running": strata_live.is_some(),
                "profiles": cat.strata_profiles.iter().map(|p| p.id.clone()).collect::<Vec<_>>(),
                "loaded_profile": loaded_profile,
                "live_models": live_ids(&strata_live),
                "models": known(EngineKind::Strata),
            },
            "unsloth": {
                "enabled": gw.cfg.engines.unsloth.enabled,
                "external": gw.cfg.engines.unsloth.external,
                "base_url": gw.cfg.engines.unsloth.base_url,
                "running": unsloth_live.is_some(),
                "live_models": live_ids(&unsloth_live),
                "models": known(EngineKind::Unsloth),
            },
            "basalt": {
                "enabled": gw.cfg.engines.basalt.enabled,
                "external": gw.cfg.engines.basalt.external,
                "base_url": gw.cfg.engines.basalt.base_url,
                "running": basalt_live.is_some(),
                "live_models": live_ids(&basalt_live),
                "models": known(EngineKind::Basalt),
            }
        }
    })
}
