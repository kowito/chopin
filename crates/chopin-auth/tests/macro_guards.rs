//! `#[require_role]` / `#[require_scope]` guards and stacked route attributes.

use chopin_auth::{JwtManager, Role, StandardClaims, init_jwt_manager, token_pair};
use chopin_core::http::{MAX_HEADERS, MAX_PARAMS, Method, Request};
use chopin_core::{Context, Response, RouteDef};
use chopin_macros::{get, head, require_role, require_scope};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum MyRole {
    Admin,
    User,
}
impl Role for MyRole {}

type Claims = StandardClaims<MyRole>;

const SECRET: &[u8] = b"macro-guard-test-secret-0123456789";

fn manager() -> &'static JwtManager {
    static M: OnceLock<JwtManager> = OnceLock::new();
    M.get_or_init(|| {
        let m = JwtManager::new(SECRET);
        init_jwt_manager(m.clone());
        m
    })
}

fn token(role: MyRole, scope: Option<&str>) -> String {
    manager()
        .encode(&Claims::new(
            "u1",
            600,
            Some(role),
            scope.map(str::to_string),
        ))
        .unwrap()
}

fn call(handler: fn(Context) -> Response, auth: Option<&str>) -> Response {
    manager();
    let mut headers = [("", ""); MAX_HEADERS];
    let mut count = 0;
    if let Some(a) = auth {
        headers[0] = ("authorization", a);
        count = 1;
    }
    handler(Context {
        req: Request {
            method: Method::Get,
            path: "/",
            query: None,
            headers,
            header_count: count,
            body: &[],
        },
        params: [("", ""); MAX_PARAMS],
        param_count: 0,
        peer_addr: [0; 16],
    })
}

/// Handler returning `Result`, using `?` — previously the guard's
/// `return Response::new(401)` did not type-check here.
#[require_role(Claims, MyRole::Admin)]
fn admin_result(ctx: Context) -> Result<Response, Response> {
    let n: u32 = ctx
        .req
        .path
        .len()
        .try_into()
        .map_err(|_| Response::new(400))?;
    Ok(Response::text(format!("admin {n}")))
}

#[require_scope(Claims, "read:reports")]
fn reports(_ctx: Context) -> Response {
    Response::text("reports")
}

#[test]
fn role_guard_on_result_handler() {
    let admin = format!("Bearer {}", token(MyRole::Admin, None));
    let user = format!("Bearer {}", token(MyRole::User, None));
    assert_eq!(call(admin_result, Some(&admin)).status, 200);
    assert_eq!(call(admin_result, Some(&user)).status, 403);
    assert_eq!(call(admin_result, None).status, 401);
    // Scheme is case-insensitive.
    let lower = format!("bearer {}", token(MyRole::Admin, None));
    assert_eq!(call(admin_result, Some(&lower)).status, 200);
    // A refresh token is not an access token.
    let c = Claims::new("u1", 600, Some(MyRole::Admin), None);
    let pair = token_pair(manager(), &c, &c, 600).unwrap();
    let refresh = format!("Bearer {}", pair.refresh_token);
    assert_eq!(call(admin_result, Some(&refresh)).status, 401);
}

#[test]
fn scope_guard() {
    let ok = format!(
        "Bearer {}",
        token(MyRole::User, Some("read:reports write:x"))
    );
    let no = format!("Bearer {}", token(MyRole::User, Some("write:x")));
    assert_eq!(call(reports, Some(&ok)).status, 200);
    assert_eq!(call(reports, Some(&no)).status, 403);
}

/// Two route attributes on one handler used to fail to compile (both
/// generated `__chopin_both_h`).
#[get("/both")]
#[head("/both")]
fn both(_ctx: Context) -> Response {
    Response::text("both")
}

#[test]
fn stacked_route_attributes_register_both_methods() {
    let methods: Vec<Method> = chopin_core::inventory::iter::<RouteDef>
        .into_iter()
        .filter(|r| r.path == "/both")
        .map(|r| r.method)
        .collect();
    assert!(methods.contains(&Method::Get));
    assert!(methods.contains(&Method::Head));
    assert_eq!(call(both, None).status, 200);
}
