# AGENTS.md — instructions for AI agents

This file tells an AI agent how to build, configure, test and extend this repository.

## What this project is

`inference-gateway` is a single static Rust binary exposing one OpenAI-compatible HTTP API
in front of local inference engines (Strata, Unsloth Studio, generic engines) and
hot-swapping between them on demand. Model ids are namespaced `<engine>-<name>`.
Full behaviour is documented in `README.md`; the config reference is `config.example.json`
(generic) and `config.windows.example.json` (Windows host with Strata + Unsloth Studio).

## Repository layout

```
src/               Rust source:
  main.rs                  HTTP server, proxying, CLI
  engine.rs                catalog/discovery, engine lifecycle (start/switch/drain/stop)
  config.rs                config loading/validation, env expansion
  error.rs                 OpenAI-style JSON errors
  log.rs                   timestamped logging + in-memory ring for the TUI log panel
  metrics.rs               traffic counters, OpenAI usage extraction (JSON + SSE)
  sysmon.rs                system stats for the TUI (CPU/RAM/GPU; procfs/sysfs, nvidia-smi,
                           GlobalMemoryStatusEx / GetSystemTimes, NtQuerySystemInformation)
  tui.rs                   ratatui dashboard (auto-on for terminals; --tui/--no-tui)
config.example.json          annotated example config, cross-platform
config.windows.example.json  annotated example config for a Windows host
scripts/build-windows.sh     Windows cross-build (MSVC target + sysroot)
dist/                        built binaries (gitignored, not committed)
```

## Build

Requires Rust stable (`rustup` recommended).

```sh
cargo build --release                                   # host build
cargo build --release --target x86_64-unknown-linux-musl   # static Linux binary
scripts/build-windows.sh [sysroot]                      # Windows exe (see script header)
```

Do **not** use the MinGW `x86_64-pc-windows-gnu` toolchain: its binaries crash at startup
(`0xC0000005` in std TLS init) on recent Windows 11. Use `x86_64-pc-windows-msvc` with
`rust-lld`, static CRT (`-C target-feature=+crt-static`) and a `windows-msvc-sysroot`
import-library directory — that is what `scripts/build-windows.sh` does.

## Test

The public repo ships only the app: the Python mock test suites live in the maintainer's
development workspace (gitignored here), not in this repository. In that workspace, run them
against the freshly built binary before committing:

```sh
python3 tests/e2e_test.py      target/release/inference-gateway   # 109 checks
python3 tests/adoption_test.py target/release/inference-gateway   # 13 checks
python3 tests/external_test.py target/release/inference-gateway   # 61 checks
python3 tests/launch_test.py   target/release/inference-gateway   # 8 checks
python3 tests/probe_test.py    target/release/inference-gateway   # 8 checks
```

They run against Python mocks of both engines (`tests/mocks/`); a real Strata/Unsloth install
is not needed. All suites must pass before committing. If you change engine-lifecycle behaviour,
extend the matching suite rather than testing by hand only. Without the suites, at minimum run
`--check` on both example configs and a live smoke test against a mock or real engine.

## Run

```sh
cp config.example.json config.json     # then edit: ports, api_keys, engine commands
./target/release/inference-gateway --check --config config.json   # validate config only
./target/release/inference-gateway --config config.json
curl http://127.0.0.1:8080/health
```

Config notes an agent often misses:

- Plain JSON with `//` and `#` comments allowed; no trailing commas.
- `${VAR}` / `${VAR:-default}` inside any string expands from the environment —
  this is how upstream API keys are meant to be supplied.
- Upstream engine URLs must be `http://` (the binary has no TLS; engines are local).
- Relative paths (`cache_file`, `log_dir`) resolve against the config file's directory.
- The config path defaults to `./config.json`, overridable via `--config` or
  `STRATA_GATEWAY_CONFIG`.

## Secrets — rules for agents

- **Never commit a real API key, token or password.** This repo is pushed to public
  remotes. Example configs may only contain obvious placeholders
  (`gw-change-me-please`, `strata-local-key`, `sk-unsloth-change-me`).
- Real keys live in the gitignored `config.json` / `config.windows.json` on the deployment
  host, or in the environment (`STRATA_API_KEY`, `UNSLOTH_API_KEY`).
- Gitignored (and therefore safe to contain keys): `config.json`, `config.windows.json`,
  `gateway-cache.json`, `logs/`, `dist/`, `target/`, `tests/` (dev-only suites), `TEST_PLAN.md`.
- Test suites use fake keys (`strata-test-key-*`) — that is fine and intentional.
- Before pushing, verify:
  `git grep -nE 'sk-[a-z]+-[A-Za-z0-9]{16,}' $(git rev-list --all) --`
  must print only placeholder/test keys.
- The gateway forwards only `engines.<engine>.api_key` upstream — a client's gateway key
  never reaches an engine. Keep that isolation intact when modifying proxying code.

## Modifying code — key invariants

- Engine switching is serialized by a switch lock; `shutdown()` must not take it. Concurrent
  requests queue behind the current switch and re-check the target afterwards. Before stopping a
  running engine, `drain_serving` waits for in-flight forwarded requests to finish
  (`catalog.switch_drain_timeout_seconds`, default 120s; 0 = switch immediately), so a live
  response/SSE stream is never cut off by a switch. The serving guard is registered in
  `handle_proxy` around `forward()`, never inside `ensure_target` (self-deadlock).
- On Windows Strata runs in its own visible console window via `cmd /C start /WAIT "" <argv>` (the
  wrapper cmd is the tracked child; output shows in Strata's window, not strata.log). Everything
  else spawns with `CREATE_NO_WINDOW`.
- The model catalog is refreshed synchronously before the accept loop starts, so the
  first `/v1/models` is already populated.
- Client-facing ids are `<engine>-<name>`; the legacy `<engine>/<name>` form is accepted
  on input only; bare unique names resolve; bare collisions return `400 ambiguous_model`.
- Errors are OpenAI-style JSON: `{"error":{"message","type","code"}}`.
- All runtime logging goes through the `log!` / `warnlog!` macros only: they feed both the line
  output and the TUI log ring. Never `println!`/`eprintln!` at runtime — it corrupts the
  dashboard. The TUI is active only when stdout is a TTY (or `--tui`), so piped output and the
  test suites always get plain lines.
- Never run blocking engine operations from the TUI render thread (`s`/`m`/`r` spawn threads).
- `cargo build` must stay warning-free.
