//! Integration tests for the RemoteKVM coordination server.
//!
//! Each test runs against an isolated database provisioned by `#[sqlx::test]`
//! (a fresh database per test, migrations applied automatically). The full Axum
//! app is spawned on an ephemeral port and driven over real HTTP/WebSocket, so
//! these exercise routing, the JWT auth middleware, SQL queries, and the
//! agent<->client signaling relay end-to-end.
//!
//! Requires a reachable Postgres via `DATABASE_URL`, e.g.:
//!   DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5433/remotekvm \
//!     cargo test -p remotekvm-server

use std::sync::Arc;
use std::time::Duration;

use axum::{routing::post, Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use remotekvm_server::auth::create_token;
use remotekvm_server::auth::workos::WorkOsClient;
use remotekvm_server::config::Config;
use remotekvm_server::create_app;
use remotekvm_server::db::Database;
use remotekvm_server::state::AppState;
use remotekvm_server::util::RateLimiter;
use remotekvm_server::websocket::{SignalingMessage, SignalingState};

use remotekvm_protocol::{ChannelMessage, InputEvent};
use remotekvm_transport::PeerSession;

const JWT_SECRET: &str = "test-secret-test-secret-test-secret-0123456789";

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct TestServer {
    addr: std::net::SocketAddr,
    http: reqwest::Client,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }
}

// Each test owns a database. Wait for the WebSocket handlers' final writes
// before SQLx attempts to drop it, and verify that no session is left open.
async fn wait_for_disconnects(pool: &PgPool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let idle: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS(SELECT 1 FROM machines WHERE online)
                 AND NOT EXISTS(SELECT 1 FROM sessions WHERE status <> 'ended')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server did not clean up disconnected agents and sessions");
    pool.close().await;
}

fn build_state(pool: PgPool, workos_api_base: String) -> Arc<AppState> {
    let config = Config {
        port: 0,
        database_url: String::new(),
        anchras: None,
        workos_api_key: "sk_test_dummy".to_string(),
        workos_client_id: "client_test_dummy".to_string(),
        workos_api_base,
        public_base_url: "http://localhost:0".to_string(),
        jwt_secret: JWT_SECRET.to_string(),
        jwt_expiry_hours: 24,
        redis_url: None,
        signaling_instance_id: "test-instance".to_string(),
        signaling_ttl_seconds: 90,
        stripe_secret_key: String::new(),
        stripe_webhook_secret: "whsec_test".to_string(),
        stripe_price_id: String::new(),
        stripe_api_base: "http://unused".to_string(),
    };
    let workos = WorkOsClient::new(
        config.workos_api_key.clone(),
        config.workos_client_id.clone(),
        config.workos_api_base.clone(),
    );
    Arc::new(AppState {
        db: Database::from_pool(pool),
        provider: remotekvm_server::state::AuthProvider::WorkOs(workos),
        config,
        signaling: SignalingState::new(),
        auth_rate_limiter: RateLimiter::auth_defaults(),
    })
}

async fn spawn(state: Arc<AppState>) -> TestServer {
    let app = create_app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestServer {
        addr,
        http: reqwest::Client::new(),
    }
}

/// Spawn a stand-in WorkOS API that always returns a fixed authenticated user
/// (with one organization). Returns the base URL to feed into the config.
async fn spawn_mock_workos() -> String {
    async fn authenticate() -> Json<Value> {
        Json(json!({
            "user": {
                "id": "workos_user_abc",
                "email": "sarah@example.com",
                "firstName": "Sarah",
                "lastName": "Dev",
                "profilePictureUrl": "https://example.com/sarah.png",
                "organizations": [
                    {
                        "organization": { "id": "org_acme", "name": "Acme Corp" },
                        "role": { "slug": "admin" }
                    }
                ]
            }
        }))
    }

    let app = Router::new().route("/user_management/authenticate", post(authenticate));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{}", addr)
}

async fn spawn_mock_workos_user(
    workos_user_id: &'static str,
    email: &'static str,
    first_name: &'static str,
) -> String {
    async fn authenticate(
        axum::extract::State((workos_user_id, email, first_name)): axum::extract::State<(
            &'static str,
            &'static str,
            &'static str,
        )>,
    ) -> Json<Value> {
        Json(json!({
            "user": {
                "id": workos_user_id,
                "email": email,
                "firstName": first_name,
                "lastName": "Member",
                "organizations": []
            }
        }))
    }

    let app = Router::new()
        .route("/user_management/authenticate", post(authenticate))
        .with_state((workos_user_id, email, first_name));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{}", addr)
}

async fn insert_user(pool: &PgPool, workos_id: &str, email: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (workos_user_id, email) VALUES ($1, $2) RETURNING id",
    )
    .bind(workos_id)
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn jwt_for(user_id: Uuid, email: &str) -> String {
    create_token(&user_id.to_string(), "workos_x", email, JWT_SECRET, 24).unwrap()
}

async fn register_machine(srv: &TestServer, jwt: &str, name: &str) -> (String, String) {
    let resp = srv
        .http
        .post(srv.url("/api/machines"))
        .bearer_auth(jwt)
        .json(&json!({ "name": name, "hostname": "host-1", "platform": "macos" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "register_machine should succeed");
    let body: Value = resp.json().await.unwrap();
    (
        body["id"].as_str().unwrap().to_string(),
        body["registration_token"].as_str().unwrap().to_string(),
    )
}

async fn next_signaling(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> SignalingMessage {
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for a websocket message")
        .expect("websocket closed")
        .expect("websocket error");
    match msg {
        Message::Text(text) => serde_json::from_str(&text).expect("invalid signaling JSON"),
        other => panic!("expected text frame, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Health + auth
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn health_ok(pool: PgPool) {
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    for path in ["/", "/health"] {
        let resp = srv.http.get(srv.url(path)).send().await.unwrap();
        assert_eq!(resp.status(), 200, "{path}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "ok");
        assert!(body["version"].is_string());
        assert_eq!(body["dependencies"]["database"], "ok");
    }
}

#[sqlx::test]
async fn health_reports_unavailable_when_db_is_down(pool: PgPool) {
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    pool.close().await;

    for path in ["/", "/health"] {
        let resp = srv.http.get(srv.url(path)).send().await.unwrap();
        assert_eq!(resp.status(), 503, "{path}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["dependencies"]["database"], "unavailable");
    }
}

#[sqlx::test]
async fn protected_routes_require_jwt(pool: PgPool) {
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    // No Authorization header.
    for path in ["/api/me", "/api/machines"] {
        let resp = srv.http.get(srv.url(path)).send().await.unwrap();
        assert_eq!(resp.status(), 401, "{path} without token should be 401");
    }

    // Garbage token.
    let resp = srv
        .http
        .get(srv.url("/api/me"))
        .bearer_auth("not-a-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // Token signed with the wrong secret.
    let bad = create_token(
        &Uuid::new_v4().to_string(),
        "w",
        "e@x.com",
        "a-totally-different-secret-aaaaaaaaaaaaaaa",
        24,
    )
    .unwrap();
    let resp = srv
        .http
        .get(srv.url("/api/me"))
        .bearer_auth(bad)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[sqlx::test]
async fn workos_callback_issues_jwt_and_syncs_user(pool: PgPool) {
    let workos_base = spawn_mock_workos().await;
    let state = build_state(pool.clone(), workos_base);
    let srv = spawn(state).await;

    // Exchange a code at the callback; mock WorkOS returns Sarah + Acme Corp.
    let resp = srv
        .http
        .get(srv.url("/auth/workos/callback?code=test_code"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let token = body["token"].as_str().unwrap().to_string();
    assert_eq!(body["user"]["email"], "sarah@example.com");
    assert_eq!(body["user"]["organizations"][0]["name"], "Acme Corp");
    assert_eq!(body["user"]["organizations"][0]["role"], "admin");

    // The user was actually persisted.
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE workos_user_id = 'workos_user_abc'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1);

    // The issued JWT works against /api/me and reflects the synced org.
    let me: Value = srv
        .http
        .get(srv.url("/api/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["email"], "sarah@example.com");
    assert_eq!(me["organizations"][0]["slug"], "acme-corp");

    // Logging in again must not create a duplicate user (upsert) and must still
    // issue a usable token via the UPDATE branch of the ON CONFLICT upsert.
    let relogin: Value = srv
        .http
        .get(srv.url("/auth/workos/callback?code=second_login"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let relogin_token = relogin["token"].as_str().expect("re-login returns a token");
    let me2 = srv
        .http
        .get(srv.url("/api/me"))
        .bearer_auth(relogin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(me2.status(), 200, "re-login token must authenticate");

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE workos_user_id = 'workos_user_abc'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "re-login should upsert, not duplicate");
}

// ---------------------------------------------------------------------------
// Machines CRUD + permissions
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn machine_crud_lifecycle(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    // Register.
    let (machine_id, token1) = register_machine(&srv, &jwt, "Workstation").await;
    assert!(token1.starts_with("rkvm_"));

    // List shows it.
    let list: Value = srv
        .http
        .get(srv.url("/api/machines"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["machines"].as_array().unwrap().len(), 1);
    assert_eq!(list["machines"][0]["name"], "Workstation");
    assert_eq!(list["machines"][0]["online"], false);

    // Get by id.
    let resp = srv
        .http
        .get(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Rotate token => different value.
    let rotated: Value = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/rotate-token")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token2 = rotated["registration_token"].as_str().unwrap();
    assert_ne!(token1, token2, "rotation must change the token");

    // Delete, then it's gone.
    let resp = srv
        .http
        .delete(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let resp = srv
        .http
        .get(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[sqlx::test]
async fn machines_are_isolated_between_users(pool: PgPool) {
    let alice = insert_user(&pool, "workos_alice", "alice@example.com").await;
    let bob = insert_user(&pool, "workos_bob", "bob@example.com").await;
    let alice_jwt = jwt_for(alice, "alice@example.com");
    let bob_jwt = jwt_for(bob, "bob@example.com");
    let srv = spawn(build_state(pool, "http://unused".into())).await;

    let (machine_id, _) = register_machine(&srv, &alice_jwt, "Alice-Box").await;

    // Bob cannot see Alice's machine in his list.
    let bob_list: Value = srv
        .http
        .get(srv.url("/api/machines"))
        .bearer_auth(&bob_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bob_list["machines"].as_array().unwrap().len(), 0);

    // Bob cannot fetch it by id.
    let resp = srv
        .http
        .get(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&bob_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    // Bob cannot delete it.
    let resp = srv
        .http
        .delete(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&bob_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[sqlx::test]
async fn organization_endpoints_enforce_admin_and_share_machines(pool: PgPool) {
    let admin = insert_user(&pool, "workos_admin", "admin@example.com").await;
    let member = insert_user(&pool, "workos_member", "member@example.com").await;
    let admin_jwt = jwt_for(admin, "admin@example.com");
    let member_jwt = jwt_for(member, "member@example.com");

    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations (workos_org_id, name, slug) VALUES ('org_acme', 'Acme Corp', 'acme-corp') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role) VALUES ($1, $2, 'admin'), ($1, $3, 'member')",
    )
    .bind(org_id)
    .bind(admin)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();

    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, _) = register_machine(&srv, &admin_jwt, "Admin-Box").await;

    let orgs: Value = srv
        .http
        .get(srv.url("/api/organizations"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(orgs["organizations"][0]["slug"], "acme-corp");
    assert_eq!(orgs["organizations"][0]["role"], "admin");

    let resp = srv
        .http
        .get(srv.url(&format!("/api/organizations/{org_id}/members")))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "plain members cannot list members");

    let members: Value = srv
        .http
        .get(srv.url(&format!("/api/organizations/{org_id}/members")))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(members["members"].as_array().unwrap().len(), 2);
    assert_eq!(members["pending_invites"].as_array().unwrap().len(), 0);

    let invited: Value = srv
        .http
        .post(srv.url(&format!("/api/organizations/{org_id}/invite")))
        .bearer_auth(&admin_jwt)
        .json(&json!({ "email": "new@example.com", "role": "member" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(invited["status"], "invited");

    let shared: Value = srv
        .http
        .put(srv.url(&format!(
            "/api/organizations/{org_id}/machines/{machine_id}"
        )))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(shared["status"], "shared");
    let org_machine: Option<Uuid> =
        sqlx::query_scalar("SELECT organization_id FROM machines WHERE id = $1")
            .bind(Uuid::parse_str(&machine_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(org_machine, Some(org_id));
}

#[sqlx::test]
async fn organization_creation_invites_and_accepts_pending_membership(pool: PgPool) {
    let owner = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let owner_jwt = jwt_for(owner, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    let created: Value = srv
        .http
        .post(srv.url("/api/organizations"))
        .bearer_auth(&owner_jwt)
        .json(&json!({ "name": "Remote Ops", "slug": "Remote Ops Team!" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let org_id = created["id"].as_str().unwrap();
    assert_eq!(created["slug"], "remote-ops-team");
    assert_eq!(created["role"], "owner");

    let owner_role: String = sqlx::query_scalar(
        "SELECT role FROM organization_members WHERE organization_id = $1 AND user_id = $2",
    )
    .bind(Uuid::parse_str(org_id).unwrap())
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owner_role, "owner");

    let resp = srv
        .http
        .post(srv.url(&format!("/api/organizations/{org_id}/invite")))
        .bearer_auth(&owner_jwt)
        .json(&json!({ "email": "Pending.Member@Example.com", "role": "member" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let members: Value = srv
        .http
        .get(srv.url(&format!("/api/organizations/{org_id}/members")))
        .bearer_auth(&owner_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(members["members"].as_array().unwrap().len(), 1);
    assert_eq!(
        members["pending_invites"][0]["email"],
        "pending.member@example.com"
    );

    let workos = spawn_mock_workos_user(
        "workos_pending_member",
        "pending.member@example.com",
        "Pending",
    )
    .await;
    let invited_srv = spawn(build_state(pool.clone(), workos)).await;
    let auth: Value = invited_srv
        .http
        .get(invited_srv.url("/auth/workos/callback?code=accept_invite"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let invited_jwt = auth["token"].as_str().unwrap();

    let me: Value = invited_srv
        .http
        .get(invited_srv.url("/api/me"))
        .bearer_auth(invited_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["organizations"][0]["id"], org_id);
    assert_eq!(me["organizations"][0]["role"], "member");

    let members: Value = srv
        .http
        .get(srv.url(&format!("/api/organizations/{org_id}/members")))
        .bearer_auth(&owner_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(members["members"].as_array().unwrap().len(), 2);
    assert_eq!(members["pending_invites"].as_array().unwrap().len(), 0);
}

#[sqlx::test]
async fn organization_rbac_blocks_member_admin_paths(pool: PgPool) {
    let owner = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let admin = insert_user(&pool, "workos_admin", "admin@example.com").await;
    let member = insert_user(&pool, "workos_member", "member@example.com").await;
    let owner_jwt = jwt_for(owner, "owner@example.com");
    let admin_jwt = jwt_for(admin, "admin@example.com");
    let member_jwt = jwt_for(member, "member@example.com");

    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations (workos_org_id, name, slug) VALUES ('org_rbac', 'RBAC Org', 'rbac-org') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role) VALUES ($1, $2, 'owner'), ($1, $3, 'admin'), ($1, $4, 'member')",
    )
    .bind(org_id)
    .bind(owner)
    .bind(admin)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();

    let srv = spawn(build_state(pool, "http://unused".into())).await;
    let (machine_id, _) = register_machine(&srv, &owner_jwt, "Owner-Box").await;

    let resp = srv
        .http
        .post(srv.url(&format!("/api/organizations/{org_id}/invite")))
        .bearer_auth(&admin_jwt)
        .json(&json!({ "email": "new-owner@example.com", "role": "owner" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "admins cannot grant owner");

    let resp = srv
        .http
        .post(srv.url(&format!("/api/organizations/{org_id}/invite")))
        .bearer_auth(&admin_jwt)
        .json(&json!({ "email": "owner@example.com", "role": "member" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "admins cannot demote owners");

    let resp = srv
        .http
        .post(srv.url(&format!("/api/organizations/{org_id}/invite")))
        .bearer_auth(&admin_jwt)
        .json(&json!({ "email": "new-admin@example.com", "role": "admin" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "admins can invite admins");

    let resp = srv
        .http
        .post(srv.url(&format!("/api/organizations/{org_id}/invite")))
        .bearer_auth(&member_jwt)
        .json(&json!({ "email": "new-member@example.com", "role": "member" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "members cannot invite");

    let resp = srv
        .http
        .put(srv.url(&format!(
            "/api/organizations/{org_id}/machines/{machine_id}"
        )))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "members cannot share machines");

    let resp = srv
        .http
        .post(srv.url("/api/machines"))
        .bearer_auth(&member_jwt)
        .json(&json!({
            "name": "Bypass-Box",
            "hostname": "bypass-host",
            "platform": "macos",
            "organization_id": org_id
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "members cannot attach machines directly to an org"
    );
}

#[sqlx::test]
async fn shared_machines_are_visible_and_connectable_to_members_only(pool: PgPool) {
    let owner = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let member = insert_user(&pool, "workos_member", "member@example.com").await;
    let outsider = insert_user(&pool, "workos_outsider", "outsider@example.com").await;
    let owner_jwt = jwt_for(owner, "owner@example.com");
    let member_jwt = jwt_for(member, "member@example.com");
    let outsider_jwt = jwt_for(outsider, "outsider@example.com");

    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations (workos_org_id, name, slug) VALUES ('org_share', 'Share Org', 'share-org') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role) VALUES ($1, $2, 'owner'), ($1, $3, 'member')",
    )
    .bind(org_id)
    .bind(owner)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();

    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, reg_token) = register_machine(&srv, &owner_jwt, "Shared-Box").await;

    let resp = srv
        .http
        .put(srv.url(&format!(
            "/api/organizations/{org_id}/machines/{machine_id}"
        )))
        .bearer_auth(&owner_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let member_list: Value = srv
        .http
        .get(srv.url("/api/machines"))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(member_list["machines"].as_array().unwrap().len(), 1);
    assert_eq!(member_list["machines"][0]["id"], machine_id);

    let resp = srv
        .http
        .get(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "members can fetch shared machines");

    let outsider_list: Value = srv
        .http
        .get(srv.url("/api/machines"))
        .bearer_auth(&outsider_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(outsider_list["machines"].as_array().unwrap().len(), 0);

    let resp = srv
        .http
        .get(srv.url(&format!("/api/machines/{machine_id}")))
        .bearer_auth(&outsider_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "outsiders cannot fetch shared machines");

    let (agent_ws, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={reg_token}")))
            .await
            .expect("agent websocket connect");

    let mut connected = false;
    for _ in 0..50 {
        let resp = srv
            .http
            .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
            .bearer_auth(&member_jwt)
            .send()
            .await
            .unwrap();
        if resp.status() == 200 {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(connected, "members can connect to shared machines");

    let resp = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
        .bearer_auth(&outsider_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "outsiders cannot connect");

    drop(agent_ws);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn connect_rejects_when_no_agent_connected(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, _) = register_machine(&srv, &jwt, "Workstation").await;

    // Offline machine => 400.
    let resp = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // Force the stale-online case: DB says online but no live signaling socket.
    sqlx::query("UPDATE machines SET online = true WHERE id = $1")
        .bind(Uuid::parse_str(&machine_id).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let resp = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "connect must reject when no agent holds a signaling socket"
    );
}

// ---------------------------------------------------------------------------
// End-to-end WebSocket signaling relay
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn signaling_relay_end_to_end(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    let (_machine_id, reg_token) = register_machine(&srv, &jwt, "Workstation").await;

    // 1. Agent connects. On connect the server marks the machine online and
    //    registers it in the relay.
    let (mut agent_ws, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={reg_token}")))
            .await
            .expect("agent websocket connect");

    // 2. Poll /connect until it succeeds — this confirms the agent is both
    //    DB-online and present in the relay, and yields the session id.
    let session_id = {
        let mut got = None;
        for _ in 0..50 {
            let resp = srv
                .http
                .post(srv.url(&format!("/api/machines/{_machine_id}/connect")))
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap();
            if resp.status() == 200 {
                let body: Value = resp.json().await.unwrap();
                got = Some(body["session_id"].as_str().unwrap().to_string());
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        got.expect("connect never succeeded; agent did not come online")
    };

    // 3. Client connects with its JWT.
    let (mut client_ws, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/client?token={jwt}")))
            .await
            .expect("client websocket connect");

    // 4. Client sends its WebRTC offer for this session.
    let offer = SignalingMessage::ConnectRequest {
        session_id: session_id.clone(),
        client_id: String::new(),
        offer: "OFFER_SDP".to_string(),
    };
    client_ws
        .send(Message::Text(serde_json::to_string(&offer).unwrap()))
        .await
        .unwrap();

    // 5. Agent receives the relayed offer.
    match next_signaling(&mut agent_ws).await {
        SignalingMessage::ConnectRequest {
            session_id: sid,
            offer,
            ..
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(offer, "OFFER_SDP");
        }
        other => panic!("agent expected ConnectRequest, got {other:?}"),
    }

    // 6. Agent answers; client receives the relayed answer.
    let answer = SignalingMessage::SignalingAnswer {
        session_id: session_id.clone(),
        answer: "ANSWER_SDP".to_string(),
    };
    agent_ws
        .send(Message::Text(serde_json::to_string(&answer).unwrap()))
        .await
        .unwrap();

    match next_signaling(&mut client_ws).await {
        SignalingMessage::ConnectResponse {
            session_id: sid,
            status,
            answer,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(status, "accepted");
            assert_eq!(answer.as_deref(), Some("ANSWER_SDP"));
        }
        other => panic!("client expected ConnectResponse, got {other:?}"),
    }
    let status: String = sqlx::query_scalar("SELECT status FROM sessions WHERE id = $1")
        .bind(Uuid::parse_str(&session_id).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "active");

    // 7. ICE candidate from agent is relayed to the client.
    let ice = SignalingMessage::IceCandidate {
        session_id: session_id.clone(),
        candidate: "candidate:1 udp".to_string(),
    };
    agent_ws
        .send(Message::Text(serde_json::to_string(&ice).unwrap()))
        .await
        .unwrap();

    match next_signaling(&mut client_ws).await {
        SignalingMessage::IceCandidate { candidate, .. } => {
            assert_eq!(candidate, "candidate:1 udp");
        }
        other => panic!("client expected IceCandidate, got {other:?}"),
    }

    drop(client_ws);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let list: Value = srv
        .http
        .get(srv.url("/api/sessions"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"][0]["id"], session_id);
    assert_eq!(list["sessions"][0]["status"], "ended");
    drop(agent_ws);
    wait_for_disconnects(&pool).await;
}

/// A compromised agent (holding a valid token for machine B) must not be able
/// to answer or send ICE for a session that belongs to machine A — doing so
/// would inject its SDP into another tenant's WebRTC negotiation. The server
/// binds every relayed agent message to a session owned by that machine.
#[sqlx::test]
async fn agent_cannot_relay_signaling_for_foreign_session(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    let (machine_a, token_a) = register_machine(&srv, &jwt, "Machine A").await;
    let (_machine_b, token_b) = register_machine(&srv, &jwt, "Machine B").await;

    // Agent A comes online; obtain a session that belongs to machine A.
    let (mut agent_a, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={token_a}")))
            .await
            .expect("agent A websocket connect");
    let session_id = {
        let mut got = None;
        for _ in 0..50 {
            let resp = srv
                .http
                .post(srv.url(&format!("/api/machines/{machine_a}/connect")))
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap();
            if resp.status() == 200 {
                let body: Value = resp.json().await.unwrap();
                got = Some(body["session_id"].as_str().unwrap().to_string());
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        got.expect("connect never succeeded for machine A")
    };

    // Client offers for machine A's session.
    let (mut client_ws, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/client?token={jwt}")))
            .await
            .expect("client websocket connect");
    client_ws
        .send(Message::Text(
            serde_json::to_string(&SignalingMessage::ConnectRequest {
                session_id: session_id.clone(),
                client_id: String::new(),
                offer: "OFFER_SDP".to_string(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    // Drain the relayed offer on agent A so its socket stays healthy.
    let _ = next_signaling(&mut agent_a).await;

    // Agent B (different machine) tries to answer machine A's session.
    let (mut agent_b, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={token_b}")))
            .await
            .expect("agent B websocket connect");
    agent_b
        .send(Message::Text(
            serde_json::to_string(&SignalingMessage::SignalingAnswer {
                session_id: session_id.clone(),
                answer: "EVIL_SDP".to_string(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();

    // The forged answer must NOT reach the client, and must not activate the session.
    let relayed = tokio::time::timeout(Duration::from_millis(500), client_ws.next()).await;
    assert!(
        relayed.is_err(),
        "client must not receive a foreign agent's answer, got {relayed:?}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM sessions WHERE id = $1")
        .bind(Uuid::parse_str(&session_id).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        status, "pending",
        "foreign answer must not activate session"
    );

    // The legitimate owner (agent A) can still answer — the guard does not block it.
    agent_a
        .send(Message::Text(
            serde_json::to_string(&SignalingMessage::SignalingAnswer {
                session_id: session_id.clone(),
                answer: "GOOD_SDP".to_string(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    match next_signaling(&mut client_ws).await {
        SignalingMessage::ConnectResponse { answer, status, .. } => {
            assert_eq!(status, "accepted");
            assert_eq!(answer.as_deref(), Some("GOOD_SDP"));
        }
        other => panic!("client expected ConnectResponse, got {other:?}"),
    }
    drop((client_ws, agent_a, agent_b));
    wait_for_disconnects(&pool).await;
}
// ---------------------------------------------------------------------------
// Native loopback login flow
// ---------------------------------------------------------------------------

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[sqlx::test]
async fn login_init_redirects_to_workos_authorize(pool: PgPool) {
    let srv = spawn(build_state(pool, "https://workos.test".into())).await;
    let client = no_redirect_client();

    // Valid loopback redirect_uri => 307 to the WorkOS authorize endpoint.
    let resp = client
        .get(srv.url("/auth/login?redirect_uri=http://127.0.0.1:9999/callback"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 307);
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    assert!(location.starts_with("https://workos.test/user_management/authorize"));
    assert!(location.contains("provider=authkit"));
    // The loopback target is carried through a signed JWT `state` (3 dot-parts).
    let state = location
        .split("state=")
        .nth(1)
        .expect("state param present");
    assert_eq!(
        state.matches('.').count(),
        2,
        "state should be a JWT: {state}"
    );

    // Non-loopback redirect_uri is rejected (no open redirect)...
    let resp = client
        .get(srv.url("/auth/login?redirect_uri=https://evil.example.com/steal"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // ...and `localhost` (DNS-resolved, not a guaranteed loopback IP) is rejected.
    let resp = client
        .get(srv.url("/auth/login?redirect_uri=http://localhost:9999/callback"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[sqlx::test]
async fn auth_routes_are_rate_limited_per_client(pool: PgPool) {
    let srv = spawn(build_state(pool, "https://workos.test".into())).await;
    let client = no_redirect_client();
    let status = |forwarded: String, agent: String| {
        let request = client
            .get(srv.url("/auth/login?redirect_uri=https://evil.example.com/steal"))
            .header("x-forwarded-for", forwarded)
            .header("user-agent", agent);
        async move { request.send().await.unwrap().status().as_u16() }
    };

    // Only the last entry comes from the proxy. The rest is up to the client.
    for i in 0..30 {
        let forwarded = format!("192.0.2.{i}, 203.0.113.10");
        assert_eq!(status(forwarded, format!("agent-{i}")).await, 400);
    }
    let forwarded = "192.0.2.99, 203.0.113.10".to_string();
    assert_eq!(status(forwarded, "agent-99".into()).await, 429);

    // Someone else behind the same proxy is not affected.
    assert_eq!(status("203.0.113.11".into(), "agent-1".into()).await, 400);
}

#[sqlx::test]
async fn callback_with_state_redirects_token_to_loopback(pool: PgPool) {
    let workos_base = spawn_mock_workos().await;
    let srv = spawn(build_state(pool, workos_base)).await;
    let client = no_redirect_client();

    // First obtain a legitimately-signed `state` from /auth/login.
    let login = client
        .get(srv.url("/auth/login?redirect_uri=http://127.0.0.1:9999/callback"))
        .send()
        .await
        .unwrap();
    let authorize = login.headers()["location"].to_str().unwrap().to_string();
    let state = authorize.split("state=").nth(1).unwrap().to_string();

    // WorkOS would echo that `state` back to our callback alongside the code.
    let resp = client
        .get(srv.url(&format!("/auth/workos/callback?code=abc&state={state}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 307);
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    assert!(
        location.starts_with("http://127.0.0.1:9999/callback?token="),
        "unexpected location: {location}"
    );

    // The redirected token is a usable session JWT.
    let token = location.split_once("token=").unwrap().1;
    let me = srv
        .http
        .get(srv.url("/api/me"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), 200);

    // A forged / unsigned state is refused even with a valid code.
    let resp = client
        .get(srv.url("/auth/workos/callback?code=abc&state=http://127.0.0.1:9999/callback"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[sqlx::test]
async fn reconnecting_agent_keeps_machine_online(pool: PgPool) {
    // When a second agent socket registers for the same machine, the first
    // socket's teardown must not evict the newer registration.
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, reg_token) = register_machine(&srv, &jwt, "Workstation").await;

    async fn connect_ok(srv: &TestServer, jwt: &str, machine_id: &str) -> bool {
        for _ in 0..50 {
            let resp = srv
                .http
                .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
                .bearer_auth(jwt)
                .send()
                .await
                .unwrap();
            if resp.status() == 200 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    // Agent A connects and becomes reachable.
    let mut agent_a =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={reg_token}")))
            .await
            .unwrap()
            .0;
    assert!(connect_ok(&srv, &jwt, &machine_id).await);

    // Agent B connects for the same machine; A's slot is superseded and A's
    // socket tears down. The machine must remain reachable via B, and A must
    // learn why it was dropped so that it does not reconnect.
    let agent_b =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={reg_token}")))
            .await
            .unwrap()
            .0;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Message::Close(frame) = agent_a.next().await.unwrap().unwrap() {
                break frame.expect("the close should carry a reason");
            }
        }
    })
    .await
    .expect("the replaced socket should be closed");
    assert_eq!(u16::from(closed.code), 4001);
    drop(agent_a);
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(
        connect_ok(&srv, &jwt, &machine_id).await,
        "machine should stay online after a reconnect superseded the old socket"
    );
    drop(agent_b);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn webrtc_datachannel_establishes_through_relay(pool: PgPool) {
    // The full vertical slice: a real WebRTC `control` DataChannel is negotiated
    // between a client (offerer) and an agent (answerer) entirely through the
    // server's signaling relay, and a client→agent InputEvent is delivered.
    // No GPU/display needed — webrtc-rs negotiates in software over loopback,
    // and we use non-trickle ICE (candidates embedded in the offer/answer SDP).
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, reg_token) = register_machine(&srv, &jwt, "Workstation").await;

    // Agent and client connect their signaling WebSockets.
    let (mut agent_ws, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={reg_token}")))
            .await
            .expect("agent ws");

    // Provision a session once the agent is registered in the relay.
    let session_id = {
        let mut got = None;
        for _ in 0..50 {
            let resp = srv
                .http
                .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap();
            if resp.status() == 200 {
                let body: Value = resp.json().await.unwrap();
                got = Some(body["session_id"].as_str().unwrap().to_string());
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        got.expect("agent never came online")
    };

    let (mut client_ws, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/client?token={jwt}")))
            .await
            .expect("client ws");

    // WebRTC peers.
    let client = std::sync::Arc::new(PeerSession::offerer().await.unwrap());
    let agent = std::sync::Arc::new(PeerSession::answerer().await.unwrap());

    // Client builds a self-contained offer and sends it over the relay.
    client.create_offer().await.unwrap();
    let offer = client.wait_ice_gathering().await.unwrap();
    let req = SignalingMessage::ConnectRequest {
        session_id: session_id.clone(),
        client_id: String::new(),
        offer,
    };
    client_ws
        .send(Message::Text(serde_json::to_string(&req).unwrap()))
        .await
        .unwrap();

    // Agent receives the relayed offer, answers, and returns it over the relay.
    let offer = match next_signaling(&mut agent_ws).await {
        SignalingMessage::ConnectRequest { offer, .. } => offer,
        other => panic!("agent expected ConnectRequest, got {other:?}"),
    };
    agent.accept_offer(&offer).await.unwrap();
    let answer = agent.wait_ice_gathering().await.unwrap();
    let ans = SignalingMessage::SignalingAnswer {
        session_id: session_id.clone(),
        answer,
    };
    agent_ws
        .send(Message::Text(serde_json::to_string(&ans).unwrap()))
        .await
        .unwrap();

    // Client applies the relayed answer.
    match next_signaling(&mut client_ws).await {
        SignalingMessage::ConnectResponse {
            answer: Some(answer),
            ..
        } => client.set_answer(&answer).await.unwrap(),
        other => panic!("client expected ConnectResponse, got {other:?}"),
    }

    // The DataChannel must open, and an InputEvent must traverse it.
    client
        .wait_channel_open(Duration::from_secs(20))
        .await
        .expect("control channel should open over the relay-negotiated connection");

    client
        .send(&ChannelMessage::Input(InputEvent::KeyDown {
            hid_usage: 0x07,
        }))
        .await
        .unwrap();

    let got = tokio::time::timeout(Duration::from_secs(5), agent.recv())
        .await
        .expect("recv timed out")
        .expect("channel closed");
    match got {
        ChannelMessage::Input(InputEvent::KeyDown { hid_usage }) => assert_eq!(hid_usage, 0x07),
        other => panic!("agent expected KeyDown, got {other:?}"),
    }

    client.close().await.unwrap();
    agent.close().await.unwrap();
    drop((client_ws, agent_ws));
    wait_for_disconnects(&pool).await;
}

// ---------------------------------------------------------------------------
// Stripe billing (verified against a mock Stripe + a signed webhook)
// ---------------------------------------------------------------------------

/// AppState with Stripe configured to talk to `stripe_base`.
fn build_state_with_stripe(pool: PgPool, stripe_base: String) -> Arc<AppState> {
    let state = build_state(pool, "http://unused".into());
    // Rebuild with stripe fields set (Config is cheap to clone/replace).
    let mut config = state.config.clone();
    config.stripe_secret_key = "sk_test_dummy".to_string();
    config.stripe_price_id = "price_test".to_string();
    config.stripe_api_base = stripe_base;
    config.public_base_url = "http://localhost:18080".to_string();
    Arc::new(AppState {
        db: state.db.clone(),
        provider: state.provider.clone(),
        config,
        signaling: SignalingState::new(),
        auth_rate_limiter: RateLimiter::auth_defaults(),
    })
}

async fn spawn_mock_stripe() -> String {
    async fn create_session() -> Json<Value> {
        Json(json!({ "id": "cs_test_123", "url": "https://checkout.stripe.test/c/cs_test_123" }))
    }
    let app = Router::new().route("/v1/checkout/sessions", post(create_session));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[sqlx::test]
async fn billing_checkout_returns_stripe_url(pool: PgPool) {
    let stripe = spawn_mock_stripe().await;
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state_with_stripe(pool, stripe)).await;

    let resp = srv
        .http
        .post(srv.url("/api/billing/checkout"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["url"], "https://checkout.stripe.test/c/cs_test_123");

    // Unauthenticated callers are rejected by the JWT middleware.
    let resp = srv
        .http
        .post(srv.url("/api/billing/checkout"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[sqlx::test]
async fn billing_checkout_supports_org_seat_quantity_and_usage(pool: PgPool) {
    let stripe = spawn_mock_stripe().await;
    let admin = insert_user(&pool, "workos_admin", "admin@example.com").await;
    let member = insert_user(&pool, "workos_member", "member@example.com").await;
    let admin_jwt = jwt_for(admin, "admin@example.com");
    let org_id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations (workos_org_id, name, slug) VALUES ('org_billing', 'Billing Org', 'billing-org') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role) VALUES ($1, $2, 'admin'), ($1, $3, 'member')",
    )
    .bind(org_id)
    .bind(admin)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();

    let srv = spawn(build_state_with_stripe(pool.clone(), stripe)).await;
    let resp = srv
        .http
        .post(srv.url("/api/billing/checkout"))
        .bearer_auth(&admin_jwt)
        .json(&json!({ "organization_id": org_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let seat_count: i32 = sqlx::query_scalar("SELECT seat_count FROM organizations WHERE id = $1")
        .bind(org_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(seat_count, 2);

    let (machine_id, _) = register_machine(&srv, &admin_jwt, "Billing-Box").await;
    let machine_id = Uuid::parse_str(&machine_id).unwrap();
    sqlx::query("UPDATE machines SET organization_id = $1 WHERE id = $2")
        .bind(org_id)
        .bind(machine_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        r#"
        INSERT INTO sessions (user_id, machine_id, started_at, ended_at, status, bytes_sent, bytes_received)
        VALUES ($1, $2, NOW() - INTERVAL '15 minutes', NOW(), 'ended', 1024, 2048)
        "#,
    )
    .bind(admin)
    .bind(machine_id)
    .execute(&pool)
    .await
    .unwrap();

    let usage: Value = srv
        .http
        .get(srv.url("/api/billing/usage"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage["organizations"][0]["id"], org_id.to_string());
    assert_eq!(usage["organizations"][0]["connection_minutes"], 15);
    assert_eq!(usage["organizations"][0]["bytes_sent"], 1024);
    assert_eq!(usage["organizations"][0]["bytes_received"], 2048);
}

#[sqlx::test]
async fn free_plan_usage_quota_blocks_new_sessions(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, _) = register_machine(&srv, &jwt, "Quota-Box").await;
    let machine_id = Uuid::parse_str(&machine_id).unwrap();

    sqlx::query(
        r#"
        INSERT INTO sessions (user_id, machine_id, started_at, ended_at, status)
        VALUES ($1, $2, NOW() - INTERVAL '121 minutes', NOW(), 'ended')
        "#,
    )
    .bind(user)
    .bind(machine_id)
    .execute(&pool)
    .await
    .unwrap();

    let resp = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "free monthly quota should be enforced");
}

#[sqlx::test]
async fn unanswered_sessions_do_not_use_up_the_quota(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Quota-Box").await;
    let (agent, _) = tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={token}")))
        .await
        .unwrap();

    // The client asked to connect and gave up before opening its socket.
    sqlx::query(
        r#"
        INSERT INTO sessions (user_id, machine_id, started_at, status)
        VALUES ($1, $2, date_trunc('month', NOW()), 'pending')
        "#,
    )
    .bind(user)
    .bind(Uuid::parse_str(&machine_id).unwrap())
    .execute(&pool)
    .await
    .unwrap();

    let usage: Value = srv
        .http
        .get(srv.url("/api/billing/usage"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage["personal"]["connection_seconds"], 0);

    let resp = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    drop(agent);
    wait_for_disconnects(&pool).await;
}

type ClientSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_agent(srv: &TestServer, token: &str) -> ClientSocket {
    tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={token}")))
        .await
        .expect("agent should connect")
        .0
}

/// Wait until the server has registered `count` agents as online.
async fn wait_for_online(pool: &PgPool, count: i64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM machines WHERE online")
            .fetch_one(pool)
            .await
            .unwrap()
            != count
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agents did not come online");
}

/// Wait until the agent can be reached, which is shortly after it is online.
async fn wait_for_registration(signaling: &SignalingState, machine_id: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !signaling.is_agent_online(machine_id).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agent did not register");
}

/// Make every update of `table` fail until the trigger `broken` is dropped.
async fn break_updates(pool: &PgPool, table: &str) {
    let sql = format!(
        "CREATE FUNCTION fail() RETURNS trigger LANGUAGE plpgsql
         AS $$ BEGIN RAISE EXCEPTION 'broken for a test'; END $$;
         CREATE TRIGGER broken BEFORE UPDATE ON {table} EXECUTE FUNCTION fail()"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// Read until the server closes the socket.
async fn wait_for_close(mut ws: ClientSocket) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await
    .expect("the server should close this connection");
}

#[sqlx::test]
async fn rotating_a_token_replaces_the_connected_agent(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, old_token) = register_machine(&srv, &jwt, "Box").await;
    let (_, other_token) = register_machine(&srv, &jwt, "Other").await;
    let old = connect_agent(&srv, &old_token).await;
    let mut other = connect_agent(&srv, &other_token).await;
    wait_for_online(&pool, 2).await;
    let session = insert_old_session(&pool, user, &machine_id, "active").await;

    let resp = srv
        .http
        .post(srv.url(&format!("/api/machines/{machine_id}/rotate-token")))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();

    // By the time the new token is handed out, the old agent is gone.
    let online: Vec<String> = sqlx::query_scalar("SELECT name FROM machines WHERE online")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(online, ["Other"]);
    wait_for_close(old).await;
    assert_eq!(ended_session_hours(&pool, session).await, 2);
    assert!(
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={old_token}")))
            .await
            .is_err(),
        "the old token must be refused"
    );

    let new = connect_agent(&srv, body["registration_token"].as_str().unwrap()).await;
    wait_for_online(&pool, 2).await;
    other.send(Message::Ping(Vec::new())).await.unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(5), other.next()).await;
    assert!(
        matches!(pong, Ok(Some(Ok(Message::Pong(_))))),
        "other machines keep their connection"
    );

    drop((new, other));
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn deleting_a_machine_closes_its_agent_connection(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let stranger = insert_user(&pool, "workos_other", "other@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let state = build_state(pool.clone(), "http://unused".into());
    let signaling = state.signaling.clone();
    let srv = spawn(state).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    let agent = connect_agent(&srv, &token).await;
    wait_for_registration(&signaling, &machine_id).await;

    let delete = |jwt: String| {
        srv.http
            .delete(srv.url(&format!("/api/machines/{machine_id}")))
            .bearer_auth(jwt)
            .send()
    };
    // Someone else's attempt is refused and leaves the agent connected.
    let resp = delete(jwt_for(stranger, "other@example.com"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert!(signaling.is_agent_online(&machine_id).await);

    assert_eq!(delete(jwt).await.unwrap().status(), 200);
    assert!(!signaling.is_agent_online(&machine_id).await);
    wait_for_close(agent).await;
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn an_agent_whose_token_changed_elsewhere_is_closed_at_the_next_ping(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let mut state = build_state(pool.clone(), "http://unused".into());
    Arc::get_mut(&mut state).unwrap().signaling =
        SignalingState::new().with_keepalive(Duration::from_millis(200));
    let srv = spawn(state).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    let agent = connect_agent(&srv, &token).await;
    wait_for_online(&pool, 1).await;

    // Another server instance rotated the token, and an agent with the new one
    // is already connected there and in use.
    sqlx::query("UPDATE machines SET registration_token_hash = 'other'")
        .execute(&pool)
        .await
        .unwrap();
    let session = insert_old_session(&pool, user, &machine_id, "active").await;
    wait_for_close(agent).await;

    let (online, status): (bool, String) = sqlx::query_as(
        "SELECT m.online, s.status FROM sessions s JOIN machines m ON m.id = s.machine_id
         WHERE s.id = $1",
    )
    .bind(session)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(online, "the new agent must stay online");
    assert_eq!(status, "active", "its session must stay open");
    pool.close().await;
}

#[sqlx::test]
async fn a_rotation_that_cannot_end_sessions_changes_nothing(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let state = build_state(pool.clone(), "http://unused".into());
    let signaling = state.signaling.clone();
    let srv = spawn(state).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    let agent = connect_agent(&srv, &token).await;
    wait_for_registration(&signaling, &machine_id).await;
    insert_old_session(&pool, user, &machine_id, "active").await;
    break_updates(&pool, "sessions").await;

    let rotate = || {
        srv.http
            .post(srv.url(&format!("/api/machines/{machine_id}/rotate-token")))
            .bearer_auth(&jwt)
            .send()
    };
    assert_eq!(rotate().await.unwrap().status(), 500);
    assert!(signaling.is_agent_online(&machine_id).await);
    let revoked: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM machine_tokens WHERE revoked_at IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(revoked, 0, "the old token must keep working");

    sqlx::raw_sql("DROP TRIGGER broken ON sessions")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(rotate().await.unwrap().status(), 200);
    wait_for_close(agent).await;
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn an_agent_that_cannot_be_marked_online_is_refused(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let state = build_state(pool.clone(), "http://unused".into());
    let signaling = state.signaling.clone();
    let srv = spawn(state).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    break_updates(&pool, "machines").await;

    wait_for_close(connect_agent(&srv, &token).await).await;
    assert!(!signaling.is_agent_online(&machine_id).await);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn a_rotation_waits_for_a_replaced_connection_too(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let state = build_state(pool.clone(), "http://unused".into());
    let signaling = state.signaling.clone();
    let srv = spawn(state).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;

    // The first agent does not read, so the server gets stuck sending to it.
    let mut first = connect_agent(&srv, &token).await;
    wait_for_registration(&signaling, &machine_id).await;
    const QUEUED: usize = 10;
    for _ in 0..QUEUED {
        let offer = SignalingMessage::SignalingOffer {
            session_id: String::new(),
            offer: "x".repeat(4 << 20),
        };
        assert!(signaling.notify_agent(&machine_id, offer).await);
    }
    let mut second = connect_agent(&srv, &token).await;
    // It has taken over once a message arrives there.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            signaling
                .notify_agent(&machine_id, SignalingMessage::Heartbeat)
                .await;
            let next = tokio::time::timeout(Duration::from_millis(100), second.next()).await;
            if matches!(next, Ok(Some(Ok(Message::Text(_))))) {
                break;
            }
        }
    })
    .await
    .expect("the second connection should take over");

    let rotation = tokio::spawn(
        srv.http
            .post(srv.url(&format!("/api/machines/{machine_id}/rotate-token")))
            .bearer_auth(&jwt)
            .send(),
    );
    wait_for_close(second).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !rotation.is_finished(),
        "the first connection is still open"
    );

    let mut received = 0;
    while let Ok(Some(Ok(message))) =
        tokio::time::timeout(Duration::from_secs(5), first.next()).await
    {
        received += usize::from(message.is_text());
    }
    assert!(received < QUEUED, "queued messages must not be sent");
    assert_eq!(rotation.await.unwrap().unwrap().status(), 200);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn a_token_cannot_change_halfway_through_cleanup(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let state = build_state(pool.clone(), "http://unused".into());
    let signaling = state.signaling.clone();
    let srv = spawn(state).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    let agent = connect_agent(&srv, &token).await;
    wait_for_registration(&signaling, &machine_id).await;
    insert_old_session(&pool, user, &machine_id, "active").await;

    // Hold up the cleanup at the point where it ends the session.
    let mut session_lock = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions FOR UPDATE")
        .execute(&mut *session_lock)
        .await
        .unwrap();
    drop(agent);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cleanup should wait for the session");

    let rotation = sqlx::query("SELECT id FROM machines FOR UPDATE NOWAIT")
        .execute(&pool)
        .await;
    assert!(rotation.is_err(), "a rotation has to wait for the cleanup");
    session_lock.rollback().await.unwrap();
    wait_for_disconnects(&pool).await;
}

/// Insert a session that started two hours ago and return its id.
async fn insert_old_session(pool: &PgPool, user: Uuid, machine_id: &str, status: &str) -> Uuid {
    sqlx::query_scalar(
        r#"
        INSERT INTO sessions (user_id, machine_id, started_at, status)
        VALUES ($1, $2, NOW() - INTERVAL '2 hours', $3)
        RETURNING id
        "#,
    )
    .bind(user)
    .bind(Uuid::parse_str(machine_id).unwrap())
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Wait for a session to end and return its length in whole hours.
async fn ended_session_hours(pool: &PgPool, id: Uuid) -> i32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let hours: Option<i32> = sqlx::query_scalar(
                r#"
                SELECT ROUND(EXTRACT(EPOCH FROM ended_at - started_at) / 3600)::INT
                FROM sessions WHERE id = $1 AND status = 'ended'
                "#,
            )
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(hours) = hours {
                return hours;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("session should end")
}

#[sqlx::test]
async fn client_disconnect_gives_an_unanswered_session_no_length(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, _) = register_machine(&srv, &jwt, "Box").await;
    let unanswered = insert_old_session(&pool, user, &machine_id, "pending").await;
    let answered = insert_old_session(&pool, user, &machine_id, "active").await;

    let (mut client, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/client?token={jwt}")))
            .await
            .unwrap();
    for id in [unanswered, answered] {
        let request = SignalingMessage::ConnectRequest {
            session_id: id.to_string(),
            client_id: String::new(),
            offer: "OFFER_SDP".to_string(),
        };
        client
            .send(Message::Text(serde_json::to_string(&request).unwrap()))
            .await
            .unwrap();
    }
    client.close(None).await.unwrap();

    assert_eq!(ended_session_hours(&pool, unanswered).await, 0);
    assert_eq!(ended_session_hours(&pool, answered).await, 2);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn agent_disconnect_gives_an_unanswered_session_no_length(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    let unanswered = insert_old_session(&pool, user, &machine_id, "pending").await;
    let answered = insert_old_session(&pool, user, &machine_id, "active").await;

    let (mut agent, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={token}")))
            .await
            .unwrap();
    agent.close(None).await.unwrap();

    assert_eq!(ended_session_hours(&pool, unanswered).await, 0);
    assert_eq!(ended_session_hours(&pool, answered).await, 2);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn agent_reconnecting_during_teardown_stays_online(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;
    let (machine_id, token) = register_machine(&srv, &jwt, "Box").await;
    let agent_url = srv.ws_url(&format!("/agent?token={token}"));
    // Hold up the old socket's "offline" write so the new one arrives first.
    sqlx::raw_sql(
        r#"
        CREATE FUNCTION slow_offline() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF current_query() LIKE '%online = false%' THEN
                PERFORM pg_sleep(1);
            END IF;
            RETURN NULL;
        END $$;
        CREATE TRIGGER slow_offline BEFORE UPDATE ON machines
            FOR EACH STATEMENT EXECUTE FUNCTION slow_offline();
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let connect_status = || async {
        srv.http
            .post(srv.url(&format!("/api/machines/{machine_id}/connect")))
            .bearer_auth(&jwt)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    let wait_for = |status: u16| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while connect_status().await != status {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("connect never returned {status}"));
    };

    let (old, _) = tokio_tungstenite::connect_async(&agent_url).await.unwrap();
    wait_for(200).await;
    drop(old);
    wait_for(400).await;
    let (new, _) = tokio_tungstenite::connect_async(&agent_url).await.unwrap();
    wait_for(200).await;

    // Longer than the delayed write, so both sockets are done writing.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let online: bool = sqlx::query_scalar("SELECT online FROM machines")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(online, "a connected agent must not be shown as offline");
    drop(new);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn startup_closes_connections_left_by_a_previous_run(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let machine: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO machines (user_id, name, hostname, platform, registration_token_hash, online)
        VALUES ($1, 'Box', 'box', 'macos', 'hash', true)
        RETURNING id
        "#,
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    for (status, ended) in [("active", false), ("pending", false), ("ended", true)] {
        sqlx::query(
            r#"
            INSERT INTO sessions (user_id, machine_id, started_at, ended_at, status)
            VALUES ($1, $2, NOW() - INTERVAL '2 hours',
                    CASE WHEN $4 THEN NOW() - INTERVAL '1 hour' END, $3)
            "#,
        )
        .bind(user)
        .bind(machine)
        .bind(status)
        .bind(ended)
        .execute(&pool)
        .await
        .unwrap();
    }

    let db = Database::from_pool(pool.clone());
    SignalingState::new()
        .clear_stale_connections(&db)
        .await
        .unwrap();

    let online: bool = sqlx::query_scalar("SELECT online FROM machines WHERE id = $1")
        .bind(machine)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!online);
    // Never connected: 0. Ended earlier: untouched at 1 h. Cut off just now: 2 h.
    let hours: Vec<i32> = sqlx::query_scalar(
        r#"
        SELECT ROUND(EXTRACT(EPOCH FROM ended_at - started_at) / 3600)::INT AS hours
        FROM sessions WHERE status = 'ended' ORDER BY hours
        "#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(hours, [0, 1, 2]);
}

#[sqlx::test]
async fn silent_agents_go_offline_and_responsive_ones_stay(pool: PgPool) {
    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    let jwt = jwt_for(user, "owner@example.com");
    let mut state = build_state(pool.clone(), "http://unused".into());
    Arc::get_mut(&mut state).unwrap().signaling =
        SignalingState::new().with_keepalive(Duration::from_millis(200));
    let srv = spawn(state).await;
    let (_, silent_token) = register_machine(&srv, &jwt, "Silent").await;
    let (_, live_token) = register_machine(&srv, &jwt, "Live").await;

    // Tungstenite answers pings only while the socket is being read, so an
    // unread socket stands in for a peer that vanished without closing.
    let (silent, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={silent_token}")))
            .await
            .unwrap();
    let (mut live, _) =
        tokio_tungstenite::connect_async(srv.ws_url(&format!("/agent?token={live_token}")))
            .await
            .unwrap();
    let reader = tokio::spawn(async move { while let Some(Ok(_)) = live.next().await {} });

    let online = || async {
        sqlx::query_scalar::<_, String>("SELECT name FROM machines WHERE online ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while online().await != ["Live"] {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the silent agent should be marked offline");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        online().await,
        ["Live"],
        "answered pings keep an agent online"
    );

    reader.abort();
    drop(silent);
    wait_for_disconnects(&pool).await;
}

#[sqlx::test]
async fn stripe_webhook_verifies_signature_and_persists_customer(pool: PgPool) {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let user = insert_user(&pool, "workos_owner", "owner@example.com").await;
    // Default build_state uses webhook secret "whsec_test".
    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    let body = json!({
        "type": "checkout.session.completed",
        "data": { "object": {
            "mode": "subscription",
            "status": "complete",
            "payment_status": "paid",
            "client_reference_id": user.to_string(),
            "customer": "cus_test_abc",
            "subscription": "sub_test_abc"
        }}
    })
    .to_string();

    let sign = |secret: &str, ts: i64, body: &str| {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(body.as_bytes());
        format!("t={ts},v1={}", hex::encode(mac.finalize().into_bytes()))
    };

    // Use the real current time so the handler's ±300s tolerance check passes.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let header = sign("whsec_test", now, &body);
    let resp = srv
        .http
        .post(srv.url("/webhooks/stripe"))
        .header("Stripe-Signature", header)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "valid signature should be accepted");

    let customer: Option<String> =
        sqlx::query_scalar("SELECT stripe_customer_id FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(customer.as_deref(), Some("cus_test_abc"));

    // Wrong signature → 400.
    let bad = sign("whsec_wrong", now, &body);
    let resp = srv
        .http
        .post(srv.url("/webhooks/stripe"))
        .header("Stripe-Signature", bad)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "forged signature must be rejected");
}

#[sqlx::test]
async fn stripe_webhook_rechecks_org_admin_before_team_upgrade(pool: PgPool) {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let admin = insert_user(&pool, "workos_admin", "admin@example.com").await;
    let member = insert_user(&pool, "workos_member", "member@example.com").await;
    let org: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO organizations (workos_org_id, name, slug)
        VALUES ('org_acme', 'Acme Corp', 'acme')
        RETURNING id
        "#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO organization_members (organization_id, user_id, role)
        VALUES ($1, $2, 'admin'), ($1, $3, 'member')
        "#,
    )
    .bind(org)
    .bind(admin)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();

    let srv = spawn(build_state(pool.clone(), "http://unused".into())).await;

    let sign = |body: &str| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let mut mac = Hmac::<Sha256>::new_from_slice(b"whsec_test").unwrap();
        mac.update(now.to_string().as_bytes());
        mac.update(b".");
        mac.update(body.as_bytes());
        format!("t={now},v1={}", hex::encode(mac.finalize().into_bytes()))
    };

    let forged_org_body = json!({
        "type": "checkout.session.completed",
        "data": { "object": {
            "mode": "subscription",
            "status": "complete",
            "payment_status": "paid",
            "client_reference_id": member.to_string(),
            "customer": "cus_member",
            "subscription": "sub_member",
            "metadata": { "organization_id": org.to_string() }
        }}
    })
    .to_string();
    let resp = srv
        .http
        .post(srv.url("/webhooks/stripe"))
        .header("Stripe-Signature", sign(&forged_org_body))
        .body(forged_org_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let org_plan: String = sqlx::query_scalar("SELECT plan FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(org_plan, "free");

    let admin_body = json!({
        "type": "checkout.session.completed",
        "data": { "object": {
            "mode": "subscription",
            "status": "complete",
            "payment_status": "paid",
            "client_reference_id": admin.to_string(),
            "customer": "cus_admin",
            "subscription": "sub_admin",
            "metadata": { "organization_id": org.to_string() }
        }}
    })
    .to_string();
    let resp = srv
        .http
        .post(srv.url("/webhooks/stripe"))
        .header("Stripe-Signature", sign(&admin_body))
        .body(admin_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let (org_plan, subscription_id): (String, Option<String>) =
        sqlx::query_as("SELECT plan, stripe_subscription_id FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(org_plan, "team");
    assert_eq!(subscription_id.as_deref(), Some("sub_admin"));
}

#[sqlx::test]
async fn agent_with_invalid_token_is_rejected(pool: PgPool) {
    let srv = spawn(build_state(pool, "http://unused".into())).await;
    let result =
        tokio_tungstenite::connect_async(srv.ws_url("/agent?token=bogus-registration-token")).await;
    assert!(
        result.is_err(),
        "agent websocket with an unknown token must be rejected"
    );
}
