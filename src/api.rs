//! JSON API. Every handler takes the signed-in user (src/auth.rs) and checks a permission first.
//! Every write goes through db::write with that user, so the change log records who and from where.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use rusqlite::{Connection, OptionalExtension, params, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use tower_http::services::ServeDir;

use crate::auth::{self, AnyUser, Perm, User};
use crate::db::{ApiError, Db, bad, lock, not_found, row_json, rows_json, write};
use crate::rows::{self, InRow};
use crate::text;

type Res = Result<Json<Value>, ApiError>;

/// The whole server: the API, the pages (behind the sign-in check) and the cache header.
#[cfg(test)]
pub fn app(db: Db, static_dir: &str) -> Router {
    app_with(db, static_dir, None)
}

/// The server, with the WhatsApp webhook when it is configured (src/whatsapp.rs).
pub fn app_with(db: Db, static_dir: &str, whatsapp: Option<std::sync::Arc<crate::whatsapp::Wa>>) -> Router {
    let mut api = router(db.clone());
    if let Some(wa) = whatsapp {
        api = api.merge(crate::whatsapp::router(wa));
    }
    api.fallback_service(ServeDir::new(static_dir))
        .layer(axum::middleware::from_fn_with_state(db, auth::guard_pages))
        .layer(axum::middleware::map_response(revalidate))
}

/// Browsers must check for a newer page, script or style sheet on every load (the answer is a
/// short 304 when nothing changed), so after an update nobody runs new pages with an old
/// app.js or style.css.
async fn revalidate(mut res: Response) -> Response {
    res.headers_mut().entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-cache"));
    res
}

pub fn router(db: Db) -> Router {
    Router::new()
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/password", post(change_password))
        .route("/api/me", get(me))
        .route("/api/users/{id}/password", post(reset_password))
        .route("/api/meta", get(meta))
        .route("/api/home", get(home))
        .route("/api/search", get(search))
        .route("/api/sectors/{id}", get(sector))
        .route("/api/entities/{id}", get(entity))
        .route("/api/persons/{id}", get(person).patch(patch_person))
        .route("/api/persons/{id}/archive", post(archive))
        .route("/api/persons/{id}/restore", post(restore))
        .route("/api/persons/{id}/memos", post(add_memo))
        .route("/api/persons/{id}/transfers", post(request_transfer))
        .route("/api/transfers", get(list_transfers))
        .route("/api/transfers/{id}/decide", post(decide_transfer))
        .route("/api/grid", get(grid))
        .route("/api/rows/check", post(check_rows))
        .route("/api/rows/commit", post(commit_rows))
        .route("/api/entries", get(list_entries))
        .route("/api/entries/{id}", patch(patch_entry))
        .route("/api/entries/{id}/decide", post(decide_entry))
        .route("/api/entries/{id}/confirm", post(confirm_entry))
        .route("/api/entries/{id}/cancel", post(cancel_entry))
        .route("/api/entries/{id}/photo", get(entry_photo))
        .route("/api/consultants", get(list_consultants).post(create_consultant))
        .route("/api/consultants/{id}", patch(patch_consultant))
        .route("/api/persons/{id}/consultants", post(link_consultant))
        .route("/api/consultant-links/{id}/end", post(end_consultant_link))
        .route("/api/import/parse", post(parse_excel))
        .route("/api/template.xlsx", get(template))
        .route("/api/export.xlsx", get(export))
        .route("/api/sheet.xlsx", post(sheet))
        .route("/api/admin/{table}", post(admin_create))
        .route("/api/admin/{table}/{id}", patch(admin_patch))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024))
        .with_state(db)
}

// ---- sign-in ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct LoginBody {
    #[serde(default)]
    email: String,
    #[serde(default)]
    password: String,
}

async fn login(State(db): State<Db>, Json(b): Json<LoginBody>) -> Result<impl IntoResponse, ApiError> {
    let (token, user) = auth::sign_in(&db, &b.email, &b.password)?;
    let me = auth::me_json(&lock(&db), &user)?;
    Ok(([(header::SET_COOKIE, auth::session_cookie(&token))], Json(me)))
}

/// Works with or without a valid session, so the browser's cookie is always cleared.
async fn logout(State(db): State<Db>, headers: HeaderMap) -> Result<impl IntoResponse, ApiError> {
    auth::sign_out(&db, &headers)?;
    Ok(([(header::SET_COOKIE, auth::clear_cookie())], Json(json!({ "ok": true }))))
}

async fn me(AnyUser(user): AnyUser, State(db): State<Db>) -> Res {
    Ok(Json(auth::me_json(&lock(&db), &user)?))
}

#[derive(Deserialize)]
struct PasswordBody {
    #[serde(default)]
    current: String,
    #[serde(default)]
    new: String,
}

async fn change_password(AnyUser(user): AnyUser, State(db): State<Db>, Json(b): Json<PasswordBody>) -> Res {
    auth::change_password(&db, &user, &b.current, &b.new)?;
    Ok(Json(json!({ "ok": true })))
}

/// The platform admin gives a user a temporary password, shown once on the admin page.
async fn reset_password(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::Admin)?;
    let temp = auth::reset_password(&db, &user, id)?;
    Ok(Json(json!({ "temp_password": temp })))
}

// ---- reading -----------------------------------------------------------------------------

async fn meta(user: User, State(db): State<Db>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    // Users, their emails and mobiles only for the platform admin, who manages them.
    let users = if user.can(Perm::Admin) {
        rows_json(
            &c,
            "SELECT u.id, u.name, u.email, u.mobile, u.role, u.sector_id, u.status,
                    CASE WHEN k.id IS NULL THEN 'none' WHEN k.must_change = 1 THEN 'temporary' ELSE 'set' END AS password_state,
                    (SELECT max(s.created_at) FROM sessions s WHERE s.user_id = u.id) AS last_sign_in
             FROM users u LEFT JOIN user_credentials k ON k.user_id = u.id ORDER BY u.id",
            [],
        )?
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "sectors": rows_json(&c, "SELECT s.id, s.name, s.sort_order, s.account_manager_id FROM sectors s ORDER BY s.sort_order", [])?,
        "entities": rows_json(&c,
            "SELECT e.id, e.name, e.aliases, e.sector_id, e.status,
                    (SELECT count(*) FROM positions p JOIN persons pe ON pe.id = p.person_id
                     WHERE p.entity_id = e.id AND p.ended_on IS NULL AND pe.status = 'active') AS persons
             FROM entities e ORDER BY e.name", [])?,
        "titles": rows_json(&c, "SELECT id, name, sort_order, is_other, active FROM job_titles ORDER BY is_other, sort_order, name", [])?,
        // The administrative regions (CR-01): a closed list, matched on the name or another name.
        "regions": rows_json(&c, "SELECT id, name, aliases, sort_order FROM regions ORDER BY sort_order", [])?,
        // The departments already written for each entity: the choices offered when entering a
        // person (a new one may still be typed; there is no list of departments to manage).
        "departments": rows_json(&c,
            "SELECT DISTINCT entity_id, department AS name FROM positions WHERE department <> '' ORDER BY entity_id, department", [])?,
        "users": users,
    })))
}

/// Per active entity: active persons, how many fixed job titles are filled, and the fixed titles
/// nobody holds (NULL when none). Callers add "AND ..." conditions on e.
const ENTITY_FILL: &str = "
    SELECT e.id, e.name, e.aliases, e.sector_id,
           (SELECT count(*) FROM positions p JOIN persons pe ON pe.id = p.person_id
            WHERE p.entity_id = e.id AND p.ended_on IS NULL AND pe.status = 'active') AS persons,
           (SELECT count(DISTINCT p.job_title_id) FROM positions p JOIN persons pe ON pe.id = p.person_id
            JOIN job_titles jt ON jt.id = p.job_title_id
            WHERE p.entity_id = e.id AND p.ended_on IS NULL AND pe.status = 'active' AND jt.is_other = 0 AND jt.active = 1) AS filled_titles,
           (SELECT group_concat(jt.name, '، ' ORDER BY jt.sort_order, jt.name) FROM job_titles jt
            WHERE jt.is_other = 0 AND jt.active = 1 AND NOT EXISTS (
                SELECT 1 FROM positions p JOIN persons pe ON pe.id = p.person_id
                WHERE p.entity_id = e.id AND p.job_title_id = jt.id AND p.ended_on IS NULL AND pe.status = 'active')) AS vacant_titles
    FROM entities e WHERE e.status = 'active'";

async fn home(user: User, State(db): State<Db>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    // Only the approver needs the counts of waiting transfer requests and entries.
    let (pending, pending_entries): (i64, i64) = if user.can(Perm::Approve) {
        c.query_row(
            "SELECT (SELECT count(*) FROM transfer_requests WHERE status = 'pending'),
                    (SELECT count(*) FROM entries WHERE status = 'pending')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
    } else {
        (0, 0)
    };
    // Account manager: the incomplete entities (some fixed title has nobody) of their sectors.
    let my_incomplete = rows_json(
        &c,
        &format!(
            "SELECT f.*, s.name AS sector FROM ({ENTITY_FILL} AND e.sector_id IN (SELECT id FROM sectors WHERE account_manager_id = ?1)) f
             JOIN sectors s ON s.id = f.sector_id WHERE f.vacant_titles IS NOT NULL ORDER BY s.sort_order, f.name"
        ),
        [user.id],
    )?;
    let sectors = rows_json(
        &c,
        "SELECT s.id, s.name, u.name AS account_manager,
                (SELECT count(*) FROM entities e WHERE e.sector_id = s.id AND e.status = 'active') AS entities,
                (SELECT count(*) FROM positions p JOIN entities e ON e.id = p.entity_id JOIN persons pe ON pe.id = p.person_id
                 WHERE e.sector_id = s.id AND p.ended_on IS NULL AND pe.status = 'active') AS persons
         FROM sectors s LEFT JOIN users u ON u.id = s.account_manager_id ORDER BY s.sort_order",
        [],
    )?;
    Ok(Json(json!({
        "sectors": sectors, "pending_transfers": pending, "pending_entries": pending_entries, "my_incomplete": my_incomplete,
    })))
}

/// Current row of a person as shown in the grid and in search results.
const PERSON_ROW: &str = "
    SELECT p.id, p.name_ar, p.name_en, p.status, s.id AS sector_id, s.name AS sector, e.id AS entity_id, e.name AS entity,
           pos.department, pos.region_id, rg.name AS region, jt.name AS job_title, pos.title_other,
           CASE WHEN jt.is_other = 1 AND pos.title_other <> '' THEN pos.title_other ELSE jt.name END AS title,
           (SELECT value FROM contacts c WHERE c.person_id = p.id AND c.kind = 'mobile' AND c.valid_to IS NULL ORDER BY c.id DESC LIMIT 1) AS mobile,
           (SELECT value FROM contacts c WHERE c.person_id = p.id AND c.kind = 'email' AND c.valid_to IS NULL ORDER BY c.id DESC LIMIT 1) AS email,
           p.created_at
    FROM persons p
    LEFT JOIN positions pos ON pos.person_id = p.id AND pos.ended_on IS NULL
    LEFT JOIN entities e ON e.id = pos.entity_id
    LEFT JOIN sectors s ON s.id = e.sector_id
    LEFT JOIN job_titles jt ON jt.id = pos.job_title_id
    LEFT JOIN regions rg ON rg.id = pos.region_id";

async fn grid(user: User, State(db): State<Db>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    Ok(Json(json!(rows_json(&c, &format!("{PERSON_ROW} WHERE p.status = 'active' ORDER BY p.id DESC"), [])?)))
}

#[derive(Deserialize)]
struct SearchQ {
    #[serde(default)]
    q: String,
}

/// Search by name, entity (or alias), department, region, title, mobile or email. Every word must match.
async fn search(user: User, State(db): State<Db>, Query(q): Query<SearchQ>) -> Res {
    user.need(Perm::Browse)?;
    let tokens = text::search_tokens(&q.q);
    if tokens.is_empty() {
        return Ok(Json(json!([])));
    }
    let mut sql = format!(
        "SELECT * FROM (
           SELECT r.*, normalize_ar(r.name_ar || ' ' || r.name_en || ' ' || coalesce(r.entity, '') || ' ' ||
                  coalesce((SELECT aliases FROM entities WHERE id = r.entity_id), '') || ' ' || coalesce(r.department, '') || ' ' ||
                  coalesce(r.region, '') || ' ' || coalesce(r.job_title, '') || ' ' || coalesce(r.title_other, '') || ' ' ||
                  coalesce((SELECT group_concat(value, ' ') FROM contacts c WHERE c.person_id = r.id), '')) AS hay
           FROM ({PERSON_ROW} WHERE p.status = 'active') r
         ) WHERE 1"
    );
    for i in 1..=tokens.len() {
        sql += &format!(" AND hay LIKE '%' || ?{i} || '%'");
    }
    sql += " ORDER BY name_ar LIMIT 200";
    let c = lock(&db);
    let mut rows = rows_json(&c, &sql, rusqlite::params_from_iter(tokens.iter()))?;
    for r in &mut rows {
        if let Some(o) = r.as_object_mut() {
            o.remove("hay");
        }
    }
    Ok(Json(json!(rows)))
}

async fn sector(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    let sector = row_json(
        &c,
        "SELECT s.id, s.name, u.name AS account_manager FROM sectors s LEFT JOIN users u ON u.id = s.account_manager_id WHERE s.id = ?1",
        [id],
    )?;
    let entities = rows_json(&c, &format!("{ENTITY_FILL} AND e.sector_id = ?1 ORDER BY e.name"), [id])?;
    let total_titles: i64 = c.query_row("SELECT count(*) FROM job_titles WHERE is_other = 0 AND active = 1", [], |r| r.get(0))?;
    Ok(Json(json!({ "sector": sector, "entities": entities, "total_titles": total_titles })))
}

async fn entity(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    let entity = row_json(
        &c,
        "SELECT e.id, e.name, e.aliases, e.status, s.id AS sector_id, s.name AS sector
         FROM entities e JOIN sectors s ON s.id = e.sector_id WHERE e.id = ?1",
        [id],
    )?;
    let titles = rows_json(&c, "SELECT id, name, is_other FROM job_titles WHERE active = 1 ORDER BY is_other, sort_order, name", [])?;
    let persons = rows_json(
        &c,
        &format!("{PERSON_ROW} WHERE p.status = 'active' AND pos.entity_id = ?1 ORDER BY p.name_ar"),
        [id],
    )?;
    // job_title_id is needed to group people under the fixed titles.
    let ids: HashMap<i64, i64> = c
        .prepare("SELECT person_id, job_title_id FROM positions WHERE entity_id = ?1 AND ended_on IS NULL")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let persons: Vec<Value> = persons
        .into_iter()
        .map(|mut p| {
            let pid = p["id"].as_i64().unwrap_or_default();
            p["job_title_id"] = json!(ids.get(&pid));
            p
        })
        .collect();
    // The consultants of an entity are those with an open link to a person who holds a position
    // here now (a link is between a consultant and a person). As on the person page: everyone
    // gets the number of active consultants, and the names leave the server only for the roles
    // allowed to see them (business rule 3).
    const LINKED_HERE: &str = "
        FROM consultant_links l JOIN consultants k ON k.id = l.consultant_id
        JOIN persons p ON p.id = l.person_id AND p.status = 'active'
        JOIN positions pos ON pos.person_id = p.id AND pos.ended_on IS NULL AND pos.entity_id = ?1
        JOIN job_titles jt ON jt.id = pos.job_title_id
        LEFT JOIN users u ON u.id = l.linked_by
        WHERE l.unlinked_at IS NULL";
    let consultant_count: i64 =
        c.query_row(&format!("SELECT count(DISTINCT k.id) {LINKED_HERE} AND k.status = 'active'"), [id], |r| r.get(0))?;
    let mut out = json!({ "entity": entity, "titles": titles, "persons": persons, "consultant_count": consultant_count });
    if user.can(Perm::ConsultantNames) {
        out["consultants"] = json!(rows_json(
            &c,
            &format!(
                "SELECT l.id AS link_id, k.id, k.name, k.contract_ref, k.status, l.linked_at, u.name AS linked_by,
                        p.id AS person_id, CASE WHEN p.name_ar <> '' THEN p.name_ar ELSE p.name_en END AS person,
                        CASE WHEN jt.is_other = 1 AND pos.title_other <> '' THEN pos.title_other ELSE jt.name END AS title
                 {LINKED_HERE} ORDER BY k.status, k.name, person"
            ),
            [id],
        )?);
    }
    Ok(Json(out))
}

async fn person(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    let person = row_json(
        &c,
        "SELECT p.id, p.name_ar, p.name_en, p.status, p.created_at, u.name AS created_by
         FROM persons p LEFT JOIN users u ON u.id = p.created_by WHERE p.id = ?1",
        [id],
    )?;
    // The same current row as in the grid and search results (current position, open contacts).
    let current = row_json(&c, &format!("{PERSON_ROW} WHERE p.id = ?1"), [id])?;
    let contacts = rows_json(
        &c,
        "SELECT id, kind, value, valid_from, valid_to FROM contacts WHERE person_id = ?1 ORDER BY valid_to IS NOT NULL, id DESC",
        [id],
    )?;
    let positions = rows_json(
        &c,
        "SELECT pos.id, pos.department, rg.name AS region, pos.title_other, pos.started_on, pos.ended_on,
                e.id AS entity_id, e.name AS entity, s.name AS sector, jt.name AS job_title, jt.is_other
         FROM positions pos JOIN entities e ON e.id = pos.entity_id JOIN sectors s ON s.id = e.sector_id
         JOIN job_titles jt ON jt.id = pos.job_title_id LEFT JOIN regions rg ON rg.id = pos.region_id
         WHERE pos.person_id = ?1 ORDER BY pos.ended_on IS NOT NULL, pos.id DESC",
        [id],
    )?;
    // Everyone gets the count of open links to active consultants. The names are added only for
    // the roles allowed to see them; for the others they never leave the server (business rule 3).
    let consultants: i64 = c.query_row(
        "SELECT count(*) FROM consultant_links l JOIN consultants k ON k.id = l.consultant_id
         WHERE l.person_id = ?1 AND l.unlinked_at IS NULL AND k.status = 'active'",
        [id],
        |r| r.get(0),
    )?;
    let names = user.can(Perm::ConsultantNames);
    let consultant_names = if names {
        Some(rows_json(
            &c,
            "SELECT l.id AS link_id, k.id, k.name, k.contract_ref, k.status, l.linked_at, u.name AS linked_by
             FROM consultant_links l JOIN consultants k ON k.id = l.consultant_id LEFT JOIN users u ON u.id = l.linked_by
             WHERE l.person_id = ?1 AND l.unlinked_at IS NULL ORDER BY k.status, k.name",
            [id],
        )?)
    } else {
        None
    };
    let memos = rows_json(
        &c,
        "SELECT m.id, m.body, m.created_at, u.name AS author FROM memos m LEFT JOIN users u ON u.id = m.author_id
         WHERE m.person_id = ?1 ORDER BY m.id DESC",
        [id],
    )?;
    let transfers = rows_json(
        &c,
        "SELECT t.id, t.status, t.note, t.to_department, rt.name AS to_region, t.to_title_other, t.requested_at, t.decided_at,
                t.decision_note, e.name AS to_entity, jt.name AS to_title, ru.name AS requested_by, du.name AS decided_by
         FROM transfer_requests t JOIN entities e ON e.id = t.to_entity_id JOIN job_titles jt ON jt.id = t.to_job_title_id
         LEFT JOIN regions rt ON rt.id = t.to_region_id
         LEFT JOIN users ru ON ru.id = t.requested_by LEFT JOIN users du ON du.id = t.decided_by
         WHERE t.person_id = ?1 ORDER BY t.id DESC",
        [id],
    )?;
    // Consultant links appear in the log only for the roles that see consultant names.
    let links_log = if names {
        "OR (l.table_name = 'consultant_links' AND l.row_id IN (SELECT id FROM consultant_links WHERE person_id = ?1))"
    } else {
        ""
    };
    let log = rows_json(
        &c,
        &format!(
            "SELECT l.id, l.at, l.source, l.table_name, l.row_id, l.action, l.before, l.after, u.name AS actor
             FROM change_log l LEFT JOIN users u ON u.id = l.actor_id
             WHERE (l.table_name = 'persons' AND l.row_id = ?1)
                OR (l.table_name = 'positions' AND l.row_id IN (SELECT id FROM positions WHERE person_id = ?1))
                OR (l.table_name = 'contacts' AND l.row_id IN (SELECT id FROM contacts WHERE person_id = ?1))
                OR (l.table_name = 'memos' AND l.row_id IN (SELECT id FROM memos WHERE person_id = ?1))
                OR (l.table_name = 'transfer_requests' AND l.row_id IN (SELECT id FROM transfer_requests WHERE person_id = ?1))
                {links_log}
             ORDER BY l.id DESC"
        ),
        [id],
    )?;
    let mut out = json!({
        "person": person, "current": current, "contacts": contacts, "positions": positions, "consultant_count": consultants,
        "memos": memos, "transfers": transfers, "log": log,
    });
    if let Some(names) = consultant_names {
        out["consultants"] = json!(names);
    }
    Ok(Json(out))
}

async fn list_transfers(user: User, State(db): State<Db>) -> Res {
    user.need(Perm::Approve)?;
    let c = lock(&db);
    Ok(Json(json!(rows_json(
        &c,
        "SELECT t.id, t.status, t.note, t.to_department, rt.name AS to_region, t.to_title_other, t.requested_at, t.decided_at,
                t.decision_note, p.id AS person_id, CASE WHEN p.name_ar <> '' THEN p.name_ar ELSE p.name_en END AS person,
                fe.name AS from_entity, e.name AS to_entity, jt.name AS to_title,
                ru.name AS requested_by, du.name AS decided_by
         FROM transfer_requests t JOIN persons p ON p.id = t.person_id
         JOIN entities e ON e.id = t.to_entity_id JOIN job_titles jt ON jt.id = t.to_job_title_id
         LEFT JOIN positions fp ON fp.id = t.from_position_id LEFT JOIN entities fe ON fe.id = fp.entity_id
         LEFT JOIN regions rt ON rt.id = t.to_region_id
         LEFT JOIN users ru ON ru.id = t.requested_by LEFT JOIN users du ON du.id = t.decided_by
         ORDER BY t.status <> 'pending', t.id DESC LIMIT 300",
        [],
    )?)))
}

// ---- entry from the grid and from Excel ----------------------------------------------------

#[derive(Deserialize)]
struct RowsBody {
    rows: Vec<InRow>,
    #[serde(default)]
    source: String,
}

async fn check_rows(user: User, State(db): State<Db>, Json(b): Json<RowsBody>) -> Res {
    user.need(Perm::AddContact)?;
    let c = lock(&db);
    Ok(Json(json!(rows::check(&c, &b.rows)?)))
}

/// Rows typed by hand need no approval: ready rows become active straight away (decision #2).
/// Rows from Excel (a file, or pasted from Excel) wait for the platform admin (FR-06), except the
/// platform admin's own (assumption 16). The page says where its rows came from.
async fn commit_rows(user: User, State(db): State<Db>, Json(b): Json<RowsBody>) -> Res {
    user.need(Perm::AddContact)?;
    let excel = b.source == "excel";
    let mut c = lock(&db);
    let out = if excel && !user.can(Perm::Approve) {
        write(&mut c, Some(user.id), "excel", |tx, actor| rows::submit(tx, actor, "excel", &b.rows))?
    } else {
        let source = if excel { "excel" } else { "grid" };
        write(&mut c, Some(user.id), source, |tx, actor| rows::commit(tx, actor, &b.rows))?
    };
    Ok(Json(json!(out)))
}

// ---- entries waiting for the platform admin (FR-06) ------------------------------------------

/// Every sent entry with its result. Everyone sees them (they may browse all data anyway), so an
/// employee sees whether their rows were approved or why they were rejected. A waiting entry also
/// carries its check as it would be on approval now.
async fn list_entries(user: User, State(db): State<Db>) -> Res {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    let mut list = rows_json(
        &c,
        "SELECT en.id, en.source, en.line, en.name_ar, en.name_en, en.sector, en.entity, en.department, en.region, en.title,
                en.mobile, en.email, en.note, en.status, en.submitted_at, en.decided_at, en.decision_note, en.person_id,
                en.submitted_by AS submitted_by_id, su.name AS submitted_by, du.name AS decided_by,
                EXISTS (SELECT 1 FROM whatsapp_messages w WHERE w.entry_id = en.id AND w.photo IS NOT NULL) AS has_photo
         FROM entries en LEFT JOIN users su ON su.id = en.submitted_by LEFT JOIN users du ON du.id = en.decided_by
         WHERE en.status NOT IN ('draft', 'cancelled') OR en.submitted_by = ?1 OR ?2
         ORDER BY en.status NOT IN ('pending', 'draft'), en.id DESC LIMIT 2000",
        // A WhatsApp card not sent for approval (draft or cancelled) is seen by its sender and the
        // platform admin only.
        params![user.id, user.can(Perm::Approve)],
    )?;
    let checks = rows::check_waiting(&c)?;
    for e in &mut list {
        let id = e["id"].as_i64().unwrap_or_default();
        if let Some(check) = checks.get(&id) {
            e["check"] = json!(check);
        }
    }
    Ok(Json(json!(list)))
}

/// The platform admin corrects a waiting entry before deciding, or a sender corrects their own
/// WhatsApp draft. Returns the entry checked again.
async fn patch_entry(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<FieldValue>) -> Res {
    user.need(Perm::AddContact)?;
    let mut c = lock(&db);
    let source = if user.can(Perm::Approve) { "approval" } else { "whatsapp" };
    write(&mut c, Some(user.id), source, |tx, actor| {
        rows::edit_entry(tx, id, &b.field, &value_text(&b.value), actor.unwrap_or_default(), user.can(Perm::Approve))
    })?;
    let check = rows::check_waiting(&c)?.remove(&id);
    Ok(Json(json!({ "ok": true, "check": check })))
}

/// The sender sends their WhatsApp draft for approval (FR-05), from the platform.
async fn confirm_entry(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::AddContact)?;
    let mut c = lock(&db);
    let check = write(&mut c, Some(user.id), "whatsapp", |tx, _| rows::confirm_entry(tx, id, user.id))?;
    Ok(Json(json!({ "ok": true, "check": check })))
}

/// The sender cancels their WhatsApp draft.
async fn cancel_entry(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::AddContact)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "whatsapp", |tx, _| rows::cancel_entry(tx, id, user.id))?;
    Ok(Json(json!({ "ok": true })))
}

/// The card photo of a WhatsApp entry: for its sender and the platform admin only.
async fn entry_photo(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Result<impl IntoResponse, ApiError> {
    let c = lock(&db);
    let found: Option<(Option<i64>, Vec<u8>, String)> = c
        .query_row(
            "SELECT en.submitted_by, w.photo, w.photo_type FROM entries en
             JOIN whatsapp_messages w ON w.entry_id = en.id AND w.photo IS NOT NULL
             WHERE en.id = ?1 ORDER BY w.id LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((sender, photo, kind)) = found else { return Err(not_found()) };
    if sender != Some(user.id) && !user.can(Perm::Approve) {
        return Err(ApiError(axum::http::StatusCode::FORBIDDEN, "ليست لديك صلاحية لهذا الإجراء".into()));
    }
    let kind = HeaderValue::from_str(&kind).unwrap_or(HeaderValue::from_static("application/octet-stream"));
    Ok((
        [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
        photo,
    ))
}

/// Approve: the entry becomes a person (checked again first). Reject: nothing is created.
async fn decide_entry(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<DecideBody>) -> Res {
    user.need(Perm::Approve)?;
    let mut c = lock(&db);
    let person_id = write(&mut c, Some(user.id), "approval", |tx, actor| {
        if b.approve {
            rows::approve_entry(tx, id, actor).map(Some)
        } else {
            rows::reject_entry(tx, id, actor, &b.note).map(|_| None)
        }
    })?;
    Ok(Json(json!({ "ok": true, "person_id": person_id })))
}

// ---- consultants (FR-11; legally conditional: test data only) --------------------------------

/// The consultants and the open links. For the roles that may see names only.
async fn list_consultants(user: User, State(db): State<Db>) -> Res {
    user.need(Perm::ConsultantNames)?;
    let c = lock(&db);
    let consultants = rows_json(
        &c,
        "SELECT k.id, k.name, k.contract_ref, k.status, k.created_at,
                (SELECT count(*) FROM consultant_links l JOIN persons p ON p.id = l.person_id
                 WHERE l.consultant_id = k.id AND l.unlinked_at IS NULL AND p.status = 'active') AS persons
         FROM consultants k ORDER BY k.status, k.name",
        [],
    )?;
    let links = rows_json(
        &c,
        &format!(
            "SELECT l.id, l.consultant_id, k.name AS consultant, k.status AS consultant_status, l.linked_at, u.name AS linked_by,
                    r.id AS person_id, CASE WHEN r.name_ar <> '' THEN r.name_ar ELSE r.name_en END AS person,
                    r.entity_id, r.entity, r.sector, r.title, r.status AS person_status
             FROM consultant_links l JOIN consultants k ON k.id = l.consultant_id LEFT JOIN users u ON u.id = l.linked_by
             JOIN ({PERSON_ROW}) r ON r.id = l.person_id
             WHERE l.unlinked_at IS NULL ORDER BY k.name, person"
        ),
        [],
    )?;
    Ok(Json(json!({ "consultants": consultants, "links": links })))
}

/// Only consultants with a contract are recorded (business rule 5): name and contract reference
/// are both required.
fn consultant_text(field: &str, raw: &str) -> Result<String, ApiError> {
    let v = text::clean(raw);
    match field {
        "name" if v.is_empty() => Err(bad("اسم المستشار مطلوب")),
        "contract_ref" if v.is_empty() => Err(bad("مرجع العقد مطلوب؛ لا يُسجَّل إلا مستشار له عقد ساري")),
        "status" if v != "active" && v != "inactive" => Err(bad("الحالة غير صحيحة")),
        "name" | "contract_ref" | "status" => Ok(v),
        _ => Err(bad("هذا الحقل لا يُعدَّل")),
    }
}

/// A contract reference identifies one consultant's contract, so two consultants never share one
/// (assumption 18). Compared like names: case, spaces, punctuation and Arabic letter forms ignored.
/// Without this, the same consultant could be registered twice, and nothing can be deleted.
fn ensure_unique_contract(c: &Connection, contract: &str, except: i64) -> Result<(), ApiError> {
    let owner: Option<(i64, String)> = c
        .query_row(
            "SELECT id, name FROM consultants WHERE normalize_ar(contract_ref) = normalize_ar(?1) AND id <> ?2 ORDER BY id LIMIT 1",
            params![contract, except],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match owner {
        Some((id, name)) => Err(bad(format!("مرجع العقد «{contract}» مسجّل مسبقًا للمستشار «{name}» (رقم {id})"))),
        None => Ok(()),
    }
}

#[derive(Deserialize)]
struct ConsultantBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    contract_ref: String,
}

/// Registers a consultant. The rules of the consultants page, kept in one place: the test data
/// command (src/demo.rs) adds its consultants through the same three functions.
pub fn add_consultant(c: &Connection, name: &str, contract_ref: &str) -> Result<i64, ApiError> {
    let name = consultant_text("name", name)?;
    let contract = consultant_text("contract_ref", contract_ref)?;
    ensure_unique_contract(c, &contract, 0)?;
    c.execute("INSERT INTO consultants (name, contract_ref) VALUES (?1, ?2)", params![name, contract])?;
    Ok(c.last_insert_rowid())
}

/// Sets a consultant's name, contract reference or status.
pub fn set_consultant(c: &Connection, id: i64, field: &str, raw: &str) -> Result<(), ApiError> {
    let value = consultant_text(field, raw)?; // also refuses any other field
    if field == "contract_ref" {
        ensure_unique_contract(c, &value, id)?;
    }
    let n = c.execute(&format!("UPDATE consultants SET {field} = ?1 WHERE id = ?2"), params![value, id])?;
    if n == 0 {
        return Err(not_found());
    }
    Ok(())
}

/// Links an active consultant to an active person, once.
pub fn link_consultant_to(c: &Connection, person_id: i64, consultant_id: i64, actor: Option<i64>) -> Result<(), ApiError> {
    if person_status(c, person_id)? != "active" {
        return Err(bad("لا يمكن ربط مستشار بشخص مؤرشف"));
    }
    let status: Option<String> =
        c.query_row("SELECT status FROM consultants WHERE id = ?1", [consultant_id], |r| r.get(0)).optional()?;
    match status.as_deref() {
        None => return Err(not_found()),
        Some("active") => {}
        Some(_) => return Err(bad("هذا المستشار غير نشط (انتهى عقده)؛ لا يُربط")),
    }
    if has_open_link(c, consultant_id, person_id)? {
        return Err(bad("هذا المستشار مرتبط بهذا الشخص مسبقًا"));
    }
    c.execute(
        "INSERT INTO consultant_links (consultant_id, person_id, linked_by) VALUES (?1, ?2, ?3)",
        params![consultant_id, person_id, actor],
    )?;
    Ok(())
}

pub fn has_open_link(c: &Connection, consultant_id: i64, person_id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT count(*) > 0 FROM consultant_links WHERE consultant_id = ?1 AND person_id = ?2 AND unlinked_at IS NULL",
        params![consultant_id, person_id],
        |r| r.get(0),
    )
}

async fn create_consultant(user: User, State(db): State<Db>, Json(b): Json<ConsultantBody>) -> Res {
    user.need(Perm::ManageConsultants)?;
    let mut c = lock(&db);
    let id = write(&mut c, Some(user.id), "consultants", |tx, _| add_consultant(tx, &b.name, &b.contract_ref))?;
    Ok(Json(json!({ "id": id })))
}

/// Name, contract reference, or status. Setting a consultant inactive (contract ended) keeps their
/// links, which stop counting (assumption 9) and can no longer be added.
async fn patch_consultant(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<FieldValue>) -> Res {
    user.need(Perm::ManageConsultants)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "consultants", |tx, _| set_consultant(tx, id, &b.field, &value_text(&b.value)))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct LinkBody {
    consultant_id: i64,
}

async fn link_consultant(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<LinkBody>) -> Res {
    user.need(Perm::ManageConsultants)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "consultants", |tx, actor| link_consultant_to(tx, id, b.consultant_id, actor))?;
    Ok(Json(json!({ "ok": true })))
}

/// Ends a link (unlinked_at). The row stays, so the history of who was linked is kept.
async fn end_consultant_link(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    user.need(Perm::ManageConsultants)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "consultants", |tx, _| {
        let n = tx.execute("UPDATE consultant_links SET unlinked_at = datetime('now') WHERE id = ?1 AND unlinked_at IS NULL", [id])?;
        if n == 0 {
            return Err(bad("هذا الربط غير موجود أو منتهٍ مسبقًا"));
        }
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

async fn parse_excel(user: User, State(db): State<Db>, body: Bytes) -> Res {
    user.need(Perm::AddContact)?;
    if body.is_empty() {
        return Err(bad("الملف فارغ"));
    }
    let c = lock(&db);
    Ok(Json(json!(rows::parse_excel(&c, &body)?)))
}

fn xlsx_response(bytes: Vec<u8>, file: &str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file}\"")),
        ],
        bytes,
    )
}

async fn template(user: User, State(db): State<Db>) -> Result<impl IntoResponse, ApiError> {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    Ok(xlsx_response(rows::workbook(&c, false)?, "contacts-template.xlsx"))
}

async fn export(user: User, State(db): State<Db>) -> Result<impl IntoResponse, ApiError> {
    user.need(Perm::Browse)?;
    let c = lock(&db);
    Ok(xlsx_response(rows::workbook(&c, true)?, "contacts-export.xlsx"))
}

#[derive(Deserialize)]
struct SheetBody {
    #[serde(default)]
    title: String,
    columns: Vec<String>,
    #[serde(default)]
    rows: Vec<Vec<Value>>,
}

/// "تنزيل Excel" under every table: the page sends what the table shows (visible columns,
/// filtered and sorted rows) and gets it back as an .xlsx file. Nothing is read from the database.
async fn sheet(user: User, Json(b): Json<SheetBody>) -> Result<impl IntoResponse, ApiError> {
    user.need(Perm::Browse)?;
    if b.columns.is_empty() {
        return Err(bad("لا توجد أعمدة للتنزيل"));
    }
    Ok(xlsx_response(rows::sheet_workbook(&b.title, &b.columns, &b.rows)?, "sheet.xlsx"))
}

// ---- editing a person ----------------------------------------------------------------------

#[derive(Deserialize)]
struct FieldValue {
    field: String,
    #[serde(default)]
    value: Value,
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn person_status(c: &Connection, id: i64) -> Result<String, ApiError> {
    c.query_row("SELECT status FROM persons WHERE id = ?1", [id], |r| r.get(0)).optional()?.ok_or_else(not_found)
}

/// Edits basic fields from the grid. Position fields (entity, title, department, region) are changed
/// only through a transfer request, so the position history stays correct. A region not recorded
/// yet (people saved before CR-01) may be filled in here: that adds a missing value, it moves nobody.
/// A changed mobile or email closes the old value (kept in history) and opens the new one.
async fn patch_person(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<FieldValue>) -> Res {
    user.need(Perm::AddContact)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "grid", |tx, actor| {
        if person_status(tx, id)? != "active" {
            return Err(bad("لا يمكن تعديل شخص مؤرشف؛ استعده أولًا"));
        }
        let raw = value_text(&b.value);
        match b.field.as_str() {
            "name_ar" | "name_en" => {
                tx.execute(&format!("UPDATE persons SET {} = ?1 WHERE id = ?2", b.field), params![text::clean(&raw), id])?;
            }
            kind @ ("mobile" | "email") => {
                let new = match raw.trim() {
                    "" => None,
                    v if kind == "mobile" => Some(text::mobile(v).map_err(bad)?),
                    v => Some(text::email(v).map_err(bad)?),
                };
                let current: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT id, value FROM contacts WHERE person_id = ?1 AND kind = ?2 AND valid_to IS NULL ORDER BY id DESC LIMIT 1",
                        params![id, kind],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if current.as_ref().map(|c| &c.1) == new.as_ref() {
                    return Ok(());
                }
                if let Some(v) = &new {
                    let owner: Option<(i64, String)> = tx
                        .query_row(
                            "SELECT p.id, CASE WHEN p.name_ar <> '' THEN p.name_ar ELSE p.name_en END
                             FROM contacts c JOIN persons p ON p.id = c.person_id
                             WHERE c.kind = ?1 AND c.value = ?2 AND c.valid_to IS NULL AND c.person_id <> ?3 LIMIT 1",
                            params![kind, v, id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    if let Some((pid, name)) = owner {
                        return Err(bad(format!("هذه القيمة مسجّلة للشخص «{name}» رقم {pid}")));
                    }
                }
                if let Some((cid, _)) = current {
                    tx.execute("UPDATE contacts SET valid_to = datetime('now') WHERE id = ?1", [cid])?;
                }
                if let Some(v) = new {
                    tx.execute(
                        "INSERT INTO contacts (person_id, kind, value, created_by) VALUES (?1, ?2, ?3, ?4)",
                        params![id, kind, v, actor],
                    )?;
                }
            }
            "region" => {
                let open: Option<(i64, Option<i64>)> = tx
                    .query_row("SELECT id, region_id FROM positions WHERE person_id = ?1 AND ended_on IS NULL", [id], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()?;
                let Some((position, current)) = open else { return Err(bad("لا منصب حاليًا لهذا الشخص")) };
                let new = rows::find_region(tx, &raw)?;
                if new == current {
                    return Ok(());
                }
                if current.is_some() {
                    return Err(bad("لتغيير المنطقة استخدم «طلب نقل» من صفحة الشخص؛ تُكتب هنا المنطقة غير المسجلة فقط"));
                }
                tx.execute("UPDATE positions SET region_id = ?1 WHERE id = ?2", params![new, position])?;
            }
            "entity" | "title" | "department" | "sector" => {
                return Err(bad("لتغيير الجهة أو المسمى أو الإدارة استخدم «طلب نقل» من صفحة الشخص"));
            }
            _ => return Err(bad("هذا الحقل لا يُعدَّل")),
        }
        Ok(())
    })?;
    Ok(Json(row_json(&c, &format!("{PERSON_ROW} WHERE p.id = ?1"), [id])?))
}

/// Archive and restore are for the platform admin only (assumption #13).
async fn set_status(db: &Db, user: &User, id: i64, from: &str, to: &str) -> Res {
    user.need(Perm::Archive)?;
    let mut c = lock(db);
    write(&mut c, Some(user.id), "manual", |tx, _| {
        let n = tx.execute("UPDATE persons SET status = ?1 WHERE id = ?2 AND status = ?3", params![to, id, from])?;
        if n == 0 {
            return Err(bad("الحالة الحالية لا تسمح بهذا الإجراء"));
        }
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

/// Archive instead of delete: the person disappears from search and the grid, the record stays.
async fn archive(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    set_status(&db, &user, id, "active", "archived").await
}

async fn restore(user: User, State(db): State<Db>, Path(id): Path<i64>) -> Res {
    set_status(&db, &user, id, "archived", "active").await
}

#[derive(Deserialize)]
struct MemoBody {
    body: String,
}

/// Memos are append-only: a correction is a new memo.
async fn add_memo(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<MemoBody>) -> Res {
    user.need(Perm::Memo)?;
    let body = b.body.trim().to_string();
    if body.is_empty() {
        return Err(bad("نص المذكرة فارغ"));
    }
    if body.chars().count() > 5000 {
        return Err(bad("المذكرة أطول من 5000 حرف"));
    }
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "manual", |tx, actor| {
        person_status(tx, id)?;
        tx.execute("INSERT INTO memos (person_id, body, author_id) VALUES (?1, ?2, ?3)", params![id, body, actor])?;
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

// ---- transfers -----------------------------------------------------------------------------

#[derive(Deserialize)]
struct TransferBody {
    entity_id: i64,
    job_title_id: i64,
    #[serde(default)]
    title_other: String,
    #[serde(default)]
    department: String,
    /// The region of the new position (optional).
    #[serde(default)]
    region_id: Option<i64>,
    #[serde(default)]
    note: String,
}

async fn request_transfer(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<TransferBody>) -> Res {
    user.need(Perm::RequestTransfer)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "manual", |tx, actor| {
        if person_status(tx, id)? != "active" {
            return Err(bad("لا يمكن نقل شخص مؤرشف"));
        }
        let pending: i64 =
            tx.query_row("SELECT count(*) FROM transfer_requests WHERE person_id = ?1 AND status = 'pending'", [id], |r| r.get(0))?;
        if pending > 0 {
            return Err(bad("يوجد طلب نقل بانتظار الاعتماد لهذا الشخص"));
        }
        let entity_ok: bool =
            tx.query_row("SELECT count(*) > 0 FROM entities WHERE id = ?1 AND status = 'active'", [b.entity_id], |r| r.get(0))?;
        let is_other: Option<bool> = tx
            .query_row("SELECT is_other FROM job_titles WHERE id = ?1 AND active = 1", [b.job_title_id], |r| r.get(0))
            .optional()?;
        if !entity_ok {
            return Err(bad("الجهة الجديدة غير موجودة"));
        }
        let Some(is_other) = is_other else { return Err(bad("المسمى غير موجود")) };
        if let Some(r) = b.region_id {
            let known: bool = tx.query_row("SELECT count(*) > 0 FROM regions WHERE id = ?1", [r], |row| row.get(0))?;
            if !known {
                return Err(bad("المنطقة غير موجودة"));
            }
        }
        let title_other = if is_other { text::clean(&b.title_other) } else { String::new() };
        let from: Option<i64> = tx
            .query_row("SELECT id FROM positions WHERE person_id = ?1 AND ended_on IS NULL", [id], |r| r.get(0))
            .optional()?;
        tx.execute(
            "INSERT INTO transfer_requests (person_id, from_position_id, to_entity_id, to_job_title_id, to_title_other,
                                            to_department, to_region_id, note, requested_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, from, b.entity_id, b.job_title_id, title_other, text::clean(&b.department), b.region_id, b.note.trim(), actor],
        )?;
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct DecideBody {
    approve: bool,
    #[serde(default)]
    note: String,
}

/// Approving closes the open position today and opens the new one today; memos and the log stay
/// with the person. Only the platform admin decides.
async fn decide_transfer(user: User, State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<DecideBody>) -> Res {
    user.need(Perm::Approve)?;
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "transfer", |tx, actor| {
        type Request = (i64, i64, i64, String, String, Option<i64>, String);
        let (person, entity, title, title_other, department, region, status): Request = tx
            .query_row(
                "SELECT person_id, to_entity_id, to_job_title_id, to_title_other, to_department, to_region_id, status
                 FROM transfer_requests WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?
            .ok_or_else(not_found)?;
        if status != "pending" {
            return Err(bad("تم البت في هذا الطلب مسبقًا"));
        }
        if b.approve {
            tx.execute("UPDATE positions SET ended_on = date('now') WHERE person_id = ?1 AND ended_on IS NULL", [person])?;
            tx.execute(
                "INSERT INTO positions (person_id, entity_id, job_title_id, title_other, department, region_id, created_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![person, entity, title, title_other, department, region, actor],
            )?;
        }
        tx.execute(
            "UPDATE transfer_requests SET status = ?1, decided_by = ?2, decided_at = datetime('now'), decision_note = ?3 WHERE id = ?4",
            params![if b.approve { "approved" } else { "rejected" }, actor, b.note.trim(), id],
        )?;
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

// ---- admin: sectors, entities, job titles, users ---------------------------------------------

/// Columns the admin page may edit, per table. Everything else is read-only.
fn admin_editable(table: &str, field: &str) -> bool {
    matches!(
        (table, field),
        ("entities", "name" | "aliases" | "sector_id" | "status")
            | ("job_titles", "name" | "sort_order" | "active")
            | ("sectors", "name" | "sort_order" | "account_manager_id")
            | ("users", "name" | "email" | "mobile" | "role" | "sector_id" | "status")
    )
}

fn sql_value(field: &str, v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(*b as i64),
        Value::Number(n) => n.as_i64().map(SqlValue::Integer).unwrap_or_else(|| SqlValue::Real(n.as_f64().unwrap_or_default())),
        Value::String(s) => {
            let s = if field == "aliases" { s.trim().to_string() } else { text::clean(s) };
            if s.is_empty() && field.ends_with("_id") {
                SqlValue::Null
            } else if let (true, Ok(n)) = (field.ends_with("_id") || field == "sort_order" || field == "active", s.parse::<i64>()) {
                SqlValue::Integer(n)
            } else {
                SqlValue::Text(s)
            }
        }
        other => SqlValue::Text(other.to_string()),
    }
}

/// Entity and job title names must stay unique after normalisation (so matching is unambiguous).
fn ensure_unique_name(c: &Connection, table: &str, name: &str, except: i64) -> Result<(), ApiError> {
    if name.trim().is_empty() {
        return Err(bad("الاسم مطلوب"));
    }
    let taken: bool = c.query_row(
        &format!("SELECT count(*) > 0 FROM {table} WHERE normalize_ar(name) = normalize_ar(?1) AND id <> ?2"),
        params![name, except],
        |r| r.get(0),
    )?;
    if taken { Err(bad(format!("الاسم «{name}» مستخدم مسبقًا"))) } else { Ok(()) }
}

/// A user's email in stored form (lower case), refused when empty (it is the sign-in name) or taken.
fn user_email(c: &Connection, raw: &str, user_id: i64) -> Result<String, ApiError> {
    if raw.trim().is_empty() {
        return Err(bad("البريد الإلكتروني مطلوب؛ هو اسم الدخول"));
    }
    let email = text::email(raw).map_err(bad)?;
    let taken: bool =
        c.query_row("SELECT count(*) > 0 FROM users WHERE email = ?1 AND id <> ?2", params![email, user_id], |r| r.get(0))?;
    if taken {
        return Err(bad("هذا البريد مسجّل لمستخدم آخر"));
    }
    Ok(email)
}

/// A user's mobile is optional (WhatsApp will need it later); when given, stored form and unique.
fn user_mobile(c: &Connection, raw: &str, user_id: i64) -> Result<Option<String>, ApiError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let mobile = text::mobile(raw).map_err(bad)?;
    let taken: bool =
        c.query_row("SELECT count(*) > 0 FROM users WHERE mobile = ?1 AND id <> ?2", params![mobile, user_id], |r| r.get(0))?;
    if taken {
        return Err(bad("هذا الرقم مسجّل لمستخدم آخر"));
    }
    Ok(Some(mobile))
}

fn user_role(role: &str) -> Result<String, ApiError> {
    match role {
        "" => Ok("user".into()),
        r if auth::ROLES.contains(&r) => Ok(r.into()),
        _ => Err(bad("دور غير معروف")),
    }
}

async fn admin_create(user: User, State(db): State<Db>, Path(table): Path<String>, Json(b): Json<HashMap<String, Value>>) -> Res {
    user.need(Perm::Admin)?;
    let field = |k: &str| b.get(k).map(value_text).map(|s| text::clean(&s)).unwrap_or_default();
    // A new user gets a temporary password, shown once to the admin (hashed before the lock).
    let temp = if table == "users" { Some(auth::temp_password()?) } else { None };
    let hash = temp.as_deref().map(auth::hash_password).transpose()?;
    let mut c = lock(&db);
    let id = write(&mut c, Some(user.id), "admin", |tx, actor| {
        match table.as_str() {
            "entities" => {
                let name = field("name");
                ensure_unique_name(tx, "entities", &name, 0)?;
                let sector: i64 = field("sector_id").parse().map_err(|_| bad("اختر القطاع"))?;
                let aliases = b.get("aliases").map(value_text).unwrap_or_default();
                tx.execute(
                    "INSERT INTO entities (sector_id, name, aliases, created_by) VALUES (?1, ?2, ?3, ?4)",
                    params![sector, name, aliases.trim(), actor],
                )?;
            }
            "job_titles" => {
                let name = field("name");
                ensure_unique_name(tx, "job_titles", &name, 0)?;
                tx.execute(
                    "INSERT INTO job_titles (name, sort_order) VALUES (?1, (SELECT coalesce(max(sort_order), 0) + 1 FROM job_titles WHERE is_other = 0))",
                    [name],
                )?;
            }
            "users" => {
                let name = field("name");
                if name.is_empty() {
                    return Err(bad("الاسم مطلوب"));
                }
                let role = user_role(&field("role"))?;
                let email = user_email(tx, &field("email"), 0)?;
                let mobile = user_mobile(tx, &field("mobile"), 0)?;
                let sector: Option<i64> = match field("sector_id").as_str() {
                    "" => None,
                    s => Some(s.parse().map_err(|_| bad("القطاع غير صحيح"))?),
                };
                tx.execute(
                    "INSERT INTO users (name, email, mobile, role, sector_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![name, email, mobile, role, sector],
                )?;
                let id = tx.last_insert_rowid();
                if let Some(hash) = &hash {
                    auth::store_password(tx, id, hash, true, actor)?;
                }
                return Ok(id);
            }
            _ => return Err(bad("لا يمكن الإضافة إلى هذا الجدول")),
        }
        Ok(tx.last_insert_rowid())
    })?;
    Ok(Json(json!({ "id": id, "temp_password": temp })))
}

async fn admin_patch(user: User, State(db): State<Db>, Path((table, id)): Path<(String, i64)>, Json(b): Json<FieldValue>) -> Res {
    user.need(Perm::Admin)?;
    if !admin_editable(&table, &b.field) {
        return Err(bad("هذا الحقل لا يُعدَّل من لوحة الإدارة"));
    }
    let mut value = sql_value(&b.field, &b.value);
    let mut c = lock(&db);
    write(&mut c, Some(user.id), "admin", |tx, _| {
        match (table.as_str(), b.field.as_str()) {
            ("users", "email") => value = SqlValue::Text(user_email(tx, &value_text(&b.value), id)?),
            ("users", "mobile") => value = user_mobile(tx, &value_text(&b.value), id)?.map(SqlValue::Text).unwrap_or(SqlValue::Null),
            ("users", "role") => value = SqlValue::Text(user_role(&value_text(&b.value))?),
            ("sectors", "account_manager_id") => {
                if let SqlValue::Integer(manager) = value {
                    let ok: bool = tx.query_row(
                        "SELECT count(*) > 0 FROM users WHERE id = ?1 AND role = 'account_manager' AND status = 'active'",
                        [manager],
                        |r| r.get(0),
                    )?;
                    if !ok {
                        return Err(bad("مدير الحساب يجب أن يكون مستخدمًا نشطًا بدور «مدير حساب»"));
                    }
                }
            }
            _ => {}
        }
        if b.field == "name" && (table == "entities" || table == "job_titles") {
            ensure_unique_name(tx, &table, &value_text(&b.value), id)?;
        }
        if table == "job_titles" && b.field == "active" {
            let other: bool = tx.query_row("SELECT is_other = 1 FROM job_titles WHERE id = ?1", [id], |r| r.get(0))?;
            if other && value == SqlValue::Integer(0) {
                return Err(bad("لا يمكن إيقاف «أخرى»؛ يُستخدم للمسميات غير الموجودة في القائمة"));
            }
        }
        let n = tx.execute(&format!("UPDATE {table} SET {} = ?1 WHERE id = ?2", b.field), params![value, id])?;
        if n == 0 {
            return Err(not_found());
        }
        if table == "users" {
            // Somebody must always be able to manage the platform.
            let admins: i64 =
                tx.query_row("SELECT count(*) FROM users WHERE role = 'admin' AND status = 'active'", [], |r| r.get(0))?;
            if admins == 0 {
                return Err(bad("يجب أن يبقى مدير منصة نشط واحد على الأقل"));
            }
            // A disabled account stops at once (business rule 4): its sessions end now.
            if b.field == "status" && value == SqlValue::Text("disabled".into()) {
                auth::end_sessions(tx, id, None)?;
            }
        }
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

/// Used by main.rs: copies the database once a day into data/backups (VACUUM INTO).
pub fn daily_backup(db: &Db, dir: &std::path::Path) -> Result<Option<String>, ApiError> {
    let c = lock(db);
    let day: String = c.query_row("SELECT date('now')", [], |r| r.get(0))?;
    let file = dir.join(format!("directory-{day}.db"));
    if file.exists() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir).map_err(|e| bad(e.to_string()))?;
    c.execute("VACUUM INTO ?1", [file.to_string_lossy()])?;
    Ok(Some(file.to_string_lossy().into_owned()))
}

