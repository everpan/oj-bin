use super::super::types::IgnoreStrategy;

#[test]
fn conflict_prefix_other_and_non_anchor_error() {
    let untouched = super::apply_conflict_resolution(
        "INSERT INTO t VALUES (1)".to_string(),
        IgnoreStrategy::OnConflictDoNothing,
    )
    .unwrap();
    assert_eq!(untouched, "INSERT INTO t VALUES (1)");
    let err = super::apply_conflict_resolution(
        "SELECT 1".to_string(),
        IgnoreStrategy::SqliteOrIgnorePrefix,
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not start with"));
    let patched = super::apply_conflict_resolution(
        "INSERT INTO t VALUES (1)".to_string(),
        IgnoreStrategy::MySqlInsertIgnorePrefix,
    )
    .unwrap();
    assert!(patched.starts_with("INSERT IGNORE INTO "));
}
