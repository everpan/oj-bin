use super::*;

#[test]
fn csv_record_split_and_row_jsonl_header_errors() {
    assert!(read_record(b"a,\"bc", 0).is_err());
    assert_eq!(split_record(b"\"unclosed"), None);
    assert_eq!(split_record(b"\"a\"x,1"), None);

    let cols = vec!["a".to_string(), "b".to_string()];
    assert!(matches!(
        row_from_record(b"\"a\"x,1", 1, &cols, &[]),
        Err(ParseError::Bad { .. })
    ));
    assert!(matches!(
        jsonl_row("[1,2]", 1, &cols),
        Err(ParseError::Bad { .. })
    ));
    assert!(CsvParser::new(b"\"a\"x,b\n1,2\n", &cols, true, &[]).is_err());
    assert!(CsvParser::new(b"\"unclosed", &cols, true, &[]).is_err());
}
