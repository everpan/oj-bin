//! node_compat 原语测试：RFC / NIST 官方向量 + flate2 raw 语义。
//! 期望值独立预计算（python3 hashlib / RFC 2202·4231·7914 / NIST SP 800-38A F.2.x），
//! 不用实现自身当期望。

use super::*;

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
