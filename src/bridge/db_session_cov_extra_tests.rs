use super::*;
use crate::bridge::{Bridge, DataAccessor, Extras, InMemoryKV, RequestInfo, SchemaRegistry};
use serde_json::{Value, json};
use std::sync::Arc;

fn tmp_dsn(tag: &str) -> String {
    let p = std::env::temp_dir().join(format!(
        "oj-sess-cov-{}-{tag}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    format!("sqlite://{}", p.display())
}

async fn sqlite(tag: &str) -> Arc<dyn DataAccessor> {
    crate::bridge::db_backend::DbBackendRegistry::builtin()
        .connect(&tmp_dsn(tag), &std::env::temp_dir())
        .await
        .unwrap()
}

async fn make_bridge(tag: &str, edit: impl FnOnce(&mut DbSessionSection)) -> Bridge {
    let d1 = sqlite(&format!("{tag}-a")).await;
    d1.exec_with_params("create table t (id integer primary key, v text)", &[])
        .await
        .unwrap();
    let d2 = sqlite(&format!("{tag}-b")).await;
    d2.exec_with_params("create table t (id integer primary key, v text)", &[])
        .await
        .unwrap();
    let d3 = sqlite(&format!("{tag}-c")).await;
    d3.exec_with_params("create table t (id integer primary key, v text)", &[])
        .await
        .unwrap();
    let mut c = DbSessionSection {
        enabled: true,
        require_identity: false,
        ..DbSessionSection::default()
    };
    edit(&mut c);
    Bridge::with_dbs_and_loader(
        [
            ("default".to_string(), d1),
            ("other".to_string(), d2),
            ("extra".to_string(), d3),
        ]
        .into_iter()
        .collect(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            db_session: Some(Arc::new(c)),
            ..Default::default()
        },
    )
}

async fn run_as(b: &Bridge, user: Option<Value>, src: &str) -> Value {
    let req = RequestInfo {
        user,
        ..RequestInfo::default()
    };
    let cap = b.run_with(src, req).await.unwrap();
    serde_json::from_slice(&cap.body).unwrap()
}

fn ok_data(v: &Value) -> &Value {
    assert_eq!(v["code"], 0, "{v}");
    &v["data"]
}

#[tokio::test(flavor = "current_thread")]
async fn session_lookup_malformed_cross_owner_tombstone_and_idle_expiry() {
    let b = make_bridge("tomb", |c| c.idle_timeout_secs = 1).await;
    let ua = Some(json!({"id": "uA"}));
    let ub = Some(json!({"id": "uB"}));

    // malformed id -> id_is_wellformed false（line 480）
    let v = run_as(&b, ua.clone(), r#"db.session.info("not-a-valid-handle").then(() => json.ok("ok")).catch(e => json.ok(String(e)))"#).await;
    assert!(ok_data(&v).as_str().unwrap().contains("not found"), "{v}");

    // 开 s1，跨主体 info 触发 !same_subject（line 502）
    let v = run_as(
        &b,
        ua.clone(),
        r#"db.session.begin().then(s => json.ok(s.id))"#,
    )
    .await;
    let id1 = ok_data(&v).as_str().unwrap().to_string();
    let v = run_as(
        &b,
        ub,
        format!(
            r#"db.session.info("{id1}").then(() => json.ok("ok")).catch(e => json.ok(String(e)))"#
        )
        .as_str(),
    )
    .await;
    assert!(ok_data(&v).as_str().unwrap().contains("not found"), "{v}");

    // info / touch / list / commit 后墓碑 closed -> "the transaction has ended"
    let v = run_as(&b, ua.clone(), format!(r#"
      (async () => {{
        const info = await db.session.info("{id1}");
        const t = await db.session.touch("{id1}");
        const lst = await db.session.list();
        const st = await db.session.stats();
        await db.session.commit("{id1}");
        let closedMsg = "";
        try {{ await db.session.info("{id1}"); }} catch (e) {{ closedMsg = String(e); }}
        const closeAgain = await db.session.close("{id1}");
        return json.ok({{ hasId: !!info.id, exp: t.expiresInMs >= 0, n: lst.length, active: st.active, closedMsg, closeAgain }});
      }})()"#).as_str()).await;
    let d = ok_data(&v);
    assert_eq!(d["n"], 1, "{v}");
    assert_eq!(d["active"], 1, "{v}");
    assert!(
        d["closedMsg"]
            .as_str()
            .unwrap()
            .contains("the transaction has ended"),
        "{v}"
    );
    assert_eq!(d["closeAgain"], true);

    // s2 闲置 1s 过期：首次 lookup 走 expired_reason -> TIMEOUT 分支（509-512），
    // 第二次 lookup 走墓碑 state != "closed" -> "it was rolled back"（490-495）
    let v = run_as(
        &b,
        ua.clone(),
        r#"db.session.begin().then(s => json.ok(s.id))"#,
    )
    .await;
    let id2 = ok_data(&v).as_str().unwrap().to_string();
    tokio::time::sleep(std::time::Duration::from_millis(1250)).await;
    let v = run_as(
        &b,
        ua,
        format!(
            r#"
      (async () => {{
        let first = "", second = "";
        try {{ await db.session.info("{id2}"); }} catch (e) {{ first = String(e); }}
        try {{ await db.session.info("{id2}"); }} catch (e) {{ second = String(e); }}
        return json.ok({{ first, second }});
      }})()"#
        )
        .as_str(),
    )
    .await;
    assert!(
        v["data"]["first"].as_str().unwrap().contains("expired"),
        "{v}"
    );
    assert!(
        v["data"]["second"]
            .as_str()
            .unwrap()
            .contains("it was rolled back"),
        "{v}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn session_conflicts_readonly_attach_and_close_all() {
    let b = make_bridge("conf", |_| {}).await;

    // s1 在 other，s2 在 default（两个独立 sqlite 池，避免单连接互等）
    let v = run_as(
        &b,
        None,
        r#"DB("other").session.begin().then(s => json.ok(s.id))"#,
    )
    .await;
    let s1 = ok_data(&v).as_str().unwrap().to_string();
    // attach 与 db.tx 互斥 -> prev_tx 分支（795）：default 池此时完全空闲（s1 在 other 池）
    let v = run_as(
        &b,
        None,
        format!(
            r#"
      db.tx(async () => {{
        try {{ await db.session.attach("{s1}"); return json.fail(500, "should fail"); }}
        catch (e) {{ return json.ok(String(e)); }}
      }}).catch(e => json.ok(String(e)))"#
        )
        .as_str(),
    )
    .await;
    assert!(
        v.to_string().contains("per-request transaction active"),
        "{v}"
    );

    let v = run_as(
        &b,
        None,
        r#"DB("extra").session.begin().then(s => json.ok(s.id))"#,
    )
    .await;
    let s2 = ok_data(&v).as_str().unwrap().to_string();

    // 同一请求 attach s1 后再 attach s2（802-804）、再 begin（734）
    let v = run_as(
        &b,
        None,
        format!(
            r#"
      (async () => {{
        await db.session.attach("{s1}");
        let secondErr = "", beginErr = "";
        try {{ await db.session.attach("{s2}"); }} catch (e) {{ secondErr = String(e); }}
        try {{ await db.session.begin(); }} catch (e) {{ beginErr = String(e); }}
        // 同 id 重复 attach 幂等通过
        await db.session.attach("{s1}");
        db.session.detach();
        return json.ok({{ secondErr, beginErr }});
      }})()"#
        )
        .as_str(),
    )
    .await;
    assert!(
        v["data"]["secondErr"]
            .as_str()
            .unwrap()
            .contains("detach first"),
        "{v}"
    );
    assert!(
        v["data"]["beginErr"]
            .as_str()
            .unwrap()
            .contains("already attached"),
        "{v}"
    );

    // 只读会话：显式 session.exec 写入被 gate_session_sql 拒、query 放行；再 closeAll 关掉全部
    let v = run_as(&b, None, r#"
      (async () => {
        const ro = await db.session.begin({ readOnly: true });
        let writeErr = "";
        try { await db.session.exec(ro.id, "insert into t (v) values ('x')", []); } catch (e) { writeErr = String(e); }
        const q = await db.session.query(ro.id, "select 1 as one", []);
        const closed = await db.session.closeAll();
        const left = await db.session.list();
        const closed0 = await db.session.closeAll();
        return json.ok({ writeErr, rows: q.length, closed, left: left.length, closed0 });
      })()"#).await;
    let d = ok_data(&v);
    assert!(d["writeErr"].as_str().unwrap().contains("read-only"), "{v}");
    assert_eq!(d["rows"], 1);
    assert!(d["closed"].as_u64().unwrap() >= 3, "{v}");
    assert_eq!(d["left"], 0);
    assert_eq!(d["closed0"], 0);
}
