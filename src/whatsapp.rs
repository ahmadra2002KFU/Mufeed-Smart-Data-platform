//! Business cards over WhatsApp (FR-05), through Bevatel. Decision #25 and the plan:
//! Claude Docs/whatsapp-plan.md.
//!
//! Bevatel's chat is Chatwoot 2.18.0. Its account webhook posts every message of the account to
//! `POST /api/whatsapp/bevatel/{secret}`. Chatwoot 2.18 does not sign webhooks, waits 5 seconds
//! and never retries, so the route answers at once and works in the background, and nothing in
//! the notification is trusted beyond its ids:
//!
//! 1. Only an incoming message in the configured inbox (the IT support number), in a conversation
//!    assigned to the configured team («دليل العملاء»), is looked at.
//! 2. The conversation and the message are read back from Bevatel's API with our token.
//! 3. The sender's number must be the mobile of an active platform user. Any other number gets
//!    nothing: no reply, no stored data, no model call (the reworded acceptance criterion).
//! 4. A photo is read by the reader chosen with `CARD_READER`: OmniRoute, an OpenAI-compatible
//!    gateway (decision #26, the default), or the internal reader on this server, which sends the
//!    photo nowhere (decision #34, src/card_reader.rs). It is saved as a draft entry of the sender
//!    (source `whatsapp`), checked like an Excel row. The reply lists what was read: «1» sends it
//!    for approval, «2» cancels it, a link corrects it.
//!
//! Settings are environment variables (none of them in the code); see `Config::from_env`.

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use base64::Engine;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auth::{self, Perm};
use crate::card_reader;
use crate::db::{ApiError, Db, lock, write};
use crate::rows::{self, InRow};
use crate::text;

/// Largest photo accepted (WhatsApp sends images of a few hundred KB; the model limit is higher).
const MAX_PHOTO: usize = 10 * 1024 * 1024;
/// Shortest webhook secret accepted: it is the only proof that a call comes from Bevatel.
const MIN_SECRET: usize = 24;

// ---- settings -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Config {
    /// The secret part of the webhook address.
    pub secret: String,
    /// Bevatel's chat address, for example https://chat.bevatel.com (no trailing slash).
    pub bevatel_url: String,
    pub account_id: i64,
    /// The inbox of the WhatsApp number used (the IT support number).
    pub inbox_id: i64,
    /// The team the menu option assigns: only its conversations are handled.
    pub team_id: i64,
    /// Access token of the Bevatel user made for the platform.
    pub bevatel_token: String,
    /// What reads the card photos.
    pub reader: CardReader,
    /// The platform's public address, for the correction link in replies.
    pub public_url: String,
    /// After «1» or «2»: take the conversation off the team and resolve it, so the sender's next
    /// message reaches the IT menu again.
    pub close_when_done: bool,
}

/// The card reader (`CARD_READER`).
#[derive(Clone, Debug)]
pub enum CardReader {
    /// `omniroute` (the default): OmniRoute, an OpenAI-compatible gateway (decisions #26, #27).
    OmniRoute {
        /// Base address, for example https://gateway.example/v1.
        url: String,
        key: String,
        /// Exact model id from the gateway's /v1/models list; it must accept images.
        model: String,
        /// Ask for the answer as a JSON schema (`response_format`); off for a model that refuses it.
        json_schema: bool,
    },
    /// `internal`: the reader on this server (decision #34).
    Internal(card_reader::Settings),
}

/// Required settings (variable names). All or none: none turns the feature off.
const REQUIRED: &[&str] = &[
    "WHATSAPP_WEBHOOK_SECRET",
    "BEVATEL_URL",
    "BEVATEL_ACCOUNT_ID",
    "BEVATEL_INBOX_ID",
    "BEVATEL_TEAM_ID",
    "BEVATEL_API_TOKEN",
    "PUBLIC_URL",
];
/// Also required with each reader.
const OMNIROUTE: &[&str] = &["OMNIROUTE_BASE_URL", "OMNIROUTE_API_KEY", "CARD_MODEL"];
const INTERNAL: &[&str] = &["CARD_OCR_MODELS", "ORT_DYLIB_PATH"];

impl Config {
    /// Ok(None) when no WhatsApp setting is present (the feature is off). An error lists the
    /// missing or invalid variable names, never their values.
    pub fn from_env() -> Result<Option<Config>, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Option<Config>, String> {
        let value = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let chosen = value("CARD_READER");
        let engine = match chosen.as_deref().unwrap_or("omniroute") {
            "omniroute" => OMNIROUTE,
            "internal" => INTERNAL,
            _ => return Err("CARD_READER must be omniroute or internal".into()),
        };
        let required: Vec<&str> = REQUIRED.iter().chain(engine).copied().collect();
        let missing: Vec<&str> = required.iter().copied().filter(|k| value(k).is_none()).collect();
        if missing.len() == required.len() && chosen.is_none() {
            return Ok(None);
        }
        if !missing.is_empty() {
            return Err(format!("missing {}", missing.join(", ")));
        }
        let v = |k: &str| value(k).unwrap_or_default();
        let number = |k: &str| v(k).parse::<i64>().map_err(|_| format!("{k} must be a number"));
        let flag = |k: &str, default: bool| match value(k).as_deref() {
            None => Ok(default),
            Some("1" | "true" | "yes") => Ok(true),
            Some("0" | "false" | "no") => Ok(false),
            Some(_) => Err(format!("{k} must be 1 or 0")),
        };
        let secret = v("WHATSAPP_WEBHOOK_SECRET");
        if secret.chars().count() < MIN_SECRET || !secret.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(format!("WHATSAPP_WEBHOOK_SECRET must be at least {MIN_SECRET} letters, digits, - or _"));
        }
        let address = |k: &str| {
            let a = v(k).trim_end_matches('/').to_string();
            if a.starts_with("https://") || a.starts_with("http://") { Ok(a) } else { Err(format!("{k} must start with https://")) }
        };
        Ok(Some(Config {
            secret,
            bevatel_url: address("BEVATEL_URL")?,
            account_id: number("BEVATEL_ACCOUNT_ID")?,
            inbox_id: number("BEVATEL_INBOX_ID")?,
            team_id: number("BEVATEL_TEAM_ID")?,
            bevatel_token: v("BEVATEL_API_TOKEN"),
            reader: if engine == INTERNAL {
                CardReader::Internal(card_reader::Settings::from_lookup(&get)?)
            } else {
                CardReader::OmniRoute {
                    url: address("OMNIROUTE_BASE_URL")?,
                    key: v("OMNIROUTE_API_KEY"),
                    model: v("CARD_MODEL"),
                    json_schema: flag("CARD_JSON_SCHEMA", true)?,
                }
            },
            public_url: address("PUBLIC_URL")?,
            close_when_done: flag("BEVATEL_CLOSE_WHEN_DONE", true)?,
        }))
    }
}

// ---- state and route ------------------------------------------------------------------------

pub struct Wa {
    db: Db,
    cfg: Config,
    http: reqwest::Client,
    /// The internal reader, loaded once at start-up when it is the chosen reader. One photo at a
    /// time: cards come one by one, and the models use every core for a fraction of a second.
    internal: Option<Arc<Mutex<card_reader::Reader>>>,
    /// One message at a time per conversation, so «1» cannot overtake the card it confirms.
    locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    /// Wait between attempts to download a photo (it may be stored just after the notification).
    pub retry_delay: Duration,
}

impl Wa {
    pub fn new(db: Db, cfg: Config) -> Result<Arc<Wa>, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let internal = match &cfg.reader {
            CardReader::Internal(s) => Some(Arc::new(Mutex::new(card_reader::Reader::load(s)?))),
            CardReader::OmniRoute { .. } => None,
        };
        Ok(Arc::new(Wa { db, cfg, http, internal, locks: Mutex::new(HashMap::new()), retry_delay: Duration::from_secs(2) }))
    }
}

impl Wa {
    /// For the start-up line: which reader reads the cards.
    pub fn reader_name(&self) -> &'static str {
        match self.cfg.reader {
            CardReader::OmniRoute { .. } => "cards read by OmniRoute",
            CardReader::Internal(_) => "cards read by the internal reader on this server",
        }
    }
}

pub fn router(wa: Arc<Wa>) -> Router {
    Router::new().route("/api/whatsapp/bevatel/{secret}", post(webhook)).with_state(wa)
}

/// Answers at once (Bevatel waits 5 seconds) and handles the message in the background.
async fn webhook(State(wa): State<Arc<Wa>>, Path(secret): Path<String>, body: Bytes) -> StatusCode {
    if !same_secret(secret.as_bytes(), wa.cfg.secret.as_bytes()) {
        return StatusCode::NOT_FOUND;
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else { return StatusCode::OK };
    tokio::spawn(async move {
        if let Outcome::Failed(e) = wa.handle(event).await {
            eprintln!("whatsapp: {e}");
        }
    });
    StatusCode::OK
}

/// Compares in a time that does not depend on where the first difference is.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---- handling one notification ----------------------------------------------------------------

/// What the platform did with a notification.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Not for the platform (reason, without personal data). Nothing stored, nothing sent.
    Ignored(&'static str),
    /// The same Bevatel message was handled before.
    AlreadyHandled,
    /// A card was read and saved as a draft.
    Card(i64),
    /// A photo could not be downloaded or read; the sender was told.
    CardFailed,
    /// «1»: the draft went to the platform admin.
    Confirmed(i64),
    /// «1», but the draft is not ready; it stays a draft and the sender was told why.
    NotConfirmed(i64),
    /// «2»: the draft was cancelled.
    Cancelled(i64),
    /// «1» or «2» with no draft waiting.
    NothingWaiting,
    /// Any other text: the sender got the instructions.
    Help,
    /// An error talking to Bevatel or the database (logged).
    Failed(String),
}

/// The registered sender.
struct Sender {
    id: i64,
}

impl Wa {
    pub async fn handle(&self, event: Value) -> Outcome {
        match self.try_handle(&event).await {
            Ok(o) => o,
            Err(e) => Outcome::Failed(e),
        }
    }

    async fn try_handle(&self, ev: &Value) -> Result<Outcome, String> {
        // 1. Cheap filters on the notification.
        if ev["event"] != "message_created" {
            return Ok(Outcome::Ignored("not a new message"));
        }
        if ev["message_type"] != "incoming" || ev["private"] == true {
            return Ok(Outcome::Ignored("not an incoming message"));
        }
        if ev["inbox"]["id"].as_i64() != Some(self.cfg.inbox_id) {
            return Ok(Outcome::Ignored("other inbox"));
        }
        if ev["conversation"]["meta"]["team"]["id"].as_i64() != Some(self.cfg.team_id) {
            return Ok(Outcome::Ignored("other team"));
        }
        let (Some(conversation), Some(message_id)) = (ev["conversation"]["id"].as_i64(), ev["id"].as_i64()) else {
            return Ok(Outcome::Ignored("no ids"));
        };

        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|p| p.into_inner());
            locks.entry(conversation).or_default().clone()
        };
        let _turn = lock.lock().await;

        if self.already_handled(message_id)? {
            return Ok(Outcome::AlreadyHandled);
        }

        // 2. Read the conversation back: inbox, team and the sender's number come from Bevatel.
        let conv = self.bevatel_get(&format!("conversations/{conversation}")).await?;
        if conv["inbox_id"].as_i64() != Some(self.cfg.inbox_id) || conv["meta"]["team"]["id"].as_i64() != Some(self.cfg.team_id) {
            return Ok(Outcome::Ignored("conversation not in the inbox and team"));
        }
        let phone = match conv["meta"]["sender"]["phone_number"].as_str().filter(|p| !p.trim().is_empty()) {
            Some(p) => p.to_string(),
            None => match conv["meta"]["sender"]["id"].as_i64() {
                Some(contact) => {
                    let c = self.bevatel_get(&format!("contacts/{contact}")).await?;
                    c["payload"]["phone_number"].as_str().unwrap_or_default().to_string()
                }
                None => String::new(),
            },
        };

        // 3. Registered, active users only. Anyone else gets nothing.
        let Some(sender) = self.registered_sender(&phone)? else { return Ok(Outcome::Ignored("unregistered number")) };

        // The message itself, from Bevatel's list of the conversation's latest messages.
        let list = self.bevatel_get(&format!("conversations/{conversation}/messages")).await?;
        let Some(message) = list["payload"].as_array().and_then(|m| m.iter().find(|m| m["id"].as_i64() == Some(message_id))) else {
            return Ok(Outcome::Ignored("message not found in Bevatel"));
        };
        let incoming = message["message_type"] == 0 || message["message_type"] == "incoming";
        if !incoming || message["private"] == true {
            return Ok(Outcome::Ignored("not an incoming message"));
        }

        // 4. Act on it.
        let photo = message["attachments"].as_array().and_then(|a| a.iter().find(|a| a["file_type"] == "image")).cloned();
        if let Some(photo) = photo {
            return self.card(conversation, message_id, &sender, &photo).await;
        }
        let words = message["content"].as_str().unwrap_or_default();
        match command(words) {
            Some(Command::Confirm) => self.confirm(conversation, message_id, &sender).await,
            Some(Command::Cancel) => self.cancel(conversation, message_id, &sender).await,
            None => {
                self.reply(conversation, HELP).await?;
                self.record(message_id, conversation, &sender, "other", None, None, "أُرسلت التعليمات")?;
                Ok(Outcome::Help)
            }
        }
    }

    fn already_handled(&self, message_id: i64) -> Result<bool, String> {
        lock(&self.db)
            .query_row("SELECT count(*) > 0 FROM whatsapp_messages WHERE message_id = ?1", [message_id], |r| r.get(0))
            .map_err(|e| format!("database: {e}"))
    }

    fn registered_sender(&self, phone: &str) -> Result<Option<Sender>, String> {
        let Ok(mobile) = text::mobile(phone) else { return Ok(None) };
        let found: Option<(i64, String)> = lock(&self.db)
            .query_row("SELECT id, role FROM users WHERE mobile = ?1 AND status = 'active'", [&mobile], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(|e| format!("database: {e}"))?;
        Ok(found.filter(|(_, role)| auth::allowed(role, Perm::AddContact)).map(|(id, _)| Sender { id }))
    }

    /// Keeps what was done with a message of a registered sender (and the photo of a card).
    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        message_id: i64,
        conversation: i64,
        sender: &Sender,
        kind: &str,
        entry_id: Option<i64>,
        photo: Option<(&[u8], &str)>,
        outcome: &str,
    ) -> Result<(), String> {
        let mut c = lock(&self.db);
        write(&mut c, Some(sender.id), "whatsapp", |tx, _| {
            insert_message(tx, message_id, conversation, sender.id, kind, entry_id, photo, outcome)?;
            Ok(())
        })
        .map_err(|e| format!("database: {}", e.1))
    }

    // ---- a card ---------------------------------------------------------------------------

    async fn card(&self, conversation: i64, message_id: i64, sender: &Sender, attachment: &Value) -> Result<Outcome, String> {
        let url = attachment["data_url"].as_str().unwrap_or_default();
        let photo = match self.download(url).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("whatsapp: photo download failed: {e}");
                self.reply(conversation, "تعذر تنزيل الصورة. أعد إرسالها من فضلك.").await?;
                self.record(message_id, conversation, sender, "card", None, None, "تعذر تنزيل الصورة")?;
                return Ok(Outcome::CardFailed);
            }
        };
        let Some(kind) = image_type(&photo) else {
            self.reply(conversation, "الملف ليس صورة يمكن قراءتها (JPEG أو PNG أو WebP). أرسل صورة البطاقة من فضلك.").await?;
            self.record(message_id, conversation, sender, "card", None, None, "ليس صورة")?;
            return Ok(Outcome::CardFailed);
        };
        let lists = self.lists()?;
        let card = match self.read_card(&photo, kind, lists).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("whatsapp: reading failed: {e}");
                self.reply(conversation, "تعذرت قراءة البطاقة الآن. أعد إرسالها لاحقًا من فضلك.").await?;
                self.record(message_id, conversation, sender, "card", None, None, "تعذرت القراءة")?;
                return Ok(Outcome::CardFailed);
            }
        };
        if !card.is_business_card {
            self.reply(conversation, "لا تبدو الصورة بطاقة عمل. أرسل صورة واضحة للبطاقة من فضلك.").await?;
            self.record(message_id, conversation, sender, "card", None, None, "ليست بطاقة عمل")?;
            return Ok(Outcome::CardFailed);
        }
        let row = card.row();
        let (entry_id, checked) = {
            let mut c = lock(&self.db);
            write(&mut c, Some(sender.id), "whatsapp", |tx, actor| {
                let (id, checked) = rows::draft(tx, actor.unwrap_or(sender.id), "whatsapp", &row)?;
                insert_message(tx, message_id, conversation, sender.id, "card", Some(id), Some((&photo, kind)), "قُرئت البطاقة وحُفظت مسودة")?;
                Ok((id, checked))
            })
            .map_err(|e| format!("database: {}", e.1))?
        };
        self.reply(conversation, &self.card_reply(entry_id, &row, checked.status, &checked.messages)).await?;
        Ok(Outcome::Card(entry_id))
    }

    fn card_reply(&self, entry_id: i64, row: &InRow, status: &str, messages: &[String]) -> String {
        let mut lines = vec![format!("قرأت البطاقة (الإدخال رقم {entry_id}):")];
        for (label, value) in [
            ("الاسم", row.name_ar.as_str()),
            ("الاسم بالإنجليزية", row.name_en.as_str()),
            ("الجهة", row.entity.as_str()),
            ("القطاع", row.sector.as_str()),
            ("الإدارة", row.department.as_str()),
            ("المسمى", row.title.as_str()),
            ("الجوال", row.mobile.as_str()),
            ("البريد", row.email.as_str()),
        ] {
            if !value.trim().is_empty() {
                lines.push(format!("{label}: {}", value.trim()));
            }
        }
        let result = match status {
            "ready" => "جاهزة",
            "duplicate" => "مكررة",
            _ => "تحتاج تصحيحًا",
        };
        lines.push(String::new());
        lines.push(format!("نتيجة الفحص: {result}"));
        lines.extend(messages.iter().map(|m| format!("- {m}")));
        lines.push(String::new());
        if status == "ready" {
            lines.push("أرسل 1 لإرسالها لاعتماد مدير المنصة، أو 2 لإلغائها.".into());
        } else {
            lines.push("صحّحها من الرابط ثم أرسل 1، أو أرسل 2 لإلغائها.".into());
        }
        lines.push(format!("للتصحيح: {}", self.entries_link()));
        lines.join("\n")
    }

    fn entries_link(&self) -> String {
        format!("{}/grid.html#sent", self.cfg.public_url)
    }

    /// Downloads the photo; Bevatel may store it just after the notification, so it is tried
    /// three times.
    async fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err("no photo address".into());
        }
        let mut last = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(self.retry_delay).await;
            }
            match self.http.get(url).send().await {
                Ok(res) if res.status().is_success() => {
                    if res.content_length().is_some_and(|n| n as usize > MAX_PHOTO) {
                        return Err("photo too large".into());
                    }
                    let bytes = res.bytes().await.map_err(|e| format!("photo: {e}"))?;
                    if bytes.len() > MAX_PHOTO {
                        return Err("photo too large".into());
                    }
                    return Ok(bytes.to_vec());
                }
                Ok(res) => last = format!("HTTP {}", res.status()),
                Err(e) => last = e.without_url().to_string(),
            }
        }
        Err(last)
    }

    // ---- «1» and «2» --------------------------------------------------------------------------

    /// The sender's latest WhatsApp draft.
    fn latest_draft(&self, sender: &Sender) -> Result<Option<i64>, String> {
        lock(&self.db)
            .query_row(
                "SELECT id FROM entries WHERE status = 'draft' AND source = 'whatsapp' AND submitted_by = ?1 ORDER BY id DESC LIMIT 1",
                [sender.id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("database: {e}"))
    }

    async fn confirm(&self, conversation: i64, message_id: i64, sender: &Sender) -> Result<Outcome, String> {
        let Some(entry_id) = self.latest_draft(sender)? else {
            self.reply(conversation, NOTHING_WAITING).await?;
            self.record(message_id, conversation, sender, "confirm", None, None, "لا توجد مسودة")?;
            return Ok(Outcome::NothingWaiting);
        };
        let result = {
            let mut c = lock(&self.db);
            write(&mut c, Some(sender.id), "whatsapp", |tx, _| {
                let out = rows::confirm_entry(tx, entry_id, sender.id);
                let note = if out.is_ok() { "أُرسلت للاعتماد" } else { "لم تُرسل: تحتاج تصحيحًا" };
                insert_message(tx, message_id, conversation, sender.id, "confirm", Some(entry_id), None, note)?;
                Ok(out)
            })
            .map_err(|e| format!("database: {}", e.1))?
        };
        match result {
            Ok(_) => {
                self.reply(conversation, &format!("أُرسلت البطاقة (الإدخال رقم {entry_id}) لاعتماد مدير المنصة. شكرًا لك.")).await?;
                self.close(conversation).await;
                Ok(Outcome::Confirmed(entry_id))
            }
            Err(ApiError(_, why)) => {
                self.reply(conversation, &format!("{why}\nصحّحها من الرابط ثم أرسل 1: {}", self.entries_link())).await?;
                Ok(Outcome::NotConfirmed(entry_id))
            }
        }
    }

    async fn cancel(&self, conversation: i64, message_id: i64, sender: &Sender) -> Result<Outcome, String> {
        let Some(entry_id) = self.latest_draft(sender)? else {
            self.reply(conversation, NOTHING_WAITING).await?;
            self.record(message_id, conversation, sender, "cancel", None, None, "لا توجد مسودة")?;
            return Ok(Outcome::NothingWaiting);
        };
        {
            let mut c = lock(&self.db);
            write(&mut c, Some(sender.id), "whatsapp", |tx, _| {
                rows::cancel_entry(tx, entry_id, sender.id)?;
                insert_message(tx, message_id, conversation, sender.id, "cancel", Some(entry_id), None, "أُلغيت")?;
                Ok(())
            })
            .map_err(|e| format!("database: {}", e.1))?;
        }
        self.reply(conversation, &format!("أُلغيت البطاقة (الإدخال رقم {entry_id}).")).await?;
        self.close(conversation).await;
        Ok(Outcome::Cancelled(entry_id))
    }

    // ---- Bevatel (Chatwoot 2.18 API) ----------------------------------------------------------

    fn bevatel_endpoint(&self, path: &str) -> String {
        format!("{}/api/v1/accounts/{}/{path}", self.cfg.bevatel_url, self.cfg.account_id)
    }

    async fn bevatel_get(&self, path: &str) -> Result<Value, String> {
        let res = self
            .http
            .get(self.bevatel_endpoint(path))
            .header("api_access_token", &self.cfg.bevatel_token)
            .send()
            .await
            .map_err(|e| format!("Bevatel: {}", e.without_url()))?;
        if !res.status().is_success() {
            return Err(format!("Bevatel GET {path}: HTTP {}", res.status()));
        }
        res.json().await.map_err(|e| format!("Bevatel GET {path}: {e}"))
    }

    async fn bevatel_post(&self, path: &str, body: Value) -> Result<(), String> {
        let res = self
            .http
            .post(self.bevatel_endpoint(path))
            .header("api_access_token", &self.cfg.bevatel_token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Bevatel: {}", e.without_url()))?;
        if !res.status().is_success() {
            return Err(format!("Bevatel POST {path}: HTTP {}", res.status()));
        }
        Ok(())
    }

    /// A reply in the conversation. It reaches WhatsApp only inside the 24-hour window, which is
    /// always open here: the sender has just written.
    async fn reply(&self, conversation: i64, text: &str) -> Result<(), String> {
        self.bevatel_post(
            &format!("conversations/{conversation}/messages"),
            json!({ "content": text, "message_type": "outgoing", "private": false }),
        )
        .await
    }

    /// Takes the conversation off the team and resolves it (when configured). A failure here is
    /// only logged: the card is already handled.
    async fn close(&self, conversation: i64) {
        if !self.cfg.close_when_done {
            return;
        }
        let steps = [
            (format!("conversations/{conversation}/assignments"), json!({ "team_id": null })),
            (format!("conversations/{conversation}/toggle_status"), json!({ "status": "resolved" })),
        ];
        for (path, body) in steps {
            if let Err(e) = self.bevatel_post(&path, body).await {
                eprintln!("whatsapp: closing the conversation: {e}");
                return;
            }
        }
    }

    // ---- reading the card -------------------------------------------------------------------

    fn lists(&self) -> Result<Lists, String> {
        lists(&lock(&self.db)).map_err(|e| format!("database: {e}"))
    }

    async fn read_card(&self, photo: &[u8], kind: &str, lists: Lists) -> Result<Card, String> {
        match (&self.cfg.reader, &self.internal) {
            (CardReader::OmniRoute { url, key, model, json_schema }, _) => {
                self.read_with_omniroute(photo, kind, &lists, url, key, model, *json_schema).await
            }
            (CardReader::Internal(_), Some(reader)) => {
                // The models take the processor for a fraction of a second: off the async threads.
                let (reader, photo) = (reader.clone(), photo.to_vec());
                tokio::task::spawn_blocking(move || {
                    let reader = reader.lock().map_err(|_| "internal reader: a previous reading failed".to_string())?;
                    reader.read(&photo, &lists)
                })
                .await
                .map_err(|e| format!("internal reader: {e}"))?
            }
            (CardReader::Internal(_), None) => Err("internal reader: not loaded".into()),
        }
    }

    /// OmniRoute: OpenAI-compatible Chat Completions with the photo.
    #[allow(clippy::too_many_arguments)]
    async fn read_with_omniroute(
        &self,
        photo: &[u8],
        kind: &str,
        lists: &Lists,
        url: &str,
        key: &str,
        model: &str,
        json_schema: bool,
    ) -> Result<Card, String> {
        let image = format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(photo));
        let mut body = json!({
            "model": model,
            "stream": false,
            "messages": [
                { "role": "system", "content": INSTRUCTIONS },
                { "role": "user", "content": [
                    { "type": "text", "text": lists.text() },
                    { "type": "image_url", "image_url": { "url": image } }
                ] }
            ]
        });
        if json_schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": { "name": "business_card", "strict": true, "schema": card_schema() }
            });
        }
        let res = self
            .http
            .post(format!("{url}/chat/completions"))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("model: {}", e.without_url()))?;
        let status = res.status();
        if !status.is_success() {
            // The error text of the gateway (never the request, which holds the photo).
            let detail: String = res.text().await.unwrap_or_default().chars().take(300).collect();
            return Err(format!("model: HTTP {status}: {detail}"));
        }
        let answer: Value = res.json().await.map_err(|e| format!("model: {e}"))?;
        let content = answer["choices"][0]["message"]["content"].as_str().unwrap_or_default();
        parse_card(content)
    }
}

/// The platform's lists the readers match against: active entities (with their other names),
/// sectors and active job titles.
pub(crate) fn lists(c: &rusqlite::Connection) -> rusqlite::Result<Lists> {
    let query = |sql: &str| -> rusqlite::Result<Vec<(String, String)>> {
        c.prepare(sql)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    };
    Ok(Lists {
        entities: query("SELECT name, aliases FROM entities WHERE status = 'active' ORDER BY name")?,
        sectors: query("SELECT name, '' FROM sectors ORDER BY sort_order")?.into_iter().map(|(n, _)| n).collect(),
        titles: query("SELECT name, '' FROM job_titles WHERE active = 1 ORDER BY sort_order")?.into_iter().map(|(n, _)| n).collect(),
    })
}

/// Inserts one handled message (and the card photo) in the current transaction.
#[allow(clippy::too_many_arguments)]
fn insert_message(
    tx: &rusqlite::Transaction,
    message_id: i64,
    conversation: i64,
    user_id: i64,
    kind: &str,
    entry_id: Option<i64>,
    photo: Option<(&[u8], &str)>,
    outcome: &str,
) -> Result<(), ApiError> {
    let (bytes, photo_type) = match photo {
        Some((b, t)) => (Some(b), t),
        None => (None, ""),
    };
    tx.execute(
        "INSERT INTO whatsapp_messages (message_id, conversation_id, user_id, kind, entry_id, photo, photo_type, outcome)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![message_id, conversation, user_id, kind, entry_id, bytes, photo_type, outcome],
    )?;
    Ok(())
}

// ---- texts and parsing ------------------------------------------------------------------------

const HELP: &str = "هذه المحادثة لإضافة جهات التواصل إلى دليل العملاء.\n\
أرسل صورة واضحة لبطاقة العمل، ثم أرسل 1 لإرسالها للاعتماد أو 2 لإلغائها.";

const NOTHING_WAITING: &str = "لا توجد بطاقة بانتظار تأكيدك. أرسل صورة بطاقة العمل أولًا.";

enum Command {
    Confirm,
    Cancel,
}

const CONFIRM_WORDS: &[&str] = &["1", "نعم", "تأكيد", "أكد"];
const CANCEL_WORDS: &[&str] = &["2", "إلغاء", "ألغ"];

/// «1» (or نعم / تأكيد) and «2» (or إلغاء), matched like search text (Arabic-Indic digits,
/// hamza forms and punctuation do not matter).
fn command(words: &str) -> Option<Command> {
    let said = text::normalize(words);
    let is = |list: &[&str]| list.iter().any(|w| text::normalize(w) == said);
    if is(CONFIRM_WORDS) {
        Some(Command::Confirm)
    } else if is(CANCEL_WORDS) {
        Some(Command::Cancel)
    } else {
        None
    }
}

/// JPEG, PNG, WebP or GIF, from the first bytes (the header of the download is not trusted).
fn image_type(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"GIF8") {
        Some("image/gif")
    } else {
        None
    }
}

/// The lists the model chooses from, so its answer matches the platform's names.
pub(crate) struct Lists {
    pub(crate) entities: Vec<(String, String)>, // name, other names
    pub(crate) sectors: Vec<String>,
    pub(crate) titles: Vec<String>,
}

impl Lists {
    fn text(&self) -> String {
        let mut t = String::from("ENTITIES (name | other names):\n");
        for (name, aliases) in &self.entities {
            let other: Vec<&str> = text::split_aliases(aliases).collect();
            t += &if other.is_empty() { format!("- {name}\n") } else { format!("- {name} | {}\n", other.join(", ")) };
        }
        t += "\nSECTORS:\n";
        for s in &self.sectors {
            t += &format!("- {s}\n");
        }
        t += "\nJOB TITLES:\n";
        for s in &self.titles {
            t += &format!("- {s}\n");
        }
        t += "\nRead the business card in the image.";
        t
    }
}

const INSTRUCTIONS: &str = "You read photos of business cards for a Saudi company's client directory. \
Answer with one JSON object only, with exactly these keys: is_business_card, name_ar, name_en, entity, \
sector, department, title, mobile, email.\n\
Rules:\n\
- Copy what is printed. Never invent a value: use an empty string for anything not on the card.\n\
- is_business_card: false when the image is not a business card (then leave the other values empty).\n\
- name_ar: the person's name in Arabic script. name_en: the person's name in Latin script.\n\
- entity: the organisation. If it is one of the ENTITIES (same name, short name or other name), write \
that entity's name exactly as listed; otherwise write the name as printed.\n\
- sector: empty when entity is from the ENTITIES list. Otherwise the closest name from SECTORS, or \
empty if none fits.\n\
- title: the job title. If it means the same as one of the JOB TITLES, write that title exactly as \
listed; otherwise write it as printed.\n\
- department: the department or unit, if printed.\n\
- mobile: the mobile number as printed (Saudi mobiles start with 05 or +9665). If there are \
several numbers, the mobile one; not a landline or fax.\n\
- email: the email address as printed.";

fn card_schema() -> Value {
    let text = json!({ "type": "string" });
    json!({
        "type": "object",
        "properties": {
            "is_business_card": { "type": "boolean" },
            "name_ar": text, "name_en": text, "entity": text, "sector": text,
            "department": text, "title": text, "mobile": text, "email": text
        },
        "required": ["is_business_card", "name_ar", "name_en", "entity", "sector", "department", "title", "mobile", "email"],
        "additionalProperties": false
    })
}

/// What a reader found on a card (OmniRoute's JSON answer, or the internal reader).
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub(crate) struct Card {
    pub(crate) is_business_card: bool,
    pub(crate) name_ar: String,
    pub(crate) name_en: String,
    pub(crate) entity: String,
    pub(crate) sector: String,
    pub(crate) department: String,
    pub(crate) title: String,
    pub(crate) mobile: String,
    pub(crate) email: String,
}

impl Card {
    fn row(&self) -> InRow {
        InRow {
            name_ar: text::clean(&self.name_ar),
            name_en: text::clean(&self.name_en),
            entity: text::clean(&self.entity),
            sector: text::clean(&self.sector),
            department: text::clean(&self.department),
            title: text::clean(&self.title),
            mobile: self.mobile.trim().to_string(),
            email: self.email.trim().to_string(),
            ..InRow::default()
        }
    }
}

/// The model's JSON, also when it is wrapped in a code block or a sentence.
fn parse_card(content: &str) -> Result<Card, String> {
    let (Some(start), Some(end)) = (content.find('{'), content.rfind('}')) else {
        return Err("model: the answer has no JSON".into());
    };
    if end < start {
        return Err("model: the answer has no JSON".into());
    }
    serde_json::from_str(&content[start..=end]).map_err(|e| format!("model: the answer is not the expected JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_accept_arabic_digits_and_words() {
        for w in ["1", " ١ ", "1.", "نعم", "تأكيد"] {
            assert!(matches!(command(w), Some(Command::Confirm)), "{w}");
        }
        for w in ["2", "٢", "إلغاء", "الغاء"] {
            assert!(matches!(command(w), Some(Command::Cancel)), "{w}");
        }
        for w in ["", "3", "مرحبا", "12"] {
            assert!(command(w).is_none(), "{w}");
        }
    }

    #[test]
    fn image_types_from_bytes() {
        assert_eq!(image_type(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n"), Some("image/png"));
        assert_eq!(image_type(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_type(b"%PDF-1.7"), None);
    }

    #[test]
    fn card_json_is_found_inside_text() {
        let c = parse_card("```json\n{\"is_business_card\": true, \"name_ar\": \"سارة\"}\n```").unwrap();
        assert!(c.is_business_card);
        assert_eq!(c.name_ar, "سارة");
        assert!(parse_card("no json").is_err());
    }

    #[test]
    fn settings_are_all_or_nothing_and_never_echo_values() {
        assert!(Config::from_lookup(|_| None).unwrap().is_none());
        let partial = Config::from_lookup(|k| (k == "CARD_MODEL").then(|| "m".to_string())).unwrap_err();
        assert!(partial.contains("WHATSAPP_WEBHOOK_SECRET") && !partial.contains("CARD_MODEL"), "{partial}");
        let full = |secret: &'static str| {
            move |k: &str| {
                Some(match k {
                    "WHATSAPP_WEBHOOK_SECRET" => secret.to_string(),
                    "BEVATEL_URL" | "OMNIROUTE_BASE_URL" | "PUBLIC_URL" => "https://example.com/".to_string(),
                    "BEVATEL_ACCOUNT_ID" | "BEVATEL_INBOX_ID" | "BEVATEL_TEAM_ID" => "7".to_string(),
                    // Not set: CARD_READER (so OmniRoute, the default) and the optional flags.
                    "CARD_READER" | "CARD_JSON_SCHEMA" | "BEVATEL_CLOSE_WHEN_DONE" => return None,
                    _ => "value".to_string(),
                })
            }
        };
        let short = Config::from_lookup(full("short-secret")).unwrap_err();
        assert!(!short.contains("short-secret"), "{short}");
        let cfg = Config::from_lookup(full("0123456789abcdefghijklmn")).unwrap().unwrap();
        assert_eq!(cfg.bevatel_url, "https://example.com");
        assert!(cfg.close_when_done);
        assert!(matches!(cfg.reader, CardReader::OmniRoute { json_schema: true, ref url, .. } if url == "https://example.com"));
    }

    #[test]
    fn the_internal_reader_needs_its_own_settings_not_omniroute() {
        let with = |reader: &'static str, extra: &'static [&'static str]| {
            move |k: &str| -> Option<String> {
                Some(match k {
                    "CARD_READER" => reader.to_string(),
                    "WHATSAPP_WEBHOOK_SECRET" => "0123456789abcdefghijklmn".to_string(),
                    "BEVATEL_URL" | "PUBLIC_URL" => "https://example.com".to_string(),
                    "BEVATEL_ACCOUNT_ID" | "BEVATEL_INBOX_ID" | "BEVATEL_TEAM_ID" => "7".to_string(),
                    "BEVATEL_API_TOKEN" => "value".to_string(),
                    k if extra.contains(&k) => "/models".to_string(),
                    _ => return None,
                })
            }
        };
        let missing = Config::from_lookup(with("internal", &[])).unwrap_err();
        assert!(missing.contains("CARD_OCR_MODELS") && missing.contains("ORT_DYLIB_PATH") && !missing.contains("OMNIROUTE"), "{missing}");
        let cfg = Config::from_lookup(with("internal", &["CARD_OCR_MODELS", "ORT_DYLIB_PATH"])).unwrap().unwrap();
        assert!(matches!(cfg.reader, CardReader::Internal(ref s) if s.models.to_str() == Some("/models")));
        // OmniRoute stays the reader when CARD_READER is not set, and needs its own settings.
        let omni = Config::from_lookup(with("", &[])).unwrap_err();
        assert!(omni.contains("OMNIROUTE_BASE_URL") && !omni.contains("CARD_OCR_MODELS"), "{omni}");
        assert!(Config::from_lookup(with("tesseract", &[])).unwrap_err().contains("CARD_READER"));
    }
}
