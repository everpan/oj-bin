use super::*;

#[test]
fn relay_codec_close_unknown_tag_and_bad_base64() {
    assert!(encode("r", "i", &WsSend::Close(1000, "bye".into())).is_empty());
    let t = encode("room1", "inst1", &WsSend::Text("hello".into()));
    match decode(&t) {
        Some((r, i, WsSend::Text(s))) => {
            assert_eq!(r, "room1");
            assert_eq!(i, "inst1");
            assert_eq!(s, "hello");
        }
        _ => panic!("text frame roundtrip mismatch"),
    }
    let b = encode("room1", "inst1", &WsSend::Binary(vec![1, 2, 255]));
    match decode(&b) {
        Some((_, _, WsSend::Binary(bytes))) => assert_eq!(bytes, vec![1, 2, 255]),
        _ => panic!("binary frame roundtrip mismatch"),
    }
    assert!(decode(b"not-json").is_none());
    assert!(decode(br#"{"room":"r","inst":"i","t":"other","d":"x"}"#).is_none());
    assert!(decode(br#"{"room":"r","inst":"i","t":"b","d":"!!notb64!!"}"#).is_none());
}
