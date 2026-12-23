use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use sea_query::{
    Alias, Expr, IntoColumnRef, OnConflict, Query, ReturningClause, SqliteQueryBuilder, Value as Qv,
};
use serde::Deserialize;
use serde_json::Value;

use super::super::db::{Dialect, require_known_dialect};
use super::super::registry::SchemaRegistry;
use super::super::{BridgeResult, DataAccessor, StableState};

use super::cond::*;
use super::guards::*;
use super::select::*;
use super::types::*;

/// 对 build_sql 生成串做首前缀替换（`INSERT INTO ` → `<kw> INTO `）。
///
/// **这是唯一 sanctioned 的生成串改写点，新增用途需评审。** sea-query 不支持
/// sqlite 的 `INSERT OR IGNORE` / mysql 的 `INSERT IGNORE` 前缀形态，而这两个
/// 形态是各自方言上「幂等 INSERT…SELECT」的唯一合法出口（sqlite upsert 子句
/// 只能跟 VALUES；mysql 恒等赋值在 SELECT 源含同名列时 1052 歧义）。
///
/// 安全面：替换的是**固定关键字串**，无任何用户输入进 SQL 文本（标识符仍走
/// SchemaRegistry、值仍走 sea-query Values 绑定参数）。锚前缀校验**构造期
/// 生效**（本仓只产 release，`debug_assert!` 会被编译掉）——不匹配返回 Err，
/// 绝不静默退回没有冲突子句的普通 INSERT（那会让 orIgnore 的幂等承诺悄悄失效）。
pub(super) fn apply_conflict_resolution(
    sql: String,
    s: IgnoreStrategy,
) -> Result<String, JsErrorBox> {
    const ANCHOR: &str = "INSERT INTO ";
    let kw = match s {
        IgnoreStrategy::SqliteOrIgnorePrefix => "INSERT OR IGNORE",
        IgnoreStrategy::MySqlInsertIgnorePrefix => "INSERT IGNORE",
        _ => return Ok(sql),
    };
    if !sql.starts_with(ANCHOR) {
        return Err(JsErrorBox::generic(format!(
            "insert conflict-resolution prefix patch: generated SQL does not start with \
             '{ANCHOR}' (got prefix ..={:?}) — sea-query rendering drifted, refusing to \
             silently degrade orIgnore into a plain INSERT",
            sql.chars().take(ANCHOR.len() + 8).collect::<String>()
        )));
    }
    Ok(sql.replacen(ANCHOR, &format!("{kw} INTO "), 1))
}

/// union 种类（Intersect/Except 不做：mysql 旧版本不支持且无用例）。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum UnionKind {
    #[default]
    Distinct,
    All,
}

/// union 成员臂：kind + 嵌套 select req（显式列 + 禁排序分页，构造期校验）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UnionArm {
    #[serde(default)]
    pub(super) kind: UnionKind,
    pub(super) query: Box<QueryReq>,
}

/// CTE（非递归；columns 必填——CTE 输出列即后续解析的白名单）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CteReq {
    pub(super) name: String,
    pub(super) columns: Vec<String>,
    pub(super) query: Box<QueryReq>,
}

/// 隐式 LIMIT（顶层 select 未给 limit 时补上）与显式 limit 的 clamp 硬顶（防 DoS）。
pub const LIMIT_DEFAULT: u32 = 100;

pub const LIMIT_MAX: u32 = 1000;

pub(super) const COND_DEPTH_MAX: usize = 8;

/// 嵌套 select 最大层数（子查询/exists 共用；顶层为 0）。
pub(super) const REQ_NEST_MAX: u8 = 4;

/// insert-from-select 的租户常量列别名（守卫内部注入，用户不可指定同名列）。
pub(super) const TENANT_LIT_ALIAS: &str = "__oj_tenant";

/// 动词×字段兼容矩阵（op 侧权威——fromJSON 可完全绕过 JS 链层）。
pub(super) fn validate_verb(req: &QueryReq) -> Result<(), JsErrorBox> {
    let reject =
        |verb: &str, f: &str| Err(JsErrorBox::generic(format!("{verb} does not accept {f}")));
    // 别名只在 select/join 成立（方言的 INSERT/UPDATE/DELETE 不支持 `AS` 别名），
    // 带别名的 DML 会让列限定指向一张 SQL 里不存在的表 → 显式拒绝（v0.1.81）。
    if req.table.alias.is_some() && !matches!(req.verb, Verb::Select) {
        return Err(JsErrorBox::generic(
            "table alias is not supported on insert/update/delete",
        ));
    }
    match req.verb {
        Verb::Select => {
            if !req.values.is_empty() {
                return reject("select", "values");
            }
            if !req.sets.is_empty() {
                return reject("select", "sets");
            }
            if !req.returning.is_empty() {
                return reject("select", "returning");
            }
            // orIgnore / fromSelect 是 INSERT 的尾部子句，挂在其他动词上无处可渲染
            // → 显式拒绝，而不是静默丢弃（v0.1.81）。
            if req.or_ignore {
                return reject("select", "orIgnore");
            }
            if req.from_select.is_some() || !req.insert_cols.is_empty() {
                return reject("select", "fromSelect");
            }
        }
        Verb::Insert => {
            // values 与 fromSelect 互斥且必居其一（v0.1.81）：两条都走的语义无法定义
            // （是插入字面量行还是插入查询结果？），宁可报错也不猜。
            if !req.values.is_empty() && req.from_select.is_some() {
                return Err(JsErrorBox::generic(
                    "insert takes either values or fromSelect, not both",
                ));
            }
            if req.values.is_empty() && req.from_select.is_none() {
                return Err(JsErrorBox::generic(
                    "insert needs either values or fromSelect",
                ));
            }
            if req.from_select.is_some() && req.insert_cols.is_empty() {
                return Err(JsErrorBox::generic(
                    "insert fromSelect needs insert columns",
                ));
            }
            // 列清单只在 fromSelect 路径上有意义（values 路径的列名取自行对象）——
            // 给了却不用 = 用户以为生效了，必须报错。
            if req.from_select.is_none() && !req.insert_cols.is_empty() {
                return Err(JsErrorBox::generic(
                    "insert columns are only allowed with fromSelect",
                ));
            }
            // 源 select 与 union 臂同一把尺子（动词/嵌套深度/with-unions/裸 offset）。
            if let Some(src) = req.from_select.as_deref() {
                validate_nested(src, 0, "fromSelect")?;
                // 源列必须逐个点名：`select(["*"])` 与「不写 select」都按 registry 的
                // HashMap 顺序摊成全列，而 INSERT ... SELECT 是按**位置**对齐的——
                // 顺序不定等于列名串位（name 写进 age）。宁可要用户多敲几个字。
                if src.columns.is_empty() || src.columns.iter().any(|c| matches!(c, ColSpec::Star))
                {
                    return Err(JsErrorBox::generic(
                        "fromSelect source needs explicit columns (no '*' / omission)",
                    ));
                }
            }
            if !req.conditions.is_empty() {
                return reject("insert", "where");
            }
            if !req.order_by.is_empty() {
                return reject("insert", "orderBy");
            }
            if req.limit.is_some() || req.offset.is_some() {
                return reject("insert", "limit/offset");
            }
            if !req.joins.is_empty() {
                return reject("insert", "joins");
            }
            if req.distinct {
                return reject("insert", "distinct");
            }
            if !req.group_by.is_empty() {
                return reject("insert", "groupBy");
            }
            if req.having.is_some() {
                return reject("insert", "having");
            }
            if !req.unions.is_empty() {
                return reject("insert", "unions");
            }
            if !req.with.is_empty() {
                return reject("insert", "with");
            }
            if !req.columns.is_empty() {
                return reject("insert", "columns");
            }
        }
        Verb::Update | Verb::Delete => {
            // truncate 只在 delete 成立（v0.1.82）：update().truncate() 是矛盾语义，显式拒绝。
            if req.truncate && req.verb == Verb::Update {
                return reject("update", "truncate");
            }
            if !req.joins.is_empty() {
                return reject("update/delete", "joins");
            }
            if !req.columns.is_empty() {
                return reject("update/delete", "columns");
            }
            if !req.returning.is_empty() {
                return reject("update/delete", "returning");
            }
            if req.distinct {
                return reject("update/delete", "distinct");
            }
            if !req.group_by.is_empty() {
                return reject("update/delete", "groupBy");
            }
            if req.having.is_some() {
                return reject("update/delete", "having");
            }
            if !req.unions.is_empty() {
                return reject("update/delete", "unions");
            }
            if !req.with.is_empty() {
                return reject("update/delete", "with");
            }
            if req.verb == Verb::Update && req.sets.is_empty() {
                return Err(JsErrorBox::generic("update needs non-empty sets"));
            }
            if req.or_ignore {
                return reject("update/delete", "orIgnore");
            }
            if req.from_select.is_some() || !req.insert_cols.is_empty() {
                return reject("update/delete", "fromSelect");
            }
            // 空 and/or 组在 CondTree Deserialize 已拒 → 非空即叶子 ≥ 1。
            // truncate（v0.1.82）就是要无 where，跳过该门禁；用户自带 where 已在
            // op 入口的 validate_truncate 拒掉（租户注入叶在此之前发生，照常渲染）。
            if req.conditions.is_empty() && !req.truncate {
                return Err(JsErrorBox::generic(format!(
                    "{:?} requires where (leaf count >= 1)",
                    req.verb
                )));
            }
            if req.limit.is_some() || req.offset.is_some() {
                return reject("update/delete", "limit/offset");
            }
        }
    }
    Ok(())
}

/// 纯构造：白名单校验 → sea-query → 方言 SQL + JSON 参数（不触 OpState/连接/tx）。
/// 动词分发：select/insert/update/delete 四分支平级，列一律白名单校验、值一律参数化。
pub(super) fn build_statement(
    req: &QueryReq,
    reg: &SchemaRegistry,
    dialect: Dialect,
) -> Result<(String, Vec<Value>), JsErrorBox> {
    validate_verb(req)?;
    let bx = Build { reg, dialect };
    let params_of =
        |(sql, values): (String, sea_query::Values)| -> Result<(String, Vec<Value>), JsErrorBox> {
            let params = values.iter().map(value_to_json).collect::<Result<_, _>>()?;
            Ok((sql, params))
        };
    match req.verb {
        Verb::Select => {
            // WITH 先校验装配（名称/列形状/嵌套约束须先于主语句解析——CTE 基表
            // 依赖声明合法），再方言 build；参数由 sea-query 跨整棵语句树统一收集。
            let clause = if req.with.is_empty() {
                None
            } else {
                Some(build_with_clause(req, bx, 0)?)
            };
            let sel = build_select_stmt(req, bx, 0, false)?;
            match clause {
                None => params_of(build_sql(dialect, &sel)),
                Some(c) => params_of(build_sql(dialect, &sel.with(c))),
            }
        }
        Verb::Insert => {
            let (ins, strategy) = build_insert_stmt(req, reg, bx)?;
            let (sql, values) = build_sql(dialect, &ins);
            let sql = match strategy {
                Some(
                    s @ (IgnoreStrategy::SqliteOrIgnorePrefix
                    | IgnoreStrategy::MySqlInsertIgnorePrefix),
                ) => apply_conflict_resolution(sql, s)?,
                _ => sql,
            };
            params_of((sql, values))
        }
        Verb::Update => params_of(build_sql(dialect, &build_update_stmt(req, reg, bx)?)),
        Verb::Delete => params_of(build_sql(dialect, &build_delete_stmt(req, reg, bx)?)),
    }
}

/// INSERT 构造：目标列白名单 → fromSelect / values → 冲突解决（orIgnore）→ returning。
/// 返回语句与冲突策略（sqlite/mysql 的前缀补丁由调用方在生成 SQL 后套用）。
fn build_insert_stmt<'a>(
    req: &QueryReq,
    reg: &'a SchemaRegistry,
    bx: Build<'a>,
) -> Result<(sea_query::InsertStatement, Option<IgnoreStrategy>), JsErrorBox> {
    let dialect = bx.dialect;
    let table = reg
        .get(&req.table.name)
        .ok_or_else(|| JsErrorBox::generic(format!("unknown table '{}'", req.table.name)))?;
    let mut ins = Query::insert();
    // INSERT 无 FROM 语义需求 → 恒用真名（别名在动词矩阵里已被拒）。
    ins.into_table(Alias::new(&req.table.name));
    if let Some(src) = req.from_select.as_deref() {
        // 目标列同样走白名单：写侧列名一律来自 registry，拼接面只在
        // `Alias::new`（sea-query 侧）和这里（注入面）。
        for c in &req.insert_cols {
            if !table.has_column(c) {
                return Err(JsErrorBox::generic(format!(
                    "unknown column '{c}' in insert columns"
                )));
            }
        }
        ins.columns(req.insert_cols.iter().map(Alias::new));
        let sel = build_select_stmt(src, bx, 0, true)?;
        // 列数与源产出列数由 sea-query 在 `select_from` 里对齐：
        // 少了漏列、多了串行，两种错都是运行时才炸的 INSERT 语法错。
        // sea-query 的 Error 当前只有列数/值数不匹配一种形态。
        let mismatch = |sea_query::error::Error::ColValNumMismatch { col_len, val_len }| {
            JsErrorBox::generic(format!(
                "insert declares {col_len} columns but the source select yields {val_len}"
            ))
        };
        ins.select_from(sel).map_err(mismatch)?;
    } else {
        let keys: Vec<String> = req.values[0].keys().cloned().collect();
        for k in &keys {
            if !table.has_column(k) {
                return Err(JsErrorBox::generic(format!(
                    "unknown column '{k}' in insert values"
                )));
            }
        }
        ins.columns(keys.iter().map(Alias::new));
        for row in &req.values {
            if row.len() != keys.len() || !row.keys().all(|k| keys.contains(k)) {
                return Err(JsErrorBox::generic(
                    "insert rows must share identical key sets",
                ));
            }
            let vals: Vec<Expr> = keys.iter().map(|k| Expr::val(to_qv(&row[k]))).collect();
            ins.values(vals)
                .map_err(|e| JsErrorBox::generic(format!("insert values: {e}")))?;
        }
    }
    // orIgnore（v0.1.81；v0.1.128 统一走 ignore_strategy 分派）：
    // 冲突行静默跳过，不抛唯一键冲突。
    // - sqlite / pg：`ON CONFLICT DO NOTHING`（无参）；
    // - mysql：无原生 DO NOTHING；8.0.20+ 才认，旧版只有
    //   `ON DUPLICATE KEY UPDATE <pk> = <pk>` 这个恒等赋值可用，
    //   故必须知道主键列名——没有主键就无从构造，直接拒绝而不是猜列名。
    // - sqlite/mysql 的 fromSelect 形态退到冲突解决子句前缀（OR IGNORE /
    //   INSERT IGNORE），见 apply_conflict_resolution。
    let strategy = req
        .or_ignore
        .then(|| ignore_strategy(dialect, req.from_select.is_some()));
    if let Some(IgnoreStrategy::MySqlDuplicateKeyIdentity) = strategy {
        if table.primary_key.is_empty() {
            return Err(JsErrorBox::generic(format!(
                "orIgnore on mysql requires a primary key on table '{}'",
                req.table.name
            )));
        }
        // mysql 渲染时丢弃 target 列表，只有 action 用得上（恒等赋值）。
        let mut oc = OnConflict::new();
        ins.on_conflict(
            oc.do_nothing_on(table.primary_key.iter().map(|c| Alias::new(c.as_str())))
                .to_owned(),
        );
    }
    if matches!(strategy, Some(IgnoreStrategy::OnConflictDoNothing)) {
        ins.on_conflict(OnConflict::new().do_nothing().to_owned());
    }
    // returning 列：白名单校验（限定名自然被 has_column 拒）→ 渲染 RETURNING。
    // mysql 无 RETURNING：只接受单列，由 op 侧在同一目标上两步取 LAST_INSERT_ID()。
    if !req.returning.is_empty() {
        for c in &req.returning {
            if !table.has_column(c) {
                return Err(JsErrorBox::generic(format!(
                    "unknown column '{c}' in insert returning"
                )));
            }
        }
        if dialect == Dialect::MySql {
            if req.returning.len() != 1 {
                return Err(JsErrorBox::generic(
                    "mysql returning accepts exactly one column (no RETURNING support)",
                ));
            }
        } else {
            ins.returning(ReturningClause::Columns(
                req.returning
                    .iter()
                    .map(|c| Alias::new(c).into_column_ref())
                    .collect(),
            ));
        }
    }
    Ok((ins, strategy))
}

/// UPDATE 构造：sets 白名单 + where 条件。
fn build_update_stmt<'a>(
    req: &QueryReq,
    reg: &'a SchemaRegistry,
    bx: Build<'a>,
) -> Result<sea_query::UpdateStatement, JsErrorBox> {
    // DML 带 joins/with 已被动词矩阵拒绝 → 条件上下文恒为真实基表、无联表。
    let table = reg
        .get(&req.table.name)
        .ok_or_else(|| JsErrorBox::generic(format!("unknown table '{}'", req.table.name)))?;
    let ctx = ColCtx {
        base_name: &req.table.name,
        base: TableSrc::Real(table),
        joins: Vec::new(),
        ctes: Vec::new(),
    };
    let mut up = Query::update();
    up.table(Alias::new(&req.table.name));
    for (k, v) in &req.sets {
        if !table.has_column(k) {
            return Err(JsErrorBox::generic(format!(
                "unknown column '{k}' in update sets"
            )));
        }
        up.value(Alias::new(k), Expr::val(to_qv(v)));
    }
    let mut leaves = 0usize;
    for e in req
        .conditions
        .iter()
        .map(|c| cond_expr(c, &ctx, bx, 0, 1, &mut leaves))
        .collect::<Result<Vec<_>, _>>()?
    {
        up.and_where(e);
    }
    Ok(up)
}

/// DELETE 构造：from_table + where 条件。
fn build_delete_stmt<'a>(
    req: &QueryReq,
    reg: &'a SchemaRegistry,
    bx: Build<'a>,
) -> Result<sea_query::DeleteStatement, JsErrorBox> {
    let ctx =
        ColCtx {
            base_name: &req.table.name,
            base: TableSrc::Real(reg.get(&req.table.name).ok_or_else(|| {
                JsErrorBox::generic(format!("unknown table '{}'", req.table.name))
            })?),
            joins: Vec::new(),
            ctes: Vec::new(),
        };
    let mut del = Query::delete();
    del.from_table(Alias::new(&req.table.name));
    let mut leaves = 0usize;
    for e in req
        .conditions
        .iter()
        .map(|c| cond_expr(c, &ctx, bx, 0, 1, &mut leaves))
        .collect::<Result<Vec<_>, _>>()?
    {
        del.and_where(e);
    }
    Ok(del)
}

/// 执行目标（池 / 事务会话 / 宿主临时短事务）的统一出口。
/// mysql 无 RETURNING：取自增 id 必须在**同一连接**上连发 insert + SELECT
/// LAST_INSERT_ID()——`LAST_INSERT_ID()` 是 session 级状态，分两次向池 acquire
/// 会读到别的连接的上一次插入（`Exec::Owned` 即为此自开的短事务）。
pub(super) enum Exec<'a> {
    Pool(&'a Arc<dyn DataAccessor>),
    Tx(tokio::sync::MutexGuard<'a, Box<dyn super::super::db::TxSession>>),
    /// 宿主自开的短事务（当前仅 mysql 两步取 id）：成功 commit、失败 rollback。
    Owned(Box<dyn super::super::db::TxSession>),
}

impl Exec<'_> {
    /// 错误保持 `BridgeResult`（`Box<dyn Error>`）形态，**不得**在此 `to_string()` 压平：
    /// 压平会丢掉 ffi 侧的结构化信封（code/data/category/retryable），builder 路径
    /// 就退化成 generic 文案（T12 审查 blocker）。
    pub(super) async fn query(
        &self,
        sql: &str,
        params: &[Value],
        meter: &mut super::super::db_quota::ByteMeter,
    ) -> BridgeResult<Vec<Value>> {
        match self {
            // REQ-05：pool 臂走字节计量拉取（触顶早停由 accessor 实现决定）；
            // tx 臂不计量（REQ 只列 query/stream/构造器三路径的 pool 形态）。
            Exec::Pool(da) => da.query_with_params_metered(sql, params, meter).await,
            Exec::Tx(s) => s.query(sql, params).await,
            Exec::Owned(s) => s.query(sql, params).await,
        }
    }

    pub(super) async fn exec(&self, sql: &str, params: &[Value]) -> BridgeResult<i64> {
        match self {
            Exec::Pool(da) => da.exec_with_params(sql, params).await,
            Exec::Tx(s) => s.exec(sql, params).await,
            Exec::Owned(s) => s.exec(sql, params).await,
        }
    }
}

/// 执行路由（三态）：select，或 pg/sqlite 的 insert+returning → 行集；
/// mysql 的 insert+returning → exec + 同目标 SELECT LAST_INSERT_ID() 两步；
/// 其余 DML → 受影响行数。**只有 insert+returning 才能进 LastId**——历史上曾用
/// `rows && dialect == MySql` 判定，把构造器 SELECT（也是行集）误路由进两步
/// 分支，`returning[0]` 越界 panic（v0.1.66 修复）。
///
/// 为什么不能改成按 `caps.id` 路由：`id_two_step` 只说明「取自增需要两条语句」，
/// **回取语句是后端方言私有的**（mysql `SELECT LAST_INSERT_ID()`、sqlite
/// `last_insert_rowid()`），不能由宿主从能力位推出。故 LastId 分支必须绑定到
/// 已知方言；`exec_route_matches_known_dialect_caps` 是对应守护（能力位改口径时它会红）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExecRoute {
    Rows,
    LastId,
    Affected,
}

pub(super) fn exec_route(verb: Verb, returning_empty: bool, dialect: Dialect) -> ExecRoute {
    match verb {
        Verb::Select => ExecRoute::Rows,
        Verb::Insert if !returning_empty => match dialect {
            Dialect::MySql => ExecRoute::LastId,
            _ => ExecRoute::Rows,
        },
        _ => ExecRoute::Affected,
    }
}

/// op_db_query_build：结构化查询 -> 参数化 SQL -> 执行。
/// select → rows 数组；insert 带 returning → rows 数组（pg/sqlite 走 sea-query
/// RETURNING 单语句；mysql 同目标两步）；其余 DML → 受影响行数 number。
/// 路由同 db.rs：本库活跃 tx → 会话，否则池，他库 tx → 报错。
/// 标识符（表/列）全部经 SchemaRegistry 白名单校验；值参数化。
#[op2]
#[serde]
pub async fn op_db_query_build(
    state: Rc<RefCell<OpState>>,
    #[serde] mut req: QueryReq,
) -> Result<serde_json::Value, JsErrorBox> {
    let prepared = prepare_query_build(&state, &mut req)?;
    // 活跃事务路由：会话（跨请求事务）/ 本库 tx / 无 tx 池 / 他库 tx 报错（同 db.rs）。
    let target = super::super::db::resolve_target(&state, &prepared.db_name)?;
    let ex = match &target {
        // mysql 两步取 id：池路径自开短事务，把 insert 与 LAST_INSERT_ID 钉在同一连接
        // （session 级状态；分两次 acquire 会读到别的连接的上一次插入）。
        super::super::db::Target::Pool(da) if prepared.route == ExecRoute::LastId => {
            Exec::Owned(da.begin().await.map_err(super::super::db::to_js_err)?)
        }
        super::super::db::Target::Pool(da) => Exec::Pool(da),
        super::super::db::Target::Tx(t) => {
            // 会话有寿命：等锁也要封顶（长查询会把锁占到过期之后）。查询本身不另设超时
            // ——与 `db.tx` 同口径（sqlx 无语句级取消，强杀会把连接留在未知状态）。
            let guard = match super::super::db_session::attached_deadline(&state) {
                Some(left) => match tokio::time::timeout(left, t.session.lock()).await {
                    Ok(g) => g,
                    Err(_) => {
                        super::super::db_session::kill_attached(&state, "lifetime_exceeded");
                        return Err(JsErrorBox::generic(
                            "db session lifetime exhausted while waiting for the connection; \
                             the session was discarded (transaction rolled back)",
                        ));
                    }
                },
                None => t.session.lock().await,
            };
            Exec::Tx(guard)
        }
    };
    let in_tx = matches!(&target, super::super::db::Target::Tx(_)) || matches!(&ex, Exec::Owned(_));
    let (quota, arm_timeout, cancelled) = exec_quota_and_timeout(&state, &prepared.alias, &ex)?;
    let mut meter = super::super::db_quota::ByteMeter::new(quota.max_result_bytes, quota.on_exceed);
    let runtime = ExecRuntime {
        ex: &ex,
        in_tx,
        arm_timeout,
        cancelled,
    };
    let out = execute_query_route(&state, &prepared, &runtime, &req.returning, &mut meter).await;
    settle_query_quota(
        &state,
        out,
        &meter,
        &quota,
        &prepared.alias,
        prepared.applied,
    )
}

struct PreparedQuery {
    db_name: String,
    sql: String,
    params: Vec<Value>,
    route: ExecRoute,
    alias: String,
    applied: Option<u32>,
}

/// 相位一：门禁（guard/truncate/db_policy）→ 租户注入 → LIMIT 归一化 → 构造 SQL 与执行路由。
fn prepare_query_build(
    state: &Rc<RefCell<OpState>>,
    req: &mut QueryReq,
) -> Result<PreparedQuery, JsErrorBox> {
    let reg = registry(state)?;
    reject_nested_tenant(req)?;
    guard_req(state, req)?;
    validate_truncate(req)?;
    // db 访问控制（v0.1.89）：构造器路径走**精确意图**判定——verb 已知，不经词法，
    // 因此不存在「分类失败」的误报面（与裸 SQL 路径的 best-effort 分类相对）。
    let alias = super::super::guard::bound_db(state, &req.db);
    let intent = super::super::db_policy::Classified {
        risk: match req.verb {
            Verb::Select => super::super::db_policy::Risk::ReadOnly,
            Verb::Insert | Verb::Update | Verb::Delete => super::super::db_policy::Risk::Write,
        },
        // 无条件的 update/delete = 全表写 → 危险写（受 allow_dangerous 门）。
        dangerous: matches!(req.verb, Verb::Update | Verb::Delete) && req.conditions.is_empty(),
        statements: 1,
    };
    // G9：危险语句确认门在 off 早退前过（intent 内部有早退，见 db_policy 调用点约定）。
    super::super::db_policy::dangerous_confirm_gate(state, &alias, &intent)?;
    let row_cap = super::super::db_policy::check_access_intent(state, &alias, &intent)?;
    apply_tenant_guard(state, req, &reg)?;
    // LIMIT 归一化（v0.1.20，db_query: 段）：顶层 select 未给 limit → 补 default_limit；
    // 显式 limit → clamp 到 max_limit。返回值用于截断可观测。
    let applied = normalize_limit(state, req, row_cap);
    // 门控（T8）：未知方言（不在 builder-known 子集）一律结构化 unsupported，绝不回落 Sqlite。
    let da = lookup(state, &req.db)?;
    let dialect = require_known_dialect(da.dialect_info(), "query_build")?;
    let (sql, params) = build_statement(req, &reg, dialect)?;
    // 执行路由：行集 / mysql 两步取自增 id / 受影响行数（判定见 ExecRoute）。
    let route = exec_route(req.verb, req.returning.is_empty(), dialect);
    Ok(PreparedQuery {
        db_name: req.db.clone(),
        sql,
        params,
        route,
        alias,
        applied,
    })
}

/// 相位二：语句超时（Tx 臂不叠超时）+ 字节配额与池端取消标志。
fn exec_quota_and_timeout(
    state: &Rc<RefCell<OpState>>,
    alias: &str,
    ex: &Exec<'_>,
) -> Result<(super::super::db_quota::Quota, Option<u64>, bool), JsErrorBox> {
    // REQ-05：构造器路径的语句超时（只吃配置侧——裁决：per-call opts 只给裸 SQL 面）
    // 与行级字节计量。tx 臂不叠语句超时（与 db.tx 同口径，连接状态不可知）。
    let quota = super::super::db_policy::quota_for(state, alias);
    let timeout_ms = super::super::db_quota::effective_timeout_ms(quota.statement_timeout_ms, None)
        .map_err(JsErrorBox::from)?;
    let (arm_timeout, cancelled) = match ex {
        Exec::Pool(da) => (timeout_ms, da.server_cancel_on_abandon()),
        // 宿主自开的短事务沿用池路径的语句超时（超时由外层 race 丢弃 future，
        // 随后 LastId 分支回滚）；Tx 臂维持既有「不叠语句超时」口径。
        Exec::Owned(_) => (timeout_ms, false),
        Exec::Tx(_) => (None, false),
    };
    Ok((quota, arm_timeout, cancelled))
}

struct ExecRuntime<'a> {
    ex: &'a Exec<'a>,
    in_tx: bool,
    arm_timeout: Option<u64>,
    cancelled: bool,
}

/// 相位三：按路由执行并记录 SQL 画像；LastId 失败时回滚宿主自开短事务。
async fn execute_query_route(
    state: &Rc<RefCell<OpState>>,
    prepared: &PreparedQuery,
    runtime: &ExecRuntime<'_>,
    returning: &[String],
    meter: &mut super::super::db_quota::ByteMeter,
) -> Result<Value, JsErrorBox> {
    let PreparedQuery {
        db_name,
        sql,
        params,
        route,
        alias,
        ..
    } = prepared;
    let ExecRuntime {
        ex,
        in_tx,
        arm_timeout,
        cancelled,
    } = *runtime;
    let err = |e: Box<dyn std::error::Error + Send + Sync>| super::super::db::to_js_err(e);
    let start = std::time::Instant::now();
    match route {
        ExecRoute::Rows => {
            match super::super::db_quota::race_statement(
                ex.query(sql, params, meter),
                alias,
                arm_timeout,
                cancelled,
            )
            .await
            {
                Ok(r) => {
                    super::super::db::trace_sql(
                        state,
                        sql,
                        params,
                        db_name,
                        in_tx,
                        start.elapsed().as_secs_f64() * 1000.0,
                        Some(r.len() as i64),
                        true,
                        None,
                        None,
                        None,
                    );
                    // REQ-07a：语句级降级清单外发（与 db_query.rs 裸 SQL 路同一口径/同一
                    // 出口——权威判定面是头，前缀只是单元格编码）。
                    super::super::db_query::push_degraded(
                        state,
                        oj_plugin_ffi::cellenv::degraded_of(&r),
                    );
                    Ok(Value::Array(r))
                }
                Err(e) => Err(trace_query_error(state, prepared, db_name, in_tx, start, e)),
            }
        }
        ExecRoute::LastId => {
            match super::super::db_quota::race_statement(
                ex.exec(sql, params),
                alias,
                arm_timeout,
                cancelled,
            )
            .await
            {
                Ok(_) => {
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    super::super::db::trace_sql(
                        state, sql, params, db_name, in_tx, ms, None, true, None, None, None,
                    );
                    // mysql 无 RETURNING：再发一次 LAST_INSERT_ID 取回自增主键。
                    // 池路径已被 Exec::Owned 钉在同一连接；取 id 失败必须回滚，
                    // 否则会留下「写入成功但调用方只拿到错误」的半成品。
                    let r = match super::super::db_quota::race_statement(
                        ex.query("SELECT LAST_INSERT_ID() AS id", &[], meter),
                        alias,
                        arm_timeout,
                        cancelled,
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            rollback_owned(ex).await;
                            return Err(err(e));
                        }
                    };
                    // 提交失败同样不能把 id 交给调用方：回滚并报错。
                    if let Exec::Owned(s) = &ex
                        && let Err(e) = s.commit().await
                    {
                        let _ = s.rollback().await;
                        return Err(err(e));
                    }
                    let ms2 = start.elapsed().as_secs_f64() * 1000.0;
                    super::super::db::trace_sql(
                        state,
                        "SELECT LAST_INSERT_ID() AS id",
                        &[],
                        db_name,
                        in_tx,
                        ms2 - ms,
                        Some(r.len() as i64),
                        true,
                        None,
                        None,
                        None,
                    );
                    let v = r
                        .first()
                        .and_then(|row| row.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let mut obj = serde_json::Map::new();
                    obj.insert(returning[0].clone(), v);
                    Ok(Value::Array(vec![Value::Object(obj)]))
                }
                Err(e) => {
                    rollback_owned(ex).await;
                    Err(trace_query_error(state, prepared, db_name, in_tx, start, e))
                }
            }
        }
        ExecRoute::Affected => {
            match super::super::db_quota::race_statement(
                ex.exec(sql, params),
                alias,
                arm_timeout,
                cancelled,
            )
            .await
            {
                Ok(n) => {
                    super::super::db::trace_sql(
                        state,
                        sql,
                        params,
                        db_name,
                        in_tx,
                        start.elapsed().as_secs_f64() * 1000.0,
                        Some(n),
                        true,
                        None,
                        None,
                        None,
                    );
                    Ok(Value::from(n))
                }
                Err(e) => Err(trace_query_error(state, prepared, db_name, in_tx, start, e)),
            }
        }
    }
}

async fn rollback_owned(ex: &Exec<'_>) {
    if let Exec::Owned(s) = ex {
        let _ = s.rollback().await;
    }
}

/// 失败语句画像 + 结构化错误还原（code/data 经 to_js_err 还原，category/retryable 落画像）。
fn trace_query_error(
    state: &Rc<RefCell<OpState>>,
    prepared: &PreparedQuery,
    db_name: &str,
    in_tx: bool,
    start: std::time::Instant,
    e: Box<dyn std::error::Error + Send + Sync>,
) -> JsErrorBox {
    let em = e.to_string();
    let (cat, retry) = super::super::db::err_meta_of(e.as_ref());
    super::super::db::trace_sql(
        state,
        &prepared.sql,
        &prepared.params,
        db_name,
        in_tx,
        start.elapsed().as_secs_f64() * 1000.0,
        None,
        false,
        Some(em),
        cat,
        retry,
    );
    super::super::db::to_js_err(e)
}

/// 相位四：字节触顶分档（fail/truncate）→ JS 大整数护栏 → 行数截断可观测响应头。
fn settle_query_quota(
    state: &Rc<RefCell<OpState>>,
    mut out: Result<Value, JsErrorBox>,
    meter: &super::super::db_quota::ByteMeter,
    quota: &super::super::db_quota::Quota,
    alias: &str,
    applied: Option<u32>,
) -> Result<Value, JsErrorBox> {
    // REQ-05：字节触顶分档（同 raw 路径口径）——fail → 结构化 OJ_DB_CAPACITY；
    // truncate → 交付已取行 + X-OJ-Result-Truncated 信令。查询本身已失败时原错误优先。
    if meter.exceeded && out.is_ok() {
        match quota.on_exceed {
            super::super::db_policy::OnExceed::Fail => {
                return Err(JsErrorBox::from(
                    super::super::db_quota::result_too_large_error(
                        alias,
                        quota.max_result_bytes.unwrap_or(0),
                        meter.counted,
                    ),
                ));
            }
            super::super::db_policy::OnExceed::Truncate => {
                state
                    .borrow_mut()
                    .borrow_mut::<super::super::ReqState>()
                    .headers
                    .push(("X-OJ-Result-Truncated".into(), meter.counted.to_string()));
            }
        }
    }
    // 出口护栏（见 jsnum）：行/合成行/受影响行数里的超界整数降十进制字符串，防 JS 侧 BigInt。
    if let Ok(v) = out.as_mut() {
        super::super::jsnum::sanitize_js_numbers(v);
    }
    // 截断可观测（v0.1.20）：返回行数达到生效上限 ⇒ 可能是被 LIMIT 截断的（含「显式
    // limit 被 clamp」这类旧版完全静默的情形）。写响应头而不动信封形状（契约不变）。
    if let (Some(a), Ok(Value::Array(v))) = (applied, &out)
        && v.len() >= a as usize
    {
        state
            .borrow_mut()
            .borrow_mut::<super::super::ReqState>()
            .headers
            .push(("X-OJ-Row-Limit".into(), a.to_string()));
    }
    out
}

/// truncate 的用户输入门禁（v0.1.82）：truncate 拒绝自带 where（带条件的清空用 delete）。
/// 两个构造器 op（执行 / toSQL）入口都要调，且必须在 apply_tenant_guard **之前**——
/// 租户注入的 `tenant_id = ?` 叶是引擎写的，不是用户的，不能挡（租户表上 truncate
/// 语义 = 只清当前租户，照常注入，见 sql-builder-guide）。
pub(super) fn validate_truncate(req: &QueryReq) -> Result<(), JsErrorBox> {
    if req.truncate && !req.conditions.is_empty() {
        return Err(JsErrorBox::generic("truncate does not accept where"));
    }
    Ok(())
}

/// 顶层 select 的 LIMIT 归一化（`db_query:` 段；v0.1.20）。
/// 非 select（insert/update/delete 不接受 limit）返回 None。
pub(super) fn normalize_limit(
    state: &Rc<RefCell<OpState>>,
    req: &mut QueryReq,
    row_cap: Option<u32>,
) -> Option<u32> {
    if req.verb != Verb::Select {
        return None;
    }
    let limits = state.borrow().borrow::<Arc<StableState>>().query_limits;
    // db 访问控制的 `max_rows` 与 `db_query` 生效值取小（两者都声明时以更严者为准）。
    let applied = match row_cap {
        Some(cap) => std::cmp::Ord::min(limits.applied(req.limit), cap),
        None => limits.applied(req.limit),
    };
    req.limit = Some(applied);
    Some(applied)
}

/// toSQL：与执行完全相同的两段（guard_req + build_statement），只构造不执行；
/// 不做 tx 路由、不受活跃 tx 影响。同步 op（全程 OpState 同步借用，无 await）。
#[op2]
#[serde]
pub fn op_db_query_sql(
    state: Rc<RefCell<OpState>>,
    #[serde] req: QueryReq,
) -> Result<serde_json::Value, JsErrorBox> {
    let reg = registry(&state)?;
    reject_nested_tenant(&req)?;
    guard_req(&state, &req)?;
    validate_truncate(&req)?;
    let mut req = req;
    apply_tenant_guard(&state, &mut req, &reg)?;
    // 与执行路径同款归一化 —— toSQL 必须反映真实 SQL（含隐式 LIMIT）。
    let _ = normalize_limit(&state, &mut req, None);
    // 门控（T8）：toSQL 同样属 oj 生成 SQL 路径，未知方言不回落 Sqlite。
    let da = lookup(&state, &req.db)?;
    let dialect = require_known_dialect(da.dialect_info(), "query_sql")?;
    let (sql, params) = build_statement(&req, &reg, dialect)?;
    // 出口护栏（见 jsnum）：`toSQL().params` 里的大整数同样会以 BigInt 交给 JS（json.ok 会 500）。
    let mut out = serde_json::json!({ "sql": sql, "params": params });
    super::super::jsnum::sanitize_js_numbers(&mut out);
    Ok(out)
}

/// 按方言出 SQL（QueryStatementWriter::build 泛型，四类 statement 通吃）。
pub(crate) fn build_sql<S: sea_query::QueryStatementWriter>(
    d: Dialect,
    q: &S,
) -> (String, sea_query::Values) {
    match d {
        Dialect::Sqlite => q.build(SqliteQueryBuilder),
        Dialect::MySql => q.build(sea_query::MysqlQueryBuilder),
        Dialect::Postgres => q.build(sea_query::PostgresQueryBuilder),
    }
}

/// sea-query 的 `Value` 转 serde_json::Value（简化：整数/浮点/字符串/布尔/ null）。
///
/// **超出安全范围的整数回吐为 marker 而不是 JSON number**（v0.1.24 修既有漏洞）：这里的
/// 产物就是 `toSQL().params`，而文档教用户「`db.query(toSQL().sql, ...toSQL().params)` 回跑」；
/// 若吐 number，出口护栏 `jsnum::sanitize_js_numbers` 会把 `>2^53` 的整数降成**字符串**，
/// 回跑时被绑成 text（PG 报 `bigint but expression is of type text`）——即参数不可重放。
/// 吐 marker 后既可重放又保持精确；插件侧 `bind_value` 认得这两个形状（见 `jsint`）。
/// 安全范围内的整数仍吐 number（回放与可读性都不变）。
// REQ-12：导入批渲染复用（db_import::render）。
pub(crate) fn value_to_json(v: &Qv) -> Result<Value, JsErrorBox> {
    let num = |f: f64| {
        serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    };
    Ok(match v {
        Qv::Bool(Some(b)) => Value::Bool(*b),
        Qv::TinyInt(Some(i)) => Value::from(*i),
        Qv::SmallInt(Some(i)) => Value::from(*i),
        Qv::Int(Some(i)) => Value::from(*i),
        Qv::BigInt(Some(i)) => int_param(*i),
        // sea-query 将 LIMIT/OFFSET 渲染为 unsigned 绑定参数，缺失会退化为 NULL 绑定。
        Qv::TinyUnsigned(Some(i)) => Value::from(*i as i64),
        Qv::SmallUnsigned(Some(i)) => Value::from(*i as i64),
        Qv::Unsigned(Some(i)) => Value::from(*i as i64),
        // u64 直出（勿 `as i64`：> i64::MAX 会回绕成负数，静默错值）。超界部分由 op 出口的
        // jsnum 护栏降为十进制字符串；此处先按可重放口径给 marker。
        Qv::BigUnsigned(Some(i)) => uint_param(*i),
        Qv::Float(Some(f)) => num(*f as f64),
        Qv::Double(Some(f)) => num(*f),
        Qv::String(Some(s)) => Value::String(s.to_string()),
        _ => Value::Null,
    })
}

/// i64 参数回吐：安全范围内给 number，超出给 `$oj$i64` marker（可重放，见 `value_to_json`）。
pub(super) fn int_param(i: i64) -> Value {
    if (-super::super::jsnum::MAX_SAFE_INT..=super::super::jsnum::MAX_SAFE_INT).contains(&i) {
        Value::from(i)
    } else {
        serde_json::json!({ oj_plugin_ffi::jsint::I64_MARKER: i.to_string() })
    }
}

/// u64 参数回吐：≤2^53-1 给 number；≤i64::MAX 用 `$oj$i64`；再往上只能用 `$oj$u64`
/// （只有 MySQL `BIGINT UNSIGNED` 能承载，PG/SQLite 会明确报错）。
pub(super) fn uint_param(u: u64) -> Value {
    if u <= super::super::jsnum::MAX_SAFE_INT as u64 {
        Value::from(u)
    } else if u <= i64::MAX as u64 {
        serde_json::json!({ oj_plugin_ffi::jsint::I64_MARKER: u.to_string() })
    } else {
        serde_json::json!({ oj_plugin_ffi::jsint::U64_MARKER: u.to_string() })
    }
}

/// 按名取 DataAccessor（默认 default）。模块 db 绑定在此收敛重定向：
/// manifest 声明 `db: <name>` 的模块，其字面 "default" 调用落到命名库（§5.3）；
/// 显式 DB("name") 不受影响。tx 以 JS 可见名记账，仅 accessor 解析被重定向。
pub(crate) fn lookup(
    state: &Rc<RefCell<OpState>>,
    name: &str,
) -> Result<Arc<dyn DataAccessor>, JsErrorBox> {
    let name = super::super::guard::bound_db(state, name);
    let g = state.borrow();
    let st = g.borrow::<Arc<StableState>>();
    // 静态库优先；miss 再回落运行期动态登记库（L3 v0.1.91）。
    if let Some(d) = st.dbs.get(&name) {
        return Ok(d.clone());
    }
    if let Some(a) = st.client_dbs.accessor_and_count(&name) {
        return Ok(a);
    }
    Err(JsErrorBox::generic(format!(
        "db: instance '{name}' not configured"
    )))
}

#[cfg(test)]
#[path = "verb_extra_tests.rs"]
mod extra_tests;

#[cfg(test)]
#[path = "verb_cov8_tests.rs"]
mod cov8;
