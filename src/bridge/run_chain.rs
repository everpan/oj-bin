// resolve_relative / resolve_alias 一并导出：oj build 的导入实化用**同一份探针**，
// 使 dev 与 release 对同一 specifier 命中同一文件（dev 能跑 release 炸的一类缺陷）。
// 模块索引：源码树 → 模块根 → 模块名 / URL 前缀。运行期（别名解析）与构建期（导入实化、
// 路由、检查）共用同一份发现结果，避免「dev 认、build 不认」的分叉。
/// 构造器 LIMIT 配置（`db_query:` 段；v0.1.20）——config 与装配层都要用。
// boot_runtime / spawn_runtime 供池外入口（oj test 运行时 / worker 线程）复用。
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use deno_core::error::CoreError;
use deno_core::{JsRuntime, ModuleSpecifier};

use super::db::DataAccessor;
use super::http::RequestInfo;
use super::kv::KVStore;
use super::loader::HandlerStore;
use super::named_registry::NamedRegistry;
use super::registry::SchemaRegistry;

use super::sessions::*;
use super::state::*;
use super::{Bridge, Capture};

impl Bridge {
    /// 构造 Bridge（依赖倒置：传入接口而非具体实现）。
    /// 传入的 db 注册为 dbs["default"]，等价于 DB("default")，无需额外配置。
    pub fn new(db: Arc<dyn DataAccessor>, kv: Arc<dyn KVStore>) -> Self {
        Self::with_opts(db, kv, SchemaRegistry::new(), false)
    }

    /// 含 schema 注册表与 inspector 开关的构造（单 db，注册为 "default"）。
    pub fn with_opts(
        db: Arc<dyn DataAccessor>,
        kv: Arc<dyn KVStore>,
        registry: SchemaRegistry,
        inspect: bool,
    ) -> Self {
        Self::with_dbs(
            HashMap::from([("default".to_string(), db)]),
            kv,
            registry,
            inspect,
        )
    }

    /// 全量命名 DB 构造期注入（DBAccessors + default 回落）。
    /// 须在构造期给定全量：StableState 一经 runtime 池共享即不可变。
    pub fn with_dbs(
        dbs: HashMap<String, Arc<dyn DataAccessor>>,
        kv: Arc<dyn KVStore>,
        registry: SchemaRegistry,
        inspect: bool,
    ) -> Self {
        Self::with_dbs_and_loader(dbs, kv, registry, inspect, None, Extras::default())
    }

    /// 全量命名 DB + 模块加载器构造（oj server 专用路径，T10/T11 装配消费）。
    /// extras：可选能力（blob/es）单一扩展点。
    pub fn with_dbs_and_loader(
        mut dbs: HashMap<String, Arc<dyn DataAccessor>>,
        kv: Arc<dyn KVStore>,
        registry: SchemaRegistry,
        inspect: bool,
        loader: Option<Arc<super::module_loader::LoaderShared>>,
        extras: Extras,
    ) -> Self {
        // 防御：无 "default" 键时取任一实例补位（JS 侧 db = DB("default")）。
        if !dbs.contains_key("default")
            && let Some(first) = dbs.values().next().cloned()
        {
            dbs.insert("default".to_string(), first);
        }
        // 跨请求事务会话：配置与注册表分开接（装配层可注入已存在的注册表，
        // 使热更前后同源——会话是进程级资源，不能因一次 reload 就重开表）。
        let db_session_cfg = extras
            .db_session
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_policy::DbSessionSection::default()));
        let audit_section = extras.audit_section.clone().unwrap_or_default();
        let audit_store = extras
            .audit
            .clone()
            .unwrap_or_else(|| Arc::new(super::audit::AuditStore::new(&audit_section)));
        let tx_sessions = extras.tx_sessions.clone().unwrap_or_else(|| {
            Arc::new(super::db_session::TxSessionRegistry::new(
                (*db_session_cfg).clone(),
                audit_store.clone(),
            ))
        });
        let exec_sessions = extras.exec_sessions.clone().unwrap_or_default();
        let export_section = extras.export_section.clone().unwrap_or_default();
        let export_registry = extras
            .export_registry
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_export::ExportRegistry::new(&export_section)));
        let import_section = extras.import_section.clone().unwrap_or_default();
        let import_registry = extras
            .import_registry
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_import::ImportRegistry::new(&import_section)));
        let mgmt_section = extras
            .mgmt_section
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_policy::MgmtSection::default()));
        let mgmt_axes = extras
            .mgmt_axes
            .clone()
            .unwrap_or_else(|| Arc::new(HashMap::new()));
        let mgmt = extras.mgmt.clone().unwrap_or_else(|| {
            Arc::new(super::mgmt::MgmtRegistry::new(
                mgmt_section.max_entries,
                mgmt_section.max_per_owner,
            ))
        });
        let predict_section = extras.predict_section.clone().unwrap_or_default();
        let predict_axes = extras
            .predict_axes
            .clone()
            .unwrap_or_else(|| Arc::new(HashMap::new()));
        let predict_cancelled = extras
            .predict_cancelled
            .clone()
            .unwrap_or_else(|| Arc::new(super::predict::CancelledTicketRegistry::new()));
        let vector_section = extras.vector_section.clone().unwrap_or_default();
        let vector_axes = extras
            .vector_axes
            .clone()
            .unwrap_or_else(|| Arc::new(HashMap::new()));
        let vector_progress = extras
            .vector_progress
            .clone()
            .unwrap_or_else(|| Arc::new(super::vector::VectorProgressRegistry::new()));
        let secret_keys = extras.secret_keys.clone();
        // 缺省（oj test / 嵌入式直构造）= disabled()：register 族全部
        // not_supported / plugin_missing，静态后端不受影响。
        let blob_dynamic = extras
            .blob_dynamic
            .clone()
            .unwrap_or_else(super::blob_dynamic::BlobDynamicRegistry::disabled);
        let blob_upload_limits = extras
            .blob_upload_limits
            .unwrap_or((1024 * 1024 * 1024, 5 * 1024 * 1024 * 1024));
        // 每代装配槽：装配层穿参（Extras.assembly，跨 Bridge 单实例）优先；
        // 缺省 = registry 参数 + Extras fallback 字段包初代（oj test / 嵌入式形态）。
        let assembly: AssemblySlot = match extras.assembly.clone() {
            Some(slot) => slot,
            None => Arc::new(std::sync::RwLock::new(Arc::new(PerGenAssembly {
                registry: Arc::new(registry),
                modules: extras.modules.clone(),
                sql_guard: extras.sql_guard,
                ownership_deny: extras.ownership_deny,
                allow_as_tenant: extras.allow_as_tenant,
            }))),
        };
        let stable = Arc::new(StableState {
            kv,
            dbs,
            assembly,
            loader,
            module_index: extras.module_index,
            seq_ensured: std::sync::Mutex::new(std::collections::HashSet::new()),
            blobs: extras
                .blobs
                .unwrap_or_else(|| Arc::new(super::blob::BlobRegistry::new())),
            bus: extras
                .bus
                .unwrap_or_else(|| Arc::new(super::bus::Bus::new())),
            es: extras.es,
            plugins: extras.plugins,
            db_override: extras.db_override,
            query_limits: extras.query_limits,
            sql_trace: extras.sql_trace,
            boot: extras.boot,
            input_contracts: extras.input_contracts,
            jwt: extras.jwt,
            oidc: extras.oidc,
            sso: extras.sso,
            kafkas: extras
                .kafkas
                .unwrap_or_else(|| Arc::new(NamedRegistry::new())),
            rabbits: extras
                .rabbits
                .unwrap_or_else(|| Arc::new(NamedRegistry::new())),
            tasks_flag: extras.tasks_flag,
            sql_memo: Mutex::new(HashMap::new()),
            mail: extras.mail,
            ldap: extras.ldap,
            db_access: extras.db_access.unwrap_or_default(),
            db_client: extras.db_client.unwrap_or_default(),
            db_session: db_session_cfg,
            client_dbs: extras
                .client_dbs
                .unwrap_or_else(|| Arc::new(super::client_db::ClientDbRegistry::new(16))),
            tx_sessions,
            audit_section,
            audit: audit_store,
            exec_sessions,
            export_section,
            export_registry,
            import_section,
            import_registry,
            mgmt_section,
            mgmt_axes,
            mgmt,
            predict_section,
            predict_axes,
            predict_cancelled,
            vector_section,
            vector_axes,
            vector_progress,
            secret_keys,
            blob_dynamic,
            blob_upload_limits,
            db_access_rt: extras
                .db_access_rt
                .unwrap_or_else(|| Arc::new(Mutex::new(HashMap::new()))),
            db_backend: extras
                .db_backend
                .unwrap_or_else(|| Arc::new(super::db_backend::DbBackendRegistry::builtin())),
            config_dir: extras
                .config_dir
                .unwrap_or_else(|| Arc::new(std::path::PathBuf::from("."))),
            vars: extras.vars,
            js_heap_limit: extras.js_heap_limit,
            fs: extras.fs,
            platform: extras.platform,
            exec: extras.exec,
            reload: extras.reload,
            dispatch: extras
                .dispatch
                .unwrap_or_else(|| Arc::new(super::dispatch_bridge::DispatchSlot::new())),
            generic_axes: extras.generic_axes.unwrap_or_default(),
            oj_info: extras
                .oj_info
                .unwrap_or_else(|| Arc::new(serde_json::json!({}))),
            work: extras.work,
            chrome: extras.chrome,
        });
        // mail 结果回调（HostContext.deliver，无状态 extern "C"）经进程级弱引用路由到本后端：
        // 存结果 + 本地扇出。未配置 mail 时不挂（上送被明确丢弃并告警）。
        if let Some(m) = &stable.mail {
            super::mail::install_mail_deliver(m);
        }
        // KillSwitch 先于池构造：池在 boot 期要 arm 它（TLA 死循环的唯一兜底）。
        let kill = super::runtime::KillSwitch::spawn();
        let pool = super::runtime::RuntimePool::new(stable.clone(), inspect, kill.clone());
        Self {
            pool,
            handlers: HandlerStore::from_env(),
            inspect,
            kill,
        }
    }

    /// 替换 handler 仓库（生产用嵌入 map，开发用 FS 热重载）。
    pub fn set_handlers(&mut self, handlers: HandlerStore) {
        self.handlers = handlers;
    }

    /// StableState 句柄（worker plane 的线程内取源入口：worker 线程 `(make)()` 得
    /// Bridge → `stable()` 取共享状态 → drop Bridge；生产装配侧持 Backend::stable 单源）。
    pub fn stable(&self) -> Arc<StableState> {
        self.pool.stable().clone()
    }

    /// StableState 句柄（测试内省用；委托 `stable`）。
    #[cfg(test)]
    pub(crate) fn stable_for_test(&self) -> Arc<StableState> {
        self.stable()
    }

    /// 取 inspector 句柄（若以 inspect=true 构造且已有 checkout 的 runtime 持有时可用）。
    /// 此处提供便捷构造 inspector server 的能力：需先 checkout 一个 runtime 并取其 inspector。
    pub fn inspect(&self) -> bool {
        self.inspect
    }

    /// 执行 handler 源码并驱动 event loop 至所有 Promise 落定。
    /// 从池借出 runtime，重置 per-request 状态，执行，归还。
    pub async fn run(&self, source: &str) -> Result<Capture, CoreError> {
        self.run_with(source, RequestInfo::default()).await
    }

    /// 带请求上下文执行。
    pub async fn run_with(&self, source: &str, req: RequestInfo) -> Result<Capture, CoreError> {
        // boot 失败（含超时）→ CoreError：run_with 无超时语义，不引入 RunError。
        let mut rt = match self
            .checkout_reset(req, None, &self.pool.stable().assembly_snapshot())
            .await
        {
            Ok(rt) => rt,
            Err(e) => return Err(CoreError::from(std::io::Error::other(e.to_string()))),
        };
        let result =
            super::runtime::run_to_completion(&mut rt, "handler.js", source.to_string()).await;
        // 仅成功执行（已轮询 event loop）的 runtime 才归还；失败的可能 isolate 损坏，直接丢弃。
        match result {
            Ok(()) => {
                let cap = Self::read_capture(&rt);
                Self::finalize_tx(&rt).await;
                self.pool.checkin(rt);
                Ok(cap)
            }
            Err(e) => Err(e),
        }
    }

    // ----- 执行管道复用辅助 -----

    /// 借出 runtime 并重置 per-request 状态（不武装看门狗）。
    /// boot 失败 → `RunError`（绝不 panic：调用方可能在 actor 请求线程上，panic 会
    /// 永久杀死该 worker）。
    pub(crate) async fn checkout_reset(
        &self,
        req: RequestInfo,
        module: Option<&ModuleCtx>,
        assembly: &Arc<PerGenAssembly>,
    ) -> Result<JsRuntime, RunError> {
        let rt = self.pool.checkout().await?;
        let stable = self.pool.stable().clone();
        {
            let op_state = super::runtime::op_state(&rt);
            let mut g = op_state.borrow_mut();
            {
                let rs = g.borrow_mut::<ReqState>();
                rs.reset(req);
                // http.module {name, version} 与 Rust 侧授信面（归属守卫/bound_db/
                // 平台特权换装）同源于 ModuleCtx——唯一写点，两者恒同生同灭。
                rs.module = module.map(|c| c.name.clone());
                rs.module_version = module.map(|c| c.version.clone());
                debug_assert_eq!(rs.module.is_some(), rs.module_version.is_some());
                // 快照钉请求（v0.1.122）：与 module 同源（run_module 先取的同一 Arc），
                // 请求全程持单代——请求中途换代不混代，guard/query 读 ReqState.assembly。
                rs.assembly = Some(assembly.clone());
            }
            // fs 轴第二道防线按模块特权级换装（ojm 批次，设计稿 §1.6）：特权模块
            // （ReqState.module ∈ platform.modules）的 read/write 授权面 =
            // fs.root ∪ trusted_paths；非特权 = 既有 fs.root 单集合（行为不变）。
            // 门面裁决在 super::fs::op_fs_resolve（特权判定 + trusted 集合放行），此处保证
            // deno op 自身的权限检查与之同口径——trusted 路径的可及性缺这步会被
            // deno_permissions 拒掉。池中归还的 runtime 仍带上一请求的容器；所有
            // 借出路径（HTTP/run_with/任务/WS/内省，含 inspector 挂载前借出）都先经
            // 本函数重置，特权容器不跨请求生效。
            g.put(super::fs::container_for_module(
                stable.fs.as_deref(),
                stable.platform.as_deref(),
                module.map(|c| c.name.as_str()),
            ));
            // 资源回收门禁（评审 CRITICAL，v0.1.78）：借出重置时兜底清空 ResourceTable，
            // 防御 runtime 被异常路径丢弃未走 checkin 的情形；覆盖 ExecHandleResource::close
            // 同步 kill_tree，杜绝跨请求/租户泄漏子进程/句柄 + next_rid 回绕 panic。
            {
                let rids: Vec<deno_core::ResourceId> =
                    g.resource_table.names().map(|(rid, _)| rid).collect();
                for rid in rids {
                    if let Ok(resource) = g.resource_table.take_any(rid) {
                        resource.close();
                    }
                }
            }
        }
        Ok(rt)
    }

    /// 借出 runtime、重置状态并武装看门狗（KillSwitch）。
    /// 用 v8::IsolateHandle（Send+Sync 跨线程句柄）而非裸指针：OwnedIsolate 包装地址 ≠ 真实
    /// isolate 指针，手转裸指针再跨线程 terminate 会解引用垃圾地址（SIGSEGV）。
    pub(crate) async fn checkout_armed(
        &self,
        req: RequestInfo,
        timeout: std::time::Duration,
        module: Option<&ModuleCtx>,
        assembly: &Arc<PerGenAssembly>,
    ) -> Result<JsRuntime, RunError> {
        let mut rt = self.checkout_reset(req, module, assembly).await?;
        let handle = rt.v8_isolate().thread_safe_handle();
        self.kill.arm(handle, timeout);
        Ok(rt)
    }

    /// 启动期预热：借出一个 runtime（从而跑完 ext_boot）并归还，失败返回 `Err`。
    ///
    /// 用途：把 boot 的错误前移到装配期。**必须显式调用** —— 运行期首次 checkout 才 boot，
    /// 若只依赖启动期内省的间接失败，线程 panic 会被 `routes::bridge_introspector` 的
    /// `join()` 吞成路由 failure，而路由 failure 在装配层只 warn 不致命（路由全空、服务照常监听）。
    pub async fn prewarm(&self) -> Result<(), RunError> {
        let rt = self
            .checkout_reset(
                RequestInfo::default(),
                None,
                &self.pool.stable().assembly_snapshot(),
            )
            .await?;
        self.pool.checkin(rt);
        Ok(())
    }

    /// 取 inspector 句柄（`inspect=true` 构造时有效；否则 None）：借出一个 runtime（已完成
    /// boot）取句柄后立即归还。
    ///
    /// 借出**必须**走 `checkout_reset`（非裸 `pool.checkout`）：池中归还的 runtime 仍带
    /// 上一请求的 OpState，若那是特权请求，残留的特权 PermissionsContainer 会被挂上的
    /// 调试器求值触达。checkout_reset 以 `module=None` 重置，容器即非特权基线形态。
    pub async fn inspector(&self) -> Option<Rc<deno_core::JsRuntimeInspector>> {
        if !self.inspect {
            return None;
        }
        let rt = self
            .checkout_reset(
                RequestInfo::default(),
                None,
                &self.pool.stable().assembly_snapshot(),
            )
            .await
            .ok()?;
        let insp = rt.inspector();
        self.pool.checkin(rt);
        Some(insp)
    }

    /// 请求收尾：未完结的活跃事务保底回滚（checkin 前调用；错误吞掉只告警，
    /// sqlx Transaction drop 亦会释放连接）。JS 侧正常路径已显式 commit/rollback。
    pub(crate) async fn finalize_tx(rt: &JsRuntime) {
        let t = {
            let op_state = super::runtime::op_state(rt);
            let mut g = op_state.borrow_mut();
            g.borrow_mut::<ReqState>().tx.take()
        };
        if let Some(t) = t {
            match t.session.lock().await.rollback().await {
                Ok(()) => eprintln!(
                    "warn: open transaction on db '{}' rolled back at request end",
                    t.db
                ),
                Err(e) => eprintln!(
                    "warn: open tx on db '{}' rollback failed at request end: {e}",
                    t.db
                ),
            }
        }
    }

    /// 读取当前 runtime 的 per-request 响应捕获。
    pub(crate) fn read_capture(rt: &JsRuntime) -> Capture {
        let op_state = super::runtime::op_state(rt);
        // 与 baseline 一致走「共享借用」：帧池 worker（frame_pool.rs）会持有 OpState 的共享
        // 借用跨调用进入此处，故此处不得用 borrow_mut；流式字段用 ReqState 内的 RefCell 取走。
        let g = op_state.borrow();
        let rs = g.borrow::<ReqState>();
        // 流式：移出接收端；丢弃写入端（或触发心跳停止）以在 handler 返回后关闭流。
        // 若 handler 未显式 op_stream_end，此处丢弃 tx 同样关流；心跳任务经 Notify 退出。
        let (tx, rx, stop) = (
            rs.stream_tx.borrow_mut().take(),
            rs.stream_rx.borrow_mut().take(),
            rs.stream_heartbeat_stop.borrow_mut().take(),
        );
        if let Some(s) = stop {
            s.notify_one();
        }
        drop(tx);
        Capture {
            status: rs.status,
            headers: rs.headers.clone(),
            body: rs.response.clone().unwrap_or_default(),
            stream: rx,
            raw: rs.raw,
        }
    }

    /// 按名执行已加载的 handler（热重载走 HandlerStore）。
    pub async fn run_named(&self, name: &str) -> Result<Capture, CoreError> {
        let src = self.handlers.get(name).ok_or_else(|| {
            CoreError::from(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("handler '{name}' not found"),
            ))
        })?;
        self.run(&src).await
    }

    /// 带超时熔断的执行：到期经 V8 terminate_execution 终止（跨线程安全），
    /// 该 runtime 不归还池，返回 `RunError::Timeout`（408 语义）。
    pub async fn run_with_timeout(
        &self,
        source: &str,
        req: RequestInfo,
        timeout: std::time::Duration,
    ) -> Result<Capture, RunError> {
        self.run_ws(source, req, timeout).await.map(|o| o.capture)
    }

    /// WS 帧执行：同 run_with_timeout，额外带出 ws.send 收集与 ws.close 置位。
    pub async fn run_ws(
        &self,
        source: &str,
        req: RequestInfo,
        timeout: std::time::Duration,
    ) -> Result<WsOutcome, RunError> {
        let mut rt = self
            .checkout_armed(req, timeout, None, &self.pool.stable().assembly_snapshot())
            .await?;
        let result =
            super::runtime::run_to_completion(&mut rt, "handler.js", source.to_string()).await;
        if self.kill.disarm() {
            // runtime 已被 terminate，不可复用，直接丢弃（不 checkin）。
            return Err(RunError::Timeout);
        }
        // PR-4：堆限额触发（isolate 已被 terminate；checkin 会丢弃，不回池）。
        if super::runtime::heap_guard_fired(&rt) {
            return Err(RunError::Oom {
                limit: self.pool.stable().js_heap_limit.unwrap_or(0),
            });
        }
        result.map_err(RunError::Core)?;
        let (sends, close) = {
            let op_state = super::runtime::op_state(&rt);
            let g = op_state.borrow();
            let rs = g.borrow::<ReqState>();
            (rs.ws_sends.clone(), rs.ws_close.clone())
        };
        let capture = Self::read_capture(&rt);
        Self::finalize_tx(&rt).await;
        self.pool.checkin(rt);
        Ok(WsOutcome {
            capture,
            sends,
            close,
        })
    }

    /// WS 会话建立：借出 runtime（不还池，交给 `WsSession` 持有）、注入连接期
    /// driver——import ws.ts（default 导出钩子对象）→ 装 `__ws_hooks`/`__ws_call`/
    /// `sess` 代理 → 经 json.ok 回报钩子清单。四钩子全缺 → Err（一刀切契约：失败要显式）。
    /// 每帧调用契约见 frame_pool 的 `ws_event`；`__ws_call` 内建 try/catch → error()
    /// 兜底，`finally` 把 `__sess` 快照经 `Deno.core.ops.op_ws_sess_set` 交还
    /// （sess.state 外置；driver 是 file: side-module，deno_core 0.411 禁止其
    /// `import "ext:core/ops"`，故走 Deno.core.ops 直呼）。
    pub async fn ws_connect(&self, ws_file: &std::path::Path) -> Result<WsSession, RunError> {
        let spec = super::module_loader::versioned_specifier(ws_file)
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e))))?;
        let code = format!(
            "const h = (await import(\"{spec}\")).default ?? {{}};\n\
             const fns = {{}};\n\
             for (const k of [\"upgrade\", \"connection\", \"message\", \"close\", \"error\"])\n\
               fns[k] = typeof h[k] === \"function\" ? h[k] : null;\n\
             globalThis.__ws_hooks = fns;\n\
             globalThis.__sess = null;\n\
             globalThis.sess = {{\n\
               get id() {{ return globalThis.__ws_conn; }},\n\
               get state() {{ return globalThis.__sess ?? (globalThis.__sess = {{}}); }},\n\
               set state(v) {{ globalThis.__sess = v; }},\n\
               binSet(k, b) {{ return Deno.core.ops.op_ws_bin_set(k, b, globalThis.__ws_conn); }},\n\
               binGet(k) {{ return Deno.core.ops.op_ws_bin_get(k, globalThis.__ws_conn); }},\n\
             }};\n\
             globalThis.__ws_call = async (conn, ev) => {{\n\
               const fn = globalThis.__ws_hooks[ev];\n\
               if (!fn) return;\n\
               try {{ await fn(); }} catch (e) {{\n\
                 const onErr = globalThis.__ws_hooks.error;\n\
                 if (onErr && ev !== \"error\") await onErr(e); else throw e;\n\
               }} finally {{\n\
                 try {{ Deno.core.ops.op_ws_sess_set(globalThis.__sess === undefined ? null : globalThis.__sess); }} catch {{}}\n\
               }}\n\
             }};\n\
             json.ok({{ upgrade: !!fns.upgrade, connection: !!fns.connection, message: !!fns.message,\n\
                        close: !!fns.close, error: !!fns.error }});\n"
        );
        let driver_spec = deno_core::ModuleSpecifier::parse("file:///oj/ws_connect.js")
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e.to_string()))))?;
        let mut rt = self
            .checkout_armed(
                RequestInfo::default(),
                WS_CONNECT_TIMEOUT,
                None,
                &self.pool.stable().assembly_snapshot(),
            )
            .await?;
        // 顺序同 run_side_driver（0.410 签名）：mod_evaluate 先启动、驱动 event loop、
        // 再 await 求值 future 取 TLA/import 错误。
        let result: Result<(), CoreError> = async {
            let id = rt.load_side_es_module_from_code(&driver_spec, code).await?;
            let eval = rt.mod_evaluate(id);
            rt.run_event_loop(deno_core::PollEventLoopOptions::default())
                .await?;
            eval.await?;
            Ok(())
        }
        .await;
        if self.kill.disarm() {
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            return Err(RunError::Timeout); // runtime 丢弃（会话建立失败，无从交接）
        }
        if let Err(e) = result {
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            return Err(RunError::Core(e)); // 文件缺失/转译/求值错误原样带出
        }
        let cap = Self::read_capture(&rt);
        Self::finalize_tx(&rt).await;
        let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap_or_default();
        let d = &v["data"];
        let has_hook = ["connection", "message", "close", "error"]
            .iter()
            .any(|k| d[k].as_bool() == Some(true));
        if !has_hook {
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            return Err(RunError::Core(CoreError::from(std::io::Error::other(
                format!(
                    "ws handler '{}' must export at least one of \
                     connection/message/close/error (via default export)",
                    ws_file.display()
                ),
            ))));
        }
        Ok(WsSession {
            rt,
            kill: Arc::clone(&self.kill),
        })
    }

    /// 池化任务会话建立（PRD v2 §6.3）：借出 runtime（不还池，交给 TaskPool Worker 持有），
    /// driver import 任务模块 → 装配 `__task_hooks`/`__task_call` → **执行 setup** →
    /// 经 json.ok 回报三钩子存在性。钩子为**命名导出**（setup/loop_body/teardown），
    /// 模块作用域即任务 ctx（FR-EP-003/004）。管道与 ws_connect 同构（装配期一次性）。
    pub async fn task_connect(&self, task_file: &std::path::Path) -> Result<TaskSession, RunError> {
        let spec = super::module_loader::versioned_specifier(task_file)
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e))))?;
        let code = format!(
            "const m = await import(\"{spec}\");\n\
             const fns = {{}};\n\
             for (const k of [\"setup\", \"loop_body\", \"teardown\"])\n\
               fns[k] = typeof m[k] === \"function\" ? m[k] : null;\n\
             globalThis.__task_hooks = fns;\n\
             globalThis.__task_call = async (name) => {{\n\
               const fn = globalThis.__task_hooks[name];\n\
               if (!fn) throw new Error(\"task hook '\" + name + \"' not exported\");\n\
               await fn();\n\
             }};\n\
             if (fns.setup) await fns.setup();\n\
             json.ok({{ setup: !!fns.setup, loop_body: !!fns.loop_body, teardown: !!fns.teardown }});\n"
        );
        let driver_spec = deno_core::ModuleSpecifier::parse("file:///oj/task_connect.js")
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e.to_string()))))?;
        let mut rt = self
            .checkout_armed(
                RequestInfo::default(),
                WS_CONNECT_TIMEOUT,
                None,
                &self.pool.stable().assembly_snapshot(),
            )
            .await?;
        let result: Result<(), CoreError> = async {
            let id = rt.load_side_es_module_from_code(&driver_spec, code).await?;
            let eval = rt.mod_evaluate(id);
            rt.run_event_loop(deno_core::PollEventLoopOptions::default())
                .await?;
            eval.await?;
            Ok(())
        }
        .await;
        if self.kill.disarm() {
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            return Err(RunError::Timeout);
        }
        if let Err(e) = result {
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            return Err(RunError::Core(e));
        }
        let cap = Self::read_capture(&rt);
        Self::finalize_tx(&rt).await;
        let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap_or_default();
        if v["data"]["loop_body"].as_bool() != Some(true) {
            let _ = rt
                .run_event_loop(deno_core::PollEventLoopOptions::default())
                .await;
            return Err(RunError::Core(CoreError::from(std::io::Error::other(
                format!(
                    "task '{}' must export loop_body (named export) to run in TaskPool",
                    task_file.display()
                ),
            ))));
        }
        Ok(TaskSession {
            rt,
            kill: Arc::clone(&self.kill),
        })
    }

    /// 判别任务文件模式（PRD v2 FR-LT-004）：存在 `loop_body` 命名导出 → 池化模式；
    /// 否则 → 存量 TLA 监督模式。装配期一次性探测，复用 introspect 管道。
    pub async fn probe_task_loop(&self, task_file: &std::path::Path) -> Result<bool, RunError> {
        let spec = super::module_loader::versioned_specifier(task_file)
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e))))?;
        let body = format!(
            "const m = await import(\"{spec}\");\n\
             json.ok({{ loop: typeof m.loop_body === \"function\" }});\n"
        );
        let code = driver_script(&body);
        let cap = self
            .run_side_driver(
                RequestInfo::default(),
                code,
                INTROSPECT_TIMEOUT,
                None,
                self.pool.stable().assembly_snapshot(),
            )
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap_or_default();
        Ok(v["data"]["loop"].as_bool() == Some(true))
    }

    /// ESM 模式执行：TLA driver 模块 import api 模块，沿 **handler 链**逐段计算式
    /// 取值并调用末段函数（v0.1.64 嵌套 handler 组；顶层动词链即 `"get"`，行为不变）。
    /// KillSwitch/ReqState 复用 run_ws 的熔断与捕获路径；被熔断的 runtime 同样不归还池。
    pub async fn run_module(
        &self,
        api_path: &std::path::Path,
        handler: &str,
        req: RequestInfo,
        timeout: std::time::Duration,
    ) -> Result<Capture, RunError> {
        self.run_module_validated(api_path, handler, req, timeout, true)
            .await
    }

    /// 与 `run_module` 相同，但可显式关闭入参契约校验。
    ///
    /// **仅**内部合成派发（`serve::dispatch_meta_handler`）用 `validate=false`：
    /// 那个请求是框架自己造的（`query={"path":…}`、空 body），不是外部输入；
    /// 让它的契约校验失败只会静默降级页面 meta，属于误伤。
    /// 外部请求**一律** `validate=true`（缺省即如此）。
    pub async fn run_module_validated(
        &self,
        api_path: &std::path::Path,
        handler: &str,
        req: RequestInfo,
        timeout: std::time::Duration,
        validate: bool,
    ) -> Result<Capture, RunError> {
        let spec = self
            .driver_spec(api_path)
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e))))?;
        // TLA driver：import 命中 V8 模块缓存（?v= 不变时零转译零重编译）；
        // 段缺失 → 404，末段非函数 / default 缺失 → 405（信封映射同码 HTTP）。
        // 链/段/msg 一律 JSON 编码嵌入（合法 JS 字面量，杜绝引号/换行注入）。
        // 经常驻 `__ojRun`（bootstrap，strict direct eval）执行——不再每请求装载
        // side-module driver（perf F2：省编译/装载 + module map 无界增长）。
        let handler_lit = serde_json::to_string(handler).unwrap_or_else(|_| "\"\"".into());
        let msg_lit = serde_json::to_string(&format!(
            "handler '{handler}' not exported by {}",
            api_path.display()
        ))
        .unwrap_or_else(|_| "\"handler not exported\"".into());
        let body = format!(
            "const m = await import(\"{spec}\");\n\
             const SEGS = {handler_lit}.split(\".\");\n\
             const root = m.default;\n\
             if (!root || (typeof root !== \"object\" && typeof root !== \"function\"))\n\
               json.fail(405, {msg_lit});\n\
             else {{\n\
               let cur = root;\n\
               for (let i = 0; i < SEGS.length; i++) {{\n\
                 const s = SEGS[i];\n\
                 if (s === \"\" || s.indexOf(\"/\") >= 0 ||\n\
                     s === \"__proto__\" || s === \"constructor\" || s === \"prototype\")\n\
                   return json.fail(404, \"bad handler segment\");\n\
                 if ((typeof cur !== \"object\" && typeof cur !== \"function\") ||\n\
                     !Object.prototype.hasOwnProperty.call(cur, s))\n\
                   return json.fail(404, \"no handler\");\n\
                 cur = cur[s];\n\
               }}\n\
               if (typeof cur !== \"function\") json.fail(405, {msg_lit});\n\
               else await cur();\n\
             }}\n"
        );
        let code = driver_script(&body);
        // §5.3 执行上下文：api_path 祖先目录命中模块目录 → 本请求归该模块
        // （归属守卫 / bound_db 重定向依据；Map 键 = 模块目录绝对路径，装配期注入）。
        // 命中即取整个 ModuleCtx——name 进 Rust 授信面，name+version 经
        // op_http_info 投影为 JS 只读 http.module。
        let stable = self.pool.stable();
        // 入参契约校验（v0.1.44）：**在 V8 之前**拦住不合规输入 → 400。
        // 与「handler 未导出 → 405」同处一个执行切面：两者都是「进 JS 之前」的契约失败。
        // 契约键 = (api 文件, handler 链) —— 嵌套组各 verb 契约互不串门。
        // 注册表为装配后填充的共享 Arc：读锁仅覆盖校验本身（内部无 await，亦不跨 await 持有）。
        let violation = if validate {
            if let Some(reg) = &stable.input_contracts {
                let g = reg.read().unwrap_or_else(|p| p.into_inner());
                g.check_request(api_path, handler, &req).err()
            } else {
                None
            }
        } else {
            None
        };
        if let Some(msg) = violation {
            let (body, status) = super::envelope::fail(400, &msg, &serde_json::Value::Null);
            let headers = vec![("content-type".to_string(), "application/json".to_string())];
            return Ok(Capture {
                status,
                headers,
                body,
                stream: None,
                raw: false,
            });
        }
        // 快照先于祖先命中（v0.1.122）：module 与钉进 ReqState 的快照同一代——
        // 命中查表与请求全程读的是同一份 PerGenAssembly，请求中途换代不混代。
        let assembly = stable.assembly_snapshot();
        let mut module: Option<&ModuleCtx> = None;
        let mut anc = api_path.parent();
        while let Some(d) = anc {
            if let Some(ctx) = assembly.modules.get(&d.to_string_lossy().into_owned()) {
                module = Some(ctx);
                break;
            }
            anc = d.parent();
        }
        self.run_side_driver(req, code, timeout, module, assembly.clone())
            .await
    }

    /// 启动期内省：import api 模块，**递归**遍历 default 导出的键（v0.1.64 嵌套 handler 组），
    /// 经 json.ok 信封回传**扁平 leaf 数组** `[{ chain, route, schema }, ...]`：
    /// - `chain`：点分 handler 链（`"cccc.get"`；顶层动词即 `"get"`）；
    /// - `route`：组前缀解析后的**有效路由**（Rust 词汇：`null` = 目录镜像 /
    ///   `"/x"` = 根级 / `"seg/.."` = 相对目录镜像）；
    /// - `schema`：handler 函数上的 `.schema` 元数据（原样透传，未校验）。
    ///
    /// 判别红线（§二.A）：**先按键是否 verb 分派，再以 `typeof` 校验值**——verb 键必须是
    /// 函数（否则报错）；非 verb 键必须是普通对象（函数/数组/基元一律报错，消灭此前的
    /// 静默丢弃）。组级 `.route` 作整组默认前缀，动词自身 `.route` 优先覆盖。
    /// 防护：`seen` 路径 WeakSet（进/出删，拦自引用环且不误伤共享组对象的 DAG）+
    /// 深度上限 4（链长 >4 即失败）。**route 与 schema 同源一趟取**，否则「路由表里有、
    /// 契约表没有」会退化成声明不生效。
    /// 复用 run_module 的 driver/KillSwitch/checkin 管道（其注释同样适用）。
    pub async fn introspect_module(
        &self,
        api_path: &std::path::Path,
    ) -> Result<serde_json::Value, RunError> {
        let spec = self
            .driver_spec(api_path)
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e))))?;
        let body = format!(
            "const m = await import(\"{spec}\");\n\
             const VERBS = new Set([\"get\",\"post\",\"put\",\"del\",\"patch\",\"head\",\"options\"]);\n\
             const out = [];\n\
             const seen = new WeakSet();\n\
             const resolve = (own, rp) =>\n\
               own === null ? rp :\n\
               own.charAt(0) === \"/\" ? own :\n\
               rp ? rp + \"/\" + own : own;\n\
             // 组级 .schema 与组级 .route 同等地位：组 .schema 作整组默认契约，动词自身\n\
             // .schema 在其上合并。入参三通道（params/query/body）与 response 通道\n\
             // 合并规则不同，见下。v0.1.72：出参另可与 .schema **平级**声明 .response，\n\
             // 由 walk 的 gresp 链继承，最终按 动词.response > 组.response > 动词\n\
             // .schema.response > 组.schema.response 写回 schema.response 透传。\n\
             const mergeSchema = (base, over) => {{\n\
               if (over === undefined || over === null) return base || null;\n\
               if (base === undefined || base === null) return over;\n\
               if (typeof base !== \"object\" || typeof over !== \"object\") return over;\n\
               const out = {{}};\n\
               // 入参三通道：通道级合并——required 取并集、properties 动词逐键覆盖\n\
               // （缺省用组值），其余通道级关键字动词优先。空并集 / 空 properties\n\
               // **不写入**：凭空注入空的 required / properties 会给原本没声明\n\
               // 这些键的通道塞进空值，进 openapi 就是噪声。\n\
               for (const ch of [\"params\", \"query\", \"body\"]) {{\n\
                 const b = base[ch], o = over[ch];\n\
                 if (b && o) {{\n\
                   const merged = Object.assign({{}}, b, o);\n\
                   const br = Array.isArray(b.required) ? b.required : [];\n\
                   const or = Array.isArray(o.required) ? o.required : [];\n\
                   const req = Array.from(new Set(br.concat(or)));\n\
                   if (req.length) merged.required = req; else delete merged.required;\n\
                   const props = Object.assign({{}}, b.properties || {{}}, o.properties || {{}});\n\
                   if (Object.keys(props).length) merged.properties = props; else delete merged.properties;\n\
                   out[ch] = merged;\n\
                 }} else if (b) {{ out[ch] = b; }}\n\
                 else if (o) {{ out[ch] = o; }}\n\
               }}\n\
               // response：动词级**整体覆盖**，无则继承组级。不并入参那套\n\
               // （required 并集 / properties 逐键覆盖）——响应是动词各不相同的，\n\
               // 组级声明的必填字段被某动词继承后，文档与下游 client 会声称返回\n\
               // 并不存在的必填项，那是假真源。\n\
               // 判定与平级 .response 链一致（v0.1.74）：null 视为未声明；声明了但非法
               // （如布尔 false，装配期 audit fail-fast）不静默跳过优先级。
               if (over.response !== undefined && over.response !== null) out.response = over.response;\n\
               else if (base.response !== undefined && base.response !== null) out.response = base.response;\n\
               for (const k of Object.keys(over)) if (!(k in out)) out[k] = over[k];\n\
               for (const k of Object.keys(base)) if (!(k in out)) out[k] = base[k];\n\
               return out;\n\
             }};\n\
             const walk = (obj, prefix, rp, gschema, gresp, name, depth) => {{\n\
               const at = prefix.join(\".\") || \"<root>\";\n\
               if (depth > 4) throw new Error(\"handler group nested deeper than 4 levels at \" + at);\n\
               if (seen.has(obj)) throw new Error(\"circular handler group at \" + at);\n\
               seen.add(obj);\n\
               const lraw = obj.route;\n\
               const layer = (typeof lraw === \"string\" && lraw !== \"\")\n\
                 ? resolve(String(lraw), rp)\n\
                 : (rp ? rp + \"/\" + name : name);\n\
               const thisSchema = mergeSchema(gschema, obj.schema);\n\
               // 组级 .response 平级声明（v0.1.72）：组值沿嵌套层层继承，与 gschema 同机制。\n\
               const thisResp = obj.response != null ? obj.response : gresp;\n\
               for (const k of Object.keys(obj)) {{\n\
                 if (k === \"route\" && typeof obj[k] === \"string\") continue;\n\
                 if (k === \"schema\") continue;\n\
                 if (k === \"response\") continue;\n\
                 const v = obj[k];\n\
                 if (VERBS.has(k)) {{\n\
                   if (typeof v !== \"function\")\n\
                     throw new Error(\"verb key '\" + k + \"' at \" + at + \" is \" + (v === null ? \"null\" : typeof v) + \", expected handler function\");\n\
                   const raw = v.route;\n\
                   const own = (raw === undefined || raw === null || raw === \"\") ? null : String(raw);\n\
                   const mschema = mergeSchema(thisSchema, v.schema);\n\
                   // 出参优先级：动词 .response > 继承的组 .response > 合并后的 .schema\n\
                   // .response（动词 > 组，mergeSchema 已保证）。浅拷贝写回——mschema 可\n\
                   // 能 IS thisSchema（v.schema 缺省时共享引用），直接改会污染同组兄弟动词。\n\
                   const resp = v.response != null ? v.response : thisResp;\n\
                   const vschema = resp !== undefined ? Object.assign({{}}, mschema, {{ response: resp }}) : mschema;\n\
                   out.push({{\n\
                     chain: prefix.concat(k).join(\".\"),\n\
                     route: resolve(own, layer) || null,\n\
                     schema: vschema,\n\
                   }});\n\
                 }} else {{\n\
                   if (v === null || typeof v !== \"object\" || Array.isArray(v))\n\
                     throw new Error(\"non-verb key '\" + k + \"' at \" + at + \" is \" + (Array.isArray(v) ? \"array\" : (v === null ? \"null\" : typeof v)) + \", expected nested group object\");\n\
                   walk(v, prefix.concat(k), layer, thisSchema, thisResp, k, depth + 1);\n\
                 }}\n\
               }}\n\
               seen.delete(obj);\n\
             }};\n\
             const d = m.default;\n\
             if (d !== undefined && d !== null) walk(d, [], \"\", null, undefined, \"\", 1);\n\
             json.ok(out);\n"
        );
        let code = driver_script(&body);
        let cap = self
            .run_side_driver(
                RequestInfo::default(),
                code,
                INTROSPECT_TIMEOUT,
                None,
                self.pool.stable().assembly_snapshot(),
            )
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap_or_default();
        Ok(v["data"].clone())
    }

    /// 读模块 default 导出（release 直载 routes.js：一次 import，不逐模块内省）。
    pub async fn read_module_default(
        &self,
        path: &std::path::Path,
    ) -> Result<serde_json::Value, RunError> {
        let spec = super::module_loader::versioned_specifier(path)
            .map_err(|e| RunError::Core(CoreError::from(std::io::Error::other(e))))?;
        let body = format!(
            "const m = await import(\"{spec}\");\n\
             json.ok(m.default === undefined ? null : m.default);\n"
        );
        let code = driver_script(&body);
        let cap = self
            .run_side_driver(
                RequestInfo::default(),
                code,
                INTROSPECT_TIMEOUT,
                None,
                self.pool.stable().assembly_snapshot(),
            )
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap_or_default();
        Ok(v["data"].clone())
    }

    /// 请求路径的模块 spec（perf F3）：dev 逐请求 mtime 版本化（热重载）；
    /// release（ts=false，含无 loader）走冻结缓存——首请求一次 stat/canonicalize，
    /// 之后零 syscall。
    pub(crate) fn driver_spec(&self, path: &std::path::Path) -> Result<ModuleSpecifier, String> {
        let ts = self
            .pool
            .stable()
            .loader
            .as_ref()
            .map(|l| l.ts)
            .unwrap_or(false);
        super::module_loader::driver_spec(path, ts)
    }

    /// 模块 driver 执行（perf F2 重构）：借出 runtime、武装看门狗，经常驻
    /// `__ojRun`（bootstrap，strict direct eval）执行 `code`（已 import 目标模块并
    /// 触发对应 handler/内省），返回响应捕获。不再每请求装载 side-module driver
    /// （省一次 module 编译/实例化 + isolate module map 不再随请求数无界增长）。
    /// run_module / introspect_module / read_module_default / probe_task_loop 共用。
    /// `code` 必须是 `driver_script(&body)` 的产物——裸 body 的顶层 await 在
    /// execute_script（classic script）里是语法错（曾漏包 probe 一处，tasks 探测
    /// 全体误落 TLA 桶，dup 校验失效）。
    /// 超时 → RunError::Timeout（runtime 不归还）；driver 异常 → RunError::Core（同旧）。
    pub(crate) async fn run_side_driver(
        &self,
        req: RequestInfo,
        code: String,
        timeout: std::time::Duration,
        module: Option<&ModuleCtx>,
        assembly: Arc<PerGenAssembly>,
    ) -> Result<Capture, RunError> {
        let mut rt = self.checkout_armed(req, timeout, module, &assembly).await?;
        // `__ojRun` catch 后经 op_driver_error 回传；promise 恒 resolve，event loop
        // 排空即完成——错误通道走 ReqState.driver_error（不再有 mod_evaluate future）。
        let result: Result<(), CoreError> = async {
            rt.execute_script("<oj-driver>", code)?;
            rt.run_event_loop(deno_core::PollEventLoopOptions::default())
                .await?;
            Ok(())
        }
        .await;
        // 超时熔断：看门狗已 terminate isolate，runtime 不可复用，直接丢弃（不 checkin）。
        if self.kill.disarm() {
            return Err(RunError::Timeout);
        }
        // PR-4：堆限额触发（isolate 已被 terminate；checkin 会丢弃，不回池）。
        if super::runtime::heap_guard_fired(&rt) {
            return Err(RunError::Oom {
                limit: self.pool.stable().js_heap_limit.unwrap_or(0),
            });
        }
        // driver 异常（原 mod_evaluate 错误通道）：runtime 不回池（与旧错误路径一致）。
        let driver_err = {
            let op_state = super::runtime::op_state(&rt);
            let g = op_state.borrow();
            g.borrow::<ReqState>().driver_error.clone()
        };
        if let Some(msg) = driver_err {
            return Err(RunError::Core(CoreError::from(std::io::Error::other(msg))));
        }
        result.map_err(RunError::Core)?;
        let capture = Self::read_capture(&rt);
        Self::finalize_tx(&rt).await;
        self.pool.checkin(rt);
        Ok(capture)
    }
}
