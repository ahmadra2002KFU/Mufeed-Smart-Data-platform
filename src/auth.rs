//! Sign-in, sessions and permissions (FR-01 and section 10 of the detailed document).
//!
//! - Sign-in name: the user's email (lower case, see text::email). Password: Argon2id, in
//!   the table user_credentials. Its hash is never logged and never sent to a page.
//! - Session: a random token in an HttpOnly cookie. Only its SHA-256 is stored (table sessions).
//!   Every request reads the user again, so disabling an account or changing a role works at once.
//! - Every API handler takes a `User` (or `AnyUser`) and checks a `Perm`. `guard_pages` keeps
//!   signed-out people away from the pages, but the API checks are the real protection.

use axum::{
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::db::{ApiError, Db, bad, lock, not_found, write};
use crate::text;

pub const COOKIE: &str = "sd_session";
/// The roles of section 10, as stored in users.role.
pub const ROLES: &[&str] = &["user", "account_manager", "crm", "executive", "admin"];
pub const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 128;
const TEMP_PASSWORD_LEN: usize = 12;
/// Wrong passwords in a row before the email is locked, and for how long.
const MAX_FAILS: u32 = 5;
const LOCK_FOR: Duration = Duration::from_secs(15 * 60);

// ---- permissions ----------------------------------------------------------------------------

/// One value per row of the permissions table in section 10 (plus archive, assumption #13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Perm {
    /// Browse, search and download.
    Browse,
    /// Add contacts (grid, Excel) and edit a person's name, mobile and email.
    AddContact,
    /// Read and write memos.
    Memo,
    RequestTransfer,
    ConsultantCount,
    ConsultantNames,
    ManageConsultants,
    /// Approve transfer requests and Excel entries (FR-06).
    Approve,
    /// Archive and restore persons.
    Archive,
    /// Manage users, sectors, entities and job titles.
    Admin,
}

impl Perm {
    pub const ALL: [Perm; 10] = [
        Perm::Browse,
        Perm::AddContact,
        Perm::Memo,
        Perm::RequestTransfer,
        Perm::ConsultantCount,
        Perm::ConsultantNames,
        Perm::ManageConsultants,
        Perm::Approve,
        Perm::Archive,
        Perm::Admin,
    ];

    /// Name sent to the pages (in /api/me) so they can hide what the user cannot do.
    pub fn key(self) -> &'static str {
        match self {
            Perm::Browse => "browse",
            Perm::AddContact => "add_contact",
            Perm::Memo => "memo",
            Perm::RequestTransfer => "request_transfer",
            Perm::ConsultantCount => "consultant_count",
            Perm::ConsultantNames => "consultant_names",
            Perm::ManageConsultants => "manage_consultants",
            Perm::Approve => "approve",
            Perm::Archive => "archive",
            Perm::Admin => "admin",
        }
    }
}

/// Who may do what: the permissions table of section 10 of the detailed document.
/// Hard delete is not here because nobody may do it (the database refuses it).
pub fn allowed(role: &str, perm: Perm) -> bool {
    if !ROLES.contains(&role) {
        return false;
    }
    match perm {
        Perm::Browse | Perm::AddContact | Perm::Memo | Perm::RequestTransfer | Perm::ConsultantCount => true,
        Perm::ConsultantNames => matches!(role, "crm" | "executive" | "admin"),
        Perm::ManageConsultants => matches!(role, "crm" | "admin"),
        Perm::Approve | Perm::Archive | Perm::Admin => role == "admin",
    }
}

// ---- the signed-in user ---------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub role: String,
    /// Signed in with a temporary password that has not been changed yet.
    pub must_change: bool,
    pub session_id: i64,
}

impl User {
    pub fn can(&self, perm: Perm) -> bool {
        allowed(&self.role, perm)
    }

    pub fn need(&self, perm: Perm) -> Result<(), ApiError> {
        if self.can(perm) { Ok(()) } else { Err(ApiError(StatusCode::FORBIDDEN, "ليست لديك صلاحية لهذا الإجراء".into())) }
    }
}

/// A signed-in user, also one who must still change a temporary password.
/// Only for /api/me, changing the password and signing out.
pub struct AnyUser(pub User);

fn signed_out() -> ApiError {
    ApiError(StatusCode::UNAUTHORIZED, "يلزم تسجيل الدخول".into())
}

fn session_user(headers: &HeaderMap, db: &Db) -> Result<User, ApiError> {
    let token = cookie_token(headers).ok_or_else(signed_out)?;
    user_for_token(&lock(db), &token)?.ok_or_else(signed_out)
}

impl FromRequestParts<Db> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, db: &Db) -> Result<Self, Self::Rejection> {
        let user = session_user(&parts.headers, db)?;
        if user.must_change {
            return Err(ApiError(StatusCode::FORBIDDEN, "غيّر كلمة المرور المؤقتة أولًا".into()));
        }
        Ok(user)
    }
}

impl FromRequestParts<Db> for AnyUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, db: &Db) -> Result<Self, Self::Rejection> {
        Ok(AnyUser(session_user(&parts.headers, db)?))
    }
}

/// The user of an open session: not ended, not expired, account active.
pub fn user_for_token(c: &Connection, token: &str) -> rusqlite::Result<Option<User>> {
    c.query_row(
        "SELECT u.id, u.name, u.role, coalesce(k.must_change, 1), s.id
         FROM sessions s JOIN users u ON u.id = s.user_id LEFT JOIN user_credentials k ON k.user_id = u.id
         WHERE s.token_hash = ?1 AND s.ended_at IS NULL AND s.expires_at > datetime('now') AND u.status = 'active'",
        [token_hash(token)],
        |r| {
            Ok(User {
                id: r.get(0)?,
                name: r.get(1)?,
                role: r.get(2)?,
                must_change: r.get::<_, i64>(3)? == 1,
                session_id: r.get(4)?,
            })
        },
    )
    .optional()
}

/// What the pages need to know about the signed-in user.
pub fn me_json(c: &Connection, user: &User) -> rusqlite::Result<Value> {
    let managed: Vec<i64> = c
        .prepare("SELECT id FROM sectors WHERE account_manager_id = ?1 ORDER BY sort_order")?
        .query_map([user.id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({
        "id": user.id,
        "name": user.name,
        "role": user.role,
        "must_change": user.must_change,
        "perms": Perm::ALL.iter().filter(|p| user.can(**p)).map(|p| p.key()).collect::<Vec<_>>(),
        "managed_sectors": managed,
    }))
}

// ---- cookies and tokens ---------------------------------------------------------------------

pub fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .filter(|t| !t.is_empty())
        .map(String::from)
}

/// SESSION_HOURS (default 12): how long a sign-in lasts.
fn session_hours() -> i64 {
    std::env::var("SESSION_HOURS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|h| (1..=24 * 30).contains(h))
        .unwrap_or(12)
}

/// COOKIE_SECURE=1 when the server is reached over HTTPS: the browser then sends the cookie
/// over HTTPS only. Off by default because the prototype runs over plain HTTP.
fn cookie_flags() -> &'static str {
    let secure = std::env::var("COOKIE_SECURE").is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    if secure { "; Path=/; HttpOnly; SameSite=Lax; Secure" } else { "; Path=/; HttpOnly; SameSite=Lax" }
}

pub fn session_cookie(token: &str) -> String {
    format!("{COOKIE}={token}{}; Max-Age={}", cookie_flags(), session_hours() * 3600)
}

pub fn clear_cookie() -> String {
    format!("{COOKIE}={}; Max-Age=0", cookie_flags())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn random_bytes(buf: &mut [u8]) -> Result<(), ApiError> {
    getrandom::fill(buf).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "تعذّر توليد رقم عشوائي".into()))
}

fn new_token() -> Result<String, ApiError> {
    let mut b = [0u8; 32];
    random_bytes(&mut b)?;
    Ok(hex(&b))
}

// ---- passwords ------------------------------------------------------------------------------

/// A random temporary password. Letters and digits that cannot be confused (no I, l, O, o, 0, 1),
/// so it can be read out or copied by hand.
pub fn temp_password() -> Result<String, ApiError> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    // Bytes at or above `limit` are skipped so that every character is equally likely.
    let limit = 256 - 256 % ALPHABET.len();
    let mut out = String::with_capacity(TEMP_PASSWORD_LEN);
    let mut buf = [0u8; 64];
    while out.len() < TEMP_PASSWORD_LEN {
        random_bytes(&mut buf)?;
        for b in buf.iter().map(|b| *b as usize).filter(|b| *b < limit) {
            if out.len() < TEMP_PASSWORD_LEN {
                out.push(ALPHABET[b % ALPHABET.len()] as char);
            }
        }
    }
    Ok(out)
}

pub fn hash_password(password: &str) -> Result<String, ApiError> {
    use argon2::{Argon2, password_hash::PasswordHasher};
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "تعذّر حفظ كلمة المرور".into()))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    use argon2::{
        Argon2,
        password_hash::{PasswordVerifier, phc::PasswordHash},
    };
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

pub fn check_new_password(password: &str) -> Result<(), ApiError> {
    let n = password.chars().count();
    if n < MIN_PASSWORD {
        return Err(bad(format!("كلمة المرور الجديدة يجب أن تكون {MIN_PASSWORD} أحرف على الأقل")));
    }
    if n > MAX_PASSWORD {
        return Err(bad(format!("كلمة المرور أطول من {MAX_PASSWORD} حرفًا")));
    }
    Ok(())
}

/// Saves a password hash (insert or replace). must_change = true for a temporary password.
pub fn store_password(c: &Connection, user_id: i64, hash: &str, must_change: bool, by: Option<i64>) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO user_credentials (user_id, password_hash, must_change, changed_by) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(user_id) DO UPDATE SET password_hash = excluded.password_hash, must_change = excluded.must_change,
                                            changed_at = datetime('now'), changed_by = excluded.changed_by",
        params![user_id, hash, must_change as i64, by],
    )?;
    Ok(())
}

/// Ends a user's open sessions, except `keep` (the session making the change).
pub fn end_sessions(c: &Connection, user_id: i64, keep: Option<i64>) -> rusqlite::Result<usize> {
    c.execute(
        "UPDATE sessions SET ended_at = datetime('now') WHERE user_id = ?1 AND ended_at IS NULL AND id IS NOT ?2",
        params![user_id, keep],
    )
}

// ---- sign in and out ------------------------------------------------------------------------

#[derive(Default)]
struct Tries {
    fails: u32,
    locked_until: Option<Instant>,
}

/// Wrong-password counts per email, kept in memory (a restart clears them).
static TRIES: LazyLock<Mutex<HashMap<String, Tries>>> = LazyLock::new(Default::default);

fn tries() -> MutexGuard<'static, HashMap<String, Tries>> {
    TRIES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn check_locked(key: &str) -> Result<(), ApiError> {
    let now = Instant::now();
    if let Some(until) = tries().get(key).and_then(|t| t.locked_until).filter(|u| *u > now) {
        let minutes = (until - now).as_secs().div_ceil(60);
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            format!("محاولات دخول خاطئة كثيرة لهذا البريد. حاول بعد {minutes} دقيقة"),
        ));
    }
    Ok(())
}

fn record_failure(key: &str) {
    let now = Instant::now();
    let mut map = tries();
    if map.len() > 10_000 {
        map.retain(|_, t| t.locked_until.is_some_and(|u| u > now));
    }
    let t = map.entry(key.to_string()).or_default();
    if t.locked_until.is_some_and(|u| u <= now) {
        *t = Tries::default();
    }
    t.fails += 1;
    if t.fails >= MAX_FAILS {
        t.locked_until = Some(now + LOCK_FOR);
    }
}

/// Checked when the email is unknown, so a wrong email and a wrong password take the same time.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| hash_password("not a real password").unwrap_or_default());

/// Checks email and password and opens a session. Returns the cookie token and the user.
/// A wrong email, a wrong password and a disabled account all get the same answer.
pub fn sign_in(db: &Db, email: &str, password: &str) -> Result<(String, User), ApiError> {
    let wrong = || ApiError(StatusCode::UNAUTHORIZED, "البريد الإلكتروني أو كلمة المرور غير صحيحة".into());
    let key = text::email(email).unwrap_or_else(|_| email.trim().to_lowercase());
    check_locked(&key)?;
    let found: Option<(i64, String, Option<String>)> = lock(db)
        .query_row(
            "SELECT u.id, u.status, k.password_hash FROM users u LEFT JOIN user_credentials k ON k.user_id = u.id
             WHERE u.email = ?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let hash = found.as_ref().and_then(|f| f.2.clone()).unwrap_or_else(|| DUMMY_HASH.clone());
    let password_ok = verify_password(password, &hash);
    let user_id = match found {
        Some((id, status, Some(_))) if password_ok && status == "active" => id,
        _ => {
            record_failure(&key);
            return Err(wrong());
        }
    };
    tries().remove(&key);
    let token = new_token()?;
    let c = lock(db);
    c.execute(
        "INSERT INTO sessions (user_id, token_hash, expires_at) VALUES (?1, ?2, datetime('now', ?3))",
        params![user_id, token_hash(&token), format!("+{} hours", session_hours())],
    )?;
    let user = user_for_token(&c, &token)?.ok_or_else(wrong)?;
    Ok((token, user))
}

/// Ends the session of this request, if there is one.
pub fn sign_out(db: &Db, headers: &HeaderMap) -> Result<(), ApiError> {
    if let Some(token) = cookie_token(headers) {
        lock(db).execute(
            "UPDATE sessions SET ended_at = datetime('now') WHERE token_hash = ?1 AND ended_at IS NULL",
            [token_hash(&token)],
        )?;
    }
    Ok(())
}

/// The user's own change. Other sessions of the user end; this one stays.
pub fn change_password(db: &Db, user: &User, current: &str, new: &str) -> Result<(), ApiError> {
    check_new_password(new)?;
    if new == current {
        return Err(bad("اختر كلمة مرور مختلفة عن الحالية"));
    }
    let hash: Option<String> = lock(db)
        .query_row("SELECT password_hash FROM user_credentials WHERE user_id = ?1", [user.id], |r| r.get(0))
        .optional()?;
    if !hash.is_some_and(|h| verify_password(current, &h)) {
        return Err(bad("كلمة المرور الحالية غير صحيحة"));
    }
    let new_hash = hash_password(new)?;
    let mut c = lock(db);
    write(&mut c, Some(user.id), "account", |tx, actor| {
        store_password(tx, user.id, &new_hash, false, actor)?;
        end_sessions(tx, user.id, Some(user.session_id))?;
        Ok(())
    })
}

/// The platform admin gives a user a new temporary password. All the user's sessions end.
pub fn reset_password(db: &Db, admin: &User, user_id: i64) -> Result<String, ApiError> {
    let temp = temp_password()?;
    let hash = hash_password(&temp)?;
    let mut c = lock(db);
    write(&mut c, Some(admin.id), "admin", |tx, actor| {
        let email: Option<Option<String>> =
            tx.query_row("SELECT email FROM users WHERE id = ?1", [user_id], |r| r.get(0)).optional()?;
        match email {
            None => return Err(not_found()),
            Some(m) if m.as_deref().unwrap_or_default().is_empty() => {
                return Err(bad("أضف بريدًا إلكترونيًا لهذا المستخدم أولًا؛ البريد هو اسم الدخول"));
            }
            Some(_) => {}
        }
        store_password(tx, user_id, &hash, true, actor)?;
        end_sessions(tx, user_id, None)?;
        Ok(())
    })?;
    Ok(temp)
}

// ---- start-up: first admin and demo sign-ins -------------------------------------------------

/// `--admin <email>`: makes the user with this email an active platform admin (creating the
/// user if there is none) and gives a new temporary password. Returns (name, temporary password).
pub fn bootstrap_admin(conn: &mut Connection, raw_email: &str) -> Result<(String, String), ApiError> {
    let email = text::email(raw_email).map_err(bad)?;
    let temp = temp_password()?;
    let hash = hash_password(&temp)?;
    let name = write(conn, None, "setup", |tx, _| {
        let found: Option<(i64, String)> = tx
            .query_row("SELECT id, name FROM users WHERE email = ?1", [&email], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (id, name) = match found {
            Some((id, name)) => {
                tx.execute("UPDATE users SET role = 'admin', status = 'active' WHERE id = ?1", [id])?;
                (id, name)
            }
            None => {
                let name = "مدير المنصة".to_string();
                tx.execute("INSERT INTO users (name, email, role) VALUES (?1, ?2, 'admin')", params![name, email])?;
                (tx.last_insert_rowid(), name)
            }
        };
        store_password(tx, id, &hash, true, None)?;
        end_sessions(tx, id, None)?;
        Ok(name)
    })?;
    Ok((name, temp))
}

/// `--set-password <email|all>`: the operator, on the server, gives one user (or every active user
/// with an email, for `all`) a password they keep: no change is asked at sign-in. Each user gets
/// a separate hash, and their open sessions end. Only empty and too-long passwords are refused;
/// the 8-character rule applies to passwords users choose in the app (main.rs warns when shorter).
/// Returns the emails that got the password.
pub fn set_password(conn: &mut Connection, target: &str, password: &str) -> Result<Vec<String>, ApiError> {
    let n = password.chars().count();
    if n == 0 {
        return Err(bad("كلمة المرور فارغة"));
    }
    if n > MAX_PASSWORD {
        return Err(bad(format!("كلمة المرور أطول من {MAX_PASSWORD} حرفًا")));
    }
    write(conn, None, "setup", |tx, _| {
        let users: Vec<(i64, String)> = if target.trim() == "all" {
            tx.prepare(
                "SELECT id, email FROM users WHERE status = 'active' AND coalesce(email, '') <> '' ORDER BY id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
        } else {
            let email = text::email(target).map_err(bad)?;
            let found: Option<(i64, String)> = tx
                .query_row("SELECT id, status FROM users WHERE email = ?1", [&email], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            match found {
                None => return Err(bad(format!("لا يوجد مستخدم بالبريد {email}"))),
                Some((_, status)) if status != "active" => {
                    return Err(bad(format!("حساب {email} موقوف؛ فعّله من صفحة الإدارة أولًا")));
                }
                Some((id, _)) => vec![(id, email)],
            }
        };
        if users.is_empty() {
            return Err(bad("لا يوجد مستخدم فعّال له بريد إلكتروني"));
        }
        for (id, _) in &users {
            store_password(tx, *id, &hash_password(password)?, false, None)?;
            end_sessions(tx, *id, None)?;
        }
        Ok(users.into_iter().map(|(_, email)| email).collect())
    })
}

/// With --demo: every active user that has an email but no password yet gets a temporary one.
/// Returns (email, name, role, temporary password) for the console.
pub fn demo_sign_ins(conn: &mut Connection) -> Result<Vec<(String, String, String, String)>, ApiError> {
    let users: Vec<(i64, String, String, String)> = conn
        .prepare(
            "SELECT u.id, u.name, u.email, u.role FROM users u
             WHERE u.status = 'active' AND coalesce(u.email, '') <> ''
               AND NOT EXISTS (SELECT 1 FROM user_credentials k WHERE k.user_id = u.id)
             ORDER BY u.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, name, email, role) in users {
        let temp = temp_password()?;
        let hash = hash_password(&temp)?;
        write(conn, None, "seed", |tx, _| Ok(store_password(tx, id, &hash, true, None)?))?;
        out.push((email, name, role, temp));
    }
    Ok(out)
}

/// True when at least one active platform admin has an email and a password.
pub fn admin_can_sign_in(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT count(*) > 0 FROM users u JOIN user_credentials k ON k.user_id = u.id
         WHERE u.role = 'admin' AND u.status = 'active' AND coalesce(u.email, '') <> ''",
        [],
        |r| r.get(0),
    )
}

// ---- pages ----------------------------------------------------------------------------------

/// Pages that need more than being signed in.
const PAGE_PERMS: &[(&str, Perm)] = &[("/admin.html", Perm::Admin), ("/consultants.html", Perm::ConsultantNames)];

/// Pages (/ and *.html) need a session; login.html is open to all. A user who must change a
/// temporary password is sent to that step; a page the role may not open sends them home.
/// Scripts, styles and images stay public: they hold no data (the code is public anyway).
pub async fn guard_pages(State(db): State<Db>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_ascii_lowercase();
    let is_page = path == "/" || path.ends_with(".html") || path.ends_with(".htm");
    if !is_page || path == "/login.html" {
        return next.run(req).await;
    }
    let user = cookie_token(req.headers()).and_then(|t| user_for_token(&lock(&db), &t).ok().flatten());
    match user {
        None => {
            let here = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/");
            Redirect::to(&format!("/login.html?next={}", url_encode(here))).into_response()
        }
        Some(u) if u.must_change => Redirect::to("/login.html?change=1").into_response(),
        Some(u) if PAGE_PERMS.iter().any(|(page, perm)| *page == path && !u.can(*perm)) => Redirect::to("/").into_response(),
        Some(_) => next.run(req).await,
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}
