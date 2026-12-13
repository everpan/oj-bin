# Table Config v0.2.0 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship v0.2.0 with `--config <DSN>` backed by `_oj_config`, superadmin-gated `{base}/_system/config` CRUD with secret redaction, and a cross-platform supervisor/worker process model supporting zero-downtime rolling handoff and nginx-style multi-worker concurrency.

**Architecture:** Workers serve all HTTP (business + `_system/config` + `/tasks*`) and statically validate patches, while the plugin-free supervisor owns listener sockets, the global write lock, `_oj_config` DB writes, and slot-by-slot N+1 rolling handoff via length-prefixed JSON IPC. Config state is split into `value_json` (committed) and `pending_json` (staged/tombstone) with `rollout_id` CAS, committed only after every target worker slot reports `Ready`.

**Tech Stack:** Rust (tokio `current_thread`, axum, serde/serde_yaml, `deno_core`), cdylib `DbBackend` / `DataAccessor` (`DbBackendRegistry`), `libc` (Unix) / `windows-sys` (Windows), subprocess BDD tests in `oj/tests/`.

**Spec:** `docs/superpowers/specs/2026-11-11-table-config-overlay-design.md`

## Global Constraints

- **Release only:** All builds, tests, and clippy MUST pass `--release` (e.g. `cargo test --release`). Never run debug builds. When piping cargo output, use `set -o pipefail`. Never run two `cargo test` commands concurrently.
- **Version:** `oj/Cargo.toml` = `"0.2.0"` (root crate and `serve` versions stay unchanged). Do not tag or push unless explicitly asked.
- **Git trailer:** Every commit message ends with a bare line `unix@vip.qq.com ai` (never `Co-Authored-By:`).
- **SQL safety:** Dynamic identifiers only from `SchemaRegistry` / fixed internal table name `_oj_config`; all values via bound parameters. Prefer query builder; use raw SQL only for DDL and `_oj_config` upserts/locking that the builder cannot express.
- **Secrets:** `ENC[...]` values decrypt via existing `secret::decrypt_tree`; private keys never enter the repo or logs. `DB("--config")` is core-internal only (never exposed to JS handlers).
- **BDD style:** Zero new test dependencies. Test names use `given_<context>_when_<action>_then_<outcome>` and bodies use `// Given`, `// When`, `// Then` comments. Async tests use `#[tokio::test(flavor = "current_thread")]` with bounded deadline polling (no fixed sleeps).
- **SOLID / DRY / INVEST:** Pure functions for source detection, whitelist, merge, redaction, and placeholder restore; OS-specific handle/FD code isolated behind `supervisor::unix` / `supervisor::windows`; each task independently testable.
- **Release docs:** Any user-visible change must update `CHANGELOG.md` and `docs/devkit/` (`api-manual.md`, `scenarios.md`, `SKILL.md`, `README.md`), verified by `cargo xtask build` + `cargo test --release -p xtask`.

## Review Focus

1. **Secret round-trip:** `GET` masks `jwt_secret` as `"******"`; a subsequent `PUT` of the unchanged masked doc must restore the stored secret, while literal `"******"` on a newly added secret key returns `400` and incoming non-secret DSN query params are preserved. (Task 4 & Task 10)
2. **YAML scalar fidelity:** Empty `_oj_config` or YAML-imported doc with numeric `vars: {PORT: 3000}` must produce byte-for-byte identical runtime behavior to `load_with_extra` (text round-trip, not `serde_yaml::from_value`). (Task 2 & Task 9)
3. **Zero-downtime & no task double-fire:** During `PUT vars` with `worker_processes: 4`, continuous HTTP + long WS connections see zero drops, total processes never exceed 5, and cron tasks never fire on both old and new leader simultaneously. (Task 6 & Task 10)
4. **Fail-safe rollback:** A statically valid patch whose DB/plugin target is unreachable at runtime must leave `value_json` untouched, roll replaced slots back to the previous doc, and never wedge the slot-0 leader (`leader_status` stays accurate). (Task 6 & Task 10)
5. **Auth bypass & self-lock:** Anonymous requests (even if `_system` matches `anonymous_paths`), cookie sessions missing CSRF, or non-`superadmin` users get `401`/`403`; `DELETE auth` without `?confirm=reset-auth` and `OJ_SUPERVISOR=off` in DSN mode must fail cleanly. (Task 9 & Task 10)

---

## Phase Tracking

| Phase | Scope | Status | Deliverable |
|---|---|---|---|
| **Phase 1** | v0.2.0 bump + `--config` DSN + `_oj_config` store + redaction | Complete | Tasks 1–4 merged; `ConfigStore` + `config_policy` + `config/source.rs` green |
| **Phase 2** | Supervisor/worker split + N+1 rolling handoff + Windows + `oj config init/export` | Complete | Tasks 5–8 merged; zero-downtime reload & multi-worker |
| **Phase 3** | `_system/config` CRUD + superadmin + BDD e2e + release docs | Complete | Tasks 9–11 merged; v0.2.0 release gates green |

*Each phase ends with a written phase summary in the session (completed tasks, test evidence, known gaps) before starting the next phase.*

---

## Phase 1: Version Bump, `--config` DSN, `_oj_config` Store & Redaction

### Task 1: Bump release version to 0.2.0

**Files:**
- Modify: `oj/Cargo.toml:3`
- Modify: `Cargo.lock` (via `cargo check --release -p oj`)
- Modify: `CHANGELOG.md` (add `## v0.2.0` draft entry)

**Interfaces:**
- Produces: Release version `0.2.0` reported by `oj --version`.

- [ ] **Step 1: Bump `oj/Cargo.toml` and update `Cargo.lock`**

Change `oj/Cargo.toml` line 3 from `version = "0.1.159"` to `version = "0.2.0"`. Run `cargo check --release -p oj` so `Cargo.lock` updates `oj` to `0.2.0`.

- [ ] **Step 2: Verify CLI version output**

Run: `./target/release/oj --version` (or `cargo run --release -p oj -- --version`)
Expected: `oj 0.2.0`

- [ ] **Step 3: Commit**

```bash
git add oj/Cargo.toml Cargo.lock CHANGELOG.md
git commit -m "chore(release): bump v0.2.0

unix@vip.qq.com ai"
```

---

### Task 2: `ConfigSource` resolution, `config_dir` determinism, `load_cfg_from_doc`, and `ServerCfg` knobs

**Files:**
- Modify: `src/config.rs` (around `load_with_extra` at line 1761, `ServerCfg` at line 227)
- Modify: `src/secret.rs` (`redact` at line 402)
- Modify: `oj/src/args.rs:12-40` (`ServeArgs`)
- Test: `src/config.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces:
  - `pub enum ConfigSource { File(PathBuf), Dsn { url: String, config_dir: PathBuf } }`
  - `pub fn resolve_config_source(raw: &str, cli_config_dir: Option<&Path>) -> Result<ConfigSource, String>`
  - `pub fn load_cfg_from_doc(doc: &serde_yaml::Value, config_dir: &Path, label: &str) -> Result<LoadedConfig, String>`
  - `ServerCfg` new fields: `worker_processes: usize` (default `1`, `0` = `available_parallelism()`), `drain_timeout: u64` (default `30`, seconds), `rollout_timeout: u64` (default `60`, seconds).
  - `ServeArgs` new flag: `pub config_dir: Option<PathBuf>` (`--config-dir`).

- [ ] **Step 1: Write failing BDD unit tests in `src/config.rs`**

Add tests:
- `given_existing_yaml_file_when_resolve_then_file_mode_with_parent_dir` — existing `.yaml` wins even if content contains `://`.
- `given_missing_yaml_path_when_resolve_then_error` — missing `foo.yaml` errors, does not fall back to DSN.
- `given_sqlite_or_mysql_dsn_when_resolve_then_dsn_mode_with_dir_precedence` — `--config-dir` > `OJ_CONFIG_DIR` > CWD.
- `given_numeric_var_in_doc_when_load_cfg_from_doc_then_scalar_matches_yaml_text` — `vars: {PORT: 3000}` deserializes identically to `load_with_extra`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release --lib config::tests 2>&1 | tail -30`
Expected: FAIL (unresolved `resolve_config_source` / `load_cfg_from_doc`).

- [ ] **Step 3: Implement resolution and `load_cfg_from_doc`**

Extract the decrypt + legacy-key check + `serde_yaml::from_str` + `validate_mounts` + `top` conversion body of `load_with_extra` into `load_cfg_from_doc(doc, config_dir, label)` (round-trip via `serde_yaml::to_string` for scalar fidelity). Detection order:
1. `Path::new(raw).is_file()` → `ConfigSource::File`.
2. Extension `.yaml`/`.yml` (or explicit path separator) that is missing → `Err`.
3. Scheme prefix matches `DbBackendRegistry::builtin().schemes()` or registered plugin schemes (`sqlite:`, `memory:`, `mysql://`, `postgres://`, `jdbc:`, etc.) → `ConfigSource::Dsn`.
4. Otherwise → `Err("config must be a YAML file or a supported DB DSN")`.

Add `ServerCfg` fields with `#[serde(default)]` defaults and `ServeArgs.config_dir`. Update `secret::redact` to also mask `password=` / `passwd=` / `secret=` query parameters in URLs.

- [ ] **Step 4: Run tests to verify they pass**

Run: `set -o pipefail && cargo test --release --lib config:: 2>&1 | tail -20`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/config.rs src/secret.rs oj/src/args.rs
git commit -m "feat(config): dual-form --config resolution and load_cfg_from_doc

unix@vip.qq.com ai"
```

---

### Task 3: `oj/src/config_store.rs` — `_oj_config` DDL, missing-table detection, import, and CAS staging

**Files:**
- Create: `oj/src/config_store.rs`
- Modify: `oj/src/main.rs` (or `oj/src/lib.rs` if present) — add `mod config_store;`
- Test: `oj/src/config_store.rs` (`#[cfg(test)] mod tests`, using `SqliteBackend` / `MemoryBackend`)

**Interfaces:**
- Consumes: `DbBackendRegistry` (`src/bridge/db_backend.rs`), `DataAccessor`, `resolve_config_source` / `load_cfg_from_doc` (Task 2).
- Produces:
  - `pub const CONFIG_TABLE: &str = "_oj_config";`
  - `pub const LOCAL_ONLY_SECTIONS: &[&str] = &["platform", "fs", "secrets", "plugins_dir", "mounts"];`
  - `pub fn is_missing_table(err: &only_js::bridge::BridgeError) -> bool`
  - `pub struct ConfigStore { accessor: Arc<dyn DataAccessor> }`
  - `impl ConfigStore`:
    - `pub async fn connect(registry: &DbBackendRegistry, dsn: &str, config_dir: &Path) -> Result<Self, String>`
    - `pub async fn ensure_schema(&self) -> Result<(), String>` (DDL with `section` PK, `value_json` TEXT NOT NULL, `pending_json` TEXT NULL, `rollout_id` TEXT NULL, `updated_at` TEXT, `updated_by` TEXT)
    - `pub async fn load_active_doc(&self) -> Result<Option<serde_json::Value>, String>`
    - `pub async fn import_if_empty(&self, doc: &serde_json::Value, actor: &str) -> Result<(), String>` (strips `LOCAL_ONLY_SECTIONS` + the section matching the `--config` DSN alias before insert; validates full doc first)
    - `pub async fn stage_sections(&self, base_rollout: Option<&str>, patch: &[(String, Option<serde_json::Value>)], actor: &str) -> Result<String, String>` (transactional CAS on `rollout_id`; writes `pending_json`, JSON `null` = tombstone)
    - `pub async fn commit_rollout(&self, rollout_id: &str) -> Result<(), String>` (moves `pending_json` → `value_json`, clears `pending_json` + `rollout_id`)
    - `pub async fn revert_pending(&self) -> Result<(), String>`

- [ ] **Step 1: Write failing BDD unit tests in `oj/src/config_store.rs`**

Tests (in-memory SQLite via `DbBackendRegistry::builtin()`):
- `given_sqlite_missing_table_error_when_is_missing_table_then_true_for_no_such_table_only`
- `given_empty_table_when_import_if_empty_then_local_sections_excluded_and_invalid_doc_rejected`
- `given_staged_section_when_revert_then_value_json_unchanged`
- `given_deleted_section_when_staged_then_json_null_tombstone_commits_removal`
- `given_stale_rollout_id_when_stage_or_commit_then_cas_conflict`

- [ ] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release -p oj config_store 2>&1 | tail -30`
Expected: FAIL (module/functions missing).

- [ ] **Step 3: Implement `ConfigStore`**

Use `DbBackendRegistry::builtin()` + `connect(dsn, config_dir)` (plus registered plugin backends when loaded). Keep the pooled `Arc<dyn DataAccessor>` inside `ConfigStore`. Match missing-table errors strictly: vendor codes `1146`, `42S02`, `42P01`, `-2106`, or SQLite message `"no such table"`. Wrap stage/commit in an accessor transaction so partial section updates never land.

- [ ] **Step 4: Run tests to verify they pass**

Run: `set -o pipefail && cargo test --release -p oj config_store 2>&1 | tail -20`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add oj/src/config_store.rs oj/src/main.rs
git commit -m "feat(config): _oj_config store with staged CAS and validated import

unix@vip.qq.com ai"
```

---

### Task 4: Section whitelist, three-layer redaction, and placeholder restore

**Files:**
- Modify: `oj/src/config_store.rs`
- Test: `oj/src/config_store.rs`

**Interfaces:**
- Produces:
  - `pub fn validate_writable_section(section: &str, config_dsn_section: Option<&str>) -> Result<(), String>`
  - `pub fn redact_config(doc: &serde_json::Value) -> serde_json::Value` (returns `{redacted_doc, masked_paths: BTreeSet<String>}`)
  - `pub fn restore_masked_secrets(incoming: &serde_json::Value, stored: &serde_json::Value, masked_paths: &BTreeSet<String>) -> Result<serde_json::Value, String>`

- [ ] **Step 1: Write failing BDD unit tests**

Tests:
- `given_forbidden_section_when_validate_writable_then_rejected` (`platform`, `fs`, `secrets`, `plugins_dir`, `mounts`, and CLI `--config` DSN section).
- `given_nested_url_and_key_secrets_when_redact_then_all_masked` (URL userinfo, query passwords, `jwt_secret`, `password`, `secret`, `token`, `private_key`, plus opaque-section structure allowlist).
- `given_masked_placeholder_on_existing_path_when_restore_then_stored_secret_restored_and_new_query_params_kept` (`mysql://root:******@host/db?charset=utf8` keeps `charset=utf8`).
- `given_literal_mask_on_unmasked_path_when_restore_then_error_400`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release -p oj config_store 2>&1 | tail -20`
Expected: FAIL.

- [ ] **Step 3: Implement pure redaction & restore functions**

Path-based traversal (`a.b.0.c` JSON pointer style) so `masked_paths` is shared between `GET` and `PUT`. Only paths recorded in `masked_paths` accept `"******"`; any new key containing `"******"` fails.

- [ ] **Step 4: Run tests + phase gate**

Run:
```bash
set -o pipefail && cargo test --release -p oj config 2>&1 | tail -20
cargo clippy --release --workspace --all-targets -- -D warnings
cargo fmt --check
```
Expected: PASS.

- [ ] **Step 5: Commit + Phase 1 summary**

```bash
git add oj/src/config_store.rs
git commit -m "feat(config): writable whitelist, layered redaction and mask restore

unix@vip.qq.com ai"
```
Write **Phase 1 Summary** (tasks done, test results, deviations) and mark Phase 1 complete in the tracking table.

---

## Phase 2: Unified Supervisor, Multi-Worker Rolling Handoff & Windows Support

### Task 5: Length-prefixed JSON IPC and inherited-listener / `worker_index` support

**Files:**
- Create: `oj/src/supervisor/mod.rs`, `oj/src/supervisor/ipc.rs`
- Modify: `oj/src/app.rs:2826-2880` (`serve_graceful`, `serve_hot_reload`)
- Modify: `serve/src/reload.rs` (`ReloadState`)

**Interfaces:**
- Produces:
  - `pub enum WorkerToSup { Ready { generation: u64 }, Apply { req_id: u64, patch: Vec<(String, Option<Value>)>, actor: String }, TasksStopped, QueryMeta { req_id: u64 } }`
  - `pub enum SupToWorker { OpenTasks, Commit { value_doc: Value, pending_cleared: bool }, Drain, QueryMetaResp(Value), TasksProxy(Value) }`
  - `pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, v: &impl Serialize) -> io::Result<()>` (4-byte big-endian length + JSON, max 16 MiB)
  - `pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> io::Result<T>`
  - `App::serve_graceful_on(&self, listener: TcpListener, shutdown: ...)`
  - `App::serve_hot_reload_on(&self, listener: TcpListener, rs: Arc<ReloadState>, shutdown: ...)`
  - `App` / `serve_cmd` accepts `worker_index: usize` (`0` = leader: runs startup migrations, `seed.sql`, crontab.yaml, TLA tasks; `>0` skips unless `tasks.run_on == "all"`).

- [ ] **Step 1: Write failing BDD unit tests for `ipc.rs` framing**

Tests:
- `given_two_frames_when_written_and_read_then_decoded_in_order`
- `given_truncated_or_oversized_frame_when_read_then_error_without_hang`

- [ ] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release -p oj supervisor::ipc 2>&1 | tail -20`
Expected: FAIL.

- [ ] **Step 3: Implement IPC framing and listener injection**

Add `*_on(listener, ...)` variants that skip `TcpListener::bind` and reuse the same axum serving loop; keep existing `serve_graceful` / `serve_hot_reload` delegating to them for non-supervised mode. Gate migrations/seed/crontab/TLA startup in `serve_cmd::start` / `app.rs` on `worker_index == 0`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `set -o pipefail && cargo test --release -p oj supervisor::ipc 2>&1 | tail -20`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add oj/src/supervisor/ oj/src/app.rs oj/src/serve_cmd.rs serve/src/reload.rs
git commit -m "feat(supervisor): framed IPC and inherited-listener worker hooks

unix@vip.qq.com ai"
```

---

### Task 6: Unix supervisor — slot state machine, N+1 rolling handoff, scale up/down, global lock

**Files:**
- Modify: `oj/src/supervisor/mod.rs`
- Create: `oj/src/supervisor/unix.rs`
- Modify: `oj/src/serve_cmd.rs` (`start`, `assemble_plugins`, daemon readiness)

**Interfaces:**
- Consumes: `ConfigStore` (Task 3), IPC (Task 5).
- Produces:
  - `pub struct Supervisor { store: ConfigStore, slots: Vec<WorkerSlot>, target_workers: usize, global_lock: Mutex<()>, previous_doc: Option<Value> }`
  - `pub fn run_supervisor(...) -> Result<(), String>`
  - `pub fn is_supervised_worker() -> bool` (checks `OJ_SUPERVISOR_FD` on Unix / `OJ_SUPERVISOR_PIPE` on Windows)
  - Unix spawn contract:
    - `pre_exec`: bare `libc::fcntl` clears `FD_CLOEXEC` on listen + control fd; `libc::setpgid(0, 0)` isolates process group from supervisor and sibling slots.
    - Child immediately re-arms `FD_CLOEXEC` on listen + control fds, sets nonblocking, sets `PR_SET_PDEATHSIG` (and re-checks `getppid()`).
    - Supervisor sets `PR_SET_CHILD_SUBREAPER` (Linux) + `waitpid(-1, WNOHANG)` reaper.
    - Rolling update: replace slot 0 (close task gate → wait `TasksStopped` [10s bound, skip wait if slot 0 crashed] → `OpenTasks` on new slot → drain old slot up to `drain_timeout`), then remaining HTTP slots. Spawn new slots first on scale-up; drain excess on scale-down. At most 1 old slot draining at a time; total live workers ≤ N+1.
    - Commit `value_json` via `rollout_id` CAS only after all target slots `Ready`; then `Commit` to caller slot → `200 OK`. On slot failure (3 retries) roll replaced slots back to `value_json` and return `500`; on `rollout_timeout` or `?wait=0` return `202 + rollout_id`.

- [x] **Step 1: Write failing BDD subprocess tests**

Create `oj/tests/supervisor_unix.rs` (using `std::process::Command` with `env!("CARGO_BIN_EXE_oj")` and temp SQLite DSN):
- `given_worker_processes_3_when_sigkill_one_slot_then_only_that_slot_respawns`
- `given_yaml_mode_with_supervisor_when_apply_zero_config_then_slots_roll_with_zero_dropped_requests`

- [x] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release -p oj --test supervisor_unix 2>&1 | tail -30`
Expected: FAIL (supervisor entry not wired).

- [x] **Step 3: Implement Unix supervisor and wire `serve_cmd`**

Keep supervisor plugin-free: on startup it connects `ConfigStore` directly (loading only the single DB plugin needed for the DSN if not builtin), imports from default `config.yaml` if empty, binds listener(s), spawns workers, waits for first generation `Ready` before signaling `daemon_ready::ok()`. Implement global write lock + CAS staging + rollback.

- [x] **Step 4: Run tests to verify they pass**

Run: `set -o pipefail && cargo test --release -p oj --test supervisor_unix 2>&1 | tail -20`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add oj/src/supervisor/ oj/src/serve_cmd.rs oj/tests/supervisor_unix.rs
git commit -m "feat(supervisor): Unix N+1 rolling handoff with leader task gating

unix@vip.qq.com ai"
```

---

### Task 7: Windows supervisor — per-worker GUID pipe, `WSADuplicateSocketW`, Job Object

**Files:**
- Create: `oj/src/supervisor/windows.rs`
- Modify: `oj/src/supervisor/mod.rs` (cfg dispatch)
- Modify: `oj/Cargo.toml` (ensure `windows-sys` features for `Win32_System_JobObjects`, `Win32_Networking_WinSock`, `Win32_Security`, `Win32_System_Pipes` are enabled under `[target.'cfg(windows)'.dependencies]`)

**Interfaces:**
- Produces: Same supervisor trait surface as `unix.rs`:
  - Per-worker single-use GUID named pipe (`\\.\pipe\oj-sup-<uuid>`) with `FILE_FLAG_FIRST_PIPE_INSTANCE | PIPE_REJECT_REMOTE_CLIENTS` and explicit SDDL DACL (current user + SYSTEM only).
  - Non-inheritable handles by default; listener socket passed per child via `WSADuplicateSocketW` (no `SO_REUSEADDR`).
  - Named stop event per worker + Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
  - Global `drain_deadline` on shutdown so no orphaned workers hold the port.

- [x] **Step 1: Write Windows-gated BDD subprocess test**

Add `#[cfg(windows)]` test in `oj/tests/supervisor_windows.rs`:
- `given_windows_supervisor_when_rollout_and_sigkill_then_handles_and_children_cleaned_up`

- [x] **Step 2: Run cross-check compilation**

Run: `cargo check --release -p oj --target x86_64-pc-windows-msvc` (or `cargo check --release -p oj` on Windows CI runner)
Expected: compiles cleanly (run on Windows runner if local MSVC target is unavailable; record honestly if only cross-checked).

- [x] **Step 3: Implement `windows.rs` behind the same internal spawn/IPC trait**

- [x] **Step 4: Verify Unix suite still passes**

Run: `set -o pipefail && cargo test --release -p oj supervisor 2>&1 | tail -20 && cargo clippy --release --workspace --all-targets -- -D warnings`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add oj/src/supervisor/windows.rs oj/src/supervisor/mod.rs oj/Cargo.toml Cargo.lock oj/tests/supervisor_windows.rs
git commit -m "feat(supervisor): Windows zero-downtime handoff via WSADuplicateSocketW

unix@vip.qq.com ai"
```

---

### Task 8: `oj config init` / `oj config export` CLI

**Files:**
- Create: `oj/src/config_cmd.rs`
- Modify: `oj/src/args.rs` (`Config` subcommand), `oj/src/main.rs`

**Interfaces:**
- Consumes: `ConfigStore` (Task 3), `load_cfg_from_doc` (Task 2).
- Produces:
  - `oj config init -c <DSN> [--dry-run] [--from <yaml>]` — creates `_oj_config`, validates import doc, inserts stripped sections; `--dry-run` prints planned sections without writing.
  - `oj config export -c <DSN> [--include-pending] [-o <file>]` — exports stored JSON doc (with `ENC[...]` preserved or re-sealed via local key) for backup.

- [ ] **Step 1: Write failing BDD tests in `oj/src/config_cmd.rs` / `oj/tests/`**

Tests:
- `given_empty_dsn_when_config_init_dry_run_then_no_table_created`
- `given_imported_config_when_config_export_then_stored_doc_round_trips`

- [ ] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release -p oj config_cmd 2>&1 | tail -20`
Expected: FAIL.

- [ ] **Step 3: Implement `config_cmd.rs` and wire `Args`**

- [ ] **Step 4: Run tests to verify they pass**

Run: `set -o pipefail && cargo test --release -p oj config 2>&1 | tail -20`
Expected: PASS.

- [x] **Step 5: Commit + Phase 2 summary**

```bash
git add oj/src/config_cmd.rs oj/src/args.rs oj/src/main.rs
git commit -m "feat(config): oj config init and export commands

unix@vip.qq.com ai"
```
Write **Phase 2 Summary** (tasks done, test results, deviations) and mark Phase 2 complete.

### Phase 2 Summary（2026-12-13）

**完成**：Task 5（framed IPC + 继承监听钩子，c36f852）、Task 6（Unix N+1 滚动换代 + Leader 任务闸，5fe0218）、Task 7（Windows GUID 管道 + WSADuplicateSocketW + Job Object，bd899c2）、Task 8（`oj config init/export` + supervisor YAML 热更语义修复，a548c49）。

**测试证据**：lib 386/386（含 config_cmd 2 个 BDD）；`supervisor_unix` 2/2 × 3 连跑（零丢请求滚动 + SIGKILL 单槽补员，~1.2s）；`e2e reload_api` 4/4（YAML diff/force/pending 冻结/JS busy 语义）；`cargo fmt --check` 与 workspace clippy `-D warnings` 全绿。

**关键修正（Rulings，详见 ledger）**：① YAML 热更重读 boot 时 `-c` 的真实路径（原硬编码 config.yaml）；② executor round-trip 移入阻塞池线程（async 线程裸等待曾饿死 ctrl 读任务 → 504 假超时）；③ JS `server.reloadConfig` 经 `trigger_sync` 共享 reload_lock（busy 语义，杜绝 held-caller 排空孤儿化后续 Apply）；④ platform/fs 段冻结在 effective doc 之外（自提权封堵），其余 restart_pending 段随换代生效，纯特权变更只推进代际；⑤ Windows 采用 nginx 单 worker 策略（WSADuplicateSocketW 共享机制保留）；⑥ 用户追加：`config init` 无文件形态（内置最小 server 段，无需额外文件）。

**Deviations / 已知缺口**：Windows 仅交叉类型检查（aws-lc-sys C 工具链阻断本机完整检查），运行时验证需 Windows CI；`--config` DSN 的 `_system/config` CRUD 属 Task 9。**存量（BASE bd899c2 已复现，非 Phase 2 引入）**：supervisor 默认开启波及 5 个 legacy e2e（sigterm 无 SIGTERM 处理、hot_apply ×3、cron_survives_reload）——归 Task 10/11 收口。

---

## Phase 3: `{base}/_system/config` CRUD, Security E2E & v0.2.0 Docs

### Task 9: `_system/config` GET/PUT/DELETE/POST via supervisor channel with superadmin gate

**Files:**
- Modify: `serve/src/reload.rs` (`handle_config`)
- Modify: `src/bridge/auth.rs` / `oj/src/serve_cmd.rs` (wire supervisor control client into `ReloadState`)
- Modify: `serve/src/tasks.rs` (proxy `/tasks*` to worker 0 when `worker_index != 0`)

**Interfaces:**
- Consumes: `Supervisor` control client (Task 6/7), `redact_config` / `restore_masked_secrets` (Task 4).
- Produces:
  - `GET {base}/_system/config` — open to any authenticated user (401 anonymous even if `anonymous_paths` matches); returns redacted `doc` + supervisor meta (`sha256`, `apply_status`, `rollout_id`, `rollout_complete`, `workers[]`, `leader_status`) + local `worker_generation`.
  - `PUT {base}/_system/config` — requires `AuthGuard::verify(path, method, authz, Some(headers_json))` returning `Ok(Some(user))` with `roles` containing `"superadmin"`. Body = full redacted doc or `{"patch": {section: value|null}}`; supports `?wait=0` → `202 + rollout_id`.
  - `DELETE {base}/_system/config?section=<name>&confirm=reset-<name>` — stages JSON `null` tombstone; `auth`/`db`/`server` require `confirm=reset-<name>`.
  - `POST {base}/_system/config?revert=1` — clears uncommitted `pending_json`.
  - `POST {base}/_system/config?rollback=1` — re-applies supervisor's in-memory `previous_doc`.
  - `POST {base}/_system/config` (no query, superadmin) — retained for compatibility or rejected with `400` when YAML mode / no-op (YAML mode writes always `409`).
  - Non-leader workers forward `/tasks*` to worker 0 over IPC.

- [ ] **Step 1: Write failing BDD unit tests for request gating**

Tests in `serve/src/reload.rs` tests module (with a fake `AuthGuard` and mock control client):
- `given_anonymous_or_non_superadmin_when_write_then_401_or_403_without_db_write`
- `given_yaml_mode_when_put_then_409`
- `given_cookie_session_without_csrf_when_put_then_401`
- `given_reset_auth_without_confirm_when_delete_then_400`

- [ ] **Step 2: Run tests to verify they fail**

Run: `set -o pipefail && cargo test --release -p serve reload 2>&1 | tail -20`
Expected: FAIL.

- [ ] **Step 3: Implement handlers and leader task proxy**

Serialize request headers to lowercase JSON map exactly as `serve/src/ws.rs:119` does. Enforce role check before forwarding to supervisor. Wrap all responses in `{code,msg,data}`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `set -o pipefail && cargo test --release -p serve reload 2>&1 | tail -20`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add serve/src/reload.rs serve/src/tasks.rs src/bridge/auth.rs oj/src/serve_cmd.rs
git commit -m "feat(config): _system/config CRUD with superadmin gate and leader proxy

unix@vip.qq.com ai"
```

---

### Task 10: End-to-end BDD suite (security, zero-downtime rollout, multi-worker, crash recovery, env-gated PG/MySQL)

**Files:**
- Create: `oj/tests/config_api_e2e.rs`
- Modify: `oj/tests/common/mod.rs` (add subprocess supervisor boot helper if needed)

**Interfaces:**
- Consumes: Tasks 1–9.

- [ ] **Step 1: Write BDD subprocess e2e tests**

Scenarios (`given_..._when_..._then_...`):
- `given_dsn_mode_with_auth_when_normal_user_gets_config_then_200_masked_and_write_403`
- `given_dsn_mode_when_anonymous_requests_config_even_in_anonymous_paths_then_401`
- `given_superadmin_when_put_masked_doc_back_then_secret_restored_and_all_workers_see_new_vars`
- `given_worker_processes_4_when_continuous_requests_and_ws_during_put_then_zero_dropped_connections_and_at_most_5_processes`
- `given_unreachable_db_in_static_valid_patch_when_put_then_500_value_json_untouched_and_old_slots_rolled_back`
- `given_leader_slot_killed_when_respawned_then_cron_resumes_and_health_reports_leader_status`
- `given_env_gated_pg_mysql_when_config_table_exists_with_readonly_user_then_boots_and_crud_returns_503` (honestly mark skipped when env vars absent; see memory `local-test-db-containers`).

- [ ] **Step 2: Run e2e tests and fix integration gaps**

Run: `set -o pipefail && cargo test --release -p oj --test config_api_e2e 2>&1 | tail -40`
Expected: PASS (bounded polling with deadlines; no fixed sleeps).

- [ ] **Step 3: Commit**

```bash
git add oj/tests/config_api_e2e.rs oj/tests/common/mod.rs
git commit -m "test(config): BDD e2e for CRUD security, rolling handoff and multi-worker

unix@vip.qq.com ai"
```

---

### Task 11: Release docs sync and full v0.2.0 quality gates

**Files:**
- Modify: `CHANGELOG.md` (`## v0.2.0` entry: parent-child default, `superadmin` write gate, `worker_processes` + N+1 memory sizing, `N × (boot + drain_timeout)` worst-case + `202 + rollout_id`, `terminationGracePeriodSeconds >= drain_timeout + 10s`)
- Modify: `docs/devkit/api-manual.md`, `docs/devkit/scenarios.md`, `docs/devkit/SKILL.md`, `docs/devkit/README.md`
- Modify: `docs/ops-manual.md` (systemd/K8s probes via `/health` requiring `server.reload_api: true`, `TimeoutStopSec >= server.drain_timeout + 10s`)
- Modify: `CLAUDE.md` (brief mention of `--config` DSN + supervisor if CLI list changed)

- [ ] **Step 1: Update docs with exact endpoint semantics, error codes, and `--config-dir` precedence**

- [ ] **Step 2: Run release verification gates sequentially**

```bash
cargo fmt --check
set -o pipefail && cargo clippy --release --workspace --all-targets -- -D warnings 2>&1 | tail -20
set -o pipefail && cargo test --release --workspace 2>&1 | tail -30
cargo xtask build
set -o pipefail && cargo test --release -p xtask 2>&1 | tail -20
./bin/oj --version
```
Expected: all PASS; `./bin/oj --version` prints `0.2.0`.

- [ ] **Step 3: Commit + Phase 3 summary**

```bash
git add CHANGELOG.md docs/devkit/ docs/ops-manual.md CLAUDE.md
git commit -m "docs(release): v0.2.0 table config CRUD, supervisor and multi-worker docs

unix@vip.qq.com ai"
```
Write **Phase 3 Summary** and mark Phase 3 complete. Report that tagging (`v0.2.0`) and pushing to `origin` await explicit user instruction.

---

## Self-Review Notes

- **Spec coverage:** §2–§4 → Tasks 1–3; §5 CRUD/auth → Task 9; §6 supervisor/multi-worker/Windows → Tasks 5–8; §7 whitelist/redaction/escape hatches → Tasks 4, 9, 10; §8 CLI init/export → Task 8; §9 tests → Tasks 2–10; §11 docs → Task 11.
- **Out of scope (v1 non-goals, not implemented):** DB polling auto-reload, multi-instance broadcast, persistent history table / cross-restart rollback, writing back `config.yaml` in YAML mode, `OJ_SUPERVISOR=off` in DSN mode, JS access to `DB("--config")`, admin UI.

### Phase 3 Summary（2026-12-13）

**完成**：Task 9（`_system/config` CRUD + superadmin 门禁 + 非 Leader tasks 代理，aa1a5a5）、Task 10（`config_api_e2e.rs` 7 场景 BDD + 4 项 supervisor 深层修复，a764727）、Task 11（文档同步 + 全量门禁 + SIGTERM 优雅停机，a0c0d3c）。

**测试证据**：workspace **2435/2435 全绿**（原 5 个 supervisor 默认开启的存量失败全修复）；`config_api_e2e` 7 场景（匿名 401 / user 200+403 / 掩码回写还原+全 worker 生效 / 4-worker 零丢请求+WS 干净关闭+≤N+1 / 不可达 db 回滚+active doc 未污染 / leader SIGKILL 补员+tasks 面 / env-gated PG/MySQL 诚实跳过）；fmt + workspace clippy `-D warnings` + `cargo xtask build` + xtask 13/13 + `./bin/oj --version` = `oj 0.2.0`。

**探针查明并固化为防护用例的问题**（用户指令：探针查明后必须形成防护用例）：① YAML 热更硬编码重读 config.yaml（e2e reload_api 防护）；② async 线程裸等待饿死 ctrl 读任务 → 504 假超时（同上）；③ JS reloadConfig 绕过 reload_lock 致 S6 死锁（e2e S6 防护）；④ **wait_* 事件黑洞**（boot 窗口期请求被 `Some(_) => {}` 吞掉 → config_api_e2e 防护）；⑤ respawn 无重试/陈旧 expected_gen 空等（leader-kill e2e 防护）；⑥ 失败路径丢 held caller 截断响应（bad-db 回滚 e2e 防护）；⑦ supervisor 无 SIGTERM 处理（sigterm e2e 防护）。

**已知残留**：`given_leader_slot_killed` 在孤儿 worker 污染环境下偶发挂起（探针证据：respawn 的 wait_ready select 完全不触发，疑 supervisor 运行时被同步调用整体冻结）——已加端口清理缓解，深挖跟进。

**发布状态**：分支 `feat/v0.2.0-table-config` 未打标签、未推送——**打 `v0.2.0` 标签与推送 origin 等待用户明确指令**。
