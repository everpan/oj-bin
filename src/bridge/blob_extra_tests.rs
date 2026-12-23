use super::infer_content_type;
#[test]
fn infer_content_type_covers_all_extensions() {
    let cases = [
        ("a.png", "image/png"),
        ("a.JPG", "image/jpeg"),
        ("a.jpeg", "image/jpeg"),
        ("a.gif", "image/gif"),
        ("a.webp", "image/webp"),
        ("a.svg", "image/svg+xml"),
        ("a.pdf", "application/pdf"),
        ("a.txt", "text/plain"),
        ("a.json", "application/json"),
        ("a.js", "text/javascript"),
        ("a.mjs", "text/javascript"),
        ("a.css", "text/css"),
        ("a.html", "text/html"),
        ("a.htm", "text/html"),
        ("a.mp4", "video/mp4"),
        ("a.mp3", "audio/mpeg"),
        ("a.zip", "application/zip"),
        ("a.gz", "application/gzip"),
    ];
    for (k, want) in cases {
        assert_eq!(infer_content_type(k).as_deref(), Some(want), "{k}");
    }
    assert_eq!(infer_content_type("a.unknownext"), None);
}
