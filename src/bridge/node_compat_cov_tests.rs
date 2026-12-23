use super::*;

#[test]
fn pure_crypto_and_deflate_uncovered_arms() {
    assert!(!pbkdf2_sync(HashKind::Md5, b"pw", b"salt", 3, 16).is_empty());
    assert!(!pbkdf2_sync(HashKind::Sha1, b"pw", b"salt", 3, 20).is_empty());
    assert!(!pbkdf2_sync(HashKind::Sha256, b"pw", b"salt", 3, 32).is_empty());
    assert_eq!(rc4(b"", b"abc").len(), 3);
    assert_eq!(rc4(b"key", b"abcdef").len(), 6);
    let mut x: u32 = 987654321;
    let rnd: Vec<u8> = (0..32768)
        .map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 24) as u8
        })
        .collect();
    let packed = deflate_raw(&rnd);
    assert!(!packed.is_empty() && packed.len() > 8192);
    assert!(digest_kind("md5").is_ok());
    assert!(digest_kind("SHA1").is_ok());
    assert!(digest_kind("Sha256").is_ok());
    assert!(digest_kind("sha512").is_err());
}
