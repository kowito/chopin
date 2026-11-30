# Changelog

All notable changes to the Chopin framework are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

---

## [Unreleased]

---

## [0.6.0] — 2026-11-30

Minor release: contains breaking changes (see **Changed**).

### Fixed
- **chopin-pg: query results could be returned to the wrong user.** After a timeout or I/O error mid-query, or any COPY error, the connection was left mid-response but not marked broken; the pool handed it to the next user, who received the previous query's rows. Connections now track whether a request is in flight: errors either drain to `ReadyForQuery` or mark the connection broken, and every operation recovers or refuses a desynchronised connection before sending. `CopyWriter`/`CopyReader` now clean up on drop.
- **chopin-pg: pool returned connections inside a transaction.** A guard dropped mid-transaction (or in a failed transaction) gave the next user that transaction. The pool now rolls back (or discards) such connections, discards connections with unread data, and restores the per-connection I/O timeout.
- **chopin-pg: parameters or SQL over ~64 KiB panicked** (write-buffer size estimate). Encoders now size messages exactly; >65,535 parameters returns an error. Server messages with a length below 4 are rejected instead of panicking.
- **chopin-pg: binary NUMERIC decoded wrong below 0.0001** (`0.00000001` → `"0.00010000"`; silent data corruption) and overflowed at the maximum weight. Decoding now mirrors PostgreSQL's own output routine and rejects corrupt values; `NUMERIC[]` decodes as an array.
- **chopin-pg: SQL injection** through `notify` (payload and channel), `listen`, `unlisten` and the savepoint helpers. `notify` now uses `pg_notify($1, $2)`; names are quoted with the new `quote_ident`.
- **chopin-pg: SCRAM mutual authentication could be skipped** — a server could send `AuthenticationOk` without proving it knows the password. The client is now a state machine that requires a verified server signature (constant-time), bounds the iteration count (1..=1,000,000), refuses an all-zero nonce, and negotiates `SCRAM-SHA-256-PLUS` only when offered.
- **chopin-pg: `transaction()` returned `Ok` when COMMIT actually rolled back** (transaction already failed); it now returns SQLSTATE `25P02`.
- **chopin-pg: stale prepared statements were never invalidated** — after `ALTER TABLE` or `DEALLOCATE ALL` the cached statement failed (0A000 / 26000) on every call until evicted. Such statements are now evicted and transparently re-prepared once when safe (not inside a transaction).
- **chopin-pg: malformed server messages crashed the client** (negative counts → capacity overflow, lengths past the end, nested array element types → unbounded recursion and a stack-overflow abort, plus several text-parsing panics on multibyte input). All backend messages and values are now parsed with a bounded, fallible reader; malformed input is a protocol error that marks the connection broken.
- **chopin-pg: types without a binary decoder came back as garbage text** (ranges, `date[]`, `timestamptz[]`, `interval[]`, `timetz`, `money`, geometric types, records). New statements are described first and request binary only for columns that have a decoder, text otherwise; undecodable binary values are `Bytes`, never lossy text.
- **chopin-pg: text decoding bugs** — `timestamptz` ignored the UTC offset (hours off outside UTC), negative intervals were wrong and non-`postgres` `IntervalStyle`s decoded as zero, bytea escape format was returned literally and invalid hex silently became 0, OIDs above 2^31 failed, multi-dimensional arrays errored. `client_encoding=UTF8`, `DateStyle=ISO` and `extra_float_digits=3` are now pinned at startup.
- **chopin-pg: parameters were sent without type OIDs**, so e.g. an `i32` compared with a `bigint` column failed with "insufficient data left in message"; binary parameters now declare their types (and the statement cache keys on them).
- **chopin-pg: no connect timeout** — a blackholed host hung the caller (and `pool.get()`) forever. Connects try every resolved address with a deadline (default 10 s, `connect_timeout=` in the URL, `PgPoolConfig::connection_timeout` honoured), covering TLS negotiation and authentication.
- **chopin-pg: `sslmode=require`/`verify-*` silently connected in plaintext** when built without the `tls` feature, and unknown `sslmode` values silently meant `prefer`; both are errors now. (`chopin-cli` now builds chopin-pg with `tls`.)
- **chopin-pg**: non-ASCII user names, passwords and database names in URLs were mangled by percent-decoding; the statement cache could run the wrong statement on a 64-bit hash collision.
- **chopin-pg**: `TlsStream::write` could send the same bytes twice when the socket would block; an `ErrorResponse` during SASL is now reported instead of surfacing as "connection closed"; `ParameterStatus` updates are applied.
- **chopin-core event loop (kqueue/epoll):** a stale event for a connection closed earlier in the same batch could act on the freed slab slot (writing to and closing an unrelated fd, corrupting the free list). Event tokens now carry a slot generation; kqueue write interest is removed when no longer needed.
- **chopin-core**: a request is never parsed or handled twice (previously when its response did not fit the write buffer — handlers ran twice, `Response::raw` over the buffer size spun the worker at 100% CPU, streams over ~32 KiB returned 500).
- **chopin-core**: pipelined responses could interleave with a still-sending zero-copy or sendfile body (corrupted output for slow readers).
- **chopin-core**: after a `101 Switching Protocols` response the connection kept being parsed as HTTP/1.1, letting a client send requests a proxy would tunnel blindly. A 101 now ends the connection (no upgrade hook exists yet) and no longer carries `Content-Length`.
- **chopin-core: requests larger than 64 KiB never succeeded** (the read buffer length was a `u16`), so the documented 4 MiB `max_request_size` was unreachable and larger uploads got no response at all. Read buffers now grow on demand up to `max_request_size` and shrink back afterwards; oversized requests get `413` (`431` for oversized headers) followed by a lingering close, so clients still uploading actually receive the response instead of a connection reset.
- **chopin-core: response framing** — HEAD responses carried the body (corrupting keep-alive framing); 204/304 responses carried `Content-Length`; handler-set `Content-Length` / `Transfer-Encoding` were sent alongside the server's own (response splitting behind proxies) and are now dropped; a handler `Connection: close` now closes the connection; `Connection` request tokens are matched as a list.
- **chopin-core: timeouts did not work** — the clock and timers refreshed only every 4096 loop iterations (minutes on an idle server), so idle timeouts and the drain deadline effectively never fired and the `Date` header went stale. The clock is now read every iteration (a cheap monotonic clock), and there is a new request-head timeout (default 15 s → `408`) against slowloris clients. Timeouts are configurable: `with_idle_timeout`, `with_header_timeout`, `with_drain_timeout` (and `CHOPIN_*_TIMEOUT_MS`).
- **chopin-core: CPU exhaustion from slowly sent requests** — every read re-parsed the whole request, so a head or chunked body dribbled in tiny pieces cost quadratic CPU (seconds per connection). Parsing is now resumable (`parser::parse_request_resumable`).
- **chopin-core**: `Expect: 100-continue` was ignored (curl waited ~1 s before every large upload); HTTP/1.0 clients got keep-alive by default; during shutdown the listener stayed open but unaccepted (new connections hung) and idle keep-alive connections were not closed; `serve()` returned `Ok` with nothing listening when binding failed, and `[::1]:port` / `localhost:port` could not be bound; accept errors (`EINTR`, `ECONNABORTED`, `EMFILE`) stalled the accept loop; file descriptors lacked `CLOEXEC`; an EOF arriving with the last data was missed; large TLS responses could stall with ciphertext still buffered; TLS file bodies failed beyond rustls's buffer limit.
- **chopin-core**: with the `io-uring` feature, a TLS-configured server served plaintext (the io_uring loop has no TLS); `serve()` now returns an error for that combination.
- **chopin-core**: malformed requests now get `400 Bad Request` (and oversized ones `413`) before the connection closes, instead of a silent close.
- **chopin-core**: a sendfile body shorter than its declared length hung the connection; a panic in a `Body::Stream` iterator killed the worker thread.
- **chopin-core `tls` feature**: did not compile; once compiled, closed every connection during the handshake (`WouldBlock` reported as EOF). TLS now works end to end.
- **chopin-core router: middleware order ignored registration order.** Closure middleware (`layer_fn`/`layer_path_fn`) always wrapped outside fn-pointer middleware (`layer`/`layer_path`), at every scope — e.g. `.layer(rate_limit::per_ip).layer_fn(api_key_check)` never rate-limited failed API keys, and a `layer_path_fn` under an RBAC path ran before the auth check. Each scope now keeps one ordered list: global layers, then path layers from outer to inner, each in registration order.
- **chopin-core router: `merge` leaked the other router's global middleware onto every route**; it now applies only to the merged router's routes.
- **chopin-core router: wildcards captured one segment** (`/assets/*path` on `/assets/js/app.js` gave `"js"`); they now capture the rest of the path (`"js/app.js"`). A wildcard with no handler for the method no longer leaves a stray parameter behind.
- **chopin-core router**: unmatched requests now run the global middleware (CORS preflights, logging, rate limiting), get `405 Method Not Allowed` with an `Allow` header when the path exists for other methods (`OPTIONS` gets `204` + `Allow`), and `HEAD` falls back to the `GET` handler. Static route lookup no longer allocates per request.
- **chopin-core: response header injection.** `with_header(name, String)` wrote CR/LF verbatim, so runtime data (e.g. a redirect target) could add headers or a whole second response. CR, LF and NUL in owned header values are now replaced with spaces. `with_header("Content-Type", …)` now replaces the default content type instead of sending two `Content-Type` headers (the OpenAPI docs page and the rate limiter's 429 did this).
- **chopin-core multipart**: the field `name` was read out of `filename="…"` when that came first (`filename="evil.sh"; name="avatar"` → name `evil.sh`), and boundaries that were quoted (`boundary="xyz"`), followed by other parameters, or in different case yielded no parts. Parameters are now parsed properly (`chopin_core::multipart::header_param`).
- **chopin-core**: SIGTERM (what Docker, Kubernetes and systemd send) killed the process immediately; it now triggers the same graceful drain as Ctrl-C.
- **chopin-core WebSocket codec**: `decode_frame` accepted unmasked client frames, reserved opcodes, oversized or fragmented control frames, invalid UTF-8 text and invalid close payloads; `encode_close` could exceed the 125-byte control-frame limit; `encode_frame` set RSV bits for opcodes > 15. The handshake check now requires `GET`, a well-formed 16-byte key (exactly one), and accepts `Upgrade` token lists. Note: `decode_frame` now rejects unmasked frames, so it decodes client→server frames only.
- **chopin-core HTTP/2 codec**: the server SETTINGS advertised `ENABLE_PUSH=1` (forbidden for servers; clients treat it as a protocol error); `ENABLE_PUSH` values other than 0/1 were accepted; a later SETTINGS frame reset earlier values (new `Settings::apply_payload`); `encode_frame` silently truncated payloads over 2^24−1 bytes (now panics).
- **chopin-macros**: `#[require_role]` / `#[require_scope]` did not compile on handlers returning `Result` (or any `IntoResponse` other than `Response`); they now wrap the body and convert via `IntoResponse`, and match the `Bearer` scheme case-insensitively. Stacking route attributes on one handler (`#[get("/x")] #[head("/x")]`) failed with a duplicate-symbol error. A malformed or out-of-range `#[status(...)]` in `#[derive(IntoResponse)]` silently became 500; it is now a compile error.
- **chopin-orm: identifiers were never quoted** — any model with a reserved-word table or column (`user`, `order`, `group`, `type`, …) failed on every statement, and `r#type` was emitted literally. All generated SQL now quotes identifiers (`quote_ident` / `quote_table` / `quote_qualified` are exported) and `r#` is stripped.
- **chopin-orm: pagination and counting** — `paginate(0)` divided by zero; `count()` with `ORDER BY` failed, with `OFFSET` returned 0 and with `GROUP BY` returned the first group's size. Counting now wraps the query in a subquery without ORDER/LIMIT/OFFSET.
- **chopin-orm: placeholder numbering** — combining `$n` tuple filters with other conditions produced mismatched placeholders, `{}` inside string literals was rewritten, and `is_in(vec![])` produced `IN ()`. Placeholders are now per-condition and renumbered across the query (literals, quoted identifiers, dollar-quoted strings and comments untouched), mismatches are errors, empty `IN` is `FALSE`. `MockExecutor` records parameter values (`executed_params`, `last_query()`) and rejects placeholder/parameter mismatches.
- **chopin-orm: primary keys** — composite integer keys became two `SERIAL` columns and were omitted from inserts; `upsert` sent a generated key of 0. Composite keys are never generated; opt out for single keys with `#[model(primary_key, generated = false)]`; `upsert` inserts new rows when a generated key is still 0/NULL.
- **chopin-orm: joins** — `join_child`/`join_parent` always failed with "column reference is ambiguous" and assumed the parent key was `id`.
- **chopin-orm: migrations** — each migration and its ledger row now run in one transaction under a `pg_advisory_lock` (concurrent app instances no longer race); `Migration::transactional()` opt-out for e.g. `CREATE INDEX CONCURRENTLY`; new `down_steps(n)`.
- **chopin-orm-macro**: unknown or malformed `#[model(...)]` attributes were silently ignored, and unsupported field types silently became `TEXT`; both are compile errors now (use `#[model(sql_type = "...")]` for custom types). New mappings: `i16`, `f32`, `Vec<u8>`, arrays, `NaiveDateTime`, `Decimal`, `IpAddr`.
- **chopin-cli: migrations** — migrations written by `generate model/scaffold/auth` (`migrations/<ts>_<name>/up.sql`) were never applied (`migrate up` only read flat `*.up.sql` files), and multi-statement files always failed. Both layouts are read; each file runs as a batch in a transaction with its ledger row, under an advisory lock; `migrate generate` uses the same UTC directory layout and no longer needs a database.
- **chopin-cli: generated projects compile** — `chopin new` pinned a stale `chopin-macros = "0.1"`, and the `scaffold`/`auth`/`app` templates called APIs that do not exist. Templates now target the real APIs, register their modules and add missing dependencies; an end-to-end test generates a project and runs `cargo check` on it.
- **chopin-cli: generated auth was insecure** — logout never revoked anything (claims type mismatch) and `/auth/refresh` accepted any access token and never revoked the old one. The generated module now issues typed access/refresh tokens, rotates and revokes refresh tokens, revokes on logout, stores Argon2 password hashes in `users`, and avoids user enumeration by timing.
- **chopin-cli**: `build`, `dev` and `db dump/restore/shell` exited 0 when the child process failed (CI went green on broken builds); `db` commands put the database password in argv (visible in `ps`) — it is now passed via `PGPASSWORD`. `${VAR}` interpolation in `Chopin.toml` could loop forever and silently turned unset variables into `""`; `mask_url` leaked passwords containing `@`.
- **chopin-core**: multipart parsing panicked on a part whose body is empty (boundary directly after the part headers).
- **chopin-auth**: `JwksProvider` panicked on a token header containing a non-ASCII byte (base64 table indexed out of bounds).
- **chopin-auth: RS256/ES256 managers could not sign** (`encode` always used an HS256 header → `InvalidAlgorithm`); the header now uses the manager's algorithm.
- **chopin-auth: refresh tokens were accepted as access tokens.** `token_pair` now signs the refresh token with header `typ: "refresh+jwt"` (`JwtManager::encode_refresh`); `decode` / `Auth<T>` / role & scope middleware reject it, and the new `JwtManager::decode_refresh` accepts only refresh tokens.
- **chopin-auth: a revoked token was accepted again for up to 60 s after `exp`** (blacklist entries were dropped at `exp` while verification allows 60 s leeway). Entries are now kept `REVOCATION_RETENTION_SECS` (300 s) past `exp`, and `decode` treats any entry as revoked.
- **chopin-auth: predictable, colliding `jti`** (`timestamp-counter`, per process: two instances or a restart issued the same IDs, so revoking one user's token could revoke another's). `StandardClaims` now uses 128 random bits.
- **chopin-auth: `JwksProvider` could not validate `aud`/`iss`** — tokens with an `aud` claim (most IdPs) always failed, and tokens for any other client of the same IdP were accepted. New `with_issuer`, `with_audience`, `with_leeway`, `with_blacklist` (also on `JwtManager`).
- **chopin-auth**: `nbf` was never validated (a token with a future `nbf` was accepted); the `Bearer` scheme was matched case-sensitively; OAuth PKCE/state randomness read `/dev/urandom` directly and panicked on Windows (now uses the OS RNG).
- **chopin-core / chopin-pg**: the `tls` features panicked at startup/connect when zero or several rustls crypto providers were compiled in; both now use the `ring` provider explicitly (aws-lc-rs is no longer pulled in).
- **chopin-auth / chopin-cli: a refresh token could be redeemed twice.** Checking it with `decode_refresh` and revoking afterwards let two concurrent `/auth/refresh` calls with the same token both succeed (doubling a stolen token). New `JwtManager::consume_refresh` decodes and revokes in one atomic step (`TokenBlacklist::revoke_once`). `HasJti` gained a defaulted `exp()` so these entries expire.
- **chopin-cli: generated auth forgot revocations on restart.** Logged-out and already-redeemed refresh tokens (valid for 7 days) became usable again after a restart, and were never revoked on other instances. `generate auth` now also creates a `revoked_tokens` table; a refresh token is redeemed with one `INSERT … ON CONFLICT DO NOTHING`, which succeeds exactly once across restarts and instances. Access-token revocation stays in memory per instance (at most `ACCESS_TTL`, 15 min), as documented in the generated module. Projects generated earlier need the table added by a new migration.
- **chopin-core: a second server on an occupied port started silently.** Workers bind with `SO_REUSEPORT`, so another process (a stale instance, a second app) on the same port bound without error and took a share of the connections. `serve` now probes the address first and fails with `AddrInUse`; `with_port_sharing(true)` (on `Server` and `Chopin`) restores sharing for zero-downtime handovers.
- **chopin-pg: SCRAM channel binding failed with SHA-384/512 server certificates** (`SCRAM channel binding check failed`): the `tls-server-end-point` hash was always SHA-256. It now follows the certificate's signature algorithm (RFC 5929, as the server does), including RSA-PSS; for algorithms without a usable hash (Ed25519, SHA-224) channel binding is not used.
- **chopin-pg: non-ASCII passwords that SASLprep changes could not log in** (PostgreSQL stores the SASLprep form). New opt-in `saslprep` feature normalises them; without it, the authentication error carries a hint naming the feature. ASCII passwords are unaffected.
- **chopin-core: the `io-uring` event loop (Linux) failed basic HTTP behaviour** — it had never been run in CI. Fixed:
  - queued submissions reached the kernel only on the next loop iteration (closes queued at shutdown never ran), entries were visible to an SQPOLL thread before being filled in, and a full ring dropped work
  - file bodies (`Response::file`) never arrived: `splice` from a file to a socket fails with `EINVAL`. They now use `sendfile`, like the epoll loop
  - responses to clients that had shut down their sending side were cut off on `-EAGAIN`; output now waits on a multishot POLLOUT poll
  - header/body timeouts closed the connection instead of answering `408`
  - a closed connection's slot was freed (and could be reused) while the kernel could still write into its buffers
  - `CHOPIN_SQPOLL=1` could not start (the kernel rejects SQPOLL with `COOP_TASKRUN`)
  - every worker registered (pinned) all its connection buffers with the ring although no fixed-buffer operation uses them; with the default slab this exceeded the kernel limit and always failed with a warning. The registration is gone
  The whole chopin-core test suite now passes with `--features io-uring` on Linux 6.8.
- **chopin-core: the rate limit was multiplied by the number of workers.** Each worker thread kept its own buckets, so a client spreading requests over several connections got up to `capacity × workers`, while dividing `capacity` by the worker count (the documented workaround) over-limited clients on a single keep-alive connection. Buckets are now shared by all workers (64 shards with one lock each).
- **Docs**: the `websocket` module docs and the chopin-core README described a `WsConn` type and a frame loop that do not exist (the module is a codec); the metrics docs named a nonexistent `registry()` and the wrong builder for `/metrics` / `/health`. All 26 rustdoc warnings (broken intra-doc links, invalid HTML) are fixed and CI now builds the docs with `-D warnings`.
- **Build**: fresh dependency resolution failed to compile (`kowito-json` 0.2.19 with `kowito-json-derive` 0.2.26); both are now pinned to a matching pair.

### Added

#### chopin-core
- **`ctx.body_json::<T>()`** — one-liner JSON body extraction on `Context`. Deserializes the request body into `T` via `serde_json`; returns `Err(400 Bad Request)` on failure. Eliminates the verbose `ctx.extract::<Json<T>>()` match pattern and enables `?` in handlers returning `Result<Response, Response>`.
- **`ctx.query_params::<T>()`** — one-liner query string extraction on `Context`. Parses `?key=val&…` into any `serde::Deserialize` type; returns `Err(400 Bad Request)` on failure. Same `?`-compatible ergonomics as `body_json`.
- **`ctx.state::<T>()`** — typed per-thread state retrieval on `Context`. Returns `Option<T>` (clone of the stored value). The idiomatic way to access resources initialised in `with_worker_init` (e.g. `Arc<DbPool>`).
- **Thread-local state system** (`chopin_core::state`) — `set_state<T>(val)`, `get_state::<T>()`, and `with_state::<T, F, R>(f)` provide a type-safe, zero-synchronisation per-thread key-value store. Replaces the `lazy_static!` + global pattern for per-worker resources. Re-exported at crate root: `chopin_core::{set_state, get_state, with_state}`.
- **Closure middleware** (`BoxedMiddleware`, `Router::layer_fn`, `Router::layer_path_fn`) — new `BoxedMiddleware = Arc<dyn Fn(Context, BoxedHandler) -> Response + Send + Sync>` type enables middleware closures that capture environment (e.g. `Arc<State>`, config values). `router.layer_fn(|ctx, next| { … })` for global closure middleware; `router.layer_path_fn(path, |ctx, next| { … })` for path-scoped closure middleware. Fully compose with existing fn-pointer middlewares. `BoxedHandler` and `BoxedMiddleware` re-exported at crate root.
- **`Chopin::layer(mw)`** — builder method to attach a global fn-pointer middleware when using the high-level `Chopin` builder.
- **`Chopin::layer_fn(f)`** — builder method to attach a global closure middleware to the `Chopin` builder. Accepts any `Fn(Context, BoxedHandler) -> Response + Send + Sync + 'static`.
- **`IntoResponse` re-exported** at crate root so user crates no longer need to import from `chopin_core::http`.

#### chopin-macros
- **`Result`-returning handlers** — `#[get]`, `#[post]`, and all route macros now generate an internal trampoline that calls `IntoResponse::into_response()` on the handler's return value. Handlers may now return `Response`, `Result<Response, E>`, or any type that implements `IntoResponse`. This makes `?` propagation work natively without any wrapper macro.

### Changed
- **Rate limiter no longer trusts forwarding headers by default (security).** `rate_limit::per_ip` used `X-Real-IP` from any client, even with the default trusted depth of 0, so a client could choose its own bucket (unlimited requests) or drain someone else's. Now:
  - depth `0` (default): buckets are keyed on the socket peer address; a one-time warning is logged if forwarding headers are seen.
  - depth `N > 0`: the client is the Nth `X-Forwarded-For` entry from the right (previously off by one, which keyed honest clients behind one proxy on the proxy address and let attackers prepend a fake entry), counted across all XFF header lines, with ports/brackets accepted. `X-Real-IP` is a fallback when XFF is shorter than N.
  - **Action required** if you run behind a reverse proxy and relied on `X-Real-IP`: call `rate_limit::set_trusted_depth(1)` (or your chain length).
- **Stricter HTTP/1.1 request parsing (security).** The parser now rejects framing ambiguities that enabled request smuggling or crashed the server: chunk sizes overflowing `usize` (panic → whole-process abort), chunked bodies decoded in place before fully received (re-parse smuggling; also broke any chunked upload spanning two reads), unconsumed chunked trailers, lenient `Content-Length` (`5x`, `+5`, overflow → silently 0), conflicting duplicate `Content-Length`, `Transfer-Encoding` other than exactly `chunked`, `Transfer-Encoding` together with `Content-Length`, bare CR/LF line endings, obs-fold, whitespace before the header colon, control characters in the head, and missing/unknown HTTP versions. Requests are no longer dispatched before the empty line ending the head has arrived. Chunk extensions are now accepted. A `Content-Length` above the size limit is rejected immediately instead of after buffering the body. Request heads are capped at 64 KiB.
- **Router validates routes at startup (panics with a clear message)** instead of silently misrouting: the same method+path registered twice (also across `merge`), two routes using different names for a parameter at the same position (`/users/:id` vs `/users/:user_id/posts` — previously one handler saw `None`), a wildcard that is not the last segment (was unreachable), and paths with more than 16 segments (were truncated to their first 16).
- **chopin-auth validation defaults are now uniform**: every `JwtManager` constructor (HS256, RS256, ES256) and `JwksProvider` checks `nbf` and applies a 60 s leeway (RS256/ES256 previously had no leeway). Refresh tokens from `token_pair` must be verified with `decode_refresh`.
- **mimalloc is now an optional (default-on) feature of chopin-core.** The library unconditionally declared `#[global_allocator]`, so any application with its own allocator failed to link. Behaviour is unchanged by default; use `default-features = false, features = ["catch-panic"]` to opt out.
- **chopin-pg (breaking/behaviour):** `ScramClient::new` / `new_with_channel_binding` return `Result`, `verify_server_final` takes `&mut self`; channel and savepoint names are now matched exactly (quoted, case-sensitive) — raw-SQL `NOTIFY MyChan` reaches `listen("mychan")`; `unlisten("*")` is a channel literally named `*` (use `unlisten_all()`); `commit()`/`transaction()` error when the server rolled back.
- **chopin-pg (breaking):** new `PgValue::Oid(u32)` variant (OID columns no longer decode as `Int4`); range columns decode as `PgValue::Range`; undecodable binary values are `Bytes` instead of lossy `Text`; `codec::read_cstring` / `parse_row_description` / `parse_data_row` return `PgResult`; `Row::new` takes `Arc<Vec<ColumnDesc>>`; `PgConfig` has a new pub field `connect_timeout`; `get_str` errors on non-text binary columns; `from_url` rejects invalid or unsupported `sslmode`. The first execution of each statement on a connection costs one extra round trip (Describe).
- **chopin-orm (breaking):** quoted identifiers are case-sensitive — a `table_name = "Users"` or mixed-case field now refers to exactly that spelling (tables created earlier with unquoted SQL are lowercase); `Index.columns` are treated as column names (no expression indexes through it); the SQL text of generated queries changed (tests comparing SQL strings or `MockExecutor` assertions need updating); `upsert` with a generated key of 0 inserts a new row; composite integer keys are no longer `SERIAL`; `MockExecutor` gained a public field.
- **chopin-cli (behaviour):** new migrations are directories; any folder in `migrations/` without `up.sql` is an error; generated `CREATE`/`DROP TABLE` no longer use `IF [NOT] EXISTS`; an unset `${VAR}` in `Chopin.toml` is an error; unknown field types in generators are errors; `db restore` stops at the first SQL error; the generated `/auth/refresh` takes `{"refresh_token": ...}` in the body and `JWT_SECRET` must be ≥ 32 bytes.
- **Default `MAX_REQUEST_SIZE` raised from 1 MiB to 4 MiB** — better default for modern JSON REST APIs. Override via `CHOPIN_MAX_REQUEST_SIZE` env var or `.with_max_request_size(bytes)`.

---

## [0.5.31] — 2026-05-21

### Added

#### chopin-pg
- **Thread-local pool API** — `chopin_pg::init_pool(url, size) -> PgResult<()>` initialises a per-thread `PgPool` (stored in a `Cell<*mut PgPool>` thread-local). `chopin_pg::pool() -> &'static mut PgPool` returns the pool with zero synchronisation cost. Designed to be called from `Chopin::with_worker_init`. Re-initialising replaces the old pool cleanly.

#### chopin-core
- **`ctx.param_parse::<T>()`** — typed path-parameter extraction on `Context`. Parses the raw segment with `std::str::FromStr`; returns `Err(400 Bad Request)` automatically when the parameter is absent or cannot be parsed. Eliminates `.unwrap()` / `parse().unwrap()` boilerplate in every handler.
- **`Chopin::with_worker_init(f)`** — builder method that accepts a `Fn() + Send + Sync + 'static` closure and runs it once inside each spawned worker thread before the event loop starts. The idiomatic hook for `chopin_pg::init_pool` or any other per-thread resource initialisation. Mirrored on `Server::with_worker_init` for manual `Server` usage.

#### chopin-macros
- **`#[derive(IntoResponse)]`** — proc-macro derive for error enums. Each variant is annotated with `#[status(N)]` (defaults to `500` if absent); the macro generates `impl From<YourError> for chopin_core::http::Response`. Enables ergonomic `e.into()` conversion in handlers and `?` propagation in service functions.

#### chopin-cli
- **`chopin generate scaffold <Name> field:type …`** — generates a complete, production-ready CRUD resource: `#[derive(Model)]` struct, `Create`/`Update` DTOs, type-safe service layer (using `chopin_pg::pool()`), five REST handlers (index / show / create / update / destroy) wired with `ctx.param_parse`, an `#[derive(IntoResponse)]` error enum, and timestamped up/down migrations. No TODO stubs.
- **`chopin db seed`** — runs seed data by invoking `cargo run -- --seed` with `CHOPIN_SEED=1`, following Chopin's synchronous binary model.

---

## [0.5.27] — 2026-05-08

### Security
- **`rustls-webpki` 0.103.12 → 0.103.13** — patched reachable panic in certificate revocation list parsing (RUSTSEC-2026-0104 / CVE). Affects the `tls` feature of `chopin-core` and `chopin-pg`.

### Changed
- Removed unused `indicatif` dependency from `chopin-cli` (eliminates RUSTSEC-2025-0119 `number_prefix` unmaintained warning).
- Added `.cargo/audit.toml` to formally document accepted advisories that cannot currently be resolved upstream (transitive `fxhash`, `paste`; dev-only `rand 0.8.5`; unmaintained `rustls-pemfile`).
- Applied `cargo fmt` across the workspace (formatting-only, no behaviour change).
- Fixed two `cargo clippy -D warnings` findings in `chopin-core`:
  - `explicit_auto_deref`: `&mut *buf` → `&mut buf` in `Response::json`.
  - `implicit_saturating_sub`: manual bounds check replaced with `total.saturating_sub(suffix)` in `Response::file_range`.

---

## [0.5.30] — 2026-05-21

### Added

#### chopin-auth
- **`StandardClaims<R>`** — generic, batteries-included claims struct (`sub`, `jti`, `exp`, `iat`, `role: Option<R>`, `scope: Option<String>`). Implements `HasJti`, `RoleCheck<R>`, and `ScopeCheck` out of the box. `StandardClaims::new(sub, ttl_secs, role, scope)` auto-generates a unique `jti` (atomic counter + unix timestamp) and sets `iat`/`exp`. Eliminates claims boilerplate for the vast majority of projects.

#### chopin-macros
- **`#[require_role(ClaimsType, role_expr)]`** — inline RBAC guard attribute macro. Decodes the `Authorization: Bearer` token via `GLOBAL_JWT_MANAGER`, checks the role with `RoleCheck::has_role`, and short-circuits with `401`/`403` before the handler body executes. Zero heap allocations — no closures, no middleware chain overhead.
- **`#[require_scope(ClaimsType, "scope")]`** — inline OAuth 2.0 scope guard. Same pattern as `#[require_role]` but delegates to `ScopeCheck::has_scope`.
- Both guards must be placed **above** the route macro (`#[get]`, `#[post]`, …) so the wrapper is applied before the handler is registered in the inventory.

#### chopin-cli
- **`chopin generate auth`** — scaffolds a complete authentication module: `src/apps/auth/{mod,models,handlers,services,errors}.rs` and a `migrations/<ts>_create_users/{up,down}.sql` migration. Pre-wired to `StandardClaims<Role>` and `PasswordHasher`; DB query stubs marked with `TODO` comments.

---

## [0.5.29] — 2026-05-21

### Added

#### chopin-core
- **Response compression** — `Response::gzip()` behind the `compression` feature flag (flate2)
- **Structured logging** — `tracing` façade always included; `tracing-subscriber` (JSON format, `RUST_LOG`-aware) behind `logging` feature; `Chopin::with_logging()` builder method; startup/shutdown/worker events instrumented
- **Prometheus `/metrics` endpoint** — `Chopin::with_metrics(path)` mounts a Prometheus text-format scrape endpoint aggregating per-worker counters (`requests_total`, `active_connections`, `bytes_sent_total`, `uptime_seconds`) across all workers
- **Built-in `/health` endpoint** — `Chopin::with_health(path)` returns `{"status":"ok","uptime_secs":…,"workers":…,"requests":…,"active_connections":…,"bytes_sent":…}` for Kubernetes probes and AWS ALB health checks
- **TLS/HTTPS server** — `tls` feature flag adds `rustls` TLS 1.2/1.3 termination directly in the epoll worker; `Server::with_tls(cert, key)` and `Chopin::serve_tls(addr, cert, key)` builder APIs; TLS-aware read/write/writev/sendfile paths with `Conn::tls_session`; supports AWS ACM private CA bundles; `Chopin::serve_tls()` entry point
- **Public API documentation** — doc comments and examples on `Router`, `Context`, `Response`, `Chopin`, `Server`, `FromRequest`, `Json`, `Query`, `Body`, `Method`, `IntoResponse`
- **Usage guide** — database integration section covering `chopin-pg` and `chopin-orm`

#### chopin-pg
- **TLS/SSL support** — `SslMode` (disable/prefer/require), TLS negotiation, `TlsStream` wrapper
- **MD5 authentication** — RFC 1321 hash for `AuthenticationMD5Password`
- **BIT / VARBIT types** — encode/decode as `Vec<u8>` bit vectors
- **MACADDR8 (EUI-64)** — `[u8; 8]` encode/decode
- **Array OID coverage** — `UUID_ARRAY`, `JSONB_ARRAY`, `JSON_ARRAY` OID constants

#### chopin-orm
- **`SoftDelete` trait** — `soft_delete()`, `restore()`, `find_active()`, `find_with_trashed()`, `find_only_trashed()` for models with a `deleted_at` column
- **`batch_insert()`** — insert a `Vec<M>` in a single multi-row `INSERT … VALUES` round-trip with `RETURNING` for server-generated columns
- **`Condition` re-export** — `pub use builder::Condition` for complex WHERE clauses

#### chopin-auth
- **OAuth PKCE helpers** — `code_verifier()`, `code_challenge_s256()` (zero external deps, custom SHA-256)
- **`AuthorizationUrl` builder** — construct OAuth 2.0 authorization URLs with PKCE, state, and scopes
- **`token_pair()`** — issue access + refresh JWT pair from a `JwtManager`
- **`ScopeCheck` trait** — `has_scope(&self, scope: &str) -> bool`
- **`require_scope_middleware!` macro** — scope-based authorization middleware (mirrors `require_role_middleware!`)

#### chopin-cli
- **Hot-reload** (`chopin dev`) — auto-detects `cargo-watch` for live reloading, falls back to `cargo run`
- **Model generator** (`chopin generate model`) — scaffolds a `#[derive(Model)]` struct + timestamped SQL migrations from `name:type` field definitions
- **Enhanced checks** (`chopin check`) — validates config, database connectivity (with URL masking), and project structure; formatted summary table

### Changed
- `chopin-core` — thread-per-core worker model now pins threads to CPU cores via `core_affinity`
- `chopin-pg` — connection handshake negotiates TLS when `sslmode=prefer` or `sslmode=require`
- `chopin-orm` — `build_query` visibility changed to `pub(crate)` for internal testing

### Fixed
- `chopin-core` — `Connection-close` header handling; partial-write loop for large responses
- `chopin-core` — `Content-Length` correctness for `Body::Static` variant
- `chopin-core` — timer-wheel slot collision under high concurrency
- `chopin-core` — E0499 borrow checker error in request pipeline: transmute `Request<'_>` to `Request<'static>` to allow second `slab.get_mut()` in response serialization; `ConnectionSlab` uses heap-pinned `Box<[Conn]>` so buffers remain valid across the full event-loop iteration
- `chopin-core` — undefined `next_state` and out-of-scope variable references in `Body::Raw` handler
- `chopin-core` — unused import warning on io-uring builds: gate `use crate::syscalls` with `#[cfg(not(io-uring))]`
- `chopin-pg` — statement cache eviction race under connection reuse
- `chopin-pg` — **response buffer overflow**: `message_complete()` now returns `Result<Option<usize>, PgError>` instead of `Option<usize>`; a server message whose length field exceeds `MAX_MESSAGE_SIZE` (16 MB) returns `Err(PgError::BufferOverflow)` and is propagated immediately through all read loops — previously the driver looped forever waiting for data that never arrived. `ensure_read_space()` also guards against OOM by skipping buffer growth when the advertised length exceeds the limit.

---

## [0.5.x] — Prior Releases

See [docs/releases/RELEASE_NOTES_0.5.x.md](docs/releases/RELEASE_NOTES_0.5.x.md) for earlier changes.
