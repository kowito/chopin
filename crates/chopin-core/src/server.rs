//! High-level application builder ([`Chopin`]) and low-level server ([`Server`]).
//!
//! Most applications use the builder pattern via [`Chopin`]:
//!
//! ```rust,no_run
//! use chopin_core::{get, Context, Response, Chopin};
//!
//! #[get("/")]
//! fn index(_ctx: Context) -> Response { Response::text("ok") }
//!
//! fn main() {
//!     Chopin::new()
//!         .mount_all_routes()      // collect routes registered via #[get]/etc.
//!         .with_worker_init(|| {}) // optional: run once per worker thread
//!         .serve("0.0.0.0:8080")
//!         .unwrap();
//! }
//! ```
//!
//! For programmatic route registration use [`Server`] + [`Router`] directly:
//!
//! ```rust,no_run
//! use chopin_core::{Router, Context, Response, Server};
//!
//! fn main() {
//!     let mut router = Router::new();
//!     router.get("/ping", |_ctx: Context| Response::text("pong"));
//!     Server::bind("0.0.0.0:8080").serve(router).unwrap();
//! }
//! ```
// src/server.rs
use crate::error::ChopinError;
use crate::router::Router;
use crate::syscalls::{self};
use crate::worker::Worker;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

/// High-level application builder for Chopin.
///
/// Collects routes registered via `#[get]`/`#[post]`/… macros, optionally
/// mounts OpenAPI documentation, and starts the multi-threaded server.
///
/// # Example
///
/// ```rust,no_run
/// use chopin_core::{get, Context, Response, Chopin};
///
/// #[get("/")]
/// fn index(_ctx: Context) -> Response {
///     Response::text("Hello!")
/// }
///
/// fn main() {
///     Chopin::new()
///         .mount_all_routes()
///         .serve("0.0.0.0:8080")
///         .unwrap();
/// }
/// ```
pub struct Chopin {
    router: Router,
    max_request_size: Option<usize>,
    timeouts: Timeouts,
    port_sharing: bool,
    worker_init: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for Chopin {
    fn default() -> Self {
        Self::new()
    }
}

impl Chopin {
    /// Create a new Chopin application with an empty router.
    pub fn new() -> Self {
        Self {
            router: Router::new(),
            max_request_size: None,
            timeouts: Timeouts::default(),
            port_sharing: false,
            worker_init: None,
        }
    }

    /// Register a callback that runs once on every worker thread at startup.
    ///
    /// Use this to initialise per-thread resources such as database pools:
    ///
    /// ```rust,ignore
    /// Chopin::new()
    ///     .with_worker_init(|| {
    ///         chopin_pg::init_pool("postgres://user:pass@localhost/mydb", 4)
    ///             .expect("pool init failed");
    ///     })
    ///     .mount_all_routes()
    ///     .serve("0.0.0.0:8080")
    ///     .unwrap();
    /// ```
    pub fn with_worker_init(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.worker_init = Some(Arc::new(f));
        self
    }

    /// Apply a global middleware function pointer to all routes.
    ///
    /// For closures that capture environment, use [`layer_fn`](Self::layer_fn) instead.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// fn log_mw(ctx: Context, next: BoxedHandler) -> Response {
    ///     println!("→ {}", ctx.req.path);
    ///     next(ctx)
    /// }
    ///
    /// Chopin::new().mount_all_routes().layer(log_mw).serve("0.0.0.0:8080").unwrap();
    /// ```
    pub fn layer(mut self, mw: crate::router::MiddlewareFn) -> Self {
        self.router.layer(mw);
        self
    }

    /// Apply a global closure middleware to all routes.
    ///
    /// Unlike [`layer`](Self::layer), this accepts closures that capture environment
    /// (e.g. `Arc<T>` state, config values). Call `next(ctx)` to continue processing,
    /// or return a [`Response`](crate::http::Response) directly to short-circuit.
    ///
    /// It may be called before or after `.mount_all_routes()` (chains are built
    /// when the server starts). Global middleware — fn pointers from
    /// [`layer`](Self::layer) and closures from `layer_fn` alike — runs in
    /// registration order: the first one registered is the outermost.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use std::sync::Arc;
    /// use chopin_core::{Context, Response, Chopin};
    ///
    /// let api_key = Arc::new("secret123".to_string());
    ///
    /// Chopin::new()
    ///     .layer_fn(move |ctx, next| {
    ///         if ctx.header("x-api-key") != Some(api_key.as_str()) {
    ///             return Response::unauthorized();
    ///         }
    ///         next(ctx)
    ///     })
    ///     .mount_all_routes()
    ///     .serve("0.0.0.0:8080")
    ///     .unwrap();
    /// ```
    pub fn layer_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(crate::http::Context, crate::router::BoxedHandler) -> crate::http::Response
            + Send
            + Sync
            + 'static,
    {
        self.router.layer_fn(f);
        self
    }

    /// Discover and register all routes annotated with `#[get]`, `#[post]`, etc.
    pub fn mount_all_routes(mut self) -> Self {
        for route in inventory::iter::<crate::router::RouteDef> {
            self.router.add(route.method, route.path, route.handler);
        }
        self.router.finalize();
        self
    }

    /// Enable the built-in OpenAPI documentation at `/openapi.json` and `/docs`.
    pub fn with_openapi(mut self) -> Self {
        self.router
            .get("/openapi.json", crate::openapi::openapi_json_handler);
        self.router
            .get("/docs", crate::openapi::scalar_docs_handler);
        self
    }

    /// Mount the built-in Prometheus metrics endpoint at the given path.
    ///
    /// The metrics page is available immediately after the server starts.
    /// Aggregate counters across all worker threads are rendered in the
    /// [Prometheus exposition format](https://prometheus.io/docs/instrumenting/exposition_formats/).
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// Chopin::new().mount_all_routes().with_metrics("/metrics").serve("0.0.0.0:8080").unwrap();
    /// ```
    pub fn with_metrics(mut self, path: &'static str) -> Self {
        self.router
            .get(path, crate::metrics::prometheus_metrics_handler);
        self
    }

    /// Mount a built-in health check endpoint at the given path.
    ///
    /// Returns `200 OK` with a JSON body containing server uptime, worker
    /// count, total request count, and active connection count. Suitable for
    /// Kubernetes liveness/readiness probes and AWS ALB health checks.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// Chopin::new().mount_all_routes().with_health("/health").serve("0.0.0.0:8080").unwrap();
    /// ```
    pub fn with_health(mut self, path: &'static str) -> Self {
        self.router.get(path, crate::metrics::health_handler);
        self
    }

    /// Initialise structured JSON logging to stderr using `tracing-subscriber`.
    ///
    /// Log level is controlled by the `RUST_LOG` environment variable
    /// (default: `info`). Requires the `logging` feature flag.
    ///
    /// # Example
    ///
    /// ```bash
    /// RUST_LOG=debug cargo run
    /// ```
    #[cfg(feature = "logging")]
    pub fn with_logging(self) -> Self {
        use tracing_subscriber::{EnvFilter, fmt};
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        fmt().json().with_env_filter(filter).init();
        self
    }

    /// Override the maximum allowed request size (headers + body) in bytes.
    ///
    /// Requests exceeding this are rejected with `413 Content Too Large`.
    /// Defaults to 4 MiB (overridable via `CHOPIN_MAX_REQUEST_SIZE` env var).
    /// See [`Server::with_max_request_size`] for how it bounds memory.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// Chopin::new()
    ///     .mount_all_routes()
    ///     .with_max_request_size(10 * 1024 * 1024) // 10 MiB
    ///     .serve("0.0.0.0:8080")
    ///     .unwrap();
    /// ```
    pub fn with_max_request_size(mut self, bytes: usize) -> Self {
        self.max_request_size = Some(bytes);
        self
    }

    /// Allow sharing the port with other processes; see
    /// [`Server::with_port_sharing`].
    pub fn with_port_sharing(mut self, enabled: bool) -> Self {
        self.port_sharing = enabled;
        self
    }

    /// Idle timeout; see [`Server::with_idle_timeout`].
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.idle = Some(timeout);
        self
    }

    /// Request-head timeout; see [`Server::with_header_timeout`].
    pub fn with_header_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.header = Some(timeout);
        self
    }

    /// Shutdown drain timeout; see [`Server::with_drain_timeout`].
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.drain = Some(timeout);
        self
    }

    /// Start the server, binding to `host_port` (e.g. `"0.0.0.0:8080"`).
    pub fn serve(self, host_port: &str) -> crate::error::ChopinResult<()> {
        let mut server = Server::bind(host_port).with_port_sharing(self.port_sharing);
        server.timeouts = self.timeouts;
        if let Some(size) = self.max_request_size {
            server = server.with_max_request_size(size);
        }
        if let Some(init) = self.worker_init {
            server = server.with_worker_init_arc(init);
        }
        server.serve(self.router)
    }

    /// Start the server with TLS, binding to `host_port`.
    ///
    /// Requires the `tls` feature flag.
    #[cfg(feature = "tls")]
    pub fn serve_tls(
        self,
        host_port: &str,
        cert_path: &str,
        key_path: &str,
    ) -> crate::error::ChopinResult<()> {
        let mut server = Server::bind(host_port)
            .with_port_sharing(self.port_sharing)
            .with_tls(cert_path, key_path)?;
        server.timeouts = self.timeouts;
        if let Some(size) = self.max_request_size {
            server = server.with_max_request_size(size);
        }
        if let Some(init) = self.worker_init {
            server = server.with_worker_init_arc(init);
        }
        server.serve(self.router)
    }
}

/// Low-level multi-threaded server.
///
/// Use this when you want full control over the [`Router`] (e.g. adding
/// middleware, merging sub-routers) instead of the macro-driven [`Chopin`]
/// builder.
///
/// # Example
///
/// ```rust,ignore
/// use chopin_core::{Router, Server, Context, Response};
///
/// fn ping(_ctx: Context) -> Response { Response::text("pong") }
///
/// let mut router = Router::new();
/// router.get("/ping", ping);
///
/// Server::bind("0.0.0.0:8080")
///     .workers(4)
///     .serve(router)
///     .unwrap();
/// ```
pub struct Server {
    host_port: String,
    workers: usize,
    /// Phase 3.2 Option C: cap on pipelined requests batched per event-loop
    /// iteration.  0 = unlimited (default).
    max_pipeline_depth: u32,
    /// Maximum allowed request size (headers + body) in bytes.
    /// `None` means use the worker default (4 MiB / env override).
    max_request_size: Option<usize>,
    /// Connection timeouts (`None`: worker default / env override).
    timeouts: Timeouts,
    /// Let another process listen on the same port (see `with_port_sharing`).
    port_sharing: bool,
    /// Optional callback invoked once per worker thread at startup.
    /// Used to initialise per-thread resources (e.g. database pools).
    worker_init: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(feature = "tls")]
    tls_config: Option<crate::tls::TlsServerConfig>,
}

impl Server {
    /// Bind to the given address. Defaults to one worker per logical CPU.
    pub fn bind(host_port: &str) -> Self {
        Self {
            host_port: host_port.to_string(),
            workers: num_cpus::get(),
            max_pipeline_depth: 0,
            max_request_size: None,
            timeouts: Timeouts::default(),
            port_sharing: false,
            worker_init: None,
            #[cfg(feature = "tls")]
            tls_config: None,
        }
    }

    /// Register a callback that runs once on every worker thread at startup.
    ///
    /// Ideal for initialising per-thread resources such as database pools:
    ///
    /// ```rust,ignore
    /// Server::bind("0.0.0.0:8080")
    ///     .with_worker_init(|| {
    ///         chopin_pg::init_pool("postgres://user:pass@localhost/mydb", 4)
    ///             .expect("pool init failed");
    ///     })
    ///     .serve(router)
    ///     .unwrap();
    /// ```
    pub fn with_worker_init(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.worker_init = Some(Arc::new(f));
        self
    }

    /// Internal: accept a pre-boxed init fn (used by `Chopin::serve`).
    pub(crate) fn with_worker_init_arc(mut self, f: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.worker_init = Some(f);
        self
    }

    /// Set the number of worker threads (defaults to `num_cpus::get()`).
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = workers;
        self
    }

    /// Limit the number of pipelined HTTP requests processed per event-loop
    /// iteration before forcing a write flush.
    ///
    /// Setting this improves fairness when clients send many back-to-back
    /// pipelined requests: after `depth` requests are batched and serialised,
    /// their responses are flushed and other connections get a turn.
    ///
    /// `0` (the default) means unlimited — all buffered pipelined requests are
    /// handled before yielding, which maximises throughput for pipeline-heavy
    /// clients.
    pub fn with_max_pipeline_depth(mut self, depth: u32) -> Self {
        self.max_pipeline_depth = depth;
        self
    }

    /// Override the maximum allowed request size (headers + body combined) in bytes.
    ///
    /// Requests that exceed this limit are rejected with `413 Content Too Large`
    /// (`431` when the header section alone is too large; it is also capped at
    /// 64 KiB), after which the connection is closed.
    /// Defaults to 4 MiB (overridable via the `CHOPIN_MAX_REQUEST_SIZE` env var).
    ///
    /// A request is buffered in full before its handler runs, so this is also
    /// the most a single connection's read buffer can grow to: it starts at
    /// 32 KiB, grows on demand while a large request arrives, and shrinks
    /// back once the request has been handled.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// Server::bind("0.0.0.0:8080")
    ///     .with_max_request_size(10 * 1024 * 1024) // 10 MiB
    ///     .serve(router)
    ///     .unwrap();
    /// ```
    pub fn with_max_request_size(mut self, bytes: usize) -> Self {
        self.max_request_size = Some(bytes);
        self
    }

    /// Close a connection that makes no progress for `timeout`: a keep-alive
    /// connection waiting for its next request, a stalled request body
    /// (answered with `408 Request Timeout`), or a client that stopped
    /// reading its response.  Defaults to 30 s (overridable via the
    /// `CHOPIN_IDLE_TIMEOUT_MS` env var).  Timeouts have a resolution of
    /// 100 ms.
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.idle = Some(timeout);
        self
    }

    /// Require the head of every request (request line and header fields) to
    /// arrive within `timeout` of its first byte — however steadily it
    /// trickles in — or answer `408 Request Timeout` and close: a defence
    /// against slowloris-style clients.  Defaults to 15 s (overridable via
    /// the `CHOPIN_HEADER_TIMEOUT_MS` env var).
    pub fn with_header_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.header = Some(timeout);
        self
    }

    /// On shutdown (SIGINT / SIGTERM) the server stops accepting, closes idle
    /// connections and lets in-flight requests finish; after `timeout` the
    /// workers exit regardless.  Defaults to 30 s (overridable via the
    /// `CHOPIN_DRAIN_TIMEOUT_MS` env var).
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.timeouts.drain = Some(timeout);
        self
    }

    /// Allow other processes to listen on the same port.
    ///
    /// Workers listen with `SO_REUSEPORT`, which on its own would let a
    /// second server started on an occupied port (a stale instance, another
    /// app) bind without error and silently take a share of the connections.
    /// So by default [`serve`](Server::serve) first checks that nothing else
    /// listens on the address and fails with `AddrInUse` if something does.
    ///
    /// Enable this for a zero-downtime handover, where the new process binds
    /// while the old one still serves and the old one then shuts down.  The
    /// kernel only lets processes of the same user share a port.
    pub fn with_port_sharing(mut self, enabled: bool) -> Self {
        self.port_sharing = enabled;
        self
    }

    /// Enable TLS using PEM certificate and key files.
    ///
    /// Requires the `tls` feature flag.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// Server::bind("0.0.0.0:443")
    ///     .with_tls("cert.pem", "key.pem")
    ///     .unwrap()
    ///     .serve(router)
    ///     .unwrap();
    /// ```
    #[cfg(feature = "tls")]
    pub fn with_tls(mut self, cert_path: &str, key_path: &str) -> crate::error::ChopinResult<Self> {
        let cfg = crate::tls::TlsServerConfig::from_pem_files(cert_path, key_path)
            .map_err(crate::error::ChopinError::Other)?;
        self.tls_config = Some(cfg);
        Ok(self)
    }

    /// Start the server with the provided router. Spawns one thread per worker,
    /// each pinned to a CPU core, and blocks until shutdown.
    ///
    /// Every worker's listening socket is bound before any worker starts, so
    /// an invalid or unresolvable address, or a port already in use (also by
    /// another `SO_REUSEPORT` server, unless
    /// [`with_port_sharing`](Server::with_port_sharing) is enabled), is
    /// returned as an error instead of leaving a server that listens nowhere.
    /// The address may be an IPv4 or IPv6 literal (`"[::1]:8080"`) or a host
    /// name (`"localhost:8080"`; an IPv4 address is preferred when the name
    /// has several).  Port `0` picks a free port, shared by all workers.
    ///
    /// The first `serve` in a process installs a SIGINT/SIGTERM handler that
    /// gracefully shuts down every server in the process.
    pub fn serve(self, mut router: Router) -> crate::error::ChopinResult<()> {
        // The io_uring event loop does not implement TLS: refuse rather than
        // silently serve plaintext on a server configured for TLS.
        #[cfg(all(target_os = "linux", feature = "io-uring", feature = "tls"))]
        if self.tls_config.is_some() {
            return Err(crate::error::ChopinError::Other(
                "TLS is not supported with the `io-uring` feature; build without \
                 `io-uring` to serve TLS"
                    .into(),
            ));
        }

        // Sort children at every trie level for binary-search matching.
        router.finalize();

        let workers = self.workers.max(1);
        let listeners = bind_listeners(&self.host_port, workers, self.port_sharing)?;
        let shutdown_flag = shutdown_flag()?;

        let core_ids = core_affinity::get_core_ids().unwrap_or_default();

        let mut worker_metrics: Vec<Arc<crate::metrics::WorkerMetrics>> =
            Vec::with_capacity(workers);
        for _ in 0..workers {
            worker_metrics.push(Arc::new(crate::metrics::WorkerMetrics::new()));
        }

        // Register metrics globally so /metrics and /health handlers can read them.
        crate::metrics::register_global_metrics(Arc::new(worker_metrics.clone()));

        tracing::info!(
            address = %self.host_port,
            workers,
            "Chopin server starting"
        );

        let mut handles: Vec<thread::JoinHandle<()>> = Vec::with_capacity(workers);
        for (i, (metrics_worker, listener)) in worker_metrics.iter().zip(listeners).enumerate() {
            let core_id = (!core_ids.is_empty()).then(|| core_ids[i % core_ids.len()]);
            let router_clone = router.clone();
            let shutdown = shutdown_flag.clone();
            let metrics_worker = metrics_worker.clone();

            #[cfg(feature = "tls")]
            let tls_clone = self.tls_config.clone();

            let max_pipeline_depth_clone = self.max_pipeline_depth;
            let max_request_size_clone = self.max_request_size;
            let timeouts = self.timeouts;
            let worker_init_clone = self.worker_init.clone();

            let handle = thread::Builder::new()
                .name(format!("chopin-worker-{}", i))
                .spawn(move || {
                    if let Some(id) = core_id {
                        core_affinity::set_for_current(id);
                    }

                    // Invoke the user-supplied per-thread init callback (e.g. db pool init).
                    if let Some(ref init_fn) = worker_init_clone {
                        init_fn();
                    }

                    tracing::debug!(worker_id = i, "Worker thread started");

                    // The worker owns (and eventually closes) its listener.
                    let mut worker =
                        Worker::new(i, router_clone, metrics_worker, listener.into_raw());
                    #[cfg(feature = "tls")]
                    if let Some(cfg) = tls_clone {
                        worker.set_tls_config(cfg);
                    }
                    if max_pipeline_depth_clone > 0 {
                        worker.set_max_pipeline_depth(max_pipeline_depth_clone);
                    }
                    if let Some(max_req) = max_request_size_clone {
                        worker.set_max_request_size(max_req);
                    }
                    if let Some(t) = timeouts.idle {
                        worker.set_idle_timeout(t);
                    }
                    if let Some(t) = timeouts.header {
                        worker.set_header_timeout(t);
                    }
                    if let Some(t) = timeouts.drain {
                        worker.set_drain_timeout(t);
                    }
                    if let Err(e) = worker.run(shutdown) {
                        tracing::error!(worker_id = i, error = %e, "Worker exited with error");
                    }
                })
                .map_err(ChopinError::from)?;

            handles.push(handle);
        }

        for handle in handles {
            let _ = handle.join();
        }

        tracing::info!("All workers stopped — server shutdown complete");
        Ok(())
    }
}

/// Optional connection timeouts (`None`: the worker default / env override).
#[derive(Clone, Copy, Default)]
struct Timeouts {
    idle: Option<Duration>,
    header: Option<Duration>,
    drain: Option<Duration>,
}

/// The process-wide shutdown flag, set on SIGINT / SIGTERM.  The handler is
/// installed once, by the first `serve` (a signal handler is process-wide and
/// can only be installed once); later servers share it.
fn shutdown_flag() -> crate::error::ChopinResult<Arc<AtomicBool>> {
    static FLAG: OnceLock<Result<Arc<AtomicBool>, String>> = OnceLock::new();
    FLAG.get_or_init(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let signal = flag.clone();
        ctrlc::set_handler(move || {
            tracing::info!("Shutdown signal received — draining connections");
            signal.store(true, Ordering::Release);
        })
        .map(|()| flag)
        .map_err(|e| format!("Failed to set Ctrl-C handler: {e}"))
    })
    .clone()
    .map_err(ChopinError::Other)
}

/// A listening socket, closed on drop unless handed over with `into_raw`.
struct Listener(i32);

impl Listener {
    fn into_raw(self) -> i32 {
        let fd = self.0;
        std::mem::forget(self);
        fd
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

/// Resolve `host_port` and bind one `SO_REUSEPORT` listener per worker.
///
/// Unless `port_sharing` is set, first bind a plain listener (no
/// `SO_REUSEPORT`) and drop it: that fails with `AddrInUse` if any other
/// socket listens on the address, which the `SO_REUSEPORT` binds alone
/// would not report.
fn bind_listeners(
    host_port: &str,
    count: usize,
    port_sharing: bool,
) -> crate::error::ChopinResult<Vec<Listener>> {
    let context =
        |e: io::Error| ChopinError::Io(io::Error::new(e.kind(), format!("{host_port}: {e}")));
    let Parts { host, port } = parse_host_port(host_port)?;
    let mut addr = syscalls::resolve_listen_addr(&host, port).map_err(context)?;
    if !port_sharing && addr.port() != 0 {
        std::net::TcpListener::bind(addr).map_err(|e| {
            if e.kind() == io::ErrorKind::AddrInUse {
                ChopinError::Io(io::Error::new(
                    e.kind(),
                    format!(
                        "{host_port}: address already in use by another listener \
                         (Server::with_port_sharing(true) shares it deliberately)"
                    ),
                ))
            } else {
                context(e)
            }
        })?;
    }
    let mut listeners = Vec::with_capacity(count);
    for _ in 0..count {
        let fd = syscalls::create_listen_socket_reuseport_addr(&addr).map_err(|e| match e {
            ChopinError::Io(e) => context(e),
            other => other,
        })?;
        let listener = Listener(fd);
        if addr.port() == 0 {
            // Let every worker listen on the port the kernel picked.
            addr.set_port(syscalls::local_port(listener.0).map_err(context)?);
        }
        listeners.push(listener);
    }
    Ok(listeners)
}

struct Parts {
    host: String,
    port: u16,
}

fn parse_host_port(hp: &str) -> crate::error::ChopinResult<Parts> {
    // D.6: Support IPv6 bracket notation, e.g. "[::1]:8080"
    if let Some(rest) = hp.strip_prefix('[') {
        // IPv6 bracketed form: [host]:port
        let bracket_end = rest.find(']').ok_or_else(|| {
            crate::error::ChopinError::Other("Missing closing ']' in IPv6 address".to_string())
        })?;
        let host = rest[..bracket_end].to_string();
        let after = &rest[bracket_end + 1..];
        let port_str = after.strip_prefix(':').ok_or_else(|| {
            crate::error::ChopinError::Other("Missing port after IPv6 address".to_string())
        })?;
        let port = port_str
            .parse::<u16>()
            .map_err(|_| crate::error::ChopinError::Other("Invalid port number".to_string()))?;
        Ok(Parts { host, port })
    } else {
        // IPv4 / hostname: split on last colon
        let colon = hp.rfind(':').ok_or_else(|| {
            crate::error::ChopinError::Other("Missing port in address".to_string())
        })?;
        let host = hp[..colon].to_string();
        let port = hp[colon + 1..]
            .parse::<u16>()
            .map_err(|_| crate::error::ChopinError::Other("Invalid port number".to_string()))?;
        Ok(Parts { host, port })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ipv4() {
        let p = parse_host_port("0.0.0.0:8080").unwrap();
        assert_eq!(p.host, "0.0.0.0");
        assert_eq!(p.port, 8080);
    }

    #[test]
    fn test_parse_ipv6_bracket() {
        let p = parse_host_port("[::1]:9090").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 9090);
    }

    #[test]
    fn test_parse_ipv6_full() {
        let p = parse_host_port("[::]:3000").unwrap();
        assert_eq!(p.host, "::");
        assert_eq!(p.port, 3000);
    }

    #[test]
    fn test_parse_localhost() {
        let p = parse_host_port("localhost:4000").unwrap();
        assert_eq!(p.host, "localhost");
        assert_eq!(p.port, 4000);
    }

    #[test]
    fn test_parse_missing_port() {
        assert!(parse_host_port("0.0.0.0").is_err());
    }
}
