use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use deno_core::OpState;
use deno_error::JsErrorBox;
use serde_json::Value;

use super::super::registry::SchemaRegistry;

use super::types::*;
use super::verb::*;

pub(super) fn registry(state: &Rc<RefCell<OpState>>) -> Result<Arc<SchemaRegistry>, JsErrorBox> {
    Ok(state
        .borrow()
        .borrow::<super::super::ReqState>()
        .assembly
        .clone()
        .expect("assembly pinned at checkout")
        .registry
        .clone())
}

// REQ-12：导入批渲染复用（serde → sea_query 值）。

/// op 前置守卫（两个 op 共用）：主表与 join 表 check_table（命中本层 CTE 名则跳过——
/// 虚拟表无归属）；条件树（含 having）内所有子查询/exists 的嵌套 req 递归过守卫；
/// 每个 cte.query 递归过守卫。
pub(super) fn guard_req(state: &Rc<RefCell<OpState>>, req: &QueryReq) -> Result<(), JsErrorBox> {
    // 归属守卫只认**真名**：别名一旦混进来，`owner_of("t as u")` 查不到条目 →
    // 返回 None → judge 直接放行，守卫在 deny 模式下也会失效（v0.1.81 修）。
    let cte_name = |n: &str| req.with.iter().any(|c| c.name == n);
    if !cte_name(&req.table.name) {
        super::super::guard::check_table(state, &req.table.name)?;
    }
    for j in &req.joins {
        if !cte_name(&j.table.name) {
            super::super::guard::check_table(state, &j.table.name)?;
        }
    }
    for c in &req.conditions {
        guard_nested(state, c)?;
    }
    if let Some(h) = &req.having {
        guard_nested(state, h)?;
    }
    // CASE 列的 when 条件可携带 subquery/exists 嵌套 req——同样递归过守卫（F-1）。
    for col in &req.columns {
        if let ColSpec::Case(c) = col {
            for w in &c.case.when {
                guard_nested(state, &w.cond)?;
            }
        }
    }
    for u in &req.unions {
        guard_req(state, &u.query)?;
    }
    for c in &req.with {
        guard_req(state, &c.query)?;
    }
    // fromSelect 的源 select 同样是一次跨表读取：不递归等于允许
    // `insert into 我的表 select * from 别人的表`（apply_tenant 早已递归，
    // 此处是同一漏洞的归属守卫面，v0.1.83）。
    if let Some(s) = &req.from_select {
        guard_req(state, s)?;
    }
    Ok(())
}

/// 语句级租户覆盖（forTenant）只许在**顶层**语句：嵌套 req（union 臂 / where 子查询 /
/// exists / cte / fromSelect 源 / case-when 条件）自带 tenant_id 会造成单条语句内
/// 两个租户身份，直接拒绝（fail-closed，与「insert fromSelect 不得自带 tenant_id」
/// 同构）。独立递归而不塞进 guard_req/apply_tenant——那两份是历史上漂移过的镜像
/// 递归，且本检查与 sql_guard 档位无关（apply_tenant_guard 在 Off 档提前 return，
/// 塞进去 Off 档会静默放行）。两个构造器 op 在反序列化后、guard_req 前各调一次。
pub(super) fn reject_nested_tenant(req: &QueryReq) -> Result<(), JsErrorBox> {
    for c in &req.conditions {
        reject_nested_tenant_tree(c)?;
    }
    if let Some(h) = &req.having {
        reject_nested_tenant_tree(h)?;
    }
    for col in &req.columns {
        if let ColSpec::Case(c) = col {
            for w in &c.case.when {
                reject_nested_tenant_tree(&w.cond)?;
            }
        }
    }
    for u in &req.unions {
        reject_nested_one(&u.query)?;
    }
    for c in &req.with {
        reject_nested_one(&c.query)?;
    }
    if let Some(s) = &req.from_select {
        reject_nested_one(s)?;
    }
    Ok(())
}

/// 单个嵌套 req 的判定：自带 tenant_id → 拒；否则继续向下递归。
pub(super) fn reject_nested_one(sub: &QueryReq) -> Result<(), JsErrorBox> {
    if sub.tenant_id.is_some() {
        return Err(JsErrorBox::generic(
            "tenant guard: forTenant is only valid on the top-level statement",
        ));
    }
    reject_nested_tenant(sub)
}

/// 条件树遍历，嵌套 req 递归 reject_nested_tenant（形状照抄 guard_nested）。
pub(super) fn reject_nested_tenant_tree(t: &CondTree) -> Result<(), JsErrorBox> {
    match t {
        CondTree::Leaf(c) => {
            if let Some(sub) = &c.subquery {
                reject_nested_one(sub)?;
            }
            Ok(())
        }
        CondTree::And(xs) | CondTree::Or(xs) => {
            for x in xs {
                reject_nested_tenant_tree(x)?;
            }
            Ok(())
        }
        CondTree::Not(x) => reject_nested_tenant_tree(x),
        CondTree::Exists(sub) => reject_nested_one(sub),
    }
}

/// 条件树遍历，嵌套 req 递归 guard_req。
pub(super) fn guard_nested(state: &Rc<RefCell<OpState>>, t: &CondTree) -> Result<(), JsErrorBox> {
    match t {
        CondTree::Leaf(c) => {
            if let Some(sub) = &c.subquery {
                guard_req(state, sub)?;
            }
            Ok(())
        }
        CondTree::And(xs) | CondTree::Or(xs) => {
            for x in xs {
                guard_nested(state, x)?;
            }
            Ok(())
        }
        CondTree::Not(x) => guard_nested(state, x),
        CondTree::Exists(sub) => guard_req(state, sub),
    }
}

/// 多租户防护预变换（guard_req 之后、build_statement 之前；op_db_query_build 与
/// op_db_query_sql 两 op 同步注入——toSQL 产物离开 AST 后经 db.query 直跑时防护才成立）。
/// 形状递归照抄 guard_req：joins/条件树子查询/exists/union 臂/cte/case-when 全覆盖。
/// tid=None：Deny 对受约束表 Err；Warn 告警放行（软过渡，不注入）。system=请求级逃生口。
pub(super) fn apply_tenant(
    req: &mut QueryReq,
    reg: &SchemaRegistry,
    tid: Option<&str>,
    guard: super::super::SqlGuard,
    system: bool,
) -> Result<(), JsErrorBox> {
    if system {
        return Ok(());
    }
    let cte_name = |n: &str| req.with.iter().any(|c| c.name == n);
    // `scoped` 只认真名：别名混进来时 `reg.get("t as u")` 为 None → 恒判为「非租户表」
    // → 租户条件被静默跳过（v0.1.81 修）。
    let scoped =
        |name: &str| !cte_name(name) && reg.get(name).is_some_and(|t| t.is_tenant_scoped());
    // 本层受约束表（基表 + join 表；用于 tid=None 判定与写侧校验）。
    // 存真名：报错文案 `table(s) {touched:?}` 形态由既有测试锁定，不能带别名信息。
    let mut touched = vec![];
    if scoped(&req.table.name) {
        touched.push(req.table.name.clone());
    }
    for j in &req.joins {
        if scoped(&j.table.name) {
            touched.push(j.table.name.clone());
        }
    }
    if !touched.is_empty() {
        match tid {
            Some(tid) => match req.verb {
                Verb::Select | Verb::Update | Verb::Delete => {
                    // 限定列注入：join 场景下裸 tenant_id 会撞歧义（两表同名列）。
                    // 前缀用 **sql_name()**（别名）——FROM 已渲染成 `t AS u`，
                    // 用真名会得到不存在的限定表 → SQL 报错（v0.1.81）。
                    req.conditions.push(CondTree::Leaf(Cond {
                        field: format!("{}.tenant_id", req.table.sql_name()),
                        op: Op::Eq,
                        value: Some(tenant_value(reg, &req.table.name, tid)?),
                        escape: None,
                        subquery: None,
                    }));
                }
                Verb::Insert => {
                    // v0.1.81：fromSelect 路径没有 `values` 可注入 → 租户列必须由
                    // **常量列**补上（`INSERT ... SELECT c1, c2, ? AS __oj_tenant`）。
                    // 少了这一步，租户表上的 insert-from-select 会写出 tenant_id 为空的
                    // 行——守卫不是「拦错租户」，而是「根本没写租户」。
                    if let Some(src) = &mut req.from_select {
                        if req.insert_cols.iter().any(|c| c == "tenant_id") {
                            return Err(JsErrorBox::generic(
                                "tenant guard: insert fromSelect must not supply tenant_id",
                            ));
                        }
                        src.columns.push(ColSpec::Lit(LitSpec {
                            lit: tenant_value(reg, &req.table.name, tid)?,
                            r#as: TENANT_LIT_ALIAS.into(),
                        }));
                        req.insert_cols.push("tenant_id".into());
                    }
                    // v0.1.24：等值判定复用 `param_is_tenant`（字符串/数字/i64 标记/u64 标记
                    // 四形态等价）——此前只认字符串，数值型 tenant_id 列因此无法插入。
                    for row in &mut req.values {
                        match row.get("tenant_id") {
                            Some(v) if !super::super::guard::param_is_tenant(v, tid) => {
                                return Err(JsErrorBox::generic(format!(
                                    "tenant guard: insert tenant_id mismatch (got {v}, want {tid:?})"
                                )));
                            }
                            _ => {
                                row.insert(
                                    "tenant_id".into(),
                                    tenant_value(reg, &req.table.name, tid)?,
                                );
                            }
                        }
                    }
                }
            },
            None => {
                let msg = format!(
                    "tenant guard: table(s) {touched:?} require tenant context \
                     (missing tenant header; use db.asSystem() for system tasks)"
                );
                if guard == super::super::SqlGuard::Deny {
                    return Err(JsErrorBox::generic(msg));
                }
                // Warn：整层不注入、告警放行（软过渡），继续递归让嵌套层各自告警。
                eprintln!("warn: {msg}");
            }
        }
        // update 写侧逃逸：sets 显式 tenant_id 必须等于当前租户（比 insert 更隐蔽，
        // update({tenant_id:"victim"}) 会把本租户行迁移到他租户）。
        if req.verb == Verb::Update
            && scoped(&req.table.name)
            && let Some(v) = req.sets.get("tenant_id")
            && (tid.is_none() || !tid.is_some_and(|t| super::super::guard::param_is_tenant(v, t)))
        {
            return Err(JsErrorBox::generic(format!(
                "tenant guard: update sets.tenant_id not allowed (got {v})"
            )));
        }
        // join 表：tenant 条件进 ON 子句（Join.tenant_id，build_select_stmt 消费）。
        // 无条件覆盖：fromJSON 可绕过 JS 链层直接喂 serde，JS 预设值绝不可信
        // （评审 P0——is_none() 放行会让攻击者选定他租户 ON 条件）。
        if let Some(tid) = tid {
            for j in &mut req.joins {
                if scoped(&j.table.name) {
                    j.tenant_id = Some(tenant_value(reg, &j.table.name, tid)?);
                }
            }
        }
    }
    // 递归：条件树（含 having/case-when）内子查询 + union 臂 + cte。
    for c in &mut req.conditions {
        apply_tenant_tree(c, reg, tid, guard)?;
    }
    if let Some(h) = &mut req.having {
        apply_tenant_tree(h, reg, tid, guard)?;
    }
    for col in &mut req.columns {
        if let ColSpec::Case(c) = col {
            for w in &mut c.case.when {
                apply_tenant_tree(&mut w.cond, reg, tid, guard)?;
            }
        }
    }
    for u in &mut req.unions {
        apply_tenant(&mut u.query, reg, tid, guard, false)?;
    }
    for c in &mut req.with {
        apply_tenant(&mut c.query, reg, tid, guard, false)?;
    }
    // fromSelect 的源 select 也是一次完整读取：不递归就等于允许
    // `insert into 我的表 select * from 租户表`（跨租户搬运，v0.1.81）。
    if let Some(s) = &mut req.from_select {
        apply_tenant(s, reg, tid, guard, false)?;
    }
    Ok(())
}

/// 租户 id 按**列类型**生成绑定值（v0.1.24）。
///
/// - `text` / `Unknown`（旧装配路径）→ 字符串，即 v0.1.23 及以前的行为；
/// - `integer` / `bigint` → 十进制字面量转数值：≤2^53-1 用 `Number`，更宽用 `$oj$i64`；
///   超出 i64 的（雪花量级无符号）用 `$oj$u64`——只有 MySQL `BIGINT UNSIGNED` 能承载，
///   PG/SQLite 会在绑定前**明确报错**（`.oj-plugin-ffi::jsint::reject_u64_markers`）；
/// - 数值列上给了非十进制租户头 → 直接报错，不要让 PG 回一句
///   `invalid input syntax for type bigint` 那种看不出「是租户头写错了」的消息。
///
/// 该值同时用于：select/update/delete 的注入条件、insert 的强制写、join 的 ON 条件
/// ——三处必须同型，否则 PG 会在数值列上撞 `bigint = text`。
pub(super) fn tenant_value(
    reg: &SchemaRegistry,
    table: &str,
    tid: &str,
) -> Result<Value, JsErrorBox> {
    let ty = reg
        .get(table)
        .map(|t| t.column_type("tenant_id"))
        .unwrap_or_default();
    if !ty.is_numeric() {
        return Ok(Value::String(tid.into()));
    }
    if let Ok(i) = tid.parse::<i64>() {
        return Ok(int_param(i));
    }
    if ty == super::super::registry::ColumnType::BigInt
        && let Ok(u) = tid.parse::<u64>()
    {
        return Ok(uint_param(u));
    }
    Err(JsErrorBox::generic(format!(
        "tenant guard: tenant id {tid:?} is not a valid integer for numeric column {table}.tenant_id"
    )))
}

/// 条件树遍历，嵌套 req 递归 apply_tenant（与 guard_nested 同构镜像演进）。
pub(super) fn apply_tenant_tree(
    t: &mut CondTree,
    reg: &SchemaRegistry,
    tid: Option<&str>,
    guard: super::super::SqlGuard,
) -> Result<(), JsErrorBox> {
    match t {
        CondTree::Leaf(c) => {
            if let Some(sub) = &mut c.subquery {
                apply_tenant(sub, reg, tid, guard, false)?;
            }
            Ok(())
        }
        CondTree::And(xs) | CondTree::Or(xs) => {
            for x in xs {
                apply_tenant_tree(x, reg, tid, guard)?;
            }
            Ok(())
        }
        CondTree::Not(x) => apply_tenant_tree(x, reg, tid, guard),
        CondTree::Exists(sub) => apply_tenant(sub, reg, tid, guard, false),
    }
}

/// 两构造器 op 共用的租户预变换：读本代装配 sql_guard + ReqState（tenant_id/system），
/// Off 或 system 逃生口直接放行。
///
/// 语句级覆盖（需求 #8.5）：`req.tenant_id` 为 Some 时本语句改以该租户注入——
/// **只换注入值，不关闭防护**（注入 / insert 强制写 / update sets 校验照常）；
/// 同请求其他语句不受影响。id 必须服务端派生（红线），命中记审计
/// `DB_TENANT_OVERRIDE`（顶层每语句一次；run() 与 toSQL() 各调一次本函数，
/// 各记一条）。system 请求内覆盖为 no-op（system = 全关，域内无租户概念），
/// 不报错但打 warn——防「asSystem 后误加 forTenant 期望恢复限定」的过曝方向。
pub(super) fn apply_tenant_guard(
    state: &Rc<RefCell<OpState>>,
    req: &mut QueryReq,
    reg: &SchemaRegistry,
) -> Result<(), JsErrorBox> {
    let (guard, rs_tid, system) = {
        let g = state.borrow();
        let guard = g
            .borrow::<super::super::ReqState>()
            .assembly
            .clone()
            .expect("assembly pinned at checkout")
            .sql_guard;
        let rs = g.borrow::<super::super::ReqState>();
        (guard, rs.req.tenant_id.clone(), rs.system)
    };
    if guard == super::super::SqlGuard::Off {
        return Ok(());
    }
    if system {
        if req.tenant_id.is_some() {
            eprintln!(
                "warn: db.table().forTenant({:?}) ignored: request is db.asSystem() \
                 (tenant guard fully off for this request)",
                req.tenant_id
            );
        }
        return Ok(());
    }
    let tid = match &req.tenant_id {
        Some(t) => {
            if t.trim().is_empty() {
                return Err(JsErrorBox::generic(
                    "tenant guard: forTenant id must not be empty",
                ));
            }
            // cross=false（覆盖值 == 请求租户）多为便利用法，事件照记、运维按 cross 过滤。
            let cross = rs_tid.as_deref() != Some(t.as_str());
            let (owner, st) = super::super::client_db::audit_ctx(state);
            super::super::audit::emit(
                &st.audit,
                "DB_TENANT_OVERRIDE",
                &owner,
                &super::super::guard::bound_db(state, &req.db),
                &format!("from={rs_tid:?} to={t:?} cross={cross} verb={:?}", req.verb),
            );
            Some(t.clone())
        }
        None => rs_tid,
    };
    apply_tenant(req, reg, tid.as_deref(), guard, false)
}

#[cfg(test)]
#[path = "guards_extra_tests.rs"]
mod extra_tests;
