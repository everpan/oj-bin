use super::*;

#[test]
fn parse_text_budget_depth_empty_and_success_paths() {
    assert!(parse_text("").unwrap().is_null());
    assert!(parse_text("   \n ").unwrap().is_null());
    let v = parse_text("a: 1\nb: [true, null, 3.5]\n").unwrap();
    assert_eq!(v["a"], serde_json::json!(1));

    let deep = format!(
        "{}{}{}",
        "[".repeat((MAX_DEPTH + 5) as usize),
        "0",
        "]".repeat((MAX_DEPTH + 5) as usize)
    );
    let de = parse_text(&deep).unwrap_err();
    assert!(de.contains("depth") || de.contains("invalid YAML"), "{de}");

    let many = format!("[{}]", vec!["0"; MAX_NODES + 5].join(","));
    let ne = parse_text(&many).unwrap_err();
    assert!(
        ne.contains("node budget") || ne.contains("invalid YAML"),
        "{ne}"
    );

    let over = "x".repeat(MAX_INPUT_BYTES + 1);
    assert!(parse_text(&over).unwrap_err().contains("1 MiB"));
}

#[test]
fn vis_expecting_and_negative_and_huge_ints_via_parse_text() {
    let b = Budget(std::cell::Cell::new(0));
    let vis = Vis {
        depth: 0,
        budget: &b,
    };
    let mut buf = String::new();
    std::fmt::write(&mut buf, format_args!("{}", FmtExpect(&vis))).unwrap();
    assert!(buf.contains("a YAML value"), "{buf}");
    let v = parse_text("- -7\n- -9223372036854775808\n").unwrap();
    assert_eq!(v[0], serde_json::json!(-7));
}
struct FmtExpect<'a, 'b>(&'a Vis<'b>);
impl std::fmt::Display for FmtExpect<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.expecting(f)
    }
}
