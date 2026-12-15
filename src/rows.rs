//! New contact rows from the Excel-like grid or an uploaded Excel file:
//! column matching, validation (with duplicate detection), saving, the review queue for Excel
//! entries (FR-06), and the .xlsx template/export.

use calamine::{Data, Reader, open_workbook_auto_from_rs};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use rust_xlsxwriter::{Color, DataValidation, DataValidationErrorStyle, Format, FormatBorder, Formula, Workbook, Worksheet, XlsxError};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;

use axum::http::StatusCode;

use crate::db::{ApiError, bad, not_found, rows_json};
use crate::text::{self, normalize};

/// Column headers the upload recognises, per field. The first header of each field is the one
/// written in the template. Matching ignores case, diacritics, hamza forms and punctuation.
/// "name" is a generic name column: each value goes to the Arabic or English name by its script.
const HEADERS: &[(&str, &[&str])] = &[
    ("name_ar", &["الاسم بالعربية", "الاسم بالعربي", "الاسم العربي", "الاسم (عربي)", "arabic name", "name (arabic)", "name ar"]),
    ("name_en", &["الاسم بالإنجليزية", "الاسم بالانجليزي", "الاسم الإنجليزي", "الاسم (إنجليزي)", "english name", "name (english)", "name en"]),
    ("name", &["الاسم", "اسم الشخص", "الاسم الكامل", "اسم جهة الاتصال", "name", "full name", "contact name"]),
    ("sector", &["القطاع", "sector"]),
    ("entity", &["الجهة", "اسم الجهة", "الجهة/الشركة", "المنشأة", "الشركة", "الجهة الحكومية", "entity", "organization", "organisation", "company"]),
    ("department", &["الإدارة", "القسم", "الإدارة/القسم", "department"]),
    ("region", &["المنطقة الإدارية", "المنطقة", "region", "administrative region", "province"]),
    ("title", &["المسمى الوظيفي", "المسمى", "المنصب", "الوظيفة", "job title", "title", "position"]),
    ("mobile", &["الجوال", "رقم الجوال", "الهاتف", "رقم الهاتف", "رقم التواصل", "mobile", "phone", "mobile number", "phone number"]),
    ("email", &["البريد الإلكتروني", "البريد", "الإيميل", "email", "e-mail", "mail"]),
    ("note", &["ملاحظة", "ملاحظات", "note", "notes"]),
];

/// Fields written to the template and the export, in column order.
const TEMPLATE_FIELDS: &[&str] = &["name_ar", "name_en", "sector", "entity", "department", "region", "title", "mobile", "email", "note"];

const CONTACTS_SHEET: &str = "جهات التواصل";
const LISTS_SHEET: &str = "القوائم";

#[derive(Deserialize, Serialize, Clone, Default, Debug)]
#[serde(default)]
pub struct InRow {
    pub key: String,       // client-side row id, echoed back
    pub line: Option<u32>, // Excel row number when the row came from a file
    pub name_ar: String,
    pub name_en: String,
    pub sector: String,
    pub entity: String,
    pub department: String,
    pub region: String,
    pub title: String,
    pub mobile: String,
    pub email: String,
    pub note: String,
    /// Set by the server when the row is a waiting entry (table entries), never by a request.
    #[serde(skip)]
    pub entry_id: Option<i64>,
}

/// The fields of a row as typed, in the order of the entries table.
pub const ROW_FIELDS: &[&str] = &["name_ar", "name_en", "sector", "entity", "department", "region", "title", "mobile", "email", "note"];

impl InRow {
    fn display_name(&self) -> String {
        let n = if self.name_ar.trim().is_empty() { &self.name_en } else { &self.name_ar };
        match self.line {
            Some(l) => format!("«{}» (سطر {l})", n.trim()),
            None => format!("«{}»", n.trim()),
        }
    }
    fn set(&mut self, field: &str, value: String) {
        let slot = match field {
            "name_ar" => &mut self.name_ar,
            "name_en" => &mut self.name_en,
            "name" if text::has_arabic(&value) => &mut self.name_ar,
            "name" => &mut self.name_en,
            "sector" => &mut self.sector,
            "entity" => &mut self.entity,
            "department" => &mut self.department,
            "region" => &mut self.region,
            "title" => &mut self.title,
            "mobile" => &mut self.mobile,
            "email" => &mut self.email,
            "note" => &mut self.note,
            _ => return,
        };
        if slot.is_empty() {
            *slot = value;
        }
    }
    fn is_empty(&self) -> bool {
        [
            &self.name_ar,
            &self.name_en,
            &self.sector,
            &self.entity,
            &self.department,
            &self.region,
            &self.title,
            &self.mobile,
            &self.email,
            &self.note,
        ]
        .iter()
        .all(|v| v.trim().is_empty())
    }
}

/// Result per row. status: "ready" (will be saved), "duplicate" or "error" (will not be saved),
/// "saved" (after commit), "submitted" (sent to the review queue, see `submit`).
#[derive(Serialize, Debug)]
pub struct Checked {
    pub key: String,
    pub status: &'static str,
    pub messages: Vec<String>,
    pub duplicate_of: Option<i64>,
    pub person_id: Option<i64>,
    pub entry_id: Option<i64>,
}

enum EntityRef {
    Existing(i64),
    New { sector_id: i64, name: String },
}

struct Plan {
    entity: EntityRef,
    region_id: Option<i64>,
    title_id: i64,
    title_other: String,
    mobile: Option<String>,
    email: Option<String>,
}

struct Lookups {
    entities: HashMap<String, Vec<(i64, i64)>>, // normalised name or alias -> (entity id, sector id)
    sectors: HashMap<String, i64>,              // normalised name or its order number -> sector id
    sector_names: HashMap<i64, String>,
    titles: HashMap<String, i64>, // normalised title -> id (active titles)
    other_title: i64,
    regions: HashMap<String, i64>, // normalised region name or other name -> region id
    /// "kind:value" -> (entry id, name) for the mobiles and emails of waiting entries.
    waiting: HashMap<String, (i64, String)>,
}

fn load_lookups(conn: &Connection) -> Result<Lookups, ApiError> {
    let mut entities: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, sector_id, name, aliases FROM entities WHERE status = 'active'")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (id, sector): (i64, i64) = (r.get(0)?, r.get(1)?);
        let (name, aliases): (String, String) = (r.get(2)?, r.get(3)?);
        let mut keys: Vec<String> = std::iter::once(name.as_str()).chain(text::split_aliases(&aliases)).map(normalize).collect();
        keys.sort();
        keys.dedup();
        for k in keys {
            entities.entry(k).or_default().push((id, sector));
        }
    }
    let mut sectors = HashMap::new();
    let mut sector_names = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, name, sort_order FROM sectors")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (id, name, order): (i64, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        sectors.insert(normalize(&name), id);
        sectors.insert(order.to_string(), id);
        sector_names.insert(id, name);
    }
    let mut titles = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, name FROM job_titles WHERE active = 1")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        titles.insert(normalize(&r.get::<_, String>(1)?), r.get(0)?);
    }
    let other_title = conn.query_row("SELECT id FROM job_titles WHERE is_other = 1", [], |r| r.get(0))?;
    // Waiting entries keep the row as typed, so their contacts are normalised here. The first
    // entry with a value keeps it (ordered by id), like the first row of a list.
    let mut waiting = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, CASE WHEN name_ar <> '' THEN name_ar ELSE name_en END, mobile, email FROM entries
         WHERE status = 'pending' ORDER BY id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (id, name, mobile, email): (i64, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        for (kind, value) in [("mobile", text::mobile(&mobile)), ("email", text::email(&email))] {
            if let Ok(v) = value {
                waiting.entry(format!("{kind}:{v}")).or_insert((id, name.clone()));
            }
        }
    }
    let regions = region_keys(conn)?;
    Ok(Lookups { entities, sectors, sector_names, titles, other_title, regions, waiting })
}

/// Every administrative region by its normalised name and other names (CR-01).
fn region_keys(conn: &Connection) -> rusqlite::Result<HashMap<String, i64>> {
    let mut out = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, name, aliases FROM regions")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (id, name, aliases): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        for k in std::iter::once(name.as_str()).chain(text::split_aliases(&aliases)).map(normalize) {
            out.insert(k, id);
        }
    }
    Ok(out)
}

fn unknown_region(text: &str) -> String {
    format!("المنطقة «{text}» ليست من المناطق الإدارية؛ اخترها من القائمة")
}

/// The region typed or picked for a person: None when empty, an error when it is not one of the
/// administrative regions.
pub fn find_region(conn: &Connection, value: &str) -> Result<Option<i64>, ApiError> {
    let value = text::clean(value);
    if value.is_empty() {
        return Ok(None);
    }
    region_keys(conn)?.get(&normalize(&value)).copied().map(Some).ok_or_else(|| bad(unknown_region(&value)))
}

fn open_contact_owner(conn: &Connection, kind: &str, value: &str) -> rusqlite::Result<Option<(i64, String, String)>> {
    conn.query_row(
        "SELECT p.id, CASE WHEN p.name_ar <> '' THEN p.name_ar ELSE p.name_en END, p.status
         FROM contacts c JOIN persons p ON p.id = c.person_id
         WHERE c.kind = ?1 AND c.value = ?2 AND c.valid_to IS NULL ORDER BY c.id LIMIT 1",
        params![kind, value],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
}

/// Validates rows against the database and against each other. Nothing is written.
fn check_with_plans(conn: &Connection, rows: &[InRow]) -> Result<(Vec<Checked>, Vec<Option<Plan>>), ApiError> {
    let lk = load_lookups(conn)?;
    let mut seen_contacts: HashMap<String, String> = HashMap::new(); // "kind:value" -> row display name
    let mut new_entities: HashMap<String, i64> = HashMap::new(); // normalised new entity -> sector id
    let mut out = Vec::with_capacity(rows.len());
    let mut plans = Vec::with_capacity(rows.len());

    for row in rows {
        let mut errors: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut duplicate_of = None;
        let mut duplicate_msgs: Vec<String> = Vec::new();

        if row.is_empty() {
            out.push(Checked {
                key: row.key.clone(),
                status: "error",
                messages: vec!["الصف فارغ".into()],
                duplicate_of: None,
                person_id: None,
                entry_id: row.entry_id,
            });
            plans.push(None);
            continue;
        }
        if text::clean(&row.name_ar).is_empty() && text::clean(&row.name_en).is_empty() {
            errors.push("الاسم مطلوب (بالعربية أو بالإنجليزية)".into());
        }

        // Sector (only needed to add a new entity, or to cross-check an existing one).
        let sector_text = text::clean(&row.sector);
        let sector_id = if sector_text.is_empty() { None } else { lk.sectors.get(&normalize(&sector_text)).copied() };
        if !sector_text.is_empty() && sector_id.is_none() {
            errors.push(format!("القطاع «{sector_text}» غير موجود في قائمة القطاعات"));
        }

        // Entity.
        let entity_text = text::clean(&row.entity);
        let entity_key = normalize(&entity_text);
        let mut entity = None;
        if entity_text.is_empty() {
            errors.push("الجهة مطلوبة".into());
        } else {
            match lk.entities.get(&entity_key).map(Vec::as_slice) {
                Some([(id, entity_sector)]) => {
                    if let Some(s) = sector_id {
                        if s != *entity_sector {
                            notes.push(format!(
                                "القطاع المكتوب يختلف عن قطاع الجهة؛ سيُعتمد قطاع الجهة ({})",
                                lk.sector_names.get(entity_sector).cloned().unwrap_or_default()
                            ));
                        }
                    }
                    entity = Some(EntityRef::Existing(*id));
                }
                Some(_) => errors.push(format!("اسم الجهة «{entity_text}» يطابق أكثر من جهة؛ اكتب الاسم الكامل")),
                None => match sector_id {
                    Some(s) => match new_entities.get(&entity_key) {
                        Some(&first) if first != s => {
                            errors.push(format!("الجهة الجديدة «{entity_text}» مكتوبة بقطاع آخر في صف سابق"))
                        }
                        _ => {
                            new_entities.insert(entity_key.clone(), s);
                            notes.push(format!(
                                "جهة جديدة ستُضاف إلى قطاع «{}»",
                                lk.sector_names.get(&s).cloned().unwrap_or_default()
                            ));
                            entity = Some(EntityRef::New { sector_id: s, name: entity_text.clone() });
                        }
                    },
                    None if sector_text.is_empty() => errors.push(format!(
                        "الجهة «{entity_text}» غير موجودة؛ اكتب القطاع لإضافتها جهةً جديدة، أو صحّح اسمها"
                    )),
                    None => {} // the sector error is already reported
                },
            }
        }

        // Region (optional): one of the administrative regions only.
        let region_text = text::clean(&row.region);
        let region_id = if region_text.is_empty() { None } else { lk.regions.get(&normalize(&region_text)).copied() };
        if !region_text.is_empty() && region_id.is_none() {
            errors.push(unknown_region(&region_text));
        }

        // Job title: unknown titles go under "أخرى" with the text kept.
        let title_text = text::clean(&row.title);
        let mut title = None;
        if title_text.is_empty() {
            errors.push("المسمى الوظيفي مطلوب".into());
        } else {
            match lk.titles.get(&normalize(&title_text)) {
                Some(&id) if id == lk.other_title => title = Some((id, String::new())),
                Some(&id) => title = Some((id, String::new())),
                None => {
                    notes.push(format!("المسمى «{title_text}» ليس في القائمة؛ سيُسجَّل تحت «أخرى»"));
                    title = Some((lk.other_title, title_text.clone()));
                }
            }
        }

        // Contacts and duplicate detection (same mobile or email = same person).
        let mut contacts: [(&str, Option<String>); 2] = [("mobile", None), ("email", None)];
        for (kind, slot) in contacts.iter_mut() {
            let raw = if *kind == "mobile" { row.mobile.trim() } else { row.email.trim() };
            if raw.is_empty() {
                continue;
            }
            let parsed = if *kind == "mobile" { text::mobile(raw) } else { text::email(raw) };
            match parsed {
                Err(e) => errors.push(e),
                Ok(v) => {
                    let label = if *kind == "mobile" { "الجوال" } else { "البريد" };
                    if let Some((pid, name, status)) = open_contact_owner(conn, kind, &v)? {
                        let archived = if status == "archived" { " (مؤرشف)" } else { "" };
                        duplicate_msgs.push(format!("{label} مسجّل مسبقًا للشخص «{name}»{archived} رقم {pid}"));
                        duplicate_of.get_or_insert(pid);
                    } else if let Some((eid, name)) = lk
                        .waiting
                        .get(&format!("{kind}:{v}"))
                        .filter(|(eid, _)| row.entry_id.is_none_or(|own| *eid < own))
                    {
                        // An earlier waiting entry has it: this row would be the same person.
                        duplicate_msgs.push(format!("{label} مرسل للاعتماد في الإدخال رقم {eid} («{name}»)"));
                    } else if let Some(other) = seen_contacts.get(&format!("{kind}:{v}")) {
                        duplicate_msgs.push(format!("{label} مكرر مع {other} في نفس القائمة"));
                    }
                    *slot = Some(v);
                }
            }
        }
        if contacts.iter().all(|(_, v)| v.is_none()) && row.mobile.trim().is_empty() && row.email.trim().is_empty() {
            notes.push("لا جوال ولا بريد؛ لن يمكن كشف تكراره لاحقًا".into());
        }

        let status = if !errors.is_empty() {
            "error"
        } else if !duplicate_msgs.is_empty() {
            "duplicate"
        } else {
            "ready"
        };
        if status != "error" {
            // Only rows that are not errors reserve their contacts, so a later copy is the duplicate.
            for (kind, v) in &contacts {
                if let Some(v) = v {
                    seen_contacts.entry(format!("{kind}:{v}")).or_insert_with(|| row.display_name());
                }
            }
        }
        let plan = match (status, entity, title) {
            ("ready", Some(entity), Some((title_id, title_other))) => Some(Plan {
                entity,
                region_id,
                title_id,
                title_other,
                mobile: contacts[0].1.take(),
                email: contacts[1].1.take(),
            }),
            _ => None,
        };
        let mut messages = errors;
        messages.extend(duplicate_msgs);
        messages.extend(notes);
        out.push(Checked { key: row.key.clone(), status, messages, duplicate_of, person_id: None, entry_id: row.entry_id });
        plans.push(plan);
    }
    Ok((out, plans))
}

pub fn check(conn: &Connection, rows: &[InRow]) -> Result<Vec<Checked>, ApiError> {
    Ok(check_with_plans(conn, rows)?.0)
}

/// Validates again inside the write transaction and saves every "ready" row.
/// Rows with errors or duplicates are returned with their messages and are not saved.
/// `actor` is recorded as the creator of every row made (person, position, contacts, a new
/// entity) and as the author of the note's memo: the person who entered the data.
pub fn commit(tx: &Transaction, actor: Option<i64>, rows: &[InRow]) -> Result<Vec<Checked>, ApiError> {
    let (mut checked, plans) = check_with_plans(tx, rows)?;
    let mut created_entities: HashMap<String, i64> = HashMap::new();
    for (i, plan) in plans.into_iter().enumerate() {
        let Some(plan) = plan else { continue };
        let row = &rows[i];
        let entity_id = match plan.entity {
            EntityRef::Existing(id) => id,
            EntityRef::New { sector_id, name } => match created_entities.get(&normalize(&name)) {
                Some(&id) => id,
                None => {
                    tx.execute(
                        "INSERT INTO entities (sector_id, name, created_by) VALUES (?1, ?2, ?3)",
                        params![sector_id, name, actor],
                    )?;
                    let id = tx.last_insert_rowid();
                    created_entities.insert(normalize(&name), id);
                    id
                }
            },
        };
        tx.execute(
            "INSERT INTO persons (name_ar, name_en, created_by) VALUES (?1, ?2, ?3)",
            params![text::clean(&row.name_ar), text::clean(&row.name_en), actor],
        )?;
        let person_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO positions (person_id, entity_id, job_title_id, title_other, department, region_id, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![person_id, entity_id, plan.title_id, plan.title_other, text::clean(&row.department), plan.region_id, actor],
        )?;
        for (kind, value) in [("mobile", plan.mobile), ("email", plan.email)] {
            if let Some(value) = value {
                tx.execute(
                    "INSERT INTO contacts (person_id, kind, value, created_by) VALUES (?1, ?2, ?3, ?4)",
                    params![person_id, kind, value, actor],
                )?;
            }
        }
        let note = row.note.trim();
        if !note.is_empty() {
            tx.execute("INSERT INTO memos (person_id, body, author_id) VALUES (?1, ?2, ?3)", params![person_id, note, actor])?;
        }
        checked[i].status = "saved";
        checked[i].person_id = Some(person_id);
    }
    Ok(checked)
}

// ---- review queue for Excel entries (FR-06) --------------------------------------------------

/// Sends every "ready" row to the review queue (table entries) as typed. Nothing else is created.
/// Rows with errors or duplicates are returned with their messages and are not sent.
pub fn submit(tx: &Transaction, actor: Option<i64>, source: &str, rows: &[InRow]) -> Result<Vec<Checked>, ApiError> {
    let (mut checked, plans) = check_with_plans(tx, rows)?;
    for (i, plan) in plans.iter().enumerate() {
        if plan.is_none() {
            continue;
        }
        checked[i].status = "submitted";
        checked[i].entry_id = Some(insert_entry(tx, source, &rows[i], actor, "pending")?);
    }
    Ok(checked)
}

fn insert_entry(tx: &Transaction, source: &str, r: &InRow, actor: Option<i64>, status: &str) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO entries (source, line, name_ar, name_en, sector, entity, department, region, title, mobile, email, note, submitted_by, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            source,
            r.line,
            text::clean(&r.name_ar),
            text::clean(&r.name_en),
            text::clean(&r.sector),
            text::clean(&r.entity),
            text::clean(&r.department),
            text::clean(&r.region),
            text::clean(&r.title),
            r.mobile.trim(),
            r.email.trim(),
            r.note.trim(),
            actor,
            status
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

// ---- WhatsApp cards (FR-05): a draft until its sender confirms it ----------------------------

/// Saves a card read from WhatsApp as a draft of `actor`, whatever its check says, so the sender
/// can correct it. Returns the entry id and the check.
pub fn draft(tx: &Transaction, actor: i64, source: &str, row: &InRow) -> Result<(i64, Checked), ApiError> {
    let mut checked = check_own_draft(tx, row)?;
    let id = insert_entry(tx, source, row, Some(actor), "draft")?;
    checked.entry_id = Some(id);
    Ok((id, checked))
}

/// A draft is compared with every waiting entry (it is not in the queue yet, so its id does not
/// order it after them).
fn check_own_draft(conn: &Connection, row: &InRow) -> Result<Checked, ApiError> {
    let mut row = row.clone();
    let id = row.entry_id.take();
    let mut checked = check(conn, std::slice::from_ref(&row))?.pop().ok_or_else(not_found)?;
    checked.entry_id = id;
    Ok(checked)
}

/// The draft `id` of `user_id`. Anything else is refused.
fn own_draft(conn: &Connection, id: i64, user_id: i64) -> Result<InRow, ApiError> {
    let Some((row, status, submitted_by)) = entry_row(conn, id)? else { return Err(not_found()) };
    if submitted_by != Some(user_id) {
        return Err(ApiError(StatusCode::FORBIDDEN, "هذا الإدخال أرسله مستخدم آخر".into()));
    }
    if status != "draft" {
        return Err(bad("هذا الإدخال ليس بانتظار تأكيدك"));
    }
    Ok(row)
}

/// The sender sends their draft for approval. It is checked again and must be ready; otherwise
/// it stays a draft and the reasons are returned as the error.
pub fn confirm_entry(tx: &Transaction, id: i64, user_id: i64) -> Result<Checked, ApiError> {
    let row = own_draft(tx, id, user_id)?;
    let mut checked = check_own_draft(tx, &row)?;
    if checked.status != "ready" {
        return Err(bad(format!("لم تُرسل للاعتماد: {}", checked.messages.join(" · "))));
    }
    tx.execute("UPDATE entries SET status = 'pending', submitted_at = datetime('now') WHERE id = ?1", [id])?;
    checked.status = "submitted";
    Ok(checked)
}

/// The sender cancels their draft. It stays in the table as 'cancelled'.
pub fn cancel_entry(tx: &Transaction, id: i64, user_id: i64) -> Result<(), ApiError> {
    own_draft(tx, id, user_id)?;
    tx.execute("UPDATE entries SET status = 'cancelled' WHERE id = ?1", [id])?;
    Ok(())
}

/// A waiting entry as a row to check or save. None when it does not exist.
fn entry_row(conn: &Connection, id: i64) -> Result<Option<(InRow, String, Option<i64>)>, ApiError> {
    Ok(conn
        .query_row(
            "SELECT line, name_ar, name_en, sector, entity, department, region, title, mobile, email, note, status, submitted_by
             FROM entries WHERE id = ?1",
            [id],
            |r| {
                let row = InRow {
                    key: id.to_string(),
                    line: r.get(0)?,
                    name_ar: r.get(1)?,
                    name_en: r.get(2)?,
                    sector: r.get(3)?,
                    entity: r.get(4)?,
                    department: r.get(5)?,
                    region: r.get(6)?,
                    title: r.get(7)?,
                    mobile: r.get(8)?,
                    email: r.get(9)?,
                    note: r.get(10)?,
                    entry_id: Some(id),
                };
                Ok((row, r.get(11)?, r.get(12)?))
            },
        )
        .optional()?)
}

/// The check result of every waiting entry and every draft, keyed by entry id, as it would be
/// on approval (or on confirmation) now.
pub fn check_waiting(conn: &Connection) -> Result<HashMap<i64, Checked>, ApiError> {
    let ids: Vec<i64> = conn
        .prepare("SELECT id FROM entries WHERE status IN ('pending', 'draft') ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = HashMap::new();
    for id in ids {
        // One at a time, as each is approved on its own (an earlier entry is found through the
        // waiting list, not through the same batch).
        if let Some((row, status, _)) = entry_row(conn, id)? {
            let c = if status == "draft" { Some(check_own_draft(conn, &row)?) } else { check(conn, &[row])?.pop() };
            if let Some(c) = c {
                out.insert(id, c);
            }
        }
    }
    Ok(out)
}

/// Corrects one field of an entry, kept as typed: the platform admin on a waiting entry, or the
/// sender on their own draft.
pub fn edit_entry(tx: &Transaction, id: i64, field: &str, value: &str, user_id: i64, can_approve: bool) -> Result<(), ApiError> {
    if !ROW_FIELDS.contains(&field) {
        return Err(bad("هذا الحقل لا يُعدَّل"));
    }
    let Some((_, status, _)) = entry_row(tx, id)? else { return Err(not_found()) };
    if status == "draft" {
        own_draft(tx, id, user_id)?;
    } else if !can_approve {
        return Err(ApiError(StatusCode::FORBIDDEN, "ليست لديك صلاحية لهذا الإجراء".into()));
    } else if status != "pending" {
        return Err(bad("تم البت في هذا الإدخال مسبقًا"));
    }
    let value = if field == "note" { value.trim().to_string() } else { text::clean(value) };
    tx.execute(&format!("UPDATE entries SET {field} = ?1 WHERE id = ?2"), params![value, id])?;
    Ok(())
}

/// Approves a waiting entry: checks it again and saves it like a typed row, with the employee who
/// sent it as its creator. A row that is no longer ready (for example the same mobile was saved
/// meanwhile) is refused with the reasons. Returns the new person's id.
pub fn approve_entry(tx: &Transaction, id: i64, approver: Option<i64>) -> Result<i64, ApiError> {
    let Some((row, status, submitted_by)) = entry_row(tx, id)? else { return Err(not_found()) };
    if status != "pending" {
        return Err(bad("تم البت في هذا الإدخال مسبقًا"));
    }
    let result = commit(tx, submitted_by, std::slice::from_ref(&row))?.pop().ok_or_else(not_found)?;
    let Some(person_id) = result.person_id else {
        return Err(bad(format!("لا يمكن اعتماده: {}", result.messages.join(" · "))));
    };
    tx.execute(
        "UPDATE entries SET status = 'approved', decided_by = ?1, decided_at = datetime('now'), person_id = ?2 WHERE id = ?3",
        params![approver, person_id, id],
    )?;
    Ok(person_id)
}

/// Rejects a waiting entry. Nothing is created; the entry stays with the reason (assumption 17).
pub fn reject_entry(tx: &Transaction, id: i64, approver: Option<i64>, note: &str) -> Result<(), ApiError> {
    let Some((_, status, _)) = entry_row(tx, id)? else { return Err(not_found()) };
    if status != "pending" {
        return Err(bad("تم البت في هذا الإدخال مسبقًا"));
    }
    tx.execute(
        "UPDATE entries SET status = 'rejected', decided_by = ?1, decided_at = datetime('now'), decision_note = ?2 WHERE id = ?3",
        params![approver, note.trim(), id],
    )?;
    Ok(())
}

// ---- reading an uploaded file ------------------------------------------------------------

#[derive(Serialize)]
pub struct Column {
    header: String,
    field: Option<&'static str>,
}

#[derive(Serialize)]
pub struct Parsed {
    sheet: String,
    header_line: u32,
    columns: Vec<Column>,
    rows: Vec<InRow>,
    checked: Vec<Checked>,
}

fn field_for_header(header: &str) -> Option<&'static str> {
    let h = normalize(header);
    if h.is_empty() {
        return None;
    }
    HEADERS.iter().find(|(_, names)| names.iter().any(|n| normalize(n) == h)).map(|(f, _)| *f)
}

fn cell_text(c: &Data) -> String {
    match c {
        Data::Empty | Data::Error(_) => String::new(),
        Data::String(s) => s.trim().to_string(),
        // Numbers typed into Excel (mobiles) arrive as floats: 501234567.0 -> "501234567".
        Data::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", *f as i64),
        other => other.to_string().trim().to_string(),
    }
}

/// Reads the first sheet (in workbook order) that has a header row with at least two known
/// columns within its first 10 rows, then returns its rows already validated.
pub fn parse_excel(conn: &Connection, bytes: &[u8]) -> Result<Parsed, ApiError> {
    let mut wb = open_workbook_auto_from_rs(Cursor::new(bytes))
        .map_err(|e| bad(format!("تعذّرت قراءة الملف؛ تأكد أنه ملف Excel (‎.xlsx‎) ({e})")))?;
    for sheet in wb.sheet_names() {
        let Ok(range) = wb.worksheet_range(&sheet) else { continue };
        let first_line = range.start().map(|(r, _)| r).unwrap_or(0);
        for (hi, header) in range.rows().take(10).enumerate() {
            let fields: Vec<Option<&'static str>> = header.iter().map(|c| field_for_header(&cell_text(c))).collect();
            let mut distinct: Vec<&str> = fields.iter().flatten().copied().collect();
            distinct.sort();
            distinct.dedup();
            if distinct.len() < 2 {
                continue;
            }
            let columns = header
                .iter()
                .zip(&fields)
                .filter(|(c, _)| !cell_text(c).is_empty())
                .map(|(c, f)| Column { header: cell_text(c), field: *f })
                .collect();
            let mut rows = Vec::new();
            for (ri, cells) in range.rows().enumerate().skip(hi + 1) {
                let line = first_line + ri as u32 + 1;
                let mut row = InRow { key: format!("x{line}"), line: Some(line), ..Default::default() };
                for (cell, field) in cells.iter().zip(&fields) {
                    if let Some(f) = field {
                        let v = cell_text(cell);
                        if !v.is_empty() {
                            row.set(f, v);
                        }
                    }
                }
                if !row.is_empty() {
                    rows.push(row);
                }
            }
            let checked = check(conn, &rows)?;
            return Ok(Parsed { sheet, header_line: first_line + hi as u32 + 1, columns, rows, checked });
        }
    }
    Err(bad("لم يُعثر على صف عناوين معروف (مثل: الاسم، الجهة، المسمى الوظيفي، الجوال). استخدم القالب."))
}

// ---- template and export -----------------------------------------------------------------

fn header_of(field: &str) -> &'static str {
    HEADERS.iter().find(|(f, _)| *f == field).map(|(_, names)| names[0]).unwrap_or("")
}

fn xlsx_err(e: XlsxError) -> ApiError {
    eprintln!("xlsx error: {e}");
    ApiError(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "تعذّر إنشاء ملف Excel".into())
}

/// Header row of every .xlsx the app writes: navy fill with white bold text and lavender
/// borders, like the tables in the project documents (colours read from those PDFs).
fn header_format() -> Format {
    Format::new()
        .set_bold()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(0x1E0070))
        .set_border(FormatBorder::Thin)
        .set_border_color(Color::RGB(0xE7DDF2))
}

/// Builds the upload template (empty) or an export of the current active contacts, in the same
/// column layout, plus a lists sheet that feeds the dropdowns.
pub fn workbook(conn: &Connection, with_data: bool) -> Result<Vec<u8>, ApiError> {
    build_workbook(conn, with_data).map_err(|e| match e {
        BuildError::Db(e) => e,
        BuildError::Xlsx(e) => xlsx_err(e),
    })
}

enum BuildError {
    Db(ApiError),
    Xlsx(XlsxError),
}
impl From<XlsxError> for BuildError {
    fn from(e: XlsxError) -> Self {
        BuildError::Xlsx(e)
    }
}
impl From<rusqlite::Error> for BuildError {
    fn from(e: rusqlite::Error) -> Self {
        BuildError::Db(e.into())
    }
}

fn build_workbook(conn: &Connection, with_data: bool) -> Result<Vec<u8>, BuildError> {
    let header_fmt = header_format();
    let text_fmt = Format::new().set_num_format("@");
    let col = |field: &str| TEMPLATE_FIELDS.iter().position(|f| *f == field).unwrap() as u16;

    // Lists sheet.
    let one_col = |sql: &str| -> rusqlite::Result<Vec<String>> {
        conn.prepare(sql)?.query_map([], |r| r.get(0))?.collect()
    };
    let sectors = one_col("SELECT name FROM sectors ORDER BY sort_order")?;
    let entities = one_col("SELECT name FROM entities WHERE status = 'active' ORDER BY name")?;
    let titles = one_col("SELECT name FROM job_titles WHERE active = 1 ORDER BY is_other, sort_order, name")?;
    let regions = one_col("SELECT name FROM regions ORDER BY sort_order")?;
    let mut lists = Worksheet::new();
    lists.set_name(LISTS_SHEET)?.set_right_to_left(true);
    let list_columns = [("القطاعات", &sectors), ("الجهات", &entities), ("المسميات الوظيفية", &titles), ("المناطق الإدارية", &regions)];
    for (c, (title, values)) in list_columns.iter().enumerate() {
        lists.write_string_with_format(0, c as u16, *title, &header_fmt)?;
        lists.set_column_width(c as u16, 40)?;
        for (r, v) in values.iter().enumerate() {
            lists.write_string(r as u32 + 1, c as u16, v)?;
        }
    }

    // Contacts sheet.
    let mut ws = Worksheet::new();
    ws.set_name(CONTACTS_SHEET)?.set_right_to_left(true);
    for (c, field) in TEMPLATE_FIELDS.iter().enumerate() {
        ws.write_string_with_format(0, c as u16, header_of(field), &header_fmt)?;
        ws.set_column_width(c as u16, 24)?;
    }
    ws.set_column_format(col("mobile"), &text_fmt)?;
    ws.set_freeze_panes(1, 0)?;

    // Dropdowns. The entity list only warns, so a new entity can still be typed (with its sector).
    // Sector and region are closed lists.
    let last_row = 5000;
    for (field, list_col, values, style) in [
        ("sector", "A", &sectors, DataValidationErrorStyle::Stop),
        ("entity", "B", &entities, DataValidationErrorStyle::Information),
        ("title", "C", &titles, DataValidationErrorStyle::Information),
        ("region", "D", &regions, DataValidationErrorStyle::Stop),
    ] {
        if values.is_empty() {
            continue;
        }
        let range = format!("='{LISTS_SHEET}'!${list_col}$2:${list_col}${}", values.len() + 1);
        let dv = DataValidation::new().allow_list_formula(Formula::new(range)).set_error_style(style);
        ws.add_data_validation(1, col(field), last_row, col(field), &dv)?;
    }

    if with_data {
        let data = rows_json(
            conn,
            "SELECT p.name_ar, p.name_en, s.name AS sector, e.name AS entity, pos.department, rg.name AS region,
                    CASE WHEN jt.is_other = 1 AND pos.title_other <> '' THEN pos.title_other ELSE jt.name END AS title,
                    (SELECT value FROM contacts c WHERE c.person_id = p.id AND c.kind = 'mobile' AND c.valid_to IS NULL ORDER BY c.id DESC LIMIT 1) AS mobile,
                    (SELECT value FROM contacts c WHERE c.person_id = p.id AND c.kind = 'email' AND c.valid_to IS NULL ORDER BY c.id DESC LIMIT 1) AS email
             FROM persons p
             LEFT JOIN positions pos ON pos.person_id = p.id AND pos.ended_on IS NULL
             LEFT JOIN entities e ON e.id = pos.entity_id
             LEFT JOIN sectors s ON s.id = e.sector_id
             LEFT JOIN job_titles jt ON jt.id = pos.job_title_id
             LEFT JOIN regions rg ON rg.id = pos.region_id
             WHERE p.status = 'active' ORDER BY s.sort_order, e.name, p.name_ar",
            [],
        )?;
        for (r, row) in data.iter().enumerate() {
            for (c, field) in TEMPLATE_FIELDS.iter().enumerate() {
                let mut v = row.get(*field).and_then(|v| v.as_str()).unwrap_or("").to_string();
                if *field == "mobile" {
                    v = text::display_mobile(&v);
                }
                if !v.is_empty() {
                    ws.write_string(r as u32 + 1, c as u16, &v)?;
                }
            }
        }
    }

    let mut wb = Workbook::new();
    wb.push_worksheet(ws);
    wb.push_worksheet(lists);
    Ok(wb.save_to_buffer()?)
}

/// Any table shown in the app, downloaded as it is on screen: the visible columns and the rows
/// left after the user's sorting and filtering. One right-to-left sheet with a frozen header row
/// and Excel's own filter buttons. Numbers stay numbers; everything else is written as text.
pub fn sheet_workbook(title: &str, columns: &[String], rows: &[Vec<serde_json::Value>]) -> Result<Vec<u8>, ApiError> {
    build_sheet(title, columns, rows).map_err(xlsx_err)
}

fn build_sheet(title: &str, columns: &[String], rows: &[Vec<serde_json::Value>]) -> Result<Vec<u8>, XlsxError> {
    use serde_json::Value;
    let header_fmt = header_format();
    let mut ws = Worksheet::new();
    ws.set_name(sheet_name(title))?.set_right_to_left(true);
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for (c, h) in columns.iter().enumerate() {
        ws.write_string_with_format(0, c as u16, h, &header_fmt)?;
    }
    for (r, row) in rows.iter().enumerate() {
        let r = r as u32 + 1;
        for (c, v) in row.iter().enumerate().take(columns.len()) {
            let col = c as u16;
            let shown = match v {
                Value::Null => String::new(),
                Value::Number(n) => {
                    if let Some(f) = n.as_f64() {
                        ws.write_number(r, col, f)?;
                    }
                    n.to_string()
                }
                Value::Bool(b) => {
                    ws.write_boolean(r, col, *b)?;
                    b.to_string()
                }
                Value::String(s) => {
                    if !s.is_empty() {
                        ws.write_string(r, col, s)?;
                    }
                    s.clone()
                }
                other => {
                    let s = other.to_string();
                    ws.write_string(r, col, &s)?;
                    s
                }
            };
            // Width follows the longest line in the column, within limits.
            let longest = shown.lines().map(|l| l.chars().count()).max().unwrap_or(0);
            widths[c] = widths[c].max(longest);
        }
    }
    for (c, w) in widths.iter().enumerate() {
        ws.set_column_width(c as u16, (*w as f64 + 3.0).clamp(8.0, 60.0))?;
    }
    if !columns.is_empty() {
        ws.set_freeze_panes(1, 0)?;
        ws.autofilter(0, 0, rows.len() as u32, columns.len() as u16 - 1)?;
    }
    let mut wb = Workbook::new();
    wb.push_worksheet(ws);
    wb.save_to_buffer()
}

/// Excel sheet names: at most 31 characters, none of [ ] : * ? / \, not starting or ending with '.
fn sheet_name(title: &str) -> String {
    let cleaned: String = title.chars().filter(|c| !matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\')).collect();
    let name: String = cleaned.trim().trim_matches('\'').chars().take(31).collect();
    let name = name.trim().to_string();
    if name.is_empty() { "Sheet1".to_string() } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{open, write};

    fn row(key: &str, name: &str, sector: &str, entity: &str, title: &str, mobile: &str, email: &str) -> InRow {
        InRow {
            key: key.into(),
            name_ar: name.into(),
            sector: sector.into(),
            entity: entity.into(),
            title: title.into(),
            mobile: mobile.into(),
            email: email.into(),
            ..Default::default()
        }
    }

    #[test]
    fn check_and_commit() {
        let mut c = open(":memory:", true).unwrap();
        let rows = vec![
            // existing entity matched through normalisation (ة/ه) and an alias
            row("a", "شخص أول", "", "شركة الطاقه التجريبية", "الرئيس التنفيذي", "0555555501", ""),
            row("b", "شخص ثان", "", "Demo Telecom", "مستشار", "", "x@example.com"),
            // new entity with a sector given (by number)
            row("c", "شخص ثالث", "8", "شركة جديدة", "مدير المشاريع", "0555555503", ""),
            // duplicate of demo person 1 (mobile 966500000001)
            row("d", "مكرر", "", "مستشفى تجريبي", "مدير المشاريع", "+966 500000001", ""),
            // duplicate of row a inside the same list
            row("e", "مكرر داخلي", "", "مستشفى تجريبي", "مدير المشاريع", "555555501", ""),
            // errors: unknown entity without sector, missing title, bad email
            row("f", "خطأ", "", "جهة غير معروفة", "", "", "bad-email"),
            row("g", "", "", "", "", "", ""),
        ];
        let checked = check(&c, &rows).unwrap();
        let status: Vec<&str> = checked.iter().map(|r| r.status).collect();
        assert_eq!(status, vec!["ready", "ready", "ready", "duplicate", "duplicate", "error", "error"], "{checked:#?}");
        assert_eq!(checked[3].duplicate_of, Some(1));
        assert!(checked[1].messages.iter().any(|m| m.contains("أخرى")));
        assert!(checked[2].messages.iter().any(|m| m.contains("جهة جديدة")));
        assert_eq!(checked[5].messages.len(), 3, "{:?}", checked[5].messages);

        let saved = write(&mut c, Some(2), "excel", |tx, actor| commit(tx, actor, &rows)).unwrap();
        let saved_n = saved.iter().filter(|r| r.status == "saved").count();
        assert_eq!(saved_n, 3);
        let (persons, new_entity, other_text): (i64, i64, String) = c
            .query_row(
                "SELECT (SELECT count(*) FROM persons),
                        (SELECT count(*) FROM entities WHERE name = 'شركة جديدة' AND sector_id = 8),
                        (SELECT title_other FROM positions WHERE person_id = ?1)",
                [saved[1].person_id.unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((persons, new_entity, other_text.as_str()), (8, 1, "مستشار"));
        // Saving the same rows again: everything that was saved is now a duplicate.
        let again = check(&c, &rows[..3]).unwrap();
        assert!(again.iter().all(|r| r.status == "duplicate" || r.person_id.is_none()));
        assert_eq!(again[0].status, "duplicate");
    }

    #[test]
    fn sheet_roundtrip() {
        use serde_json::json;
        let cols = vec!["الاسم".to_string(), "الأشخاص".to_string(), "الجوال".to_string()];
        let rows = vec![vec![json!("أحمد"), json!(3), json!("0500000001")], vec![json!(""), json!(null), json!("x")]];
        let bytes = sheet_workbook("نتائج: البحث/1", &cols, &rows).unwrap();
        let mut wb = open_workbook_auto_from_rs(Cursor::new(bytes)).unwrap();
        assert_eq!(wb.sheet_names(), vec!["نتائج البحث1".to_string()]);
        let range = wb.worksheet_range("نتائج البحث1").unwrap();
        assert_eq!(range.get((0, 1)), Some(&Data::String("الأشخاص".into())));
        assert_eq!(range.get((1, 1)), Some(&Data::Float(3.0)));
        // a mobile stays text, so its leading zero is kept
        assert_eq!(range.get((1, 2)), Some(&Data::String("0500000001".into())));
        assert_eq!(range.get((2, 0)), Some(&Data::Empty));
        assert_eq!(sheet_name("  "), "Sheet1");
        assert_eq!(sheet_name(&"ا".repeat(40)).chars().count(), 31);
    }

    #[test]
    fn template_roundtrip() {
        let c = open(":memory:", true).unwrap();
        let bytes = workbook(&c, true).unwrap();
        let parsed = parse_excel(&c, &bytes).unwrap();
        assert_eq!(parsed.sheet, CONTACTS_SHEET);
        assert_eq!(parsed.rows.len(), 5);
        // the exported people already exist: those with a mobile or email are duplicates
        assert!(parsed.checked.iter().all(|r| r.status == "duplicate"), "{:#?}", parsed.checked);
        assert!(parsed.columns.iter().all(|col| col.field.is_some()));
        // The region column (CR-01) goes out and comes back: 4 demo people have one.
        assert_eq!(parsed.rows.iter().filter(|r| !r.region.is_empty()).count(), 4);
        assert!(parsed.rows.iter().any(|r| r.region == "المنطقة الشرقية"));
    }
}
