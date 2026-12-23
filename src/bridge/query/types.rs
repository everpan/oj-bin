use deno_error::JsErrorBox;
use sea_query::{Alias, SelectStatement};
use serde::Deserialize;
use serde_json::Value;

use super::super::db::Dialect;
use super::super::registry::SchemaRegistry;

/// 过滤操作符（类型化枚举，拒绝未知 `$op`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Op {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    #[serde(rename = "in")]
    In,
    Like,
    IsNull,
    /// v0.1.81：语义化模糊 op —— pattern 由值派生，值里的 `%` / `_` 是**字面量**。
    Contains,
    StartsWith,
    EndsWith,
}

/// 单条过滤条件（列名 + 操作符 + 值；subquery 见 Phase 8——值/子查询互斥在编译期报）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cond {
    pub(super) field: String,
    pub(super) op: Op,
    #[serde(default)]
    pub(super) value: Option<Value>,
    #[serde(default)]
    /// LIKE 的 ESCAPE 转义符（单个字符，缺省 `\`）。只影响 `like` 与语义化模糊 op。
    pub(super) escape: Option<String>,
    #[serde(default)]
    pub(super) subquery: Option<Box<QueryReq>>,
}

/// 嵌套条件树（对齐 xorm And/Or/Not）。不用 untagged（serde 在 untagged 内
/// deny_unknown_fields 不生效，{field,op,value,or:[...]} 会被静默降级为 Leaf）——
/// 手写 Deserialize 按键唯一分发，多余键显式报错。
#[derive(Debug, Clone)]
pub(super) enum CondTree {
    Leaf(Cond),
    And(Vec<CondTree>),
    Or(Vec<CondTree>),
    Not(Box<CondTree>),
    /// EXISTS (SELECT ...)——嵌套 select，层数由 REQ_NEST_MAX 管。
    Exists(Box<QueryReq>),
}

impl<'de> Deserialize<'de> for CondTree {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        let m = serde_json::Map::<String, Value>::deserialize(d)?;
        let groups: Vec<&str> = ["and", "or", "not"]
            .into_iter()
            .filter(|k| m.contains_key(*k))
            .collect();
        if !groups.is_empty() {
            let extra: Vec<&String> = m.keys().filter(|k| !groups.contains(&k.as_str())).collect();
            if groups.len() != 1 || !extra.is_empty() {
                return Err(Error::custom(format!(
                    "condition group takes exactly one of and/or/not, unknown keys {extra:?}"
                )));
            }
            let parse_vec = |v: &Value| -> Result<Vec<CondTree>, D::Error> {
                let xs = Vec::<CondTree>::deserialize(v.clone()).map_err(Error::custom)?;
                if xs.is_empty() {
                    return Err(Error::custom("empty condition group"));
                }
                Ok(xs)
            };
            return match groups[0] {
                "and" => Ok(CondTree::And(parse_vec(&m["and"])?)),
                "or" => Ok(CondTree::Or(parse_vec(&m["or"])?)),
                _ => Ok(CondTree::Not(Box::new(
                    CondTree::deserialize(m["not"].clone()).map_err(Error::custom)?,
                ))),
            };
        }
        if m.contains_key("exists") {
            if m.len() != 1 {
                return Err(Error::custom("exists takes no other keys"));
            }
            return Ok(CondTree::Exists(Box::new(
                QueryReq::deserialize(m["exists"].clone()).map_err(Error::custom)?,
            )));
        }
        let leaf = Cond::deserialize(Value::Object(m)).map_err(Error::custom)?;
        Ok(CondTree::Leaf(leaf))
    }
}

/// 排序项。
#[derive(Debug, Clone, Deserialize)]
pub(super) struct OrderBy {
    pub(super) field: String,
    #[serde(default)]
    pub(super) dir: Option<String>,
}

/// 表引用：`name` 是 registry 真名（归属守卫 / 租户判定 / 列类型查询一律用它），
/// `alias` 是 SQL 侧别名（渲染 FROM / JOIN / 限定列前缀一律用 `sql_name()`）。
///
/// 二者**必须分开**：别名曾与真名混在同一个 `String` 里，导致
/// `guard::check_table("t as u")` 查不到归属 → `owner_of` 返回 None → 守卫静默放行，
/// 以及 `scoped("t as u")` → `reg.get` 为 None → **租户条件完全不注入**。
/// 类型化后入口只解析一次，此后两个用途在类型上就分开了（v0.1.81）。
#[derive(Debug, Clone)]
pub(super) struct TableRef {
    pub(super) name: String,
    pub(super) alias: Option<String>,
}

impl TableRef {
    /// SQL 侧表标识：有别名则用别名（FROM 已渲染成 `t AS u`），否则用真名。
    pub(super) fn sql_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

/// FROM：有别名渲染 `t AS u`，否则逐字节保持现状（v0.1.81）。
pub(super) fn from_or_as(q: &mut SelectStatement, t: &TableRef) {
    match &t.alias {
        Some(a) => {
            q.from_as(Alias::new(&t.name), Alias::new(a));
        }
        None => {
            q.from(Alias::new(&t.name));
        }
    }
}

/// JOIN：与 `from_or_as` 同形（别名可缺席），ON 子句原样带入。
pub(super) fn join_or_as(
    q: &mut SelectStatement,
    kind: sea_query::JoinType,
    t: &TableRef,
    on: sea_query::Condition,
) {
    match &t.alias {
        Some(a) => {
            q.join_as(kind, Alias::new(&t.name), Alias::new(a), on);
        }
        None => {
            q.join(kind, Alias::new(&t.name), on);
        }
    }
}

impl<'de> Deserialize<'de> for TableRef {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        match Value::deserialize(d)? {
            Value::String(s) => {
                let (name, alias) = split_table_alias(&s);
                if let Some(a) = &alias {
                    // 与 lit/agg/case/window/CTE 的别名同一道门（空串/怪形直达
                    // SQL 渲染只会换回一句看不懂的 DB 报错，v0.1.83）。
                    check_alias(a).map_err(|e| Error::custom(e.to_string()))?;
                }
                Ok(TableRef { name, alias })
            }
            Value::Object(mut m) => {
                let name = m
                    .remove("name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| Error::custom("table object needs string 'name'"))?;
                let alias = m.remove("as").and_then(|v| v.as_str().map(str::to_string));
                if let Some(a) = &alias {
                    check_alias(a).map_err(|e| Error::custom(e.to_string()))?;
                }
                if !m.is_empty() {
                    let keys: Vec<&String> = m.keys().collect();
                    return Err(Error::custom(format!(
                        "table object takes only name/as, unknown keys {keys:?}"
                    )));
                }
                Ok(TableRef { name, alias })
            }
            _ => Err(Error::custom(
                "table must be a string or an object {name, as?}",
            )),
        }
    }
}

/// `"t as u"` → `("t", Some("u"))`。
/// **只认「空格 as 空格」单一形态**——表名里含 "as" 子串（如 `cast_as`）不会被误切，
/// 且形态唯一可避免因 `as`/`AS`/多空格产生的解析分歧。
pub(super) fn split_table_alias(s: &str) -> (String, Option<String>) {
    match s.split_once(" as ") {
        Some((t, a)) if !t.is_empty() && !a.is_empty() => (t.to_string(), Some(a.to_string())),
        _ => (s.to_string(), None),
    }
}

/// join 种类（right 不做：sqlite 旧版本不支持且无用例）。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum JoinKind {
    #[default]
    Inner,
    Left,
}

/// join 的 on 条件，两种形态互斥（v0.1.81 起支持「列 op 值」）：
/// - `Cols`：列对列等值 `{left, right}`，**不许带 op**。
/// - `Val`：列对值 `{left, op, value}`，op 只收比较类（见 `Op::class`）。
///
/// 手写 Deserialize 而非 untagged：untagged 下 `deny_unknown_fields` 不生效，
/// `{left, right, op}` 这种自以为能写 op 的形态会被**静默降级**成列对列（旧实现
/// 正是靠 derive + deny_unknown_fields 挡住的，改枚举不能把这个保障丢掉）。
#[derive(Debug, Clone)]
pub(super) enum OnPair {
    Cols { left: String, right: String },
    Val { left: String, op: Op, value: Value },
}

impl<'de> Deserialize<'de> for OnPair {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        let m = serde_json::Map::<String, Value>::deserialize(d)?;
        let left = m
            .get("left")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::custom("join on needs string 'left'"))?
            .to_string();
        let extra = |keep: &[&str]| -> Vec<&String> {
            m.keys().filter(|k| !keep.contains(&k.as_str())).collect()
        };
        if let Some(right) = m.get("right") {
            // `{left, right, op}` 是自以为能写 op 的形态：两种 on 形态互斥，
            // 宁可报错也不猜（否则 op 被静默丢弃，`col = col` 多捞出数据）。
            if m.contains_key("op") {
                return Err(Error::custom(format!(
                    "join on '{left}' takes either right or op/value, not both"
                )));
            }
            let unknown = extra(&["left", "right"]);
            if !unknown.is_empty() {
                return Err(Error::custom(format!(
                    "join on '{left}' takes only right, unknown keys {unknown:?}"
                )));
            }
            let right = right
                .as_str()
                .ok_or_else(|| Error::custom("join on needs string 'right'"))?;
            return Ok(OnPair::Cols {
                left,
                right: right.to_string(),
            });
        }
        let op_v = m
            .get("op")
            .ok_or_else(|| Error::custom(format!("join on '{left}' needs op and value")))?;
        let op = Op::deserialize(op_v.clone()).map_err(Error::custom)?;
        // 只收比较类 op（`col <op> <value>`）：pattern 类（contains 等）在 ON 里
        // 无用例，nullary 类（isnull）无值、与「列 = 值」形态冲突。
        // 挡在**解析期**而不是渲染期——fromJSON 是权威入口，挡晚了就是两套判定。
        if op.class() != OpClass::Compare {
            return Err(Error::custom(format!(
                "join on '{left}' does not support op '{}'",
                op.name()
            )));
        }
        let value = m
            .get("value")
            .ok_or_else(|| Error::custom(format!("join on '{left}' needs value")))?
            .clone();
        let unknown = extra(&["left", "op", "value"]);
        if !unknown.is_empty() {
            return Err(Error::custom(format!(
                "join on '{left}' takes only op/value, unknown keys {unknown:?}"
            )));
        }
        Ok(OnPair::Val { left, op, value })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Join {
    pub(super) table: TableRef,
    #[serde(default)]
    pub(super) kind: JoinKind,
    pub(super) on: Vec<OnPair>,
    /// 多租户防护注入（apply_tenant 无条件覆盖——fromJSON 喂入的 JS 预设值不可信；
    /// build_select_stmt 消费）。
    /// 进 ON 子句而非 WHERE——LEFT JOIN 注入 WHERE 会静默变 INNER JOIN（评审 P2-9）。
    /// 类型是 `Value`（v0.1.24）：列类型为数值时注入的就是数值/大整数标记。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tenant_id: Option<Value>,
}

/// 查询动词（serde default = select，旧线格式零迁移）。
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Verb {
    #[default]
    Select,
    Insert,
    Update,
    Delete,
}

/// 聚合函数（类型化枚举，非自由字符串——红线）。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum AggFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// 聚合列参数（deny_unknown_fields 拒绝多余键）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AggSpec {
    #[serde(rename = "fn")]
    pub(super) r#fn: AggFn,
    #[serde(default)]
    pub(super) field: Option<String>,
    #[serde(rename = "as", default)]
    pub(super) r#as: Option<String>,
    /// count(distinct col)（v0.1.82）：仅 count 消费；其余聚合带此键显式拒绝。
    #[serde(default)]
    pub(super) distinct: bool,
}

/// 字面量列 `{lit: <value>, as: <alias>}`（v0.1.81）：给结果集补一列常量，
/// 例如 `select([{lit:"svc", as:"scope"}])` 给每行打上来源标记。
/// 值走绑定参数；三方言对裸参数的容忍度不同，故按方言决定是否套 CAST。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LitSpec {
    pub(super) lit: Value,
    #[serde(rename = "as")]
    pub(super) r#as: String,
}

/// case 列 `{case:{when,else?}, as}`（searched case only；then/else 只允许 JSON 值，
/// 走绑定参数）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaseSpec {
    pub(super) case: CaseBody,
    #[serde(rename = "as")]
    pub(super) r#as: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaseBody {
    pub(super) when: Vec<CaseWhen>,
    #[serde(default, rename = "else")]
    pub(super) r#else: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaseWhen {
    pub(super) cond: CondTree,
    pub(super) then: Value,
}

/// 窗口函数（frame 不做）。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WinFn {
    RowNumber,
    Rank,
    DenseRank,
}

/// 窗口列 `{window:{fn, partition_by?, order_by?}, as}`。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WindowSpec {
    pub(super) window: WindowBody,
    #[serde(rename = "as")]
    pub(super) r#as: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WindowBody {
    #[serde(rename = "fn")]
    pub(super) r#fn: WinFn,
    #[serde(default)]
    pub(super) partition_by: Vec<String>,
    #[serde(default)]
    pub(super) order_by: Vec<OrderBy>,
}

/// select 列：列名（可限定 "t.col"）、聚合 {fn, field?, as?}、case 列 {case, as}、
/// 窗口列 {window, as}。
/// 手写 Deserialize 按值类型/键分发——untagged 会吞内部错误（{fn:"median"} 只剩
/// "did not match any variant"，unknown variant 文案不可见）；对象键互不重叠
/// （fn / case / window），按键分发精确且保留各 spec 的原生报错。
#[derive(Debug, Clone)]
pub(super) enum ColSpec {
    Name(String),
    /// `select(["*"])` 的全列形态（v0.1.81）：展开为 registry 全列，
    /// 与「不写 select」同义，只允许单独出现。
    Star,
    Lit(LitSpec),
    Agg(AggSpec),
    Case(CaseSpec),
    Window(WindowSpec),
}

impl<'de> Deserialize<'de> for ColSpec {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        match Value::deserialize(d)? {
            Value::String(s) if s == "*" => Ok(ColSpec::Star),
            Value::String(s) => Ok(ColSpec::Name(s)),
            v @ Value::Object(_) => {
                let m = v.as_object().expect("object");
                if m.contains_key("case") {
                    return serde_json::from_value::<CaseSpec>(v)
                        .map(ColSpec::Case)
                        .map_err(Error::custom);
                }
                if m.contains_key("window") {
                    return serde_json::from_value::<WindowSpec>(v)
                        .map(ColSpec::Window)
                        .map_err(Error::custom);
                }
                if m.contains_key("lit") {
                    return serde_json::from_value::<LitSpec>(v)
                        .map(ColSpec::Lit)
                        .map_err(Error::custom);
                }
                serde_json::from_value::<AggSpec>(v)
                    .map(ColSpec::Agg)
                    .map_err(Error::custom)
            }
            _ => Err(Error::custom(
                "column must be a string or an object {fn|case|window|lit, ...}",
            )),
        }
    }
}

/// 别名形状纵深校验（发射只经 Alias::new 引号包裹，正则再挡一层）。
pub(super) fn check_alias(a: &str) -> Result<(), JsErrorBox> {
    let ok = !a.is_empty()
        && a.bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err(JsErrorBox::generic(format!("illegal alias '{a}'")))
    }
}

/// 一次查询构建请求（结构化，非 SQL 字符串）。
#[derive(Debug, Clone, Deserialize)]
pub(super) struct QueryReq {
    /// 目标命名库（bootstrap 的 queryBuilder 填入；缺省 default）。
    #[serde(default = "default_db")]
    pub(super) db: String,
    pub(super) table: TableRef,
    #[serde(default)]
    pub(super) verb: Verb,
    #[serde(default)]
    pub(super) values: Vec<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub(super) sets: serde_json::Map<String, Value>,
    /// insert 返回列（白名单列；默认空 = 与既有行为一致，只回受影响行数）。
    /// pg/sqlite 渲染 sea-query `RETURNING` 单语句取回；mysql 无 RETURNING，
    /// 由 op 侧在同一目标（事务会话或池）上两步取 `LAST_INSERT_ID()`。
    #[serde(default)]
    pub(super) returning: Vec<String>,
    #[serde(default)]
    pub(super) joins: Vec<Join>,
    #[serde(default)]
    pub(super) columns: Vec<ColSpec>,
    #[serde(default)]
    pub(super) distinct: bool,
    #[serde(default)]
    pub(super) group_by: Vec<String>,
    #[serde(default)]
    pub(super) having: Option<CondTree>,
    #[serde(default)]
    pub(super) conditions: Vec<CondTree>,
    #[serde(default)]
    pub(super) order_by: Vec<OrderBy>,
    #[serde(default)]
    pub(super) limit: Option<u32>,
    #[serde(default)]
    pub(super) offset: Option<u32>,
    #[serde(default)]
    pub(super) unions: Vec<UnionArm>,
    #[serde(default)]
    pub(super) with: Vec<CteReq>,
    /// 幂等插入（v0.1.81）：主键冲突时跳过而非报错。
    /// 渲染形态按方言 × （VALUES | fromSelect) 分派，见 `ignore_strategy`（v0.1.128）。
    #[serde(default)]
    pub(super) or_ignore: bool,
    /// 显式整表清空（v0.1.82）：verb=delete + 无 where，渲染 `DELETE FROM t`（三方言通用；
    /// sqlite 无 TRUNCATE 语句，sea-query 的 TruncateStatement 反而不可移植）。仅 delete
    /// 承载（update 带 truncate 报错）；用户自带 where 在 op 入口 `validate_truncate` 拒绝
    /// （必须在租户注入前——注入的 `tenant_id = ?` 叶是引擎写的，不是用户的）。
    #[serde(default)]
    pub(super) truncate: bool,
    /// insert 的数据源改为一条 select（v0.1.81）：与 `values` 互斥。
    #[serde(default)]
    pub(super) from_select: Option<Box<QueryReq>>,
    /// `from_select` 路径下的目标列清单（必须与源 select 输出列数一致）。
    #[serde(default)]
    pub(super) insert_cols: Vec<String>,
    /// 语句级租户覆盖（需求 #8.5，链方法 `forTenant(id)`）：本语句以该租户 id
    /// 注入 tenant_id 条件——**只换注入值，不关闭防护**（结构化条件照常生效，
    /// 写侧校验照常）。字段随 QueryReq 逐语句传递，不碰 ReqState，故同请求
    /// 其他语句仍注入当前租户、toSQL 与 run 天然一致。id 必须服务端派生（红线）。
    /// 只许出现在**顶层**语句；嵌套 req 带此键由 `reject_nested_tenant` 拒绝。
    #[serde(default)]
    pub(super) tenant_id: Option<String>,
}

/// orIgnore 的方言 × 形态分派（v0.1.128 统一入口）：新方言 / 新形态只改这张表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IgnoreStrategy {
    /// sea-query on_conflict：sqlite/pg 的 VALUES、pg 的 fromSelect。
    OnConflictDoNothing,
    /// 生成串前缀补丁：sqlite fromSelect——upsert 子句只能跟 VALUES，但冲突
    /// **解决**子句 `OR IGNORE` 可跟 SELECT。语义较宽：连 NOT NULL/CHECK 违例也跳过。
    SqliteOrIgnorePrefix,
    /// 生成串前缀补丁：mysql fromSelect——`INSERT IGNORE`；无 1052 歧义、不要求
    /// 主键（`VALUES()` 形态自 8.0.20 弃用，不采）。语义较宽：部分错误降级为告警。
    MySqlInsertIgnorePrefix,
    /// sea-query on_conflict 恒等赋值：mysql VALUES（既有行为，零回归）。
    MySqlDuplicateKeyIdentity,
}

/// 分派表：方言是必需的——`lit` 的 CAST 形态与 `orIgnore` 的方言分派都要它。
pub(super) fn ignore_strategy(d: Dialect, from_select: bool) -> IgnoreStrategy {
    match (d, from_select) {
        (Dialect::Sqlite, true) => IgnoreStrategy::SqliteOrIgnorePrefix,
        (Dialect::MySql, true) => IgnoreStrategy::MySqlInsertIgnorePrefix,
        (Dialect::MySql, false) => IgnoreStrategy::MySqlDuplicateKeyIdentity,
        _ => IgnoreStrategy::OnConflictDoNothing,
    }
}

pub(super) fn default_db() -> String {
    "default".into()
}

/// 构造器 LIMIT 配置（`db_query:` 段；v0.1.20）。装配期校验
/// `1 ≤ default_limit ≤ max_limit ≤ HARD_CAP`。字段名 = YAML 键名（无 rename/alias）；
/// `deny_unknown_fields` 让拼错的键（如 `default`）在装配期报错而非静默取默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueryLimits {
    pub default_limit: u32,
    pub max_limit: u32,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            default_limit: LIMIT_DEFAULT,
            max_limit: LIMIT_MAX,
        }
    }
}

impl QueryLimits {
    /// 装配期校验（fail-fast）：0 与倒置区间都非法——`0` 意味着不设限（DoS 面），
    /// `default_limit > max_limit` 会让「隐式比显式还大」，两者都不给静默回落。
    pub fn validate(&self) -> Result<(), String> {
        if self.default_limit == 0 {
            return Err("db_query.default_limit must be >= 1 (0 = unlimited)".into());
        }
        if self.max_limit == 0 {
            return Err("db_query.max_limit must be >= 1 (0 = unlimited)".into());
        }
        if self.max_limit > LIMIT_HARD_CAP {
            return Err(format!(
                "db_query.max_limit {} exceeds hard cap {LIMIT_HARD_CAP}",
                self.max_limit
            ));
        }
        if self.default_limit > self.max_limit {
            return Err(format!(
                "db_query.default_limit {} > max_limit {}",
                self.default_limit, self.max_limit
            ));
        }
        Ok(())
    }

    /// 归一化：显式 limit → clamp 到 max_limit；未给 → default_limit。返回实际生效值。
    pub(super) fn applied(&self, explicit: Option<u32>) -> u32 {
        match explicit {
            // Ord::min 全路径限定：sea-query 的 ExprTrait 也为 u32 提供了 min。
            Some(l) => Ord::min(l, self.max_limit),
            None => self.default_limit,
        }
    }
}

/// 构造期共享上下文（registry + 方言）：替代把两个值逐层透传的长参数表。
/// 方言是必需的——`lit` 的 CAST 形态与 `orIgnore` 的方言分派都要它，
/// 而它们可能出现在任意嵌套层（子查询 / CTE / union 成员），不能只在顶层可见。
#[derive(Clone, Copy)]
pub(super) struct Build<'a> {
    pub(super) reg: &'a SchemaRegistry,
    pub(super) dialect: Dialect,
}

use super::cond::*;
use super::verb::*;

#[cfg(test)]
#[path = "query_types_cov_tests.rs"]
mod cov_tests;
