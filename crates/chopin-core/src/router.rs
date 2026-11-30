//! Radix-tree router with a static fast-table for zero-allocation hot-path matching.
//!
//! Routes are typically registered via the `#[get]`/`#[post]`/… attribute macros and
//! collected at link time.  For programmatic registration, use [`Router`] directly:
//!
//! ```rust,no_run
//! use chopin_core::{Router, Context, Response, Server};
//!
//! fn ping(_ctx: Context) -> Response { Response::text("pong") }
//!
//! fn main() {
//!     let mut router = Router::new();
//!     router.get("/ping", ping);
//!     Server::bind("0.0.0.0:8080").serve(router).unwrap();
//! }
//! ```
// src/router.rs
use crate::http::{Context, MAX_PARAMS, Method, Response};
use std::collections::HashMap;
use std::sync::Arc;

/// A route handler — a plain function pointer taking a [`Context`] and returning a [`Response`].
pub type Handler = fn(Context) -> Response;

/// A boxed handler used internally for middleware composition.
pub type BoxedHandler = Arc<dyn Fn(Context) -> Response + Send + Sync>;

/// A middleware function pointer. Receives the request context and the next handler in the chain.
///
/// For closures that capture environment, use [`BoxedMiddleware`] via [`Router::layer_fn`].
pub type MiddlewareFn = fn(Context, BoxedHandler) -> Response;

/// A heap-allocated middleware that can capture environment (closures, `Arc` state, etc.).
///
/// Created from any `Fn(Context, BoxedHandler) -> Response + Send + Sync + 'static` via
/// [`Router::layer_fn`] or [`Chopin::layer_fn`](crate::Chopin::layer_fn).
///
/// # Example
/// ```rust,ignore
/// router.layer_fn(|ctx, next| {
///     println!("→ {}", ctx.req.path);
///     let res = next(ctx);
///     println!("← {}", res.status);
///     res
/// });
/// ```
pub type BoxedMiddleware = Arc<dyn Fn(Context, BoxedHandler) -> Response + Send + Sync>;

/// One registered middleware layer.  Function-pointer and closure middleware
/// are kept in a single list per scope so that registration order — not the
/// kind of middleware — decides nesting.
#[derive(Clone)]
pub(crate) enum Layer {
    Fn(MiddlewareFn),
    Boxed(BoxedMiddleware),
}

impl Layer {
    /// Wrap `next` in this layer.
    fn wrap(&self, next: BoxedHandler) -> BoxedHandler {
        match self {
            Layer::Fn(mw) => {
                let mw = *mw;
                Arc::new(move |ctx| mw(ctx, next.clone()))
            }
            Layer::Boxed(mw) => {
                let mw = mw.clone();
                Arc::new(move |ctx| mw(ctx, next.clone()))
            }
        }
    }
}

pub const MAX_MIDDLEWARE: usize = 8;
pub const MAX_SEGMENTS: usize = 16;
const METHOD_COUNT: usize = 10;

/// Result of a successful route match.
pub type RouteMatch<'a> = (
    &'a Handler,
    [(&'a str, &'a str); MAX_PARAMS],
    u8,
    Option<&'a BoxedHandler>, // pre-composed middleware chain; None when no middleware
);

/// A static route definition registered via `#[get("/path")]` and friends.
///
/// Collected at link time using the `inventory` crate — no manual registration needed.
#[derive(Clone, Copy)]
pub struct RouteDef {
    pub method: Method,
    pub path: &'static str,
    pub handler: Handler,
    pub summary: &'static str,
    pub description: &'static str,
}

inventory::collect!(RouteDef);

#[derive(Clone)]
pub(crate) struct RouteNode {
    pub(crate) path: String,
    pub(crate) handlers: [Option<Handler>; METHOD_COUNT],
    pub(crate) children: Vec<RouteNode>,
    pub(crate) is_param: bool,
    pub(crate) param_name: Option<String>,
    pub(crate) is_wildcard: bool,
    /// Path-scoped layers: apply to every handler at or below this node.
    pub(crate) layers: Vec<Layer>,
    /// Layers that apply to one handler only (the global layers of a router
    /// that was [`Router::merge`]d in).  They wrap outside the path layers.
    pub(crate) handler_layers: [Vec<Layer>; METHOD_COUNT],
    pub(crate) composed_handlers: [Option<BoxedHandler>; METHOD_COUNT],
}

impl RouteNode {
    pub(crate) fn new(path: String) -> Self {
        Self {
            path,
            handlers: [None; METHOD_COUNT],
            children: Vec::new(),
            is_param: false,
            param_name: None,
            is_wildcard: false,
            layers: Vec::new(),
            handler_layers: std::array::from_fn(|_| Vec::new()),
            composed_handlers: std::array::from_fn(|_| None),
        }
    }
}

type FastEntry = (Handler, Option<BoxedHandler>);

/// Methods a route can be registered for, in `Allow` header order.
const ROUTABLE_METHODS: [Method; 9] = [
    Method::Get,
    Method::Head,
    Method::Post,
    Method::Put,
    Method::Patch,
    Method::Delete,
    Method::Options,
    Method::Trace,
    Method::Connect,
];

fn method_name(m: Method) -> &'static str {
    match m {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Put => "PUT",
        Method::Delete => "DELETE",
        Method::Patch => "PATCH",
        Method::Head => "HEAD",
        Method::Options => "OPTIONS",
        Method::Trace => "TRACE",
        Method::Connect => "CONNECT",
        Method::Unknown => "",
    }
}

/// Map Method enum to array index for O(1) dispatch
#[inline(always)]
fn method_index(m: Method) -> usize {
    m as usize
}

/// A trie-based HTTP router with O(path-depth) matching.
///
/// Supports static segments, named parameters (`:id`), wildcards (`*path`),
/// and per-route or global middleware.
///
/// # Example
///
/// ```rust,ignore
/// use chopin_core::{Router, Method, Context, Response};
///
/// fn hello(_ctx: Context) -> Response {
///     Response::text("hello")
/// }
///
/// let mut router = Router::new();
/// router.get("/hello", hello);
/// ```
#[derive(Clone)]
pub struct Router {
    pub(crate) root: RouteNode,
    /// Layers applied to every route, outermost first.
    pub(crate) global_layers: Vec<Layer>,
    /// O(1) fast path for exact, static (no param/wildcard) routes.
    /// Keyed by `(method_index, path)` — built once at `finalize()` time.
    /// Avoids trie traversal for the common TFB benchmark paths like `/plaintext`, `/json`.
    /// One map per method, keyed by `Box<str>` so lookups borrow the request
    /// path (`&str`) — no allocation on the hot path.
    fast_table: [HashMap<Box<str>, FastEntry>; METHOD_COUNT],
}

impl Router {
    /// Create a new empty router.
    pub fn new() -> Self {
        Self {
            root: RouteNode::new(String::new()),
            global_layers: Vec::new(),
            fast_table: std::array::from_fn(|_| HashMap::new()),
        }
    }

    /// Register a handler for the given HTTP method and path.
    ///
    /// Path segments starting with `:` are captured as named parameters;
    /// segments starting with `*` match the rest of the URL.
    ///
    /// # Panics
    ///
    /// At registration time (i.e. at startup) if the route is invalid or
    /// conflicts with an existing one: more than [`MAX_SEGMENTS`] segments, a
    /// wildcard that is not the last segment, an empty parameter name, a
    /// parameter whose name differs from another route's parameter at the
    /// same position (`/users/:id` vs `/users/:user_id/posts`), or the same
    /// method and path registered twice.
    pub fn add(&mut self, method: Method, path: &str, handler: Handler) {
        // Stack-allocated segments — no Vec heap allocation
        let mut seg_buf = [""; MAX_SEGMENTS];
        let mut seg_count = 0;
        for s in path.split('/').filter(|s| !s.is_empty()) {
            assert!(
                seg_count < MAX_SEGMENTS,
                "route `{path}` has more than {MAX_SEGMENTS} path segments"
            );
            seg_buf[seg_count] = s;
            seg_count += 1;
        }
        let mut current = &mut self.root;

        for (i, &segment) in seg_buf[..seg_count].iter().enumerate() {
            // Check if segment is a param or wildcard
            let is_param = segment.starts_with(':');
            let is_wildcard = segment.starts_with('*');
            assert!(
                !is_wildcard || i + 1 == seg_count,
                "route `{path}`: a wildcard (`{segment}`) must be the last segment"
            );
            assert!(
                !(is_param || is_wildcard) || segment.len() > 1,
                "route `{path}`: parameter `{segment}` needs a name"
            );

            let param_name = if is_param || is_wildcard {
                Some(segment[1..].to_string())
            } else {
                None
            };

            let segment_path = if is_param || is_wildcard {
                String::new()
            } else {
                segment.to_string()
            };

            // Find or create child
            let mut found_idx = None;
            for (i, child) in current.children.iter().enumerate() {
                if child.is_param == is_param
                    && child.is_wildcard == is_wildcard
                    && (is_param || is_wildcard || child.path == segment_path)
                {
                    found_idx = Some(i);
                    break;
                }
            }

            if let Some(idx) = found_idx {
                current = &mut current.children[idx];
                Self::check_param_name(current, param_name.as_deref(), path);
            } else {
                let mut new_node = RouteNode::new(segment_path);
                new_node.is_param = is_param;
                new_node.param_name = param_name;
                new_node.is_wildcard = is_wildcard;
                current.children.push(new_node);
                current = current.children.last_mut().unwrap();
            }
        }

        let slot = &mut current.handlers[method_index(method)];
        assert!(
            slot.is_none(),
            "route {} `{path}` is registered twice",
            method_name(method)
        );
        *slot = Some(handler);
    }

    /// Two routes may share a parameter position only if they use the same
    /// name for it; otherwise one handler would read its parameter under the
    /// other's name and get `None`.
    fn check_param_name(node: &RouteNode, name: Option<&str>, route: &str) {
        if let (Some(existing), Some(new)) = (node.param_name.as_deref(), name) {
            assert!(
                existing == new,
                "route `{route}`: parameter `{new}` conflicts with `{existing}` \
                 registered at the same position by another route"
            );
        }
    }

    /// Look up a handler for the given method and URL path.
    ///
    /// Returns the matched handler, captured path parameters, parameter count,
    /// and an optional pre-composed middleware chain.  A `HEAD` request with no
    /// `HEAD` handler uses the `GET` handler (the server omits the body).
    #[inline]
    pub fn match_route<'a>(&'a self, method: Method, path: &'a str) -> Option<RouteMatch<'a>> {
        match self.match_exact(method, path) {
            None if method == Method::Head => self.match_exact(Method::Get, path),
            found => found,
        }
    }

    /// Methods with a handler for `path`, as an `Allow` header value
    /// (`None` if no method matches).  `HEAD` is implied by `GET`.
    pub fn allowed_methods(&self, path: &str) -> Option<String> {
        let mut allow = String::new();
        for m in ROUTABLE_METHODS {
            if self.match_route(m, path).is_some() {
                if !allow.is_empty() {
                    allow.push_str(", ");
                }
                allow.push_str(method_name(m));
            }
        }
        (!allow.is_empty()).then_some(allow)
    }

    /// Respond to a request that matched no route, running the router's
    /// global middleware around the response (so logging, CORS, rate
    /// limiting, etc. also see unmatched requests):
    ///
    /// * the path exists for other methods → `405 Method Not Allowed` with an
    ///   `Allow` header (`OPTIONS` gets `204 No Content` with `Allow`);
    /// * otherwise → `404 Not Found`.
    ///
    /// Path-scoped middleware does not run for unmatched requests.
    pub fn dispatch_unmatched(&self, ctx: Context) -> Response {
        let base: BoxedHandler = match self.allowed_methods(ctx.req.path) {
            None => Arc::new(|_| Response::not_found()),
            Some(allow) if ctx.req.method == Method::Options => {
                Arc::new(move |_| Response::new(204).with_header("Allow", allow.clone()))
            }
            Some(allow) => {
                Arc::new(move |_| Response::new(405).with_header("Allow", allow.clone()))
            }
        };
        let handler = self
            .global_layers
            .iter()
            .rev()
            .fold(base, |next, layer| layer.wrap(next));
        handler(ctx)
    }

    #[inline]
    fn match_exact<'a>(&'a self, method: Method, path: &'a str) -> Option<RouteMatch<'a>> {
        // ── O(1) fast path: exact static routes (covers TFB /plaintext /json etc.) ──
        // Only valid for paths with no params/wildcards — checked at finalize() time.
        let midx = method_index(method);
        if let Some((h, composed)) = self.fast_table[midx].get(path) {
            return Some((h, [("", ""); MAX_PARAMS], 0, composed.as_ref()));
        }

        // Fast path for root "/" — skip segment splitting entirely
        if path == "/" || path.is_empty() {
            let idx = method_index(method);
            if let Some(ref h) = self.root.handlers[idx] {
                return Some((
                    h,
                    [("", ""); MAX_PARAMS],
                    0,
                    self.root.composed_handlers[idx].as_ref(),
                ));
            }
            return None;
        }

        // Trie traversal for dynamic routes (params, wildcards)
        let mut segments = [""; MAX_SEGMENTS];
        let mut seg_count: usize = 0;
        for s in path.split('/').filter(|s| !s.is_empty()) {
            if seg_count >= MAX_SEGMENTS {
                return None;
            }
            segments[seg_count] = s;
            seg_count += 1;
        }
        let segments = &segments[..seg_count];

        let mut params = [("", ""); MAX_PARAMS];
        let mut param_count: u8 = 0;

        let result = self.match_recursive(
            &self.root,
            method,
            path,
            segments,
            0,
            &mut params,
            &mut param_count,
        );
        result.map(|(h, c)| (h, params, param_count, c))
    }

    // Recursive hot-path matcher: arguments are kept separate (rather than
    // bundled in a struct) so they stay in registers.
    #[allow(clippy::collapsible_if, clippy::too_many_arguments)]
    #[inline(always)]
    fn match_recursive<'a, 'b>(
        &'a self,
        node: &'a RouteNode,
        method: Method,
        path: &'b str,
        segments: &[&'b str],
        depth: usize,
        params: &mut [(&'b str, &'b str); MAX_PARAMS],
        param_count: &mut u8,
    ) -> Option<(&'a Handler, Option<&'a BoxedHandler>)>
    where
        'a: 'b,
    {
        if depth == segments.len() {
            let idx = method_index(method);
            if let Some(ref h) = node.handlers[idx] {
                return Some((h, node.composed_handlers[idx].as_ref()));
            }
            return None;
        }

        let segment = segments[depth];

        // Count static children (they are sorted first after finalize())
        let static_end = node
            .children
            .partition_point(|c| !c.is_param && !c.is_wildcard);

        // Binary search over sorted static children for O(log n) exact match
        if static_end > 0 {
            let statics = &node.children[..static_end];
            if let Ok(idx) = statics.binary_search_by(|c| c.path.as_str().cmp(segment)) {
                if let Some(result) = self.match_recursive(
                    &statics[idx],
                    method,
                    path,
                    segments,
                    depth + 1,
                    params,
                    param_count,
                ) {
                    return Some(result);
                }
            }
        }

        // Try param match (children after static_end)
        for child in &node.children[static_end..] {
            if child.is_param {
                let old_count = *param_count;
                if (*param_count as usize) < MAX_PARAMS {
                    if let Some(ref name) = child.param_name {
                        params[*param_count as usize] = (name.as_str(), segment);
                        *param_count += 1;
                    }
                }
                if let Some(result) = self.match_recursive(
                    child,
                    method,
                    path,
                    segments,
                    depth + 1,
                    params,
                    param_count,
                ) {
                    return Some(result);
                }
                // Backtrack
                *param_count = old_count;
            }
        }

        // Try wildcard match (after params in sorted order).  A wildcard
        // captures the rest of the path, from this segment to the last one.
        for child in &node.children[static_end..] {
            if child.is_wildcard {
                let idx = method_index(method);
                let Some(ref h) = child.handlers[idx] else {
                    continue;
                };
                if (*param_count as usize) < MAX_PARAMS
                    && let Some(ref name) = child.param_name
                {
                    // Segments are sub-slices of `path`, so their offsets
                    // locate the remainder without re-scanning.
                    let base = path.as_ptr() as usize;
                    let last = segments[segments.len() - 1];
                    let start = segment.as_ptr() as usize - base;
                    let end = last.as_ptr() as usize - base + last.len();
                    params[*param_count as usize] = (name.as_str(), &path[start..end]);
                    *param_count += 1;
                }
                return Some((h, child.composed_handlers[idx].as_ref()));
            }
        }

        None
    }

    // ── Middleware registration ───────────────────────────────────────────────

    /// Apply a middleware function pointer to every route in this router (global layer).
    ///
    /// # Ordering
    ///
    /// Middleware runs outermost-first in this order: global layers, then
    /// path layers from the shortest prefix to the longest.  Within each scope
    /// layers run in registration order — fn pointers ([`layer`](Self::layer),
    /// [`layer_path`](Self::layer_path)) and closures
    /// ([`layer_fn`](Self::layer_fn), [`layer_path_fn`](Self::layer_path_fn))
    /// interleave exactly as they were registered.  Global layers also run for
    /// requests that match no route (see [`dispatch_unmatched`](Self::dispatch_unmatched)).
    pub fn layer(&mut self, mw: MiddlewareFn) {
        self.global_layers.push(Layer::Fn(mw));
    }

    /// Apply a closure middleware to every route in this router (global layer).
    ///
    /// Unlike [`layer`](Self::layer), this accepts closures that capture environment
    /// (e.g. `Arc<T>` state, config values).
    ///
    /// The closure receives the [`Context`] and the next handler in the chain.
    /// Call `next(ctx)` to continue processing, or return a [`Response`] directly
    /// to short-circuit (e.g. for authentication).
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicU64, Ordering};
    ///
    /// let counter = Arc::new(AtomicU64::new(0));
    /// router.layer_fn(move |ctx, next| {
    ///     counter.fetch_add(1, Ordering::Relaxed);
    ///     next(ctx)
    /// });
    /// ```
    pub fn layer_fn<F>(&mut self, f: F)
    where
        F: Fn(Context, BoxedHandler) -> Response + Send + Sync + 'static,
    {
        self.global_layers.push(Layer::Boxed(Arc::new(f)));
    }

    /// Apply a middleware function pointer to all routes under the given path prefix.
    pub fn layer_path(&mut self, path: &str, mw: MiddlewareFn) {
        let mut seg_buf = [""; MAX_SEGMENTS];
        let mut seg_count = 0;
        for s in path.split('/').filter(|s| !s.is_empty()) {
            if seg_count >= MAX_SEGMENTS {
                break;
            }
            seg_buf[seg_count] = s;
            seg_count += 1;
        }
        let mut current = &mut self.root;

        for &segment in &seg_buf[..seg_count] {
            let is_param = segment.starts_with(':');
            let is_wildcard = segment.starts_with('*');

            let param_name = if is_param || is_wildcard {
                Some(segment[1..].to_string())
            } else {
                None
            };

            let segment_str = if is_param || is_wildcard {
                String::new()
            } else {
                segment.to_string()
            };

            let mut found_idx = None;
            for (i, child) in current.children.iter().enumerate() {
                if child.is_param == is_param
                    && child.is_wildcard == is_wildcard
                    && (is_param || is_wildcard || child.path == segment_str)
                {
                    found_idx = Some(i);
                    break;
                }
            }

            if let Some(idx) = found_idx {
                current = &mut current.children[idx];
            } else {
                let mut new_node = RouteNode::new(segment_str);
                new_node.is_param = is_param;
                new_node.param_name = param_name;
                new_node.is_wildcard = is_wildcard;
                current.children.push(new_node);
                current = current.children.last_mut().unwrap();
            }
        }

        current.layers.push(Layer::Fn(mw));
    }

    /// Apply a closure middleware to all routes under the given path prefix.
    ///
    /// Like [`layer_path`](Self::layer_path) but accepts closures that capture environment.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// router.layer_path_fn("/api", |ctx, next| {
    ///     // Only runs for routes under /api
    ///     let res = next(ctx);
    ///     res.with_header("X-Api-Version", "2")
    /// });
    /// ```
    pub fn layer_path_fn<F>(&mut self, path: &str, f: F)
    where
        F: Fn(Context, BoxedHandler) -> Response + Send + Sync + 'static,
    {
        let mut seg_buf = [""; MAX_SEGMENTS];
        let mut seg_count = 0;
        for s in path.split('/').filter(|s| !s.is_empty()) {
            if seg_count >= MAX_SEGMENTS {
                break;
            }
            seg_buf[seg_count] = s;
            seg_count += 1;
        }
        let mut current = &mut self.root;

        for &segment in &seg_buf[..seg_count] {
            let is_param = segment.starts_with(':');
            let is_wildcard = segment.starts_with('*');

            let param_name = if is_param || is_wildcard {
                Some(segment[1..].to_string())
            } else {
                None
            };

            let segment_str = if is_param || is_wildcard {
                String::new()
            } else {
                segment.to_string()
            };

            let mut found_idx = None;
            for (i, child) in current.children.iter().enumerate() {
                if child.is_param == is_param
                    && child.is_wildcard == is_wildcard
                    && (is_param || is_wildcard || child.path == segment_str)
                {
                    found_idx = Some(i);
                    break;
                }
            }

            if let Some(idx) = found_idx {
                current = &mut current.children[idx];
            } else {
                let mut new_node = RouteNode::new(segment_str);
                new_node.is_param = is_param;
                new_node.param_name = param_name;
                new_node.is_wildcard = is_wildcard;
                current.children.push(new_node);
                current = current.children.last_mut().unwrap();
            }
        }

        current.layers.push(Layer::Boxed(Arc::new(f)));
    }

    // ── Modular Routing ────────────────────────────────────────────────────
    /// Merge all routes from `other` into this router.
    ///
    /// `other`'s global layers keep applying to `other`'s routes only (just
    /// inside this router's global layers); they do not leak onto routes that
    /// were already registered here.
    #[must_use]
    pub fn merge(mut self, mut other: Router) -> Self {
        Self::scope_layers_to_handlers(&mut other.root, &other.global_layers);
        Self::merge_nodes(&mut self.root, other.root);
        self
    }

    /// Prepend `layers` to the handler-scoped layers of every handler in the
    /// subtree (they become the outermost per-handler layers).
    fn scope_layers_to_handlers(node: &mut RouteNode, layers: &[Layer]) {
        if layers.is_empty() {
            return;
        }
        for i in 0..METHOD_COUNT {
            if node.handlers[i].is_some() {
                let inner = std::mem::take(&mut node.handler_layers[i]);
                node.handler_layers[i] = layers.iter().cloned().chain(inner).collect();
            }
        }
        for child in &mut node.children {
            Self::scope_layers_to_handlers(child, layers);
        }
    }

    /// Mount `other` under `prefix`, e.g. `router.nest("/api/v1", api_router)`.
    #[must_use]
    pub fn nest(mut self, prefix: &str, other: Router) -> Self {
        let mut seg_buf = [""; MAX_SEGMENTS];
        let mut seg_count = 0;
        for s in prefix.split('/').filter(|s| !s.is_empty()) {
            if seg_count >= MAX_SEGMENTS {
                break;
            }
            seg_buf[seg_count] = s;
            seg_count += 1;
        }
        let mut current = &mut self.root;

        for &segment in &seg_buf[..seg_count] {
            let is_param = segment.starts_with(':');
            let is_wildcard = segment.starts_with('*');

            let param_name = if is_param || is_wildcard {
                Some(segment[1..].to_string())
            } else {
                None
            };

            let segment_str = if is_param || is_wildcard {
                String::new()
            } else {
                segment.to_string()
            };

            let mut found_idx = None;
            for (i, child) in current.children.iter().enumerate() {
                if child.is_param == is_param
                    && child.is_wildcard == is_wildcard
                    && (is_param || is_wildcard || child.path == segment_str)
                {
                    found_idx = Some(i);
                    break;
                }
            }

            if let Some(idx) = found_idx {
                current = &mut current.children[idx];
                Self::check_param_name(current, param_name.as_deref(), prefix);
            } else {
                let mut new_node = RouteNode::new(segment_str);
                new_node.is_param = is_param;
                new_node.param_name = param_name;
                new_node.is_wildcard = is_wildcard;
                current.children.push(new_node);
                current = current.children.last_mut().unwrap();
            }
        }

        Self::merge_nodes(current, other.root);
        // `other`'s global layers become path layers at the mount point, so
        // they run inside any layers this router has on the prefix's
        // ancestors.  Note they apply to everything under `prefix`.
        current.layers.extend(other.global_layers);
        self
    }

    fn merge_nodes(target: &mut RouteNode, mut source: RouteNode) {
        // Merge handlers (array-based); a handler brings its own
        // handler-scoped layers with it.
        for i in 0..METHOD_COUNT {
            if source.handlers[i].is_some() {
                assert!(
                    target.handlers[i].is_none(),
                    "merged routers both register a {} handler on the same path",
                    ROUTABLE_METHODS
                        .iter()
                        .find(|m| method_index(**m) == i)
                        .map_or("", |m| method_name(*m))
                );
                target.handlers[i] = source.handlers[i];
                target.handler_layers[i] = std::mem::take(&mut source.handler_layers[i]);
            }
        }

        target.layers.append(&mut source.layers);

        // Merge children
        for source_child in source.children {
            let mut found_idx = None;
            for (i, target_child) in target.children.iter().enumerate() {
                if target_child.is_param == source_child.is_param
                    && target_child.is_wildcard == source_child.is_wildcard
                    && (source_child.is_param
                        || source_child.is_wildcard
                        || target_child.path == source_child.path)
                {
                    found_idx = Some(i);
                    break;
                }
            }

            if let Some(idx) = found_idx {
                let route = format!(":{}", source_child.param_name.as_deref().unwrap_or(""));
                Self::check_param_name(
                    &target.children[idx],
                    source_child.param_name.as_deref(),
                    &route,
                );
                Self::merge_nodes(&mut target.children[idx], source_child);
            } else {
                target.children.push(source_child);
            }
        }
    }

    /// Prepare the router for production use. Sorts static children at every
    /// level so `match_recursive` can binary-search instead of linear-scan.
    /// Pre-composes middleware chains so the hot path pays zero `Arc::new` cost.
    /// Call once after all routes are registered, before serving.
    pub fn finalize(&mut self) {
        Self::sort_children_recursive(&mut self.root);
        let global = self.global_layers.clone();
        Self::compose_tree(&mut self.root, &global, &[]);

        // Build the O(1) fast-path table for all static (no param/wildcard) leaf routes.
        // This is done once at startup — zero cost on the hot path.
        for table in &mut self.fast_table {
            table.clear();
        }
        let mut path_buf = String::with_capacity(64);
        Self::build_fast_table(&self.root, &mut path_buf, &mut self.fast_table);
    }

    /// Walk the fully-composed trie and collect every route whose full path
    /// contains no param or wildcard segments into `fast_table`.
    fn build_fast_table(
        node: &RouteNode,
        path_buf: &mut String,
        table: &mut [HashMap<Box<str>, FastEntry>; METHOD_COUNT],
    ) {
        for (method_idx, map) in table.iter_mut().enumerate() {
            if let Some(handler) = node.handlers[method_idx] {
                let composed = node.composed_handlers[method_idx].clone();
                let key: Box<str> = if path_buf.is_empty() {
                    "/".into()
                } else {
                    path_buf.as_str().into()
                };
                map.insert(key, (handler, composed));
            }
        }
        for child in &node.children {
            // Skip param/wildcard segments — they cannot be in the fast table.
            if child.is_param || child.is_wildcard {
                continue;
            }
            let prev_len = path_buf.len();
            path_buf.push('/');
            path_buf.push_str(&child.path);
            Self::build_fast_table(child, path_buf, table);
            path_buf.truncate(prev_len);
        }
    }

    fn sort_children_recursive(node: &mut RouteNode) {
        // Partition: static children first (sorted by path), then params, then wildcards.
        // This lets match_recursive do a binary search over the static prefix.
        node.children.sort_by(|a, b| {
            match (a.is_param || a.is_wildcard, b.is_param || b.is_wildcard) {
                (false, false) => a.path.cmp(&b.path), // both static → sort lexically
                (false, true) => std::cmp::Ordering::Less, // static before dynamic
                (true, false) => std::cmp::Ordering::Greater,
                (true, true) => {
                    // params before wildcards
                    a.is_wildcard.cmp(&b.is_wildcard)
                }
            }
        });
        for child in &mut node.children {
            Self::sort_children_recursive(child);
        }
    }

    /// Pre-compose each handler's middleware chain.  Order, outermost first:
    /// global layers, handler-scoped layers (from `merge`), then path layers
    /// from the root down to the handler's node.  Within each scope, layers
    /// run in registration order, whether they are fn pointers or closures.
    fn compose_tree(node: &mut RouteNode, global: &[Layer], ancestors: &[Layer]) {
        let mut scope: Vec<Layer> = ancestors.to_vec();
        scope.extend(node.layers.iter().cloned());

        for method_idx in 0..METHOD_COUNT {
            let Some(handler) = node.handlers[method_idx] else {
                continue;
            };
            let chain = global
                .iter()
                .chain(node.handler_layers[method_idx].iter())
                .chain(scope.iter());
            // Wrap from the innermost layer outwards.
            let mut composed: Option<BoxedHandler> = None;
            for layer in chain.rev() {
                let next = composed.unwrap_or_else(|| Arc::new(handler));
                composed = Some(layer.wrap(next));
            }
            node.composed_handlers[method_idx] = composed;
        }
        for child in &mut node.children {
            Self::compose_tree(child, global, &scope);
        }
    }

    // Convenience methods for common HTTP methods.
    /// Register a `GET` handler.
    pub fn get(&mut self, path: &str, handler: Handler) {
        self.add(Method::Get, path, handler);
    }
    /// Register a `POST` handler.
    pub fn post(&mut self, path: &str, handler: Handler) {
        self.add(Method::Post, path, handler);
    }
    /// Register a `PUT` handler.
    pub fn put(&mut self, path: &str, handler: Handler) {
        self.add(Method::Put, path, handler);
    }
    /// Register a `DELETE` handler.
    pub fn delete(&mut self, path: &str, handler: Handler) {
        self.add(Method::Delete, path, handler);
    }
    /// Register a `PATCH` handler.
    pub fn patch(&mut self, path: &str, handler: Handler) {
        self.add(Method::Patch, path, handler);
    }
    /// Register a `HEAD` handler.
    pub fn head(&mut self, path: &str, handler: Handler) {
        self.add(Method::Head, path, handler);
    }
    /// Register an `OPTIONS` handler.
    pub fn options(&mut self, path: &str, handler: Handler) {
        self.add(Method::Options, path, handler);
    }
    /// Register a `TRACE` handler.
    pub fn trace(&mut self, path: &str, handler: Handler) {
        self.add(Method::Trace, path, handler);
    }
    pub fn connect(&mut self, path: &str, handler: Handler) {
        self.add(Method::Connect, path, handler);
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_handler(ctx: Context) -> Response {
        Response::text(ctx.req.path.to_string())
    }

    #[test]
    fn test_router_static() {
        let mut router = Router::new();
        router.get("/hello/world", test_handler);
        router.finalize();

        assert!(router.match_route(Method::Get, "/hello/world").is_some());
        assert!(router.match_route(Method::Get, "/hello").is_none());
        assert!(router.match_route(Method::Post, "/hello/world").is_none());
    }

    #[test]
    fn test_router_params() {
        let mut router = Router::new();
        router.get("/users/:id", test_handler);
        router.post("/users/:id/posts/:post_id", test_handler);
        router.finalize();

        let match1 = router.match_route(Method::Get, "/users/123");
        assert!(match1.is_some());
        let (_, params1, _, _) = match1.unwrap();
        assert_eq!(
            params1
                .iter()
                .find(|(k, _)| *k == "id")
                .map(|(_, v)| *v)
                .unwrap(),
            "123"
        );

        let match2 = router.match_route(Method::Post, "/users/123/posts/abc");
        assert!(match2.is_some());
        let (_, params2, _, _) = match2.unwrap();
        assert_eq!(
            params2
                .iter()
                .find(|(k, _)| *k == "id")
                .map(|(_, v)| *v)
                .unwrap(),
            "123"
        );
        assert_eq!(
            params2
                .iter()
                .find(|(k, _)| *k == "post_id")
                .map(|(_, v)| *v)
                .unwrap(),
            "abc"
        );
    }

    #[test]
    fn test_router_wildcard() {
        let mut router = Router::new();
        router.get("/assets/*path", test_handler);
        router.finalize();

        let match1 = router.match_route(Method::Get, "/assets/js/app.js");
        assert!(match1.is_some());
        let (_, params1, _, _) = match1.unwrap();
        assert_eq!(
            params1
                .iter()
                .find(|(k, _)| *k == "path")
                .map(|(_, v)| *v)
                .unwrap(),
            "js/app.js" // the rest of the path, not just one segment
        );
    }

    #[test]
    fn test_router_nest() {
        let mut auth_router = Router::new();
        auth_router.post("/login", test_handler);

        let mut api_router = Router::new();
        api_router.get("/status", test_handler);
        api_router = api_router.nest("/auth", auth_router);

        let mut root = Router::new();
        root = root.nest("/api/v1", api_router);
        root.finalize();

        assert!(
            root.match_route(Method::Post, "/api/v1/auth/login")
                .is_some()
        );
        assert!(root.match_route(Method::Get, "/api/v1/status").is_some());
        assert!(
            root.match_route(Method::Get, "/api/v1/auth/login")
                .is_none()
        );
    }

    fn dummy_middleware(ctx: Context, next: BoxedHandler) -> Response {
        let mut r = next(ctx);
        r.headers.add("X-Middleware", "1");
        r
    }

    #[test]
    fn test_nested_middleware() {
        let mut auth_router = Router::new();
        auth_router.layer(dummy_middleware);
        auth_router.post("/login", test_handler);

        let mut root = Router::new();
        root = root.nest("/api", auth_router);
        root.get("/status", test_handler);
        root.finalize();

        let m1 = root.match_route(Method::Post, "/api/login");
        assert!(m1.is_some());
        assert!(m1.unwrap().3.is_some()); // middleware composed → Some(BoxedHandler)

        let m2 = root.match_route(Method::Get, "/status");
        assert!(m2.is_some());
        assert!(m2.unwrap().3.is_none()); // no middleware → None
    }

    #[test]
    fn test_router_merge() {
        let mut r1 = Router::new();
        r1.get("/r1", test_handler);

        let mut r2 = Router::new();
        r2.get("/r2", test_handler);

        let merged = r1.merge(r2);
        // Note: finalize not needed here — merge test just checks existence.
        // But let's finalize for consistency with production path.
        let mut merged = merged;
        merged.finalize();

        assert!(merged.match_route(Method::Get, "/r1").is_some());
        assert!(merged.match_route(Method::Get, "/r2").is_some());
    }

    // ── Middleware ordering ─────────────────────────────────────────────────

    use std::cell::RefCell;

    thread_local! {
        static TRACE: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    fn trace(tag: &'static str) {
        TRACE.with(|t| t.borrow_mut().push(tag));
    }

    /// Run the matched route and return the order in which layers executed.
    fn run(router: &Router, method: Method, path: &str) -> Vec<&'static str> {
        TRACE.with(|t| t.borrow_mut().clear());
        let (handler, params, param_count, composed) =
            router.match_route(method, path).expect("route matches");
        let ctx = Context {
            req: crate::http::Request {
                method,
                path,
                query: None,
                headers: [("", ""); crate::http::MAX_HEADERS],
                header_count: 0,
                body: &[],
            },
            params,
            param_count,
            peer_addr: [0; 16],
        };
        match composed {
            Some(c) => c(ctx),
            None => handler(ctx),
        };
        TRACE.with(|t| t.borrow().clone())
    }

    fn traced_handler(_: Context) -> Response {
        trace("handler");
        Response::text("ok")
    }
    fn fn_a(ctx: Context, next: BoxedHandler) -> Response {
        trace("fn_a");
        next(ctx)
    }
    fn fn_c(ctx: Context, next: BoxedHandler) -> Response {
        trace("fn_c");
        next(ctx)
    }
    fn fn_auth(ctx: Context, next: BoxedHandler) -> Response {
        trace("fn_auth");
        next(ctx)
    }

    #[test]
    fn test_layers_run_in_registration_order_regardless_of_kind() {
        let mut r = Router::new();
        r.layer(fn_a);
        r.layer_fn(|ctx, next| {
            trace("closure_b");
            next(ctx)
        });
        r.layer(fn_c);
        r.get("/x", traced_handler);
        r.finalize();
        assert_eq!(
            run(&r, Method::Get, "/x"),
            ["fn_a", "closure_b", "fn_c", "handler"]
        );
    }

    #[test]
    fn test_outer_path_layers_run_before_inner_ones() {
        // An auth check on /admin must run before any layer on a deeper path,
        // whichever kind each one is.
        let mut r = Router::new();
        r.get("/admin/reports", traced_handler);
        r.layer_path_fn("/admin/reports", |ctx, next| {
            trace("reports_closure");
            next(ctx)
        });
        r.layer_path("/admin", fn_auth);
        r.layer_fn(|ctx, next| {
            trace("global_closure");
            next(ctx)
        });
        r.finalize();
        assert_eq!(
            run(&r, Method::Get, "/admin/reports"),
            ["global_closure", "fn_auth", "reports_closure", "handler"]
        );
    }

    #[test]
    fn test_merge_does_not_leak_layers_onto_existing_routes() {
        let mut public = Router::new();
        public.get("/public", traced_handler);
        public.layer(fn_a);

        let mut admin = Router::new();
        admin.get("/admin", traced_handler);
        admin.layer(fn_auth);
        admin.layer_path("/admin", fn_c);

        let mut merged = public.merge(admin);
        merged.finalize();
        assert_eq!(run(&merged, Method::Get, "/public"), ["fn_a", "handler"]);
        assert_eq!(
            run(&merged, Method::Get, "/admin"),
            ["fn_a", "fn_auth", "fn_c", "handler"]
        );
    }

    #[test]
    fn test_nested_router_layers_run_inside_outer_path_layers() {
        let mut v1 = Router::new();
        v1.get("/items", traced_handler);
        v1.layer(fn_c);

        let mut root = Router::new();
        root.layer_path("/api", fn_auth);
        root.layer(fn_a);
        let mut root = root.nest("/api/v1", v1);
        root.finalize();
        assert_eq!(
            run(&root, Method::Get, "/api/v1/items"),
            ["fn_a", "fn_auth", "fn_c", "handler"]
        );
    }

    #[test]
    fn test_finalize_twice_does_not_double_wrap() {
        let mut r = Router::new();
        r.layer(fn_a);
        r.get("/x", traced_handler);
        r.finalize();
        r.finalize();
        assert_eq!(run(&r, Method::Get, "/x"), ["fn_a", "handler"]);
    }

    // ── Unmatched requests, HEAD, 405 ───────────────────────────────────────

    fn unmatched(router: &Router, method: Method, path: &str) -> (Vec<&'static str>, Response) {
        TRACE.with(|t| t.borrow_mut().clear());
        let ctx = Context {
            req: crate::http::Request {
                method,
                path,
                query: None,
                headers: [("", ""); crate::http::MAX_HEADERS],
                header_count: 0,
                body: &[],
            },
            params: [("", ""); MAX_PARAMS],
            param_count: 0,
            peer_addr: [0; 16],
        };
        let res = router.dispatch_unmatched(ctx);
        (TRACE.with(|t| t.borrow().clone()), res)
    }

    fn allow_header(res: &Response) -> Option<String> {
        res.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("allow"))
            .map(|h| h.value.as_str().to_string())
    }

    #[test]
    fn test_head_falls_back_to_get() {
        let mut r = Router::new();
        r.get("/x", traced_handler);
        r.get("/users/:id", traced_handler);
        r.finalize();
        assert!(r.match_route(Method::Head, "/x").is_some());
        let (_, params, n, _) = r.match_route(Method::Head, "/users/7").unwrap();
        assert_eq!(&params[..n as usize], &[("id", "7")]);
        assert!(r.match_route(Method::Head, "/nope").is_none());
    }

    #[test]
    fn test_unmatched_runs_global_layers_and_reports_allow() {
        let mut r = Router::new();
        r.layer(fn_a);
        r.layer_path("/x", fn_auth); // path layers do not run for unmatched requests
        r.get("/x", traced_handler);
        r.post("/x", traced_handler);
        r.finalize();

        assert_eq!(r.allowed_methods("/x").as_deref(), Some("GET, HEAD, POST"));
        assert_eq!(r.allowed_methods("/missing"), None);

        let (trace, res) = unmatched(&r, Method::Delete, "/x");
        assert_eq!(trace, ["fn_a"]);
        assert_eq!(res.status, 405);
        assert_eq!(allow_header(&res).as_deref(), Some("GET, HEAD, POST"));

        let (_, res) = unmatched(&r, Method::Options, "/x");
        assert_eq!(res.status, 204);
        assert_eq!(allow_header(&res).as_deref(), Some("GET, HEAD, POST"));

        let (trace, res) = unmatched(&r, Method::Get, "/missing");
        assert_eq!(trace, ["fn_a"]);
        assert_eq!(res.status, 404);
    }

    #[test]
    fn test_static_fast_table_matches_root_and_static_paths() {
        let mut r = Router::new();
        r.get("/", traced_handler);
        r.get("/plaintext", traced_handler);
        r.post("/plaintext", fn_handler_post);
        r.finalize();
        assert!(r.match_route(Method::Get, "/").is_some());
        assert!(r.match_route(Method::Get, "/plaintext").is_some());
        assert!(r.match_route(Method::Post, "/plaintext").is_some());
        assert!(r.match_route(Method::Put, "/plaintext").is_none());
    }

    fn fn_handler_post(_: Context) -> Response {
        Response::text("post")
    }

    // ── Registration validation & wildcard capture ──────────────────────────

    #[test]
    fn test_wildcard_captures_rest_and_does_not_leak_params() {
        let mut r = Router::new();
        r.get("/files/*rest", traced_handler);
        r.post("/:kind/:id", traced_handler);
        r.finalize();
        let (_, p, n, _) = r.match_route(Method::Get, "/files/a/b/c.txt").unwrap();
        assert_eq!(&p[..n as usize], &[("rest", "a/b/c.txt")]);
        // POST /files/x: the wildcard has no POST handler; the param route
        // must match without a stray `rest` param.
        let (_, p, n, _) = r.match_route(Method::Post, "/files/x").unwrap();
        assert_eq!(&p[..n as usize], &[("kind", "files"), ("id", "x")]);
    }

    #[test]
    #[should_panic(expected = "conflicts with `id`")]
    fn test_conflicting_param_names_panic() {
        let mut r = Router::new();
        r.get("/users/:id", traced_handler);
        r.get("/users/:user_id/posts", traced_handler);
    }

    #[test]
    #[should_panic(expected = "registered twice")]
    fn test_duplicate_route_panics() {
        let mut r = Router::new();
        r.get("/x", traced_handler);
        r.get("/x", traced_handler);
    }

    #[test]
    #[should_panic(expected = "must be the last segment")]
    fn test_wildcard_not_last_panics() {
        let mut r = Router::new();
        r.get("/files/*path/meta", traced_handler);
    }

    #[test]
    #[should_panic(expected = "more than 16 path segments")]
    fn test_too_many_segments_panics() {
        let mut r = Router::new();
        r.get(&"/a".repeat(MAX_SEGMENTS + 1), traced_handler);
    }

    #[test]
    #[should_panic(expected = "both register a GET handler")]
    fn test_merge_duplicate_panics() {
        let mut a = Router::new();
        a.get("/x", traced_handler);
        let mut b = Router::new();
        b.get("/x", traced_handler);
        let _ = a.merge(b);
    }

    #[test]
    fn test_same_param_name_shared_ok() {
        let mut r = Router::new();
        r.get("/users/:id", traced_handler);
        r.delete("/users/:id", traced_handler);
        r.get("/users/:id/posts", traced_handler);
        r.finalize();
        let (_, p, n, _) = r.match_route(Method::Get, "/users/7/posts").unwrap();
        assert_eq!(&p[..n as usize], &[("id", "7")]);
    }
}
