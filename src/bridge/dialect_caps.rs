//! 方言能力闭集解析器（M1 / T2）。
//!
//! 插件在工厂级 `describe()` 返回 `{dialect, capabilities}` JSON；本模块将其收敛为
//! 闭集结构体 [`DialectCaps`] / [`DialectInfo`]。互斥组（placeholder / id）缺项、多项或
//! 出现未知串一律 `Err` 并点名，杜绝「typo 插件把裸 `?` 发给 Oracle 运行期才炸」。
//!
//! 能力串常量集中在本文件（[`CAP_PLACEHOLDER_Q`] 等 8 个），是宿主与插件共用的唯一来源。

use std::collections::BTreeMap;

use serde_json::Value;

/// 占位符风格（互斥组，3 选 1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceholderStyle {
    /// `?` 位置占位符（mysql / sqlite）。
    Q,
    /// `$1` 序号占位符（postgres）。
    Dollar,
    /// `:name` 命名占位符（oracle / dameng，宿主漏斗对 colon 透传，改写归插件内部）。
    Colon,
}

/// 自增 ID 取回策略（互斥组，3 选 1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdStrategy {
    /// `RETURNING` 单语句取回（postgres）。
    Returning,
    /// `LAST_INSERT_ID` 两步取回（mysql）。
    TwoStep,
    /// 无自增 ID（如分析型 / 外部赋值）。
    None,
}

/// 收敛后的方言能力闭集（装配期一次解析，运行期纯查表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialectCaps {
    pub placeholder: PlaceholderStyle,
    pub id: IdStrategy,
    pub stream: bool,
    pub cancel: bool,
}

/// 方言完整描述符（装配期冻结进 `StableState.dbs`）。
///
/// `name` 是工厂 `describe().dialect` 声明的引擎名（开放契约下可能是 builder-known
/// 子集之外的串，如 `"jdbc"`）。REQ-A4（v0.1.159）起额外冻结两列 vendor 信息：
/// - `vendor_dialect`：单厂商插件声明的具体方言（如 `"duckdb"`）；多厂商工厂
///   （jdbc）留 `None`，能力差异用下面的矩阵表达。
/// - `vendor_capabilities`：`vendorDialect → [能力串]` 能力矩阵，工厂级 describe
///   无连接上下文，故用矩阵而非单字段表达 per-DSN 能力差异。值是不透明路由串
///   （如 `catalog` / `list_tables` / `import`），**不参与 SQL 标识符拼接**。
///
/// 旧插件 describe 无这两列 → 解析为 `None` / 空矩阵，行为与迁移前逐字节一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialectInfo {
    pub name: String,
    pub caps: DialectCaps,
    pub vendor_dialect: Option<String>,
    pub vendor_capabilities: BTreeMap<String, Vec<String>>,
}

impl DialectInfo {
    /// 构造无 vendor 信息的描述符（内置 sqlite / 旧插件 / 测试夹具默认形态）。
    pub fn new(name: impl Into<String>, caps: DialectCaps) -> Self {
        Self {
            name: name.into(),
            caps,
            vendor_dialect: None,
            vendor_capabilities: BTreeMap::new(),
        }
    }

    /// 附加 vendor 信息（装配期由 `caps_from_json` 解析 describe 时调用）。
    pub fn with_vendor(
        mut self,
        vendor_dialect: Option<String>,
        vendor_capabilities: BTreeMap<String, Vec<String>>,
    ) -> Self {
        self.vendor_dialect = vendor_dialect;
        self.vendor_capabilities = vendor_capabilities;
        self
    }

    /// 启动横幅 / `plugins()` op 的紧凑能力串（如 `placeholder=$ id=returning stream`）。
    pub fn summary(&self) -> String {
        let ph = match self.caps.placeholder {
            PlaceholderStyle::Q => "?",
            PlaceholderStyle::Dollar => "$",
            PlaceholderStyle::Colon => ":",
        };
        let id = match self.caps.id {
            IdStrategy::Returning => "returning",
            IdStrategy::TwoStep => "two_step",
            IdStrategy::None => "none",
        };
        let mut s = format!("placeholder={ph} id={id}");
        if self.caps.stream {
            s.push_str(" stream");
        }
        if self.caps.cancel {
            s.push_str(" cancel");
        }
        s
    }

    /// 对外 wire 形态（`plugins()` / `GET {base}/plugins` 的 `caps` 列）：与插件
    /// `describe()` **同一套词汇**（`{"dialect":..,"capabilities":["placeholder_dollar",..]}`）。
    ///
    /// 不 derive `Serialize`：那会把 Rust 枚举名（`"Dollar"`/`"Returning"`）冻结成公开契约，
    /// 与能力串常量形成第二套词汇，下游无法与 describe 对账。序列化走 [`Self::to_wire`]。
    pub fn to_wire(&self) -> Value {
        let mut caps: Vec<&str> = vec![match self.caps.placeholder {
            PlaceholderStyle::Q => CAP_PLACEHOLDER_Q,
            PlaceholderStyle::Dollar => CAP_PLACEHOLDER_DOLLAR,
            PlaceholderStyle::Colon => CAP_PLACEHOLDER_COLON,
        }];
        caps.push(match self.caps.id {
            IdStrategy::Returning => CAP_ID_RETURNING,
            IdStrategy::TwoStep => CAP_ID_TWO_STEP,
            IdStrategy::None => CAP_ID_NONE,
        });
        if self.caps.stream {
            caps.push(CAP_STREAM);
        }
        if self.caps.cancel {
            caps.push(CAP_CANCEL);
        }
        let mut wire = serde_json::json!({ "dialect": self.name, "capabilities": caps });
        // REQ-A4：仅当 vendor 信息存在时追加字段——旧插件（None/空矩阵）wire 形态
        // 与迁移前逐字节一致，下游按字段存在与否即可判断插件是否已升级。
        if let Some(v) = &self.vendor_dialect {
            wire["vendorDialect"] = serde_json::json!(v);
        }
        if !self.vendor_capabilities.is_empty() {
            wire["vendorCapabilities"] = serde_json::to_value(&self.vendor_capabilities)
                .expect("BTreeMap<String, Vec<String>> is always serializable");
        }
        wire
    }
}

/// 唯一序列化口径 = describe 词汇（见 [`DialectInfo::to_wire`]）。
impl serde::Serialize for DialectInfo {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_wire().serialize(s)
    }
}

/// 能力集解析错误（fail-loud，点名违规串 / 组名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapsError {
    /// 未知能力串（typo / 未识别），携带违规串原文。
    Unknown(String),
    /// describe JSON 本身不可解析（与「能力串 typo」分开，便于运维定位是插件坏了还是写错了）。
    BadJson(String),
    /// 互斥组缺项（如缺 placeholder 组），携带组名。
    MissingGroup(&'static str),
    /// 互斥组多项（如同时含 placeholder_q 与 placeholder_dollar），携带组名。
    DuplicateGroup(&'static str),
}

impl std::fmt::Display for CapsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CapsError::Unknown(s) => write!(f, "unknown capability \"{s}\""),
            CapsError::BadJson(s) => write!(f, "describe json invalid: {s}"),
            CapsError::MissingGroup(g) => write!(f, "missing capability group \"{g}\""),
            CapsError::DuplicateGroup(g) => write!(f, "duplicate capability in group \"{g}\""),
        }
    }
}

impl std::error::Error for CapsError {}

// 能力串常量——宿主与插件共用的唯一来源（精确值见设计 §5.1）。
pub const CAP_PLACEHOLDER_Q: &str = "placeholder_q";
pub const CAP_PLACEHOLDER_DOLLAR: &str = "placeholder_dollar";
pub const CAP_PLACEHOLDER_COLON: &str = "placeholder_colon";
pub const CAP_ID_RETURNING: &str = "id_returning";
pub const CAP_ID_TWO_STEP: &str = "id_two_step";
pub const CAP_ID_NONE: &str = "id_none";
pub const CAP_STREAM: &str = "stream";
pub const CAP_CANCEL: &str = "cancel";

/// REQ-A4 vendor 解析结果：`vendorDialect` + `vendorDialect → 能力串` 矩阵。
type VendorInfo = (Option<String>, BTreeMap<String, Vec<String>>);

/// 解析 REQ-A4 vendor 字段（工厂 describe 的可选列）。
///
/// - `vendorDialect`：缺/`null` → `None`；字符串 → `Some`（空串视为缺省）；其它类型 → `BadJson`。
/// - `vendorCapabilities`：缺/`null` → 空矩阵；对象 → 每值须为字符串数组（逐项校验，
///   拒绝数组里混入非字符串），键为 vendor 方言名；其它类型 → `BadJson`。
///
/// 矩阵值是**不透明路由串**，不套用 8 能力串闭集（那套只约束 `capabilities`）。
fn parse_vendor(obj: &serde_json::Map<String, Value>) -> Result<VendorInfo, CapsError> {
    let vendor_dialect = match obj.get("vendorDialect") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            return Err(CapsError::BadJson(format!(
                "describe.vendorDialect is not a string: {other}"
            )));
        }
    };

    let mut vendor_capabilities = BTreeMap::new();
    match obj.get("vendorCapabilities") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (vendor, caps) in m {
                let arr = match caps {
                    Value::Array(a) => a,
                    other => {
                        return Err(CapsError::BadJson(format!(
                            "describe.vendorCapabilities[{vendor}] is not an array: {other}"
                        )));
                    }
                };
                let mut out = Vec::with_capacity(arr.len());
                for cap in arr {
                    match cap.as_str() {
                        Some(s) => out.push(s.to_string()),
                        None => {
                            return Err(CapsError::BadJson(format!(
                                "describe.vendorCapabilities[{vendor}] has non-string entry: {cap}"
                            )));
                        }
                    }
                }
                vendor_capabilities.insert(vendor.clone(), out);
            }
        }
        Some(other) => {
            return Err(CapsError::BadJson(format!(
                "describe.vendorCapabilities is not an object: {other}"
            )));
        }
    }
    Ok((vendor_dialect, vendor_capabilities))
}

/// 解析 `describe()` 返回的 JSON 为闭集 [`DialectInfo`]。
///
/// 输入形态：`{"dialect":"...","capabilities":["..."]}`（REQ-A4 起可选带
/// `vendorDialect` / `vendorCapabilities`，见 [`parse_vendor`]）。
/// - `dialect` 缺失或非字符串 → `MissingGroup("dialect")`。
/// - 未知能力串 → `Unknown`（携带原文，优先于组完整性检查）。
/// - placeholder / id 互斥组：恰好一枚；0 → `MissingGroup`，>1 → `DuplicateGroup`。
/// - `stream` / `cancel`：出现即 `true`，缺省 `false`；重复出现 → `DuplicateGroup`。
pub fn caps_from_json(describe_json: &str) -> Result<DialectInfo, CapsError> {
    let v: Value =
        serde_json::from_str(describe_json).map_err(|e| CapsError::BadJson(e.to_string()))?;

    let obj = v
        .as_object()
        .ok_or_else(|| CapsError::BadJson("describe json is not an object".to_string()))?;

    let name = obj
        .get("dialect")
        .and_then(|d| d.as_str())
        .ok_or(CapsError::MissingGroup("dialect"))?
        .to_string();
    // 空名不是合法方言：会让 unsupported 文案出现 `dialect ""`，也让「一插件=一方言」的
    // 装配约束失去可辨识度。
    if name.trim().is_empty() {
        return Err(CapsError::MissingGroup("dialect"));
    }

    // `capabilities` 存在但不是数组 = 插件 bug，必须点名（否则会被当成空表，
    // 最终以「缺 placeholder 组」报错，排障指向完全错误的方向）。缺省视为空表。
    let caps_arr = match obj.get("capabilities") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(other) => {
            return Err(CapsError::BadJson(format!(
                "describe.capabilities is not an array: {other}"
            )));
        }
    };

    // 互斥组：同时累计「命中计数」与「解析值」；计数 >1 即重复组，解析值用于取回具体项。
    let mut ph_style: Option<PlaceholderStyle> = None;
    let mut ph_count: u32 = 0;
    let mut id_strategy: Option<IdStrategy> = None;
    let mut id_count: u32 = 0;
    let mut stream_count: u32 = 0;
    let mut cancel_count: u32 = 0;
    let mut unknown: Option<String> = None;

    for cap in &caps_arr {
        let s = match cap.as_str() {
            Some(s) => s,
            None => {
                unknown = unknown.or(Some(cap.to_string()));
                continue;
            }
        };
        match s {
            CAP_PLACEHOLDER_Q => {
                ph_style = Some(PlaceholderStyle::Q);
                ph_count += 1;
            }
            CAP_PLACEHOLDER_DOLLAR => {
                ph_style = Some(PlaceholderStyle::Dollar);
                ph_count += 1;
            }
            CAP_PLACEHOLDER_COLON => {
                ph_style = Some(PlaceholderStyle::Colon);
                ph_count += 1;
            }
            CAP_ID_RETURNING => {
                id_strategy = Some(IdStrategy::Returning);
                id_count += 1;
            }
            CAP_ID_TWO_STEP => {
                id_strategy = Some(IdStrategy::TwoStep);
                id_count += 1;
            }
            CAP_ID_NONE => {
                id_strategy = Some(IdStrategy::None);
                id_count += 1;
            }
            CAP_STREAM => stream_count += 1,
            CAP_CANCEL => cancel_count += 1,
            _ => {
                unknown = unknown.or_else(|| Some(s.to_string()));
            }
        }
    }

    // 未知串优先点名（typo 必须 fail-loud，不能静默容忍）。
    if let Some(u) = unknown {
        return Err(CapsError::Unknown(u));
    }
    // REQ-A4：vendor 字段先于能力闭集校验解析——插件把 vendorCapabilities 写坏时
    // 直接 BadJson 点名，避免被后续「缺 placeholder 组」误导到错误方向。
    let (vendor_dialect, vendor_capabilities) = parse_vendor(obj)?;

    let placeholder = match (ph_style, ph_count) {
        (Some(s), 1) => s,
        (None, _) => return Err(CapsError::MissingGroup("placeholder")),
        (Some(_), _) => return Err(CapsError::DuplicateGroup("placeholder")),
    };
    let id = match (id_strategy, id_count) {
        (Some(s), 1) => s,
        (None, _) => return Err(CapsError::MissingGroup("id")),
        (Some(_), _) => return Err(CapsError::DuplicateGroup("id")),
    };
    if stream_count > 1 {
        return Err(CapsError::DuplicateGroup("stream"));
    }
    if cancel_count > 1 {
        return Err(CapsError::DuplicateGroup("cancel"));
    }

    Ok(DialectInfo::new(
        name,
        DialectCaps {
            placeholder,
            id,
            stream: stream_count == 1,
            cancel: cancel_count == 1,
        },
    )
    .with_vendor(vendor_dialect, vendor_capabilities))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(name: &str, caps: &[&str]) -> String {
        let caps_json = caps
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!("{{\"dialect\":\"{name}\",\"capabilities\":[{caps_json}]}}")
    }

    /// 带 vendor 字段的 describe（REQ-A4）。vendor_json 形如
    /// `"\"vendorDialect\":\"duckdb\",\"vendorCapabilities\":{...}"`。
    fn describe_with_vendor(name: &str, caps: &[&str], vendor_json: &str) -> String {
        let base = describe(name, caps);
        // base 形如 {"dialect":..,"capabilities":[..]}，在末尾 } 前插入 vendor 字段。
        base.strip_suffix('}')
            .map(|b| format!("{b},{vendor_json}}}"))
            .unwrap_or(base)
    }

    /// BDD: vendor 能力矩阵往返保留。
    /// Given 插件 describe() 带 vendorDialect + vendorCapabilities 矩阵
    /// When  装配期解析为 DialectInfo 再 to_wire 序列化并二次解析
    /// Then  vendorDialect / 矩阵逐项保留（不被 caps_from_json 静默丢弃）
    #[test]
    fn given_vendor_matrix_when_round_trip_then_preserved() {
        let raw = describe_with_vendor(
            "jdbc",
            &["placeholder_q", "id_two_step", "stream", "cancel"],
            "\"vendorCapabilities\":{\"duckdb\":[\"catalog\",\"list_tables\"],\
             \"snowflake\":[\"catalog\",\"import\"]}",
        );
        let info = caps_from_json(&raw).unwrap();
        assert_eq!(info.name, "jdbc");
        assert_eq!(
            info.vendor_dialect, None,
            "jdbc 工厂声明矩阵，不声明单一 vendorDialect"
        );
        assert_eq!(
            info.vendor_capabilities.get("duckdb"),
            Some(&vec!["catalog".to_string(), "list_tables".to_string()])
        );
        assert_eq!(
            info.vendor_capabilities.get("snowflake"),
            Some(&vec!["catalog".to_string(), "import".to_string()])
        );

        // to_wire → 二次解析：矩阵与 name/caps 全等（冻结往返无损）。
        let wire = info.to_wire().to_string();
        let again = caps_from_json(&wire).unwrap();
        assert_eq!(again, info, "wire 往返须无损保留 vendor 字段");
    }

    /// BDD: vendorDialect 单厂商形态往返保留。
    /// Given 单厂商插件 describe() 声明 vendorDialect=duckdb
    /// When 解析 + to_wire
    /// Then vendorDialect 保留，回退口径可由调用方取用
    #[test]
    fn given_vendor_dialect_when_round_trip_then_preserved() {
        let raw = describe_with_vendor(
            "duckdb-native",
            &["placeholder_dollar", "id_returning"],
            "\"vendorDialect\":\"duckdb\"",
        );
        let info = caps_from_json(&raw).unwrap();
        assert_eq!(info.vendor_dialect.as_deref(), Some("duckdb"));
        assert!(info.vendor_capabilities.is_empty());
        let again = caps_from_json(&info.to_wire().to_string()).unwrap();
        assert_eq!(again.vendor_dialect.as_deref(), Some("duckdb"));
    }

    /// BDD: 旧插件无 vendor 字段时 wire 逐字节不变（LSP 兼容基线）。
    /// Given 旧插件 describe() 只有 dialect/capabilities
    /// When 解析 + to_wire
    /// Then 输出不含 vendorDialect / vendorCapabilities 键（下游现有对账不破）
    #[test]
    fn given_legacy_describe_when_to_wire_then_no_vendor_keys() {
        let info = caps_from_json(&describe("mysql", &["placeholder_q", "id_two_step"])).unwrap();
        let wire = info.to_wire();
        assert!(
            wire.get("vendorDialect").is_none(),
            "旧插件不应新增键: {wire}"
        );
        assert!(
            wire.get("vendorCapabilities").is_none(),
            "旧插件不应新增键: {wire}"
        );
        assert_eq!(wire["dialect"], "mysql");
    }

    /// BDD: vendor 字段形状写坏时 fail-loud 点名（不静默吞成空矩阵）。
    /// Given vendorDialect 非串 / vendorCapabilities 非对象 / 数组混入非串
    /// When caps_from_json
    /// Then 一律 BadJson 且文案含字段名（运维一眼定位）
    #[test]
    fn given_malformed_vendor_fields_when_parse_then_bad_json() {
        let cases = [
            describe_with_vendor("x", &["placeholder_q", "id_none"], "\"vendorDialect\":123"),
            describe_with_vendor(
                "x",
                &["placeholder_q", "id_none"],
                "\"vendorCapabilities\":[\"duckdb\"]",
            ),
            describe_with_vendor(
                "x",
                &["placeholder_q", "id_none"],
                "\"vendorCapabilities\":{\"duckdb\":\"catalog\"}",
            ),
            describe_with_vendor(
                "x",
                &["placeholder_q", "id_none"],
                "\"vendorCapabilities\":{\"duckdb\":[\"catalog\",7]}",
            ),
        ];
        for raw in cases {
            let err = caps_from_json(&raw).unwrap_err();
            assert!(
                matches!(err, CapsError::BadJson(_)),
                "raw={raw} err={err:?}"
            );
            assert!(
                err.to_string().contains("vendor"),
                "文案须点名 vendor 字段: raw={raw} err={err}"
            );
        }
    }

    #[test]
    fn parse_ok_full() {
        // Given 能力集 ["placeholder_q","id_two_step","stream","cancel"]
        // When caps_from_json
        // Then Ok(info); name=="x"; placeholder==Q; id==TwoStep; stream&&cancel
        let info = caps_from_json(&describe(
            "x",
            &["placeholder_q", "id_two_step", "stream", "cancel"],
        ))
        .expect("should parse");
        assert_eq!(info.name, "x");
        assert_eq!(info.caps.placeholder, PlaceholderStyle::Q);
        assert_eq!(info.caps.id, IdStrategy::TwoStep);
        assert!(info.caps.stream);
        assert!(info.caps.cancel);
    }

    #[test]
    fn parse_ok_minimal() {
        // 仅占位 + id 组，stream/cancel 缺省 false。
        let info =
            caps_from_json(&describe("pg", &["placeholder_dollar", "id_returning"])).unwrap();
        assert_eq!(info.caps.placeholder, PlaceholderStyle::Dollar);
        assert_eq!(info.caps.id, IdStrategy::Returning);
        assert!(!info.caps.stream);
        assert!(!info.caps.cancel);
    }

    #[test]
    fn parse_ok_colon_none() {
        let info = caps_from_json(&describe(
            "oracle",
            &["placeholder_colon", "id_none", "stream"],
        ))
        .unwrap();
        assert_eq!(info.caps.placeholder, PlaceholderStyle::Colon);
        assert_eq!(info.caps.id, IdStrategy::None);
        assert!(info.caps.stream);
        assert!(!info.caps.cancel);
    }

    #[test]
    fn duplicate_placeholder_group() {
        // Given ["placeholder_q","placeholder_dollar","id_none"] → Err(DuplicateGroup("placeholder"))
        let err = caps_from_json(&describe(
            "x",
            &["placeholder_q", "placeholder_dollar", "id_none"],
        ))
        .unwrap_err();
        assert_eq!(err, CapsError::DuplicateGroup("placeholder"));
    }

    #[test]
    fn missing_placeholder_group() {
        // Given ["id_none"] → Err(MissingGroup("placeholder"))
        let err = caps_from_json(&describe("x", &["id_none"])).unwrap_err();
        assert_eq!(err, CapsError::MissingGroup("placeholder"));
    }

    #[test]
    fn unknown_capability_typo() {
        // Given ["placeholder_q","id_none","strem"]（typo）→ Err(Unknown("strem")) 且 Display 含 "strem"
        let err =
            caps_from_json(&describe("x", &["placeholder_q", "id_none", "strem"])).unwrap_err();
        assert_eq!(err, CapsError::Unknown("strem".to_string()));
        assert!(
            err.to_string().contains("strem"),
            "display must name the bad string: {err}"
        );
    }

    #[test]
    fn missing_dialect() {
        // Given dialect 缺失 → Err(MissingGroup("dialect"))
        let json = "{\"capabilities\":[\"placeholder_q\",\"id_none\"]}";
        let err = caps_from_json(json).unwrap_err();
        assert_eq!(err, CapsError::MissingGroup("dialect"));
    }

    #[test]
    fn duplicate_stream_group() {
        let err = caps_from_json(&describe(
            "x",
            &["placeholder_q", "id_none", "stream", "stream"],
        ))
        .unwrap_err();
        assert_eq!(err, CapsError::DuplicateGroup("stream"));
    }

    #[test]
    fn duplicate_id_group() {
        let err = caps_from_json(&describe(
            "x",
            &["placeholder_q", "id_returning", "id_two_step"],
        ))
        .unwrap_err();
        assert_eq!(err, CapsError::DuplicateGroup("id"));
    }

    #[test]
    fn invalid_json() {
        // 非 JSON 与「JSON 合法但形状不对」分开报：前者是插件 bug（BadJson），
        // 后者是能力位拼错（Unknown）——装配期排障要能一眼区分。
        let err = caps_from_json("not json").unwrap_err();
        assert!(matches!(err, CapsError::BadJson(_)), "{err:?}");
        let err = caps_from_json(r#"{"dialect":"x","capabilities":"stream"}"#).unwrap_err();
        assert!(matches!(err, CapsError::BadJson(_)), "{err:?}");
    }
}

#[cfg(test)]
#[path = "dialect_caps_extra_tests.rs"]
mod extra_tests;
