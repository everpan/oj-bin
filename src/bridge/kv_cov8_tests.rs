use super::*;

#[test]
fn value_to_opt_covers_all_three_arms() {
    assert_eq!(value_to_opt(&serde_json::Value::Null).unwrap(), None);
    assert_eq!(
        value_to_opt(&serde_json::json!("s")).unwrap(),
        Some("s".to_string())
    );
    assert!(value_to_opt(&serde_json::json!(7)).is_err());
}
