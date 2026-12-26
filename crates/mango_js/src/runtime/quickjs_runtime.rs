//! QuickJS (`rquickjs`) JavaScript runtime backend for Mango.
//!
//! Drop-in alternative to the V8 (`deno_core`) runtime, enabling full
//! JavaScript + DOM + Web API execution on 32-bit architectures (such as
//! Raspberry Pi Zero 1 / ARMv6) with a fraction of V8's memory footprint.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use mango_html::dom::Document;
use rquickjs::context::EvalOptions;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{CatchResultExt, Coerced, Context, Ctx, Error as QjsError, FromJs, Module, Runtime, Value};

use crate::console::{self, ConsoleBuffer};
use crate::dom_bindings::{self, DomDirtyFlag, SharedDocument};
use crate::event_loop::EventLoop;
use crate::op_compat::OpState;
use crate::web_apis::{self, SharedEventLoop, SharedLocalStorage, SharedStatusText};

/// Maximum execution budget granted to a script (default 30s, up to 60s for multi-MB scripts).
const MAX_LARGE_SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
/// Scripts below this size are considered small and use their caller-provided timeout unchanged.
const LARGE_SCRIPT_THRESHOLD: usize = 20_000;

/// Keyboard / mouse event modifier flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventModifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

impl EventModifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
    };
}

static TOKIO_RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

thread_local! {
    static CURRENT_GUARD: std::cell::RefCell<Option<tokio::runtime::EnterGuard<'static>>> = const { std::cell::RefCell::new(None) };
}

/// Ensures that a Tokio runtime context is active for the current thread.
pub fn ensure_tokio_runtime() {
    if tokio::runtime::Handle::try_current().is_err() {
        let rt = TOKIO_RT.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to initialize tokio runtime for JS")
        });
        CURRENT_GUARD.with(|cell| {
            let mut guard = cell.borrow_mut();
            if guard.is_none() {
                *guard = Some(rt.enter());
            }
        });
    }
}

/// Page-local module source cache (byte-bounded for low-RAM devices).
struct ModuleCache {
    entries: HashMap<String, String>,
    bytes: usize,
}

impl ModuleCache {
    #[cfg(target_pointer_width = "32")]
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    #[cfg(not(target_pointer_width = "32"))]
    const MAX_BYTES: usize = 32 * 1024 * 1024;

    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
        }
    }

    fn insert(&mut self, key: String, value: String) {
        let size = value.len();
        if size > Self::MAX_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.len());
        }
        while self.bytes + size > Self::MAX_BYTES {
            let Some(old_key) = self.entries.keys().next().cloned() else {
                break;
            };
            if let Some(old) = self.entries.remove(&old_key) {
                self.bytes = self.bytes.saturating_sub(old.len());
            }
        }
        self.bytes += size;
        self.entries.insert(key, value);
    }
}

/// ES Module resolver & loader supporting HTTP, HTTPS, import maps, and stub fallbacks.
#[derive(Clone)]
pub struct MangoModuleLoader {
    page_url: String,
    import_maps: Arc<Mutex<HashMap<String, String>>>,
    client: Arc<mango_net::HttpClient>,
    cache: Arc<Mutex<ModuleCache>>,
    module_loads: Arc<AtomicUsize>,
    resource_cache: Option<Arc<mango_net::ResourceCache>>,
}

impl MangoModuleLoader {
    pub fn new(page_url: &str, import_maps: Arc<Mutex<HashMap<String, String>>>) -> Self {
        Self::with_resource_cache(page_url, import_maps, None)
    }

    pub fn with_resource_cache(
        page_url: &str,
        import_maps: Arc<Mutex<HashMap<String, String>>>,
        resource_cache: Option<Arc<mango_net::ResourceCache>>,
    ) -> Self {
        Self {
            page_url: page_url.to_string(),
            import_maps,
            client: Arc::new(mango_net::HttpClient::with_timeout(Duration::from_millis(
                1500,
            ))),
            cache: Arc::new(Mutex::new(ModuleCache::new())),
            module_loads: Arc::new(AtomicUsize::new(0)),
            resource_cache,
        }
    }

    fn resolve_specifier(&self, specifier: &str, referrer: &str) -> Result<String, String> {
        let mapped = if let Ok(maps) = self.import_maps.lock() {
            if let Some(target) = maps.get(specifier) {
                target.clone()
            } else {
                let mut prefix_match = None;
                for (k, v) in maps.iter() {
                    if k.ends_with('/') && specifier.starts_with(k) {
                        prefix_match = Some(format!("{}{}", v, &specifier[k.len()..]));
                        break;
                    }
                }
                prefix_match.unwrap_or_else(|| specifier.to_string())
            }
        } else {
            specifier.to_string()
        };

        if let Ok(u) = url::Url::parse(&mapped) {
            return Ok(u.to_string());
        }

        let ref_url = if referrer.is_empty()
            || referrer == "."
            || referrer == "about:blank"
            || referrer.starts_with('<')
            || !referrer.contains("://")
        {
            &self.page_url
        } else {
            referrer
        };

        if let Ok(base) = url::Url::parse(ref_url)
            && let Ok(joined) = base.join(&mapped)
        {
            return Ok(joined.to_string());
        }

        if ref_url != self.page_url
            && let Ok(base) = url::Url::parse(&self.page_url)
            && let Ok(joined) = base.join(&mapped)
        {
            return Ok(joined.to_string());
        }

        if !mapped.starts_with('/')
            && !mapped.starts_with("./")
            && !mapped.starts_with("../")
            && !mapped.starts_with("http://")
            && !mapped.starts_with("https://")
        {
            let clean_id: String = mapped
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            return Ok(format!("mango://stub/{clean_id}.js"));
        }

        Err(format!(
            "Failed to resolve module '{specifier}' from '{referrer}'"
        ))
    }

    fn load_source(&self, spec: &str) -> String {
        if spec.starts_with("mango://stub/") {
            return "export default {};".to_string();
        }
        if let Ok(cache) = self.cache.lock()
            && let Some(src) = cache.entries.get(spec)
        {
            return src.clone();
        }
        if let Some(rc) = &self.resource_cache
            && let Some(cached) = rc.get(spec)
        {
            let code = String::from_utf8_lossy(&cached.body).into_owned();
            if let Ok(mut cache) = self.cache.lock() {
                cache.insert(spec.to_string(), code.clone());
            }
            return code;
        }
        if spec.starts_with("http://") || spec.starts_with("https://") {
            self.module_loads.fetch_add(1, Ordering::Relaxed);
            if let Ok(u) = mango_net::Url::parse(spec)
                && let Ok(resp) = self.client.fetch(&u)
                && resp.status >= 200
                && resp.status < 400
            {
                let code = String::from_utf8_lossy(&resp.body).into_owned();
                if let Ok(mut cache) = self.cache.lock() {
                    cache.insert(spec.to_string(), code.clone());
                }
                return code;
            }
        }
        if let Some(path) = spec.strip_prefix("file://")
            && let Ok(code) = std::fs::read_to_string(path)
        {
            return code;
        }
        "export default {};".to_string()
    }
}

impl Resolver for MangoModuleLoader {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        self.resolve_specifier(name, base)
            .map_err(|msg| QjsError::new_resolving_message(base, name, msg))
    }
}

impl Loader for MangoModuleLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let source = self.load_source(name);
        Module::declare(ctx.clone(), name, source)
    }
}

/// RAII watchdog that interrupts QuickJS execution if a script exceeds its budget.
struct ExecutionWatchdog {
    tx: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
    timed_out: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
}

impl ExecutionWatchdog {
    fn new(interrupt: Arc<AtomicBool>, timeout: Duration, thread_name: &str) -> Self {
        interrupt.store(false, Ordering::Release);
        let (tx, rx) = channel();
        let timed_out = Arc::new(AtomicBool::new(false));
        let watchdog_timed_out = timed_out.clone();
        let watchdog_interrupt = interrupt.clone();
        let handle = std::thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || match rx.recv_timeout(timeout) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    watchdog_timed_out.store(true, Ordering::SeqCst);
                    watchdog_interrupt.store(true, Ordering::SeqCst);
                }
            })
            .ok();

        Self {
            tx: Some(tx),
            handle,
            timed_out,
            interrupt,
        }
    }

    fn finish(mut self) -> bool {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.interrupt.store(false, Ordering::SeqCst);
        self.timed_out.load(Ordering::SeqCst)
    }
}

impl Drop for ExecutionWatchdog {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.interrupt.store(false, Ordering::SeqCst);
    }
}

fn format_caught_error(err: rquickjs::CaughtError<'_>) -> String {
    match err {
        rquickjs::CaughtError::Exception(exc) => {
            let msg = exc.message().unwrap_or_default();
            let stack = exc.stack().unwrap_or_default();
            if stack.is_empty() {
                if msg.is_empty() {
                    format!("{exc:?}")
                } else {
                    msg
                }
            } else {
                format!("{msg}\n{stack}")
            }
        }
        rquickjs::CaughtError::Value(val) => format!("{val:?}"),
        rquickjs::CaughtError::Error(e) => e.to_string(),
    }
}

/// The Mango JavaScript runtime — one per page (QuickJS backend).
pub struct JsRuntime {
    pub(crate) ctx: Context,
    pub(crate) rt: Runtime,
    #[allow(dead_code)]
    pub(crate) op_state: Rc<RefCell<OpState>>,
    pub(crate) interrupt: Arc<AtomicBool>,
    pub(crate) event_loop: SharedEventLoop,
    pub(crate) console_buffer: ConsoleBuffer,
    pub(crate) document: SharedDocument,
    pub(crate) dom_dirty: DomDirtyFlag,
    pub(crate) status_text: SharedStatusText,
    pub(crate) pending_nav: web_apis::SharedPendingNav,
    pub(crate) pending_open: web_apis::SharedPendingOpenWindow,
    pub(crate) pending_scroll: web_apis::SharedPendingScroll,
    /// Shared localStorage backing store — the browser may persist this to disk.
    pub local_storage: SharedLocalStorage,
    /// Shared sessionStorage backing store — tab-scoped, in-memory.
    pub session_storage: web_apis::SharedSessionStorage,
    /// Layout geometry published by the browser for measurement APIs.
    pub(crate) layout_bounds: dom_bindings::LayoutBounds,
    /// Layout margins published by the browser for getComputedStyle.
    pub(crate) layout_margins: dom_bindings::LayoutMargins,
    /// Cached parsed stylesheets for getComputedStyle.
    pub(crate) cached_stylesheets: dom_bindings::CachedStylesheets,
    /// On-demand layout provider callback invoked when measurement APIs query dirty DOM.
    pub(crate) layout_callback: dom_bindings::LayoutCallback,
    /// Shared cookie jar backing `document.cookie`.
    pub(crate) cookie_jar: dom_bindings::CookieStore,
    /// Set of DOM nodes currently in the `:hover` chain.
    pub(crate) hovered_nodes: std::collections::HashSet<mango_html::dom::NodeId>,
    /// Set of DOM nodes currently in the `:active` chain.
    pub(crate) active_nodes: std::collections::HashSet<mango_html::dom::NodeId>,
    /// Thread-safe manager for Web Workers.
    pub worker_manager: crate::worker::WorkerManager,
    /// Thread-safe manager for WebSockets.
    pub ws_manager: mango_net::WebSocketManager,
    /// Thread-safe broker for BroadcastChannel instances.
    pub broadcast_channel_hub: crate::broadcast_channel::BroadcastChannelHub,
    /// Thread-safe manager for SharedWorker instances.
    pub shared_worker_hub: crate::shared_worker::SharedWorkerHub,
    /// Thread-safe coordinator for Web Locks API.
    pub web_locks_engine: crate::web_locks::WebLocksEngine,
    /// Registered import maps for ES module resolution.
    pub(crate) import_maps: Arc<Mutex<HashMap<String, String>>>,
    /// Once exceeded, page script execution is disabled for this document.
    pub(crate) execution_disabled: bool,
    /// Last garbage collection instant for periodic idle cleanup.
    pub(crate) last_gc: std::time::Instant,
}

impl JsRuntime {
    /// Heap ceiling per page (128 MiB on 32-bit / Pi Zero, 512 MiB on 64-bit).
    #[cfg(target_pointer_width = "32")]
    const MAX_HEAP_BYTES: usize = 128 * 1024 * 1024;
    #[cfg(not(target_pointer_width = "32"))]
    const MAX_HEAP_BYTES: usize = 512 * 1024 * 1024;

    /// Creates a new JS runtime with a fresh QuickJS runtime, registering all
    /// DOM bindings, console, and Web API globals.
    pub fn new(document: Document, viewport_width: f32, viewport_height: f32) -> Self {
        Self::new_with_url(document, viewport_width, viewport_height, "about:blank")
    }

    /// Creates a new JS runtime initialized with the target page URL.
    pub fn new_with_url(
        document: Document,
        viewport_width: f32,
        viewport_height: f32,
        page_url: &str,
    ) -> Self {
        Self::new_with_url_and_storage(
            document,
            viewport_width,
            viewport_height,
            page_url,
            Arc::new(Mutex::new(HashMap::new())),
        )
    }

    /// Creates a new JS runtime with a shared localStorage backing store.
    pub fn new_with_url_and_storage(
        document: Document,
        viewport_width: f32,
        viewport_height: f32,
        page_url: &str,
        local_storage: SharedLocalStorage,
    ) -> Self {
        Self::new_with_url_storage_and_cookies(
            document,
            viewport_width,
            viewport_height,
            page_url,
            local_storage,
            Arc::new(Mutex::new(mango_net::CookieJar::new())),
        )
    }

    /// Creates a new JS runtime with shared localStorage and a shared cookie jar.
    pub fn new_with_url_storage_and_cookies(
        document: Document,
        viewport_width: f32,
        viewport_height: f32,
        page_url: &str,
        local_storage: SharedLocalStorage,
        cookie_jar: dom_bindings::CookieStore,
    ) -> Self {
        Self::new_with_url_storage_session_and_cookies(
            document,
            viewport_width,
            viewport_height,
            page_url,
            local_storage,
            Arc::new(Mutex::new(HashMap::new())),
            cookie_jar,
        )
    }

    /// Creates a new JS runtime with shared localStorage, tab-scoped sessionStorage, and cookie jar.
    pub fn new_with_url_storage_session_and_cookies(
        document: Document,
        viewport_width: f32,
        viewport_height: f32,
        page_url: &str,
        local_storage: SharedLocalStorage,
        session_storage: web_apis::SharedSessionStorage,
        cookie_jar: dom_bindings::CookieStore,
    ) -> Self {
        Self::new_with_full_context(
            document,
            viewport_width,
            viewport_height,
            page_url,
            local_storage,
            session_storage,
            cookie_jar,
            None,
        )
    }

    /// Creates a JS runtime with shared caches, storage, and preloaded background resources.
    pub fn new_with_full_context(
        document: Document,
        viewport_width: f32,
        viewport_height: f32,
        page_url: &str,
        local_storage: SharedLocalStorage,
        session_storage: web_apis::SharedSessionStorage,
        cookie_jar: dom_bindings::CookieStore,
        resource_cache: Option<Arc<mango_net::ResourceCache>>,
    ) -> Self {
        ensure_tokio_runtime();

        let shared_doc: SharedDocument = Rc::new(RefCell::new(document));
        let dom_dirty: DomDirtyFlag = Rc::new(RefCell::new(false));
        let event_loop: SharedEventLoop = Rc::new(RefCell::new(EventLoop::new()));
        let console_buffer = console::new_console_buffer();
        let status_text: SharedStatusText = Rc::new(RefCell::new(String::new()));
        let pending_nav: web_apis::SharedPendingNav = Rc::new(RefCell::new(None));
        let pending_open: web_apis::SharedPendingOpenWindow = Rc::new(RefCell::new(None));
        let pending_scroll: web_apis::SharedPendingScroll = Rc::new(RefCell::new(None));
        let layout_bounds = dom_bindings::LayoutBounds::new();
        let layout_margins = dom_bindings::LayoutMargins::new();
        let cached_stylesheets = dom_bindings::CachedStylesheets::new();
        let layout_callback: dom_bindings::LayoutCallback = Rc::new(RefCell::new(None));
        let worker_manager = crate::worker::WorkerManager::new();
        let ws_manager = mango_net::WebSocketManager::new();
        let broadcast_channel_hub = crate::broadcast_channel::BroadcastChannelHub::new();
        let shared_worker_hub = crate::shared_worker::SharedWorkerHub::new();
        let web_locks_engine = crate::web_locks::WebLocksEngine::new();
        let import_maps = Arc::new(Mutex::new(HashMap::new()));

        let rt = Runtime::new().expect("failed to initialize QuickJS runtime");
        rt.set_memory_limit(Self::MAX_HEAP_BYTES);
        rt.set_max_stack_size(2 * 1024 * 1024);

        let interrupt = Arc::new(AtomicBool::new(false));
        let interrupt_cb = interrupt.clone();
        rt.set_interrupt_handler(Some(Box::new(move || interrupt_cb.load(Ordering::Relaxed))));

        let loader = MangoModuleLoader::with_resource_cache(
            page_url,
            import_maps.clone(),
            resource_cache,
        );
        rt.set_loader(loader.clone(), loader);

        let ctx = Context::full(&rt).expect("failed to create QuickJS context");

        let op_state = Rc::new(RefCell::new(OpState::new()));
        {
            let mut state = op_state.borrow_mut();
            state.put(shared_doc.clone());
            state.put(dom_dirty.clone());
            state.put(event_loop.clone());
            state.put(console_buffer.clone());
            state.put(status_text.clone());
            state.put(pending_nav.clone());
            state.put(pending_open.clone());
            state.put(pending_scroll.clone());
            state.put(crate::ops::web::OpLocalStorage(local_storage.clone()));
            state.put(crate::ops::web::OpSessionStorage(session_storage.clone()));
            state.put(layout_bounds.clone());
            state.put(layout_margins.clone());
            state.put(cached_stylesheets.clone());
            state.put(layout_callback.clone());
            state.put(cookie_jar.clone());
            state.put(worker_manager.clone());
            state.put(ws_manager.clone());
            state.put(broadcast_channel_hub.clone());
            state.put(shared_worker_hub.clone());
            state.put(web_locks_engine.clone());
            state.put(crate::ops::dom::PageUrl(page_url.to_string()));
        }

        ctx.with(|ctx| {
            crate::ops::quickjs_bridge::install_ops(&ctx, op_state.clone())
                .expect("Failed to install QuickJS ops");

            let run_setup = |label: &str, code: &str| {
                let mut opts = EvalOptions::default();
                opts.global = true;
                opts.strict = false;
                opts.filename = Some(label.to_string());
                if let Err(e) = ctx.eval_with_options::<(), _>(code, opts).catch(&ctx) {
                    let msg = format_caught_error(e);
                    eprintln!("Failed to install {label}: {msg}");
                    panic!("Failed to install {label}: {msg}");
                }
            };

            run_setup("<prelude>", crate::ops::PRELUDE_JS);
            run_setup("<dom_shim>", crate::dom_bindings::DOM_SHIM);
            let web_shim = crate::web_apis::build_web_apis_shim(page_url);
            run_setup("<web_apis>", &web_shim);

            let vp = format!(
                "globalThis.innerWidth = {viewport_width}; globalThis.innerHeight = {viewport_height}; if (typeof globalThis.window !== 'undefined') {{ globalThis.window.innerWidth = {viewport_width}; globalThis.window.innerHeight = {viewport_height}; }}"
            );
            let _ = ctx.eval::<(), _>(vp);
        });

        Self {
            ctx,
            rt,
            op_state,
            interrupt,
            event_loop,
            console_buffer,
            document: shared_doc,
            dom_dirty,
            status_text,
            pending_nav,
            pending_open,
            pending_scroll,
            local_storage,
            session_storage,
            layout_bounds,
            layout_margins,
            cached_stylesheets,
            layout_callback,
            cookie_jar,
            hovered_nodes: std::collections::HashSet::new(),
            active_nodes: std::collections::HashSet::new(),
            worker_manager,
            ws_manager,
            broadcast_channel_hub,
            shared_worker_hub,
            web_locks_engine,
            import_maps,
            execution_disabled: false,
            last_gc: std::time::Instant::now(),
        }
    }

    fn drain_pending_jobs(&self) {
        if self.rt.is_job_pending() && !self.interrupt.load(Ordering::Relaxed) {
            self.ctx.with(|ctx| {
                let _ = ctx.drain_jobs();
            });
        }
    }

    fn enforce_heap_budget(&mut self) -> Result<(), String> {
        if self.execution_disabled {
            return Err("page JavaScript disabled after memory budget exceeded".to_string());
        }
        let used = self.heap_size_bytes();
        if used > Self::MAX_HEAP_BYTES {
            self.gc();
            let used_after = self.heap_size_bytes();
            if used_after > Self::MAX_HEAP_BYTES {
                self.execution_disabled = true;
                self.clear_timers();
                log::error!(
                    "Disabling page JavaScript at {} MiB (budget {} MiB)",
                    used_after / (1024 * 1024),
                    Self::MAX_HEAP_BYTES / (1024 * 1024)
                );
                return Err("page JavaScript memory budget exceeded".to_string());
            }
        }
        Ok(())
    }

    /// Registers mappings from a `<script type="importmap">` JSON string.
    pub fn register_import_map(&mut self, json_str: &str) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str)
            && let Some(imports) = val.get("imports").and_then(|v| v.as_object())
            && let Ok(mut map) = self.import_maps.lock()
        {
            for (k, v) in imports {
                if let Some(target) = v.as_str() {
                    map.insert(k.clone(), target.to_string());
                }
            }
        }
    }

    pub fn invalidate_cached_stylesheets(&self) {
        self.cached_stylesheets.borrow_mut().take();
    }

    pub fn worker_manager(&self) -> crate::worker::WorkerManager {
        self.worker_manager.clone()
    }

    pub fn ws_manager(&self) -> mango_net::WebSocketManager {
        self.ws_manager.clone()
    }

    pub fn broadcast_channel_hub(&self) -> crate::broadcast_channel::BroadcastChannelHub {
        self.broadcast_channel_hub.clone()
    }

    pub fn shared_worker_hub(&self) -> crate::shared_worker::SharedWorkerHub {
        self.shared_worker_hub.clone()
    }

    pub fn web_locks_engine(&self) -> crate::web_locks::WebLocksEngine {
        self.web_locks_engine.clone()
    }

    pub fn set_idle(&mut self, _is_idle: bool) {}

    /// Computes a scaled execution timeout based on script size.
    pub fn compute_scaled_timeout(source_len: usize, base_timeout: Duration) -> Duration {
        if source_len < LARGE_SCRIPT_THRESHOLD {
            return base_timeout;
        }
        let extra_kb = (source_len - LARGE_SCRIPT_THRESHOLD) / 1024;
        let extra_ms = (extra_kb as u64) * 2;
        let scaled = base_timeout.saturating_add(Duration::from_millis(extra_ms));
        let cap = MAX_LARGE_SCRIPT_TIMEOUT.max(base_timeout);
        scaled.min(cap)
    }

    pub fn execute_module(&mut self, source: &str) -> Result<(), String> {
        self.execute_module_with_name_and_timeout("<module>", source, Duration::from_secs(30))
    }

    pub fn execute_module_with_timeout(
        &mut self,
        source: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        self.execute_module_with_name_and_timeout("<module>", source, timeout)
    }

    pub fn execute_module_with_name_and_timeout(
        &mut self,
        name: &str,
        source: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        self.enforce_heap_budget()?;
        let effective_timeout = Self::compute_scaled_timeout(source.len(), timeout);
        let watchdog = ExecutionWatchdog::new(
            self.interrupt.clone(),
            effective_timeout,
            "mango-js-module-watchdog",
        );

        static MODULE_COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let specifier = if name.starts_with("http://") || name.starts_with("https://") {
            name.to_string()
        } else {
            format!(
                "mango://module_{}.js",
                MODULE_COUNTER.fetch_add(1, Ordering::Relaxed)
            )
        };

        let result: Result<(), String> = self.ctx.with(|ctx| {
            match Module::evaluate(ctx.clone(), specifier.as_str(), source).catch(&ctx) {
                Ok(_promise) => Ok(()),
                Err(e) => Err(format!("Module eval error: {}", format_caught_error(e))),
            }
        });
        if result.is_ok() {
            self.drain_pending_jobs();
        }
        let timed_out = watchdog.finish();
        if timed_out {
            return Err(format!(
                "JS module execution timed out after {:?}",
                effective_timeout
            ));
        }
        result
    }

    pub fn execute_script(&mut self, source: &str) -> Result<(), String> {
        self.execute_script_with_name_and_timeout("<script>", source, Duration::from_secs(30))
    }

    pub fn execute_internal_script(&mut self, source: &str) -> Result<(), String> {
        self.ctx.with(|ctx| {
            let mut opts = EvalOptions::default();
            opts.global = true;
            opts.strict = false;
            opts.filename = Some("<internal>".to_string());
            ctx.eval_with_options::<(), _>(source, opts)
                .catch(&ctx)
                .map_err(format_caught_error)
        })
    }

    pub fn set_current_script(&mut self, node_id: Option<mango_html::NodeId>) {
        if let Some(nid) = node_id {
            let js_id = mango_html::node_id_to_js(nid);
            let _ = self.execute_internal_script(&format!(
                "if (typeof globalThis.__setCurrentScript === 'function') globalThis.__setCurrentScript({js_id});"
            ));
        } else {
            let _ = self.execute_internal_script(
                "if (typeof globalThis.__setCurrentScript === 'function') globalThis.__setCurrentScript(null);",
            );
        }
    }

    pub fn set_current_script_url(&mut self, url: &str) {
        if let Ok(json_name) = serde_json::to_string(url) {
            let _ = self.execute_internal_script(&format!(
                "if (typeof globalThis.__setCurrentScriptUrl === 'function') globalThis.__setCurrentScriptUrl({json_name});"
            ));
        }
    }

    pub fn execute_script_with_timeout(
        &mut self,
        source: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        self.execute_script_with_name_and_timeout("<script>", source, timeout)
    }

    pub fn execute_script_with_name_and_timeout(
        &mut self,
        name: &str,
        source: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        self.enforce_heap_budget()?;
        let effective_timeout = Self::compute_scaled_timeout(source.len(), timeout);
        let watchdog = ExecutionWatchdog::new(
            self.interrupt.clone(),
            effective_timeout,
            "mango-js-watchdog",
        );

        let result: Result<(), String> = self.ctx.with(|ctx| {
            let mut opts = EvalOptions::default();
            opts.global = true;
            opts.strict = false;
            opts.filename = Some(name.to_string());
            ctx.eval_with_options::<(), _>(source, opts)
                .catch(&ctx)
                .map_err(format_caught_error)
        });
        if result.is_ok() {
            self.drain_pending_jobs();
        }
        let timed_out = watchdog.finish();

        if timed_out {
            log::warn!(
                "JS execution of '{name}' timed out after {:?} and was safely terminated",
                effective_timeout
            );
            return Err(format!(
                "JS execution timed out after {:?}",
                effective_timeout
            ));
        }

        match result {
            Ok(()) => Ok(()),
            Err(err_str) => {
                if err_str.contains("interrupted") {
                    return Err(format!("JS execution of '{name}' was terminated"));
                }
                if (err_str.contains("import") && err_str.contains("module"))
                    || (err_str.contains("export") && err_str.contains("module"))
                    || err_str.contains("unexpected token 'export'")
                    || err_str.contains("unsupported keyword: export")
                    || err_str.contains("unsupported keyword: import")
                {
                    return self.execute_module_with_name_and_timeout(
                        name,
                        source,
                        effective_timeout,
                    );
                }
                let err_msg = format!("JS Error in '{name}': {err_str}");
                log::warn!("{err_msg}");
                Err(err_msg)
            }
        }
    }

    /// Evaluates a JavaScript expression and returns its string result.
    pub fn eval(&mut self, source: &str) -> Result<String, String> {
        let effective_timeout = Self::compute_scaled_timeout(source.len(), Duration::from_secs(5));
        let watchdog = ExecutionWatchdog::new(
            self.interrupt.clone(),
            effective_timeout,
            "mango-eval-watchdog",
        );
        let result: Result<String, String> = self.ctx.with(|ctx| {
            let mut opts = EvalOptions::default();
            opts.global = true;
            opts.strict = false;
            opts.filename = Some("<eval>".to_string());
            let val: Value<'_> = ctx
                .eval_with_options(source, opts)
                .catch(&ctx)
                .map_err(|e| format!("JS Error: {}", format_caught_error(e)))?;
            let s = if val.is_undefined() {
                "undefined".to_string()
            } else if val.is_null() {
                "null".to_string()
            } else if let Some(s) = val.as_string() {
                s.to_string().unwrap_or_default()
            } else {
                Coerced::<String>::from_js(&ctx, val)
                    .map(|c| c.0)
                    .unwrap_or_default()
            };
            Ok(s)
        });
        if result.is_ok() {
            self.drain_pending_jobs();
        }
        if watchdog.finish() {
            return Err("JavaScript evaluation timed out".to_string());
        }
        result
    }

    pub fn maybe_idle_gc(&mut self) {
        if self.last_gc.elapsed() >= Duration::from_secs(30) {
            self.last_gc = std::time::Instant::now();
            self.idle_gc();
        }
    }

    fn prune_detached_wrappers(&mut self) {
        let _ = self.execute_internal_script(
            "if (typeof globalThis._pruneDetachedPinnedWrappers === 'function') globalThis._pruneDetachedPinnedWrappers();",
        );
    }

    pub fn idle_gc(&mut self) {
        self.prune_detached_wrappers();
        self.rt.run_gc();
        self.run_jobs();
    }

    pub fn tick(&mut self) -> bool {
        const MAX_CALLBACKS_PER_TICK: usize = 5;
        #[cfg(target_pointer_width = "32")]
        const CALLBACK_TIMEOUT: Duration = Duration::from_millis(10_000);
        #[cfg(not(target_pointer_width = "32"))]
        const CALLBACK_TIMEOUT: Duration = Duration::from_millis(2500);
        let scripts = self
            .event_loop
            .borrow_mut()
            .drain_due_limited(MAX_CALLBACKS_PER_TICK);
        for s in scripts {
            let _ = self.execute_script_with_name_and_timeout("<event_loop>", &s, CALLBACK_TIMEOUT);
        }
        self.drain_pending_jobs();

        let dirty = *self.dom_dirty.borrow();
        if dirty {
            *self.dom_dirty.borrow_mut() = false;
        }
        dirty
    }

    pub fn has_pending_event_loop_work(&self) -> bool {
        self.event_loop
            .borrow()
            .has_expeditable_work(Duration::from_millis(250))
    }

    pub fn run_animation_frame(&mut self) {
        self.event_loop.borrow_mut().expedite_timers();
        let _ = self.tick();
        self.run_jobs();
    }

    pub fn pump_event_loop(&mut self, max_frames: usize) {
        for _ in 0..max_frames {
            let pending = self.event_loop.borrow_mut().expedite_timers();
            if pending == 0 {
                self.run_jobs();
                break;
            }
            let _ = self.tick();
            self.run_jobs();
        }
    }

    pub fn run_jobs(&mut self) {
        let watchdog = ExecutionWatchdog::new(
            self.interrupt.clone(),
            Duration::from_secs(5),
            "mango-job-queue-watchdog",
        );
        self.drain_pending_jobs();
        if watchdog.finish() {
            log::warn!("JavaScript job queue exceeded its budget");
        }
    }

    pub fn clear_timers(&mut self) {
        self.event_loop.borrow_mut().clear_all();
    }

    pub fn has_pending_timers(&self) -> bool {
        self.event_loop.borrow().has_pending_timers()
    }

    pub fn next_timer_deadline(&self) -> Option<std::time::Instant> {
        self.event_loop.borrow().next_deadline()
    }

    pub fn heap_size_bytes(&mut self) -> usize {
        self.rt.memory_usage().memory_used_size.max(0) as usize
    }

    pub fn perform_idle_gc_step(&mut self) {
        self.prune_detached_wrappers();
        self.rt.run_gc();
        self.run_jobs();
    }

    pub fn purge_memory(&mut self) {
        self.prune_detached_wrappers();
        self.rt.run_gc();
        self.run_jobs();
    }

    pub fn force_gc(&mut self) {
        self.gc();
    }

    pub fn gc(&mut self) {
        self.prune_detached_wrappers();
        self.rt.run_gc();
        self.run_jobs();
    }

    pub(crate) fn eval_bool_script(&mut self, script: &str) -> Result<bool, String> {
        let watchdog = ExecutionWatchdog::new(
            self.interrupt.clone(),
            Duration::from_secs(5),
            "mango-event-watchdog",
        );
        let result: Result<bool, String> = self.ctx.with(|ctx| {
            let mut opts = EvalOptions::default();
            opts.global = true;
            opts.strict = false;
            opts.filename = Some("<dispatch>".to_string());
            let val: Value<'_> = ctx
                .eval_with_options(script, opts)
                .catch(&ctx)
                .map_err(|e| format!("Dispatch error: {}", format_caught_error(e)))?;
            Ok(crate::ops::quickjs_bridge::FromQjsArg::from_qjs_arg(&ctx, val).unwrap_or(false))
        });
        if result.is_ok() {
            self.drain_pending_jobs();
        }
        if watchdog.finish() {
            return Err("JavaScript event handler timed out".to_string());
        }
        result
    }
}

impl Drop for JsRuntime {
    fn drop(&mut self) {
        self.clear_timers();
        if let Ok(doc) = self.document.try_borrow() {
            mango_render::remove_canvases_for_document(doc.id());
        }
        self.worker_manager.terminate_all();
    }
}
