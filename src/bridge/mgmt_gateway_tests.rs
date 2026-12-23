//! mgmt.* 网关覆盖：Extras 注入假 GenericVtable + MgmtSection，
//! 覆盖读/写分档门、register 探针失败回收、容量拒绝回收、能力位 unsupported、
//! args 校验、call 成功/失败（panic/error 分类）与 delete 幂等。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use oj_plugin_ffi::{FfiFuture, GenericVtable, RString, ready_err, ready_ok};
use serde_json::{Value, json};

use super::db_policy::{AllowList, MgmtSection};
use super::generic_axis;
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry};

static DISCONNECTS: AtomicUsize = AtomicUsize::new(0);

fn ok(v: Value) -> FfiFuture {
    ready_ok(v.to_string().into_bytes())
}

extern "C" fn call_good(op: RString, args: RString) -> FfiFuture {
    let op_s = String::from(op);
    let args_s = String::from(args);
    match op_s.as_str() {
        "__ops__" => ok(json!([
            {"op": "ping", "readOnly": true},
            {"op": "stats", "readOnly": true},
            {"op": "restart", "readOnly": false},
            {"op": "failOp", "readOnly": true},
            {"op": "panicOp", "readOnly": true}
        ])),
        "__connect__" => ok(json!({"handle": format!("h-{}", args_s.len())})),
        "__disconnect__" => {
            DISCONNECTS.fetch_add(1, Ordering::SeqCst);
            ok(json!({"ok": true}))
        }
        "ping" => ok(json!({"pong": true})),
        "stats" => ok(json!({"connections": 3})),
        "restart" => ok(json!({"restarted": true})),
        "failOp" => ready_err("normal backend boom"),
        "panicOp" => ready_err("backend panic caught"),
        _ => ok(json!({"echo": args_s})),
    }
}

extern "C" fn call_pingfail(op: RString, _: RString) -> FfiFuture {
    if &op[..] == "__ops__" {
        return ok(json!([{"op": "ping", "readOnly": true}]));
    }
    if &op[..] == "__connect__" {
        return ok(json!({"handle": "h-pf"}));
    }
    if &op[..] == "__disconnect__" {
        DISCONNECTS.fetch_add(1, Ordering::SeqCst);
        return ok(json!({}));
    }
    ready_err("dial tcp 127.0.0.1:1: connection refused")
}

extern "C" fn call_nohandle(op: RString, _: RString) -> FfiFuture {
    match &op[..] {
        "__ops__" => ok(json!([{"op": "ping", "readOnly": true}])),
        "__connect__" => ok(json!({"nope": 1})),
        _ => ok(json!({})),
    }
}

extern "C" fn call_nonarray(op: RString, _: RString) -> FfiFuture {
    if &op[..] == "__ops__" {
        ok(json!({"not": "array"}))
    } else {
        ok(json!({}))
    }
}

extern "C" fn call_nopings(op: RString, _: RString) -> FfiFuture {
    if &op[..] == "__ops__" {
        ok(json!([{"op": "stats", "readOnly": true}]))
    } else {
        ok(json!({}))
    }
}

extern "C" fn call_missing_op_key(op: RString, _: RString) -> FfiFuture {
    if &op[..] == "__ops__" {
        ok(json!([{"readOnly": true}]))
    } else {
        ok(json!({}))
    }
}

extern "C" fn call_bad_connect(op: RString, _: RString) -> FfiFuture {
    if &op[..] == "__ops__" {
        ok(json!([{"op": "ping", "readOnly": true}]))
    } else {
        ready_err("bad dsn")
    }
}

fn axis_map() -> generic_axis::GenericAxisRegistry {
    generic_axis::registry_from(vec![
        (
            "good".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable { call: call_good })) as &'static GenericVtable,
        ),
        (
            "pingfail".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable {
                call: call_pingfail,
            })) as &'static GenericVtable,
        ),
        (
            "nohandle".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable {
                call: call_nohandle,
            })) as &'static GenericVtable,
        ),
        (
            "nonarray".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable {
                call: call_nonarray,
            })) as &'static GenericVtable,
        ),
        (
            "nopings".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable { call: call_nopings })) as &'static GenericVtable,
        ),
        (
            "missingkey".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable {
                call: call_missing_op_key,
            })) as &'static GenericVtable,
        ),
        (
            "badconn".into(),
            "fake".into(),
            Box::leak(Box::new(GenericVtable {
                call: call_bad_connect,
            })) as &'static GenericVtable,
        ),
    ])
}

fn allow_roles(roles: &[&str]) -> AllowList {
    AllowList {
        modules: None,
        roles: Some(roles.iter().map(|s| s.to_string()).collect()),
        tenants: None,
        sources: None,
    }
}

async fn run_mgmt(sec: MgmtSection, roles: Option<Vec<&str>>, src: &str) -> Value {
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            mgmt_section: Some(Arc::new(sec)),
            mgmt_axes: Some(axis_map()),
            ..Default::default()
        },
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    if let Some(r) = roles {
        let state = super::runtime::op_state(&rt);
        let mut op_ref = state.borrow_mut();
        op_ref.borrow_mut::<ReqState>().req.user = Some(json!({"id": "op-7", "roles": r}));
    }
    run_to_completion(&mut rt, "mgmt_gw.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn mgmt_full_register_call_list_delete_lifecycle() {
    let sec = MgmtSection {
        enabled: true,
        allow: allow_roles(&["admin"]),
        allow_read: None,
        max_entries: 2,
        max_per_owner: 2,
        ..Default::default()
    };
    let v = run_mgmt(
        sec,
        Some(vec!["admin"]),
        r#"(async () => {
          const errs = {};
          const tryIt = async (k, fn) => {
            try { errs[k] = { ok: true, v: await fn() }; }
            catch (e) { errs[k] = { ok: false, msg: String(e.message ?? e), code: e.code ?? null }; }
          };
          await tryIt("unknownAxis", () => mgmt.register("missing", "mysql://u:p@h/db"));
          await tryIt("pingfail", () => mgmt.register("pingfail", "mysql://u:secretpw@h/db"));
          await tryIt("nohandle", () => mgmt.register("nohandle", "dsn"));
          await tryIt("nonarray", () => mgmt.register("nonarray", "dsn"));
          await tryIt("nopings", () => mgmt.register("nopings", "dsn"));
          await tryIt("missingkey", () => mgmt.register("missingkey", "dsn"));
          await tryIt("badconn", () => mgmt.register("badconn", "dsn"));
          const reg = await mgmt.register("good", "mysql://u:secretpw@127.0.0.1:3306/db");
          // 重名拒绝（已建立的连接须回收）
          await tryIt("dup", () => mgmt.register("good", "mysql://u:p@h2/db"));
          await tryIt("capFull", () => mgmt.register("pingfail", "dsn2"));
          const listed = await mgmt.list();
          const hasBefore = mgmt.has("good");
          const stats = await mgmt.call("good", "stats", {a: 1});
          const restart = await mgmt.call("good", "restart");
          const rawStats = await Deno.core.ops.op_mgmt_call("good", "stats", "{}");
          await tryIt("unknownConnCall", () => mgmt.call("never", "stats", {}));
          await tryIt("undeclaredOp", () => mgmt.call("good", "dropdb", {}));
          await tryIt("badJson", () => Deno.core.ops.op_mgmt_call("good", "stats", "{bad"));
          await tryIt("nonObjArgs", () => Deno.core.ops.op_mgmt_call("good", "stats", "[1,2]"));
          await tryIt("errCall", () => Deno.core.ops.op_mgmt_call("good", "failOp", "{}"));
          await tryIt("panicCall", () => Deno.core.ops.op_mgmt_call("good", "panicOp", "{}"));
          const delMissing = await mgmt.delete("never");
          const delGood = await mgmt.delete("good");
          const delAgain = await mgmt.delete("good");
          return json.ok({ reg, listed, hasBefore, stats, restart, rawStats, delMissing, delGood, delAgain, errs });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    let reg = &d["reg"];
    assert_eq!(reg["connector"], "good");
    assert_eq!(reg["registeredBy"], "op-7");
    assert!(!reg["dsn"].as_str().unwrap().contains("secretpw"), "{reg}");
    assert_eq!(reg["ops"].as_array().unwrap().len(), 5);
    assert_eq!(d["listed"].as_array().unwrap().len(), 1);
    assert_eq!(d["hasBefore"], true);
    assert_eq!(d["stats"]["connections"], 3);
    assert_eq!(d["restart"]["restarted"], true);
    assert_eq!(d["rawStats"]["connections"], 3);
    assert_eq!(d["delMissing"], false);
    assert_eq!(d["delGood"], true);
    assert_eq!(d["delAgain"], false);
    let errs = &d["errs"];
    for k in [
        "unknownAxis",
        "pingfail",
        "nohandle",
        "nonarray",
        "nopings",
        "missingkey",
        "badconn",
        "dup",
        "unknownConnCall",
        "undeclaredOp",
        "badJson",
        "nonObjArgs",
        "errCall",
        "panicCall",
    ] {
        assert_eq!(errs[k]["ok"], false, "{k} should fail: {errs:?}");
    }
    assert!(
        errs["pingfail"]["msg"]
            .as_str()
            .unwrap()
            .contains("ping failed")
    );
    assert!(
        errs["nohandle"]["msg"]
            .as_str()
            .unwrap()
            .contains("__connect__ must return")
    );
    assert!(
        errs["nonarray"]["msg"]
            .as_str()
            .unwrap()
            .contains("must return an array")
    );
    assert!(
        errs["nopings"]["msg"]
            .as_str()
            .unwrap()
            .contains("read-only 'ping'")
    );
    assert!(
        errs["missingkey"]["msg"]
            .as_str()
            .unwrap()
            .contains("missing 'op'")
    );
    assert!(
        errs["badconn"]["msg"]
            .as_str()
            .unwrap()
            .contains("__connect__ failed")
    );
    assert!(
        errs["undeclaredOp"]["msg"]
            .as_str()
            .unwrap()
            .contains("is not declared")
    );
    assert!(
        errs["undeclaredOp"]["code"] == json!("OJ_DB_UNSUPPORTED")
            || errs["undeclaredOp"]["msg"]
                .as_str()
                .unwrap()
                .contains("OJ_DB_UNSUPPORTED"),
        "{:?}",
        errs["undeclaredOp"]
    );
    assert!(
        errs["badJson"]["msg"]
            .as_str()
            .unwrap()
            .contains("JSON object")
    );
    assert!(
        DISCONNECTS.load(Ordering::SeqCst) >= 4,
        "disconnect cleanup must run"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn mgmt_read_write_tiers_and_disabled_gate() {
    // 禁用态：has 恒 false，其余全部报 mgmt is disabled
    let v0 = run_mgmt(
        MgmtSection::default(),
        None,
        r#"(async () => {
          const has = mgmt.has("good");
          let msg = "";
          try { await mgmt.list(); } catch (e) { msg = String(e.message ?? e); }
          return json.ok({has, msg});
        })();"#,
    )
    .await;
    assert_eq!(v0["data"]["has"], false);
    assert!(
        v0["data"]["msg"]
            .as_str()
            .unwrap()
            .contains("mgmt is disabled")
    );

    // 读档走 allow_read（viewer 可进），写档走 allow（仅 admin）——viewer register 被拒且审计 MGMT_DENY。
    let sec = MgmtSection {
        enabled: true,
        allow: allow_roles(&["admin"]),
        allow_read: Some(allow_roles(&["viewer"])),
        ..Default::default()
    };
    let v = run_mgmt(sec, Some(vec!["viewer"]),
        r#"(async () => {
          const list = await mgmt.list();
          const callOk = await mgmt.call("good", "stats", {}).catch(e => String(e.message));
          let regMsg = "", writeCallMsg = "";
          try { await mgmt.register("good", "dsn"); } catch (e) { regMsg = String(e.message ?? e); }
          // 未授权写档的调用者不能探测 connector：先把 connector 塞不进去，故此处报 unknown 或 not granted
          try { await mgmt.call("good", "restart", {}); } catch (e) { writeCallMsg = String(e.message ?? e); }
          return json.ok({list, callOk, regMsg, writeCallMsg});
        })();"#).await;
    assert_eq!(v["data"]["list"], json!([]));
    assert!(
        v["data"]["regMsg"]
            .as_str()
            .unwrap()
            .contains("write access not granted"),
        "{v}"
    );
    assert!(
        v["data"]["writeCallMsg"]
            .as_str()
            .unwrap()
            .contains("not registered")
            || v["data"]["writeCallMsg"]
                .as_str()
                .unwrap()
                .contains("not granted")
    );
}
