//! 结构层静态检查（§5.1 S002–S009；S001 由 `manifest::load_modules` 承担，
//! S007 由 `migrate::load_migrations` 承担）。`oj build` 内嵌全部 S*（fail build），
//! `oj build --check` 只校验不落盘（CI 门禁）。S009 = api.ts 不可被模块内 import。
//!
//! 报错三要素（§5.1 硬性要求）：违规文件路径（+规则 ID）、原因（引用具体声明）、
//! 下一步动作（S003 附 §3-D2 场景决策表）。SQL 表名提取与运行时守卫同一实现
//! （`bridge::guard::extract_tables`，§5.3 轻量扫描口径；`/* oj:allow-table=x */` 赦免）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use only_js::bridge::import_scan::{is_local, specifier_spans};
use only_js::bridge::{Dialect, ModuleIndex, stray_manifests};

/// specifier 是否指向本项目的 api.ts 路由入口（S009 与 build 守卫共用单一判定）。
/// 只认本地 specifier（相对 + 别名，npm 裸包 `pkg/api` 不在此面）；剥 `?query` /
/// `#fragment` 尾后缀后取末段 basename，去 `.ts`/`.js` 后恰为 `api` 即命中。
/// 注意别名的前导 `#`（`#/m/api`）不可当 fragment 剥——故从下标 1 起找后缀分隔符。
pub(crate) fn is_api_import(spec: &str) -> bool {
    if !is_local(spec) {
        return false;
    }
    let cut = spec
        .char_indices()
        .skip(1)
        .find(|(_, c)| *c == '?' || *c == '#')
        .map(|(i, _)| i)
        .unwrap_or(spec.len());
    let target = spec[..cut].rsplit('/').next().unwrap_or("");
    let stem = target
        .strip_suffix(".ts")
        .or_else(|| target.strip_suffix(".js"))
        .unwrap_or(target);
    stem == "api"
}

use crate::manifest::{self, Manifest};

/// 检查 `names` 列出的模块（归属图按 src 全部模块构建，S002 只报涉及被查模块的冲突；
/// 旁目录缺 manifest.yaml 不在此报——S001 归 load_modules/既有路径）。
/// view = 跨模块版本视图（dist/manifests.yaml 锁 ∪ src 各模块 manifest，build 已构造）。
/// `index`（`--module-root`）：模块根可不在首层，`src/<name>/` 不再成立——模块根、
/// 别名目标、S008 归属一律由索引给出。None = 今日语义。
/// 返回全部违规（一次给全，不逐条 fail-fast——CI 修复体验）。
pub fn run(
    src: &Path,
    names: &[String],
    view: &BTreeMap<String, String>,
    guard: only_js::bridge::SqlGuard,
    index: Option<&ModuleIndex>,
) -> Result<(), String> {
    let mut v: Vec<String> = Vec::new();

    // 归属图：表 → 拥有模块（各模块 schema.yaml）+ manifest/schema 快照。
    let mut owner: BTreeMap<String, String> = BTreeMap::new();
    let mut schemas: BTreeMap<String, crate::schema::SchemaFile> = BTreeMap::new();
    let mut manifests: BTreeMap<String, Manifest> = BTreeMap::new();
    for (name, mdir) in scan_modules(src, index)? {
        let mf = mdir.join("manifest.yaml");
        if mf.is_file() {
            manifests.insert(name.clone(), manifest::parse_one(&mf)?);
        }
        if let Some(f) = crate::schema::SchemaFile::load(&mdir)? {
            if guard != only_js::bridge::SqlGuard::Off {
                f.validate_tenant(&name)?;
            }
            for t in f.tables.keys() {
                if let Some(prev) = owner.insert(t.clone(), name.clone())
                    && (names.contains(&prev) || names.contains(&name))
                {
                    v.push(s002(t, &prev, &name));
                }
            }
            schemas.insert(name, f);
        }
    }

    // S008（项目级）：别名锚点必须唯一——manifest.yaml 只允许出现在模块根
    // （`src/<m>/manifest.yaml`）。嵌套的会被 `#` 别名的「向上最近 manifest.yaml」
    // 规则当作锚点，静默改写整个子树的语义。
    for f in nested_manifests(src, index)? {
        v.push(format!(
            "S008: src/{f}: manifest.yaml 只能出现在模块根（src/<module>/manifest.yaml）\n  \
             原因：`#` 别名以「向上最近的 manifest.yaml」为模块根锚点，嵌套声明会改写该子树内\
             所有别名的语义（`#/m/x` 的 src 根也随之失效）\n  \
             下一步：删除该嵌套 manifest.yaml（子目录用 `src/<module>/<子目录>/…` 组织）"
        ));
    }

    // S008（项目级）：别名与 Node `package.json#imports` 共用 `#` 命名空间。项目若声明了
    // `#` 开头的 imports 键，Node/esbuild 等工具（如 L2 单测链路）会按自己的规则解析，
    // 与 oj 别名分叉 → fail-fast，避免静默走偏。
    if let Some(root) = src.parent()
        && let Ok(text) = std::fs::read_to_string(root.join("package.json"))
        && let Ok(pj) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(im) = pj.get("imports").and_then(|i| i.as_object())
        && let Some(k) = im.keys().find(|k| k.starts_with('#'))
    {
        v.push(format!(
            "S008: {}: package.json 的 imports 键 {k:?} 与 oj 导入别名（`#x` / `#/m/x`）\
             共用 `#` 命名空间\n  下一步：移除该 imports 键（路径锚定改用别名约定），\
             或把 imports 键改名以避开 `#` 前缀",
            root.join("package.json").display()
        ));
    }

    for name in names {
        // 模块根：索引下按 name 定位（目录名不参与身份）；否则 `src/<name>/`。
        let mdir = match index.and_then(|i| i.get(name)) {
            Some(e) => e.root.clone(),
            None => src.join(name),
        };
        let Some(m) = manifests.get(name) else {
            continue;
        };
        let deps = &m.deps;

        // S005：manifest.tables 与 schema.yaml 双向一致。
        let declared: BTreeSet<&str> = m.tables.iter().map(String::as_str).collect();
        let empty: BTreeSet<&str> = BTreeSet::new();
        let schema_tables = schemas.get(name).map(|f| {
            let s: BTreeSet<&str> = f.tables.keys().map(String::as_str).collect();
            s
        });
        let schema_tables = schema_tables.unwrap_or(empty);
        for t in declared.difference(&schema_tables) {
            v.push(format!(
                "S005: {name}/manifest.yaml: tables 声明 {t:?} 不在 schema.yaml\n  \
                 下一步：在 {name}/schema.yaml 补表 {t:?}，或从 manifest.tables 删除"
            ));
        }
        for t in schema_tables.difference(&declared) {
            v.push(format!(
                "S005: {name}/schema.yaml: 表 {t:?} 未列入 manifest.yaml 的 tables\n  \
                 下一步：manifest.yaml 补 tables: [{t}]（归属图以两处一致为准）"
            ));
        }

        // S010（REQ-CQ-01）：模块 jobs: 静态合法性——cron 复用 task_pool::CronExpr::parse
        // （与站点 crontab 同一解析器，杜绝正则漂移）、handler 存在且不越模块根、
        // overlap 枚举、名字是安全标识符。不声明 jobs 的工程零改动（空表直接跳过）。
        for (job, spec) in &m.jobs {
            for problem in spec.validate(job, &mdir) {
                v.push(format!(
                    "S010: {name}/manifest.yaml: {problem}\n  \
                     原因：模块 jobs 声明须静态合法；cron 与站点 crontab 共用解析器，\
                     越界/缺失 handler 会在运行期触发不可检索的丢单\n  \
                     下一步：修正该字段（cron 为 5 段、overlap ∈ skip|queue、\
                     handler 为模块内存在的 .ts/.js），或删除该 jobs 条目"
                ));
            }
        }

        // S003：模块 SQL（.ts 源码字符串 + 全部 seed 变体）引用他模块表且未声明 deps。
        // seed 按方言分文件（`seed.sql` 通用 + `seed.<tag>.sql`），每个变体都要查——
        // 只看通用件会让方言件里的跨模块引用漏网。
        let mut files: Vec<PathBuf> = collect_ts(&mdir);
        let seeds = crate::seed::scan(&mdir);
        files.extend(seeds.candidates.iter().cloned());
        for f in &files {
            let text =
                std::fs::read_to_string(f).map_err(|e| format!("read {}: {e}", f.display()))?;
            let is_sql = f.extension().is_some_and(|e| e == "sql");
            for table in sql_tables(&text, is_sql) {
                let Some(o) = owner.get(&table) else {
                    continue; // 无主表（框架表/账本）不设防，同运行时 judge 口径
                };
                if o == name || deps.contains_key(o) {
                    continue;
                }
                v.push(s003(f, name, &table, o, deps));
            }
        }

        // S008：导入别名（`#` 本模块根 / `#/` src 根）——目标必须存在；跨模块引用必须
        // 在 manifest.deps 声明。扫描器与改写器同一实现（`build_cmd::specifier_spans`），
        // 避免检查放行而构建改写不了的分叉。
        // 说明：deps 门禁只约束**别名**这一新语法，不追溯既有相对跨模块引用
        // （追溯会让既有项目升级后 build 直接失败）。
        for f in &files {
            if !f.extension().is_some_and(|e| e == "ts") {
                continue;
            }
            let text =
                std::fs::read_to_string(f).map_err(|e| format!("read {}: {e}", f.display()))?;
            let dir = f.parent().unwrap_or(&mdir).to_path_buf();

            // S009：api.ts 只许作路由入口，不可被模块内 .ts import。与此前只在
            // build_one 跑的守卫共用 is_api_import 判定（DRY 单一真源）；前移到
            // checks::run 让 `oj build --check` 与 dev 检查期即拦截。
            for (_, _, spec) in specifier_spans(&text) {
                if is_api_import(&spec) {
                    v.push(format!(
                        "S009: {}: imports {spec:?} (api.ts 是路由入口，不可被 import)\n  \
                         下一步：共享逻辑下沉至 src/<module>/api/_shared/*.ts，路由入口只导出 handler",
                        f.display()
                    ));
                }
            }

            for (_, _, spec) in specifier_spans(&text) {
                if !spec.starts_with('#') {
                    continue;
                }
                match only_js::bridge::resolve_alias(&spec, &dir, src, true, index) {
                    Err(e) => v.push(format!(
                        "S008: {}: 别名 {spec} 无法解析\n  {e}\n  \
                         下一步：改用相对路径，或修正别名目标（`#x` 相对本模块根、\
                         `#/m/x` 相对 src 根，且必须在模块内的文件里使用）",
                        f.display()
                    )),
                    Ok(file) => {
                        // 目标模块：索引下按最长前缀归属（首段在嵌套布局里是目录名，
                        // 不是模块名——取错会让 S008 报出「未声明的依赖 foo」）。
                        let target = match index.and_then(|i| i.locate(&file)) {
                            Some((t, _, _)) => Some(t.to_string()),
                            // file 来自 resolve_alias（canonical 形态），src 可能是原样
                            // CLI 路径——canonical 剥不动时按原样再试一次。
                            None => file
                                .strip_prefix(src)
                                .ok()
                                .or_else(|| {
                                    // Windows 专项：canonicalize 带 `\\?\` 前缀，须剥后
                                    // 再比（file 来自 resolve_alias，已是非 verbatim 形态）。
                                    let c = only_js::bridge::strip_verbatim(
                                        &std::fs::canonicalize(src).ok()?,
                                    );
                                    file.strip_prefix(&c).ok()
                                })
                                .and_then(|r| r.components().next())
                                .map(|c| c.as_os_str().to_string_lossy().into_owned()),
                        };
                        if let Some(t) = target
                            && t != *name
                            && !deps.contains_key(&t)
                        {
                            let hint = if deps.is_empty() {
                                String::new()
                            } else {
                                let mut ks: Vec<&str> = deps.keys().map(String::as_str).collect();
                                ks.sort_unstable();
                                format!("（现有 deps 只含：{}）", ks.join(", "))
                            };
                            v.push(format!(
                                "S008: {}: 别名 {spec} 跨模块引用 {t:?}，模块 {name:?} 未声明依赖{hint}\n  \
                                 下一步：manifest.yaml 补 deps: {{ {t}: \"^<版本>\" }}，\
                                 或把共享代码放进本模块（`#x` 即可，无需声明）",
                                f.display()
                            ));
                        }
                    }
                }
            }
        }

        // S004：deps 版本范围被 view 满足。
        for (dep, range) in &m.deps {
            match view.get(dep).map(|v| semver::Version::parse(v)) {
                None => v.push(format!(
                    "S004: {name}/manifest.yaml: deps.{dep}:{range:?} 无满足版本\
                     （{dep} 不在 dist/manifests.yaml）\n  下一步：先 oj build {dep}"
                )),
                Some(Err(bad)) => v.push(format!(
                    "S004: {name}/manifest.yaml: deps.{dep} 目标版本不可解析（{bad}）\n  \
                     下一步：{dep}/manifest.yaml 的 version 须为 semver（如 0.1.0）"
                )),
                Some(Ok(vv)) => {
                    let want = semver::VersionReq::parse(range).map_err(|e| {
                        format!(
                            "S004: {name}/manifest.yaml: deps.{dep} 版本范围 {range:?} 非法：{e}\n  \
                             下一步：用 semver 范围（如 ^0.1.0）"
                        )
                    })?;
                    if !want.matches(&vv) {
                        v.push(format!(
                            "S004: {name}/manifest.yaml: deps.{dep}:{range} 无满足版本\
                             （dist 锁 {dep}={vv}）\n  下一步：调整 range 或升级 {dep}"
                        ));
                    }
                }
            }
        }

        // S006：seed 禁 DDL / 禁非幂等 INSERT / 只碰本模块表与 deps 模块表。
        // 逐变体检查（通用件 + 各方言件），报错点名真实文件；幂等判据按该文件的方言放宽
        // （mysql 件可写原生 `INSERT IGNORE`，通用件写它是语法错，不放行）。
        for seed in &seeds.candidates {
            let dialect = crate::seed::seed_dialect_of(seed);
            let text = std::fs::read_to_string(seed)
                .map_err(|e| format!("read {}: {e}", seed.display()))?;
            for stmt in text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                let head = lead_word(stmt);
                if matches!(
                    head.as_str(),
                    "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" | "GRANT" | "COMMENT"
                ) {
                    v.push(format!(
                        "S006: {}：seed 含 DDL（{head} …）\n  \
                         下一步：结构演进写 migrations/NNNN__desc.sql 或 schema.yaml 声明",
                        seed.display()
                    ));
                }
                if head == "INSERT" && !insert_is_idempotent_in(stmt, dialect) {
                    v.push(format!(
                        "S006: {}：seed 含非幂等 INSERT（seed 随启动重放）\n  \
                         下一步：改 INSERT OR IGNORE / INSERT IGNORE / ON CONFLICT DO UPDATE / OR REPLACE",
                        seed.display()
                    ));
                }
            }
            for table in sql_tables(&text, true) {
                if let Some(o) = owner.get(&table)
                    && o != name
                    && !deps.contains_key(o)
                {
                    v.push(format!(
                        "S006: {}：seed 写入他模块表 {table:?}（属于 {o}）\n  \
                         下一步：种子数据移到 {o} 模块（归属模块自持种子）",
                        seed.display()
                    ));
                }
            }
        }

        // S006：方言文件名标签写错（如 `seed.postgres.sql`——框架方言名正是 postgres，
        // 文件名标签却是 pg）→ 既不在候选里、也不会被执行，必须报错而不是静默。
        for (tag, p) in &seeds.misnamed {
            let why = if tag.is_empty() {
                "seed 文件名大小写不符（只认全小写 seed.sql）".to_string()
            } else {
                format!("seed 文件名的方言标签 {tag:?} 未知（只认 sqlite / mysql / pg，全小写）")
            };
            let hint = if tag.eq_ignore_ascii_case("postgres") {
                "seed.pg.sql".to_string()
            } else if tag.is_empty() {
                crate::seed::SEED_GENERIC.to_string()
            } else {
                format!("seed.{tag}.sql")
            };
            v.push(format!(
                "S006: {}：{why}\n  下一步：改名 {hint}，或并入通用 seed.sql",
                p.display()
            ));
        }
    }

    if v.is_empty() {
        Ok(())
    } else {
        Err(v.join("\n"))
    }
}

/// src 首层子目录扫描（宽容版 discover：缺 manifest.yaml 的目录跳过而非报错——
/// S001 属 load_modules/既有构建路径；YAML 解析错仍传播）。
/// `index` 覆盖 `src` 时改按索引（模块根可不在首层）。
fn scan_modules(src: &Path, index: Option<&ModuleIndex>) -> Result<Vec<(String, PathBuf)>, String> {
    if let Some(idx) = crate::manifest::covers(index, src) {
        return Ok(idx
            .modules
            .iter()
            .map(|(n, e)| (n.clone(), e.root.clone()))
            .collect());
    }
    let rd = std::fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.push((e.file_name().to_string_lossy().into_owned(), p));
        }
    }
    out.sort();
    Ok(out)
}

fn s002(table: &str, a: &str, b: &str) -> String {
    format!(
        "S002: 表 {table:?} 被多个模块声明（{a} 与 {b}）——归属图必须单射\n  \
         下一步：保留一处 schema.yaml 声明，另一方改为 deps 引用或上收 _platform"
    )
}

/// S003 文案附 §3-D2 场景决策表（spec 硬性要求）。
fn s003(
    f: &Path,
    module: &str,
    table: &str,
    owner: &str,
    deps: &std::collections::HashMap<String, String>,
) -> String {
    let hint = if deps.is_empty() {
        String::new()
    } else {
        let mut ks: Vec<&str> = deps.keys().map(String::as_str).collect();
        ks.sort_unstable();
        format!("（现有 deps 只含：{}）", ks.join(", "))
    };
    format!(
        "S003: {}: SQL 引用他模块表 {table:?}（属于 {owner}），模块 {module:?} 未声明依赖{hint}\n  \
         机制选择：取单条强一致=契约调用；列表/JOIN=读模型（bus 订阅+冗余表）；\
         同库只读=deps 声明+只读视图；框架共有表=上收 _platform\n  \
         下一步：manifest.yaml 补 deps: {{ {owner}: \"^<版本>\" }}，或赦免注释 /* oj:allow-table={table} */",
        f.display()
    )
}

/// 模块内全部 .ts 相对路径（S003/S008 扫描面；fixtures/ 与 node_modules/ 不在产物面）。
fn collect_ts(mdir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![mdir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                // node_modules 与运行期口径一致地排除：运行期不对 node_modules 内的文件
                // 启用别名语义，检查若扫进去会比运行时更严（第三方包源码里出现 `#x` →
                // 误报 S008 让构建失败）。
                if e.file_name() != "fixtures" && e.file_name() != "node_modules" {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|e| e == "ts") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// 模块子树内**非模块根**的 manifest.yaml（相对 src 的路径，确定性排序）。
/// 模块根 = `src/<m>/manifest.yaml`；其下再出现 manifest.yaml 会让 `#` 别名的锚点
/// （「向上最近的 manifest.yaml」）指向该嵌套目录 → 子树内所有别名的语义被静默改写，
/// 且 src 根锚点（`#/m/x`）随之失效。这是锚点唯一性的硬前提，故 fail-fast。
///
/// 索引下模块根可不在首层（发现乙）：判据改为「base 下含 `manifest.yaml` 但**不在
/// 索引 roots 集合内**的目录」——否则 `src/foo/api/manifest.yaml` 会被当成嵌套，
/// 带 `--module-root` 的构建直接 S008 硬失败。
fn nested_manifests(src: &Path, index: Option<&ModuleIndex>) -> Result<Vec<String>, String> {
    if let Some(idx) = crate::manifest::covers(index, src) {
        return Ok(stray_manifests(idx));
    }
    let mut out = Vec::new();
    for (_, mdir) in scan_modules(src, None)? {
        let mut stack = vec![mdir.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if e.file_name() != "node_modules" {
                        stack.push(p);
                    }
                } else if e.file_name() == "manifest.yaml" && d != mdir {
                    out.push(
                        p.strip_prefix(src)
                            .unwrap_or(&p)
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// 语句首词（大小写归一）：取 [`code_tokens`] 的首个关键字 token。S006 与
/// fixtures 门禁共用同一口径。
///
/// 根因修复（v0.1.125）：旧实现逐行找「首个不以 `--` / `/*` 起头的行」，
/// 于是 `/*x*/ DROP TABLE t` 整行以 `/*` 起头被略过 → DDL / 非幂等 INSERT
/// 双绕过（`find` 返回 None → 空首词）。改用统一词法器剥注释/字符串后取首词，
/// 与幂等判据 [`insert_is_idempotent_in`] 及新运行期门禁 [`seed_stmt_allowed`]
/// 同源，一举堵住绕过且让 S006 / fixtures 一并受益；准入口径不变（正常语句
/// 仍返回同一首词）。
pub(crate) fn lead_word(stmt: &str) -> String {
    code_tokens(stmt).into_iter().next().unwrap_or_default()
}

/// INSERT 幂等判据（S006 seed 与 `load_fixtures` 门禁共用同一口径）：两者都随启动/
/// 重复灌放，必须可重放。
///
/// 不传方言 = 保守口径（只认跨方言/多方言通用的四种形态）：
/// `OR IGNORE` / `OR REPLACE`（sqlite 惯用法，引擎会按方言改写）、`ON CONFLICT`（pg/sqlite）、
/// `ON DUPLICATE KEY`（mysql）。
pub(crate) fn insert_is_idempotent(stmt: &str) -> bool {
    insert_is_idempotent_in(stmt, None)
}

/// 同上，但按**该文件实际要跑的方言**收敛：方言件写错方言的幂等形态（mysql 件写
/// `ON CONFLICT`、pg 件写 `ON DUPLICATE KEY`、非 sqlite 件写 `OR REPLACE`）会放行到
/// 起服才 1064——静态门禁应当早报。
/// `OR IGNORE` 任何方言都收：`translate_insert` 会按目标方言改写成 `INSERT IGNORE` /
/// `ON CONFLICT DO NOTHING`。
pub(crate) fn insert_is_idempotent_in(stmt: &str, dialect: Option<Dialect>) -> bool {
    let t = code_tokens(stmt);
    let has = |seq: &[&str]| t.len() >= seq.len() && t.windows(seq.len()).any(|w| w == seq);
    let or_ignore = has(&["OR", "IGNORE"]);
    let or_replace = has(&["OR", "REPLACE"]);
    let on_conflict = has(&["ON", "CONFLICT"]);
    let on_duplicate = has(&["ON", "DUPLICATE", "KEY"]);
    let insert_ignore = has(&["INSERT", "IGNORE"]);
    match dialect {
        // 通用件：维持既有口径（不新收紧，避免既有工程由绿变红）。
        None => or_ignore || or_replace || on_conflict || on_duplicate,
        Some(Dialect::Sqlite) => or_ignore || or_replace || on_conflict,
        Some(Dialect::MySql) => or_ignore || insert_ignore || on_duplicate,
        Some(Dialect::Postgres) => or_ignore || on_conflict,
    }
}

/// `oj migrate --with-seed` 的**运行期 fail-closed 门禁**（spec 2026-11-07 §6）。
///
/// 只放行**幂等 INSERT**，其余语句类型一律拒。执行对象可能是安装器刚解包的第三方
/// `.tgz` 内的 seed，未必过 `oj check` S006（构建期静态、按文件方言、仅拦 7 个 DDL
/// 词 + 非幂等 INSERT），故此处按**目标库方言** `Some(d)` 收敛、首词用 [`code_tokens`]
/// 取（已剥注释/字符串，堵住 `/*x*/ DROP` 绕过）。定位是 opt-in 新入口的纵深防御，
/// 非对抗已签名恶意包的完整沙箱；写他模块表 / 单 DSN 全库权限属剩余风险（设计 §12 登记）。
///
/// 与 S006 有意不对称：冷启动 `replay_all` 逐字不变、不加门禁（部署方自持工程，
/// 依赖构建期过 `oj check`）；本门禁只装在新旗标这条信任边界不同的入口上。
pub(crate) fn seed_stmt_allowed(stmt: &str, dialect: Dialect) -> Result<(), String> {
    let toks = code_tokens(stmt);
    let Some(head) = toks.first().map(String::as_str) else {
        // 纯注释 / 空 chunk：无可执行的词，放行（`split_statements` 已滤空串）。
        return Ok(());
    };
    if head != "INSERT" {
        return Err(format!(
            "语句类型 {head:?} 不在白名单（--with-seed 只放行幂等 INSERT，\
             禁 DDL / UPDATE / DELETE / REPLACE / PRAGMA / ATTACH / 事务控制等）"
        ));
    }
    // INSERT … SELECT 会读他表（运行期无模块归属图），即便带幂等前缀也拒（§6.1）。
    if toks.iter().any(|t| t == "SELECT") {
        return Err("INSERT … SELECT 不允许（--with-seed 不接受子查询 / 跨表读取）".to_string());
    }
    if !insert_is_idempotent_in(stmt, Some(dialect)) {
        return Err(format!(
            "非幂等 INSERT（{} 方言）：--with-seed 可重复执行，须幂等写法 \
             （INSERT OR IGNORE / INSERT IGNORE / ON CONFLICT / ON DUPLICATE KEY / OR REPLACE）",
            dialect.as_str()
        ));
    }
    Ok(())
}

/// SQL 关键字 token（大写）：剥 `--` 行注释、`/* */` 块注释与 `'…'` 字符串字面量，
/// 只留标识符/数字。幂等判据按 token 相邻匹配，避免「注释里提到 INSERT IGNORE」
/// 「字符串值里出现 ON CONFLICT」这类误判。`pub(crate)`：新入口的运行期门禁
/// （[`seed_stmt_allowed`]）与 S006 / fixtures 共用这一份词法结果。
pub(crate) fn code_tokens(sql: &str) -> Vec<String> {
    fn flush(out: &mut Vec<String>, cur: &mut String) {
        if !cur.is_empty() {
            out.push(std::mem::take(cur));
        }
    }
    /// 跳过 `q` 包裹的字面量（`""` / `''` 为转义）；未闭合则吃到结尾。
    fn skip_quoted(b: &[u8], mut i: usize, q: u8) -> usize {
        i += 1;
        while i < b.len() {
            if b[i] == q {
                if b.get(i + 1) == Some(&q) {
                    i += 2;
                    continue;
                }
                return i + 1;
            }
            i += 1;
        }
        i
    }
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                flush(&mut out, &mut cur);
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                flush(&mut out, &mut cur);
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            // 单引号字符串；双引号在 mysql 默认模式下也是字符串（pg/sqlite 是标识符）——
            // 两种解释下内容都不是可供匹配的关键字，统一跳过。
            q @ (b'\'' | b'"') => {
                flush(&mut out, &mut cur);
                i = skip_quoted(b, i, q);
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' => {
                cur.push(c.to_ascii_uppercase() as char);
                i += 1;
            }
            _ => {
                flush(&mut out, &mut cur);
                i += 1;
            }
        }
    }
    flush(&mut out, &mut cur);
    out
}

/// SQL 表名提取（口径统一 guard::extract_tables）。.ts 源码先抠 JS 字符串/
/// 模板串内容（词法器对纯 SQL 跳字符串字面量，对源码恰要取串内 SQL——两口径）。
/// 含 `oj:allow-table=` 的串按名单赦免（§5.3 误报逃生门）。
fn sql_tables(text: &str, is_sql: bool) -> Vec<String> {
    if is_sql {
        return filter_allowed(&only_js::bridge::guard::extract_tables(text), text);
    }
    let mut out = Vec::new();
    for s in js_strings(text) {
        let tables = only_js::bridge::guard::extract_tables(&s);
        out.extend(filter_allowed(&tables, &s));
    }
    out
}

/// `oj:allow-table=a,b` 赦免名单（注释写在 SQL 内，即文本本身）。
fn filter_allowed(tables: &[String], text: &str) -> Vec<String> {
    let Some(i) = text.find("oj:allow-table=") else {
        return tables.to_vec();
    };
    let list: &str = text[i + "oj:allow-table=".len()..]
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ','))
        .next()
        .unwrap_or("");
    let allow: BTreeSet<&str> = list.split(',').map(str::trim).collect();
    tables
        .iter()
        .filter(|t| !allow.contains(t.as_str()))
        .cloned()
        .collect()
}

/// 抠 JS 字符串/模板串内容（'…' "…" `…`，`\` 转义；模板串 ${} 内嵌表达式原样保留，
/// 表名提取 best-effort 多抓不漏抓）。
fn js_strings(src: &str) -> Vec<String> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                let start = i + 1;
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                    } else if b[i] == q {
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push(src[start..i.min(b.len())].to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

#[cfg(test)]
#[path = "checks_tests.rs"]
mod tests;
