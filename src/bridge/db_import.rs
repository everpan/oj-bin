//! 任务式批量导入（REQ-12，v0.1.115）：`db.import/importStatus/importCancel`。
//!
//! 任务式批量导入登记（`db.import` / `importStatus` / `importCancel`，REQ-12 v0.1.115）。
//!
//! 壳形状照 [`db_export::ExportRegistry`]（U-18 同款）：`Arc` 不可变挂 `StableState`、
//! 内部 `Mutex` 变动、惰性清扫。配额计数按 state==Running 现算。差异：entry 无 blob
//! 产物（无 TTL 台账，清扫即摘表）；加 `table`/`samples`/`error_count`（errors 计数
//! 独立字段——samples 截 20 但 errors 语义计数不受截断影响）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::Serialize;
use serde_json::{Value, json};

use super::handle_core::{self, Owner};
use std::sync::atomic::Ordering;

/// taskId 前缀（与 `exp_`/`exec_`/`tx_` 隔离；形状白名单共用）。
pub const PREFIX: &str = "imp_";

/// samples 上限（spec §3：最多 20 条示例）。
const MAX_SAMPLES: usize = 20;

/// 导入任务状态机。serde lowercase ↔ JS 面 `state: "running"|"done"|"failed"|"cancelled"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportState {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl ImportState {
    fn as_str(&self) -> &'static str {
        match self {
            ImportState::Running => "running",
            ImportState::Done => "done",
            ImportState::Failed => "failed",
            ImportState::Cancelled => "cancelled",
        }
    }
}

/// 单行错误样本（spec §3：`{line, reason, raw}`——line = 源文件绝对行号，1-based）。
#[derive(Debug, Clone, Serialize)]
pub struct ImportSample {
    pub line: u64,
    pub reason: String,
    pub raw: Option<String>,
}

/// 登记失败：两档配额文案必须区分（全局满 / 本人满）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterError {
    GlobalFull,
    SubjectFull,
}

impl RegisterError {
    pub fn message(&self) -> &'static str {
        match self {
            RegisterError::GlobalFull => {
                "db.import: global import concurrency limit reached, try again later"
            }
            RegisterError::SubjectFull => {
                "db.import: per-subject import concurrency limit reached, try again later"
            }
        }
    }
}

/// 终态写入（consumer 退出时一次性提交；先 settle 者赢——cancel 与 complete
/// 竞态不互相翻盘，同 export finish 口径）。
#[derive(Debug)]
pub enum Finish {
    Done {
        rows: u64,
        bytes: u64,
    },
    Failed {
        rows: u64,
        bytes: u64,
        error: String,
    },
    Cancelled {
        rows: u64,
        bytes: u64,
    },
}

struct ImportEntry {
    owner: Owner,
    alias: String,
    table: String,
    state: ImportState,
    rows: u64,
    bytes: u64,
    /// 错误样本（≤ MAX_SAMPLES，先到者保留）与独立语义计数（status `errors`）。
    samples: Vec<ImportSample>,
    error_count: u64,
    started_at_ms: u64,
    finished_at_ms: Option<u64>,
    error: Option<String>,
    /// 取消信令：importCancel 置 `cancel_requested` 后 notify_waiters（多等待者
    /// 口径同 REQ-11）；consumer 批间查 sticky 标志，唤醒不丢。
    cancel: Arc<tokio::sync::Notify>,
    cancel_requested: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 导入任务登记表。配额在 new 时从 `db_import:` 段快照（装配期冻结）。
pub struct ImportRegistry {
    inner: Mutex<HashMap<String, ImportEntry>>,
    boot: OnceLock<String>,
    global_concurrency: usize,
    per_subject_concurrency: usize,
    /// 回收器懒启动闸（每注册表至多一个清扫任务）。
    reaper_armed: std::sync::atomic::AtomicBool,
}

impl Default for ImportRegistry {
    fn default() -> Self {
        Self::new(&Default::default())
    }
}

impl ImportRegistry {
    pub fn new(section: &super::db_policy::DbImportSection) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            boot: OnceLock::new(),
            global_concurrency: section.global_concurrency,
            per_subject_concurrency: section.per_subject_concurrency,
            reaper_armed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn boot(&self) -> String {
        self.boot.get_or_init(handle_core::new_boot_tag).clone()
    }

    /// 登记新任务（op_db_import 守卫矩阵与配额全过后调用）。返回 (taskId, 取消信令)。
    pub fn register(
        &self,
        owner: Owner,
        alias: String,
        table: String,
    ) -> Result<(String, Arc<tokio::sync::Notify>), RegisterError> {
        let id =
            handle_core::new_id(PREFIX, &self.boot()).map_err(|_| RegisterError::GlobalFull)?;
        let mut g = lock(&self.inner);
        let running = |g: &HashMap<String, ImportEntry>| {
            g.values()
                .filter(|e| e.state == ImportState::Running)
                .count()
        };
        if running(&g) >= self.global_concurrency {
            return Err(RegisterError::GlobalFull);
        }
        let subject_running = g
            .values()
            .filter(|e| e.state == ImportState::Running && e.owner.same_subject(&owner))
            .count();
        if subject_running >= self.per_subject_concurrency {
            return Err(RegisterError::SubjectFull);
        }
        g.insert(
            id.clone(),
            ImportEntry {
                owner,
                alias,
                table,
                state: ImportState::Running,
                rows: 0,
                bytes: 0,
                samples: Vec::new(),
                error_count: 0,
                started_at_ms: ms_now(),
                finished_at_ms: None,
                error: None,
                cancel: Arc::new(tokio::sync::Notify::new()),
                cancel_requested: false,
            },
        );
        let notify = g.get(&id).expect("just inserted").cancel.clone();
        Ok((id, notify))
    }

    /// 每批进度记账（consumer 批间调用；终态后 no-op）。
    pub fn progress(&self, id: &str, rows: u64, bytes: u64) {
        let mut g = lock(&self.inner);
        if let Some(e) = g.get_mut(id)
            && e.state == ImportState::Running
        {
            e.rows = rows;
            e.bytes = bytes;
        }
    }

    /// 错误样本入账：error_count 恒 +1（语义计数），samples 截到 MAX_SAMPLES
    /// （先到者保留——与源文件头部对应，尾部截断）。终态后 no-op。
    pub fn push_sample(&self, id: &str, sample: ImportSample) {
        let mut g = lock(&self.inner);
        if let Some(e) = g.get_mut(id)
            && e.state == ImportState::Running
        {
            e.error_count += 1;
            if e.samples.len() < MAX_SAMPLES {
                e.samples.push(sample);
            }
        }
    }

    /// 取消：归属校验 → 置位 + notify_waiters。**幂等**：运行中首调返回 Some(true)；
    /// 重复调用与终态任务返回 Some(false) no-op。`None` = not found（不泄露存在性）。
    pub fn cancel(&self, id: &str, owner: &Owner) -> Option<bool> {
        if !handle_core::id_is_wellformed(PREFIX, id) {
            return None;
        }
        let mut g = lock(&self.inner);
        let e = g.get_mut(id)?;
        if !e.owner.same_subject(owner) {
            return None;
        }
        if e.state != ImportState::Running {
            return Some(false);
        }
        if e.cancel_requested {
            return Some(false); // 幂等：标志已置，consumer 批间必见，重复调用 no-op
        }
        e.cancel_requested = true;
        e.cancel.notify_waiters();
        Some(true)
    }

    /// consumer 批间取消检查（sticky 标志——notify_waiters 单发不留 permit，
    /// 批间轮询标志才是权威，同 REQ-11 F2 修法口径）。
    pub fn cancel_requested(&self, id: &str) -> bool {
        let g = lock(&self.inner);
        g.get(id).is_some_and(|e| e.cancel_requested)
    }

    /// consumer 退出时一次性提交终态；Running 才改写（先 settle 者赢）。
    pub fn finish(&self, id: &str, fin: Finish) {
        let now = ms_now();
        let mut g = lock(&self.inner);
        if let Some(e) = g.get_mut(id) {
            if e.state != ImportState::Running {
                return; // 终态幂等：先到者赢
            }
            e.finished_at_ms = Some(now);
            match fin {
                Finish::Done { rows, bytes } => {
                    e.state = ImportState::Done;
                    e.rows = rows;
                    e.bytes = bytes;
                }
                Finish::Failed { rows, bytes, error } => {
                    e.state = ImportState::Failed;
                    e.rows = rows;
                    e.bytes = bytes;
                    e.error = Some(error);
                }
                Finish::Cancelled { rows, bytes } => {
                    e.state = ImportState::Cancelled;
                    e.rows = rows;
                    e.bytes = bytes;
                }
            }
        }
    }

    /// 跨重启 not found 由 boot-tag id 形状天然成立。归属：他人 id 一律 None。
    pub fn status(&self, id: &str, owner: &Owner) -> Option<Value> {
        if !handle_core::id_is_wellformed(PREFIX, id) {
            return None;
        }
        let g = lock(&self.inner);
        let e = g.get(id)?;
        if !e.owner.same_subject(owner) {
            return None;
        }
        Some(json!({
            "taskId": id,
            "state": e.state.as_str(),
            "alias": e.alias,
            "table": e.table,
            "rows": e.rows,
            "bytes": e.bytes,
            "errors": e.error_count,
            "samples": e.samples,
            "startedAtMs": e.started_at_ms,
            "finishedAtMs": e.finished_at_ms,
            "error": e.error,
        }))
    }

    /// TTL 清扫：**终态**且 finished_at 早于 now-ttl 的条目摘表并返回 id
    /// （调用方即丢——import 无 blob 产物）；Running 豁免（在跑任务永不扫）。
    pub fn sweep(&self, now_ms: u64, ttl_ms: u64) -> Vec<String> {
        let cutoff = now_ms.saturating_sub(ttl_ms);
        let mut g = lock(&self.inner);
        let expired: Vec<String> = g
            .iter()
            .filter(|(_, e)| {
                e.state != ImportState::Running && e.finished_at_ms.is_some_and(|f| f <= cutoff)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            g.remove(id);
        }
        expired
    }

    /// TTL 回收器（懒启动，每 Registry 至多一个）。到点 sweep 摘表即丢
    /// （import 无 blob 产物，扫完无需清理外部存储）。
    pub fn arm_reaper(self: &Arc<Self>, interval: std::time::Duration, ttl: std::time::Duration) {
        if self
            .reaper_armed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let reg = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await; // 首个 tick 立即到——跳过，按整间隔扫
            loop {
                tick.tick().await;
                let _ = reg.sweep(ms_now(), ttl.as_millis() as u64);
            }
        });
    }
}

/// CSV/JSONL 源解析 + 列类型转换（T3）。行号权威：ParsedRow.line = 源文件绝对行号
/// （1-based，header 计 1）。解析器不 panic：引号不闭合/坏格/超长一律行级 Bad，
/// 行缓冲有界（逐记录切片，不累积）。
pub mod parse;

#[cfg(test)]
#[path = "db_import_tests.rs"]
mod tests;

/// 方言 SQL 渲染（T4）：多值 INSERT 经 sea-query（build_sql 渲染 + value_to_json 提参），
/// ON CONFLICT / ON DUPLICATE KEY / OR REPLACE 为字符串尾缀——**只拼 quote_ident 过的
/// 标识符与常量文本，值永不碰 SQL 文本**（注入红线：调用方须先过 has_column 白名单）。
pub mod render;

#[cfg(test)]
#[path = "db_import_render_tests.rs"]
mod render_tests;

#[cfg(test)]
#[path = "db_import_op_tests.rs"]
mod op_tests;

// ---------------------------------------------------------------------------
// ops（REQ-12 T5）：db.import / importStatus / importCancel——守卫矩阵 + 配额 + 登记
// ---------------------------------------------------------------------------

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use std::cell::RefCell;
use std::rc::Rc;

/// `db.import(args)` 入参（spec §3 逐字段 camelCase）。
#[derive(Debug, serde::Deserialize)]
pub struct ImportArgs {
    #[serde(rename = "table")]
    pub table: String,
    #[serde(rename = "schema", default)]
    pub schema: Option<String>,
    #[serde(rename = "blobKey", default)]
    pub blob_key: Option<String>,
    #[serde(rename = "rows", default)]
    pub rows: Option<Vec<serde_json::Map<String, Value>>>,
    #[serde(rename = "format")]
    pub format: String,
    #[serde(rename = "columns", default)]
    pub columns: Option<Vec<String>>,
    #[serde(rename = "mode", default)]
    pub mode: Option<String>,
    #[serde(rename = "conflictKeys", default)]
    pub conflict_keys: Option<Vec<String>>,
    #[serde(rename = "batchSize", default)]
    pub batch_size: Option<usize>,
    #[serde(rename = "header", default)]
    pub header: Option<bool>,
    #[serde(rename = "onError", default)]
    pub on_error: Option<String>,
    #[serde(rename = "maxErrors", default)]
    pub max_errors: Option<u64>,
}

/// 解析后的导入模式（render::ImportMode 的 op 侧形态，含冲突键）。
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Append,
    Upsert { conflict_keys: Vec<String> },
    Replace,
}

impl Mode {
    fn as_str(&self) -> &'static str {
        match self {
            Mode::Append => "append",
            Mode::Upsert { .. } => "upsert",
            Mode::Replace => "replace",
        }
    }
}

/// 结构化 unsupported（未知 format）：`OJ_DB_UNSUPPORTED`，data.capability 点名 format。
fn format_unsupported(format: &str) -> JsErrorBox {
    let mut e = super::db_error::unsupported("import", "format");
    e.message = format!("import format \"{format}\" is not supported (use \"csv\" or \"jsonl\")");
    e.data.insert("format".into(), Value::String(format.into()));
    JsErrorBox::from(e)
}

/// 结构化 import 预检拒绝：`OJ_DB_UNSUPPORTED(capability="import_under_guard")`。
/// scoped 表在 sql_guard 下一律 fail-closed——守卫只能验「某参数=当前 tid」，
/// 证明不了导入每行都属该租户（per-row 强制 = import 侧未来工作，spec §4.2）。
fn import_under_guard(table: &str) -> JsErrorBox {
    let mut e = super::db_error::unsupported("import", "import_under_guard");
    e.message = format!(
        "db.import on tenant-scoped table '{table}' is not supported under sql_guard (capability \"import_under_guard\"): per-row tenant enforcement is import-side work, tracked as future work"
    );
    JsErrorBox::from(e)
}

/// `db.import(args)`：守卫矩阵 → 配额 → 登记 → 审计 → 自驱 consumer，立即返 `{taskId}`。
/// T5 落同步面 + 占位 consumer（立即 Done{0,0}）；T6 替换真实现。
#[op2]
#[serde]
pub async fn op_db_import(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[serde] mut args: ImportArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    let (mode, on_error_skip) = validate_import_args(&args)?;
    let alias = import_guards(&state, &name, &args.table, &mode)?;
    let (da, section, registry, import_registry) = import_pool_arm(&state, &name)?;
    let (columns, batch_size, max_errors) = import_columns_quota(&args, &registry, &da, &section)?;
    let source = import_source_open(&state, &mut args, &columns, &registry, &da, &section).await?;
    let columns = source.columns().to_vec();
    let table_pk = registry
        .get(&args.table)
        .map(|t| t.primary_key.clone())
        .unwrap_or_default();
    // 7. 登记 → 审计 → consumer。
    let owner = super::db_session::owner_of(&state.borrow());
    let (task_id, _cancel) = import_registry
        .register(owner.clone(), alias.clone(), args.table.clone())
        .map_err(|e| JsErrorBox::generic(e.message()))?;
    import_registry.arm_reaper(
        std::time::Duration::from_secs(section.sweep_interval_secs),
        std::time::Duration::from_secs(section.ttl_secs),
    );
    let audit = {
        let g = state.borrow();
        g.borrow::<Arc<super::StableState>>().audit.clone()
    };
    let task_short = &task_id[..task_id.len().min(12)];
    audit.push(super::audit::AuditEvent {
        ts_ms: ms_now(),
        kind: "db.import.start".into(),
        user: owner.user.clone(),
        tenant: owner.tenant.clone(),
        module: None,
        source: "db.import",
        alias: alias.clone(),
        detail: format!(
            "task={task_short} mode={} format={}",
            mode.as_str(),
            args.format
        ),
    });
    // 自驱 consumer：源读 → 批渲染 → 批事务 → 终态 settle。
    let format = args.format.clone();
    tokio::spawn(run_import(
        task_id.clone(),
        import_registry,
        da,
        source,
        args.table.clone(),
        columns,
        mode,
        table_pk,
        batch_size,
        on_error_skip,
        max_errors,
        section.max_bytes,
        audit,
        owner,
        alias,
        format,
    ));
    Ok(json!({ "taskId": task_id }))
}

/// 相位 0：参数面校验 → (mode, on_error_skip)。format / schema / mode / onError 合法性，
/// blobKey×rows 恰一。
fn validate_import_args(args: &ImportArgs) -> Result<(Mode, bool), JsErrorBox> {
    match args.format.as_str() {
        "csv" | "jsonl" => {}
        other => return Err(format_unsupported(other)),
    }
    if let Some(s) = &args.schema {
        return Err(JsErrorBox::generic(format!(
            "db import: schema '{s}' is not supported yet (use table name only)"
        )));
    }
    let mode = match args.mode.as_deref().unwrap_or("append") {
        "append" => Mode::Append,
        "replace" => Mode::Replace,
        "upsert" => Mode::Upsert {
            conflict_keys: args.conflict_keys.clone().unwrap_or_default(),
        },
        other => {
            return Err(JsErrorBox::generic(format!(
                "db import: mode \"{other}\" is not supported (use \"append\", \"upsert\" or \"replace\")"
            )));
        }
    };
    let on_error_skip = match args.on_error.as_deref().unwrap_or("abort") {
        "abort" => false,
        "skip" => true,
        other => {
            return Err(JsErrorBox::generic(format!(
                "db import: onError \"{other}\" is not supported (use \"abort\" or \"skip\")"
            )));
        }
    };
    match (&args.blob_key, &args.rows) {
        (Some(_), Some(_)) => {
            return Err(JsErrorBox::generic(
                "db import: pass exactly one of blobKey or rows",
            ));
        }
        (None, None) => {
            return Err(JsErrorBox::generic(
                "db import: either blobKey or rows is required",
            ));
        }
        _ => {}
    }
    Ok((mode, on_error_skip))
}

/// 相位 1-4：表归属守卫 → sql_guard 预检 → 合成 SQL 租户裁决 → 访问控制。返回 db 别名。
fn import_guards(
    state: &Rc<RefCell<OpState>>,
    name: &str,
    table: &str,
    mode: &Mode,
) -> Result<String, JsErrorBox> {
    // 1. 表归属守卫（同 db.table() 构造器路径）。
    super::guard::check_table(state, table)?;
    // 2. import 预检：guard != Off && !system && 已登记且 tenant-scoped → fail-closed。
    {
        let g = state.borrow();
        let rs = g.borrow::<super::ReqState>();
        let asm = rs.assembly.clone().expect("assembly pinned at checkout");
        if asm.sql_guard != super::SqlGuard::Off
            && !rs.system
            && asm
                .registry
                .get(table)
                .is_some_and(|d| d.is_tenant_scoped())
        {
            return Err(import_under_guard(table));
        }
    }
    // 3. 合成 SQL 镜像裸 SQL 租户裁决（逐档复用 check_tenant_raw，不重写矩阵）。
    let synthetic = match mode {
        Mode::Replace => format!("truncate table {table}"),
        _ => format!("insert into {table} values (?)"),
    };
    super::guard::check_tenant_raw(state, &synthetic, &[])?;
    // 4. 访问控制：replace = truncate 分类（allow_ddl + G9 危险写确认门同档），
    //    append/upsert = insert 分类——全在 check_access 内部按首关键字裁决。
    let alias = super::guard::bound_db(state, name);
    super::db_policy::check_access(state, &alias, &synthetic)?;
    Ok(alias)
}

/// 相位 5 产物束：池臂访问器 + import 配额段 + schema 白名单 + 导入任务登记表。
type ImportArm = (
    Arc<dyn super::db::DataAccessor>,
    Arc<super::db_policy::DbImportSection>,
    Arc<super::registry::SchemaRegistry>,
    Arc<ImportRegistry>,
);

/// 相位 5：池臂裁决（事务内拒绝）+ 方言门 + (section, registry, import_registry) 提取。
fn import_pool_arm(state: &Rc<RefCell<OpState>>, name: &str) -> Result<ImportArm, JsErrorBox> {
    // 5. 池臂（与 export 同口径：事务里跑导入无意义——连接随请求死）。
    let da = match super::db::resolve_target(state, name)? {
        super::db::Target::Pool(da) => da,
        super::db::Target::Tx(_) => {
            return Err(JsErrorBox::generic(
                "db.import within an active transaction is not supported (import runs on the connection pool only)",
            ));
        }
    };
    // 门控：未知方言（如即将到来的 "jdbc" 插件）一律结构化 unsupported——run_import
    // 内部裸调 da.dialect()，未知方言下它在 detached 任务里 panic 会卡死任务（甚至
    // 经 V8 不可 unwinding 回调直接 abort 进程），必须先于一切方言分支拦住。
    let _dialect = super::db::require_known_dialect(da.dialect_info(), "import")?;
    let (section, registry, import_registry) = {
        let g = state.borrow();
        let asm = g
            .borrow::<super::ReqState>()
            .assembly
            .clone()
            .expect("assembly pinned at checkout");
        let st = g.borrow::<Arc<super::StableState>>();
        (
            st.import_section.clone(),
            asm.registry.clone(),
            st.import_registry.clone(),
        )
    };
    Ok((da, section, registry, import_registry))
}

/// 相位 6：列解析 + 白名单 + 内联行配额（登记前）→ (columns, batch_size, max_errors)。
/// blob 源的列在 consumer 首步从 csv 表头 / jsonl 首行键解析（读数前白名单校验）。
fn import_columns_quota(
    args: &ImportArgs,
    registry: &super::registry::SchemaRegistry,
    da: &Arc<dyn super::db::DataAccessor>,
    section: &super::db_policy::DbImportSection,
) -> Result<(Vec<String>, usize, u64), JsErrorBox> {
    let columns: Vec<String> = match (&args.columns, &args.rows) {
        (Some(c), _) => c.clone(),
        (None, Some(rows)) if !rows.is_empty() => {
            rows[0].keys().cloned().collect() // BTreeMap 键序 = 排序序（serde_json 无 preserve_order）
        }
        (None, Some(_)) => {
            return Err(JsErrorBox::generic(
                "db import: columns are required for an empty rows array",
            ));
        }
        (None, None) => Vec::new(),
    };
    if let Some(t) = registry.get(&args.table) {
        // sqlite 字面量 "rowid" 是内建准列（非用户字符串），upsert 键为 rowid 时放行
        let sqlite_rowid = da.dialect() == super::db::Dialect::Sqlite;
        for c in &columns {
            if !t.has_column(c) && !(sqlite_rowid && c == "rowid") {
                return Err(JsErrorBox::generic(format!(
                    "unknown column '{c}' in import columns"
                )));
            }
        }
    }
    if let Some(rows) = &args.rows {
        if rows.len() as u64 > section.max_rows {
            return Err(JsErrorBox::generic(format!(
                "db import: rows exceed db_import.max_rows ({})",
                section.max_rows
            )));
        }
        for row in rows {
            for k in row.keys() {
                if !columns.iter().any(|c| c == k) {
                    return Err(JsErrorBox::generic(format!(
                        "db import: row key '{k}' not in columns"
                    )));
                }
            }
        }
    }
    let batch_size = args
        .batch_size
        .unwrap_or(section.default_batch_size)
        .clamp(100, 50000);
    let max_errors = args.max_errors.unwrap_or(10).max(1);
    Ok((columns, batch_size, max_errors))
}

/// 相位 6b：源装配（登记前——blob 列解析/源读错误同步 fail-fast，不起任务）。
/// blob 源的列在此从 csv 表头 / jsonl 首行键解析（读数前白名单校验）。
async fn import_source_open(
    state: &Rc<RefCell<OpState>>,
    args: &mut ImportArgs,
    columns: &[String],
    registry: &super::registry::SchemaRegistry,
    da: &Arc<dyn super::db::DataAccessor>,
    section: &super::db_policy::DbImportSection,
) -> Result<RowSource, JsErrorBox> {
    let header = args.header.unwrap_or(args.format == "csv");
    let inline_bytes = args
        .rows
        .as_ref()
        .map(|rows| {
            rows.iter()
                .map(|r| serde_json::to_vec(r).map(|v| v.len() as u64).unwrap_or(0))
                .sum()
        })
        .unwrap_or(0);
    let source: RowSource = match (&args.blob_key, args.rows.take()) {
        (Some(key), None) => {
            let blob_reg = {
                let g = state.borrow();
                g.borrow::<Arc<super::StableState>>().blobs.clone()
            };
            let blob = blob_reg.default().ok_or_else(|| {
                JsErrorBox::generic("blob not configured (db.import blobKey source)")
            })?;
            match args.format.as_str() {
                "csv" => RowSource::Csv(Box::new(
                    CsvBlobSource::open(
                        blob,
                        key,
                        header,
                        columns,
                        registry,
                        &args.table,
                        da.dialect(),
                        section.max_bytes,
                    )
                    .await
                    .map_err(JsErrorBox::generic)?,
                )),
                _ => RowSource::Jsonl(Box::new(
                    JsonlBlobSource::open(
                        blob,
                        key,
                        columns,
                        registry,
                        &args.table,
                        da.dialect(),
                        section.max_bytes,
                    )
                    .await
                    .map_err(JsErrorBox::generic)?,
                )),
            }
        }
        (None, Some(rows)) => {
            if columns.is_empty() {
                return Err(JsErrorBox::generic(
                    "db import: columns are required for an empty rows array",
                ));
            }
            let pairs: Vec<(u64, serde_json::Map<String, Value>)> = rows
                .into_iter()
                .enumerate()
                .map(|(i, r)| (i as u64 + 1, r))
                .collect();
            RowSource::Inline {
                iter: pairs.into_iter(),
                columns: columns.to_vec(),
                bytes: inline_bytes,
            }
        }
        _ => unreachable!("blobKey/rows 恰一已在参数面裁决"),
    };
    Ok(source)
}

/// `importStatus(taskId)`：归属校验；未知/他人/跨重启一律 not found（不泄露存在性）。
#[op2]
#[serde]
pub async fn op_db_import_status(
    state: Rc<RefCell<OpState>>,
    #[string] task_id: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let (registry, owner) = {
        let g = state.borrow();
        let st = g.borrow::<Arc<super::StableState>>().clone();
        (st.import_registry.clone(), super::db_session::owner_of(&g))
    };
    registry.status(&task_id, &owner).ok_or_else(|| {
        JsErrorBox::generic(format!(
            "import task {} not found",
            super::handle_core::id_prefix(PREFIX, &task_id)
        ))
    })
}

/// `importCancel(taskId)`：幂等；not found 口径同 status。
#[op2]
#[serde]
pub async fn op_db_import_cancel(
    state: Rc<RefCell<OpState>>,
    #[string] task_id: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let (registry, owner) = {
        let g = state.borrow();
        let st = g.borrow::<Arc<super::StableState>>().clone();
        (st.import_registry.clone(), super::db_session::owner_of(&g))
    };
    match registry.cancel(&task_id, &owner) {
        Some(_) => Ok(json!({ "cancelled": true })),
        None => Err(JsErrorBox::generic(format!(
            "import task {} not found",
            super::handle_core::id_prefix(PREFIX, &task_id)
        ))),
    }
}

#[cfg(test)]
#[path = "db_import_consumer_tests.rs"]
mod consumer_tests;

// ---------------------------------------------------------------------------
// 行源 + consumer（REQ-12 T6）：blob read_range 窗口流式读 / 批事务 / abort / skip /
// maxErrors / 批间 cancel。行号权威全链路 = ParsedRow.line（源文件绝对行号）。
// ---------------------------------------------------------------------------

use super::db::Dialect;
use super::registry::ColumnType;

/// read_range 窗口（1 MiB）。
const READ_WINDOW: u64 = 1024 * 1024;

/// 行源错误：Bad = 行级解析错（abort/skip 由 consumer 裁决）；Io = 源读失败（任务级）。
#[derive(Debug)]
pub(crate) enum SourceErr {
    Bad(parse::ParseError),
    Io(String),
}

impl From<parse::ParseError> for SourceErr {
    fn from(e: parse::ParseError) -> Self {
        SourceErr::Bad(e)
    }
}

/// 列白名单 + 类型解析：已登记表逐列 has_column（未命中 → Err 点名列）；
/// 未登记表无白名单可验（守卫矩阵已放行）→ Unknown 类型按 text 处理。
fn columns_guard(
    columns: &[String],
    registry: &super::registry::SchemaRegistry,
    table: &str,
    dialect: super::db::Dialect,
) -> Result<Vec<ColumnType>, String> {
    match registry.get(table) {
        Some(t) => {
            let sqlite_rowid = dialect == super::db::Dialect::Sqlite;
            let mut types = Vec::with_capacity(columns.len());
            for c in columns {
                match t.columns.get(c) {
                    Some(d) => types.push(d.ty),
                    None if sqlite_rowid && c == "rowid" => types.push(ColumnType::Integer),
                    None => {
                        return Err(format!("unknown column '{c}' in import columns"));
                    }
                }
            }
            Ok(types)
        }
        None => Ok(vec![ColumnType::Unknown; columns.len()]),
    }
}

/// blob CSV 流式源：窗口递增读；缓冲只留「未解析余量 + 单窗口」
/// （行缓冲有界——跨窗 quoted 记录 ≤ 记录本身长度，不随文件增长）。
pub(crate) struct CsvBlobSource {
    blob: Arc<dyn super::blob::BlobBackend>,
    key: String,
    offset: u64,
    buf: Vec<u8>,
    pos: usize,
    line: u64,
    eof: bool,
    bytes_read: u64,
    max_bytes: u64, // 读中硬闸：超限即 Err（防无换行巨记录 OOM）
    columns: Vec<String>,
    col_types: Vec<ColumnType>,
}

impl CsvBlobSource {
    /// 打开：读首窗 → 解析列（args_columns 优先，否则表头记录）→ 白名单 + 类型。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open(
        blob: Arc<dyn super::blob::BlobBackend>,
        key: &str,
        header: bool,
        args_columns: &[String],
        registry: &super::registry::SchemaRegistry,
        table: &str,
        dialect: super::db::Dialect,
        max_bytes: u64,
    ) -> Result<Self, String> {
        let w = blob
            .read_range(key, 0, READ_WINDOW)
            .await
            .map_err(|e| format!("db import: blob read failed: {e}"))?;
        if w.is_empty() {
            return Err(format!("db import: blob source '{key}' is empty"));
        }
        let bytes_read = w.len() as u64;
        let safe = w
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(w.len());
        let (rec, phys) = parse::read_record(&w[..safe], 0)
            .map_err(|_| "db import: unterminated quoted field near line 1".to_string())?;
        let columns = if !args_columns.is_empty() {
            args_columns.to_vec()
        } else if header {
            parse::header_cells(rec)
                .ok_or_else(|| "db import: malformed csv header at line 1".to_string())?
        } else {
            return Err("db import: columns are required for csv with header=false".into());
        };
        let col_types = columns_guard(&columns, registry, table, dialect)?;
        let (pos, line) = if header {
            // pos 推进 = 切片长 + 1（切片只排除单个终止 \n）；line 计物理行（嵌入换行算）
            (rec.len() + 1, 1 + phys as u64)
        } else {
            (0, 1)
        };
        Ok(Self {
            blob,
            key: key.to_string(),
            offset: w.len() as u64,
            buf: w,
            pos,
            line,
            eof: false,
            bytes_read,
            max_bytes,
            columns,
            col_types,
        })
    }

    fn has_record(&self) -> bool {
        self.eof || self.buf[self.pos..].contains(&b'\n')
    }

    async fn fill(&mut self) -> Result<(), String> {
        if self.eof {
            return Ok(());
        }
        let w = self
            .blob
            .read_range(&self.key, self.offset, READ_WINDOW)
            .await
            .map_err(|e| format!("db import: blob read failed: {e}"))?;
        self.offset += w.len() as u64;
        self.bytes_read += w.len() as u64;
        // 读中硬闸：超限即拒（点名 max_bytes）——无换行巨记录不得缓冲到 OOM
        if self.bytes_read > self.max_bytes {
            return Err(format!(
                "db import: source exceeds db_import.max_bytes ({})",
                self.max_bytes
            ));
        }
        if w.is_empty() {
            self.eof = true;
        } else {
            self.buf.extend_from_slice(&w);
        }
        Ok(())
    }

    pub(crate) async fn next_row(&mut self) -> Result<Option<parse::ParsedRow>, SourceErr> {
        loop {
            if self.pos >= self.buf.len() {
                if self.eof {
                    return Ok(None);
                }
                self.fill().await.map_err(SourceErr::Io)?;
                if self.pos >= self.buf.len() && self.eof {
                    return Ok(None);
                }
                continue;
            }
            if !self.has_record() {
                self.fill().await.map_err(SourceErr::Io)?;
                continue;
            }
            let start_line = self.line;
            let safe_end = if self.eof {
                self.buf.len()
            } else {
                self.pos
                    + self.buf[self.pos..]
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map(|i| i + 1)
                        .unwrap_or(self.buf.len())
            };
            match parse::read_record(&self.buf[self.pos..safe_end], 0) {
                Ok((rec, phys)) => {
                    // 先用完 rec（借自 self.buf），再动 self.buf，避免借用冲突
                    let row =
                        parse::row_from_record(rec, start_line, &self.columns, &self.col_types);
                    // 推进 = 切片长 + 1（切片只排除单个终止 \n；嵌入换行已在切片内）
                    let advance = rec.len() + 1;
                    self.pos += advance;
                    self.line += phys as u64;
                    if self.pos > READ_WINDOW as usize {
                        self.buf.drain(..self.pos);
                        self.pos = 0;
                    }
                    return row.map(Some).map_err(SourceErr::Bad);
                }
                Err(()) => {
                    if self.eof {
                        // 不闭合引号到 EOF：该行 Bad，吞掉剩余输入防死循环
                        let raw = String::from_utf8_lossy(&self.buf[self.pos..]).into_owned();
                        self.pos = self.buf.len();
                        return Err(SourceErr::Bad(parse::ParseError::Bad {
                            line: start_line,
                            reason: "unterminated quoted field".into(),
                            raw,
                        }));
                    }
                    self.fill().await.map_err(SourceErr::Io)?;
                }
            }
        }
    }
}

/// blob JSONL 流式源：逐物理行；列从 args_columns 或首个非空白行键解析。
pub(crate) struct JsonlBlobSource {
    blob: Arc<dyn super::blob::BlobBackend>,
    key: String,
    offset: u64,
    buf: Vec<u8>,
    pos: usize,
    line: u64,
    eof: bool,
    bytes_read: u64,
    max_bytes: u64, // 读中硬闸（同 CsvBlobSource）
    columns: Vec<String>,
    pending: Option<(u64, String)>,
}

impl JsonlBlobSource {
    pub(crate) async fn open(
        blob: Arc<dyn super::blob::BlobBackend>,
        key: &str,
        args_columns: &[String],
        registry: &super::registry::SchemaRegistry,
        table: &str,
        dialect: super::db::Dialect,
        max_bytes: u64,
    ) -> Result<Self, String> {
        let mut s = Self {
            blob,
            key: key.to_string(),
            offset: 0,
            buf: Vec::new(),
            pos: 0,
            line: 1,
            eof: false,
            bytes_read: 0,
            max_bytes,
            columns: Vec::new(),
            pending: None,
        };
        // 首个非空白行：定列（缺省 = 行键），并留作 pending。
        loop {
            let (line_no, text) = match s.next_line().await? {
                Some(v) => v,
                None => return Err(format!("db import: blob source '{key}' has no data rows")),
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            s.columns = if !args_columns.is_empty() {
                args_columns.to_vec()
            } else {
                let v: Value = serde_json::from_str(trimmed)
                    .map_err(|e| format!("db import: invalid json at line {line_no}: {e}"))?;
                let obj = v
                    .as_object()
                    .ok_or_else(|| format!("db import: line {line_no} must be a json object"))?;
                obj.keys().cloned().collect()
            };
            columns_guard(&s.columns, registry, table, dialect)?;
            s.pending = Some((line_no, trimmed.to_string()));
            return Ok(s);
        }
    }

    /// 取一条完整物理行（含行号）；EOF 且无余量 → None。
    async fn next_line(&mut self) -> Result<Option<(u64, String)>, String> {
        loop {
            if let Some(i) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                let line_no = self.line;
                let text = String::from_utf8_lossy(&self.buf[self.pos..self.pos + i])
                    .trim_end_matches('\r')
                    .to_string();
                self.pos += i + 1;
                self.line += 1;
                if self.pos > READ_WINDOW as usize {
                    self.buf.drain(..self.pos);
                    self.pos = 0;
                }
                return Ok(Some((line_no, text)));
            }
            if self.eof {
                if self.pos < self.buf.len() {
                    let raw = self.buf[self.pos..].to_vec();
                    self.pos = self.buf.len();
                    let line_no = self.line;
                    return Ok(Some((line_no, String::from_utf8_lossy(&raw).to_string())));
                }
                return Ok(None);
            }
            let w = self
                .blob
                .read_range(&self.key, self.offset, READ_WINDOW)
                .await
                .map_err(|e| format!("db import: blob read failed: {e}"))?;
            self.offset += w.len() as u64;
            self.bytes_read += w.len() as u64;
            // 读中硬闸：超限即拒（点名 max_bytes）——单行巨 JSON 不得缓冲到 OOM
            if self.bytes_read > self.max_bytes {
                return Err(format!(
                    "db import: source exceeds db_import.max_bytes ({})",
                    self.max_bytes
                ));
            }
            if w.is_empty() {
                self.eof = true;
            } else {
                self.buf.extend_from_slice(&w);
            }
        }
    }

    pub(crate) async fn next_row(&mut self) -> Result<Option<parse::ParsedRow>, SourceErr> {
        loop {
            let (line_no, text) = match self.pending.take() {
                Some(v) => v,
                None => match self.next_line().await.map_err(SourceErr::Io)? {
                    Some(v) => v,
                    None => return Ok(None),
                },
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue; // 空白行跳过（绝对行号已推进）
            }
            return parse::jsonl_row(trimmed, line_no, &self.columns)
                .map(Some)
                .map_err(SourceErr::Bad);
        }
    }
}

/// 统一行源：内联 rows / blob csv / blob jsonl。
pub(crate) enum RowSource {
    Inline {
        iter: std::vec::IntoIter<(u64, serde_json::Map<String, Value>)>,
        columns: Vec<String>,
        bytes: u64,
    },
    Csv(Box<CsvBlobSource>),
    Jsonl(Box<JsonlBlobSource>),
}

impl RowSource {
    pub(crate) fn columns(&self) -> &[String] {
        match self {
            RowSource::Inline { columns, .. } => columns,
            RowSource::Csv(s) => &s.columns,
            RowSource::Jsonl(s) => &s.columns,
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        match self {
            RowSource::Inline { bytes, .. } => *bytes,
            RowSource::Csv(s) => s.bytes_read,
            RowSource::Jsonl(s) => s.bytes_read,
        }
    }

    pub(crate) async fn next_row(&mut self) -> Result<Option<parse::ParsedRow>, SourceErr> {
        match self {
            RowSource::Inline { iter, columns, .. } => {
                let Some((line, obj)) = iter.next() else {
                    return Ok(None);
                };
                let values = columns
                    .iter()
                    .map(|c| obj.get(c).cloned().unwrap_or(Value::Null))
                    .collect();
                Ok(Some(parse::ParsedRow { values, line }))
            }
            RowSource::Csv(s) => s.next_row().await,
            RowSource::Jsonl(s) => s.next_row().await,
        }
    }
}

/// 收一批（至多 n 行）：skip 模式的行级错在此记 samples 继续；abort 模式的
/// 解析错即刻整任务 Failed。返回 Ok((批, 源尽)) 或 Err(任务级失败原因)。
async fn collect_batch(
    source: &mut RowSource,
    n: usize,
    skip: bool,
    max_errors: u64,
    errors: &mut u64,
    registry: &ImportRegistry,
    task_id: &str,
) -> Result<(Vec<(Vec<Value>, u64)>, bool), String> {
    let mut batch = Vec::with_capacity(n.min(1024));
    let mut done = false;
    while batch.len() < n && !done {
        match source.next_row().await {
            Ok(Some(row)) => batch.push((row.values, row.line)),
            Ok(None) => done = true,
            Err(SourceErr::Io(e)) => return Err(e),
            Err(SourceErr::Bad(parse::ParseError::Bad { line, reason, raw })) => {
                registry.push_sample(
                    task_id,
                    ImportSample {
                        line,
                        reason: reason.clone(),
                        raw: Some(raw),
                    },
                );
                *errors += 1;
                if !skip {
                    return Err(format!("db import: row {line}: {reason}"));
                }
                if *errors > max_errors {
                    return Err(format!("db import: errors exceed maxErrors ({max_errors})"));
                }
            }
        }
    }
    Ok((batch, done))
}

/// consumer 终局分类（自 run_import 内嵌上提）。
enum End {
    Done,
    Failed(String),
    Cancelled,
}

/// 执行一批：skip = 批内逐行 INSERT（行级错记 sample 继续，超 maxErrors 整批败）；
/// abort = 多值整批（批错即整批回滚，由调用侧 rollback）。tx 由调用侧持有。
#[allow(clippy::too_many_arguments)]
async fn exec_rows(
    tx: &mut dyn super::db::TxSession,
    dialect: Dialect,
    table: &str,
    columns: &[String],
    batch: &[(Vec<Value>, u64)],
    mode: &render::ImportMode,
    table_pk: &[String],
    skip: bool,
    registry: &ImportRegistry,
    task_id: &str,
    errors: &mut u64,
    max_errors: u64,
) -> Result<(), String> {
    if skip {
        for (values, line) in batch {
            let b = render::render_batch(
                dialect,
                table,
                columns,
                std::slice::from_ref(values),
                mode,
                table_pk,
            )?;
            if let Err(e) = tx.exec(&b.sql, &b.params).await {
                *errors += 1;
                registry.push_sample(
                    task_id,
                    ImportSample {
                        line: *line,
                        reason: format!("insert failed: {e}"),
                        raw: Some(serde_json::to_string(values).unwrap_or_default()),
                    },
                );
                if *errors > max_errors {
                    return Err(format!("db import: errors exceed maxErrors ({max_errors})"));
                }
            }
        }
        Ok(())
    } else {
        let values: Vec<Vec<Value>> = batch.iter().map(|(v, _)| v.clone()).collect();
        let b = render::render_batch(dialect, table, columns, &values, mode, table_pk)?;
        tx.exec(&b.sql, &b.params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// 收口：commit（single-tx Done）/ rollback（其余），终态 settle（先到者赢）。
async fn settle_finish(
    end: End,
    tx_holder: &mut Option<Box<dyn super::db::TxSession>>,
    all_or_nothing: bool,
    committed: u64,
    source: &RowSource,
) -> Finish {
    match end {
        End::Done => {
            if let Some(tx) = tx_holder.take() {
                if let Err(e) = tx.commit().await {
                    let _ = tx.rollback().await;
                    Finish::Failed {
                        rows: 0,
                        bytes: source.bytes(),
                        error: format!("commit failed: {e}"),
                    }
                } else {
                    Finish::Done {
                        rows: committed,
                        bytes: source.bytes(),
                    }
                }
            } else {
                Finish::Done {
                    rows: committed,
                    bytes: source.bytes(),
                }
            }
        }
        End::Cancelled => {
            if let Some(tx) = tx_holder.take() {
                let _ = tx.rollback().await; // sqlite 特例：全回滚
            }
            Finish::Cancelled {
                rows: if all_or_nothing { 0 } else { committed },
                bytes: source.bytes(),
            }
        }
        End::Failed(e) => {
            if let Some(tx) = tx_holder.take() {
                let _ = tx.rollback().await; // sqlite 特例：全回滚
            }
            Finish::Failed {
                rows: if all_or_nothing { 0 } else { committed },
                bytes: source.bytes(),
                error: e,
            }
        }
    }
}

/// consumer 执行体（T6）：批事务 + 批间 cancel + abort/skip/maxErrors。
/// rows 语义 = 已提交行数（取消不回退）；sqlite 全单事务特例下取消/失败 = 全回滚
/// （无中间提交可保留，rows=0——spec §4.3 性能关键句的代价面，文档钉死）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_import(
    task_id: String,
    registry: Arc<ImportRegistry>,
    da: Arc<dyn super::db::DataAccessor>,
    mut source: RowSource,
    table: String,
    columns: Vec<String>,
    mode: Mode,
    table_pk: Vec<String>,
    batch_size: usize,
    skip: bool,
    max_errors: u64,
    max_bytes: u64,
    audit: Arc<super::audit::AuditStore>,
    owner: Owner,
    alias: String,
    _format: String, // 源已自带格式；参数保留给审计/日志面
) {
    let dialect = da.dialect();
    let ncols = columns.len().max(1);
    let render_mode = |keys: &[String]| match &mode {
        Mode::Append | Mode::Replace => render::ImportMode::Append,
        Mode::Upsert { .. } => render::ImportMode::Upsert {
            conflict_keys: keys.to_vec(),
        },
    };
    let keys: Vec<String> = match &mode {
        Mode::Upsert { conflict_keys } => conflict_keys.clone(),
        _ => Vec::new(),
    };
    let single_tx = dialect == Dialect::Sqlite; // sqlite 全单事务特例（含 replace）
    let mut errors: u64 = 0;
    let mut committed: u64 = 0;

    let bytes = |source: &RowSource| source.bytes();

    // 主循环：multi-tx（网络方言批事务）或 single-tx（sqlite / replace）。
    let mut tx_holder: Option<Box<dyn super::db::TxSession>> = None;
    let end: End = async {
        if single_tx || mode == Mode::Replace {
            match da.begin().await {
                Ok(t) => tx_holder = Some(t),
                Err(e) => return End::Failed(format!("begin failed: {e}")),
            }
            if mode == Mode::Replace {
                let del = match render::render_delete(dialect, &table) {
                    Ok(d) => d,
                    Err(e) => return End::Failed(e),
                };
                if let Err(e) = tx_holder.as_mut().expect("set").exec(&del, &[]).await {
                    let _ = tx_holder.as_mut().expect("set").rollback().await;
                    return End::Failed(format!("replace delete failed: {e}"));
                }
            }
        }
        loop {
            // 批间取消（sticky 标志——notify 只作唤醒，权威是标志本身）
            if registry.cancel_requested(&task_id) {
                return End::Cancelled;
            }
            if source.bytes() > max_bytes {
                return End::Failed(format!(
                    "db import: source exceeds db_import.max_bytes ({max_bytes})"
                ));
            }
            let n = render::batch_rows(dialect, usize::MAX, batch_size, ncols);
            let (batch, done) = match collect_batch(
                &mut source,
                n,
                skip,
                max_errors,
                &mut errors,
                &registry,
                &task_id,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return End::Failed(e),
            };
            if batch.is_empty() {
                return End::Done; // 源尽（或 skip 滤空）
            }
            let tx = tx_holder.as_deref_mut();
            let r = match tx {
                Some(tx) => {
                    exec_rows(
                        tx,
                        dialect,
                        &table,
                        &columns,
                        &batch,
                        &render_mode(&keys),
                        &table_pk,
                        skip,
                        &registry,
                        &task_id,
                        &mut errors,
                        max_errors,
                    )
                    .await
                }
                None => {
                    // 网络方言批事务：begin → exec → commit
                    match da.begin().await {
                        Ok(mut tx) => {
                            let r = exec_rows(
                                &mut *tx,
                                dialect,
                                &table,
                                &columns,
                                &batch,
                                &render_mode(&keys),
                                &table_pk,
                                skip,
                                &registry,
                                &task_id,
                                &mut errors,
                                max_errors,
                            )
                            .await;
                            match r {
                                Ok(()) => match tx.commit().await {
                                    Ok(()) => Ok(()),
                                    Err(e) => {
                                        let _ = tx.rollback().await;
                                        Err(format!("commit failed: {e}"))
                                    }
                                },
                                Err(e) => {
                                    let _ = tx.rollback().await;
                                    Err(e)
                                }
                            }
                        }
                        Err(e) => Err(format!("begin failed: {e}")),
                    }
                }
            };
            if let Err(e) = r {
                return End::Failed(e);
            }
            committed += batch.len() as u64;
            registry.progress(&task_id, committed, bytes(&source));
            if done {
                return End::Done;
            }
        }
    }
    .await;

    // 收口：commit（single-tx Done）/ rollback（其余），终态 settle（先到者赢）。
    let fin = settle_finish(
        end,
        &mut tx_holder,
        single_tx || mode == Mode::Replace,
        committed,
        &source,
    )
    .await;
    let (final_state, err_detail) = match &fin {
        Finish::Done { .. } => ("done", ""),
        Finish::Failed { error, .. } => ("failed", error.as_str()),
        Finish::Cancelled { .. } => ("cancelled", ""),
    };
    let final_rows = match &fin {
        Finish::Done { rows, .. } => *rows,
        Finish::Failed { rows, .. } => *rows,
        Finish::Cancelled { rows, .. } => *rows,
    };
    let final_bytes = match &fin {
        Finish::Done { bytes, .. } => *bytes,
        Finish::Failed { bytes, .. } => *bytes,
        Finish::Cancelled { bytes, .. } => *bytes,
    };
    audit.push(super::audit::AuditEvent {
        ts_ms: ms_now(),
        kind: format!("db.import.{final_state}"),
        user: owner.user.clone(),
        tenant: owner.tenant.clone(),
        module: None,
        source: "db.import",
        alias,
        detail: format!(
            "task={} rows={final_rows} bytes={final_bytes} {err_detail}",
            &task_id[..task_id.len().min(12)],
        ),
    });
    registry.finish(&task_id, fin);
}

#[cfg(test)]
#[path = "db_import_cov_tests.rs"]
mod cov_tests;
