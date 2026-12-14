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
