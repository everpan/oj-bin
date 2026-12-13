# 上游 blob 能力面补齐 · 实施方案（v2 评审收敛稿）

> 对应下游需求包：`oj-s3-browser/docs/upstream/`（REQ-A ~ REQ-F + NOTE-preview-csp）
> 基线：oj v0.1.146 / ABI 13 / object_store 0.14.1（aws feature）
> 状态：**已实施**（v0.1.147）——四路评审收敛后按波次落地；验收运行时面由 MinIO 真腿
> 五条（`OJ_TEST_S3` / `OJ_TEST_S3_VER`）+ 离线单测/金样本覆盖。§7 为需求包回复稿偏离清单。
> NOTE-preview-csp 是发给 ojm 宿主的确认单，**不在本方案范围**，由 ojm 侧另行答复。

## 0. 评审裁决索引（R1-R11 全部落定）

| # | 主题 | **最终裁决** | 来源 |
|---|---|---|---|
| R1 | 替换语义 | Arc 引用计数（无版本号）。「unknown handle 不可达 live caller」论证见 §3.1；close 升格为插件契约「非阻塞纯表操作」；REQ-A 验收 2 措辞改为「新发起的请求立即用新凭据；在途请求不混用（单 op 一致粒度）」 | 工+分+架 一致 |
| R2 | 名字解析 | 静态优先、动态禁遮蔽；冲突名单含 `"default"` 与全部静态名；**租户信任前置**：`allow_dynamic_backends=true` 且租户启用 ⇒ 强制 `require_signed_claim=true`（装配期 fail-fast）；匿名请求恒拒 register | 架（前置）+工 |
| R3 | ping 探测 | get 探测 key 触网；**分类由插件侧做**（错误类别枚举见 §4）；区分 NoSuchKey / NoSuchBucket（桶配错 → ok:false）；403 → auth 类；语义 =「端点可达 + 凭据可读」 | 工+分 |
| R4 | 批量超限 | 报参数错误（不切批——桥内自动切批是无界工作量事故配方）；并发度 clamp 1..8（插件 2 worker，8..32 全是排队，旋钮不虚标） | 架+分 |
| R5 | deleteBatch | 幂等 ok:true（与 del 双驱动语义一致），**不预留 strict**（YAGNI）；验收修正进需求回复稿 | 四路一致 |
| R6 | 分片接口 | initiate 只回 `{uploadId}` + `uploadPartUrl` 逐 part 预签名（SigV4 协议级纠错）；同步改 oj-plugin-ffi blob.rs 契约注释 | 四路一致 |
| R7 | XML 解析 | 字符串提取 + **金样本 fixture 单元**（ListObjectsV2/CommonPrefixes、ListVersionsResult 的 `<DeleteMarker>` 兄弟元素按序配对、Error `<Code>`、complete 的 `<CompleteMultipartUploadResult>`）；**complete 的 HTTP 200 也必须扫 body**（S3 文档化 200+Error 形态）；要解 lifecycle 规则体时当场引 quick-xml | 工+测 |
| R8 | list token | **两路并存**：local = base64({after:(kind,key)})；s3 = 原生 continuation-token 包 base64。统一条件：token 载荷内嵌 (tenant,name) 身份，不匹配 → 参数错误；无 TTL（验收「过期」措辞改「篡改/非法」）；完整性诚实表述为「结构校验 + S3 侧拒绝兜底」 | 分+工+测 |
| R9 | 动态后端前缀 | 不加租户前缀（隔离单位是注册本身；前提 = R2 信任前置成立） | 架 |
| R10 | local buckets | 返回 `[{name:"default"}]`（装配真相，不编造不报错） | 四路一致 |
| R11 | 错误形状 | op 返回 `{ok:false,error:{code,message}}` 信封，bootstrap.js 包装层 `throw` 带 `.code` 属性的 Error（message 保留 `[blob.<code>]` 前缀供日志）——零 ABI 满足需求包「统一 {code,message}」口径 | 架（折中） |

## 1. 结论速览

六项需求全部落地，分两波：

| 波次 | 需求 | ABI | 核心机制 |
|---|---|---|---|
| 1 | REQ-A 动态注册 | 不 bump | 进程级动态注册表（Extras 注入）+ 复用 `connect` 槽 + SSRF 底线 + 超时收紧 |
| 1 | REQ-D 批量 | 不 bump | host 侧有界并发循环，复用现有 `copy/move/del` 槽 |
| 1 | REQ-F 分片 | 不 bump | `upload_url` op JSON 扩 kind（契约已预留三态）+ 新增 `multipart_abort` kind + 插件侧 REST |
| 2 | REQ-B 枚举 | **14** | 新槽 `list(handle, op)` |
| 2 | REQ-C 元数据 | 14 | 新槽 `buckets` / `bucket_info` / `metadata` / `versions` |
| 2 | REQ-E 预签名参数 | 14 | 新槽 `url_ex(handle, key, op)`（含 `{"kind":"caps"}` 能力探测） |

**关键事实**（评审逐条核实，全部成立）：
- `upload_url` op JSON 契约已预留 `multipart_initiate/part/complete` 三态（`oj-plugin-ffi/src/blob.rs:23-29`）；s3 插件当前对非 put kind 返回 Err。
- `StableState.secret_keys`（`src/bridge/mod.rs:313`）常驻；解封内核路径 = `crate::secret::open_pem`（`op_secret_open` 的 JS 面不可直调，内核函数可复用）；`SECRET_OPEN` 审计出口已在（secret_axis.rs:51-57）。
- `FfiBlobBackend` Drop→close（`src/bridge/ffi.rs:950`）。
- object_store 0.14.1：`list_with_delimiter` 无分页；`Signer` 无 query 入参；`AwsAuthorizer`/`AwsCredential` 公开导出（`src/aws/mod.rs:83`）。**默认 timeout=30s / connect=5s，但内部重试预算 retry_timeout=1000s**（动态后端必须收紧，见 §3.1）。
- `del` 幂等双驱动一致（local blob.rs:287-293 / s3 lib.rs:115-123）。
- **`server.blob_upload_max_bytes` 已存在**（`src/config.rs:268`，直传 PUT 硬顶，默认 1GiB）——uploadLimits 复用它，只新增 `blob.upload_part_max_bytes`。
- blob 段在 reloadConfig 的 diff_configs 中**整段 restart_pending**（`oj/src/serve_cmd.rs:660`）——新键随段走，不改 diff_configs。
- CI 两个 workflow 均跑 workspace 测试且不设 OJ_TEST_S3/_VER → env-gated 腿不进 CI。
- 插件 vtable 出参错误是自由文本 String——**分类判据必须在插件侧**（§4 错误类别契约）。

## 2. 波次与提交切分

1. **波次 1**（零 ABI）：REQ-A → REQ-D → REQ-F，各一个 commit。
2. **波次 2**（ABI 13→14，一次 bump 六槽）：REQ-B → REQ-C → REQ-E。
3. 全程：CHANGELOG + docs/devkit 四件随版本收口（api-manual 新增 `[blob.*]` 码表；docs/devkit/plugins/plugin-development.md 记 blob 轴 per-kind 支持矩阵与「Err = 未实现」契约）；`cargo xtask build` 归置。
4. **门禁序列**：ABI 14 合入后先 `cargo xtask build`（本地 bin/plugins 旧 ABI 产物会使装配 fail-fast，症状误导）再跑 workspace 测试。

## 3. 逐项设计

### 3.1 REQ-A · 运行时动态注册

**存放位置（评审修正）**：**进程级** `BlobDynamicRegistry`，serve_cmd 装配期构造一次、经 Extras 注入每代 StableState（照 `exec_sessions` 先例 `src/bridge/mod.rs:300-301`「进程级生命周期（热更存活）」）。实施第一步验证 `oj/src/app.rs:1911` 每代重建与 `reuse_backend` 的实际关系，确认注入点。跨热更存活、重启清空；blob 段配置键（开关/配额）随段 restart_pending。

```rust
pub struct BlobDynamicRegistry {
    // key = (tenant_id: Option<String>, name)；None 归一共享名空间
    inner: std::sync::RwLock<HashMap<(Option<String>, String), DynamicEntry>>,
}
struct DynamicEntry { backend: Arc<dyn BlobBackend>, driver: String, bucket: String, seq: u64 }
```

**backend 实例化**：register → 对已装配 blob-s3 插件 vtable `connect("dynamic", cfg_json)` → 包 `FfiBlobBackend` → Arc 入表。未装配 → `plugin_missing`。
**插件侧配套（评审修正）**：s3 插件 per-handle 改存 `(Arc<AmazonS3>, S3Cfg)`——REQ-B/C/E/F 的 REST 客户端凭据来源（现 connect 只存 store，AK/SK 被消费）。

**替换语义（R1 论证，写进契约）**：op 在整个 `.await` 期间持有 `backend_named` 克隆的 Arc → unregister/替换后旧 Arc 引用计数 ≥1，`Drop→close` 不可能早于 live 请求 IO 完成；插件任务执行过 `store(handle)` 还会再克隆 `Arc<AmazonS3>`，close 只是移表不杀在途 IO。「unknown handle」仅可达取消路径（KillSwitch/失败 runtime 丢弃），该路径宿主已 free FfiTask，错误无人接收。**语义承诺**：「替换/注销后新解析得新配置；已发起请求以开始时解析的实例继续（可能以旧凭据成功完成，不保证失败）；同一 op 内不混用；register/unregister 与在途 IO 无全序」。unregister 是惰性释放：逻辑注销即时、配额立即回收，物理 close 随引用归零。
**并发 register**：串行化为 last-writer-wins（锁序）；`seq` 用**进程内单调计数器**（禁 SystemTime）；**配额检查与插入同一写锁临界区**（TOCTOU）；register 成功返回本次 `seq`（可观测）。
**插件契约条款**：close 必须保持非阻塞纯表操作（不得 await/进 tokio），写进 plugin-development.md。

**租户信任前置（R2）**：装配期门禁——`blob.allow_dynamic_backends=true` 且租户启用 ⇒ 强制 `tenant.require_signed_claim=true`，否则 fail-fast；匿名请求（anonymous=true）恒拒 register（`not_supported`）。None 名空间与 `db.asTenant` 不同轴（asTenant 不改 ReqState.tenant_id）——api-manual 陷阱条目。
**配额**：per-tenant 上限 `blob.max_dynamic_backends`（默认 20；先例 client_db 双层键位），超限 `quota_exceeded`。
**解析顺序**：静态优先；动态注册禁遮蔽——register 撞静态名或 `"default"` → `name_conflict`；unregister 不存在条目 → 结构化 `not_found`（显式优于幂等，防错字静默）；动态 miss 文案单独（「已注销/未注册」，不沿用静态「config missing」文案）。

**凭据**：`secretRef` 匹配 `ENC[...]` → 内核路径解封填 `secret_key`；明文直传允许（受信系统侧）；`SECRET_OPEN` 审计。
**SSRF 底线（评审修正，波次 1 必做，约 30 行）**：register 校验 endpoint——(a) scheme 白名单 http/https，明文 http 需已有 allow_http 语义；(b) **loopback / 链路本地（169.254.0.0/16、fe80::/10）/ 云 metadata 段默认拒绝，永不 opt-out**；(c) RFC1918 私网段可被部署 opt-out（自建 MinIO 合法占用）；(d) 动态 handle 的 HTTP 客户端限制重定向跟随（防公网 30x 跳内网绕过注册期校验）。
**超时收紧（评审修正）**：动态 handle 的 connect cfg 强制显式收紧——object_store ClientOptions timeout/retry 旋钮，重试收敛 2-3 次（默认 retry 预算 1000s 在 2-worker 插件 runtime 上是全局放大器：一个坏端点卡住全进程 blob 轴数分钟）。
**ping**：get 探测 key（无写无泄漏，已实码确认）；分类见 §4；ok 判据 = reachable_ok；`latencyMs` 附带不承诺区间。
**开关**：`blob.allow_dynamic_backends` 默认 false；关闭时四接口 `not_supported`，静态后端不受影响。

**JS 面**：`blob.register/unregister/ping/listRegistered` 四方法 + 四 op；tenant 从 `ReqState.req.tenant_id`（op2 借用纪律：块作用域先取后放）。

### 3.2 REQ-D · 批量原语

- 三 op：`op_blob_delete_batch/copy_batch/move_batch`（host 侧循环现有 trait 方法）。
- 上限 1000 报参数错误；**并发 clamp 1..8 默认 8**；单批实现——契约删「批间串行」表述。
- 同序结果；单项失败 `{ok:false,error:{code,message}}`。
- **整批性判据（评审修正，可测）**：错误类别（§4）为 auth / net（连接类）→ **中止余项整批 throw**（throw 的 error 信息带回已完成前缀长度，moveBatch 中断可续）；notfound/单项业务错 → 仅该项失败继续；throttled → 单项失败（重试由调用方）。5xx 映射 throttled。
- deleteBatch 幂等 ok:true（R5）。
- 原生 Multi-Object Delete 后置（`shortcut:` 逐项 REST 未优化，待专用槽位）。
- 审计：一次调用一个事件 `{op, count, ok, fail}`，不展开 key。
- 不可达端点测试用 bind-then-drop listener 拿确定性 refused 端口（禁硬编码 127.0.0.1:1）。

### 3.3 REQ-F · 分片上传

**接口（R6 修正）**：

```ts
blob.uploadUrl(key, { kind: "multipart", partSizeMiB? }): Promise<{ uploadId: string }>;
blob.uploadPartUrl(key, uploadId, partNumber, name?): Promise<string>;
blob.multipartParts(key, uploadId, name?): Promise<Array<{partNumber, size, etag}>>;
blob.multipartComplete(key, uploadId, parts, name?): Promise<void>;
blob.multipartAbort(key, uploadId, name?): Promise<void>;
blob.uploadLimits(name?): Promise<{ maxBytes, maxPartBytes, multipartSupported }>;
```

- op JSON：`multipart_initiate`（响应形状改 `{"uploadId":s}`——同步改 oj-plugin-ffi 契约注释）/ `multipart_part` / `multipart_complete`（契约已有）/ `multipart_abort`（新增 kind；op 字符串扩展不破坏 ABI，旧插件 Err 透传）。
- complete/abort/parts 插件侧 REST（reqwest + AwsAuthorizer）；XML 提取按 R7（**complete 200 也扫 body**；无 `<CompleteMultipartUploadResult>` 或含 `<Error>` 一律按错误）。
- **complete 语义（REQ §3.2，补写）**：宿主/插件按 partNumber 排序后提交；缺失或乱序（重复 partNumber）→ 结构化参数错误；etag 校验失败 → S3 InvalidPart 透传为单项错误。
- **abort 语义（评审修正）**：幂等承诺改写为「该 uploadId 下不存在未完成分片」（已取消/已完成两种情况都为真）；文档明示「abort 成功 ≠ 对象未产生，终态以 metadata 为准」；complete 收到 NoSuchUpload 时报错文案写明「可能已成功，查 metadata 确认」（重试语义）。
- **同 partNumber 并发**：明写「无顺序保证，调用方不得并发写同一 partNumber」（后传覆盖措辞删除）。
- part 下限 5MiB；partSizeMiB 默认 10、clamp 5..5120。
- `uploadLimits`：maxBytes 读 **`server.blob_upload_max_bytes`**（既有键，可配 ≥5GiB）；maxPartBytes 读新键 `blob.upload_part_max_bytes`；multipartSupported = 后端能力。**文档明示**：multipart 走预签名 URL 不经宿主，maxBytes 对 multipart 是**咨询值**（直传 PUT 才有服务端硬顶）。
- orphan multipart（传一半弃掉不 abort）：文档依赖桶 lifecycle 规则 AbortIncompleteMultipartUpload；abort 幂等已保证主动清理路径。
- `uploadId` 脱敏：插件 REST 错误串剥 query；日志不打 uploadId。

### 3.4 REQ-B · list（ABI 14）

- 槽位 `list(handle, op)`；op = `{prefix?, delimiter?, maxKeys?, token?, includeVersions?}`；`bucket` opt **不接受**——显式参数错误（现架构一后端=一桶，不静默丢弃）。
- maxKeys 默认 1000、上限 1000；非法值（非整数/越界）参数错误，不钳制。
- **token（R8）**：载荷 `{v, tenant, name, kind, after}`（local）或 `{v, tenant, name, s3token}`（s3）包 base64；身份不匹配 / 解码失败 / 字段缺失 → 参数错误；无 TTL。objects.length 可小于 maxKeys（sidecar 过滤计入已访问数），翻页以 isTruncated 为准（契约写明）。
- **local 实现**：core trait 新方法（非 ABI）；递归 walk（每层 read_dir 后 **UTF-8 字节序** sort，禁 locale collation）；delimiter="/" 子目录折叠进 prefixes 不深入；游标记 `(kind, key)`（objects/prefixes 混合序）+ after 比较与排序严格同序；达 maxKeys 即停（内存 O(页大小)）。**过滤规则**：`.ct`/`.filename` 仅当同目录存在对应 base 文件才视为 sidecar 跳过（防误删 `cert.ct` 真实对象）；`.oj-tmp-upload-*` 残骸一律过滤。
- **s3 实现**：REST ListObjectsV2（原生参数透传）；`includeVersions` → `GET ?versions`，`<Version>` 与 `<DeleteMarker>` 兄弟元素按出现顺序配对提取（金样本锁定）。
- **弱一致契约分后端表述**：local 游标 → 无重复、可能漏；s3 原生 token → 可能重复（翻页中删除重出）也可能漏，上层建索引按 key upsert 去重。token 与后端绑定，跨后端必为参数错误。
- includeVersions=true 对 local → 当前视图（不报错，REQ 明文）。

### 3.5 REQ-C · buckets/bucketInfo/metadata/versions（ABI 14）

- 四槽位 op JSON；尽力而为：`bucketInfo`/`metadata` 出参 `errors:[{field,code,message}]` 单项失败不炸整调用（bucketInfo 三探测全打 = 每次 3 个 REST，api-manual 标注成本）。
- **local**：`metadata` = stat + `.ct` sidecar（etag/storageClass/checksums → errors 逐项 `not_supported`）；`buckets` = `[{name:"default"}]`；`bucketInfo` = `{versioning:"Unknown", errors:[not_supported]}`；`versions` = `[]`。
- **s3**：`buckets` = GET /；`bucketInfo` = ?versioning / ?encryption / ?lifecycle 三探测（404/Unsupported → errors）；`metadata` = REST HEAD（x-amz-meta-* 全量回显，键保留原样；无元数据 userMetadata = `{}`）；`versions` = GET ?versions&prefix=key。
- **不存在口径（评审裁决，修需求验收 6）**：buckets/bucketInfo/metadata 对不存在对象/桶 → `not_found` throw；**versions 恒返回列表口径**——key 不存在或未开版本 → `[]`（S3 天然语义，验收 5 胜出）。
- 元数据不含任何 URL 字段（L1 断言）。

### 3.6 REQ-E · url TTL/disposition（ABI 14）

- 槽位 `url_ex(handle, key, op)`，op = `{expiresIn?, disposition?, fileName?}` 或 `{"kind":"caps"}`（**能力探测走同槽**，Err → 宿主回落默认值——既有 Err=不支持 惯例；不作宿主硬编码）。
- **expiresIn 校验在 host op 层**（30/604801/1.5/"60" 四用例进 L1-local CI）：整数且 60..=604800 否则参数错误；缺省 900。
- s3：`path_url(key)` + `response-content-disposition`（RFC 6266，filename + filename* UTF-8）→ `AwsAuthorizer::sign(GET, url, expires)`。
- local：任一 opts 字段存在 → `not_supported` throw（不裸链冒充）；无 opts 走现行 `url()`。
- 审计：`{backend, ttl, disposition}`，不打签名 URL 全文。

## 4. 错误类别契约（评审新增，插件侧分类）

FFI 错误是自由文本——**分类判据放插件侧**（插件有类型化错误），宿主不猜字符串。blob 轴错误串统一前缀：

```
blob:notfound: <detail>   — 404 NoSuchKey（ping 判 ok）
blob:nobucket: <detail>   — 404 NoSuchBucket（ping 判不 ok）
blob:auth: <detail>       — 401/403（ping 单列；批量整批 throw）
blob:throttled: <detail>  — 5xx/SlowDown（批量单项失败）
blob:net: <detail>        — 连接/超时类（ping 不 ok；批量整批 throw）
blob:param: <detail>      — 调用方参数错
（无前缀 = 插件旧版/透传，宿主按 net 处理——保守降级）
```

宿主侧统一映射：批量整批性判据（auth/net → throw 带已完成前缀）、ping 分类、list token 错误映射。JS 信封：`{ok:false,error:{code,message}}` → throw Error(.code)（R11）。

## 5. 测试与验证

**结构（评审修正）**：
- **`tests/plugins/mini-blob` 新夹具**（仿 mini-kv 家族，blob 轴内存 stub）：register/替换/注销/租户隔离/ping 分类/配额/name_conflict/关闭态/unregister-not_found 全部 L1 进 CI——REQ-A 不再依赖 env-gated 腿才有回归防护。
- **L1 local**（`src/bridge/blob_tests.rs` 同形，`tokio::test(flavor="current_thread")`；涉 JsRuntime 一律 current_thread）：list 全语义（**10005 对象 std::fs 直接播种**，11 页 BTreeSet 对账；仅 2-3 对象走真 put 验 sidecar 过滤）、metadata/buckets、批量同序+整批 throw（bind-then-drop refused 端口）、url opts not_supported、E3 四非法值、url_caps、C4 无 URL 字段断言。
- **L1 s3 腿**（gate 照抄 `real_s3_roundtrip_via_vtable` 形态，multi_thread 可沿用——不涉 JsRuntime）：put/get/list 全参/multipart 全生命周期（12MiB 2 段 complete 字节一致、multipartParts 跳段、abort 幂等 + **GET ?uploads 断言无残留**（测试内用同款最小签名助手））/metadata user meta/buckets/bucketInfo versioning/url_ex X-Amz-Expires=60 与 604800 + disposition/动态注册真凭据链路（A1 secretRef + SECRET_OPEN 审计断言）/token 篡改真用例。
- **`OJ_TEST_S3_VER`**（新 env gate，指开版本桶）：版本腿（B4/C5）——put→overwrite→delete 后断言 DeleteMarker 条目、versionId 唯一、isLatest 唯一倒序；XML 金样本单元同时锁静态形态。
- **C3 access_denied 腿**：MinIO 低权限用户（readonly），metadata/bucketInfo errors 有 field/code。
- **单元**：token 编解码/身份绑定/篡改、disposition RFC6266 编码、错误前缀分类表驱动、XML 金样本、配额 TOCTOU（并发 register stub 门控）、替换语义（oneshot 门控 stub：挂起 A→替换→放行 A 断言旧实例；确定性无竞态，禁 sleep-to-race）、批量并发度用 AtomicUsize 峰值计数（禁计时断言）。
- **回归网**：mini 夹具家族 + blob_tests.rs 既有 15+ 用例零回归 = FfiBlobBackend 改造的显式验收项。
- **A2 形态**：「换密钥」用坏密钥注册（无需第二把真 AK/SK）；并发不混用走 stub 门控单测，不做 e2e 时序。
- **验收改写（需求回复稿）**：B6/F5 内存断言 → 功能代理（maxKeys 逐页截断+token 继续 / local multipart 立即 not_supported 不读字节）；F2 → multipartParts 列出已完成 part 且 complete 接受跳段；A2 → 新请求立即新凭据+在途不混用；REQ-A5/6 versions 口径统一 `[]`。
- **MinIO**：复用 `poc-minio` 实例（http://192.168.65.2:9000，minioadmin/minioadmin；`oj-test` 主腿桶不开版本 + `oj-test-versions` 开版本——`OJ_TEST_S3` / `OJ_TEST_S3_VER` 双 gate）；key 一律带 run 前缀沿用 `oj-test/{pid}` 模式；分布式专家两条实证腿（坏端点 timeout 行为、30x 重定向）各加一条 env-gated 用例。
- **门禁**：`cargo fmt --check` + `cargo clippy --release --workspace --all-targets -- -D warnings` + `cargo test --release --workspace`（含 `-p xtask` devkit 契约）；ABI 14 后先 `cargo xtask build`。

## 6. 风险

| 风险 | 缓解 |
|---|---|
| ABI bump 全插件重编 | 既有同产物规则 + 严格相等门禁防混装；mini 家族编译期取 ABI 自动跟版 |
| s3 REST XML 提取脆 | R7 金样本 fixture + 200-Error-body 硬规则 + 状态码分类表驱动 |
| 动态后端坏端点放大（2-worker runtime） | 显式收紧 timeout/retry（§3.1）；SSRF 底线拒绝 loopback/metadata |
| 热重载/进程生命周期 | 注册表进程级 Extras 注入（实施首步验证 app.rs:1911） |
| FFI 错误文本分类漂移 | §4 插件侧前缀契约，宿主不猜字符串 |
| list 大桶内存 | 全路径分页截断；objects.length < maxKeys 契约化 |
| MinIO 与 AWS 探测差异 | env-gated 以 MinIO 为准；差异进 errors 尽力而为口径 |
| REQ-D 幂等语义 vs 验收 | R5 已裁，回复稿修正 |

## 7. 需求包回复稿需声明的偏离（汇总）

1. REQ-A 验收 2 措辞（新请求立即新凭据 + 在途不混用；不承诺旧请求立即失败）
2. REQ-A 验收「换密钥立即失效」的粒度 = 单 op 一致（非请求级绑定）
3. REQ-B 验收 3「过期」→「篡改/非法」（无 TTL 设计）；`bucket` opt 不支持（显式参数错误）
4. REQ-B6/F5/F2 内存与客户端断言 → 功能代理口径
5. REQ-C 验收 6 versions 半边 → `[]` 口径（验收 5 胜出）
6. REQ-D 验收 1 → 幂等 ok:true 口径；「批间串行」删除（单批实现）；Multi-Object Delete 后置
7. REQ-F §3.1 接口修正（initiate 只回 uploadId + uploadPartUrl）——协议级纠错
8. REQ-F maxBytes 对 multipart 为咨询值（预签名不经宿主）
9. 错误统一形状 `{code,message}` 落地为 JS Error `.code` 属性 + message 前缀
10. 租户「卸载清理」为空集（oj 无租户生命周期；清理 = unregister + 进程退出）
