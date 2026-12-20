use crate::{
    routes::create_routes,
    utils::{api_guard::api_guard_middleware, test_utils::build_test_state},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    middleware,
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;

fn basic_auth_header(username: &str, password: &str) -> String {
    let encoded = STANDARD.encode(format!("{username}:{password}"));
    format!("Basic {encoded}")
}

fn primary_admin_auth(state: &crate::AppState) -> String {
    let admin = state
        .env_vars
        .admin_users
        .first()
        .expect("At least one admin user should be configured in tests");
    basic_auth_header(&admin.username, &admin.password)
}

async fn response_json(response: axum::response::Response) -> Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("Should read response body");
    serde_json::from_slice(&body)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&body) }))
}

// ─── Auth guard ───────────────────────────────────────────────────────────────

#[sqlx::test]
async fn test_route_controls_require_auth(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls")
                .body(Body::empty())
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        response.headers().get(header::WWW_AUTHENTICATE).is_some(),
        "Should include WWW-Authenticate challenge"
    );
}

#[sqlx::test]
async fn test_route_controls_audit_requires_auth(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls/audit")
                .body(Body::empty())
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// ─── Never-pausable routes ────────────────────────────────────────────────────

#[sqlx::test]
async fn test_cannot_pause_health_endpoint(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "routePattern": "/api/health",
                        "isPaused": true,
                        "reason": "test pause"
                    })
                    .to_string(),
                ))
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete");

    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "/api/health must not be pausable"
    );
}

#[sqlx::test]
async fn test_cannot_pause_internal_prefix(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "routePattern": "/internal/api/route-controls",
                        "isPaused": true,
                        "reason": "test"
                    })
                    .to_string(),
                ))
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete");

    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "/internal/* routes must not be pausable"
    );
}

// ─── Pause / Resume cycle ─────────────────────────────────────────────────────

#[sqlx::test]
async fn test_pause_route_writes_audit_and_appears_in_list(pool: PgPool) {
    let state = Arc::new(build_test_state(pool.clone()));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);

    // Pause
    let pause = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "routePattern": "/api/treasury/whitelist-request",
                        "method": "POST",
                        "isPaused": true,
                        "reason": "abuse detected"
                    })
                    .to_string(),
                ))
                .expect("Should build pause request"),
        )
        .await
        .expect("Pause should complete");

    assert_eq!(pause.status(), StatusCode::OK);
    let paused = response_json(pause).await;
    assert_eq!(
        paused.get("routePattern").and_then(Value::as_str),
        Some("/api/treasury/whitelist-request")
    );
    assert_eq!(paused.get("isPaused").and_then(Value::as_bool), Some(true));

    // List should include it
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .body(Body::empty())
                .expect("Should build list request"),
        )
        .await
        .expect("List should complete");

    assert_eq!(list_resp.status(), StatusCode::OK);
    let listed = response_json(list_resp).await;
    let controls = listed
        .get("controls")
        .and_then(Value::as_array)
        .expect("Response must include controls array");
    assert!(
        controls.iter().any(|c| {
            c.get("routePattern").and_then(Value::as_str) == Some("/api/treasury/whitelist-request")
                && c.get("isPaused").and_then(Value::as_bool) == Some(true)
        }),
        "Paused route must appear in list"
    );

    // Audit must have a paused entry
    let audit_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls/audit")
                .header(header::AUTHORIZATION, &auth)
                .body(Body::empty())
                .expect("Should build audit request"),
        )
        .await
        .expect("Audit should complete");

    assert_eq!(audit_resp.status(), StatusCode::OK);
    let audit = response_json(audit_resp).await;
    let entries = audit
        .get("entries")
        .and_then(Value::as_array)
        .expect("Audit response must include entries");
    assert!(
        entries.iter().any(|e| {
            e.get("routePattern").and_then(Value::as_str) == Some("/api/treasury/whitelist-request")
                && e.get("action").and_then(Value::as_str) == Some("paused")
        }),
        "Audit must record the pause action"
    );

    // Resume
    let resume = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "routePattern": "/api/treasury/whitelist-request",
                        "method": "POST",
                        "isPaused": false,
                        "reason": "issue resolved"
                    })
                    .to_string(),
                ))
                .expect("Should build resume request"),
        )
        .await
        .expect("Resume should complete");

    assert_eq!(resume.status(), StatusCode::OK);
    let resumed = response_json(resume).await;
    assert_eq!(
        resumed.get("isPaused").and_then(Value::as_bool),
        Some(false)
    );

    // Audit must now also have a resumed entry
    let audit_resp2 = app
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls/audit")
                .header(header::AUTHORIZATION, &auth)
                .body(Body::empty())
                .expect("Should build second audit request"),
        )
        .await
        .expect("Second audit should complete");

    assert_eq!(audit_resp2.status(), StatusCode::OK);
    let audit2 = response_json(audit_resp2).await;
    let entries2 = audit2
        .get("entries")
        .and_then(Value::as_array)
        .expect("Audit response must include entries");
    assert!(
        entries2.iter().any(|e| {
            e.get("routePattern").and_then(Value::as_str) == Some("/api/treasury/whitelist-request")
                && e.get("action").and_then(Value::as_str) == Some("resumed")
        }),
        "Audit must record the resume action"
    );
}

// ─── Blank route pattern is rejected ─────────────────────────────────────────

#[sqlx::test]
async fn test_pause_without_route_pattern_is_bad_request(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "routePattern": "   ",
                        "isPaused": true,
                        "reason": "test"
                    })
                    .to_string(),
                ))
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// ─── Pauses that would block nothing are rejected ────────────────────────────

#[sqlx::test]
async fn test_pause_unknown_route_or_method_is_bad_request(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let auth = primary_admin_auth(&state);

    for (pattern, method, paused) in [
        ("/api/does-not-exist", None, true),
        ("/api/treasury/whitelist-request", Some("GET"), true),
        ("/api/does-not-exist", None, false),
    ] {
        let response = create_routes(state.clone())
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/internal/api/route-controls")
                    .header(header::AUTHORIZATION, &auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "routePattern": pattern,
                            "method": method,
                            "isPaused": paused,
                            "reason": "test"
                        })
                        .to_string(),
                    ))
                    .expect("Should build request"),
            )
            .await
            .expect("Request should complete");

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{method:?} {pattern}"
        );
    }
}

// ─── GET list exposes known_routes ────────────────────────────────────────────

#[sqlx::test]
async fn test_list_includes_known_routes(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .body(Body::empty())
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    let known = body
        .get("knownRoutes")
        .and_then(Value::as_array)
        .expect("Response must include knownRoutes array");
    assert!(
        !known.is_empty(),
        "knownRoutes must contain at least one entry"
    );
    assert!(
        known.iter().any(|r| {
            r.get("pattern").and_then(Value::as_str) == Some("/api/treasury/whitelist-request")
        }),
        "whitelist-request route must be in known routes"
    );
    assert!(
        !known
            .iter()
            .any(|r| r.get("pattern").and_then(Value::as_str) == Some("/api/health")),
        "never-pausable routes must not be offered"
    );
}

async fn put_control(app: &axum::Router, auth: &str, body: Value) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("Should build request"),
        )
        .await
        .expect("Request should complete")
        .status()
}

#[sqlx::test]
async fn test_paused_route_returns_503_until_resumed(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);
    let pause = json!({
        "routePattern": "/api/treasury/whitelist-request",
        "method": "POST",
        "isPaused": true,
        "reason": "abuse detected"
    });
    assert_eq!(put_control(&app, &auth, pause).await, StatusCode::OK);

    let blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/treasury/whitelist-request")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"contact":"a@b.co"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    let blocked_body = response_json(blocked).await;
    assert_eq!(blocked_body["code"], "ENDPOINT_PAUSED");
    assert_eq!(
        blocked_body["error"],
        "This feature is temporarily unavailable."
    );
    assert!(
        !blocked_body.to_string().contains("abuse detected"),
        "the admin reason must stay out of the public response"
    );

    let resume = json!({
        "routePattern": "/api/treasury/whitelist-request",
        "method": "POST",
        "isPaused": false,
        "reason": "done"
    });
    assert_eq!(put_control(&app, &auth, resume).await, StatusCode::OK);
    let open = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/treasury/whitelist-request")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"contact":"a@b.co"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(open.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[sqlx::test]
async fn test_head_is_blocked_when_get_is_paused(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);
    assert_eq!(
        put_control(
            &app,
            &auth,
            json!({
                "routePattern": "/api/chains",
                "method": "GET",
                "isPaused": true,
                "reason": "test"
            })
        )
        .await,
        StatusCode::OK
    );

    let response = app
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/api/chains")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[sqlx::test]
async fn test_star_pause_leaves_internal_routes_reachable(pool: PgPool) {
    let state = Arc::new(build_test_state(pool));
    let app = create_routes(state.clone());
    let auth = primary_admin_auth(&state);
    assert_eq!(
        put_control(
            &app,
            &auth,
            json!({
                "routePattern": "*",
                "isPaused": true,
                "reason": "test"
            })
        )
        .await,
        StatusCode::OK
    );

    let response = app
        .oneshot(
            Request::builder()
                .uri("/internal/api/route-controls")
                .header(header::AUTHORIZATION, &auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[sqlx::test]
async fn test_enforcing_blocks_and_shadow_allows(pool: PgPool) {
    async fn statuses(state: Arc<crate::AppState>, ip: &str) -> Vec<StatusCode> {
        let app = Router::new()
            .route("/api/dao/mark-dirty", post(|| async { StatusCode::OK }))
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                api_guard_middleware,
            ))
            .with_state(state);
        let mut out = Vec::new();
        for _ in 0..31 {
            let status = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/dao/mark-dirty")
                        .header("x-forwarded-for", ip)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status();
            out.push(status);
        }
        out
    }

    let mut blocking = build_test_state(pool.clone());
    blocking.env_vars.api_throttle_enforce = true;
    let blocked = statuses(Arc::new(blocking), "198.51.100.10").await;
    assert!(blocked[..30].iter().all(|s| *s == StatusCode::OK));
    assert_eq!(blocked[30], StatusCode::TOO_MANY_REQUESTS);

    let mut shadow = build_test_state(pool);
    shadow.env_vars.api_throttle_enforce = false;
    let allowed = statuses(Arc::new(shadow), "198.51.100.11").await;
    assert!(allowed.iter().all(|s| *s == StatusCode::OK));
}
