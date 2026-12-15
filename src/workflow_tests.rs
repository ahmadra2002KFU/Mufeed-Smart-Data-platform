//! Consultants (checks C2-C4) and the review queue for Excel entries (checks R1-R6) in
//! Claude Docs/plan.md, through the real router.

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::test_util::*;

fn row(key: &str, name: &str, sector: &str, entity: &str, title: &str, mobile: &str, email: &str) -> Value {
    json!({ "key": key, "name_ar": name, "sector": sector, "entity": entity, "title": title, "mobile": mobile, "email": email })
}

fn statuses(out: &Value) -> Vec<String> {
    out.as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap().to_string()).collect()
}

async fn search_names(t: &T, cookie: &str, q: &str) -> String {
    let (s, _, found) = call(t, "GET", &format!("/api/search?q={q}"), Some(cookie), None).await;
    assert_eq!(s, StatusCode::OK);
    found.to_string()
}

// C2 + C3 + C4 --------------------------------------------------------------------------------

#[tokio::test]
async fn consultants_are_managed_by_crm_and_admin_and_links_are_kept() {
    let t = setup();
    let crm = sign_in(&t, CRM, PW).await;
    let executive = sign_in(&t, EXECUTIVE, PW).await;
    let user = sign_in(&t, USER, PW).await;

    // C2: a consultant needs a name and a contract reference (business rule 5).
    for body in [json!({ "name": "بلا عقد" }), json!({ "contract_ref": "C-1" }), json!({ "name": " ", "contract_ref": "C-1" })] {
        assert_eq!(call(&t, "POST", "/api/consultants", Some(&crm), Some(body.clone())).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
    let (s, _, made) =
        call(&t, "POST", "/api/consultants", Some(&crm), Some(json!({ "name": "مستشار جديد", "contract_ref": "C-100" }))).await;
    assert_eq!(s, StatusCode::OK, "{made}");
    let k = made["id"].as_i64().unwrap();
    // The executive reads, never writes; a user reads nothing.
    let (s, _, list) = call(&t, "GET", "/api/consultants", Some(&executive), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(list.to_string().contains("مستشار جديد"));
    assert_eq!(
        call(&t, "POST", "/api/consultants", Some(&executive), Some(json!({ "name": "x", "contract_ref": "x" }))).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(call(&t, "GET", "/api/consultants", Some(&user), None).await.0, StatusCode::FORBIDDEN);
    // Bad field or status values are refused.
    for body in [json!({ "field": "status", "value": "gone" }), json!({ "field": "created_at", "value": "x" }), json!({ "field": "contract_ref", "value": "" })] {
        assert_eq!(call(&t, "PATCH", &format!("/api/consultants/{k}"), Some(&crm), Some(body.clone())).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
    // C2: a contract reference belongs to one consultant (assumption 18), also when typed with
    // other case, spaces or punctuation, on add and on edit. A shared name alone is allowed.
    let consultants_before: i64 = one(&t, "SELECT count(*) FROM consultants");
    for contract in ["C-100", " c 100 ", "TEST-001"] {
        let (s, _, out) =
            call(&t, "POST", "/api/consultants", Some(&crm), Some(json!({ "name": "مستشار مكرر", "contract_ref": contract }))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{contract}: {out}");
        assert!(out["error"].as_str().unwrap_or_default().contains("مسجّل مسبقًا"), "{out}");
    }
    assert_eq!(one::<i64>(&t, "SELECT count(*) FROM consultants"), consultants_before, "nothing was added");
    let taken = json!({ "field": "contract_ref", "value": "test 001" });
    assert_eq!(call(&t, "PATCH", &format!("/api/consultants/{k}"), Some(&crm), Some(taken)).await.0, StatusCode::BAD_REQUEST);
    let own = json!({ "field": "contract_ref", "value": "C-100" });
    assert_eq!(call(&t, "PATCH", &format!("/api/consultants/{k}"), Some(&crm), Some(own)).await.0, StatusCode::OK, "keeping its own reference");
    let same_name = json!({ "name": "مستشار جديد", "contract_ref": "C-101" });
    assert_eq!(call(&t, "POST", "/api/consultants", Some(&crm), Some(same_name)).await.0, StatusCode::OK, "same name, other contract");

    // C3: link from the person page; the same open link twice and an inactive consultant are refused.
    let link = |id: i64| json!({ "consultant_id": id });
    assert_eq!(call(&t, "POST", "/api/persons/2/consultants", Some(&crm), Some(link(k))).await.0, StatusCode::OK);
    assert_eq!(call(&t, "POST", "/api/persons/2/consultants", Some(&crm), Some(link(k))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call(&t, "POST", "/api/persons/2/consultants", Some(&crm), Some(link(3))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call(&t, "POST", "/api/persons/2/consultants", Some(&executive), Some(link(1))).await.0, StatusCode::FORBIDDEN);
    let (_, _, p) = call(&t, "GET", "/api/persons/2", Some(&user), None).await;
    assert_eq!(p["consultant_count"], 1);
    assert!(p.get("consultants").is_none() && !p.to_string().contains("مستشار جديد"));
    let (_, _, p) = call(&t, "GET", "/api/persons/2", Some(&crm), None).await;
    let shown = &p["consultants"][0];
    assert_eq!((shown["name"].as_str(), shown["linked_by"].as_str()), (Some("مستشار جديد"), Some("فريق CRM (تجريبي)")));
    // The link is in the person's log for CRM, not for the user.
    assert!(p["log"].to_string().contains("consultant_links"));
    let (_, _, p_user) = call(&t, "GET", "/api/persons/2", Some(&user), None).await;
    assert!(!p_user["log"].to_string().contains("consultant_links"));

    // C4: a consultant set inactive (contract ended) stops counting; the link itself stays.
    let inactive = json!({ "field": "status", "value": "inactive" });
    assert_eq!(call(&t, "PATCH", &format!("/api/consultants/{k}"), Some(&crm), Some(inactive)).await.0, StatusCode::OK);
    let (_, _, p) = call(&t, "GET", "/api/persons/2", Some(&user), None).await;
    assert_eq!(p["consultant_count"], 0);
    let (_, _, p) = call(&t, "GET", "/api/persons/2", Some(&crm), None).await;
    assert_eq!(p["consultants"][0]["status"], "inactive", "still shown, marked inactive");

    // C3: ending a link keeps the row; ending it again is refused. Logged as CRM's work.
    let link_id = p["consultants"][0]["link_id"].as_i64().unwrap();
    let rows_before: i64 = one(&t, "SELECT count(*) FROM consultant_links");
    assert_eq!(call(&t, "POST", &format!("/api/consultant-links/{link_id}/end"), Some(&crm), None).await.0, StatusCode::OK);
    assert_eq!(call(&t, "POST", &format!("/api/consultant-links/{link_id}/end"), Some(&crm), None).await.0, StatusCode::BAD_REQUEST);
    let rows_after: i64 = one(&t, "SELECT count(*) FROM consultant_links");
    let ended: Option<String> = one(&t, &format!("SELECT unlinked_at FROM consultant_links WHERE id = {link_id}"));
    assert_eq!(rows_before, rows_after);
    assert!(ended.is_some());
    let (actor, source): (i64, String) = crate::db::lock(&t.db)
        .query_row(
            &format!("SELECT actor_id, source FROM change_log WHERE table_name = 'consultant_links' AND row_id = {link_id} ORDER BY id DESC LIMIT 1"),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((actor, source.as_str()), (3, "consultants"));
    // After ending, the same pair can be linked again (once the consultant is active again).
    call(&t, "PATCH", &format!("/api/consultants/{k}"), Some(&crm), Some(json!({ "field": "status", "value": "active" }))).await;
    assert_eq!(call(&t, "POST", "/api/persons/2/consultants", Some(&crm), Some(link(k))).await.0, StatusCode::OK);
    // The consultants page shows the open links with the person's entity.
    let (_, _, list) = call(&t, "GET", "/api/consultants", Some(&crm), None).await;
    let open: Vec<&Value> = list["links"].as_array().unwrap().iter().filter(|l| l["consultant_id"] == k).collect();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["entity"], "وزارة تجريبية للخدمات");
}

// C5: the consultants of an entity -------------------------------------------------------------

async fn entity_view(t: &T, cookie: &str, id: i64) -> Value {
    let (s, _, out) = call(t, "GET", &format!("/api/entities/{id}"), Some(cookie), None).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    out
}

/// (consultant, person) of every row of an entity's consultants, in the server's order.
fn linked(view: &Value) -> Vec<(String, String)> {
    let rows = view["consultants"].as_array().expect("the role sees consultant names");
    rows.iter().map(|r| (r["name"].as_str().unwrap().to_string(), r["person"].as_str().unwrap().to_string())).collect()
}

#[tokio::test]
async fn an_entity_shows_the_consultants_of_its_people_to_the_allowed_roles_only() {
    let t = setup();
    let admin = sign_in(&t, ADMIN, PW).await;
    let crm = sign_in(&t, CRM, PW).await;
    let user = sign_in(&t, USER, PW).await;
    let (a, b) = ("مستشار تجريبي أ", "مستشار تجريبي ب");
    let (ahmed, sara, khaled) = ("أحمد التجريبي", "سارة الاختبار", "خالد المثال");
    let pair = |k: &str, p: &str| (k.to_string(), p.to_string());

    // The test data: entity 1 has Ahmed (consultants A and B) and Sara (none), entity 3 has
    // Khaled (consultant A), entity 2 has nobody.
    // Everyone gets the number. A user and an account manager never get a name (business rule 3).
    for email in [USER, MANAGER] {
        let view = entity_view(&t, &sign_in(&t, email, PW).await, 1).await;
        assert_eq!(view["consultant_count"], 2, "{email}");
        assert!(view.get("consultants").is_none() && !view.to_string().contains("مستشار تجريبي"), "{email}: {view}");
    }
    // CRM, the executives and the platform admin get one row for each link, with its person.
    for email in [CRM, EXECUTIVE, ADMIN] {
        let view = entity_view(&t, &sign_in(&t, email, PW).await, 1).await;
        assert_eq!(view["consultant_count"], 2, "{email}");
        assert_eq!(linked(&view), [pair(a, ahmed), pair(b, ahmed)], "{email}");
        let row = &view["consultants"][0];
        assert_eq!(
            (row["person_id"].as_i64(), row["title"].as_str(), row["contract_ref"].as_str(), row["status"].as_str()),
            (Some(1), Some("مدير تقنية المعلومات"), Some("TEST-001"), Some("active")),
            "{email}"
        );
    }
    let view = entity_view(&t, &crm, 3).await;
    assert_eq!((view["consultant_count"].as_i64(), linked(&view)), (Some(1), vec![pair(a, khaled)]));
    let view = entity_view(&t, &crm, 2).await;
    assert_eq!((view["consultant_count"].as_i64(), linked(&view)), (Some(0), vec![]));

    // One consultant linked to two people of the entity is counted once and shown on two rows.
    assert_eq!(call(&t, "POST", "/api/persons/2/consultants", Some(&crm), Some(json!({ "consultant_id": 1 }))).await.0, StatusCode::OK);
    let view = entity_view(&t, &crm, 1).await;
    assert_eq!(view["consultant_count"], 2);
    assert_eq!(linked(&view), [pair(a, ahmed), pair(a, sara), pair(b, ahmed)]);

    // A consultant whose contract ended stays on the list, marked, and is no longer counted.
    let inactive = json!({ "field": "status", "value": "inactive" });
    assert_eq!(call(&t, "PATCH", "/api/consultants/2", Some(&crm), Some(inactive)).await.0, StatusCode::OK);
    let view = entity_view(&t, &crm, 1).await;
    assert_eq!(view["consultant_count"], 1);
    assert_eq!(linked(&view), [pair(a, ahmed), pair(a, sara), pair(b, ahmed)]);
    assert_eq!(view["consultants"][2]["status"], "inactive");
    assert_eq!(entity_view(&t, &user, 1).await["consultant_count"], 1);

    // An ended link leaves the entity's list.
    let link: i64 = one(&t, "SELECT id FROM consultant_links WHERE consultant_id = 1 AND person_id = 3 AND unlinked_at IS NULL");
    assert_eq!(call(&t, "POST", &format!("/api/consultant-links/{link}/end"), Some(&crm), None).await.0, StatusCode::OK);
    let view = entity_view(&t, &crm, 3).await;
    assert_eq!((view["consultant_count"].as_i64(), linked(&view)), (Some(0), vec![]));

    // The link is with the person, not the entity: after a transfer the person's consultants are
    // listed under the new entity and no longer under the old one.
    let title: i64 = one(&t, "SELECT id FROM job_titles WHERE name = 'مدير المشاريع'");
    let (s, _, out) =
        call(&t, "POST", "/api/persons/1/transfers", Some(&user), Some(json!({ "entity_id": 2, "job_title_id": title, "note": "" }))).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let request: i64 = one(&t, "SELECT id FROM transfer_requests WHERE person_id = 1 AND status = 'pending'");
    let (s, _, out) =
        call(&t, "POST", &format!("/api/transfers/{request}/decide"), Some(&admin), Some(json!({ "approve": true }))).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(linked(&entity_view(&t, &crm, 1).await), [pair(a, sara)]);
    let view = entity_view(&t, &crm, 2).await;
    assert_eq!((view["consultant_count"].as_i64(), linked(&view)), (Some(1), vec![pair(a, ahmed), pair(b, ahmed)]));

    // An archived person's consultants are not listed.
    assert_eq!(call(&t, "POST", "/api/persons/2/archive", Some(&admin), None).await.0, StatusCode::OK);
    let view = entity_view(&t, &crm, 1).await;
    assert_eq!((view["consultant_count"].as_i64(), linked(&view)), (Some(0), vec![]));
}

// R1 - R6 -------------------------------------------------------------------------------------

#[tokio::test]
async fn excel_rows_wait_for_the_platform_admin() {
    let t = setup();
    let user = sign_in(&t, USER, PW).await;
    let admin = sign_in(&t, ADMIN, PW).await;
    let persons_before: i64 = one(&t, "SELECT count(*) FROM persons");

    // R1 + R3: Excel rows from a user go to the queue. A row with the mobile of a waiting demo
    // entry (0500000011) is a duplicate and is not sent.
    let excel = json!({
        "source": "excel",
        "rows": [
            row("a", "منتظر الاعتماد", "الطاقة والتعدين", "شركة تعدين جديدة", "مدير المشاريع", "0500000077", "waiting@example.com"),
            row("b", "تكرار منتظر", "", "جامعة تجريبية", "مدير المشاريع", "+966500000011", ""),
        ],
    });
    let (s, _, out) = call(&t, "POST", "/api/rows/commit", Some(&user), Some(excel)).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(statuses(&out), vec!["submitted", "duplicate"], "{out}");
    assert!(out[1]["messages"].to_string().contains("مرسل للاعتماد"), "{out}");
    let entry = out[0]["entry_id"].as_i64().unwrap();
    // Nothing was created: no person, no entity; not in search or the grid.
    let persons_now: i64 = one(&t, "SELECT count(*) FROM persons");
    let new_entity: i64 = one(&t, "SELECT count(*) FROM entities WHERE name = 'شركة تعدين جديدة'");
    assert_eq!((persons_now, new_entity), (persons_before, 0));
    assert!(!search_names(&t, &user, "%D9%85%D9%86%D8%AA%D8%B8%D8%B1").await.contains("منتظر الاعتماد"));
    let (_, _, grid) = call(&t, "GET", "/api/grid", Some(&user), None).await;
    assert!(!grid.to_string().contains("منتظر الاعتماد"));
    // The same email typed in a check is a duplicate too.
    let (_, _, checked) = call(
        &t,
        "POST",
        "/api/rows/check",
        Some(&user),
        Some(json!({ "rows": [row("c", "آخر", "", "جامعة تجريبية", "مدير المشاريع", "", "WAITING@example.com")] })),
    )
    .await;
    assert_eq!(statuses(&checked), vec!["duplicate"]);

    // R2: typed rows are saved at once (decision #2).
    let typed = json!({ "source": "grid", "rows": [row("d", "مكتوب يدويا", "", "جامعة تجريبية", "مدير المشاريع", "0500000078", "")] });
    let (_, _, out) = call(&t, "POST", "/api/rows/commit", Some(&user), Some(typed)).await;
    assert_eq!(statuses(&out), vec!["saved"]);

    // Decision #30: a new entity is also added from the grid. A typed row with a new entity and its
    // sector is saved at once, and the entity is created by the employee who typed it.
    let new_entity = row("n", "بجهة جديدة", "الطاقة والتعدين", "شركة مضافة من الجدول", "مدير المشاريع", "0500000080", "");
    let (_, _, checked) = call(&t, "POST", "/api/rows/check", Some(&user), Some(json!({ "rows": [new_entity.clone()] }))).await;
    assert_eq!(statuses(&checked), vec!["ready"], "{checked}");
    assert!(checked[0]["messages"].to_string().contains("جهة جديدة"), "{checked}");
    let (_, _, out) =
        call(&t, "POST", "/api/rows/commit", Some(&user), Some(json!({ "source": "grid", "rows": [new_entity] }))).await;
    assert_eq!(statuses(&out), vec!["saved"], "{out}");
    let (sector, by): (String, i64) = crate::db::lock(&t.db)
        .query_row(
            "SELECT s.name, e.created_by FROM entities e JOIN sectors s ON s.id = e.sector_id WHERE e.name = 'شركة مضافة من الجدول'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((sector.as_str(), by), ("الطاقة والتعدين", 2));

    // The departments already used in each entity are offered when entering a person.
    let (_, _, meta) = call(&t, "GET", "/api/meta", Some(&user), None).await;
    let of_entity_1: Vec<&str> = meta["departments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["entity_id"] == 1)
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(of_entity_1, vec!["إدارة المشتريات", "الإدارة العامة لتقنية المعلومات"], "{meta}");

    // R7 data: everyone sees the sent entries and their check.
    let (_, _, list) = call(&t, "GET", "/api/entries", Some(&user), None).await;
    let mine = list.as_array().unwrap().iter().find(|e| e["id"] == entry).unwrap();
    assert_eq!((mine["status"].as_str(), mine["submitted_by"].as_str()), (Some("pending"), Some("مستخدم تجريبي")));
    assert_eq!(mine["check"]["status"], "ready");

    // R6: only the platform admin edits or decides.
    let decide = |approve: bool, note: &str| json!({ "approve": approve, "note": note });
    assert_eq!(call(&t, "POST", &format!("/api/entries/{entry}/decide"), Some(&user), Some(decide(true, ""))).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&t, "PATCH", &format!("/api/entries/{entry}"), Some(&user), Some(json!({ "field": "department", "value": "x" }))).await.0,
        StatusCode::FORBIDDEN
    );

    // R4: the admin corrects a cell (checked again), then approves.
    let (s, _, edited) =
        call(&t, "PATCH", &format!("/api/entries/{entry}"), Some(&admin), Some(json!({ "field": "department", "value": "  إدارة العمليات " }))).await;
    assert_eq!((s, edited["check"]["status"].as_str()), (StatusCode::OK, Some("ready")), "{edited}");
    let (s, _, bad_field) =
        call(&t, "PATCH", &format!("/api/entries/{entry}"), Some(&admin), Some(json!({ "field": "status", "value": "approved" }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_field}");
    let (s, _, approved) = call(&t, "POST", &format!("/api/entries/{entry}/decide"), Some(&admin), Some(decide(true, ""))).await;
    assert_eq!(s, StatusCode::OK, "{approved}");
    let person = approved["person_id"].as_i64().unwrap();
    // The person exists now, created by the employee who sent it; the new entity too.
    let (created_by, department): (i64, String) = crate::db::lock(&t.db)
        .query_row(
            &format!("SELECT p.created_by, pos.department FROM persons p JOIN positions pos ON pos.person_id = p.id WHERE p.id = {person}"),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((created_by, department.as_str()), (2, "إدارة العمليات"));
    let entity_by: i64 = one(&t, "SELECT created_by FROM entities WHERE name = 'شركة تعدين جديدة'");
    assert_eq!(entity_by, 2);
    let (status, decided_by, linked): (String, i64, i64) = crate::db::lock(&t.db)
        .query_row(&format!("SELECT status, decided_by, person_id FROM entries WHERE id = {entry}"), [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!((status.as_str(), decided_by, linked), ("approved", 1, person));
    assert!(search_names(&t, &user, "%D9%85%D9%86%D8%AA%D8%B8%D8%B1").await.contains("منتظر الاعتماد"));
    let approval_log: i64 =
        one(&t, &format!("SELECT count(*) FROM change_log WHERE table_name = 'persons' AND row_id = {person} AND source = 'approval' AND actor_id = 1"));
    assert_eq!(approval_log, 1);
    // A decided entry cannot be decided or edited again.
    assert_eq!(call(&t, "POST", &format!("/api/entries/{entry}/decide"), Some(&admin), Some(decide(false, "x"))).await.0, StatusCode::BAD_REQUEST);

    // R4: rejecting creates nothing and keeps the reason (demo entry 2 names a new entity).
    let (s, _, _) = call(&t, "POST", "/api/entries/2/decide", Some(&admin), Some(decide(false, "الجهة غير مؤكدة"))).await;
    assert_eq!(s, StatusCode::OK);
    let (status, note): (String, String) = crate::db::lock(&t.db)
        .query_row("SELECT status, decision_note FROM entries WHERE id = 2", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((status.as_str(), note.as_str()), ("rejected", "الجهة غير مؤكدة"));
    let rejected_entity: i64 = one(&t, "SELECT count(*) FROM entities WHERE name = 'مركز صحي تجريبي'");
    assert_eq!(rejected_entity, 0);
    // Its mobile is free again: no longer a duplicate.
    let (_, _, checked) = call(
        &t,
        "POST",
        "/api/rows/check",
        Some(&user),
        Some(json!({ "rows": [row("e", "آخر", "", "جامعة تجريبية", "مدير المشاريع", "0500000012", "")] })),
    )
    .await;
    assert_eq!(statuses(&checked), vec!["ready"]);

    // R5: demo entry 1's email was given to a saved person meanwhile: approval is refused.
    let (s, _, _) =
        call(&t, "PATCH", "/api/persons/2", Some(&user), Some(json!({ "field": "email", "value": "reem.review@example.com" }))).await;
    assert_eq!(s, StatusCode::OK);
    let (_, _, list) = call(&t, "GET", "/api/entries", Some(&admin), None).await;
    let first = list.as_array().unwrap().iter().find(|e| e["id"] == 1).unwrap();
    assert_eq!(first["check"]["status"], "duplicate");
    let (s, _, refused) = call(&t, "POST", "/api/entries/1/decide", Some(&admin), Some(decide(true, ""))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(refused.to_string().contains("لا يمكن اعتماده"), "{refused}");
    let still: String = one(&t, "SELECT status FROM entries WHERE id = 1");
    assert_eq!(still, "pending");

    // R6: the platform admin's own Excel rows are saved at once.
    let admin_excel = json!({ "source": "excel", "rows": [row("f", "من المدير", "", "جامعة تجريبية", "مدير المشاريع", "0500000079", "")] });
    let (_, _, out) = call(&t, "POST", "/api/rows/commit", Some(&admin), Some(admin_excel)).await;
    assert_eq!(statuses(&out), vec!["saved"]);
    let waiting: i64 = one(&t, "SELECT count(*) FROM entries WHERE status = 'pending'");
    assert_eq!(waiting, 1, "only demo entry 1 still waits");
}

// G1-G7: administrative regions (change request CR-01) ------------------------------------------

fn with_region(mut r: Value, region: &str) -> Value {
    r["region"] = json!(region);
    r
}

#[tokio::test]
async fn regions_are_picked_saved_searched_and_moved_with_a_transfer() {
    let t = setup();
    let admin = sign_in(&t, ADMIN, PW).await;
    let user = sign_in(&t, USER, PW).await;

    // G1: the 13 regions, in their official order.
    let (_, _, meta) = call(&t, "GET", "/api/meta", Some(&user), None).await;
    let names: Vec<&str> = meta["regions"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 13, "{names:?}");
    assert_eq!((names[0], names[4], names[12]), ("الرياض", "المنطقة الشرقية", "الجوف"));

    // G2: a region matches its name, its official "منطقة ..." form or its English name; anything
    // else is an error; no region is fine (the field is optional).
    let rows = json!({ "rows": [
        with_region(row("a", "منطقة رسمية", "", "جامعة تجريبية", "مدير المشاريع", "0500000201", ""), "منطقة الرياض"),
        with_region(row("b", "اسم إنجليزي", "", "جامعة تجريبية", "مدير المشاريع", "0500000202", ""), "Eastern Province"),
        with_region(row("c", "منطقة خطأ", "", "جامعة تجريبية", "مدير المشاريع", "0500000203", ""), "المنطقة الوسطى"),
        row("d", "بلا منطقة", "", "جامعة تجريبية", "مدير المشاريع", "0500000204", ""),
    ]});
    let (_, _, checked) = call(&t, "POST", "/api/rows/check", Some(&user), Some(rows)).await;
    assert_eq!(statuses(&checked), vec!["ready", "ready", "error", "ready"], "{checked}");
    assert!(checked[2]["messages"].to_string().contains("ليست من المناطق الإدارية"), "{checked}");

    // G3: a typed row is saved with its region; the grid and the search show it.
    let typed = json!({ "rows": [
        with_region(row("e", "موظف الشمال", "", "جامعة تجريبية", "مدير المشاريع", "0500000205", ""), "Tabuk"),
    ]});
    let (_, _, saved) = call(&t, "POST", "/api/rows/commit", Some(&user), Some(typed)).await;
    assert_eq!(statuses(&saved), vec!["saved"], "{saved}");
    let person = saved[0]["person_id"].as_i64().unwrap();
    let region: i64 = one(&t, &format!("SELECT region_id FROM positions WHERE person_id = {person}"));
    assert_eq!(region, 7);
    let (_, _, grid) = call(&t, "GET", "/api/grid", Some(&user), None).await;
    let shown = grid.as_array().unwrap().iter().find(|p| p["id"] == person).unwrap();
    assert_eq!(shown["region"], "تبوك");
    // "تبوك" percent-encoded: found through the region, not the name.
    assert!(search_names(&t, &user, "%D8%AA%D8%A8%D9%88%D9%83").await.contains("موظف الشمال"));

    // G4: an Excel row keeps the region as typed until approval saves it on the position. Demo
    // entry 1 names its region in the official form and is ready.
    let (_, _, list) = call(&t, "GET", "/api/entries", Some(&admin), None).await;
    let first = list.as_array().unwrap().iter().find(|e| e["id"] == 1).unwrap();
    assert_eq!((first["region"].as_str(), first["check"]["status"].as_str()), (Some("منطقة مكة المكرمة"), Some("ready")), "{first}");
    let excel = json!({ "source": "excel", "rows": [
        with_region(row("f", "موظف الجنوب", "", "جامعة تجريبية", "مدير المشاريع", "0500000206", ""), "الجنوب"),
    ]});
    let (_, _, refused) = call(&t, "POST", "/api/rows/commit", Some(&user), Some(excel.clone())).await;
    assert_eq!(statuses(&refused), vec!["error"], "an unknown region is not sent: {refused}");
    let mut excel = excel;
    excel["rows"][0]["region"] = json!("جيزان");
    let (_, _, sent) = call(&t, "POST", "/api/rows/commit", Some(&user), Some(excel)).await;
    assert_eq!(statuses(&sent), vec!["submitted"], "{sent}");
    let entry = sent[0]["entry_id"].as_i64().unwrap();
    let kept: String = one(&t, &format!("SELECT region FROM entries WHERE id = {entry}"));
    assert_eq!(kept, "جيزان");
    // The admin corrects it before deciding; an unknown region shows in the entry's check.
    let fix = |v: &str| json!({ "field": "region", "value": v });
    let (s, _, out) = call(&t, "PATCH", &format!("/api/entries/{entry}"), Some(&admin), Some(fix("الجنوب"))).await;
    assert_eq!((s, out["check"]["status"].as_str()), (StatusCode::OK, Some("error")), "{out}");
    let (s, _, out) = call(&t, "PATCH", &format!("/api/entries/{entry}"), Some(&admin), Some(fix("جازان"))).await;
    assert_eq!((s, out["check"]["status"].as_str()), (StatusCode::OK, Some("ready")), "{out}");
    let (s, _, out) =
        call(&t, "POST", &format!("/api/entries/{entry}/decide"), Some(&admin), Some(json!({ "approve": true, "note": "" }))).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let approved: i64 =
        one(&t, &format!("SELECT pos.region_id FROM positions pos JOIN entries en ON en.person_id = pos.person_id WHERE en.id = {entry}"));
    assert_eq!(approved, 10);

    // G5: a region not recorded yet (demo person 5) is filled in from the grid; a recorded one
    // changes only through a transfer request.
    let patch = |v: &str| json!({ "field": "region", "value": v });
    let (s, _, out) = call(&t, "PATCH", "/api/persons/5", Some(&user), Some(patch("الوسطى"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{out}");
    let (s, _, filled) = call(&t, "PATCH", "/api/persons/5", Some(&user), Some(patch("حائل"))).await;
    assert_eq!((s, filled["region"].as_str()), (StatusCode::OK, Some("حائل")), "{filled}");
    let (s, _, out) = call(&t, "PATCH", "/api/persons/5", Some(&user), Some(patch("تبوك"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(out.to_string().contains("طلب نقل"), "{out}");
    // The same region in another form changes nothing.
    assert_eq!(call(&t, "PATCH", "/api/persons/5", Some(&user), Some(patch("منطقة حائل"))).await.0, StatusCode::OK);
    let logged: i64 = one(
        &t,
        "SELECT count(*) FROM change_log WHERE table_name = 'positions' AND row_id = 5 AND action = 'update' AND source = 'grid' AND actor_id = 2",
    );
    assert_eq!(logged, 1);

    // G6: a transfer carries the region of the new position; an unknown region is refused.
    let title: i64 = one(&t, "SELECT id FROM job_titles WHERE name = 'مدير المشاريع'");
    let body = |region: Value| json!({ "entity_id": 6, "job_title_id": title, "region_id": region, "note": "" });
    assert_eq!(call(&t, "POST", "/api/persons/1/transfers", Some(&user), Some(body(json!(99)))).await.0, StatusCode::BAD_REQUEST);
    let (s, _, out) = call(&t, "POST", "/api/persons/1/transfers", Some(&user), Some(body(json!(3)))).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let request: i64 = one(&t, "SELECT id FROM transfer_requests WHERE person_id = 1 AND status = 'pending'");
    let (_, _, list) = call(&t, "GET", "/api/transfers", Some(&admin), None).await;
    let listed = list.as_array().unwrap().iter().find(|r| r["id"] == request).unwrap();
    assert_eq!(listed["to_region"], "المدينة المنورة");
    let (s, _, out) =
        call(&t, "POST", &format!("/api/transfers/{request}/decide"), Some(&admin), Some(json!({ "approve": true }))).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let (old, new): (i64, i64) = crate::db::lock(&t.db)
        .query_row(
            "SELECT (SELECT region_id FROM positions WHERE id = 1),
                    (SELECT region_id FROM positions WHERE person_id = 1 AND ended_on IS NULL)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((old, new), (1, 3), "the old position keeps its region");
}

/// G7: a database made before CR-01 opens with the new columns and keeps its rows.
#[test]
fn older_database_gets_the_region_columns() {
    let path = std::env::temp_dir().join(format!("sd-regions-{}-{:?}.db", std::process::id(), std::thread::current().id()));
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
            "CREATE TABLE positions (
                id INTEGER PRIMARY KEY, person_id INTEGER NOT NULL, entity_id INTEGER NOT NULL, job_title_id INTEGER NOT NULL,
                title_other TEXT NOT NULL DEFAULT '', department TEXT NOT NULL DEFAULT '',
                started_on TEXT NOT NULL DEFAULT (date('now')), ended_on TEXT, created_by INTEGER,
                created_at TEXT NOT NULL DEFAULT (datetime('now')));
             CREATE TABLE transfer_requests (
                id INTEGER PRIMARY KEY, person_id INTEGER NOT NULL, from_position_id INTEGER, to_entity_id INTEGER NOT NULL,
                to_job_title_id INTEGER NOT NULL, to_title_other TEXT NOT NULL DEFAULT '', to_department TEXT NOT NULL DEFAULT '',
                note TEXT NOT NULL DEFAULT '', requested_by INTEGER, requested_at TEXT NOT NULL DEFAULT (datetime('now')),
                status TEXT NOT NULL DEFAULT 'pending', decided_by INTEGER, decided_at TEXT, decision_note TEXT NOT NULL DEFAULT '');
             INSERT INTO positions (id, person_id, entity_id, job_title_id, department) VALUES (1, 1, 1, 1, 'إدارة قديمة');
             INSERT INTO transfer_requests (id, person_id, to_entity_id, to_job_title_id) VALUES (1, 1, 1, 1);",
        )
        .unwrap();
    }
    let c = crate::db::open(&path_text, false).unwrap();
    let (department, region, to_region, regions): (String, Option<i64>, Option<i64>, i64) = c
        .query_row(
            "SELECT (SELECT department FROM positions WHERE id = 1), (SELECT region_id FROM positions WHERE id = 1),
                    (SELECT to_region_id FROM transfer_requests WHERE id = 1), (SELECT count(*) FROM regions)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((department.as_str(), region, to_region, regions), ("إدارة قديمة", None, None, 13));
    drop(c);
    // Opening again changes nothing.
    crate::db::open(&path_text, false).unwrap();
    cleanup();
}
