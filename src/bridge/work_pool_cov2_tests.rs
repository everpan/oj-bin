use super::*;

#[test]
fn post_error_display_panic_msg_and_post_ticket_debug() {
    assert_eq!(PostError::Busy.to_string(), "worker busy");
    assert_eq!(PostError::Unknown.to_string(), "unknown worker");
    assert!(
        PostError::Dead(env(ErrorKind::Crashed, "gone"))
            .to_string()
            .contains("worker dead")
    );
    let ow = PostError::Overweight(env(ErrorKind::Overweight, "huge")).to_string();
    assert!(
        ow.contains("worker message overweight") && ow.contains("huge"),
        "{ow}"
    );

    let s: &'static str = "static panic";
    assert_eq!(panic_msg(&s), "static panic");
    assert_eq!(panic_msg(&String::from("owned panic")), "owned panic");
    assert_eq!(panic_msg(&77usize), "non-string panic payload");

    let t = PostTicket { inner: None };
    assert!(format!("{t:?}").contains("seq: None"));
    let slab = Arc::new(WorkSlab::with_cap(64));
    let seq = slab
        .post(&WorkPayload {
            json: serde_json::json!(1),
            bytes: None,
        })
        .unwrap();
    let t2 = PostTicket {
        inner: Some((slab, seq)),
    };
    assert!(format!("{t2:?}").contains("seq: Some"));
}
