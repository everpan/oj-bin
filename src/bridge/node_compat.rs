//! node:crypto / node:zlib 定向 shim 的 Rust 原语（v0.1.150 P1a，REQ-U3）。
//! T1 = 纯函数层；T3 追加 op 包装（`op_nc_*`，经 bootstrap.js 的
//! `globalThis.__ojShimOps` 桥暴露给 shim impl——ojshim:/file: referrer 不能直
//! import ext:core/ops，见 node_compat_tests 的 ext_ops_import_rejected_* 用例）。
//! aes 填充（PKCS#7）在 op 层做（省一次 JS↔Rust 往返）；aes_cbc_crypt 只做纯块运算。

use deno_core::JsBuffer;
use deno_core::op2;
use deno_error::JsErrorBox;

/// node:crypto createHash / createHmac 支持的摘要族（md5/sha256 与 crypto.rs 同一 crate 底座）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashKind {
    Md5,
    Sha1,
    Sha256,
}

/// SHA-1 摘要（20 字节）——createHash("sha1") 底座。
pub fn sha1(data: &[u8]) -> [u8; 20] {
    use sha1::Digest;
    sha1::Sha1::digest(data).into()
}

/// HMAC（RFC 2104），key 任意长度合法。
pub fn hmac(kind: HashKind, key: &[u8], data: &[u8]) -> Vec<u8> {
    macro_rules! of {
        ($h:ty) => {{
            use hmac::Mac;
            let mut mac =
                hmac::Hmac::<$h>::new_from_slice(key).expect("hmac accepts any key length");
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        }};
    }
    match kind {
        HashKind::Md5 => of!(md5::Md5),
        HashKind::Sha1 => of!(sha1::Sha1),
        HashKind::Sha256 => of!(sha2::Sha256),
    }
}

/// PBKDF2-HMAC（RFC 2898）。iterations==0 在 crate 内与 1 轮同义——>=1 门禁在 op 层。
pub fn pbkdf2_sync(
    kind: HashKind,
    pass: &[u8],
    salt: &[u8],
    iterations: u32,
    dklen: usize,
) -> Vec<u8> {
    let mut dk = vec![0u8; dklen];
    match kind {
        HashKind::Md5 => pbkdf2::pbkdf2_hmac::<md5::Md5>(pass, salt, iterations, &mut dk),
        HashKind::Sha1 => pbkdf2::pbkdf2_hmac::<sha1::Sha1>(pass, salt, iterations, &mut dk),
        HashKind::Sha256 => pbkdf2::pbkdf2_hmac::<sha2::Sha256>(pass, salt, iterations, &mut dk),
    }
    dk
}

/// AES-CBC 纯块运算（无填充；PKCS#7 由 JS 层承担）。key 须 16/24/32 字节
/// （按长度分派 Aes128/192/256），data 须 16 的倍数，否则 Err。
pub fn aes_cbc_crypt(
    key: &[u8],
    iv: [u8; 16],
    data: &[u8],
    decrypt: bool,
) -> Result<Vec<u8>, String> {
    use cbc::cipher::crypto_common::generic_array::GenericArray;
    use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
    if !matches!(key.len(), 16 | 24 | 32) {
        return Err(format!(
            "aes-cbc: key must be 16/24/32 bytes (got {})",
            key.len()
        ));
    }
    if !data.len().is_multiple_of(16) {
        return Err(format!(
            "aes-cbc: data length must be a multiple of 16 bytes (got {})",
            data.len()
        ));
    }
    macro_rules! blocks {
        ($mode:ident, $aes:ty, $op:ident) => {{
            let mut m = cbc::$mode::<$aes>::new(
                GenericArray::from_slice(key),
                GenericArray::from_slice(&iv),
            );
            let mut buf = data.to_vec();
            for chunk in buf.chunks_exact_mut(16) {
                m.$op(GenericArray::from_mut_slice(chunk));
            }
            buf
        }};
    }
    Ok(match (decrypt, key.len()) {
        (false, 16) => blocks!(Encryptor, aes::Aes128, encrypt_block_mut),
        (false, 24) => blocks!(Encryptor, aes::Aes192, encrypt_block_mut),
        (false, 32) => blocks!(Encryptor, aes::Aes256, encrypt_block_mut),
        (true, 16) => blocks!(Decryptor, aes::Aes128, decrypt_block_mut),
        (true, 24) => blocks!(Decryptor, aes::Aes192, decrypt_block_mut),
        (true, 32) => blocks!(Decryptor, aes::Aes256, decrypt_block_mut),
        _ => unreachable!("key length gated above"),
    })
}

/// RC4（KSA 256 字节置换 + PRGA xor 流）。空 key 时 KSA 无密钥字节可掺（S 盒自恒等出发），
/// 流仍良定义；key 长度门禁在 op 层。
pub fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0usize;
    for i in 0..256 {
        let kb = if key.is_empty() {
            0
        } else {
            key[i % key.len()]
        } as usize;
        j = (j + s[i] as usize + kb) & 0xff;
        s.swap(i, j);
    }
    let mut out = Vec::with_capacity(data.len());
    let (mut i, mut j) = (0usize, 0usize);
    for &b in data {
        i = (i + 1) & 0xff;
        j = (j + s[i] as usize) & 0xff;
        s.swap(i, j);
        out.push(b ^ s[(s[i] as usize + s[j] as usize) & 0xff]);
    }
    out
}

/// raw deflate 压缩（无 zlib/gzip 容器头；node:zlib deflateRaw 底座）。
pub fn deflate_raw(data: &[u8]) -> Vec<u8> {
    let mut c = flate2::Compress::new(flate2::Compression::default(), false);
    let mut out = Vec::with_capacity(data.len() / 2 + 128);
    let mut pos = 0usize;
    loop {
        let (ti, to) = (c.total_in(), c.total_out());
        let status = c
            .compress_vec(&data[pos..], &mut out, flate2::FlushCompress::Finish)
            .expect("deflate: stream state error");
        pos += (c.total_in() - ti) as usize;
        if status == flate2::Status::StreamEnd {
            return out;
        }
        if out.len() == out.capacity() {
            out.reserve(out.capacity() + 256);
        }
        assert!(
            c.total_in() != ti || c.total_out() != to,
            "deflate: no progress"
        );
    }
}

/// raw inflate 解压（拒 zlib/gzip 容器头——raw 语义，同 node:zlib inflateRaw）。
/// 截断 / 损坏 / 容器载荷均 Err。
pub fn inflate_raw(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut d = flate2::Decompress::new(false);
    let mut out = Vec::with_capacity(data.len().saturating_mul(4).max(256));
    let mut pos = 0usize;
    loop {
        let (ti, to) = (d.total_in(), d.total_out());
        let status = d
            .decompress_vec(&data[pos..], &mut out, flate2::FlushDecompress::None)
            .map_err(|e| format!("inflate: {e}"))?;
        pos += (d.total_in() - ti) as usize;
        if status == flate2::Status::StreamEnd {
            return Ok(out);
        }
        if out.len() == out.capacity() {
            out.reserve(out.capacity() + 1024);
        }
        if d.total_in() == ti && d.total_out() == to {
            return Err("inflate: truncated or corrupted raw deflate stream".into());
        }
    }
}

// ---------------------------------------------------------------------------
// T3 op 包装（bootstrap.js 的 __ojShimOps 桥消费；返回字节由 JS 门面按
// 'hex'/'base64'/Buffer 编码——vendored feross Buffer 同源，无独立 JS 编码器）。
// ---------------------------------------------------------------------------

/// op 层摘要族解析（白名单 md5/sha1/sha256；node:crypto 承诺面）。
fn digest_kind(algo: &str) -> Result<HashKind, JsErrorBox> {
    match algo.to_ascii_lowercase().as_str() {
        "md5" => Ok(HashKind::Md5),
        "sha1" => Ok(HashKind::Sha1),
        "sha256" => Ok(HashKind::Sha256),
        other => Err(JsErrorBox::generic(format!(
            "unsupported digest algorithm '{other}' (md5/sha1/sha256)"
        ))),
    }
}

/// op 层统一摘要入口：字节返回（T1 的 `sha1()` 冻结签名不动；md5/sha256 走同一
/// crate 直调，与 crypto.rs 同底座）。
fn digest_bytes(kind: HashKind, data: &[u8]) -> Vec<u8> {
    match kind {
        HashKind::Md5 => {
            use md5::Digest;
            md5::Md5::digest(data).to_vec()
        }
        HashKind::Sha1 => sha1(data).to_vec(),
        HashKind::Sha256 => {
            use sha2::Digest;
            sha2::Sha256::digest(data).to_vec()
        }
    }
}

/// createHash 底座：字节摘要（编码在门面做）。
#[op2]
#[buffer]
pub fn op_nc_digest(#[string] algo: &str, #[buffer] data: JsBuffer) -> Result<Vec<u8>, JsErrorBox> {
    let kind = digest_kind(algo)?;
    Ok(digest_bytes(kind, &data))
}

/// createHmac 底座（key 任意长度合法，RFC 2104）。
#[op2]
#[buffer]
pub fn op_nc_hmac(
    #[string] algo: &str,
    #[buffer] key: JsBuffer,
    #[buffer] data: JsBuffer,
) -> Result<Vec<u8>, JsErrorBox> {
    let kind = digest_kind(algo)?;
    Ok(hmac(kind, &key, &data))
}

/// pbkdf2Sync 底座。T1 遗留门禁点：iterations==0 在 crate 内与 1 轮同义——退化
/// 路径在本 op 层门禁（冻结文案），iterations 上限钳到 u32::MAX（防静默截断）。
#[op2]
#[buffer]
pub fn op_nc_pbkdf2(
    #[buffer] pass: JsBuffer,
    #[buffer] salt: JsBuffer,
    #[bigint] iterations: i64,
    #[bigint] keylen: i64,
    #[string] algo: &str,
) -> Result<Vec<u8>, JsErrorBox> {
    if iterations <= 0 || keylen <= 0 {
        return Err(JsErrorBox::generic(
            "pbkdf2: iterations and keylen must be positive",
        ));
    }
    // P2 台账兑现：keylen 上限 1MiB（排除式 `>`）——派生密钥单笔大分配防线；门面
    // pbkdf2Sync 同文案镜像（P1a 门禁双写先例），改一处必改两处。
    if keylen > 1_048_576 {
        return Err(JsErrorBox::generic("pbkdf2: keylen exceeds 1MiB limit"));
    }
    let kind = digest_kind(algo)?;
    let it = iterations.min(i64::from(u32::MAX)) as u32;
    Ok(pbkdf2_sync(kind, &pass, &salt, it, keylen as usize))
}

/// createCipheriv / createDecipheriv 底座。白名单 aes-128/192/256-cbc + rc4
/// （RC4-MD5 不在承诺面——officecrypto 若需可由消费侧组合 md5+rc4）。
/// PKCS#7 填充/去填充在本 op 内做（省一次往返）；门面以「update 累积 + final
/// 一次性出全量」驱动，避免分块 update 的 IV 链传递。
/// rc4 对称无填充，decrypt 参数忽略；aes decrypt 遇坏 padding/坏块长 → `bad decrypt`。
#[op2]
#[buffer]
pub fn op_nc_cipher(
    #[string] algo: &str,
    #[buffer] key: JsBuffer,
    #[buffer] iv: JsBuffer,
    #[buffer] data: JsBuffer,
    decrypt: bool,
) -> Result<Vec<u8>, JsErrorBox> {
    let algo = algo.to_ascii_lowercase();
    if algo == "rc4" {
        // T1 遗留门禁点：rc4 空 key 在 op 层拒绝（KSA 对空键虽良定义，node 语义抛错）。
        if key.is_empty() {
            return Err(JsErrorBox::generic("rc4: key must not be empty"));
        }
        return Ok(rc4(&key, &data));
    }
    let klen = match algo.as_str() {
        "aes-128-cbc" => 16,
        "aes-192-cbc" => 24,
        "aes-256-cbc" => 32,
        _ => return Err(JsErrorBox::generic(format!("unsupported cipher: {algo}"))),
    };
    if key.len() != klen {
        return Err(JsErrorBox::generic(format!(
            "{algo}: key must be {klen} bytes (got {})",
            key.len()
        )));
    }
    if iv.len() != 16 {
        return Err(JsErrorBox::generic(format!(
            "aes-cbc: iv must be 16 bytes (got {})",
            iv.len()
        )));
    }
    let mut ivb = [0u8; 16];
    ivb.copy_from_slice(&iv);
    if decrypt {
        if data.is_empty() || !data.len().is_multiple_of(16) {
            return Err(JsErrorBox::generic("bad decrypt"));
        }
        let plain = aes_cbc_crypt(&key, ivb, &data, true)
            .map_err(|_| JsErrorBox::generic("bad decrypt"))?;
        // PKCS#7 去填充：尾字节 n ∈ 1..=16 且尾 n 字节全为 n，否则坏 padding。
        let n = *plain.last().expect("len checked above") as usize;
        if n == 0 || n > 16 || plain[plain.len() - n..].iter().any(|&b| b as usize != n) {
            return Err(JsErrorBox::generic("bad decrypt"));
        }
        Ok(plain[..plain.len() - n].to_vec())
    } else {
        // PKCS#7 填充（恒加 1..=16 字节整块）。
        let pad = (16 - data.len() % 16) as u8;
        let mut padded = Vec::with_capacity(data.len() + pad as usize);
        padded.extend_from_slice(&data);
        padded.extend(std::iter::repeat_n(pad, pad as usize));
        let ct = aes_cbc_crypt(&key, ivb, &padded, false).map_err(JsErrorBox::generic)?;
        Ok(ct)
    }
}

/// inflateRawSync / deflateRawSync 底座（raw deflate，op_kind = inflate|deflate）。
/// T1 遗留语义：inflate_raw 尾随垃圾静默——node 的 zlib.inflateRawSync 同样不报
/// 尾垃圾（StreamEnd 即返回），保持现状。
#[op2]
#[buffer]
pub fn op_nc_zlib(
    #[string] op_kind: &str,
    #[buffer] data: JsBuffer,
) -> Result<Vec<u8>, JsErrorBox> {
    match op_kind {
        "inflate" => inflate_raw(&data).map_err(JsErrorBox::generic),
        "deflate" => Ok(deflate_raw(&data)),
        other => Err(JsErrorBox::generic(format!("unsupported zlib op: {other}"))),
    }
}

#[cfg(test)]
#[path = "node_compat_tests.rs"]
mod node_compat_tests;

#[cfg(test)]
#[path = "node_compat_cov_tests.rs"]
mod cov_tests;
