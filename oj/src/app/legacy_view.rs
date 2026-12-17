#![allow(clippy::needless_borrow)]

use only_js::config::{self, Config};

/// v0.1.20 通配语义收紧的**迁移**提示——**只针对 `auth.anonymous_paths`**（v0.1.23 起按
/// 影响面判定，不再「凡尾 `/*` 即告警」）。
///
/// **为什么只有 auth**：v0.1.20 的收紧只发生在 oj-auth——插件侧旧实现是
/// `strip_suffix("/*")` 加 `starts_with` 再加 `len > prefix.len()`（即尾 `*` = 任意深度）；
/// **租户侧自引入起就是严格一层**：`git show v0.1.19:server/src/lib.rs` 的 `path_matches`
/// 即 `!rest[1..].contains('/')`，且 v0.1.19 的租户豁免（同文件 `:364`）走的就是它。
/// 对 tenant 条目说「收紧收回了面」是伪前提（v0.1.20 CHANGELOG 兼容性条目把两条列表并列，
/// 措辞不精确，v0.1.23 已订正）。
///
/// 两个条件**同时成立**才告警：
/// 1. 条目是**旧式前缀形态**——只有尾段那一个 `*`，其余段全是字面量（`is_legacy_prefix_shape`）。
///    旧 oj-auth 实现只对「字面前缀 + 尾 `*`」生效；含中段 `*` 的结构条目（`/public/anchor/*/issues/*`）
///    在当时**匹配不上任何真实请求**（前缀里带字面 `*`），只能是 v0.1.20 四形态语义下刻意
///    写出的，对它们提「改 `**`」是错的。
/// 2. 该条目**确实丢了面**——存在一条已注册路由可达「head + ≥2 段」的路径（`tail_entry_loses_coverage`）。
///    这正是「旧任意深度」比「严格一层」多的部分；`**` 额外多出的零层（裸 head）在旧语义下
///    也没覆盖，不算丢面（不为此告警）。
///
/// 只按「已注册路由」判是充分的：静态托管与 `/blob` 都在鉴权前直接返回，不经
/// `anonymous_paths`（`server/src/lib.rs`，两处各留互指注释）——匿名路径只对注册路由有效。
/// 条目带 `one_layer: true`（`config::AnonPath::Detailed`）时永不告警，留给「明知影响面仍
/// 要严格一层」的人工确认。
///
/// `routes` = 路由表 pattern 的去 base 视图（`{param}` 段已归一为 `*`，见 `anon_view_of_route`）。
pub(super) fn warn_legacy_tail_wildcards(cfg: &Config, routes: &[String]) {
    for (what, legacy) in migration_warn_entries(cfg, routes) {
        eprintln!(
            "warn: {what} 的 {} 条尾 \"/*\" 条目 {legacy:?}：改写为 \"…/**\" 会多命中\
             已注册路由（自 v0.1.20 起尾 \"/*\" 已是严格一层）；需要多层就改 \"…/**\"，\
             确属「有意一层」则写 `{{ path: …, one_layer: true }}` 消音",
            legacy.len()
        );
    }
}

/// 迁移 WARN 的点名清单：(what, entries)。**只有 `auth.anonymous_paths` 参与**——v0.1.20 的
/// 收紧只发生在 oj-auth 侧（见 `warn_legacy_tail_wildcards` 的文档），租户侧自引入起即为
/// 严格一层，对它提「收紧收回了面」是伪前提。抽成纯函数是为了让「哪些列表参与」可被单测钉住
/// （而不是把过滤链抄进测试里）。
pub(super) fn migration_warn_entries<'a>(
    cfg: &'a Config,
    routes: &[String],
) -> Vec<(&'static str, Vec<&'a str>)> {
    let Some(a) = &cfg.auth else {
        return Vec::new();
    };
    let legacy = legacy_entries(&a.anonymous_paths, routes);
    if legacy.is_empty() {
        Vec::new()
    } else {
        vec![("auth.anonymous_paths", legacy)]
    }
}

/// 迁移 WARN 的点名清单（纯函数，便于单测）：`one_layer` 确认过的、非旧前缀形态的、
/// 以及没丢面的条目都被滤掉。
pub(super) fn legacy_entries<'a>(list: &'a [config::AnonPath], routes: &[String]) -> Vec<&'a str> {
    list.iter()
        .filter(|p| !p.one_layer())
        .map(config::AnonPath::path)
        .filter(|p| tail_entry_loses_coverage(p, routes))
        .collect()
}

/// 旧前缀条目是否「丢了面」：**旧式前缀形态**（`is_legacy_prefix_shape`）且存在任一条已注册
/// 路由的可达路径是「head + ≥2 段」（head = 去掉尾 `/*` 的部分）。非尾 `/*` 恒为假。
pub(super) fn tail_entry_loses_coverage(entry: &str, routes: &[String]) -> bool {
    if !is_legacy_prefix_shape(entry) {
        return false;
    }
    let Some(head) = entry.strip_suffix("/*") else {
        return false;
    };
    let head = split_segments(head);
    routes
        .iter()
        .any(|r| view_reaches_beyond_one_layer(&split_segments(r), &head))
}

/// 路由视图能否产出「以 `head` 为前缀、且比 `head` 深 ≥2 段」的路径。
///
/// 视图段语义（`anon_view_of_route` 归一后）：字面段 / `*`（任意一段）/ `**`（任意多段，含零段）。
/// 递归回溯消费 `head`：`**` 既可吃零段（视图前进）也可吃一段（`head` 前进，`**` 保留）。
pub(super) fn view_reaches_beyond_one_layer(view: &[&str], head: &[&str]) -> bool {
    let Some((&h, rest_head)) = head.split_first() else {
        return view_can_produce_at_least_two(view);
    };
    match view.split_first() {
        None => false,
        Some((&"**", rest)) => {
            view_reaches_beyond_one_layer(rest, head)
                || view_reaches_beyond_one_layer(view, rest_head)
        }
        Some((&"*", rest)) => view_reaches_beyond_one_layer(rest, rest_head),
        Some((v, rest)) => *v == h && view_reaches_beyond_one_layer(rest, rest_head),
    }
}

/// 视图段序列能否产出 **≥2 段** 的路径：`**` 可产出任意段数（含 2），否则段数 = 非 `**` 段数。
pub(super) fn view_can_produce_at_least_two(view: &[&str]) -> bool {
    let mut literals = 0usize;
    for s in view {
        if *s == "**" {
            return true;
        }
        literals += 1;
    }
    literals >= 2
}

/// 条目是否为「旧式前缀」形态：只有**尾段**那一个 `*`，其余段全是字面量。
///
/// 迁移 WARN 只对这种形态有意义——旧 oj-auth 实现是 `strip_suffix("/*")` + `starts_with`
/// （尾 `*` = 任意深度），而含中段 `*` 的条目在当时**匹配不上任何真实请求**（前缀里带着
/// 字面 `*`），只能诞生于 v0.1.20 的四形态语义之下，即「刻意的结构」而非「待迁移的旧前缀」
/// ——对它们提「改 `**`」是错的（`**` 会把 `…/*/issues/**` 之外的多层路径一并纳入）。
/// 实测依据：下游 config 里 `/public/anchor/*/issues/*` 这类结构条目正是这么写的。
///
/// 注：这里用**裸后缀**口径（与旧实现的 `strip_suffix("/*")` 逐字一致）——`/x/*/` 这类
/// 尾斜杠写法在旧实现下同样不进任意深度分支，故不算旧前缀（匹配层忽略空段，见
/// `validate_anon_paths` 的段级判据，两处口径差异是有意的）。
pub(super) fn is_legacy_prefix_shape(entry: &str) -> bool {
    match entry.strip_suffix("/*") {
        Some(head) => split_segments(head).iter().all(|seg| !seg.contains('*')),
        None => false,
    }
}

/// 路径 → 段（与 `serve::split_segments` 同口径：去空段，故尾斜杠与重复斜杠不影响判定）。
pub(super) fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// 路由 pattern → 匿名路径口径：剥掉 base 前缀，参数段 `{param}` / `{*rest}` 归一为
/// `*` / `**`（匿名路径按**去 base 后**的请求路径匹配，见 `serve::path_matches`）。
pub(super) fn anon_view_of_route(pattern: &str, base: &str) -> String {
    let b = base.trim_matches('/');
    let p = pattern.strip_prefix(&format!("/{b}")).unwrap_or(pattern);
    p.split('/')
        .map(
            |seg| match seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(inner) if inner.starts_with('*') => "**",
                Some(_) => "*",
                None => seg,
            },
        )
        .collect::<Vec<_>>()
        .join("/")
}
