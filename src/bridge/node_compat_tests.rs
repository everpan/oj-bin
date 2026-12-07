//! node_compat 原语测试：RFC / NIST 官方向量 + flate2 raw 语义。
//! 期望值独立预计算（python3 hashlib / RFC 2202·4231·7914 / NIST SP 800-38A F.2.x），
//! 不用实现自身当期望。

use super::*;
use crate::bridge::{BRIDGE_LAZY_ESM, Bridge, InMemoryAccessor};
use serde_json::Value;

// ---------------------------------------------------------------------------
// v0.1.150 P1a（Task 3）共用夹具：temp project root + loader 已接线的 runtime。
// Bridge::with_dbs_and_loader 注入 LoaderShared → stable.loader → spawn_runtime
// 据此构造 OjModuleLoader；探针文件的 import 全走真实 resolve/load 通道
// （node:<name> → ojshim:node:<name> 映射在此被端到端驱动）。
// ---------------------------------------------------------------------------
fn shim_runtime(files: &[(&str, &str)]) -> (std::path::PathBuf, deno_core::JsRuntime) {
    use crate::bridge::{DataAccessor, Extras, LoaderShared, SchemaRegistry};
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "oj-shim-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    for (rel, content) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let b = Bridge::with_dbs_and_loader(
        std::collections::HashMap::from([(
            "default".to_string(),
            std::sync::Arc::new(InMemoryAccessor::new()) as std::sync::Arc<dyn DataAccessor>,
        )]),
        std::sync::Arc::new(crate::bridge::kv::InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        Some(std::sync::Arc::new(LoaderShared {
            project_root: root.clone(),
            ts: true,
        })),
        Extras::default(),
    );
    let rt = crate::bridge::runtime::spawn_runtime(&b.stable(), false, None);
    (root, rt)
}

/// 经真实 loader 通道评估 temp root 下的 ESM 探针文件（入口 code 直载免转译，
/// 其 import 走 OjModuleLoader），取回 globalThis.__ojProbe 的 JSON。
async fn eval_loader_probe(
    rt: &mut deno_core::JsRuntime,
    root: &std::path::Path,
    rel: &str,
    code: &str,
) -> Value {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, code).unwrap();
    let spec = crate::bridge::versioned_specifier(&path).expect("probe file spec");
    let id = rt
        .load_side_es_module_from_code(&spec, format!("{code}\n"))
        .await
        .expect("probe module loads");
    let eval = rt.mod_evaluate(id);
    rt.run_event_loop(deno_core::PollEventLoopOptions::default())
        .await
        .expect("probe event loop");
    eval.await.expect("probe evaluates");
    let global = rt
        .execute_script("shim_probe_read.js", "globalThis.__ojProbe")
        .expect("probe must publish __ojProbe");
    deno_core::scope!(scope, rt);
    let s = deno_core::v8::Local::new(scope, global)
        .to_string(scope)
        .expect("__ojProbe must be a string")
        .to_rust_string_lossy(scope);
    serde_json::from_str(&s).expect("probe payload must be valid JSON")
}

const SHA1_ABC: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";
const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const MD5_ABC: &str = "900150983cd24fb0d6963f7d28e17f72";

/// `import 'node:crypto'` 精确名映射为 shim：createHash 可用且 md5('abc') hex 正确
/// （P0 冻结契约第一条腿）。
#[tokio::test(flavor = "current_thread")]
async fn node_precise_specifier_maps_to_shim() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
globalThis.__ojProbe = JSON.stringify({ hex: nc.createHash("md5").update("abc").digest("hex") });
"#,
    )
    .await;
    assert_eq!(v["hex"], MD5_ABC, "{v}");
}

/// node_modules 命中优先（保序）：node_modules/buffer 存在时 require('buffer')
/// 与 ESM import('buffer') 都命中包标志，而非 shim。
#[tokio::test(flavor = "current_thread")]
async fn bare_name_node_modules_wins() {
    let (root, mut rt) = shim_runtime(&[
        (
            "node_modules/buffer/package.json",
            r#"{"name":"buffer","main":"index.js"}"#,
        ),
        (
            "node_modules/buffer/index.js",
            "module.exports = { ojMarker: \"pkg\" };\n",
        ),
        (
            "src/m/cjs_user.js",
            "const B = require('buffer');\nmodule.exports = B.ojMarker;\n",
        ),
    ]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"const cjs = (await import("./cjs_user.js")).default;
const esm = (await import("buffer")).default;
globalThis.__ojProbe = JSON.stringify({ cjs: cjs, esm: esm.ojMarker });
"#,
    )
    .await;
    assert_eq!(v["cjs"], "pkg", "require('buffer') hits the package: {v}");
    assert_eq!(v["esm"], "pkg", "import('buffer') hits the package: {v}");
}

/// 无 node_modules：裸名回落 shim（require 与 ESM import 两通道同表）。
#[tokio::test(flavor = "current_thread")]
async fn bare_name_falls_back_to_shim() {
    let (root, mut rt) = shim_runtime(&[(
        "src/m/cjs_user.js",
        "const B = require('buffer');\nmodule.exports = { ok: B.isBuffer(B.alloc(1)) };\n",
    )]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"const cjs = (await import("./cjs_user.js")).default;
const B = (await import("buffer")).default;
globalThis.__ojProbe = JSON.stringify({ cjs: cjs.ok, esm: B.isBuffer(B.alloc(1)) });
"#,
    )
    .await;
    assert_eq!(v["cjs"], true, "require('buffer') falls back to shim: {v}");
    assert_eq!(v["esm"], true, "import('buffer') falls back to shim: {v}");
}

/// Buffer.Buffer = Buffer（门面一行，上游 browser build 同款）：require 通道的
/// 主流解构形态 `const { Buffer } = require('buffer')` 拿到 Buffer 本体。
#[tokio::test(flavor = "current_thread")]
async fn buffer_buffer_static_enables_destructure() {
    let (root, mut rt) = shim_runtime(&[(
        "src/m/cjs_destructure.js",
        "const { Buffer } = require('buffer');\nmodule.exports = { ok: Buffer.isBuffer(Buffer.alloc(1)) };\n",
    )]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"const cjs = (await import("./cjs_destructure.js")).default;
globalThis.__ojProbe = JSON.stringify({ cjs: cjs.ok });
"#,
    )
    .await;
    assert_eq!(v["cjs"], true, "require destructure form gets Buffer: {v}");
}

/// 未承诺成员经映射通道同样逐字抛冻结文案（node:zlib.gzipSync / node:crypto.scrypt）。
#[tokio::test(flavor = "current_thread")]
async fn uncommitted_member_throws_frozen_copy() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import z from "node:zlib";
import nc from "node:crypto";
let gz = null, sc = null;
try { z.gzipSync; } catch (e) { gz = e.message; }
try { nc.scrypt; } catch (e) { sc = e.message; }
globalThis.__ojProbe = JSON.stringify({ gz, sc });
"#,
    )
    .await;
    assert_eq!(
        v["gz"], "node:zlib.gzipSync is not in oj's shim surface (see probe-nodecompat)",
        "{v}"
    );
    assert_eq!(
        v["sc"], "node:crypto.scrypt is not in oj's shim surface (see probe-nodecompat)",
        "{v}"
    );
}

/// 未映射内建两条既有契约文案原样：ESM import('node:fs') → unsupported scheme；
/// CJS require('fs') → Node builtin unavailable（:68 / :767 契约）。
#[tokio::test(flavor = "current_thread")]
async fn unmapped_builtin_error_unchanged() {
    let (root, mut rt) = shim_runtime(&[(
        "src/m/cjs_fs.js",
        "let msg = null;\ntry { require('fs'); } catch (e) { msg = e.message; }\nmodule.exports = msg;\n",
    )]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"let fsImport = null;
try { await import("node:fs"); } catch (e) { fsImport = e.message; }
const fsRequire = (await import("./cjs_fs.js")).default;
globalThis.__ojProbe = JSON.stringify({ fsImport, fsRequire });
"#,
    )
    .await;
    assert_eq!(
        v["fsImport"], "unsupported scheme: node:fs",
        "ESM node:fs copy unchanged: {v}"
    );
    assert_eq!(
        v["fsRequire"], "Node builtin 'fs' is not available in oj runtime",
        "CJS require('fs') copy unchanged: {v}"
    );
}

/// 评审 rider：原型链成员（.constructor/.toString）必须走 throw 分支——
/// get 陷阱用 Object.prototype.hasOwnProperty.call 判自有成员。
#[tokio::test(flavor = "current_thread")]
async fn proxy_inherited_members_throw() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import z from "node:zlib";
let ctor = null, ts = null;
try { z.constructor; } catch (e) { ctor = e.message; }
try { z.toString; } catch (e) { ts = e.message; }
globalThis.__ojProbe = JSON.stringify({ ctor, ts });
"#,
    )
    .await;
    assert_eq!(
        v["ctor"], "node:zlib.constructor is not in oj's shim surface (see probe-nodecompat)",
        "{v}"
    );
    assert_eq!(
        v["ts"], "node:zlib.toString is not in oj's shim surface (see probe-nodecompat)",
        "{v}"
    );
}

/// T1 遗留门禁点：rc4 空 key 在 op 层拒绝（node 语义抛错）。
#[tokio::test(flavor = "current_thread")]
async fn rc4_empty_key_gate() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
let msg = null;
try { nc.createCipheriv("rc4", new Uint8Array(0)); } catch (e) { msg = e.message; }
globalThis.__ojProbe = JSON.stringify({ msg });
"#,
    )
    .await;
    assert_eq!(v["msg"], "rc4: key must not be empty", "{v}");
}

/// T1 遗留门禁点：pbkdf2 iterations<=0 / keylen<=0 的退化路径在 op 层门禁，
/// 冻结文案 `pbkdf2: iterations and keylen must be positive`。
#[tokio::test(flavor = "current_thread")]
async fn pbkdf2_nonpositive_gate() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
let zero = null, neg = null, len0 = null;
try { nc.pbkdf2Sync("p", "s", 0, 32, "sha256"); } catch (e) { zero = e.message; }
try { nc.pbkdf2Sync("p", "s", -1, 32, "sha256"); } catch (e) { neg = e.message; }
try { nc.pbkdf2Sync("p", "s", 1, 0, "sha256"); } catch (e) { len0 = e.message; }
globalThis.__ojProbe = JSON.stringify({ zero, neg, len0 });
"#,
    )
    .await;
    for leg in ["zero", "neg", "len0"] {
        assert_eq!(
            v[leg], "pbkdf2: iterations and keylen must be positive",
            "{leg}: {v}"
        );
    }
}

/// P2 台账兑现：pbkdf2 keylen > 1MiB 双写闸。op 直呼腿（`Deno.core.ops` 绕开
/// 门面镜像，file: referrer 不能 import ext:core/ops——Deno.core.ops 直呼即
/// mod.rs ws driver 同款通道）+ 门面腿（pbkdf2Sync 镜像 fail-fast）各一；1MiB
/// 恰好放行（边界排除式 `>`）。冻结文案 `pbkdf2: keylen exceeds 1MiB limit`。
#[tokio::test(flavor = "current_thread")]
async fn pbkdf2_keylen_over_limit_rejects() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
let opOver = null, opExact = 0, faceOver = null;
try { Deno.core.ops.op_nc_pbkdf2(new Uint8Array(1), new Uint8Array(1), 1, 1048577, "sha256"); } catch (e) { opOver = e.message; }
try { opExact = Deno.core.ops.op_nc_pbkdf2(new Uint8Array(1), new Uint8Array(1), 1, 1048576, "sha256").length; } catch (e) { opExact = -1; }
try { nc.pbkdf2Sync("p", "s", 1, 1048577, "sha256"); } catch (e) { faceOver = e.message; }
globalThis.__ojProbe = JSON.stringify({ opOver, opExact, faceOver });
"#,
    )
    .await;
    assert_eq!(v["opOver"], "pbkdf2: keylen exceeds 1MiB limit", "{v}");
    assert_eq!(
        v["opExact"], 1048576,
        "1MiB exactly must pass (exclusive >): {v}"
    );
    assert_eq!(v["faceOver"], "pbkdf2: keylen exceeds 1MiB limit", "{v}");
}

/// 白名单外算法（含 RC4-MD5——不在承诺面）冻结文案 `unsupported cipher: <algo>`。
#[tokio::test(flavor = "current_thread")]
async fn unsupported_cipher_gate() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
let des = null, md5rc4 = null;
try { nc.createCipheriv("des-cbc", new Uint8Array(8), new Uint8Array(16)); } catch (e) { des = e.message; }
try { nc.createCipheriv("rc4-md5", new Uint8Array(16), new Uint8Array(16)); } catch (e) { md5rc4 = e.message; }
globalThis.__ojProbe = JSON.stringify({ des, md5rc4 });
"#,
    )
    .await;
    assert_eq!(v["des"], "unsupported cipher: des-cbc", "{v}");
    assert_eq!(v["md5rc4"], "unsupported cipher: rc4-md5", "{v}");
}

/// decrypt 侧坏 padding / 坏块长 → 冻结文案 `bad decrypt`。
#[tokio::test(flavor = "current_thread")]
async fn bad_decrypt_gate() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
import { Buffer } from "buffer";
const key = new Uint8Array(16).fill(1);
const iv = new Uint8Array(16).fill(2);
const e = nc.createCipheriv("aes-128-cbc", key, iv);
const pt = new Uint8Array([104, 101, 108, 108, 111, 32, 119, 111, 114, 108, 100]); // "hello world"
const ct = Buffer.concat([e.update(pt), e.final()]);
const bad = Uint8Array.from(ct);
bad[bad.length - 1] ^= 0xff;
let corrupted = null, short = null;
try { const d = nc.createDecipheriv("aes-128-cbc", key, iv); d.update(bad); d.final(); } catch (e) { corrupted = e.message; }
try { const d = nc.createDecipheriv("aes-128-cbc", key, iv); d.update(ct.subarray(0, 8)); d.final(); } catch (e) { short = e.message; }
globalThis.__ojProbe = JSON.stringify({ corrupted, short });
"#,
    )
    .await;
    assert_eq!(v["corrupted"], "bad decrypt", "{v}");
    assert_eq!(v["short"], "bad decrypt", "{v}");
}

/// crypto 行为腿（T3 冻结承诺面）：sha1/sha256/md5 官方向量 + digest('buffer') 形态 +
/// HMAC RFC 4231 case1 + PBKDF2 RFC 7914 + RC4 经典向量与解密回读 +
/// AES-128-CBC NIST SP 800-38A F.2.1 前 4 块逐字 + 加解密往返 + randomBytes 长度。
#[tokio::test(flavor = "current_thread")]
async fn crypto_behavior_vectors() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import nc from "node:crypto";
import { Buffer } from "buffer";
const hexOf = (u8) => Array.from(u8).map((b) => b.toString(16).padStart(2, "0")).join("");
const bytes = (hex) => new Uint8Array(hex.match(/../g).map((h) => parseInt(h, 16)));
const utf8 = (s) => new Uint8Array(Array.from(s).map((c) => c.charCodeAt(0)));
const cat = (a, b) => { const o = new Uint8Array(a.length + b.length); o.set(a); o.set(b, a.length); return o; };
const sha1buf = nc.createHash("sha1").update("abc").digest();
const sha1hex = nc.createHash("sha1").update("abc").digest("hex");
const sha1b64 = nc.createHash("sha1").update("abc").digest("base64");
const hmac = nc.createHmac("sha256", bytes("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b")).update("Hi There").digest("hex");
const pbk = nc.pbkdf2Sync("password", "salt", 1, 32, "sha256");
const c = nc.createCipheriv("rc4", utf8("Key"));
const rc4hex = hexOf(cat(c.update(utf8("Plaintext")), c.final()));
const d = nc.createDecipheriv("rc4", utf8("Key"));
const rc4back = cat(d.update(bytes(rc4hex)), d.final());
const key = bytes("2b7e151628aed2a6abf7158809cf4f3c");
const iv = bytes("000102030405060708090a0b0c0d0e0f");
const pt = bytes("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710");
const e = nc.createCipheriv("aes-128-cbc", key, iv);
const ct = cat(e.update(pt), e.final());
const dd = nc.createDecipheriv("aes-128-cbc", key, iv);
const rt2 = hexOf(cat(dd.update(ct), dd.final()));
const rnd = nc.randomBytes(16);
globalThis.__ojProbe = JSON.stringify({
  sha1hex: sha1hex,
  sha1isBuf: Buffer.isBuffer(sha1buf),
  sha1b64: Buffer.from(sha1hex, "hex").toString("base64") === sha1b64,
  md5hex: nc.createHash("md5").update("abc").digest("hex"),
  sha256hex: nc.createHash("sha256").update("abc").digest("hex"),
  hmac: hmac,
  pbkHex: hexOf(pbk),
  rc4hex: rc4hex,
  rc4back: String.fromCharCode.apply(null, rc4back) === "Plaintext",
  aesCtNist: hexOf(ct.subarray(0, 64)),
  aesRoundtrip: rt2 === hexOf(pt),
  rndLen: rnd.length,
  rndIsBuf: Buffer.isBuffer(rnd),
});
"#,
    )
    .await;
    assert_eq!(v["sha1hex"], SHA1_ABC, "{v}");
    assert_eq!(v["sha1isBuf"], true, "digest() default is Buffer: {v}");
    assert_eq!(v["sha1b64"], true, "digest('base64') matches hex: {v}");
    assert_eq!(v["md5hex"], MD5_ABC, "{v}");
    assert_eq!(v["sha256hex"], SHA256_ABC, "{v}");
    assert_eq!(
        v["hmac"], "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        "RFC 4231 case 1: {v}"
    );
    assert_eq!(
        v["pbkHex"], "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
        "RFC 7914: {v}"
    );
    assert_eq!(v["rc4hex"], "bbf316e8d940af0ad3", "RC4 vector: {v}");
    assert_eq!(v["rc4back"], true, "RC4 decrypt reads back: {v}");
    assert_eq!(
        v["aesCtNist"],
        "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2\
         73bed6b8e3c1743b7116e69e222295163ff1caa1681fac09120eca307586e1a7",
        "NIST F.2.1 first 4 blocks: {v}"
    );
    assert_eq!(v["aesRoundtrip"], true, "{v}");
    assert_eq!(v["rndLen"], 16, "{v}");
    assert_eq!(v["rndIsBuf"], true, "{v}");
}

/// zlib 腿：raw deflate 往返（文本 / 长载荷 / 空），Buffer 形态。
#[tokio::test(flavor = "current_thread")]
async fn zlib_raw_roundtrip() {
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        r#"import z from "node:zlib";
import { Buffer } from "buffer";
const utf8 = (s) => new Uint8Array(Array.from(s).map((c) => c.charCodeAt(0)));
const back = (u8) => Array.from(u8).map((c) => String.fromCharCode(c)).join("");
const d = z.deflateRawSync("hello world hello world");
const big = "oj shim zlib raw deflate roundtrip leg ".repeat(200);
globalThis.__ojProbe = JSON.stringify({
  text: back(z.inflateRawSync(d)),
  isBuf: Buffer.isBuffer(d),
  bigLen: z.inflateRawSync(z.deflateRawSync(big)).length,
  emptyLen: z.inflateRawSync(z.deflateRawSync("")).length,
});
"#,
    )
    .await;
    assert_eq!(v["text"], "hello world hello world", "{v}");
    assert_eq!(v["isBuf"], true, "{v}");
    assert_eq!(
        v["bigLen"].as_u64(),
        Some(("oj shim zlib raw deflate roundtrip leg ".len() * 200) as u64),
        "{v}"
    );
    assert_eq!(v["emptyLen"], 0, "{v}");
}

/// T1 遗留语义钉：zlib 容器载荷（0x789c 头）走 inflateRaw → Err（raw 语义拒容器）。
#[tokio::test(flavor = "current_thread")]
async fn zlib_rejects_zlib_container() {
    let mut z = flate2::Compress::new(flate2::Compression::default(), true);
    let mut zlib_stream = Vec::with_capacity(64);
    let st = z
        .compress_vec(
            b"hello world hello world",
            &mut zlib_stream,
            flate2::FlushCompress::Finish,
        )
        .unwrap();
    assert_eq!(st, flate2::Status::StreamEnd);
    assert_eq!(zlib_stream[0], 0x78, "fixture must be a zlib container");
    let hex: String = zlib_stream.iter().map(|b| format!("{b:02x}")).collect();
    let (root, mut rt) = shim_runtime(&[]);
    let v = eval_loader_probe(
        &mut rt,
        &root,
        "src/m/probe.mjs",
        &format!(
            r#"import z from "node:zlib";
const bytes = (hex) => new Uint8Array(hex.match(/../g).map((h) => parseInt(h, 16)));
let msg = null;
try {{ z.inflateRawSync(bytes("{hex}")); }} catch (e) {{ msg = e.message; }}
globalThis.__ojProbe = JSON.stringify({{ msg }});
"#
        ),
    )
    .await;
    let msg = v["msg"].as_str().unwrap_or_default().to_string();
    assert!(msg.contains("inflate"), "zlib container must reject: {v}");
}

/// 决议 1 实测证据（lazy 通道）：lazy ESM **可以**直接 `import ... from "ext:core/ops"`
/// （directOps 腿），且 bootstrap 挂的 `globalThis.__ojShimOps` 桥在该通道可调用
/// （bridgeDigest 腿）。shim impl 统一走桥：映射通道（ojshim:）的 referrer 非内部
/// 模块，deno_core 运行期拒绝其 ext: 导入（见 ext_ops_import_rejected_from_non_internal_referrer）。
#[tokio::test(flavor = "current_thread")]
async fn ops_bridge_reachable_from_lazy_probe() {
    let (_db, mut rt) = probe_runtime();
    let v = run_shim_probe(
        &mut rt,
        r#"import { core } from "ext:core/mod.js";
import { op_sha256_hex } from "ext:core/ops";
const b = globalThis.__ojShimOps;
const hexOf = (u8) => Array.from(u8).map((x) => x.toString(16).padStart(2, "0")).join("");
globalThis.__shimProbe = JSON.stringify({
  directOps: op_sha256_hex("abc"),
  bridgeMounted: typeof b === "object" && b !== null,
  bridgeMembers: ["digest", "hmac", "pbkdf2", "cipher", "zlib", "random"].map((k) => typeof b[k]).join(","),
  bridgeDigest: hexOf(b.digest("sha1", new Uint8Array([97, 98, 99]))),
});"#,
    );
    assert_eq!(v["directOps"], SHA256_ABC, "lazy channel reaches ops: {v}");
    assert_eq!(v["bridgeMounted"], true, "__ojShimOps mounted: {v}");
    assert_eq!(
        v["bridgeMembers"], "function,function,function,function,function,function",
        "six bridge members: {v}"
    );
    assert_eq!(v["bridgeDigest"], SHA1_ABC, "bridge callable: {v}");
}

/// 设计钉（决议 1 的另一半）：非内部 referrer（file:）的模块不能 import
/// ext:core/ops——这就是 shim impl 必须走 __ojShimOps 桥、不能直 import ops 的原因。
#[tokio::test(flavor = "current_thread")]
async fn ext_ops_import_rejected_from_non_internal_referrer() {
    let (_db, mut rt) = probe_runtime();
    let spec = deno_core::ModuleSpecifier::parse("file:///oj/probe.mjs").unwrap();
    let code = "import { op_sha256_hex } from \"ext:core/ops\";\nglobalThis.__ojProbe = 1;\n";
    let err = match rt
        .load_side_es_module_from_code(&spec, code.to_string())
        .await
    {
        Err(e) => e,
        Ok(id) => {
            let eval = rt.mod_evaluate(id);
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            eval.await
                .expect_err("ext import from file: referrer must fail")
        }
    };
    assert!(
        err.to_string().contains("ext:core/ops"),
        "rejection must name the specifier: {err}"
    );
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hb(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

// sha1("abc")：FIPS 180-1 / RFC 3174 附录向量。
#[test]
fn sha1_known_vector() {
    assert_eq!(
        hex(&sha1(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
}

// RFC 2202 case 1（MD5）：key = 0x0b x16。
#[test]
fn hmac_md5_rfc2202_case1() {
    assert_eq!(
        hex(&hmac(HashKind::Md5, &[0x0b_u8; 16], b"Hi There")),
        "9294727a3638bb1c13f48ef8158bfc9d"
    );
}

// RFC 2202 case 1（SHA-1 变体）：key = 0x0b x20。
#[test]
fn hmac_sha1_rfc2202_case1() {
    assert_eq!(
        hex(&hmac(HashKind::Sha1, &[0x0b_u8; 20], b"Hi There")),
        "b617318655057264e28bc0b6fb378c8ef146be00"
    );
}

// RFC 4231 case 1（SHA-256）：key = 0x0b x20（RFC 4231 用 20 字节 key，非 2202 的 16 字节）。
#[test]
fn hmac_sha256_rfc4231_case1() {
    assert_eq!(
        hex(&hmac(HashKind::Sha256, &[0x0b_u8; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
}

// RFC 7914 §11 PBKDF2-HMAC-SHA-256：pass="password" salt="salt"，c=1/2 各一
// （期望值经 python3 hashlib.pbkdf2_hmac 独立预计算）。
#[test]
fn pbkdf2_sha256_rfc7914_vectors() {
    assert_eq!(
        hex(&pbkdf2_sync(HashKind::Sha256, b"password", b"salt", 1, 32)),
        "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
    );
    assert_eq!(
        hex(&pbkdf2_sync(HashKind::Sha256, b"password", b"salt", 2, 32)),
        "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
    );
}

// NIST SP 800-38A F.2.1 / F.2.3 / F.2.5 CBC 官方向量：三 key 长度各一，
// 首块硬断言 + 整 4 块解密往返；另覆盖非法 key len / 非 16 倍 data 门禁。
#[test]
fn aes_cbc_nist_sp800_38a_vectors() {
    const IV: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    let pt = hb(concat!(
        "6bc1bee22e409f96e93d7e117393172a",
        "ae2d8a571e03ac9c9eb76fac45af8e51",
        "30c81c46a35ce411e5fbc1191a0a52ef",
        "f69f2445df4f9b17ad2b417be66c3710"
    ));
    let cases: [(&str, &str, &str); 3] = [
        // (key, 官方密文 F.2.1/F.2.3/F.2.5, 标注)
        (
            "2b7e151628aed2a6abf7158809cf4f3c",
            concat!(
                "7649abac8119b246cee98e9b12e9197d",
                "5086cb9b507219ee95db113a917678b2",
                "73bed6b8e3c1743b7116e69e22229516",
                "3ff1caa1681fac09120eca307586e1a7"
            ),
            "F.2.1 aes128",
        ),
        (
            "8e73b0f7da0e6452c810f32b809079e562f8ead2522c6b7b",
            concat!(
                "4f021db243bc633d7178183a9fa071e8",
                "b4d9ada9ad7dedf4e5e738763f69145a",
                "571b242012fb7ae07fa9baac3df102e0",
                "08b0e27988598881d920a9e64f5615cd"
            ),
            "F.2.3 aes192",
        ),
        (
            "603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4",
            concat!(
                "f58c4c04d6e5f1ba779eabfb5f7bfbd6",
                "9cfc4e967edb808d679f777bc6702c7d",
                "39f23369a9d9bacfa530e26304231461",
                "b2eb05e2c39be9fcda6c19078c6a9d1b"
            ),
            "F.2.5 aes256",
        ),
    ];
    for (key_hex, ct_hex, label) in cases {
        let key = hb(key_hex);
        let ct = aes_cbc_crypt(&key, IV, &pt, false).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(hex(&ct[..16]), &ct_hex[..32], "{label} first block");
        assert_eq!(hex(&ct), ct_hex, "{label} full 4 blocks");
        assert_eq!(
            aes_cbc_crypt(&key, IV, &ct, true).unwrap(),
            pt,
            "{label} decrypt"
        );
    }
    // 非法 key len → Err（点名 key）。
    let k = hb("2b7e151628aed2a6abf7158809cf4f3c");
    assert!(
        aes_cbc_crypt(&k[..15], IV, &pt, false)
            .unwrap_err()
            .contains("key")
    );
    // 非 16 倍 data → Err（padding 在 JS 层，Rust 纯块运算）。
    assert!(
        aes_cbc_crypt(&k, IV, &pt[..20], false)
            .unwrap_err()
            .contains("multiple of 16")
    );
}

// RC4：经典已知向量组（期望值经独立 python3 实现预计算，与公开文献一致；
// 计划稿引用的 "bbf3163508c1" 前缀同源但尾部系转录讹误，以 bbf316e8d940af0ad3 为准）。
#[test]
fn rc4_known_vectors() {
    assert_eq!(hex(&rc4(b"Key", b"Plaintext")), "bbf316e8d940af0ad3");
    assert_eq!(hex(&rc4(b"Wiki", b"pedia")), "1021bf0420");
    assert_eq!(
        hex(&rc4(b"Secret", b"Attack at dawn")),
        "45a01f645fc35b383552544b9bf5"
    );
}

// deflate/inflate raw 往返：空 / 文本 / 高可压 / 高熵，含多块跨 chunk 输入。
#[test]
fn deflate_inflate_raw_roundtrip() {
    let pseudo_random: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    for input in [
        &b""[..],
        &b"hello world"[..],
        &b"hello world hello world hello world"[..],
        &vec![0u8; 4096][..],
        &pseudo_random[..],
    ] {
        let deflated = deflate_raw(input);
        let inflated =
            inflate_raw(&deflated).unwrap_or_else(|e| panic!("inflate len={}: {e}", input.len()));
        assert_eq!(inflated, input, "roundtrip len={}", input.len());
    }
}

// raw 语义：拒 zlib 容器头（0x78）与截断流；空输入非法。
#[test]
fn inflate_raw_rejects_zlib_container_and_truncated() {
    // flate2 zlib 容器（true = zlib wrapper，0x78 头）。
    let mut z = flate2::Compress::new(flate2::Compression::default(), true);
    let mut zlib_stream = Vec::with_capacity(256);
    let st = z
        .compress_vec(
            b"hello world hello world",
            &mut zlib_stream,
            flate2::FlushCompress::Finish,
        )
        .unwrap();
    assert_eq!(st, flate2::Status::StreamEnd);
    assert_eq!(zlib_stream[0], 0x78, "fixture must be a zlib container");
    assert!(inflate_raw(&zlib_stream).is_err(), "raw 语义拒 zlib 容器");
    // 截断：输入耗尽仍未 StreamEnd → Err。
    let deflated =
        deflate_raw(b"some payload long enough that truncation cannot form a final block");
    assert!(inflate_raw(&deflated[..deflated.len() / 2]).is_err());
    // 空输入非合法 raw deflate 流。
    assert!(inflate_raw(b"").is_err());
}

// ---------------------------------------------------------------------------
// v0.1.150 P1a JS shim 面（Task 2）：Buffer vendor + node:crypto/zlib 门面。
// 本任务范围 = Buffer vendor 面 + 模块可加载性 + 白名单文案冻结；crypto/zlib
// 行为归 T3（门面函数体是行为桩，T3 只换函数体）。
// 通道说明：classic handler 通道看不到 lazy ESM，且 handler（file:/无 referrer）
// 动态 import ext: 被 deno_core 拒绝——故测试自建 runtime（spawn_runtime，与池同
// 一入口），以 lazy_load_es_module_with_code 评估一个 ext: 探针模块，探针内经
// core.createLazyLoader（bootstrap ojSqlLoad 同款通道）拉真实 shim specifier，
// 结果落 globalThis 再由 Rust 取回断言。bridge runtime 不挂 process 全局——
// 这组用例通过即同时证明 vendor 无 process 依赖（6.0.3 源 grep 亦为零引用）。
// ---------------------------------------------------------------------------

fn probe_runtime() -> (std::sync::Arc<InMemoryAccessor>, deno_core::JsRuntime) {
    let db = std::sync::Arc::new(InMemoryAccessor::new());
    let b = Bridge::new(
        db.clone(),
        std::sync::Arc::new(crate::bridge::kv::InMemoryKV::new()),
    );
    let rt = crate::bridge::runtime::spawn_runtime(&b.stable(), false, None);
    (db, rt)
}

/// 经 createLazyLoader 通道评估探针模块（字符串须 7-bit ASCII——ext 模块硬校验），
/// 取回探针落在 globalThis.__shimProbe 的 JSON。
fn run_shim_probe(rt: &mut deno_core::JsRuntime, probe_body: &str) -> Value {
    let spec = "ext:bridge_ext/shims_probe.js";
    rt.lazy_load_es_module_with_code(spec, probe_body.to_string())
        .expect("probe module must load+evaluate");
    let global = rt
        .execute_script("shim_probe_read.js", "globalThis.__shimProbe")
        .expect("probe must publish __shimProbe");
    deno_core::scope!(scope, rt);
    let s = deno_core::v8::Local::new(scope, global)
        .to_string(scope)
        .expect("__shimProbe must be a string")
        .to_rust_string_lossy(scope);
    serde_json::from_str(&s).expect("probe payload must be valid JSON")
}

/// Buffer vendor 面：经 node_buffer_impl 门面（ext:bridge_ext/shims/...）加载
/// vendored feross/buffer 6.0.3，from/alloc/concat/slice/isBuffer/byteLength/
/// isEncoding/allocUnsafe + writeUInt32LE/readUInt32LE 往返。
#[tokio::test(flavor = "current_thread")]
async fn buffer_vendor_surface() {
    let (_db, mut rt) = probe_runtime();
    let v = run_shim_probe(
        &mut rt,
        r#"import { core } from "ext:core/mod.js";
const Buffer =
  core.createLazyLoader("ext:bridge_ext/shims/node_buffer_impl.js")().Buffer;
const fromStr = Buffer.from("abc");
const a4 = Buffer.alloc(4);
a4.writeUInt32LE(1);
const joined = Buffer.concat([fromStr, a4]);
globalThis.__shimProbe = JSON.stringify({
  hex: fromStr.toString("hex"),
  le: a4.readUInt32LE(0),
  concatLen: joined.length,
  sliceStr: joined.slice(0, 3).toString(),
  isBuffer: Buffer.isBuffer(fromStr),
  isBufferOnPlain: Buffer.isBuffer({}),
  byteLength: Buffer.byteLength("abc", "utf8"),
  isEncodingOk: Buffer.isEncoding("utf8"),
  isEncodingBogus: Buffer.isEncoding("bogus"),
  allocUnsafeLen: Buffer.allocUnsafe(8).length,
});"#,
    );
    assert_eq!(v["hex"], "616263", "Buffer.from hex: {v}");
    assert_eq!(v["le"], 1, "writeUInt32LE/readUInt32LE: {v}");
    assert_eq!(v["concatLen"], 7, "concat length: {v}");
    assert_eq!(v["sliceStr"], "abc", "slice().toString(): {v}");
    assert_eq!(v["isBuffer"], true);
    assert_eq!(v["isBufferOnPlain"], false);
    assert_eq!(v["byteLength"], 3);
    assert_eq!(v["isEncodingOk"], true);
    assert_eq!(v["isEncodingBogus"], false);
    assert_eq!(v["allocUnsafeLen"], 8);
}

/// 白名单文案冻结：未承诺成员（zlib.gzipSync / crypto.scrypt）在门面默认对象上
/// 逐字抛 `node:<mod>.<name> is not in oj's shim surface (see probe-nodecompat)`。
/// （T2 时代的 `requires ops wiring (T3)` 行为桩腿已随 T3 接线移除——承诺成员
/// 的真实行为由下方行为腿用例钉。）
#[tokio::test(flavor = "current_thread")]
async fn shim_whitelist_throw_frozen_copy() {
    let (_db, mut rt) = probe_runtime();
    let v = run_shim_probe(
        &mut rt,
        r#"import { core } from "ext:core/mod.js";
const z = core.createLazyLoader("ext:bridge_ext/shims/node_zlib_impl.js")().default;
const c = core.createLazyLoader("ext:bridge_ext/shims/node_crypto_impl.js")().default;
let gz = null, sc = null;
try { z.gzipSync; } catch (e) { gz = e.message; }
try { c.scrypt; } catch (e) { sc = e.message; }
globalThis.__shimProbe = JSON.stringify({ gz, sc });"#,
    );
    assert_eq!(
        v["gz"], "node:zlib.gzipSync is not in oj's shim surface (see probe-nodecompat)",
        "zlib whitelist copy is frozen: {v}"
    );
    assert_eq!(
        v["sc"], "node:crypto.scrypt is not in oj's shim surface (see probe-nodecompat)",
        "crypto whitelist copy is frozen: {v}"
    );
}

/// 回归护栏：四个 shim 文件必须在 BRIDGE_LAZY_ESM 表内嵌注册（specifier 逐字，
/// 是 T3 的依赖面）；源必须 7-bit ASCII（deno_core 硬校验）且运行期可装载。
#[test]
fn shim_modules_registered_in_lazy_table() {
    const SPECS: [&str; 4] = [
        "ext:bridge_ext/shims/vendor_buffer.js",
        "ext:bridge_ext/shims/node_buffer_impl.js",
        "ext:bridge_ext/shims/node_crypto_impl.js",
        "ext:bridge_ext/shims/node_zlib_impl.js",
    ];
    let lazy = BRIDGE_LAZY_ESM.clone();
    let specs: Vec<_> = lazy.iter().map(|f| f.specifier).collect();
    for spec in SPECS {
        assert!(
            specs.contains(&spec),
            "shim must be registered in BRIDGE_LAZY_ESM: {spec}"
        );
    }
    assert!(lazy.iter().all(|f| f.is_runtime_loadable()));
    for src in [
        include_str!("shims/vendor_buffer.js"),
        include_str!("shims/node_buffer_impl.js"),
        include_str!("shims/node_crypto_impl.js"),
        include_str!("shims/node_zlib_impl.js"),
    ] {
        assert!(
            src.is_ascii(),
            "shim sources must stay 7-bit ASCII (deno_core rejects non-ASCII extension code)"
        );
    }
}
