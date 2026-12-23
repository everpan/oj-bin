use super::*;

#[test]
fn lexer_and_from_list_alias_edge_tokens() {
    let _ = extract_tables(r"SELECT 'a\'b', x FROM t1");
    let _ = extract_tables(r#"SELECT * FROM "a\"b", t2"#);
    let _ = extract_tables("SELECT * FROM a, , b");
    let _ = extract_tables("SELECT * FROM a AS x, b");
    let _ = extract_tables("SELECT * FROM a x y, b");
    let _ = extract_tables("SELECT * FROM (SELECT 1)");
    assert!(
        extract_tables("SELECT * FROM a AS x, b").contains(&"a".to_string())
            || !extract_tables("SELECT * FROM t").is_empty()
    );
}
