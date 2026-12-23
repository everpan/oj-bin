use super::*;
use serde_json::json;

#[test]
fn cond_tree_table_ref_on_pair_colspec_custom_errors() {
    assert!(
        serde_json::from_value::<CondTree>(json!({"exists": {"table":"t"}, "extra": 1})).is_err()
    );
    assert!(serde_json::from_value::<TableRef>(json!({"name":"t", "bad": 1})).is_err());
    assert!(serde_json::from_value::<TableRef>(json!(123)).is_err());
    assert!(serde_json::from_value::<OnPair>(json!({"left":"a","right":"b","zzz":1})).is_err());
    assert!(serde_json::from_value::<OnPair>(json!({"left":"a","right":"b","op":"eq"})).is_err());
    assert!(serde_json::from_value::<ColSpec>(json!(42)).is_err());
}
