//! inference-gateway: a small OpenAI-compatible gateway that hot-swaps between
//! local inference engines (Strata profiles, Unsloth Studio, ...).
//!
//! Every engine listens on its own port. Model ids are namespaced per engine
//! (`strata-<profile-or-model>`, `unsloth-<model>`, ...) so identically named
//! models on different engines never collide.

mod config;
mod engine;
mod error;
mod log;
mod metrics;
mod sysmon;
mod tui;

use crate::config::{Config, EngineMode};
use crate::engine::{Catalog, EngineKind, Gateway, ModelEntry, Target, Upstream};
use crate::error::GatewayError;
use crossterm::tty::IsTty;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use tiny_http::{Header, Request, Response, Server, StatusCode};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Per-request log line, silenced when `server.log_requests` is false.
/// Engine lifecycle events (start/switch/stop) are always logged.
macro_rules! reqlog {
    ($gw:expr, $($arg:tt)*) => {
        if $gw.cfg.server.log_requests {
            log!($($arg)*);
        }
    };
}

fn usage() -> String {
    format!(
        "inference-gateway {}\n\
         OpenAI-compatible gateway that hot-swaps between Strata profiles and Unsloth Studio.\n\n\
         USAGE:\n\
         \x20 inference-gateway [OPTIONS] [CONFIG_PATH]\n\n\
         OPTIONS:\n\
         \x20 -c, --config <PATH>   Path to config JSON (default: $STRATA_GATEWAY_CONFIG or ./config.json)\n\
         \x20     --check           Validate the config and exit\n\
         \x20     --tui             Force the interactive dashboard (default: on when stdout is a terminal)\n\
         \x20     --no-tui          Plain line logging, never the dashboard\n\
         \x20 -h, --help            Show this help\n\
         \x20 -V, --version         Show version\n\n\
         ENDPOINTS (all but /health require a gateway API key):\n\
         \x20 GET  /health                     Gateway status (unauthenticated)\n\
         \x20 GET  /v1/models                  Models from all enabled engines, namespaced as <engine>/<model>\n\
         \x20 GET  /v1/models/<id>             Retrieve one model\n\
         \x20 GET  /v1/engine                  Current engine mode, active engine and discovered models\n\
         \x20 POST /v1/engine                  Set engine mode: {{\"engine\":\"strata|unsloth|dynamic|basalt\",\"profile\":\"...\",\"model\":\"...\"}}\n\
         \x20 *    /v1/...                     Proxied to the engine that owns the requested model (streams SSE)\n",
        VERSION
    )
}

struct Cli {
    config: Option<PathBuf>,
    check: bool,
    tui: Option<bool>,
}

fn parse_cli(args: &[String]) -> Result<Option<Cli>, String> {
    let mut cli = Cli {
        config: None,
        check: false,
        tui: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("inference-gateway {}", VERSION);
                return Ok(None);
            }
            "--check" => cli.check = true,
            "--tui" => cli.tui = Some(true),
            "--no-tui" => cli.tui = Some(false),
            "-c" | "--config" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--config requires a path".to_string())?;
                cli.config = Some(PathBuf::from(p));
            }
            other if other.starts_with("--config=") => {
                cli.config = Some(PathBuf::from(&other["--config=".len()..]));
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}' (try --help)", other));
            }
            other => cli.config = Some(PathBuf::from(other)),
        }
        i += 1;
    }
    Ok(Some(cli))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli(&args) {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };
    let config_path = cli
        .config
        .or_else(|| std::env::var_os("STRATA_GATEWAY_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("config.json"));

    // Loud, early breadcrumb: if the process dies before this appears, it never started.
    log!(
        "inference-gateway {} starting (config: {})",
        VERSION,
        config_path.display()
    );

    let cfg = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };
    if cli.check {
        println!(
            "config OK: {} (engine mode: {}, listen: {}:{}, engines: strata={} unsloth={} basalt={})",
            config_path.display(),
            cfg.server.engine,
            cfg.server.host,
            cfg.server.port,
            cfg.engines.strata.enabled,
            cfg.engines.unsloth.enabled,
            cfg.engines.basalt.enabled
        );
        return;
    }

    let gw = match Gateway::new(cfg) {
        Ok(g) => Arc::new(g),
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };

    let addr = format!("{}:{}", gw.cfg.server.host, gw.cfg.server.port);
    let server = match Server::http(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "error: cannot listen on http://{}: {} (is another process using the port?)",
                addr, e
            );
            std::process::exit(1);
        }
    };

    // Graceful shutdown: stop the engine process we own.
    let gw_sig = gw.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        log::set_tui_active(false);
        tui::restore_terminal();
        warnlog!("shutdown requested; stopping active engine");
        engine::shutdown(&gw_sig);
        std::process::exit(0);
    }) {
        warnlog!("could not install signal handler: {}", e);
    }

    log!(
        "inference-gateway {} listening on http://{} (config: {}, mode: {})",
        VERSION,
        addr,
        config_path.display(),
        gw.mode().as_str()
    );

    // Refresh the model catalog on boot so /v1/models is populated from the first request.
    engine::get_catalog(&gw, true);

    // Detect already-running engines in the background so startup is instant.
    let gw_detect = gw.clone();
    thread::spawn(move || {
        engine::startup_detect(&gw_detect);
    });

    // Interactive dashboard: on by default when attached to a terminal
    // (--tui forces it, --no-tui keeps plain line logging for services/pipes).
    let tui_on = cli.tui.unwrap_or_else(|| std::io::stdout().is_tty());
    if tui_on {
        start_tui(gw.clone());
    }

    // Explicit recv() loop instead of `for request in server.incoming_requests()`:
    // tiny_http's iterator ends *silently* on a fatal accept error (recv().ok()), which would
    // make main() return with no message. Log the reason instead.
    loop {
        match server.recv() {
            Ok(request) => {
                let gw = gw.clone();
                thread::spawn(move || {
                    handle(gw, request);
                });
            }
            Err(e) => {
                eprintln!("error: HTTP server stopped accepting requests: {}", e);
                break;
            }
        }
    }
    log!("inference-gateway request loop finished; exiting");
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Start the dashboard: a 1 Hz sampler thread (system stats + req/s ring) and
/// the ratatui render/input thread. Logging switches to the in-TUI log panel.
fn start_tui(gw: Arc<Gateway>) {
    let snap = Arc::new(std::sync::Mutex::new(sysmon::Snapshot::default()));
    let gw_s = gw.clone();
    let snap_s = snap.clone();
    thread::spawn(move || {
        use std::sync::atomic::Ordering;
        let mut sampler = sysmon::Sampler::new();
        let mut prev_total = gw_s.metrics.req_total.load(Ordering::Relaxed);
        loop {
            thread::sleep(std::time::Duration::from_secs(1));
            let total = gw_s.metrics.req_total.load(Ordering::Relaxed);
            gw_s.metrics.sample_per_sec(total.saturating_sub(prev_total));
            prev_total = total;
            *snap_s.lock().unwrap() = sampler.sample();
        }
    });
    thread::spawn(move || tui::run(gw, snap));
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn header_value(req: &Request, name: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().trim().to_string())
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

fn check_auth(gw: &Gateway, req: &Request) -> Result<(), GatewayError> {
    let mut presented: Option<String> = None;
    if let Some(auth) = header_value(req, "authorization") {
        let trimmed = auth.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            presented = Some(trimmed[7..].trim().to_string());
        } else if !trimmed.is_empty() {
            presented = Some(trimmed.to_string());
        }
    }
    if presented.is_none() {
        presented = header_value(req, "x-api-key");
    }
    let Some(key) = presented.filter(|k| !k.is_empty()) else {
        return Err(GatewayError::new(
            401,
            "missing_api_key",
            "missing API key: send `Authorization: Bearer <gateway-key>` or `x-api-key: <gateway-key>`",
        ));
    };
    if gw.cfg.server.api_keys.iter().any(|k| ct_eq(k, &key)) {
        Ok(())
    } else {
        Err(GatewayError::new(
            401,
            "invalid_api_key",
            "invalid API key: use one of the gateway keys from the gateway config (server.api_keys)",
        ))
    }
}

fn respond_json(req: Request, status: u16, value: &Value) -> std::io::Result<()> {
    let data = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(data).with_status_code(StatusCode(status));
    let _ = resp.add_header(Header::from_bytes("Content-Type", "application/json").unwrap());
    let _ = resp.add_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
    req.respond(resp)
}

fn respond_error(req: Request, err: &GatewayError) -> std::io::Result<()> {
    let data = serde_json::to_vec(&err.to_json()).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(data).with_status_code(StatusCode(err.status));
    let _ = resp.add_header(Header::from_bytes("Content-Type", "application/json").unwrap());
    if err.status == 401 {
        let _ = resp.add_header(Header::from_bytes("WWW-Authenticate", "Bearer").unwrap());
    }
    req.respond(resp)
}

fn read_body(req: &mut Request, max: usize) -> Result<Vec<u8>, GatewayError> {
    let mut buf = Vec::new();
    let mut reader = req.as_reader().take((max as u64).saturating_add(1));
    reader.read_to_end(&mut buf).map_err(|e| {
        GatewayError::new(
            400,
            "bad_request_body",
            format!("could not read request body: {}", e),
        )
    })?;
    if buf.len() > max {
        return Err(GatewayError::new(
            413,
            "payload_too_large",
            format!("request body exceeds server.max_body_bytes ({} bytes)", max),
        ));
    }
    Ok(buf)
}

fn active_json(gw: &Gateway) -> Value {
    let active = gw.active();
    match active {
        Some(a) => json!({
            "engine": a.engine.as_str(),
            "target": a.target,
            "profile": (if a.engine == EngineKind::Strata { Some(a.target.clone()) } else { None }),
            "model": a.live_model_id.clone().or_else(|| Some(a.target.clone())),
            "id": model_id_for_active(&a),
            "managed": a.managed,
            "started_at": a.started_at,
        }),
        None => Value::Null,
    }
}

fn model_id_for_active(a: &engine::Active) -> String {
    match a.engine {
        _ if a.target.is_empty() => String::new(),
        kind => engine::model_id(kind, &a.target),
    }
}

// ---------------------------------------------------------------------------
// request dispatch
// ---------------------------------------------------------------------------

fn handle(gw: Arc<Gateway>, request: Request) {
    let method = request.method().as_str().to_ascii_uppercase();
    let raw_url = request.url().to_string();
    let (raw_path, raw_query) = match raw_url.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (raw_url.clone(), None),
    };
    let path = percent_decode(&raw_path);

    // Health is unauthenticated.
    if path == "/health" || path == "/healthz" {
        if method != "GET" && method != "HEAD" {
            let _ = respond_error(
                request,
                &GatewayError::new(405, "method_not_allowed", "use GET /health"),
            );
            return;
        }
        let body = json!({
            "status": "ok",
            "object": "gateway.health",
            "service": "inference-gateway",
            "version": VERSION,
            "engine": gw.mode().as_str(),
            "mode": gw.mode().as_str(),
            "active": active_json(&gw),
            "uptime_seconds": crate::log::unix_now() - gw.started_at,
        });
        let _ = respond_json(request, 200, &body);
        return;
    }

    if path == "/" || path == "/v1" || path == "/v1/" {
        if let Err(e) = check_auth(&gw, &request) {
            let _ = respond_error(request, &e);
            return;
        }
        let body = json!({
            "object": "gateway",
            "service": "inference-gateway",
            "version": VERSION,
            "engine": gw.mode().as_str(),
            "endpoints": ["/health", "/v1/models", "/v1/models/<id>", "/v1/engine", "/v1/chat/completions", "/v1/completions", "/v1/embeddings"],
            "model_id_format": "<engine>-<profile-or-model>",
        });
        let _ = respond_json(request, 200, &body);
        return;
    }

    if !path.starts_with("/v1/") {
        let _ = respond_error(
            request,
            &GatewayError::new(404, "not_found", format!("unknown path '{}'", path)),
        );
        return;
    }

    if let Err(e) = check_auth(&gw, &request) {
        let _ = respond_error(request, &e);
        return;
    }

    let result: std::io::Result<()> = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/models") => handle_list_models(&gw, request, raw_query.as_deref()),
        ("GET", "/v1/engine") => handle_get_engine(&gw, request, raw_query.as_deref()),
        ("POST", "/v1/engine") => handle_set_engine(&gw, request),
        ("GET", p) if p.starts_with("/v1/models/") => {
            let id = &path["/v1/models/".len()..];
            handle_retrieve_model(&gw, request, id, raw_query.as_deref())
        }
        _ => handle_proxy(&gw, request, &method, &raw_path, raw_query.as_deref()),
    };
    if let Err(e) = result {
        warnlog!("{} {}: connection error while responding: {}", method, path, e);
    }
}

// ---------------------------------------------------------------------------
// /v1/models
// ---------------------------------------------------------------------------

fn query_has_refresh(query: Option<&str>) -> bool {
    query
        .map(|q| {
            q.split('&')
                .any(|kv| kv == "refresh=1" || kv == "refresh=true" || kv == "refresh")
        })
        .unwrap_or(false)
}

fn handle_list_models(
    gw: &Arc<Gateway>,
    req: Request,
    query: Option<&str>,
) -> std::io::Result<()> {
    let cat = engine::get_catalog(gw, query_has_refresh(query));
    let mode = gw.mode();
    let active = gw.active();
    let data: Vec<Value> = cat
        .entries
        .iter()
        .filter(|e| mode.allows(e.engine))
        .map(|e| {
            let mut v = engine::model_json(gw, e);
            if let Some(a) = &active {
                if a.engine == e.engine && a.target == e.target {
                    if let Some(o) = v.as_object_mut() {
                        o.insert("active".into(), json!(true));
                    }
                }
            }
            v
        })
        .collect();
    reqlog!(
        gw,
        "GET /v1/models -> {} model(s) (mode: {})",
        data.len(),
        mode.as_str()
    );
    respond_json(
        req,
        200,
        &json!({
            "object": "list",
            "data": data,
            "engine": mode.as_str(),
            "model_id_format": "<engine>-<profile-or-model>",
        }),
    )
}

fn handle_retrieve_model(
    gw: &Arc<Gateway>,
    req: Request,
    id: &str,
    _query: Option<&str>,
) -> std::io::Result<()> {
    let id = id.trim();
    let mode = gw.mode();
    // A lookup may need to start a launchable external engine to probe it; when this call starts
    // the engine just to answer, it is terminated again right after (listing-only probe).
    let resolved = engine::resolve_model_live(gw, mode, id, false);
    match resolved {
        Ok(entry) => respond_json(req, 200, &engine::model_json(gw, &entry)),
        Err(e) => respond_error(req, &e),
    }
}

// ---------------------------------------------------------------------------
// /v1/engine
// ---------------------------------------------------------------------------

fn handle_get_engine(
    gw: &Arc<Gateway>,
    req: Request,
    query: Option<&str>,
) -> std::io::Result<()> {
    let cat = engine::get_catalog(gw, query_has_refresh(query));
    respond_json(req, 200, &engine::engine_status_json(gw, &cat))
}

fn handle_set_engine(gw: &Arc<Gateway>, mut req: Request) -> std::io::Result<()> {
    let body = match read_body(&mut req, gw.cfg.server.max_body_bytes) {
        Ok(b) => b,
        Err(e) => return respond_error(req, &e),
    };
    let result = apply_engine_request(gw, &body);
    match result {
        Ok(v) => respond_json(req, 200, &v),
        Err(e) => respond_error(req, &e),
    }
}

fn apply_engine_request(gw: &Arc<Gateway>, body: &[u8]) -> Result<Value, GatewayError> {
    let v: Value = if body.iter().all(|b| b.is_ascii_whitespace()) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|e| {
            GatewayError::new(
                400,
                "invalid_json",
                format!("request body must be JSON: {}", e),
            )
        })?
    };
    let obj = v.as_object().ok_or_else(|| {
        GatewayError::new(
            400,
            "invalid_request",
            "request body must be a JSON object, e.g. {\"engine\":\"strata\",\"profile\":\"my-profile\"}",
        )
    })?;
    let engine_str = obj
        .get("engine")
        .or_else(|| obj.get("mode"))
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let profile_str = obj
        .get("profile")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model_str = obj
        .get("model")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let stop = obj.get("stop").and_then(|x| x.as_bool()).unwrap_or(false);

    if stop && engine_str.is_none() && profile_str.is_none() && model_str.is_none() {
        engine::stop_engine(gw)?;
        let cat = engine::get_catalog(gw, true);
        return Ok(engine::engine_status_json(gw, &cat));
    }

    // Resolve the requested mode.
    let mode = match &engine_str {
        Some(s) => EngineMode::parse(s).ok_or_else(|| {
            GatewayError::new(
                400,
                "invalid_engine",
                format!(
                    "unknown engine '{}'; expected one of: strata, unsloth, dynamic, basalt",
                    s
                ),
            )
        })?,
        None => {
            if let Some(m) = model_str.as_ref().or(profile_str.as_ref()) {
                // Infer the engine from the model name.
                let cat = engine::get_catalog(gw, true);
                let entry = resolve_any(&cat, m)?;
                match entry.engine {
                    EngineKind::Strata => EngineMode::Strata,
                    EngineKind::Unsloth => EngineMode::Unsloth,
                    EngineKind::Basalt => EngineMode::Basalt,
                }
            } else {
                gw.mode()
            }
        }
    };

    engine::switch_mode(gw, mode)?;

    // Optional: start a specific profile/model right away. Resolution here is launch-aware: an
    // unknown `<engine>-` model on a launchable external engine starts that engine first.
    if profile_str.is_some() || model_str.is_some() {
        let target: Target = if let Some(p) = &profile_str {
            if mode == EngineMode::Strata || mode == EngineMode::Dynamic {
                Target {
                    engine: EngineKind::Strata,
                    target: p.clone(),
                }
            } else if let Some(m) = &model_str {
                let entry = engine::resolve_model_live(gw, mode, m, true)?;
                Target {
                    engine: entry.engine,
                    target: entry.target,
                }
            } else {
                return Err(GatewayError::new(
                    400,
                    "invalid_request",
                    "`profile` only applies to the strata engine; use `model` for unsloth",
                ));
            }
        } else {
            let m = model_str.as_ref().unwrap();
            let entry = if mode == EngineMode::Strata && profile_str.is_none() {
                // Allow the bare profile name in addition to strata-<profile>.
                engine::resolve_model_live(gw, mode, m, true).or_else(|_| {
                    let cat = engine::get_catalog(gw, false);
                    cat.entries
                        .iter()
                        .find(|e| {
                            e.engine == EngineKind::Strata
                                && e.is_profile
                                && e.target.eq_ignore_ascii_case(m)
                        })
                        .cloned()
                        .ok_or_else(|| {
                            GatewayError::new(
                                404,
                                "model_not_found",
                                format!("profile or model '{}' not found", m),
                            )
                        })
                })?
            } else {
                engine::resolve_model_live(gw, mode, m, true)?
            };
            Target {
                engine: entry.engine,
                target: entry.target,
            }
        };
        let up = engine::ensure_target(gw, &target)?;
        log!(
            "POST /v1/engine started {} ({}) at {}",
            up.kind.as_str(),
            up.target,
            up.base_url
        );
    }

    let cat = engine::get_catalog(gw, true);
    Ok(engine::engine_status_json(gw, &cat))
}

/// Resolve a model id against every engine regardless of current mode.
fn resolve_any(cat: &Catalog, requested: &str) -> Result<ModelEntry, GatewayError> {
    engine::resolve_model(cat, EngineMode::Dynamic, requested).or_else(|e| {
        // Bare Strata profile names are accepted when unambiguous.
        let req = requested.trim();
        let hits: Vec<&ModelEntry> = cat
            .entries
            .iter()
            .filter(|x| x.engine == EngineKind::Strata && x.is_profile && x.target.eq_ignore_ascii_case(req))
            .collect();
        if hits.len() == 1 {
            Ok(hits[0].clone())
        } else {
            Err(e)
        }
    })
}

// ---------------------------------------------------------------------------
// proxying
// ---------------------------------------------------------------------------

fn handle_proxy(
    gw: &Arc<Gateway>,
    mut req: Request,
    method: &str,
    raw_path: &str,
    raw_query: Option<&str>,
) -> std::io::Result<()> {
    let body = match read_body(&mut req, gw.cfg.server.max_body_bytes) {
        Ok(b) => b,
        Err(e) => return respond_error(req, &e),
    };
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|h| {
            (
                h.field.as_str().as_str().to_string(),
                h.value.as_str().to_string(),
            )
        })
        .collect();

    let mut json_body: Option<Value> = None;
    let mut requested_model: Option<String> = None;
    let mut wants_stream = false;
    let trimmed = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &body[i..])
        .unwrap_or(&[]);
    if trimmed.first() == Some(&b'{') {
        if let Ok(v) = serde_json::from_slice::<Value>(trimmed) {
            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                let m = m.trim();
                if !m.is_empty() {
                    requested_model = Some(m.to_string());
                }
            }
            wants_stream = v.get("stream").and_then(|x| x.as_bool()).unwrap_or(false);
            json_body = Some(v);
        }
    }

    let mode = gw.mode();

    let (entry, up, fwd_body): (Option<ModelEntry>, Upstream, Vec<u8>) = match requested_model {
        Some(model) => {
            // Inference: an unknown `<engine>-` model whose engine is an external app that is not
            // running yet (e.g. the Unsloth Studio desktop app) is launched by the gateway to probe
            // it; once found, the engine stays online and `ensure_target` attaches to it below.
            let entry = match engine::resolve_model_live(gw, mode, &model, true) {
                Ok(e) => e,
                Err(e) => return respond_error(req, &e),
            };
            let target = Target {
                engine: entry.engine,
                target: entry.target.clone(),
            };
            let up = match engine::ensure_target(gw, &target) {
                Ok(u) => u,
                Err(e) => return respond_error(req, &e),
            };
            let upstream_model = upstream_model_name(&entry, &up);
            let mut new_body = body.clone();
            let rewrite = match entry.engine {
                EngineKind::Strata => gw.cfg.engines.strata.rewrite_model,
                _ => gw.cfg.generic_cfg(entry.engine).rewrite_model,
            };
            if rewrite {
                if let Some(Value::Object(map)) = json_body.as_mut() {
                    map.insert("model".into(), json!(upstream_model));
                    if let Ok(b) = serde_json::to_vec(&Value::Object(map.clone())) {
                        new_body = b;
                    }
                }
            }
            reqlog!(
                gw,
                "{} {} model '{}' -> {} '{}' (upstream model: {})",
                method,
                raw_path,
                model,
                up.kind.as_str(),
                up.target,
                upstream_model
            );
            (Some(entry), up, new_body)
        }
        None => {
            // No model in the body: use the active engine (when allowed) or the default target.
            let cat = engine::get_catalog(gw, false);
            let target = if gw.cfg.server.fallback_to_active_engine {
                match gw.active() {
                    Some(a) if mode.allows(a.engine) && !a.target.is_empty() => Some(Target {
                        engine: a.engine,
                        target: a.target,
                    }),
                    _ => engine::default_target(gw, mode, &cat),
                }
            } else {
                engine::default_target(gw, mode, &cat)
            };
            let Some(target) = target else {
                return respond_error(
                    req,
                    &GatewayError::new(
                        400,
                        "model_required",
                        format!(
                            "no model given and no default {} target is configured",
                            mode.as_str()
                        ),
                    ),
                );
            };
            let up = match engine::ensure_target(gw, &target) {
                Ok(u) => u,
                Err(e) => return respond_error(req, &e),
            };
            // A JSON body without "model" (e.g. {"messages": [...]}) gets the engine's
            // default model name injected, since both Strata and Unsloth expect one.
            let mut new_body = body.clone();
            let mut injected: Option<String> = None;
            if let Some(Value::Object(map)) = json_body.as_mut() {
                if !map.contains_key("model") {
                    let m = up
                        .live_model_id
                        .clone()
                        .unwrap_or_else(|| up.target.clone());
                    map.insert("model".into(), json!(m));
                    injected = Some(m);
                    if let Ok(b) = serde_json::to_vec(&Value::Object(map.clone())) {
                        new_body = b;
                    }
                }
            }
            reqlog!(
                gw,
                "{} {} (no model in body) -> {} '{}'{}",
                method,
                raw_path,
                up.kind.as_str(),
                up.target,
                injected
                    .map(|m| format!(" (injected model '{}')", m))
                    .unwrap_or_default()
            );
            (None, up, new_body)
        }
    };
    let _ = entry;

    // Count this request as in-flight for the whole round (response/SSE included).
    // A later engine switch drains this to zero before stopping the engine, so a live
    // response is never cut off; concurrent switch requests queue behind it.
    let _serving = engine::begin_serving(gw);
    forward(
        gw,
        req,
        method,
        &up,
        raw_path,
        raw_query,
        &fwd_body,
        wants_stream,
        &headers,
    )
}

/// The model name sent upstream in the JSON body.
fn upstream_model_name(entry: &ModelEntry, up: &Upstream) -> String {
    match entry.engine {
        EngineKind::Strata => {
            if !entry.is_profile {
                // The client asked for a model name / alias of the profile; pass it through.
                entry.source_id.clone()
            } else {
                up.live_model_id
                    .clone()
                    .or_else(|| entry.root.clone())
                    .unwrap_or_else(|| entry.target.clone())
            }
        }
        _ => entry.target.clone(),
    }
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// Stream a response to the client with chunked transfer encoding, flushing after
/// every chunk read from `reader`, so server-sent events reach the client immediately.
fn respond_stream_chunked(
    req: Request,
    status: u16,
    headers: &[(String, String)],
    mut reader: impl Read,
    usage_metrics: Option<&metrics::Metrics>,
) -> std::io::Result<()> {
    let mut scanner = metrics::SseUsageScanner::new();
    let mut w = req.into_writer();
    let reason = http_reason(status);
    let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason);
    for (name, value) in headers {
        if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
            continue;
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    w.write_all(head.as_bytes())?;
    w.flush()?;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if let Some(m) = usage_metrics {
            scanner.feed(&buf[..n], m);
        }
        let mut chunk = Vec::with_capacity(n + 24);
        chunk.extend_from_slice(format!("{:x}\r\n", n).as_bytes());
        chunk.extend_from_slice(&buf[..n]);
        chunk.extend_from_slice(b"\r\n");
        w.write_all(&chunk)?;
        w.flush()?;
    }
    w.write_all(b"0\r\n\r\n")?;
    w.flush()
}

const HOP_BY_HOP: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "proxy-connection",
    "upgrade",
    "te",
    "trailer",
    "authorization",
    "x-api-key",
    "origin",
    "accept-encoding",
];

fn forward(
    gw: &Arc<Gateway>,
    req: Request,
    method: &str,
    up: &Upstream,
    raw_path: &str,
    raw_query: Option<&str>,
    body: &[u8],
    wants_stream: bool,
    client_headers: &[(String, String)],
) -> std::io::Result<()> {
    let mut url = engine::join_url(&up.base_url, raw_path);
    if let Some(q) = raw_query {
        if !q.is_empty() {
            url.push('?');
            url.push_str(q);
        }
    }
    let mut ureq_req = gw.agent.request(method, &url);
    for (name, value) in client_headers {
        if HOP_BY_HOP.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        ureq_req = ureq_req.set(name, value);
    }
    // Always use the engine's own key; the client's key never reaches the engine.
    if !up.api_key.is_empty() {
        ureq_req = ureq_req.set("Authorization", &format!("Bearer {}", up.api_key));
    }
    let has_body = !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH");
    gw.metrics.note_request(&up.target);
    let result = if has_body {
        ureq_req.send_bytes(body)
    } else {
        ureq_req.call()
    };
    let resp = match result {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(t)) => {
            gw.metrics.note_result(false);
            return respond_error(
                req,
                &GatewayError::new(
                    502,
                    "upstream_unreachable",
                    format!(
                        "{} at {} is not reachable: {} (the engine may have stopped; the next request will restart it)",
                        up.kind.as_str(),
                        up.base_url,
                        t
                    ),
                ),
            );
        }
    };

    let status = resp.status();
    gw.metrics.note_result(status < 400);
    let content_type = resp.header("content-type").unwrap_or("").to_string();
    let is_sse = content_type.to_ascii_lowercase().contains("text/event-stream")
        || (wants_stream && (200..300).contains(&status));

    let mut out_pairs: Vec<(String, String)> = Vec::new();
    for name in resp.headers_names() {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "transfer-encoding" | "connection" | "content-length" | "keep-alive" | "trailer" | "upgrade"
        ) {
            continue;
        }
        for value in resp.all(&name) {
            out_pairs.push((name.clone(), value.to_string()));
        }
    }

    if is_sse {
        out_pairs.push(("Cache-Control".into(), "no-cache".into()));
        out_pairs.push(("X-Accel-Buffering".into(), "no".into()));
        // tiny_http's Response::new(..., None, ...) funnels the body through a chunked
        // encoder with its own buffer, which delays SSE tokens. Write the chunked
        // response directly on the connection writer and flush after every read instead.
        return respond_stream_chunked(req, status, &out_pairs, resp.into_reader(), Some(&gw.metrics));
    }

    let mut out_headers: Vec<Header> = Vec::new();
    for (name, value) in &out_pairs {
        if let Ok(h) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            out_headers.push(h);
        }
    }

    let mut buf = Vec::new();
    if let Err(e) = resp.into_reader().read_to_end(&mut buf) {
        warnlog!(
            "{} `{}` failed while reading response: {}",
            up.kind.as_str(),
            up.target,
            e
        );
        return respond_error(
            req,
            &GatewayError::new(
                502,
                "upstream_read_failed",
                format!(
                    "{} at {} closed the connection while sending its response: {}",
                    up.kind.as_str(),
                    up.base_url,
                    e
                ),
            ),
        );
    }
    // Count tokens when the engine reports them (OpenAI `usage` object).
    if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
        metrics::note_usage(&gw.metrics, &v);
    }
    let mut response = Response::from_data(buf).with_status_code(StatusCode(status));
    for h in out_headers {
        let _ = response.add_header(h);
    }
    req.respond(response)
}
