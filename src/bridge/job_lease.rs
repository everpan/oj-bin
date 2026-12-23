//! 模块级 jobs 的 DB 租约 + fencing 网关（REQ-CQ-01，D2=A）。
//!
//! 设计红线：
//! - **DB 是信任根**：租约/队列/审计/ fencing 计数器全在 DB，跨实例一致。
//!   无 DB（或 DB 故障）即 fail-fast（`OJ_JOB_DB`），绝不静默退化为单机假单飞
//!   （内存 KV 只在本进程内互斥，多实例各自成功 = 数据损坏级错误）。
//! - **fencing token 来自 `_oj_sequences`**（单调、持久化）：每次抢约/续期取新号；
//!   任何副作用前用 `jobs.check` 比对，过期令牌一律拒绝（TTL 过期被接管的旧实例
//!   不得再写）。语义是「至多一次 + 可恢复」——租约过期即可能重放，业务须幂等。
//! - **每实例投递**：站点 cron driver 的每个实例都会触发模块 job，去重靠本网关的
//!   DB 租约，而非站点 crontab 的单机权威 `resume` 闸。
//! - 标识符全是框架自有表/列名（固定字符串），值一律绑定参数——杜绝 SQL 注入。
//!
//! 进程级资源（实例身份、建表缓存）用 `OnceLock`/`Mutex` 共享；不进
//! `StableState`（无配置段、无 ABI 影响），热更沿用同一进程身份即可。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use serde::Deserialize;
use serde_json::{Value, json};

use super::db::{DataAccessor, Dialect};
use super::db_error::structured_js_error;

const CODE_DB: &str = "OJ_JOB_DB";
const CODE_ARG: &str = "OJ_JOB_ARG";
const CODE_CAP: &str = "OJ_JOB_CAPACITY";

const DEFAULT_TTL_MS: u64 = 30_000;
const MAX_TTL_MS: u64 = 3_600_000;
const MAX_KEY: usize = 128;
const MAX_QUEUED: u64 = 10_000;
const ACQUIRE_RETRIES: usize = 8;

// ---------- 进程级单例：实例身份 + 建表缓存 ----------

/// 实例标识（hostname-pid-random）：写进租约 owner 与审计，供运维定位是哪一代/哪台。
pub fn instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let host = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_default();
        format!(
            "{}-{}-{:x}",
            host,
            std::process::id(),
            super::predict::random_u64()
        )
    })
}

/// 建表缓存：键 = accessor 指针地址 + Weak 存活校验（防旧连接析构后地址复用
/// 误判已建表——并行单测各自独立 sqlite::memory: 即命中过此 ABA）。幂等 DDL。
fn ddl_cache() -> &'static Mutex<HashMap<usize, Weak<dyn DataAccessor>>> {
    static CACHE: OnceLock<Mutex<HashMap<usize, Weak<dyn DataAccessor>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn arg(code: &'static str, msg: String) -> JsErrorBox {
    structured_js_error(code, msg, json!({}))
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}

// ---------- 入参（camelCase，与 JS 传参同形） ----------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyArgs {
    job: String,
    #[serde(default)]
    tenant: String,
    #[serde(default)]
    slot: String,
}

impl KeyArgs {
    fn check(&self) -> Result<(), JsErrorBox> {
        if self.job.is_empty() || self.job.len() > MAX_KEY {
            return Err(arg(CODE_ARG, format!("jobs: job must be 1..={MAX_KEY}")));
        }
        if self.tenant.len() > MAX_KEY || self.slot.len() > MAX_KEY {
            return Err(arg(
                CODE_ARG,
                format!("jobs: tenant/slot must be ≤{MAX_KEY}"),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcquireArgs {
    #[serde(flatten)]
    key: KeyArgs,
    /// 租约持有人；缺省 = 本实例身份。
    #[serde(default)]
    owner: String,
    /// TTL 毫秒（默认 30s，上限 1h）。
    #[serde(default)]
    ttl_ms: u64,
    /// 重叠策略：skip（默认）| queue。
    #[serde(default = "default_overlap")]
    overlap: String,
}

fn default_overlap() -> String {
    "skip".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FenceArgs {
    #[serde(flatten)]
    key: KeyArgs,
    fence: i64,
    #[serde(default)]
    ttl_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuditArgs {
    #[serde(flatten)]
    key: KeyArgs,
    /// JOB_TRIGGERED | JOB_SKIPPED | JOB_DONE | JOB_FENCED_REJECT | JOB_QUEUED ...
    event: String,
    #[serde(default)]
    detail: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuditQueryArgs {
    #[serde(default)]
    job: String,
    #[serde(default)]
    tenant: String,
    #[serde(default = "default_limit")]
    limit: u64,
}

fn default_limit() -> u64 {
    100
}

// ---------- DB 取用（默认库；无库 fail-fast） ----------

fn default_da(state: &Rc<RefCell<OpState>>) -> Result<Arc<dyn DataAccessor>, JsErrorBox> {
    let st = state.borrow().borrow::<Arc<super::StableState>>().clone();
    st.dbs.get("default").cloned().ok_or_else(|| {
        arg(
            CODE_DB,
            "jobs 网关需要 default 数据库连接（DB 是租约/审计的信任根）；请在 config.db 配置 default，\
             无 DB 部署请关闭模块 jobs 或改用外部调度".into(),
        )
    })
}

// ---------- DDL（框架表，不进业务 schema） ----------

async fn ensure_tables(da: &Arc<dyn DataAccessor>) -> Result<(), JsErrorBox> {
    let key = Arc::as_ptr(da) as *const () as usize;
    {
        let mut g = ddl_cache().lock().unwrap_or_else(|e| e.into_inner());
        match g.get(&key).and_then(Weak::upgrade) {
            Some(alive) if Arc::ptr_eq(&alive, da) => return Ok(()),
            _ => {
                g.remove(&key);
            }
        }
    }
    let dial = da.dialect();
    let lease = match dial {
        Dialect::MySql => {
            "create table if not exists oj_job_lease (\
             job varchar(128) not null, tenant varchar(128) not null, slot varchar(128) not null, \
             owner varchar(256) not null, fence bigint not null, lease_until bigint not null, \
             status varchar(32) not null, primary key (job, tenant, slot))"
        }
        _ => {
            "create table if not exists oj_job_lease (\
             job text not null, tenant text not null, slot text not null, \
             owner text not null, fence bigint not null, lease_until bigint not null, \
             status text not null, primary key (job, tenant, slot))"
        }
    };
    let id = match dial {
        Dialect::MySql => "id bigint auto_increment primary key",
        Dialect::Postgres => "id bigserial primary key",
        Dialect::Sqlite => "id integer primary key autoincrement",
    };
    let queue = format!(
        "create table if not exists oj_job_queue (\
         {id}, job varchar(128) not null, tenant varchar(128) not null, \
         slot varchar(128) not null, owner varchar(256) not null, enqueued_at bigint not null)"
    );
    let queue = if dial == Dialect::Sqlite {
        "create table if not exists oj_job_queue (\
         id integer primary key autoincrement, job text not null, tenant text not null, \
         slot text not null, owner text not null, enqueued_at bigint not null)"
            .to_string()
    } else {
        queue
    };
    let audit = format!(
        "create table if not exists oj_job_audit (\
         {id}, job varchar(128) not null, tenant varchar(128) not null, \
         slot varchar(128) not null, instance varchar(256) not null, \
         event varchar(64) not null, detail text not null, at_ms bigint not null)"
    );
    let audit = if dial == Dialect::Sqlite {
        "create table if not exists oj_job_audit (\
         id integer primary key autoincrement, job text not null, tenant text not null, \
         slot text not null, instance text not null, event text not null, \
         detail text not null, at_ms bigint not null)"
            .to_string()
    } else {
        audit
    };
    for ddl in [lease, queue.as_str(), audit.as_str()] {
        da.exec_with_params(ddl, &[])
            .await
            .map_err(|e| arg(CODE_DB, format!("jobs 建表失败: {e}")))?;
    }
    ddl_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::downgrade(da));
    Ok(())
}

fn ph(dial: Dialect, n: usize) -> String {
    if dial == Dialect::Postgres {
        format!("${n}")
    } else {
        "?".into()
    }
}

// ---------- 租约核心 ----------

#[derive(Debug)]
enum Acquire {
    Won { fence: i64, owner: String },
    Skipped { fence: i64 },
    Queued { depth: u64 },
}

async fn do_acquire(da: &Arc<dyn DataAccessor>, a: &AcquireArgs) -> Result<Acquire, JsErrorBox> {
    a.key.check()?;
    if !matches!(a.overlap.as_str(), "skip" | "queue") {
        return Err(arg(
            CODE_ARG,
            format!("jobs.acquire: overlap 只认 skip|queue，got {:?}", a.overlap),
        ));
    }
    let ttl = if a.ttl_ms == 0 {
        DEFAULT_TTL_MS
    } else {
        a.ttl_ms
    };
    if ttl > MAX_TTL_MS {
        return Err(arg(
            CODE_ARG,
            format!("jobs.acquire: ttlMs 上限 {MAX_TTL_MS}"),
        ));
    }
    let owner = if a.owner.is_empty() {
        instance_id().to_string()
    } else {
        a.owner.clone()
    };
    ensure_tables(da).await?;
    let dial = da.dialect();
    let lock = if dial == Dialect::Sqlite {
        ""
    } else {
        " for update" // mysql/pg 行锁；sqlite 整库串行，无需也不可加
    };
    let select = format!(
        "select owner, fence, lease_until from oj_job_lease \
         where job = {} and tenant = {} and slot = {}{}",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3),
        lock
    );
    let kparams = [
        Value::String(a.key.job.clone()),
        Value::String(a.key.tenant.clone()),
        Value::String(a.key.slot.clone()),
    ];

    for _ in 0..ACQUIRE_RETRIES {
        let now = now_ms();
        let rows = da
            .query_with_params(&select, &kparams)
            .await
            .map_err(|e| arg(CODE_DB, format!("jobs.acquire 读租约失败: {e}")))?;
        let cur = rows.first();
        if let Some(r) = cur {
            let until = as_i64(r.get("lease_until")).unwrap_or(0);
            let own = r.get("owner").and_then(|v| v.as_str()).unwrap_or("");
            // 本人持有未过期租约（含 release 提升后为排队方预留的租约）：直接交还
            // 既有 fence——被提升实例轮询 acquire 即领到 release 配发的同一令牌。
            if own == owner && until > now {
                return Ok(Acquire::Won {
                    fence: as_i64(r.get("fence")).unwrap_or(0),
                    owner: owner.clone(),
                });
            }
        }
        let free = match cur {
            None => true,
            Some(r) => as_i64(r.get("lease_until")).unwrap_or(0) <= now,
        };
        if free {
            let fence = super::db_seq::next_seq_value(da.as_ref(), "oj_job_fence")
                .await
                .map_err(|e| arg(CODE_DB, format!("jobs: fencing token 取号失败: {e}")))?;
            let until = now + ttl as i64;
            let ok = match cur {
                None => {
                    let sql = format!(
                        "insert into oj_job_lease (job, tenant, slot, owner, fence, lease_until, status) \
                         values ({}, {}, {}, {}, {}, {}, 'running')",
                        ph(dial, 1),
                        ph(dial, 2),
                        ph(dial, 3),
                        ph(dial, 4),
                        ph(dial, 5),
                        ph(dial, 6)
                    );
                    let p = [
                        kparams[0].clone(),
                        kparams[1].clone(),
                        kparams[2].clone(),
                        Value::String(owner.clone()),
                        Value::Number(fence.into()),
                        Value::Number(until.into()),
                    ];
                    da.exec_with_params(&sql, &p).await.unwrap_or(0) > 0
                }
                Some(_) => {
                    // CAS 守卫：仅当仍过期/仍是本人时才换主（防 SELECT 后被他人抢走）。
                    let sql = format!(
                        "update oj_job_lease set owner = {}, fence = {}, lease_until = {}, status = 'running' \
                         where job = {} and tenant = {} and slot = {} and (lease_until <= {} or owner = {})",
                        ph(dial, 1),
                        ph(dial, 2),
                        ph(dial, 3),
                        ph(dial, 4),
                        ph(dial, 5),
                        ph(dial, 6),
                        ph(dial, 7),
                        ph(dial, 8)
                    );
                    let p = [
                        Value::String(owner.clone()),
                        Value::Number(fence.into()),
                        Value::Number(until.into()),
                        kparams[0].clone(),
                        kparams[1].clone(),
                        kparams[2].clone(),
                        Value::Number(now.into()),
                        Value::String(owner.clone()),
                    ];
                    da.exec_with_params(&sql, &p).await.unwrap_or(0) > 0
                }
            };
            if ok {
                return Ok(Acquire::Won {
                    fence,
                    owner: owner.clone(),
                });
            }
            // 竞态失败（他人刚落主）→ 重读再判，不把失败当 SKIPPED。
            continue;
        }

        // 租约在别人手里：skip 直接记审计；queue 入队。
        let held_fence = cur.and_then(|r| as_i64(r.get("fence"))).unwrap_or(0);
        if a.overlap == "skip" {
            emit_audit_raw(
                da,
                &a.key.job,
                &a.key.tenant,
                &a.key.slot,
                "JOB_SKIPPED",
                &json!({ "fence": held_fence, "owner": owner }),
            )
            .await?;
            return Ok(Acquire::Skipped { fence: held_fence });
        }
        // queue：队长上限 fail-closed（防无界排队打爆 DB）。
        let cnt_sql =
            "select count(*) as n from oj_job_queue where job = ? and tenant = ? and slot = ?";
        let cnt = da
            .query_with_params(cnt_sql, &kparams)
            .await
            .map_err(|e| arg(CODE_DB, format!("jobs.queue 计数失败: {e}")))?;
        let depth = cnt.first().and_then(|r| as_i64(r.get("n"))).unwrap_or(0) as u64;
        if depth >= MAX_QUEUED {
            return Err(arg(CODE_CAP, format!("jobs.queue 已达上限 {MAX_QUEUED}")));
        }
        let ins = format!(
            "insert into oj_job_queue (job, tenant, slot, owner, enqueued_at) \
             values ({}, {}, {}, {}, {})",
            ph(dial, 1),
            ph(dial, 2),
            ph(dial, 3),
            ph(dial, 4),
            ph(dial, 5)
        );
        let p = [
            kparams[0].clone(),
            kparams[1].clone(),
            kparams[2].clone(),
            Value::String(owner.clone()),
            Value::Number(now_ms().into()),
        ];
        da.exec_with_params(&ins, &p)
            .await
            .map_err(|e| arg(CODE_DB, format!("jobs.queue 入队失败: {e}")))?;
        emit_audit_raw(
            da,
            &a.key.job,
            &a.key.tenant,
            &a.key.slot,
            "JOB_QUEUED",
            &json!({ "depth": depth + 1 }),
        )
        .await?;
        return Ok(Acquire::Queued { depth: depth + 1 });
    }
    Err(arg(
        CODE_DB,
        "jobs.acquire 连续竞态失败（租约被反复抢占），请稍后重试".into(),
    ))
}

async fn emit_audit_raw(
    da: &Arc<dyn DataAccessor>,
    job: &str,
    tenant: &str,
    slot: &str,
    event: &str,
    detail: &Value,
) -> Result<(), JsErrorBox> {
    let dial = da.dialect();
    let sql = format!(
        "insert into oj_job_audit (job, tenant, slot, instance, event, detail, at_ms) \
         values ({}, {}, {}, {}, {}, {}, {})",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3),
        ph(dial, 4),
        ph(dial, 5),
        ph(dial, 6),
        ph(dial, 7)
    );
    let p = [
        Value::String(job.to_string()),
        Value::String(tenant.to_string()),
        Value::String(slot.to_string()),
        Value::String(instance_id().to_string()),
        Value::String(event.to_string()),
        Value::String(detail.to_string()),
        Value::Number(now_ms().into()),
    ];
    da.exec_with_params(&sql, &p)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.audit 落盘失败: {e}")))?;
    Ok(())
}

// ---------- 可单测核心（ops 只做状态取用 + 转 JSON） ----------

async fn check_fence_core(
    da: &Arc<dyn DataAccessor>,
    key: &KeyArgs,
    fence: i64,
) -> Result<bool, JsErrorBox> {
    ensure_tables(da).await?;
    let dial = da.dialect();
    let sql = format!(
        "select fence, lease_until from oj_job_lease \
         where job = {} and tenant = {} and slot = {}",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3)
    );
    let p = [
        Value::String(key.job.clone()),
        Value::String(key.tenant.clone()),
        Value::String(key.slot.clone()),
    ];
    let rows = da
        .query_with_params(&sql, &p)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.check 读租约失败: {e}")))?;
    Ok(rows.first().is_some_and(|r| {
        as_i64(r.get("fence")) == Some(fence)
            && as_i64(r.get("lease_until")).unwrap_or(0) > now_ms()
    }))
}

async fn renew_core(
    da: &Arc<dyn DataAccessor>,
    key: &KeyArgs,
    fence: i64,
    ttl: u64,
) -> Result<bool, JsErrorBox> {
    ensure_tables(da).await?;
    let dial = da.dialect();
    let until = now_ms() + ttl as i64;
    // 过期租约不得续期：守卫带上 lease_until > now（陈旧 owner 无权复活）。
    let sql = format!(
        "update oj_job_lease set lease_until = {} \
         where job = {} and tenant = {} and slot = {} and fence = {} and lease_until > {}",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3),
        ph(dial, 4),
        ph(dial, 5),
        ph(dial, 6)
    );
    let p = [
        Value::Number(until.into()),
        Value::String(key.job.clone()),
        Value::String(key.tenant.clone()),
        Value::String(key.slot.clone()),
        Value::Number(fence.into()),
        Value::Number(now_ms().into()),
    ];
    let n = da
        .exec_with_params(&sql, &p)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.renew 失败: {e}")))?;
    Ok(n > 0)
}

/// 释放结果：必须区分「陈旧/无租约（未释放）」「已释放但无排队」「已释放并提升」三态。
/// 早先用 `Option` 表达，把「成功释放+无排队」误报为 `released:false`（e2e 抓到）。
#[derive(Debug, PartialEq, Eq)]
enum Release {
    /// DELETE 命中 0 行：fence 陈旧或租约已不在——未释放。
    Stale,
    /// 租约已删除，但队列为空、无提升项——释放成功。
    Done,
    /// 租约已删除，并提升最老排队项（owner, 新 fence）。
    Promoted(String, i64),
}

async fn release_core(
    da: &Arc<dyn DataAccessor>,
    key: &KeyArgs,
    fence: i64,
) -> Result<Release, JsErrorBox> {
    ensure_tables(da).await?;
    let dial = da.dialect();
    emit_audit_raw(
        da,
        &key.job,
        &key.tenant,
        &key.slot,
        "JOB_DONE",
        &json!({ "fence": fence }),
    )
    .await?;
    // 过期租约不得由陈旧 owner 释放（同样带 lease_until > now 守卫）。
    let del = format!(
        "delete from oj_job_lease where job = {} and tenant = {} and slot = {} \
         and fence = {} and lease_until > {}",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3),
        ph(dial, 4),
        ph(dial, 5)
    );
    let kp = [
        Value::String(key.job.clone()),
        Value::String(key.tenant.clone()),
        Value::String(key.slot.clone()),
        Value::Number(fence.into()),
        Value::Number(now_ms().into()),
    ];
    let n = da
        .exec_with_params(&del, &kp)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.release 失败: {e}")))?;
    if n == 0 {
        return Ok(Release::Stale);
    }
    let qsel = format!(
        "select id, owner from oj_job_queue where job = {} and tenant = {} and slot = {} \
         order by id asc limit 1",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3)
    );
    let rows = da
        .query_with_params(&qsel, &kp[..3])
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.queue 读取失败: {e}")))?;
    let Some(row) = rows.first() else {
        return Ok(Release::Done);
    };
    let next_owner = row
        .get("owner")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let queue_id = as_i64(row.get("id")).unwrap_or(0);
    let fence = super::db_seq::next_seq_value(da.as_ref(), "oj_job_fence")
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs: fencing token 分配失败: {e}")))?;
    let ins = format!(
        "insert into oj_job_lease (job, tenant, slot, owner, fence, lease_until, status) \
         values ({}, {}, {}, {}, {}, {}, 'running')",
        ph(dial, 1),
        ph(dial, 2),
        ph(dial, 3),
        ph(dial, 4),
        ph(dial, 5),
        ph(dial, 6)
    );
    let ip = [
        kp[0].clone(),
        kp[1].clone(),
        kp[2].clone(),
        Value::String(next_owner.clone()),
        Value::Number(fence.into()),
        Value::Number((now_ms() + DEFAULT_TTL_MS as i64).into()),
    ];
    da.exec_with_params(&ins, &ip)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.queue 提升失败: {e}")))?;
    // 按主键删（SQLite 不支持 DELETE ... ORDER BY/LIMIT；按 id 删三方言通用）。
    let qdel = format!("delete from oj_job_queue where id = {}", ph(dial, 1));
    let dp = [Value::Number(queue_id.into())];
    da.exec_with_params(&qdel, &dp)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.queue 出队失败: {e}")))?;
    emit_audit_raw(
        da,
        &key.job,
        &key.tenant,
        &key.slot,
        "JOB_PROMOTED",
        &json!({ "owner": next_owner, "fence": fence, "ttlMs": DEFAULT_TTL_MS }),
    )
    .await?;
    Ok(Release::Promoted(next_owner, fence))
}

async fn audit_query_core(
    da: &Arc<dyn DataAccessor>,
    job: &str,
    tenant: &str,
    limit: u64,
) -> Result<Vec<Value>, JsErrorBox> {
    ensure_tables(da).await?;
    let dial = da.dialect();
    let mut sql = String::from(
        "select job, tenant, slot, instance, event, detail, at_ms \
         from oj_job_audit where 1=1",
    );
    let mut p: Vec<Value> = Vec::new();
    if !job.is_empty() {
        p.push(Value::String(job.to_string()));
        sql.push_str(&format!(" and job = {}", ph(dial, p.len())));
    }
    if !tenant.is_empty() {
        p.push(Value::String(tenant.to_string()));
        sql.push_str(&format!(" and tenant = {}", ph(dial, p.len())));
    }
    sql.push_str(&format!(" order by id desc limit {}", limit));
    let rows = da
        .query_with_params(&sql, &p)
        .await
        .map_err(|e| arg(CODE_DB, format!("jobs.auditQuery 失败: {e}")))?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "job": r.get("job").cloned().unwrap_or(Value::Null),
                "tenant": r.get("tenant").cloned().unwrap_or(Value::Null),
                "slot": r.get("slot").cloned().unwrap_or(Value::Null),
                "instance": r.get("instance").cloned().unwrap_or(Value::Null),
                "event": r.get("event").cloned().unwrap_or(Value::Null),
                "detail": r.get("detail").and_then(|v| v.as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null),
                "atMs": r.get("at_ms").cloned().unwrap_or(Value::Null),
            })
        })
        .collect())
}

// ---------- ops ----------

#[op2]
#[serde]
pub async fn op_jobs_acquire(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: AcquireArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    let da = default_da(&state)?;
    match do_acquire(&da, &opts).await? {
        Acquire::Won { fence, owner } => Ok(json!({
            "acquired": true, "queued": false, "fence": fence, "owner": owner,
            "instance": instance_id(),
        })),
        Acquire::Skipped { fence } => Ok(json!({
            "acquired": false, "queued": false, "skipped": true, "fence": fence,
        })),
        Acquire::Queued { depth } => Ok(json!({
            "acquired": false, "queued": true, "depth": depth,
        })),
    }
}

/// 副作用前的 fencing 校验：fence 仍是当前租约令牌才放行。
#[op2]
#[serde]
pub async fn op_jobs_check(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: FenceArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    opts.key.check()?;
    let da = default_da(&state)?;
    let valid = check_fence_core(&da, &opts.key, opts.fence).await?;
    if !valid {
        emit_audit_raw(
            &da,
            &opts.key.job,
            &opts.key.tenant,
            &opts.key.slot,
            "JOB_FENCED_REJECT",
            &json!({ "fence": opts.fence }),
        )
        .await?;
    }
    Ok(json!({ "valid": valid }))
}

/// 续期：CAS 在 (key, fence) 上——过期令牌续期失败（已被告警）。
#[op2]
#[serde]
pub async fn op_jobs_renew(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: FenceArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    opts.key.check()?;
    let ttl = if opts.ttl_ms == 0 {
        DEFAULT_TTL_MS
    } else {
        opts.ttl_ms
    };
    if ttl > MAX_TTL_MS {
        return Err(arg(
            CODE_ARG,
            format!("jobs.renew: ttlMs 上限 {MAX_TTL_MS}"),
        ));
    }
    let da = default_da(&state)?;
    let renewed = renew_core(&da, &opts.key, opts.fence, ttl).await?;
    Ok(json!({ "renewed": renewed, "fence": opts.fence }))
}

/// 释放 + 队列提升：释放当前租约，把最老排队项提升为新持有人（预留 30s 租约 +
/// 新 fence，落 JOB_PROMOTED 审计）。排队方在 TTL 内轮询 `jobs.acquire` 领取同一
/// fence 后接续执行——这就是 overlap=queue 的串行化交接。
#[op2]
#[serde]
pub async fn op_jobs_release(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: FenceArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    opts.key.check()?;
    let da = default_da(&state)?;
    match release_core(&da, &opts.key, opts.fence).await? {
        Release::Stale => Ok(json!({ "released": false, "promoted": null })),
        Release::Done => Ok(json!({ "released": true, "promoted": null })),
        Release::Promoted(owner, fence) => Ok(json!({
            "released": true,
            "promoted": { "owner": owner, "fence": fence },
        })),
    }
}

/// 显式审计落盘（业务可在关键节点补事件；抢约/跳过/释放由网关自动落盘）。
#[op2]
#[serde]
pub async fn op_jobs_audit(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: AuditArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    opts.key.check()?;
    if opts.event.is_empty() || opts.event.len() > 64 {
        return Err(arg(CODE_ARG, "jobs.audit: event must be 1..=64".into()));
    }
    let da = default_da(&state)?;
    ensure_tables(&da).await?;
    emit_audit_raw(
        &da,
        &opts.key.job,
        &opts.key.tenant,
        &opts.key.slot,
        &opts.event,
        &opts.detail,
    )
    .await?;
    Ok(json!({ "ok": true }))
}

/// 审计检索（按 job/tenant 过滤；empty = 不过滤）：DB 持久化，重启后仍可定位。
#[op2]
#[serde]
pub async fn op_jobs_audit_query(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: AuditQueryArgs,
) -> Result<serde_json::Value, JsErrorBox> {
    let limit = opts.limit.clamp(1, 1000);
    let da = default_da(&state)?;
    let events = audit_query_core(&da, &opts.job, &opts.tenant, limit).await?;
    Ok(json!({ "events": events }))
}

#[cfg(test)]
#[path = "job_lease_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "job_lease_cov_tests.rs"]
mod cov_tests;
