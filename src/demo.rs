//! The larger test data set: made-up entities, people and consultants (demo/data.json), on top
//! of the few rows of sql/demo.sql.
//!
//! `--demo-data <email>` adds it to any database in the name of that user, through the code the
//! pages use: the people pass the entry sheet's checks and are saved by `rows::commit`, and the
//! consultants pass the consultants page's rules (`api::add_consultant` and its two siblings).
//! No row is written with an id, so it is safe on a database that already has data, and running
//! it again adds only what is missing:
//! - a person is found again by the mobile number, and only while the name is still the same;
//! - a consultant is found again by the contract reference, and only while the name is the same;
//! - a link that is already open is left as it is.
//!
//! Whatever cannot be added (a number that now belongs to someone else, for example) is skipped
//! and reported; it never stops the rest, and nothing is attached to somebody else's row.

use axum::http::StatusCode;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;

use crate::api;
use crate::auth::{self, Perm};
use crate::db::{ApiError, bad, write};
use crate::rows::{self, InRow};
use crate::text;

const DATA: &str = include_str!("../demo/data.json");

#[derive(Deserialize)]
struct Data {
    /// Rows as they would be typed in the entry sheet. `key` names the row for the links below.
    people: Vec<InRow>,
    consultants: Vec<Consultant>,
}

#[derive(Deserialize)]
struct Consultant {
    name: String,
    contract_ref: String,
    /// The contract has ended: the consultant is set inactive after the links are made, so the
    /// pages show a consultant who is listed and not counted.
    #[serde(default)]
    contract_ended: bool,
    /// `key` of every person this consultant is linked to.
    #[serde(default)]
    people: Vec<String>,
}

/// What one run did. "found" = already there from an earlier run.
#[derive(Default, Debug, PartialEq)]
pub struct Added {
    pub entities: usize,
    pub people: usize,
    pub people_found: usize,
    pub consultants: usize,
    pub consultants_found: usize,
    pub links: usize,
    pub links_found: usize,
    /// What was not added and why, in the words of the check that refused it.
    pub skipped: Vec<String>,
}

impl fmt::Display for Added {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "  entities:    {} new", self.entities)?;
        writeln!(f, "  people:      {} new, {} already there", self.people, self.people_found)?;
        writeln!(f, "  consultants: {} new, {} already there", self.consultants, self.consultants_found)?;
        writeln!(f, "  links:       {} new, {} already there", self.links, self.links_found)?;
        if !self.skipped.is_empty() {
            writeln!(f, "  skipped ({}):", self.skipped.len())?;
            for line in &self.skipped {
                writeln!(f, "    {line}")?;
            }
        }
        Ok(())
    }
}

pub fn add(conn: &mut Connection, email: &str) -> Result<Added, ApiError> {
    add_from(conn, email, DATA)
}

fn add_from(conn: &mut Connection, raw_email: &str, data: &str) -> Result<Added, ApiError> {
    let data: Data = serde_json::from_str(data).map_err(|e| bad(format!("ملف البيانات التجريبية غير صحيح: {e}")))?;
    let email = text::email(raw_email).map_err(bad)?;
    let user: Option<(i64, String, String)> = conn
        .query_row("SELECT id, role, status FROM users WHERE email = ?1", [&email], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let actor = match user {
        None => return Err(bad(format!("لا يوجد مستخدم بالبريد {email}"))),
        Some((_, _, status)) if status != "active" => return Err(bad(format!("حساب {email} موقوف؛ فعّله من صفحة الإدارة أولًا"))),
        // The same permissions the pages ask for: adding people, and managing consultants.
        Some((_, role, _)) if ![Perm::AddContact, Perm::ManageConsultants].iter().all(|p| auth::allowed(&role, *p)) => {
            return Err(bad(format!("دور المستخدم {email} لا يسمح بإضافة الأشخاص وإدارة المستشارين معًا")));
        }
        Some((id, _, _)) => id,
    };

    write(conn, Some(actor), "seed", |tx, actor| {
        let mut out = Added::default();
        let entities = |c: &Connection| c.query_row("SELECT count(*) FROM entities", [], |r| r.get::<_, i64>(0));
        let entities_before = entities(tx)?;

        // People: saved by the entry sheet's own path. A row it calls a duplicate is one of ours
        // from an earlier run when the person who has the number still has the row's name.
        let checked = rows::commit(tx, actor, &data.people)?;
        let mut person_of: HashMap<&str, i64> = HashMap::new();
        for (row, result) in data.people.iter().zip(&checked) {
            let person = match (result.status, result.person_id, result.duplicate_of) {
                ("saved", Some(id), _) => {
                    out.people += 1;
                    Some(id)
                }
                ("duplicate", _, Some(id)) if is_same_person(tx, id, row)? => {
                    out.people_found += 1;
                    Some(id)
                }
                _ => None,
            };
            match person {
                Some(id) => {
                    person_of.insert(row.key.as_str(), id);
                }
                None => out.skipped.push(format!("الشخص «{}»: {}", name_of(row), result.messages.join("؛ "))),
            }
        }
        out.entities = (entities(tx)? - entities_before) as usize;

        let name_of_key: HashMap<&str, &str> = data.people.iter().map(|p| (p.key.as_str(), name_of(p))).collect();
        for k in &data.consultants {
            let found: Option<(i64, String, String)> = tx
                .query_row(
                    "SELECT id, name, status FROM consultants WHERE normalize_ar(contract_ref) = normalize_ar(?1) ORDER BY id LIMIT 1",
                    [&k.contract_ref],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (id, active) = match found {
                Some((_, name, _)) if text::normalize(&name) != text::normalize(&k.name) => {
                    out.skipped.push(format!(
                        "المستشار «{}»: مرجع العقد «{}» مسجّل لمستشار آخر («{name}»)",
                        k.name, k.contract_ref
                    ));
                    continue;
                }
                Some((id, _, status)) => {
                    out.consultants_found += 1;
                    (id, status == "active")
                }
                None => {
                    out.consultants += 1;
                    (api::add_consultant(tx, &k.name, &k.contract_ref)?, true)
                }
            };
            for key in &k.people {
                let who = name_of_key.get(key.as_str()).copied().unwrap_or(key.as_str());
                let Some(&person) = person_of.get(key.as_str()) else {
                    out.skipped.push(format!("ربط «{}» بالشخص «{who}»: الشخص لم يُضف", k.name));
                    continue;
                };
                if api::has_open_link(tx, id, person)? {
                    out.links_found += 1;
                    continue;
                }
                match api::link_consultant_to(tx, person, id, actor) {
                    Ok(()) => out.links += 1,
                    // A rule refused the link (an archived person, an ended contract): reported, the rest goes on.
                    Err(e) if e.0 == StatusCode::BAD_REQUEST => {
                        out.skipped.push(format!("ربط «{}» بالشخص «{who}»: {}", k.name, e.1));
                    }
                    Err(e) => return Err(e),
                }
            }
            if k.contract_ended && active {
                api::set_consultant(tx, id, "status", "inactive")?;
            }
        }
        Ok(out)
    })
}

fn name_of(row: &InRow) -> &str {
    if row.name_ar.trim().is_empty() { row.name_en.trim() } else { row.name_ar.trim() }
}

fn is_same_person(c: &Connection, id: i64, row: &InRow) -> rusqlite::Result<bool> {
    let (ar, en): (String, String) =
        c.query_row("SELECT name_ar, name_en FROM persons WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let same = |a: &str, b: &str| !text::normalize(a).is_empty() && text::normalize(a) == text::normalize(b);
    Ok(same(&ar, &row.name_ar) || same(&en, &row.name_en))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::test_util::*;
    use serde_json::Value;
    use std::collections::{BTreeSet, HashSet};

    const TABLES: [&str; 6] = ["entities", "persons", "positions", "contacts", "consultants", "consultant_links"];

    fn counts(c: &Connection) -> Vec<i64> {
        TABLES.iter().map(|t| c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0)).unwrap()).collect()
    }

    /// D1-D4: the whole file goes in through the pages' rules, in the name of the user given;
    /// a second run adds nothing; and the pages show it as the file says.
    #[tokio::test]
    async fn the_test_data_goes_in_once_and_shows_on_the_entity_page() {
        let t = setup();
        let data: Data = serde_json::from_str(DATA).unwrap();
        let keys: HashSet<&str> = data.people.iter().map(|p| p.key.as_str()).collect();
        let entities: BTreeSet<&str> = data.people.iter().map(|p| p.entity.as_str()).collect();
        let links: usize = data.consultants.iter().map(|k| k.people.len()).sum();
        // The file itself: a key and a mobile of its own for every person (the mobile is how a
        // person is found again), and every consultant's people are rows of the file.
        assert_eq!(keys.len(), data.people.len());
        let mobiles: HashSet<String> = data.people.iter().map(|p| text::mobile(&p.mobile).unwrap()).collect();
        assert_eq!(mobiles.len(), data.people.len());
        assert!(data.consultants.iter().all(|k| k.people.iter().all(|key| keys.contains(key.as_str()))));
        assert!(data.people.len() >= 30 && entities.len() >= 10 && links >= 12, "a set large enough to try the pages");

        let before = counts(&db::lock(&t.db));
        let first = add(&mut db::lock(&t.db), CRM).unwrap();
        let all_new = Added {
            entities: entities.len(),
            people: data.people.len(),
            consultants: data.consultants.len(),
            links,
            ..Default::default()
        };
        assert_eq!(first, all_new, "nothing skipped on the test database");
        let after = counts(&db::lock(&t.db));
        let grew: Vec<i64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
        let contacts = data.people.iter().map(|p| 1 + usize::from(!p.email.is_empty())).sum::<usize>();
        let expected = [entities.len(), data.people.len(), data.people.len(), contacts, data.consultants.len(), links];
        assert_eq!(grew, expected.map(|n| n as i64));

        // In the name of the CRM test user, and logged as test data.
        let crm_id: i64 = one(&t, "SELECT id FROM users WHERE email = 'crm@example.com'");
        let by_crm: i64 = one(&t, &format!("SELECT count(*) FROM persons WHERE created_by = {crm_id}"));
        assert_eq!(by_crm as usize, data.people.len());
        let linked_by_crm: i64 = one(&t, &format!("SELECT count(*) FROM consultant_links WHERE linked_by = {crm_id}"));
        assert_eq!(linked_by_crm as usize, links);
        let logged: i64 = one(
            &t,
            &format!("SELECT count(*) FROM change_log WHERE source = 'seed' AND actor_id = {crm_id} AND table_name = 'persons'"),
        );
        assert_eq!(logged as usize, data.people.len());

        // A consultant whose contract ended keeps the links and is inactive.
        for k in data.consultants.iter().filter(|k| k.contract_ended) {
            let (status, open): (String, i64) = db::lock(&t.db)
                .query_row(
                    "SELECT k.status, (SELECT count(*) FROM consultant_links l WHERE l.consultant_id = k.id AND l.unlinked_at IS NULL)
                     FROM consultants k WHERE k.contract_ref = ?1",
                    [&k.contract_ref],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((status.as_str(), open as usize), ("inactive", k.people.len()), "{}", k.name);
        }

        // Again: everything is found, nothing is added, nothing is skipped.
        let second = add(&mut db::lock(&t.db), ADMIN).unwrap();
        let all_found = Added {
            people_found: data.people.len(),
            consultants_found: data.consultants.len(),
            links_found: links,
            ..Default::default()
        };
        assert_eq!(second, all_found);
        assert_eq!(counts(&db::lock(&t.db)), after);

        // The entity page of every entity in the file shows what the file says: one row for each
        // link, and the number counts the consultants whose contract has not ended, once each.
        let crm = sign_in(&t, CRM, PW).await;
        let user = sign_in(&t, USER, PW).await;
        let (mut with_ended, mut with_none) = (0, 0);
        for entity in &entities {
            let people: HashSet<&str> = data.people.iter().filter(|p| p.entity == *entity).map(|p| p.key.as_str()).collect();
            let mut rows: Vec<(String, String)> = Vec::new();
            let mut active: HashSet<&str> = HashSet::new();
            let mut ended = false;
            for k in &data.consultants {
                for key in k.people.iter().filter(|key| people.contains(key.as_str())) {
                    let person = data.people.iter().find(|p| p.key == *key).unwrap();
                    rows.push((k.name.clone(), person.name_ar.clone()));
                    if k.contract_ended {
                        ended = true;
                    } else {
                        active.insert(&k.contract_ref);
                    }
                }
            }
            with_ended += usize::from(ended);
            with_none += usize::from(rows.is_empty());
            let id: i64 = db::lock(&t.db).query_row("SELECT id FROM entities WHERE name = ?1", [entity], |r| r.get(0)).unwrap();

            let (s, _, view) = call(&t, "GET", &format!("/api/entities/{id}"), Some(&crm), None).await;
            assert_eq!(s, StatusCode::OK, "{view}");
            assert_eq!(view["consultant_count"], active.len(), "{entity}");
            let mut shown: Vec<(String, String)> = view["consultants"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| (r["name"].as_str().unwrap().to_string(), r["person"].as_str().unwrap().to_string()))
                .collect();
            shown.sort();
            rows.sort();
            assert_eq!(shown, rows, "{entity}");

            // A user gets the same number and no name.
            let (_, _, view): (_, _, Value) = call(&t, "GET", &format!("/api/entities/{id}"), Some(&user), None).await;
            assert_eq!(view["consultant_count"], active.len(), "{entity}");
            assert!(view.get("consultants").is_none(), "{entity}");
            assert!(data.consultants.iter().all(|k| !view.to_string().contains(&k.name)), "{entity}");
        }
        assert!(with_ended > 0 && with_none > 0, "the set shows an ended contract and an entity with no consultant");
    }

    /// D5: only an active user who may add people and manage consultants; otherwise nothing is written.
    #[test]
    fn the_test_data_needs_a_user_who_may_add_it() {
        let mut c = db::open(":memory:", true).unwrap();
        let before = counts(&c);
        for email in ["nobody@example.com", "not an email", USER, MANAGER, EXECUTIVE] {
            assert!(add(&mut c, email).is_err(), "{email}");
        }
        c.execute("UPDATE users SET status = 'disabled' WHERE email = ?1", [ADMIN]).unwrap();
        assert!(add(&mut c, ADMIN).is_err(), "a disabled user");
        assert_eq!(counts(&c), before);
        // A file that cannot be read is an error, not a partial load.
        assert!(add_from(&mut c, CRM, "{ \"people\": [").is_err());
        assert_eq!(counts(&c), before);
    }

    /// D6: a number or a contract reference that belongs to someone else is left alone, and the
    /// rest of the file still goes in.
    #[test]
    fn what_belongs_to_someone_else_is_skipped_and_reported() {
        let mut c = db::open(":memory:", true).unwrap();
        // In the test database: 0500000001 is أحمد التجريبي (two consultants), 0500000002 is
        // سارة الاختبار (none), TEST-001 is «مستشار تجريبي أ», TEST-003 is inactive.
        let data = r#"{
            "people": [
                {"key": "other", "name_ar": "اسم آخر", "entity": "وزارة تجريبية للخدمات", "title": "مدير المشاريع", "mobile": "0500000001"},
                {"key": "sara", "name_ar": "سارة الاختبار", "entity": "وزارة تجريبية للخدمات", "title": "مدير المشتريات", "mobile": "0500000002"}
            ],
            "consultants": [
                {"name": "مستشار جديد", "contract_ref": "NEW-1", "people": ["other", "sara", "no such row"]},
                {"name": "اسم مختلف", "contract_ref": "test 001", "people": ["sara"]},
                {"name": "مستشار تجريبي ج", "contract_ref": "TEST-003", "people": ["sara"]}
            ]
        }"#;
        let out = add_from(&mut c, ADMIN, data).unwrap();
        let skipped = out.skipped.len();
        assert_eq!(
            out,
            Added { people_found: 1, consultants: 1, consultants_found: 1, links: 1, skipped: out.skipped.clone(), ..Default::default() }
        );
        // The person with another name, two links of the new consultant, the consultant whose
        // contract reference is taken, and the link to a consultant whose contract ended.
        assert_eq!(skipped, 5, "{:?}", out.skipped);
        let open = |person: i64| -> i64 {
            c.query_row("SELECT count(*) FROM consultant_links WHERE person_id = ?1 AND unlinked_at IS NULL", [person], |r| r.get(0))
                .unwrap()
        };
        assert_eq!((open(1), open(2)), (2, 1), "nothing new on أحمد; one link on سارة");
        let persons: i64 = c.query_row("SELECT count(*) FROM persons", [], |r| r.get(0)).unwrap();
        assert_eq!(persons, 5, "no person was added");
    }
}
