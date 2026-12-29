# inference-gateway

A small, dependency-light Rust gateway that exposes one OpenAI-compatible endpoint in front of
local inference engines and hot-swaps between them on demand.

Supported engines (v1):

| Engine | Default port | How the gateway drives it |
|---|---|---|
| **Strata** (`Niko1221/Strata`) | `8095` | `strata profile list --output json` for profiles, `strata serve --profile <name>` to start; before switching: `POST /unload?wait=1`, then terminate the process, then start the new profile |
| **Unsloth Studio** | `8888` | two modes: **desktop app** (`"external": true`): attach to the running app, or launch it via `start_command` when it is closed; hot-switch models by rewriting `model` (the app loads them); it stays online until you switch away or quit. When leaving it: `POST /api/inference/unload` for the resident model, then stop the Studio process (`taskkill /IM unsloth-studio.exe /T /F`), then kill the port listener if still up. Or **managed CLI**: `unsloth run --model <id> ...` to start, terminate the process to switch (no unload API). Models come from `GET /v1/models` (+ optional `models_command`, static list, disk cache) |
| **Basalt** | `8090` | placeholder only in v1 (disabled in the example config; generic engine support exists if you fill in its commands) |

Every engine runs on its own port. The gateway discovers what is running by probing those ports
(and can adopt an engine that was already running before the gateway started), and it owns the
processes it starts: unload -> terminate -> start.

## Quick start

```sh
# 1. copy and edit the config (plain JSON with // and # comments, no trailing commas)
cp config.example.json config.json          # generic; config.windows.example.json for a Windows host

# 2. check it
./inference-gateway --check --config config.json

# 3. run (default config path is ./config.json, or set STRATA_GATEWAY_CONFIG)
./inference-gateway --config config.json
```

Prebuilt binaries live in `dist/` (built locally, not committed to git):

- `dist/inference-gateway-linux-x86_64` - static Linux executable (musl, no runtime dependencies)
- `dist/inference-gateway-windows-x86_64.exe` - Windows executable (static CRT, no redistributables)

On Windows, copy `inference-gateway-windows-x86_64.exe` and a config (start from
`config.windows.example.json`, renamed to `config.json`) into one folder and run
`.\inference-gateway-windows-x86_64.exe`. Set your upstream keys in the environment
(`STRATA_API_KEY`, `UNSLOTH_API_KEY`) or directly in the config - do not commit real keys.

Try it:

```sh
curl http://127.0.0.1:8080/health

curl -H "Authorization: Bearer gw-change-me-please" http://127.0.0.1:8080/v1/models

# Strata: switches to profile qwen4-35b (unload -> terminate -> strata serve --profile qwen4-35b)
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer gw-change-me-please" -H "Content-Type: application/json" \
  -d '{"model":"strata-qwen4-35b","messages":[{"role":"user","content":"hi"}]}'

# Unsloth: switches from Strata to Unsloth with model qwen4-35b (stops Strata first;
# with "external": true the Unsloth Studio desktop app hot-loads qwen4-35b on request)
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer gw-change-me-please" -H "Content-Type: application/json" \
  -d '{"model":"unsloth-qwen4-35b","stream":true,"messages":[{"role":"user","content":"hi"}]}'
```

## Model names are namespaced per engine

The same model name may exist on more than one engine (for example `qwen4-35b` on Unsloth and a
Strata profile `qwen4-35b`). The gateway therefore always lists **engine-prefixed ids** of the form
`<engine>-<name>`: the raw model name is rewritten with the engine prefix, so the id in `/v1/models`
tells you exactly which engine and model you are calling. For example, `qwen4-35b-a3b` on Unsloth is
listed as `unsloth-qwen4-35b-a3b`, while the same name on Strata is `strata-qwen4-35b-a3b`.

| Id form | Meaning |
|---|---|
| `strata-<profile>` | A Strata profile (from `strata profile list --output json`). Requesting it starts/switches to that profile. |
| `strata-<model-name-or-alias>` | The actual model name or alias that belongs to a Strata profile (from the profile's run config `model_name` / `arch` / `aliases`, or learned from live `/v1/models`). Routed to its profile; the alias is passed through to Strata. |
| `unsloth-<model-id>` | A model id Unsloth Studio serves (the raw id may itself contain `/`, e.g. raw `org/model` is listed as `unsloth-org/model`). |

Example `/v1/models` output (dynamic mode):

```json
{"object":"list","data":[
  {"id":"strata-qwen4-35b","object":"model","owned_by":"strata","engine":"strata","profile":"qwen4-35b","root":"qwen4-35b-a3b","status":"unloaded","active":true},
  {"id":"strata-qwen35moe","object":"model","owned_by":"strata","engine":"strata","profile":"qwen35moe","status":"unloaded"},
  {"id":"strata-qwen4-35b-a3b","object":"model","owned_by":"strata","engine":"strata","profile":"qwen4-35b","alias_of":"strata-qwen4-35b","status":"unloaded"},
  {"id":"unsloth-qwen4-35b","object":"model","owned_by":"unsloth","engine":"unsloth","upstream_id":"qwen4-35b","status":"configured"}
]}
```

Rules:

- Use the prefixed id exactly as `/v1/models` returns it. The older slash form is still accepted on
  input for compatibility (`strata/<profile>`, `unsloth/<model-id>`).
- A **bare name** that matches exactly one engine target (e.g. `qwen35moe` or `llama3-8b`) also works.
- A bare name that matches several engines (e.g. `qwen4-35b` exists under both `strata-` and `unsloth-`)
  is rejected with `400 ambiguous_model` and the message names the full ids to use
  (`strata-qwen4-35b`, `unsloth-qwen4-35b`).
- The `model` field in forwarded JSON bodies is rewritten to what the engine expects:
  - Strata profile request -> the live model name reported by Strata's `/v1/models` (e.g. `qwen4-35b-a3b`);
    alias request -> the alias name.
  - Unsloth -> the raw Unsloth model id.
- `/v1/models` in **dynamic** mode lists every enabled engine's models; in **strata** / **unsloth** /
  **basalt** mode it lists only that engine's models and requests for other engines' models return 404
  (with a message telling you how to switch).
- `GET /v1/models?refresh=1` bypasses the catalog cache (`catalog.ttl_seconds`).

## HTTP API

All endpoints except `/health` require a **gateway** API key: `Authorization: Bearer <key>` or
`x-api-key: <key>` (configured in `server.api_keys` / `server.api_key`). The gateway never forwards
the client's key upstream; it sends each engine's own `engines.<engine>.api_key`.

| Method | Path | Description |
|---|---|---|
| GET | `/health` | Unauthenticated status: mode, active engine, uptime. |
| GET | `/v1/models` | Namespaced model catalog for the current mode. |
| GET | `/v1/models/<id>` | One model entry (`/` in the id may be raw or `%2F`-encoded). |
| GET | `/v1/engine` | Current mode, active engine/target, per-engine running state, live models, known models. |
| POST | `/v1/engine` | Change mode and optionally start a profile/model immediately (see below). |
| any | `/v1/...` (other) | Proxied to the engine owning `model` in the JSON body; response bytes and upstream error statuses/bodies are passed through; SSE streams are relayed chunk by chunk. |

### `POST /v1/engine`

```jsonc
{"engine": "strata"}                                // switch mode (lazy start on next request)
{"engine": "unsloth"}                               // stops a running Strata (unload + terminate)
{"engine": "dynamic"}                               // all enabled engines, namespaced ids
{"engine": "strata", "profile": "qwen4-35b"}        // switch mode and start that profile now
{"engine": "unsloth", "model": "unsloth-llama3-8b"} // switch mode and start that model now
{"engine": "dynamic", "model": "strata-qwen4-35b"}  // dynamic mode + start that target now
{"stop": true}                                      // stop the active engine, leave none running
```

- Setting a mode that does not allow the running engine stops it (e.g. `strata` -> `unsloth` stops Strata).
- `basalt` returns `400 engine_unavailable` unless `engines.basalt.enabled` is true.
- Response: the same document as `GET /v1/engine`.

### Request without a `model`

JSON bodies without a `model` field go to the active engine (if allowed in the current mode), or to
the mode's default target (`engines.strata.default_profile` / first Strata profile, then
`engines.unsloth.default_model` / first known Unsloth model), and the engine's model name is injected
into the forwarded JSON. `server.fallback_to_active_engine` prefers the active engine when set.

## How switching works

**Strata -> another Strata profile**

1. `POST <strata base_url>/unload?wait=1` with `Authorization: Bearer <strata key>`, `Content-Type: application/json`,
   body `{}` and no `Origin` header. Busy/error responses are logged and the switch continues.
2. Terminate the Strata process: signal `SIGTERM`, wait up to `catalog.stop_timeout_seconds`, then kill.
   On Windows `taskkill /PID <pid> /T /F`. If the gateway did not spawn Strata (it adopted a running
   instance), it finds the PID listening on the Strata port (`ss`/`lsof` on Linux, `netstat -ano` on
   Windows) and stops it.
3. Start `engines.strata.start_command` with `{profile}` substituted; stdout/stderr go to `<log_dir>/strata.log`.
   On Windows Strata runs in its **own visible console window** (`cmd /C start /WAIT`) so you can watch its
   status output (model loading, VRAM usage, readiness) live; its output then appears in that window
   instead of strata.log. All other engine spawns stay hidden.
4. Wait for readiness: `GET <base_url><ready_path>` (default `/health`) until `"loaded": true`. If
   Strata reports `"loaded": false` but `/v1/models` already lists a model (lazy/idle-unloaded
   profile), it counts as ready when `require_loaded` is true. The child exiting early or the timeout
   (`ready_timeout_seconds`) aborts with a clear error including the log tail.

**Strata <-> Unsloth, or Unsloth model -> Unsloth model**

For a **managed** generic engine (`"external": false`, the default):

1. Run `engines.<engine>.stop_command` if configured (`{model}` substituted).
2. Terminate the process (no unload API on Unsloth; Strata's unload API is called when Strata is the one being stopped).
3. Start `start_command` with `{model}` substituted (the raw upstream model id), log to `<log_dir>/<engine>.log`.
4. Poll `GET <base_url><ready_path or models_path>` until the requested model appears in the list
   (or, if `ready_require_model` is false, until the endpoint answers). If the engine keeps answering
   but never lists the model, the gateway logs a warning and proceeds after the timeout instead of
   giving up; if it never answers, it aborts with the log tail.

**Unsloth Studio desktop app (external engine, `"external": true`)**

- The gateway **attaches** when the app is already reachable. If it is **not** reachable and
  `start_command` is set, the gateway **launches** the app (the Unsloth Studio desktop exe) and waits
  for its server to answer; the request that triggered this waits for the launch. With an empty
  `start_command` the gateway never launches it and a request while it is closed returns
  `502 engine_not_running`. Static `models` / disk cache always populate `/v1/models`.
- Once up (launched by the gateway or already running) it **stays online** while you keep using it —
  it is only stopped when you switch to another engine or quit the gateway.
- Model changes on the same engine (and `POST /v1/engine` with another `model`) only rewrite `model`
  in the forwarded request; the app hot-loads that model on demand ("Switch model by request" in
  Unsloth Studio). No unload call, no process stop, no restart happens on a model hot-switch.
- **Leaving Unsloth** (request for a Strata/other-engine model, mode switch that disallows Unsloth,
  `POST /v1/engine {"stop": true}`, or gateway shutdown) runs, in order:
  1. `POST <base_url>/api/inference/unload` with `Authorization: Bearer <unsloth key>` and body
     `{"model_path": "<resident raw model id>"}` (from `unload_path`/`unload_body`), awaited until
     the full response arrives. The resident model is what live `/v1/models` reports as
     `loaded: true` (falling back to the active target). Unload errors are logged and the stop
     continues anyway.
  2. `stop_command`, if configured: for the desktop app on Windows
     `taskkill /IM unsloth-studio.exe /T /F` (terminates the app and its backend child; Unsloth
     Studio has no HTTP API to stop/start only its serving server while keeping the app open).
  3. If something is still listening on the engine port, kill the listener PID (`taskkill /PID <pid> /T /F`
     on Windows, SIGTERM/SIGKILL on Unix) and wait up to `catalog.stop_timeout_seconds` for the port
     to close.
- The gateway adopts the running app when it is reachable, even if it was started after the gateway.

**Model discovery / probing.** Strata's profiles and model names are listed from the command line
(`strata profile list`) with no process. Unsloth has no such CLI, so its model list comes from
`GET /v1/models` — which requires the app to be running. The catalog therefore attaches to a running
app and otherwise serves the persisted disk cache; a plain `/v1/models` list refresh does **not**
boot the app (that would pop a GUI window and block the listing). Instead:

- An **inference request** (chat/completions/...) for an `unsloth-...` model that is not known yet
  makes the gateway **launch the app**, wait for its server, refresh the catalog, and resolve. When
  the model is found the app **stays online** for inference.
- A **`/v1/models/<id>` lookup** may also launch the app to probe it, but that launch is
  **terminated again right after** the answer (it was started only to probe/list).
- If the requested model is **not** on the engine even after launching, the gateway terminates the
  app again and answers `404 model_not_found` listing what the engine actually serves.
- Either way the discovered models are kept in the disk cache, so later `/v1/models` listings and
  requests work without the app running (and a later inference request relaunches it on demand).

To seed the cache the very first time, either open Unsloth Studio once, send any `unsloth-...`
request, or look one up via `/v1/models/<id>`.

Switches are serialized: concurrent requests wait for the current switch to finish, then the
requested target is re-checked in case it is already loaded. Concurrent requests for the same
target coalesce into one running engine. A switch also **never cuts off a live response**: before
stopping the running engine the gateway drains in-flight requests (responses and SSE streams
included) and the switching request queues behind them, bounded by
`catalog.switch_drain_timeout_seconds` (default 120 s; 0 restores immediate switching).
A model hot-switch on the same external engine stops nothing, so it never drains.

**Startup detection**: in the background right after binding its port, the gateway probes every
enabled engine's `/v1/models` and adopts what is running (Strata profile identified from the learned
cache, profile run configs, or `default_profile`/first profile). Adopted processes are reported with
`"managed": false`.

**Shutdown** (`Ctrl+C` / SIGINT / SIGTERM): the active engine is unloaded (Strata `/unload?wait=1`;
an external engine via its `unload_path`) and terminated. For an external Unsloth Studio the app
process is stopped as described above.

## Configuration reference

See `config.example.json` for annotated samples (both `//` and `#` comments are supported outside
strings; `${VAR}` / `${VAR:-default}` in any string is expanded from the environment, handy for keys).

- `server`: `host`, `port`, `api_keys` / `api_key` (client keys), `engine` (initial mode), `max_body_bytes`,
  `request_timeout_seconds`, `connect_timeout_seconds`, `log_requests`, `fallback_to_active_engine`.
- `catalog`: `ttl_seconds`, `cache_file` (persisted `gateway-cache.json`: profiles, learned
  model-name -> profile map, Unsloth/Basalt models), `log_dir`, `stop_timeout_seconds`, `ready_poll_ms`,
  `probe_timeout_seconds` (read timeout for probing an engine's `/v1/models`; a stopped engine still
  fails fast on connect). Relative paths resolve against the config file's directory.
- `engines.strata`: `enabled`, `base_url`, `api_key`, `profiles_command`, `start_command` (`{profile}`),
  `profiles` (static list), `default_profile`, `unload_path`, `unload_timeout_seconds`, `models_path`,
  `ready_path`, `ready_timeout_seconds`, `require_loaded`, `rewrite_model`.
- `engines.unsloth` / `engines.basalt` (generic): `enabled`, `base_url`, `api_key`, `external`
  (`true`: run as a long-lived app — attach when reachable, launch via `start_command` when not,
  hot-switch models by request, stay online until you switch away or quit; leaving it unloads via API
  then stops the process; default `false`), `start_command` (`{model}`; for `external` engines this
  launches the app when it is not reachable, e.g. the Unsloth Studio desktop exe),
  `stop_command` (`{model}`; for external engines run after unload to stop the app, e.g.
  `["taskkill", "/IM", "unsloth-studio.exe", "/T", "/F"]`), `unload_path`, `unload_body` (JSON
  template, `{model}` substituted in strings; e.g. `{"model_path": "{model}"}`), `unload_timeout_seconds`,
  `models`, `default_model`, `models_command`, `models_path`, `ready_path` (defaults to `models_path`),
  `ready_timeout_seconds`, `ready_require_model`, `rewrite_model`.
- Upstream URLs must be `http://` (the binary is built without TLS to stay small; engines are local).

On Windows, if a configured program is a `.cmd`/`.bat` shim (for example `strata.cmd` installed by
pip/uv), it is launched through `cmd /C` automatically when the bare name is not an executable.

Logs: the gateway logs to stdout/stderr; engine output goes to `<log_dir>/strata.log` /
`unsloth.log` (truncated on each start).

## Terminal dashboard (TUI)

When stdout is a terminal (or with `--tui`), the gateway shows an interactive btop-style
dashboard instead of plain log lines (`--no-tui` forces plain logging, e.g. for services):

- **Header**: version, listen address, mode, uptime; the active engine/model line shows the
  loaded live model id, how many requests are serving and how many are queued behind a switch.
- **CATALOG**: all namespaced model ids with state (`>` active, `*` loaded, `-` idle).
  Long catalogs scroll with `↑`/`↓`, `PgUp`/`PgDn`, `Home` and `End`.
- **TRAFFIC**: in-flight, queued, totals ok/err, token in/out (counted from the engines' OpenAI
  `usage` objects - JSON bodies and SSE `usage` chunks; engines that do not report usage show 0),
  last model, and a req/s sparkline (2 min).
- **SYSTEM**: total + per-core CPU utilisation, RAM (used + free), per-GPU name, temp,
  utilisation and VRAM used/total (via `nvidia-smi`, or AMD sysfs on Linux; "n/a" when neither
  is available). Percentages and GPU temperatures are colour-coded (green / yellow / red).
- **LOG**: the tail of the normal log stream (warnings highlighted).

The middle panels and their bars scale with the terminal size instead of staying fixed to the
left/top corner. On Windows, aggregate CPU uses `GetSystemTimes`; per-core utilisation uses
`NtQuerySystemInformation` with `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` when that is
available, and the core list shows more cores in taller terminals.

Keys: `q` quit (same graceful shutdown as Ctrl+C), `r` refresh the catalog, `s` stop the active
engine and `m` cycle engine mode - both ask for a second press to confirm.

## Building

Requires Rust (stable).

```sh
cargo build --release                          # host build: target/release/inference-gateway
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl   # static Linux binary
```

Windows cross-build from Linux (`x86_64-pc-windows-msvc` target, `rust-lld` + an MSVC CRT/SDK
import-library sysroot, static CRT):

```sh
rustup target add x86_64-pc-windows-msvc
scripts/build-windows.sh [path-to-windows-msvc-sysroot]   # -> dist/inference-gateway-windows-x86_64.exe
```

The script header has the download/extract commands for the `windows-msvc-sysroot` import libraries
(that is how `dist/inference-gateway-windows-x86_64.exe` was built). The old MinGW-w64
(`x86_64-pc-windows-gnu`) cross build was dropped: binaries from it crashed at startup with
`0xC0000005` on Windows 11 even for a hello-world. The MSVC binary only imports standard Windows
system DLLs (KERNEL32, ntdll, api-ms-win-core-synch-l1-2-0, bcryptprimitives, WS2_32); no VC++
redistributable or MinGW runtime DLLs are needed.

## Tests

The project is validated by five Python end-to-end suites (191 checks total) that run against
Python mocks of both engines - a mock `strata` CLI/HTTP server mimicking Strata's profile list JSON,
`/health`, strict `/v1/models`, `/unload?wait=1` rules and `/v1/chat/completions` (JSON + SSE), and a
mock `unsloth` CLI/HTTP server (multi-model hot-load mode plus the Studio `/api/inference/unload` and
`/models/unload` endpoints) - covering config validation, auth, the namespaced catalog, mode
restrictions, `/v1/engine` modes/start/stop, cold start, switch ordering (unload -> terminate ->
start), upstream key isolation, incremental SSE, model rewriting, cache persistence, adoption of
externally started engines, external-app launch/probe lifecycles and graceful shutdown. The suites
are part of development and are not shipped in this repository.

Coverage by suite: `e2e` (109 checks) - config validation (comments, env expansion), auth
(Bearer / x-api-key), namespaced catalog and collisions, non-dynamic mode restrictions,
`POST /v1/engine` modes/immediate start/stop, cold start, switch ordering (unload -> terminate ->
start), upstream key isolation (the client key never reaches an engine), incremental SSE delivery,
lazy-load profiles, model rewriting, upstream error passthrough, cache persistence, graceful
shutdown; `adoption` (13) - adopting an already-running Strata process, routing to it without
spawning a second one, model-less default routing, stopping the adopted process (unload + kill by
port PID) when switching to Unsloth; `external` (61) - the Unsloth Studio desktop-app mode
(`engines.unsloth.external: true`): clear `engine_not_running` when closed, learning live models,
`model` rewrites for hot loads (JSON and SSE) without restarts or unloads, unload-then-terminate
ordering on engine switch / mode switch / `{"stop": true}` / shutdown, re-attaching after the user
relaunches Studio, cached listing while closed; `launch` (8) - launch-on-demand for a not-yet-known
`unsloth-...` model, kept online for inference; `probe` (8) - probe-only launches for
`/v1/models/<id>` lookups, terminated right after the answer.

For building and extending this project with an AI agent, see `AGENTS.md`.

## Notes and limitations

- **Basalt** is a placeholder in v1: its config block is commented out and mode `basalt` is only
  accepted when `engines.basalt.enabled` is true.
- **On-host verification**: the gateway has been validated against real engines on a Windows 11 host
  (Strata 0.2.44 + Unsloth Studio Desktop, test plan Phases 0-2): cold start, profile switch,
  alias routing, SSE, upstream key isolation, adoption of a manually started engine, crash recovery
  and graceful shutdown all pass. Launch Strata with a free port (example uses `--port 8095`); if a
  real engine differs from the mocks (e.g. key handling, `/health` shape), check `<log_dir>/*.log`,
  then adjust `start_command`, `models_path` / `ready_path`, or the keys in `config.json`.
- Unsloth Studio desktop app: create an API token in **Settings -> API & Deploy** and put it in
  `engines.unsloth.api_key` (or `${UNSLOTH_API_KEY}`); configure `"external": true` and set
  `start_command` to the desktop exe (see `config.windows.example.json`) so the gateway can launch it when it
  is closed. Enable **Switch model by request** in Unsloth Studio if you want the gateway to be able
  to change models by name, and allow model switching on the token. The CLI `unsloth run` prints a
  generated key at startup; if that key changes per run, managed mode needs the app's stable token
  instead (or use external mode). Until the key matches, the gateway falls back to the static model
  list, `models_command`, and the disk cache for `/v1/models`, and requests get Unsloth's 401 passed
  through. In external mode the token is also used for `POST /api/inference/unload` when leaving
  Unsloth; `stop_command` stops the desktop app process.
- There is one active engine at a time: a request that switches engines terminates the previous engine
  (unloading it first: Strata via `/unload?wait=1`, external Unsloth Studio via `/api/inference/unload`
  then `stop_command`); in-flight requests are drained first (`catalog.switch_drain_timeout_seconds`,
  default 120s), so a live stream is not cut off by a switch. Switching back
  to Unsloth re-launches it via `start_command` (or attaches if you opened it yourself).
- The Windows executable is cross-compiled on Linux (see `scripts/build-windows.sh`) and has been
  run on a real Windows 11 host: `taskkill`, `netstat` PID lookup, `cmd /C` shim launch and the
  desktop-app stop sequence were all exercised there.
- The catalog caches for `catalog.ttl_seconds` (default 30s); newly created Strata profiles show up on
  the next refresh (`GET /v1/models?refresh=1` to force).
- `https://` engine URLs are rejected at config load (no TLS in the binary).
