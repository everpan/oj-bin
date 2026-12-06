//! node:crypto / node:zlib 定向 shim 的 Rust 原语（v0.1.150 P1a，REQ-U3）。
//! 纯函数层——op 包装在 T3 与 loader 映射一起进表（本模块无消费者，不进 ops）。
//! 填充不在 Rust 侧：PKCS#7 由 JS 层承担，aes_cbc_crypt 只做纯块运算。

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

#[cfg(test)]
#[path = "node_compat_tests.rs"]
mod node_compat_tests;
