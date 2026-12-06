//! Helpers for the tests that go through the real router (auth_tests, workflow_tests).

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

use crate::{api, auth, db};

pub const PW: &str = "test-password-1";

/// Demo users (sql/demo.sql): sign-in email.
pub const ADMIN: &str = "admin@example.com";
pub const USER: &str = "user@example.com";
pub const CRM: &str = "crm@example.com";
pub const MANAGER: &str = "manager@example.com";
pub const EXECUTIVE: &str = "executive@example.com";
pub const ROLES: &[(&str, &str)] =
    &[(ADMIN, "admin"), (USER, "user"), (CRM, "crm"), (MANAGER, "account_manager"), (EXECUTIVE, "executive")];
/// "تجريبي" percent-encoded for a URL (matches the demo entities).
pub const SEARCH_DEMO: &str = "%D8%AA%D8%AC%D8%B1%D9%8A%D8%A8%D9%8A";

pub struct T {
    pub app: Router,
    pub db: db::Db,
}

/// A fresh in-memory database with the demo data; demo users 1-5 get the password PW (already changed).
pub fn setup() -> T {
    let conn = db::open(":memory:", true).unwrap();
    let db: db::Db = Arc::new(Mutex::new(conn));
    {
        let c = db::lock(&db);
        let hash = auth::hash_password(PW).unwrap();
        for id in 1..=5 {
            auth::store_password(&c, id, &hash, false, None).unwrap();
        }
    }
    T { app: api::app(db.clone(), "static"), db }
}

pub async fn call(t: &T, method: &str, uri: &str, cookie: Option<&str>, body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
    call_with(t, method, uri, cookie, body, &[]).await
}

pub async fn call_with(
    t: &T,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<Value>,
    extra: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = t.app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

pub fn login_body(email: &str, password: &str) -> Value {
    json!({ "email": email, "password": password })
}

/// Signs in and returns the "sd_session=..." cookie pair.
pub async fn sign_in(t: &T, email: &str, password: &str) -> String {
    let (s, h, body) = call(t, "POST", "/api/auth/login", None, Some(login_body(email, password))).await;
    assert_eq!(s, StatusCode::OK, "sign-in {email}: {body}");
    let set = h.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax"), "{set}");
    set.split(';').next().unwrap().to_string()
}

pub fn location(h: &HeaderMap) -> String {
    h.get(header::LOCATION).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default()
}

/// One value from the database.
pub fn one<V: rusqlite::types::FromSql>(t: &T, sql: &str) -> V {
    db::lock(&t.db).query_row(sql, [], |r| r.get(0)).unwrap()
}
