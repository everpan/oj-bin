//! 错误归类 + 凭据脱敏（design spec §5.8）：JDBC `SQLException` 的
//! sql_state/error_code → 宿主 `{category,retryable,session_disposition}` 信封三元组。
//! SQLState class 表与 oj-db-mysql/oj-db-postgres 共用 `oj_plugin_ffi::strings::sqlstate_class`。

/// (category, retryable, session_disposition)。
pub type Classified = (&'static str, bool, &'static str);

/// 归类入口。标准 SQLState 优先；拿不到标准类时——达梦/金仓部分错误只给
/// 厂商码——绝不硬套 MySQL 表后静默误判 retryable：直接 internal（spec §5.8 硬性）。
/// `error_code` 原样留待信封 `data.vendor_code`（透传，禁止猜语义）。
pub fn classify(sql_state: Option<&str>, _error_code: Option<i32>) -> Classified {
    oj_plugin_ffi::strings::sqlstate_class(sql_state).unwrap_or(("internal", false, "keep"))
}

/// 错误消息凭据脱敏（design spec §5.8）：`://` 与 `@` 之间的凭据段换成 `***`，
/// host/库名保留——排障要知道连的是哪个库，但日志/HTTP 响应里不该有密码。
/// 非 URL 形态原样返回（裸密码无法可靠识别，不误伤普通文本）。
///
/// 凭据段里允许出现 `/`（`jdbc:mysql://user:p/ass@host:3306/db` 的密码是 `p/ass`）：
/// 不能见 `/` 就停，否则密码原样泄漏。做法——从 `://` 起扫到分隔符（空白/引号/
/// 逗号/尖括号/括号）为止，取区间内**最后一个** `@` 作为凭据终止符（密码本身也可能
/// 含 `@`，取最后一个才能把整段密码吃进 `***`）；且仅当 `@` 前的段含 `:`（user:password
/// 形态）才判为凭据——否则 `a://b/c@d` 这类「路径先于 @」会被误脱敏。非 URL 形态原样返回。
///
/// **与 `oj_plugin_ffi::strings::redact_text` / `redact_url` 的刻意差异**（未下沉共享，勿合并）：
/// - 要求 `@` 前含 `:`（只脱 `user:pass@` 形态），不脱 `scheme://token@host` 这类
///   「无冒号凭据」——JDBC 错误文案里 `file://path@v` 等更常见，宁可漏脱也不误伤 host/路径；
///   宿主 `redact_text` 对所有 `@` 一律遮蔽（更保守，用于 DSN/日志整行）。
/// - 终止符集合更宽，含 `,<>()`（JDBC 异常文案常把 URL 包在括号/尖括号/逗号列表里）
///   且**不在 `/` 停**（密码可含 `/`，见上）；
/// - 不校验 scheme 字符集；宿主 `redact_text` 要求 `://` 前紧邻 scheme 字符
///   （非 ASCII/空格紧贴 `://` 的段不脱，避免把 `echo a://b` 之类误当 URL）。
///   二者都全程扫描多条 `://`，区别在 `@`/`:` 与终止符判定。
///   两边的语义各自有测试钉死（本文件 `redact_*` 用例 + `oj-plugin-ffi::strings` 单测）。
pub fn redact(msg: &str) -> String {
    // 全程扫描不提前返回：同一行可能回显多个连接串（如「主库 X 失败回退 Y」），
    // 只脱第一个会让第二个的凭据原样泄漏。
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(rel) = rest.find("://") {
        let seg = rel + 3;
        let bytes = rest.as_bytes();
        // 终止于分隔符（URL 边界）；不可见 '/' 即停——那正是本修复的要点。
        let mut end = seg;
        while let Some(b) = bytes.get(end) {
            if matches!(
                b,
                b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b',' | b'<' | b'>' | b'(' | b')'
            ) {
                break;
            }
            end += 1;
        }
        let at = bytes[seg..end]
            .iter()
            .rposition(|&b| b == b'@')
            .map(|p| seg + p);
        // 仅 user:password 形态才算凭据：无 `:` 时 `a://b/c@d` 是路径先于 @，
        // 误脱敏会破坏 host/路径（且无密码可藏）。
        if let Some(at) = at.filter(|&at| bytes[seg..at].contains(&b':')) {
            out.push_str(&rest[..rel]);
            out.push_str("://***@");
            rest = &rest[at + 1..];
        } else {
            out.push_str(&rest[..seg]);
            rest = &rest[seg..];
        }
    }
    out.push_str(rest);
    out
}
