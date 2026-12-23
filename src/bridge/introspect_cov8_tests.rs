use super::*;

#[test]
fn mysql_show_create_scoped_no_dot_and_truthy_strings() {
    assert!(mysql_show_create_scoped("plain_table", "TABLE").is_err());
    assert!(truthy(Some(&serde_json::json!("yes"))));
    assert!(truthy(Some(&serde_json::json!("PK"))));
    assert!(!truthy(Some(&serde_json::json!("off"))));
}
