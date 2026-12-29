//! Configuration file loading, comment stripping and validation.
//!
//! The config is plain JSON with optional `//` or `#` line comments (outside
//! of strings), so engine samples can be kept commented out in the file.

use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const DEFAULT_STRATA_BASE: &str = "http://127.0.0.1:8095";
pub const DEFAULT_UNSLOTH_BASE: &str = "http://127.0.0.1:8888";
pub const DEFAULT_BASALT_BASE: &str = "http://127.0.0.1:8090";

fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_port() -> u16 {
    8080
}
fn default_engine() -> String {
    "dynamic".into()
}
fn default_max_body() -> usize {
    64 * 1024 * 1024
}
fn default_request_timeout() -> u64 {
    900
}
fn default_connect_timeout() -> u64 {
    5
}
fn default_true() -> bool {
    true
}
fn default_ttl() -> u64 {
    30
}
fn default_cache_file() -> String {
    "gateway-cache.json".into()
}
fn default_log_dir() -> String {
    "logs".into()
}
fn default_stop_timeout() -> u64 {
    15
}
fn default_drain_timeout() -> u64 {
    120
}
fn default_ready_poll_ms() -> u64 {
    1000
}
fn default_probe_timeout() -> u64 {
    30
}
fn default_ready_timeout() -> u64 {
    900
}
fn default_strata_unload_path() -> String {
    "/unload?wait=1".into()
}
fn default_unload_timeout() -> u64 {
    330
}
fn default_models_path() -> String {
    "/v1/models".into()
}
fn default_strata_ready_path() -> String {
    "/health".into()
}
fn default_strata_start() -> Vec<String> {
    vec!["strata".into(), "serve".into(), "--profile".into(), "{profile}".into()]
}
fn default_profiles_command() -> Vec<String> {
    vec![
        "strata".into(),
        "profile".into(),
        "list".into(),
        "--output".into(),
        "json".into(),
    ]
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub catalog: CatalogConfig,
    #[serde(default)]
    pub engines: EnginesConfig,
    #[serde(skip, default)]
    pub config_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Client-facing gateway keys. Requests must present one of these.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// Convenience single key, merged into `api_keys`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Initial engine mode: strata | unsloth | dynamic | basalt
    #[serde(default = "default_engine")]
    pub engine: String,
    #[serde(default = "default_max_body")]
    pub max_body_bytes: usize,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_seconds: u64,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_seconds: u64,
    #[serde(default = "default_true")]
    pub log_requests: bool,
    /// When true, requests without a known model name go to whichever engine is active.
    #[serde(default)]
    pub fallback_to_active_engine: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            host: default_host(),
            port: default_port(),
            api_keys: Vec::new(),
            api_key: None,
            engine: default_engine(),
            max_body_bytes: default_max_body(),
            request_timeout_seconds: default_request_timeout(),
            connect_timeout_seconds: default_connect_timeout(),
            log_requests: true,
            fallback_to_active_engine: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogConfig {
    /// How long the model catalog (strata profile list + live model lists) is cached, seconds. 0 = always refresh.
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
    /// Persisted discovery cache (relative paths resolve against the config file directory).
    #[serde(default = "default_cache_file")]
    pub cache_file: String,
    /// Directory for engine stdout/stderr logs (relative to the config file directory).
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout_seconds: u64,
    /// Before switching away from a running engine, wait up to this many seconds for in-flight
    /// requests to finish so a switch never cuts off a live response/stream. 0 = switch
    /// immediately (old behavior: in-flight streams are cut off).
    #[serde(default = "default_drain_timeout")]
    pub switch_drain_timeout_seconds: u64,
    #[serde(default = "default_ready_poll_ms")]
    pub ready_poll_ms: u64,
    /// Read timeout (seconds) for probing an engine's model list (`/v1/models`). The first call
    /// after a cold start can take several seconds (index scan), so this is deliberately generous;
    /// a stopped engine still fails fast on connect. Used for liveness checks and discovery.
    #[serde(default = "default_probe_timeout")]
    pub probe_timeout_seconds: u64,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        CatalogConfig {
            ttl_seconds: default_ttl(),
            cache_file: default_cache_file(),
            log_dir: default_log_dir(),
            stop_timeout_seconds: default_stop_timeout(),
            switch_drain_timeout_seconds: default_drain_timeout(),
            ready_poll_ms: default_ready_poll_ms(),
            probe_timeout_seconds: default_probe_timeout(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct EnginesConfig {
    #[serde(default)]
    pub strata: StrataConfig,
    #[serde(default = "default_unsloth")]
    pub unsloth: GenericEngineConfig,
    #[serde(default = "default_basalt")]
    pub basalt: GenericEngineConfig,
}

fn default_unsloth() -> GenericEngineConfig {
    GenericEngineConfig {
        enabled: false,
        base_url: DEFAULT_UNSLOTH_BASE.into(),
        ..GenericEngineConfig::default()
    }
}

fn default_basalt() -> GenericEngineConfig {
    GenericEngineConfig {
        enabled: false,
        base_url: DEFAULT_BASALT_BASE.into(),
        ..GenericEngineConfig::default()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct StrataConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "strata_default_base")]
    pub base_url: String,
    /// Key the gateway uses to talk to Strata (never the client's key).
    #[serde(default)]
    pub api_key: String,
    /// Command that prints all profiles as JSON (`strata profile list --output json`).
    #[serde(default = "default_profiles_command")]
    pub profiles_command: Vec<String>,
    /// Command that starts Strata with a profile; `{profile}` is substituted. Empty = attach to a running server only.
    #[serde(default = "default_strata_start")]
    pub start_command: Vec<String>,
    /// Static profile list. When non-empty the profiles_command is not run.
    #[serde(default)]
    pub profiles: Vec<String>,
    /// Profile started by default (engine switches / model-less requests). Defaults to the first profile.
    #[serde(default)]
    pub default_profile: Option<String>,
    /// API endpoint called before terminating Strata (POST, JSON body).
    #[serde(default = "default_strata_unload_path")]
    pub unload_path: String,
    #[serde(default = "default_unload_timeout")]
    pub unload_timeout_seconds: u64,
    #[serde(default = "default_models_path")]
    pub models_path: String,
    #[serde(default = "default_strata_ready_path")]
    pub ready_path: String,
    #[serde(default = "default_ready_timeout")]
    pub ready_timeout_seconds: u64,
    /// Wait until the profile is actually loaded (health.loaded == true or a model is listed).
    #[serde(default = "default_true")]
    pub require_loaded: bool,
    /// Rewrite `model` in forwarded JSON bodies to the upstream model name.
    #[serde(default = "default_true")]
    pub rewrite_model: bool,
}

fn strata_default_base() -> String {
    DEFAULT_STRATA_BASE.into()
}

impl Default for StrataConfig {
    fn default() -> Self {
        StrataConfig {
            enabled: true,
            base_url: strata_default_base(),
            api_key: String::new(),
            profiles_command: default_profiles_command(),
            start_command: default_strata_start(),
            profiles: Vec::new(),
            default_profile: None,
            unload_path: default_strata_unload_path(),
            unload_timeout_seconds: default_unload_timeout(),
            models_path: default_models_path(),
            ready_path: default_strata_ready_path(),
            ready_timeout_seconds: default_ready_timeout(),
            require_loaded: true,
            rewrite_model: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GenericEngineConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    /// True for an engine that runs as a long-lived app (e.g. the Unsloth Studio desktop app).
    /// The gateway attaches when the engine is reachable; if it is NOT reachable and `start_command`
    /// is set, the gateway launches it and waits for the server. Model changes are hot-switched by
    /// rewriting `model` in requests (the engine loads the model on demand) and never restart the
    /// process. When leaving the engine (switching to another engine/mode, `stop`, or gateway
    /// shutdown) the gateway calls `unload_path` (if set), then runs `stop_command` (if set), then
    /// stops any process still listening on the engine port.
    #[serde(default)]
    pub external: bool,
    /// Start command. `{model}` is replaced with the requested upstream model id (leave it out for a
    /// GUI app that takes no model argument). For `external: true` engines this is used to LAUNCH the
    /// app when it is not already reachable; for managed engines it is how the engine is started and
    /// restarted. Empty = the gateway never launches it (a request while it is down returns
    /// `engine_not_running`).
    #[serde(default)]
    pub start_command: Vec<String>,
    /// Optional command run to stop the engine before falling back to killing the listener PID.
    /// `{model}` is replaced with the active upstream model id. For the Unsloth Studio desktop app
    /// on Windows this is typically `["taskkill", "/IM", "unsloth-studio.exe", "/T", "/F"]`.
    #[serde(default)]
    pub stop_command: Vec<String>,
    /// For an external engine: API endpoint called to unload the resident model before the process
    /// is stopped (POST JSON, engine key in `Authorization: Bearer`). Example for Unsloth Studio:
    /// `/api/inference/unload`. Empty = skip the unload call.
    #[serde(default)]
    pub unload_path: String,
    /// JSON body sent to `unload_path`; `{model}` in string values is replaced with the active
    /// upstream model id. Example: `{"model_path": "{model}"}`.
    #[serde(default)]
    pub unload_body: serde_json::Value,
    /// Timeout for the external engine unload request, seconds.
    #[serde(default = "default_unload_timeout")]
    pub unload_timeout_seconds: u64,
    /// Statically known upstream model ids.
    #[serde(default)]
    pub models: Vec<String>,
    /// Model started by default (engine switches / model-less requests). Defaults to the first known model.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Optional command (e.g. `["unsloth", "models", "--json"]`) producing a model list while the engine is stopped.
    #[serde(default)]
    pub models_command: Vec<String>,
    #[serde(default = "default_models_path")]
    pub models_path: String,
    /// Readiness probe path; defaults to models_path.
    #[serde(default)]
    pub ready_path: Option<String>,
    #[serde(default = "default_ready_timeout")]
    pub ready_timeout_seconds: u64,
    /// When true, startup waits until the requested model id appears in the ready response.
    #[serde(default = "default_true")]
    pub ready_require_model: bool,
    /// Rewrite `model` in forwarded JSON bodies to the raw upstream model id.
    #[serde(default = "default_true")]
    pub rewrite_model: bool,
}

impl Default for GenericEngineConfig {
    fn default() -> Self {
        GenericEngineConfig {
            enabled: true,
            base_url: String::new(),
            api_key: String::new(),
            external: false,
            start_command: Vec::new(),
            stop_command: Vec::new(),
            unload_path: String::new(),
            unload_body: serde_json::Value::Null,
            unload_timeout_seconds: default_unload_timeout(),
            models: Vec::new(),
            default_model: None,
            models_command: Vec::new(),
            models_path: default_models_path(),
            ready_path: None,
            ready_timeout_seconds: default_ready_timeout(),
            ready_require_model: true,
            rewrite_model: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    Strata,
    Unsloth,
    Dynamic,
    Basalt,
}

impl EngineMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            EngineMode::Strata => "strata",
            EngineMode::Unsloth => "unsloth",
            EngineMode::Dynamic => "dynamic",
            EngineMode::Basalt => "basalt",
        }
    }

    pub fn parse(s: &str) -> Option<EngineMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "strata" => Some(EngineMode::Strata),
            "unsloth" => Some(EngineMode::Unsloth),
            "dynamic" => Some(EngineMode::Dynamic),
            "basalt" => Some(EngineMode::Basalt),
            _ => None,
        }
    }
}

/// Remove `//` and `#` line comments that are outside JSON strings.
pub fn strip_json_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    for line in stripped.lines() {
        let bytes = line.as_bytes();
        let mut in_str = false;
        let mut escape = false;
        let mut cut = bytes.len();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if in_str {
                if escape {
                    escape = false;
                } else if c == b'\\' {
                    escape = true;
                } else if c == b'"' {
                    in_str = false;
                }
            } else if c == b'"' {
                in_str = true;
            } else if c == b'#' {
                cut = i;
                break;
            } else if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                cut = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

/// Expand `${NAME}` and `${NAME:-default}` environment references in every string
/// of the parsed config (handy for keeping API keys out of the config file, e.g.
/// `"api_key": "${STRATA_API_KEY}"`).
fn expand_env(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("${") {
                *s = expand_env_str(s);
            }
        }
        serde_json::Value::Array(a) => {
            for v in a.iter_mut() {
                expand_env(v);
            }
        }
        serde_json::Value::Object(o) => {
            for v in o.values_mut() {
                expand_env(v);
            }
        }
        _ => {}
    }
}

fn expand_env_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let spec = &after[..end];
        let (name, default) = match spec.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (spec, None),
        };
        match std::env::var(name) {
            Ok(v) if !v.is_empty() => out.push_str(&v),
            _ => {
                if let Some(d) = default {
                    out.push_str(d);
                } else {
                    // Leave unknown references untouched so validation can flag them.
                    out.push_str(&rest[start..start + 2 + end + 1]);
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {}", path.display(), e))?;
        let cleaned = strip_json_comments(&raw);
        let mut value: serde_json::Value = serde_json::from_str(&cleaned)
            .map_err(|e| format!("invalid config {}: {}", path.display(), e))?;
        expand_env(&mut value);
        let mut cfg: Config = serde_json::from_value(value)
            .map_err(|e| format!("invalid config {}: {}", path.display(), e))?;
        cfg.config_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        cfg.finalize()?;
        Ok(cfg)
    }

    pub fn finalize(&mut self) -> Result<(), String> {
        if let Some(k) = self.server.api_key.take() {
            let k = k.trim().to_string();
            if !k.is_empty() {
                self.server.api_keys.push(k);
            }
        }
        let cleaned: Vec<String> = self
            .server
            .api_keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if cleaned.is_empty() {
            return Err("server.api_keys must contain at least one gateway API key".into());
        }
        self.server.api_keys = cleaned;

        if EngineMode::parse(&self.server.engine).is_none() {
            return Err(format!(
                "server.engine must be one of strata, unsloth, dynamic, basalt (got {:?})",
                self.server.engine
            ));
        }
        let mode = EngineMode::parse(&self.server.engine).unwrap();

        if self.engines.strata.enabled {
            validate_base_url("engines.strata.base_url", &self.engines.strata.base_url)?;
        }
        if self.engines.unsloth.enabled {
            validate_base_url("engines.unsloth.base_url", &self.engines.unsloth.base_url)?;
        }
        if self.engines.basalt.enabled {
            validate_base_url("engines.basalt.base_url", &self.engines.basalt.base_url)?;
        }
        for (name, ecfg) in [
            ("unsloth", &self.engines.unsloth),
            ("basalt", &self.engines.basalt),
        ] {
            if !ecfg.enabled {
                continue;
            }
            if !ecfg.unload_path.trim().is_empty()
                && !ecfg.unload_path.trim().starts_with('/')
            {
                return Err(format!("engines.{}.unload_path must start with '/'", name));
            }
            if !ecfg.unload_body.is_null() && !ecfg.unload_body.is_object() {
                return Err(format!(
                    "engines.{}.unload_body must be a JSON object (e.g. {{\"model_path\": \"{{model}}\"}})",
                    name
                ));
            }
            if ecfg.unload_timeout_seconds == 0 {
                return Err(format!(
                    "engines.{}.unload_timeout_seconds must be at least 1",
                    name
                ));
            }
        }
        if !self.engines.strata.enabled && !self.engines.unsloth.enabled && !self.engines.basalt.enabled {
            return Err("no engine is enabled (enable strata, unsloth or basalt)".into());
        }
        match mode {
            EngineMode::Strata if !self.engines.strata.enabled => {
                return Err("server.engine is \"strata\" but engines.strata is disabled".into())
            }
            EngineMode::Unsloth if !self.engines.unsloth.enabled => {
                return Err("server.engine is \"unsloth\" but engines.unsloth is disabled".into())
            }
            EngineMode::Basalt if !self.engines.basalt.enabled => {
                return Err("server.engine is \"basalt\" but engines.basalt is disabled".into())
            }
            _ => {}
        }
        if self.catalog.ready_poll_ms < 50 {
            self.catalog.ready_poll_ms = 50;
        }
        Ok(())
    }

    pub fn resolve_path(&self, p: &str) -> PathBuf {
        let path = Path::new(p);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.config_dir.join(path)
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        self.resolve_path(&self.catalog.log_dir)
    }

    pub fn cache_path(&self) -> PathBuf {
        self.resolve_path(&self.catalog.cache_file)
    }

    pub fn generic_cfg(&self, kind: crate::engine::EngineKind) -> &GenericEngineConfig {
        match kind {
            crate::engine::EngineKind::Strata => unreachable!("strata has its own config"),
            crate::engine::EngineKind::Unsloth => &self.engines.unsloth,
            crate::engine::EngineKind::Basalt => &self.engines.basalt,
        }
    }
}

fn validate_base_url(field: &str, url: &str) -> Result<(), String> {
    let u = url.trim();
    if u.is_empty() {
        return Err(format!("{} must not be empty", field));
    }
    if u.starts_with("https://") {
        return Err(format!(
            "{}: https is not supported by this lightweight build; engines must be reachable over http:// on localhost",
            field
        ));
    }
    if !u.starts_with("http://") {
        return Err(format!("{} must start with http:// (got {:?})", field, url));
    }
    Ok(())
}
