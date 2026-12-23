//! db.nextSeq / next_seq_value 全分支覆盖：脚本化 DataAccessor + TxSession，
//! 驱动 sqlite/pg/mysql 三方言、池/tx 两路径、建表重试与错信封，不依赖真库。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::BridgeResult;
use super::db::{DataAccessor, Dialect, Row, TxSession, sqlite_dialect_info};
use super::db_seq::next_seq_value;
use super::dialect_caps::{DialectCaps, DialectInfo, IdStrategy, PlaceholderStyle};
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, InMemoryKV, ReqState, SchemaRegistry};

fn info(dialect: &str) -> &'static DialectInfo {
    static MYSQL: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    static PG: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    match dialect {
        "mysql" => MYSQL.get_or_init(|| {
            DialectInfo::new(
                "mysql",
                DialectCaps {
                    placeholder: PlaceholderStyle::Q,
                    id: IdStrategy::TwoStep,
                    stream: true,
                    cancel: false,
                },
            )
        }),
        "postgres" => PG.get_or_init(|| {
            DialectInfo::new(
                "postgres",
                DialectCaps {
                    placeholder: PlaceholderStyle::Dollar,
                    id: IdStrategy::Returning,
                    stream: true,
                    cancel: true,
                },
            )
        }),
        _ => sqlite_dialect_info(),
    }
}

#[derive(Default, Clone)]
struct Script {
    ddl_fail: bool,
    query_fail: bool,
    commit_fail: bool,
    begin_fail: bool,
    empty_rows: bool,
    bad_value: Option<Value>,
    v: i64,
}

impl Script {
    fn value_row(&self) -> Vec<Row> {
        if self.empty_rows {
            return vec![];
        }
        let v = self
            .bad_value
            .clone()
            .unwrap_or_else(|| Value::from(self.v));
        vec![json!({ "v": v })]
    }
}

struct SeqAccessor {
    dialect: String,
    script: Script,
}

fn check(sql: &str, fail: bool) -> BridgeResult<()> {
    if fail {
        Err("scripted failure".into())
    } else if sql.contains("_oj_sequences") || sql.contains("last_insert_id") {
        Ok(())
    } else {
        Err(format!("unexpected sql: {sql}").into())
    }
}

struct SeqTx {
    dialect: String,
    script: Script,
}

#[async_trait]
impl TxSession for SeqTx {
    async fn query(&self, sql: &str, _params: &[Value]) -> BridgeResult<Vec<Row>> {
        check(sql, self.script.query_fail)?;
        Ok(self.script.value_row())
    }
    async fn exec(&self, sql: &str, _params: &[Value]) -> BridgeResult<i64> {
        check(sql, self.script.query_fail)?;
        Ok(1)
    }
    async fn commit(&self) -> BridgeResult<()> {
        if self.script.commit_fail {
            Err("commit failed".into())
        } else {
            Ok(())
        }
    }
    async fn rollback(&self) -> BridgeResult<()> {
        Ok(())
    }
    fn dialect_info(&self) -> &DialectInfo {
        info(&self.dialect)
    }
}

#[async_trait]
impl DataAccessor for SeqAccessor {
    fn dialect(&self) -> Dialect {
        match self.dialect.as_str() {
            "mysql" => Dialect::MySql,
            "postgres" => Dialect::Postgres,
            _ => Dialect::Sqlite,
        }
    }
    fn dialect_info(&self) -> &DialectInfo {
        info(&self.dialect)
    }
    async fn begin(&self) -> BridgeResult<Box<dyn TxSession>> {
        if self.script.begin_fail {
            return Err("begin failed".into());
        }
        Ok(Box::new(SeqTx {
            dialect: self.dialect.clone(),
            script: self.script.clone(),
        }))
    }
    async fn query_with_params(&self, sql: &str, _params: &[Value]) -> BridgeResult<Vec<Row>> {
        check(sql, self.script.query_fail)?;
        Ok(self.script.value_row())
    }
    async fn exec_with_params(&self, sql: &str, _params: &[Value]) -> BridgeResult<i64> {
        check(sql, self.script.ddl_fail)?;
        Ok(0)
    }
}

async fn run_js(dialect: &str, script: Script, src: &str) -> Value {
    let mut dbs = std::collections::HashMap::new();
    dbs.insert(
        "default".to_string(),
        Arc::new(SeqAccessor {
            dialect: dialect.to_string(),
            script,
        }) as Arc<dyn DataAccessor>,
    );
    let bridge = Bridge::with_dbs(
        dbs,
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "db_seq_gateway.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn db_next_seq_all_dialects_and_pool_retry() {
    for d in ["sqlite", "postgres", "mysql"] {
        let out = run_js(d, Script { v: 7, ..Default::default() },
            r#"(async () => json.ok({ a: await db.nextSeq("orders"), b: await db.nextSeq("orders") }))();"#).await;
        assert_eq!(out["code"], 0, "{d}: {out}");
        assert_eq!(out["data"]["a"], 7, "{d}: {out}");
        assert_eq!(out["data"]["b"], 7, "{d}: {out}");
    }
    // 池路径首次失败 → 建表兜底 → 重试仍失败（覆盖 next_seq_via_pool 重试错误臂）。
    let out = run_js("sqlite", Script { query_fail: true, ..Default::default() },
        r#"(async () => { try { await db.nextSeq("orders"); return json.ok("OK"); } catch (e) { return json.ok(String(e.message ?? e)); } })();"#).await;
    assert!(
        out["data"]
            .as_str()
            .unwrap()
            .contains("retry after create table failed"),
        "{out}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn db_next_seq_validation_ddl_and_query_errors() {
    let out = run_js("sqlite", Script { ddl_fail: true, ..Default::default() },
        r#"(async () => {
        const errs = {};
        const trySeq = async (n) => { try { await db.nextSeq(n); return "OK"; } catch (e) { return String(e.message ?? e); } };
        errs.empty = await trySeq("");
        errs.tooLong = await trySeq("x".repeat(129));
        errs.ddl = await trySeq("orders");
        return json.ok(errs);
        })();"#).await;
    let e = &out["data"];
    assert!(e["empty"].as_str().unwrap().contains("1..=128"));
    assert!(e["tooLong"].as_str().unwrap().contains("1..=128"));
    assert!(
        e["ddl"].as_str().unwrap().contains("scripted failure"),
        "{out}"
    );

    let out2 = run_js("postgres", Script { query_fail: true, ..Default::default() },
        r#"(async () => { try { await db.nextSeq("orders"); return json.ok("OK"); } catch (e) { return json.ok(String(e.message ?? e)); } })();"#).await;
    assert!(
        out2["data"].as_str().unwrap().contains("scripted failure"),
        "{out2}"
    );

    let out3 = run_js("mysql", Script { begin_fail: true, ..Default::default() },
        r#"(async () => { try { await db.nextSeq("orders"); return json.ok("OK"); } catch (e) { return json.ok(String(e.message ?? e)); } })();"#).await;
    assert!(
        out3["data"].as_str().unwrap().contains("begin failed"),
        "{out3}"
    );

    let out4 = run_js("sqlite", Script { empty_rows: true, ..Default::default() },
        r#"(async () => { try { await db.nextSeq("orders"); return json.ok("OK"); } catch (e) { return json.ok(String(e.message ?? e)); } })();"#).await;
    assert!(
        out4["data"].as_str().unwrap().contains("no value returned"),
        "{out4}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn db_next_seq_tx_path_and_commit_errors() {
    let out = run_js(
        "mysql",
        Script {
            v: 42,
            ..Default::default()
        },
        r#"(async () => {
          const a = await db.tx(async (tx) => await tx.nextSeq("orders"));
          return json.ok(a);
        })();"#,
    )
    .await;
    assert_eq!(out["code"], 0, "{out}");
    assert_eq!(out["data"], 42);

    let out2 = run_js("postgres", Script { query_fail: true, ..Default::default() },
        r#"(async () => {
          let msg = "OK";
          try { await db.tx(async (tx) => { await tx.nextSeq("orders"); }); } catch (e) { msg = String(e.message ?? e); }
          return json.ok(msg);
        })();"#).await;
    assert!(
        out2["data"].as_str().unwrap().contains("scripted failure"),
        "{out2}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn next_seq_value_direct_covers_value_conversions_and_errors() {
    for d in ["sqlite", "postgres", "mysql"] {
        let da = SeqAccessor {
            dialect: d.into(),
            script: Script {
                v: 99,
                ..Default::default()
            },
        };
        assert_eq!(next_seq_value(&da, "orders").await.unwrap(), 99, "{d}");
    }
    // MySQL 字符串数值（驱动返回十进制串）转换臂
    let da = SeqAccessor {
        dialect: "mysql".into(),
        script: Script {
            bad_value: Some(json!("123")),
            ..Default::default()
        },
    };
    assert_eq!(next_seq_value(&da, "orders").await.unwrap(), 123);
    let err = next_seq_value(
        &SeqAccessor {
            dialect: "sqlite".into(),
            script: Script::default(),
        },
        "",
    )
    .await
    .unwrap_err();
    assert!(err.contains("1..=128"));
    let err = next_seq_value(
        &SeqAccessor {
            dialect: "sqlite".into(),
            script: Script::default(),
        },
        &"s".repeat(129),
    )
    .await
    .unwrap_err();
    assert!(err.contains("1..=128"));
    for bad in [json!("not-numeric"), json!(true), json!(1.5), json!(null)] {
        let da = SeqAccessor {
            dialect: "sqlite".into(),
            script: Script {
                bad_value: Some(bad.clone()),
                ..Default::default()
            },
        };
        assert!(next_seq_value(&da, "orders").await.is_err(), "bad={bad}");
    }
    let da = SeqAccessor {
        dialect: "sqlite".into(),
        script: Script {
            empty_rows: true,
            ..Default::default()
        },
    };
    assert!(
        next_seq_value(&da, "orders")
            .await
            .unwrap_err()
            .contains("no value returned")
    );
    let da = SeqAccessor {
        dialect: "mysql".into(),
        script: Script {
            begin_fail: true,
            ..Default::default()
        },
    };
    assert!(
        next_seq_value(&da, "orders")
            .await
            .unwrap_err()
            .contains("nextSeq begin")
    );
    let da = SeqAccessor {
        dialect: "mysql".into(),
        script: Script {
            commit_fail: true,
            ..Default::default()
        },
    };
    assert!(
        next_seq_value(&da, "orders")
            .await
            .unwrap_err()
            .contains("nextSeq commit")
    );
    let da = SeqAccessor {
        dialect: "mysql".into(),
        script: Script {
            query_fail: true,
            ..Default::default()
        },
    };
    assert!(next_seq_value(&da, "orders").await.is_err());
}
