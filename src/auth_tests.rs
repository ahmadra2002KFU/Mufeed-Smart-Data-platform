//! Sign-in and permission tests through the real router (checks A1-A10 and E1-E3 in
//! Claude Docs/plan.md). The expected permissions are written out here from section 10 of the
//! detailed document, not taken from auth::allowed, so a mistake in that table makes these tests fail.

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use crate::test_util::*;
use crate::{auth, db};

// A1 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn signed_out_gets_401_everywhere_and_pages_redirect() {
    let t = setup();
    let j = || Some(json!({}));
    let routes: &[(&str, &str, Option<Value>)] = &[
        ("GET", "/api/me", None),
        ("GET", "/api/meta", None),
        ("GET", "/api/home", None),
        ("GET", "/api/search?q=a", None),
        ("GET", "/api/sectors/1", None),
        ("GET", "/api/entities/1", None),
        ("GET", "/api/persons/1", None),
        ("PATCH", "/api/persons/1", Some(json!({ "field": "name_en", "value": "x" }))),
        ("POST", "/api/persons/1/archive", None),
        ("POST", "/api/persons/1/restore", None),
        ("POST", "/api/persons/1/memos", Some(json!({ "body": "x" }))),
        ("POST", "/api/persons/1/transfers", Some(json!({ "entity_id": 2, "job_title_id": 1 }))),
        ("GET", "/api/transfers", None),
        ("POST", "/api/transfers/1/decide", Some(json!({ "approve": true }))),
        ("GET", "/api/grid", None),
        ("POST", "/api/rows/check", Some(json!({ "rows": [] }))),
        ("POST", "/api/rows/commit", Some(json!({ "rows": [] }))),
        ("GET", "/api/entries", None),
        ("PATCH", "/api/entries/1", Some(json!({ "field": "department", "value": "x" }))),
        ("POST", "/api/entries/1/decide", Some(json!({ "approve": true }))),
        ("GET", "/api/consultants", None),
        ("POST", "/api/consultants", Some(json!({ "name": "x", "contract_ref": "x" }))),
        ("PATCH", "/api/consultants/1", Some(json!({ "field": "status", "value": "inactive" }))),
        ("POST", "/api/persons/2/consultants", Some(json!({ "consultant_id": 1 }))),
        ("POST", "/api/consultant-links/1/end", None),
        ("POST", "/api/import/parse", None),
        ("GET", "/api/template.xlsx", None),
        ("GET", "/api/export.xlsx", None),
        ("POST", "/api/sheet.xlsx", Some(json!({ "columns": ["a"] }))),
        ("POST", "/api/admin/job_titles", Some(json!({ "name": "x" }))),
        ("PATCH", "/api/admin/users/1", Some(json!({ "field": "status", "value": "disabled" }))),
        ("POST", "/api/users/1/password", None),
        ("POST", "/api/auth/password", j()),
    ];
    for (m, uri, body) in routes {
        let (s, _, _) = call(&t, m, uri, None, body.clone()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {uri}");
        // A made-up cookie is no better than none.
        let (s, _, _) = call(&t, m, uri, Some("sd_session=0123456789abcdef"), body.clone()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {uri} with a fake cookie");
    }
    for page in ["/", "/index.html", "/admin.html", "/consultants.html", "/person.html?id=1", "/GRID.HTML"] {
        let (s, h, _) = call(&t, "GET", page, None, None).await;
        assert_eq!(s, StatusCode::SEE_OTHER, "{page}");
        assert!(location(&h).starts_with("/login.html?next="), "{page} -> {}", location(&h));
    }
    let (s, h, _) = call(&t, "GET", "/person.html?id=1", None, None).await;
    assert_eq!((s, location(&h).as_str()), (StatusCode::SEE_OTHER, "/login.html?next=/person.html%3Fid%3D1"));
    // The sign-in page and its files are open.
    for open in ["/login.html", "/app.js", "/style.css", "/logo.png"] {
        let (s, _, _) = call(&t, "GET", open, None, None).await;
        assert_eq!(s, StatusCode::OK, "{open}");
    }
}

// A2 + E1 -------------------------------------------------------------------------------------

#[tokio::test]
async fn wrong_password_one_message_and_lock_after_five() {
    let t = setup();
    // Its own user, so the in-memory lock does not touch other tests.
    {
        let c = db::lock(&t.db);
        c.execute("INSERT INTO users (id, name, email, mobile, role) VALUES (50, 'قفل', 'lock@example.com', '966500000950', 'user')", [])
            .unwrap();
        auth::store_password(&c, 50, &auth::hash_password(PW).unwrap(), false, None).unwrap();
    }
    let login = |e: &str, p: &str| login_body(e, p);
    let (s1, _, wrong_pw) = call(&t, "POST", "/api/auth/login", None, Some(login("lock@example.com", "nope"))).await;
    let (s2, _, wrong_email) = call(&t, "POST", "/api/auth/login", None, Some(login("nobody@example.com", PW))).await;
    assert_eq!((s1, s2), (StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED));
    assert_eq!(wrong_pw["error"], wrong_email["error"], "same message for a wrong email and a wrong password");
    // E1: case and spaces around the email do not matter; the mobile is not a sign-in name.
    sign_in(&t, "  Lock@Example.COM ", PW).await;
    let (s, _, _) = call(&t, "POST", "/api/auth/login", None, Some(login("0500000950", PW))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "a mobile number no longer signs in");
    let (s, _, _) =
        call(&t, "POST", "/api/auth/login", None, Some(json!({ "mobile": "0500000950", "password": PW }))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "the old request shape signs nobody in");
    for _ in 0..5 {
        call(&t, "POST", "/api/auth/login", None, Some(login("lock@example.com", "nope"))).await;
    }
    let (s, _, body) = call(&t, "POST", "/api/auth/login", None, Some(login("LOCK@example.com", PW))).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "locked even with the right password: {body}");
}

// A3 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn temporary_password_must_be_changed_first() {
    let t = setup();
    let admin = sign_in(&t, ADMIN, PW).await;
    let user_before = sign_in(&t, USER, PW).await;
    let (s, _, reset) = call(&t, "POST", "/api/users/2/password", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK);
    let temp = reset["temp_password"].as_str().unwrap().to_string();
    assert_eq!(temp.len(), 12);
    // The reset ended the user's open session.
    assert_eq!(call(&t, "GET", "/api/me", Some(&user_before), None).await.0, StatusCode::UNAUTHORIZED);
    // The old password no longer works; the temporary one does, but only for the change.
    let (s, _, _) = call(&t, "POST", "/api/auth/login", None, Some(login_body(USER, PW))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let user = sign_in(&t, USER, &temp).await;
    let (s, _, me) = call(&t, "GET", "/api/me", Some(&user), None).await;
    assert_eq!((s, me["must_change"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(call(&t, "GET", "/api/search?q=a", Some(&user), None).await.0, StatusCode::FORBIDDEN);
    let (s, h, _) = call(&t, "GET", "/index.html", Some(&user), None).await;
    assert_eq!((s, location(&h).as_str()), (StatusCode::SEE_OTHER, "/login.html?change=1"));
    // Too short, same as current, wrong current: refused.
    for (current, new) in [(temp.as_str(), "short"), (temp.as_str(), temp.as_str()), ("wrong-current", "new-password-2")] {
        let (s, _, _) = call(&t, "POST", "/api/auth/password", Some(&user), Some(json!({ "current": current, "new": new }))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{current} -> {new}");
    }
    let (s, _, _) = call(&t, "POST", "/api/auth/password", Some(&user), Some(json!({ "current": temp, "new": "new-password-2" }))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(call(&t, "GET", "/api/search?q=a", Some(&user), None).await.0, StatusCode::OK);
    sign_in(&t, USER, "new-password-2").await;
}

// A4 + A5 + C1 + C4 ---------------------------------------------------------------------------

/// Section 10 of the detailed document, written out for the test.
fn expected(action: &str, role: &str) -> bool {
    match action {
        "browse" | "add_contact" | "memo" | "request_transfer" | "consultant_count" => true,
        "consultant_names" => matches!(role, "crm" | "executive" | "admin"),
        "manage_consultants" => matches!(role, "crm" | "admin"),
        "approve" | "archive" | "admin" => role == "admin",
        other => panic!("unknown action {other}"),
    }
}

#[tokio::test]
async fn each_role_gets_exactly_section_10() {
    let t = setup();
    {
        // A pending transfer to decide, and a spare user for the password reset.
        let c = db::lock(&t.db);
        c.execute("INSERT INTO transfer_requests (person_id, to_entity_id, to_job_title_id) SELECT 5, 6, id FROM job_titles LIMIT 1", [])
            .unwrap();
        c.execute("INSERT INTO users (id, name, email, role) VALUES (60, 'احتياط', 'spare@example.com', 'user')", []).unwrap();
    }
    let allowed_status = |s: StatusCode| s != StatusCode::UNAUTHORIZED && s != StatusCode::FORBIDDEN;
    for (n, (email, role)) in ROLES.iter().enumerate() {
        let cookie = sign_in(&t, email, PW).await;
        let (_, _, me) = call(&t, "GET", "/api/me", Some(&cookie), None).await;
        assert_eq!(me["role"], *role);
        // Each action: one request that needs exactly that permission.
        let actions: Vec<(&str, &str, String, Option<Value>)> = vec![
            ("browse", "GET", "/api/home".into(), None),
            ("browse", "GET", format!("/api/search?q={SEARCH_DEMO}"), None),
            ("browse", "GET", "/api/persons/1".into(), None),
            ("browse", "GET", "/api/sectors/1".into(), None),
            ("browse", "GET", "/api/entities/1".into(), None),
            ("browse", "GET", "/api/grid".into(), None),
            ("browse", "GET", "/api/meta".into(), None),
            ("browse", "GET", "/api/entries".into(), None),
            ("browse", "GET", "/api/export.xlsx".into(), None),
            ("browse", "POST", "/api/sheet.xlsx".into(), Some(json!({ "columns": ["a"], "rows": [["1"]] }))),
            ("add_contact", "POST", "/api/rows/check".into(), Some(json!({ "rows": [] }))),
            ("add_contact", "POST", "/api/rows/commit".into(), Some(json!({ "rows": [], "source": "excel" }))),
            ("add_contact", "PATCH", "/api/persons/2".into(), Some(json!({ "field": "name_en", "value": format!("Sara {role}") }))),
            ("memo", "POST", "/api/persons/2/memos".into(), Some(json!({ "body": format!("ملاحظة من {role}") }))),
            ("request_transfer", "POST", "/api/persons/3/transfers".into(), Some(json!({ "entity_id": 2, "job_title_id": 1 }))),
            ("consultant_names", "GET", "/api/consultants".into(), None),
            (
                "manage_consultants",
                "POST",
                "/api/consultants".into(),
                Some(json!({ "name": format!("مستشار {role}"), "contract_ref": format!("C-{n}") })),
            ),
            ("manage_consultants", "PATCH", "/api/consultants/2".into(), Some(json!({ "field": "contract_ref", "value": format!("TEST-002-{n}") }))),
            ("manage_consultants", "POST", "/api/persons/2/consultants".into(), Some(json!({ "consultant_id": 2 }))),
            ("manage_consultants", "POST", "/api/consultant-links/3/end".into(), None),
            ("approve", "GET", "/api/transfers".into(), None),
            ("approve", "POST", "/api/transfers/1/decide".into(), Some(json!({ "approve": false, "note": role }))),
            ("approve", "PATCH", "/api/entries/1".into(), Some(json!({ "field": "department", "value": format!("إدارة {role}") }))),
            ("approve", "POST", "/api/entries/2/decide".into(), Some(json!({ "approve": false, "note": role }))),
            ("archive", "POST", "/api/persons/4/archive".into(), None),
            ("archive", "POST", "/api/persons/4/restore".into(), None),
            ("admin", "POST", "/api/admin/job_titles".into(), Some(json!({ "name": format!("مسمى {n}") }))),
            ("admin", "PATCH", "/api/admin/sectors/2".into(), Some(json!({ "field": "sort_order", "value": 2 }))),
            ("admin", "POST", "/api/users/60/password".into(), None),
        ];
        for (action, m, uri, body) in actions {
            let (s, _, out) = call(&t, m, &uri, Some(&cookie), body).await;
            assert_eq!(allowed_status(s), expected(action, role), "{role} {action}: {m} {uri} -> {s} {out}");
        }
        // A5 + C4: the consultant count for all; names only for CRM, executive and platform admin.
        let (_, _, p) = call(&t, "GET", "/api/persons/1", Some(&cookie), None).await;
        assert_eq!(p["consultant_count"], 2, "{role}");
        let names_sent = p.to_string().contains("مستشار تجريبي");
        assert_eq!(names_sent, expected("consultant_names", role), "{role}: consultant names in the answer");
        assert_eq!(p.get("consultants").is_some(), expected("consultant_names", role), "{role}");
        // No other answer this role can read carries a consultant name (every name in the table,
        // including those made by this test).
        let names: Vec<String> = db::lock(&t.db)
            .prepare("SELECT name FROM consultants")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for uri in [
            format!("/api/search?q={SEARCH_DEMO}"),
            "/api/home".into(),
            "/api/entries".into(),
            "/api/grid".into(),
            "/api/meta".into(),
            "/api/persons/2".into(),
            "/api/persons/3".into(),
        ] {
            let (s, _, body) = call(&t, "GET", &uri, Some(&cookie), None).await;
            assert_eq!(s, StatusCode::OK, "{role} {uri}");
            if !expected("consultant_names", role) {
                let text = body.to_string();
                assert!(!names.iter().any(|n| text.contains(n.as_str())), "{role} {uri}: a consultant name was sent");
            }
        }
        let (_, _, found) = call(&t, "GET", &format!("/api/search?q={SEARCH_DEMO}"), Some(&cookie), None).await;
        assert!(!found.as_array().unwrap().is_empty(), "the search must find the demo persons");
        assert!(!found.to_string().contains("مستشار تجريبي"), "search never carries consultant names");
        // Users and their emails only for the platform admin.
        let (_, _, meta) = call(&t, "GET", "/api/meta", Some(&cookie), None).await;
        assert_eq!(meta["users"].as_array().unwrap().is_empty(), *role != "admin", "{role}");
        // The admin page is the admin's only; the consultants page for the roles that see names.
        for (page, allowed) in [("/admin.html", *role == "admin"), ("/consultants.html", expected("consultant_names", role))] {
            let (s, h, _) = call(&t, "GET", page, Some(&cookie), None).await;
            if allowed {
                assert_eq!(s, StatusCode::OK, "{role} {page}");
            } else {
                assert_eq!((s, location(&h).as_str()), (StatusCode::SEE_OTHER, "/"), "{role} {page}");
            }
        }
        assert_eq!(call(&t, "GET", "/sector.html?id=1", Some(&cookie), None).await.0, StatusCode::OK, "{role}");
    }
}

#[tokio::test]
async fn account_manager_sees_incomplete_entities_of_own_sectors() {
    let t = setup();
    let manager = sign_in(&t, MANAGER, PW).await;
    let (_, _, home) = call(&t, "GET", "/api/home", Some(&manager), None).await;
    let rows = home["my_incomplete"].as_array().unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| [1, 6].contains(&r["sector_id"].as_i64().unwrap()) && !r["vacant_titles"].is_null()));
    let (_, _, me) = call(&t, "GET", "/api/me", Some(&manager), None).await;
    assert_eq!(me["managed_sectors"], json!([1, 6]));
    // Somebody who manages no sector gets an empty list, and no count of pending transfers or entries.
    let user = sign_in(&t, USER, PW).await;
    let (_, _, home) = call(&t, "GET", "/api/home", Some(&user), None).await;
    assert_eq!(home["my_incomplete"], json!([]));
    assert_eq!((home["pending_transfers"].as_i64(), home["pending_entries"].as_i64()), (Some(0), Some(0)));
    // The platform admin gets the count of waiting entries (two in the demo data).
    let admin = sign_in(&t, ADMIN, PW).await;
    let (_, _, home) = call(&t, "GET", "/api/home", Some(&admin), None).await;
    assert_eq!(home["pending_entries"], 2);
    // Only a user with the account manager role can be put in charge of a sector.
    let set = |uid: i64| json!({ "field": "account_manager_id", "value": uid });
    assert_eq!(call(&t, "PATCH", "/api/admin/sectors/3", Some(&admin), Some(set(2))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call(&t, "PATCH", "/api/admin/sectors/3", Some(&admin), Some(set(4))).await.0, StatusCode::OK);
}

// A6 + E2 -------------------------------------------------------------------------------------

#[tokio::test]
async fn new_user_then_disabled_stops_at_once() {
    let t = setup();
    let admin = sign_in(&t, ADMIN, PW).await;
    let (s, _, created) = call(
        &t,
        "POST",
        "/api/admin/users",
        Some(&admin),
        Some(json!({ "name": "موظف جديد", "email": "New.Employee@Example.com", "role": "user" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{created}");
    let id = created["id"].as_i64().unwrap();
    let temp = created["temp_password"].as_str().unwrap();
    // Stored in lower case; the mobile is optional.
    let stored: String = one(&t, &format!("SELECT email FROM users WHERE id = {id}"));
    assert_eq!(stored, "new.employee@example.com");
    // A user needs a valid email, and two users cannot share one (in any letter case).
    for body in [
        json!({ "name": "بلا بريد", "mobile": "0500000971" }),
        json!({ "name": "بريد خاطئ", "email": "not-an-email" }),
        json!({ "name": "مكرر", "email": "NEW.employee@example.com" }),
    ] {
        assert_eq!(call(&t, "POST", "/api/admin/users", Some(&admin), Some(body.clone())).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
    // The email can be changed from the admin page, never to an empty or a taken one.
    let patch = |v: &str| json!({ "field": "email", "value": v });
    assert_eq!(call(&t, "PATCH", &format!("/api/admin/users/{id}"), Some(&admin), Some(patch(""))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call(&t, "PATCH", &format!("/api/admin/users/{id}"), Some(&admin), Some(patch(USER))).await.0, StatusCode::BAD_REQUEST);
    let user = sign_in(&t, "new.employee@example.com", temp).await;
    call(&t, "POST", "/api/auth/password", Some(&user), Some(json!({ "current": temp, "new": "employee-pass-1" }))).await;
    assert_eq!(call(&t, "GET", "/api/home", Some(&user), None).await.0, StatusCode::OK);
    let (s, _, _) = call(
        &t,
        "PATCH",
        &format!("/api/admin/users/{id}"),
        Some(&admin),
        Some(json!({ "field": "status", "value": "disabled" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(call(&t, "GET", "/api/home", Some(&user), None).await.0, StatusCode::UNAUTHORIZED);
    let (s, _, _) =
        call(&t, "POST", "/api/auth/login", None, Some(login_body("new.employee@example.com", "employee-pass-1"))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // A user without an email (an older database) cannot be given a password.
    db::lock(&t.db).execute("INSERT INTO users (id, name, role) VALUES (70, 'بلا بريد', 'user')", []).unwrap();
    assert_eq!(call(&t, "POST", "/api/users/70/password", Some(&admin), None).await.0, StatusCode::BAD_REQUEST);
}

// A7 + A8 -------------------------------------------------------------------------------------

#[tokio::test]
async fn log_actor_is_the_session_user_and_no_secret_leaks() {
    let t = setup();
    let user = sign_in(&t, USER, PW).await;
    let (s, _, _) =
        call_with(&t, "POST", "/api/persons/1/memos", Some(&user), Some(json!({ "body": "من المستخدم" })), &[("x-user-id", "1")])
            .await;
    assert_eq!(s, StatusCode::OK);
    let actor: i64 = one(&t, "SELECT actor_id FROM change_log WHERE table_name = 'memos' ORDER BY id DESC LIMIT 1");
    assert_eq!(actor, 2, "the X-User-Id header must not change who is logged");

    let admin = sign_in(&t, ADMIN, PW).await;
    call(&t, "POST", "/api/users/2/password", Some(&admin), None).await;
    let leaks: i64 = one(
        &t,
        "SELECT count(*) FROM change_log WHERE before LIKE '%argon2%' OR after LIKE '%argon2%'
            OR before LIKE '%password_hash%' OR after LIKE '%password_hash%' OR table_name = 'sessions'",
    );
    assert_eq!(leaks, 0);
    // The reset itself is in the log, with who did it.
    let (by, after): (i64, String) = db::lock(&t.db)
        .query_row(
            "SELECT actor_id, after FROM change_log WHERE table_name = 'user_credentials' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(by, 1);
    assert!(after.contains("\"must_change\":1"), "{after}");
    for uri in ["/api/meta", "/api/me", "/api/home", "/api/persons/1", "/api/entries"] {
        let (_, _, body) = call(&t, "GET", uri, Some(&admin), None).await;
        let text = body.to_string();
        assert!(!text.contains("argon2") && !text.contains("password_hash") && !text.contains("token"), "{uri}");
    }
}

// A9 + A10 ------------------------------------------------------------------------------------

#[tokio::test]
async fn last_admin_stays_and_sign_out_ends_the_session() {
    let t = setup();
    let admin = sign_in(&t, ADMIN, PW).await;
    for (field, value) in [("role", "user"), ("status", "disabled")] {
        let (s, _, out) =
            call(&t, "PATCH", "/api/admin/users/1", Some(&admin), Some(json!({ "field": field, "value": value }))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{field}: {out}");
    }
    // With a second admin, the first can step down.
    call(&t, "PATCH", "/api/admin/users/3", Some(&admin), Some(json!({ "field": "role", "value": "admin" }))).await;
    let (s, _, _) = call(&t, "PATCH", "/api/admin/users/1", Some(&admin), Some(json!({ "field": "role", "value": "user" }))).await;
    assert_eq!(s, StatusCode::OK);
    // Role changes apply at once: the former admin is refused admin work in the same session.
    assert_eq!(call(&t, "GET", "/api/transfers", Some(&admin), None).await.0, StatusCode::FORBIDDEN);

    let (s, h, _) = call(&t, "POST", "/api/auth/logout", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get(header::SET_COOKIE).unwrap().to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(call(&t, "GET", "/api/me", Some(&admin), None).await.0, StatusCode::UNAUTHORIZED);
}

// ---- start-up and helpers ---------------------------------------------------------------------

#[test]
fn bootstrap_admin_creates_or_promotes() {
    let mut c = db::open(":memory:", false).unwrap();
    assert!(!auth::admin_can_sign_in(&c).unwrap());
    let (name, temp) = auth::bootstrap_admin(&mut c, "Head@Mufeed.example").unwrap();
    assert_eq!(name, "مدير المنصة");
    assert!(auth::admin_can_sign_in(&c).unwrap());
    let (role, hash, must): (String, String, i64) = c
        .query_row(
            "SELECT u.role, k.password_hash, k.must_change FROM users u JOIN user_credentials k ON k.user_id = u.id
             WHERE u.email = 'head@mufeed.example'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((role.as_str(), must), ("admin", 1));
    assert!(auth::verify_password(&temp, &hash) && !auth::verify_password("other", &hash));
    // Run again for the same email (any case): same user, new password.
    let (_, temp2) = auth::bootstrap_admin(&mut c, " HEAD@mufeed.example").unwrap();
    assert_ne!(temp, temp2);
    let users: i64 = c.query_row("SELECT count(*) FROM users", [], |r| r.get(0)).unwrap();
    assert_eq!(users, 1);
    assert!(auth::bootstrap_admin(&mut c, "0555000111").is_err(), "a mobile is not an email");
    // An existing user (found by email) is promoted, not duplicated.
    c.execute("INSERT INTO users (name, email, role) VALUES ('موظف', 'staff@mufeed.example', 'user')", []).unwrap();
    let (name, _) = auth::bootstrap_admin(&mut c, "staff@mufeed.example").unwrap();
    assert_eq!(name, "موظف");
    let role: String = c.query_row("SELECT role FROM users WHERE email = 'staff@mufeed.example'", [], |r| r.get(0)).unwrap();
    assert_eq!(role, "admin");
}

#[test]
fn demo_users_get_one_temporary_password_each() {
    let mut c = db::open(":memory:", true).unwrap();
    let list = auth::demo_sign_ins(&mut c).unwrap();
    assert_eq!(list.len(), 5);
    assert!(list.iter().all(|(email, _, _, temp)| email.ends_with("@example.com") && temp.len() == 12));
    // Only users without a password: running again gives nothing new.
    assert!(auth::demo_sign_ins(&mut c).unwrap().is_empty());
}

/// --set-password all: every active user with an email can sign in with it, no change is asked,
/// old sessions end and the old password stops working.
#[tokio::test]
async fn operator_sets_a_kept_password_for_all() {
    let t = setup();
    let old = sign_in(&t, USER, PW).await;
    let emails = auth::set_password(&mut db::lock(&t.db), "all", "short1").unwrap();
    let mut expected: Vec<String> = ROLES.iter().map(|(e, _)| e.to_string()).collect();
    let mut got = emails.clone();
    expected.sort();
    got.sort();
    assert_eq!(got, expected);
    assert_eq!(call(&t, "GET", "/api/me", Some(&old), None).await.0, StatusCode::UNAUTHORIZED, "old session ended");
    for (email, _) in ROLES {
        let hash: String = db::lock(&t.db)
            .query_row(
                "SELECT k.password_hash FROM user_credentials k JOIN users u ON u.id = k.user_id WHERE u.email = ?1",
                [email],
                |r| r.get(0),
            )
            .unwrap();
        assert!(auth::verify_password("short1", &hash) && !auth::verify_password(PW, &hash), "{email}");
        let cookie = sign_in(&t, email, "short1").await;
        let (s, _, me) = call(&t, "GET", "/api/me", Some(&cookie), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(me["must_change"], json!(false), "{email}: no change asked");
    }
    // Same password, but each user has an own hash (own salt).
    let distinct: i64 = one(&t, "SELECT count(DISTINCT password_hash) FROM user_credentials");
    assert_eq!(distinct, 5);
}

/// --set-password <email>: one user only; bad targets and passwords change nothing; logged as setup.
#[test]
fn operator_sets_a_password_for_one_user() {
    let mut c = db::open(":memory:", true).unwrap();
    let count = |c: &rusqlite::Connection| -> i64 {
        c.query_row("SELECT count(*) FROM user_credentials", [], |r| r.get(0)).unwrap()
    };
    assert_eq!(auth::set_password(&mut c, " Crm@Example.com", "short1").unwrap(), vec!["crm@example.com".to_string()]);
    assert_eq!(count(&c), 1, "only that user");
    let (must, source): (i64, String) = c
        .query_row(
            "SELECT k.must_change, l.source FROM user_credentials k
             JOIN change_log l ON l.table_name = 'user_credentials' AND l.row_id = k.rowid",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((must, source.as_str()), (0, "setup"));
    let log: String = c.query_row("SELECT after FROM change_log WHERE table_name = 'user_credentials'", [], |r| r.get(0)).unwrap();
    assert!(!log.contains("argon2") && !log.contains("short1"), "the hash and password are never logged: {log}");

    assert!(auth::set_password(&mut c, "nobody@example.com", "short1").is_err(), "unknown email");
    assert!(auth::set_password(&mut c, "0555000111", "short1").is_err(), "a mobile is not an email");
    assert!(auth::set_password(&mut c, "", "short1").is_err(), "no target");
    assert!(auth::set_password(&mut c, "user@example.com", "").is_err(), "empty password");
    assert!(auth::set_password(&mut c, "user@example.com", &"x".repeat(129)).is_err(), "too long");
    c.execute("UPDATE users SET status = 'disabled' WHERE email = 'manager@example.com'", []).unwrap();
    assert!(auth::set_password(&mut c, "manager@example.com", "short1").is_err(), "disabled account");
    assert_eq!(count(&c), 1, "refused calls change nothing");
    // `all` skips the disabled account.
    let all = auth::set_password(&mut c, "all", "short1").unwrap();
    assert_eq!(all.len(), 4);
    assert!(!all.contains(&"manager@example.com".to_string()));
}

/// E3: a database made before users.email existed opens, gets the column, and keeps its rows.
#[test]
fn older_database_gets_the_email_column() {
    let path = std::env::temp_dir().join(format!("smart-directory-old-{}-{:?}.db", std::process::id(), std::thread::current().id()));
    let path_text = path.to_string_lossy().to_string();
    let cleanup = || {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{path_text}{suffix}"));
        }
    };
    cleanup();
    {
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE users (
                id INTEGER PRIMARY KEY, name TEXT NOT NULL, mobile TEXT,
                role TEXT NOT NULL DEFAULT 'user', sector_id INTEGER,
                status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL DEFAULT (datetime('now')));
             INSERT INTO users (id, name, mobile, role) VALUES (1, 'مستخدم قديم', '966500000999', 'admin');",
        )
        .unwrap();
    }
    let mut c = db::open(&path_text, false).unwrap();
    let (name, email): (String, Option<String>) =
        c.query_row("SELECT name, email FROM users WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((name.as_str(), email), ("مستخدم قديم", None));
    // Nobody can sign in yet; --admin with an email fixes that, and the new column is logged.
    assert!(!auth::admin_can_sign_in(&c).unwrap());
    auth::bootstrap_admin(&mut c, "old.admin@example.com").unwrap();
    assert!(auth::admin_can_sign_in(&c).unwrap());
    let logged: i64 =
        c.query_row("SELECT count(*) FROM change_log WHERE table_name = 'users' AND after LIKE '%old.admin@example.com%'", [], |r| r.get(0))
            .unwrap();
    assert_eq!(logged, 1);
    drop(c);
    // Opening again changes nothing.
    db::open(&path_text, false).unwrap();
    cleanup();
}

#[test]
fn temporary_passwords_are_random_and_readable() {
    let a = auth::temp_password().unwrap();
    let b = auth::temp_password().unwrap();
    assert_ne!(a, b);
    assert_eq!(a.len(), 12);
    assert!(a.chars().all(|ch| ch.is_ascii_alphanumeric() && !"Il0O1o".contains(ch)), "{a}");
}

#[test]
fn unknown_role_has_no_permission() {
    assert!(auth::Perm::ALL.iter().all(|p| !auth::allowed("guest", *p)));
    assert!(auth::Perm::ALL.iter().all(|p| auth::allowed("admin", *p)));
}
