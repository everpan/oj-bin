use super::*;

#[test]
fn category_disposition_strings_and_js_error_class_members() {
    assert_eq!(DbErrorCategory::Syntax.as_str(), "syntax");
    assert_eq!(DbErrorCategory::Constraint.as_str(), "constraint");
    assert_eq!(DbErrorCategory::Timeout.as_str(), "timeout");
    assert_eq!(DbErrorCategory::Connection.as_str(), "connection");
    assert_eq!(DbErrorCategory::Capacity.as_str(), "capacity");
    assert_eq!(DbErrorCategory::Unsupported.as_str(), "unsupported");
    assert_eq!(DbErrorCategory::Cancelled.as_str(), "cancelled");
    assert_eq!(DbErrorCategory::Internal.as_str(), "internal");
    assert_eq!(SessionDisposition::Keep.as_str(), "keep");
    assert_eq!(SessionDisposition::Reset.as_str(), "reset");
    assert_eq!(SessionDisposition::Close.as_str(), "close");

    let e = OjDbJsError {
        code: "X",
        message: "msg".into(),
        data: "{}".into(),
        retryable: true,
        disposition: "keep",
    };
    assert_eq!(format!("{e}"), "msg");
    assert_eq!(JsErrorClass::get_class(&e), "Error");
    assert_eq!(JsErrorClass::get_message(&e), "msg");
    assert_eq!(JsErrorClass::get_ref(&e).to_string(), "msg");
    let _ = JsErrorClass::get_additional_properties(&e);
    let _: JsErrorBox = BridgeError {
        category: DbErrorCategory::Capacity,
        retryable: false,
        session_disposition: SessionDisposition::Keep,
        message: "m".into(),
        data: serde_json::Map::new(),
    }
    .into();
}
