//! WhatsApp cards (FR-05) end to end, with a fake Bevatel (Chatwoot 2.18 API) and a fake
//! OpenAI-compatible model gateway on a local port. Checks W1-W10 in Claude Docs/whatsapp-plan.md.

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode, header},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

use crate::test_util::*;
use crate::card_reader;
use crate::whatsapp::{CardReader, Config, Outcome, Wa};
use crate::{api, db};

const SECRET: &str = "test-secret-0123456789abcdef";
const TOKEN: &str = "bevatel-token";
const KEY: &str = "gateway-key";
const MODEL: &str = "vision-model";
const ACCOUNT: i64 = 1001;
const INBOX: i64 = 2002;
const TEAM: i64 = 9;
/// The demo user's mobile (sql/demo.sql, user@example.com), as WhatsApp sends it.
const USER_PHONE: &str = "+966500000902";
/// A JPEG header and some bytes: enough for the type check.
const PHOTO: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 2, 3, 4, 5];

// ---- the fake Bevatel and gateway ---------------------------------------------------------------

#[derive(Default)]
struct Fake {
    conversations: HashMap<i64, Value>,
    messages: HashMap<i64, Vec<Value>>,
    sent: Vec<(i64, String)>,
    assignments: Vec<(i64, Value)>,
    statuses: Vec<(i64, Value)>,
    bevatel_calls: usize,
    photo_calls: usize,
    photo_failures_left: usize,
    model_calls: Vec<(String, Value)>,
    model_status: u16,
    model_card: Value,
    /// A real photo to serve instead of PHOTO (for the internal reader).
    photo: Option<Vec<u8>>,
}

type F = Arc<Mutex<Fake>>;

fn authorised(h: &HeaderMap) -> bool {
    h.get("api_access_token").and_then(|v| v.to_str().ok()) == Some(TOKEN)
}

async fn fake_conversation(State(f): State<F>, Path((_, id)): Path<(i64, i64)>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    let mut f = f.lock().unwrap();
    f.bevatel_calls += 1;
    if !authorised(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    match f.conversations.get(&id) {
        Some(c) => (StatusCode::OK, Json(c.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}

async fn fake_messages(State(f): State<F>, Path((_, id)): Path<(i64, i64)>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    let mut f = f.lock().unwrap();
    f.bevatel_calls += 1;
    if !authorised(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    (StatusCode::OK, Json(json!({ "payload": f.messages.get(&id).cloned().unwrap_or_default() })))
}

async fn fake_send(State(f): State<F>, Path((_, id)): Path<(i64, i64)>, h: HeaderMap, Json(b): Json<Value>) -> StatusCode {
    let mut f = f.lock().unwrap();
    f.bevatel_calls += 1;
    if !authorised(&h) {
        return StatusCode::UNAUTHORIZED;
    }
    assert_eq!(b["message_type"], "outgoing");
    assert_eq!(b["private"], false);
    f.sent.push((id, b["content"].as_str().unwrap().to_string()));
    StatusCode::OK
}

async fn fake_assign(State(f): State<F>, Path((_, id)): Path<(i64, i64)>, Json(b): Json<Value>) -> StatusCode {
    f.lock().unwrap().assignments.push((id, b));
    StatusCode::OK
}

async fn fake_status(State(f): State<F>, Path((_, id)): Path<(i64, i64)>, Json(b): Json<Value>) -> StatusCode {
    f.lock().unwrap().statuses.push((id, b));
    StatusCode::OK
}

async fn fake_photo(State(f): State<F>) -> (StatusCode, Vec<u8>) {
    let mut f = f.lock().unwrap();
    f.photo_calls += 1;
    if f.photo_failures_left > 0 {
        f.photo_failures_left -= 1;
        return (StatusCode::NOT_FOUND, vec![]);
    }
    (StatusCode::OK, f.photo.clone().unwrap_or_else(|| PHOTO.to_vec()))
}

async fn fake_model(State(f): State<F>, h: HeaderMap, Json(b): Json<Value>) -> (StatusCode, Json<Value>) {
    let mut f = f.lock().unwrap();
    let auth = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    f.model_calls.push((auth, b));
    let status = StatusCode::from_u16(f.model_status).unwrap();
    if !status.is_success() {
        return (status, Json(json!({ "error": { "message": "upstream unavailable" } })));
    }
    let content = format!("```json\n{}\n```", f.model_card);
    (status, Json(json!({ "choices": [{ "message": { "role": "assistant", "content": content } }] })))
}

async fn start_fake(f: F) -> String {
    let app = Router::new()
        .route("/api/v1/accounts/{acc}/conversations/{id}", get(fake_conversation))
        .route("/api/v1/accounts/{acc}/conversations/{id}/messages", get(fake_messages).post(fake_send))
        .route("/api/v1/accounts/{acc}/conversations/{id}/assignments", post(fake_assign))
        .route("/api/v1/accounts/{acc}/conversations/{id}/toggle_status", post(fake_status))
        .route("/files/card.jpg", get(fake_photo))
        .route("/v1/chat/completions", post(fake_model))
        .with_state(f);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

// ---- helpers ----------------------------------------------------------------------------------

struct W {
    t: T,
    wa: Arc<Wa>,
    fake: F,
    base: String,
}

fn good_card() -> Value {
    json!({
        "is_business_card": true, "name_ar": "سارة التجريبية", "name_en": "Sara Test",
        "entity": "شركة الطاقة التجريبية", "sector": "", "department": "المبيعات",
        "title": "الرئيس التنفيذي", "mobile": "0551234567", "email": "sara@example.com"
    })
}

async fn wa_setup() -> W {
    wa_setup_with(None).await
}

/// With `internal`, the internal card reader reads the photos instead of the fake gateway.
async fn wa_setup_with(internal: Option<card_reader::Settings>) -> W {
    let t = setup();
    let fake: F = Arc::new(Mutex::new(Fake { model_status: 200, model_card: good_card(), ..Fake::default() }));
    let base = start_fake(fake.clone()).await;
    let cfg = Config {
        secret: SECRET.into(),
        bevatel_url: base.clone(),
        account_id: ACCOUNT,
        inbox_id: INBOX,
        team_id: TEAM,
        bevatel_token: TOKEN.into(),
        reader: match internal {
            Some(s) => CardReader::Internal(s),
            None => CardReader::OmniRoute { url: format!("{base}/v1"), key: KEY.into(), model: MODEL.into(), json_schema: true },
        },
        public_url: "https://directory.example".into(),
        close_when_done: true,
    };
    let mut wa = Wa::new(t.db.clone(), cfg).unwrap();
    Arc::get_mut(&mut wa).unwrap().retry_delay = Duration::from_millis(10);
    W { t, wa, fake, base }
}

impl W {
    /// A conversation in Bevatel: its sender's number and its team.
    fn conversation(&self, id: i64, phone: &str, team: i64) {
        self.fake.lock().unwrap().conversations.insert(
            id,
            json!({ "id": id, "inbox_id": INBOX, "status": "open",
                    "meta": { "sender": { "id": 500 + id, "phone_number": phone }, "team": { "id": team, "name": "دليل العملاء" } } }),
        );
    }
    fn photo_message(&self, conversation: i64, id: i64) {
        let url = format!("{}/files/card.jpg", self.base);
        self.fake.lock().unwrap().messages.entry(conversation).or_default().push(json!({
            "id": id, "message_type": 0, "private": false, "content": null,
            "attachments": [{ "id": id, "file_type": "image", "data_url": url }]
        }));
    }
    fn text_message(&self, conversation: i64, id: i64, text: &str) {
        self.fake.lock().unwrap().messages.entry(conversation).or_default().push(json!({
            "id": id, "message_type": 0, "private": false, "content": text, "attachments": []
        }));
    }
    fn sent(&self) -> Vec<(i64, String)> {
        self.fake.lock().unwrap().sent.clone()
    }
    fn model_calls(&self) -> usize {
        self.fake.lock().unwrap().model_calls.len()
    }
    async fn card(&self, conversation: i64, message: i64) -> i64 {
        self.photo_message(conversation, message);
        match self.wa.handle(event(conversation, message, TEAM)).await {
            Outcome::Card(id) => id,
            other => panic!("expected a card, got {other:?}"),
        }
    }
}

/// A Chatwoot 2.18 `message_created` notification (only the parts the platform reads).
fn event(conversation: i64, message: i64, team: i64) -> Value {
    json!({
        "event": "message_created", "id": message, "message_type": "incoming", "private": false,
        "content_type": "text", "inbox": { "id": INBOX, "name": "IT support" }, "account": { "id": ACCOUNT },
        "sender": { "id": 1, "phone_number": USER_PHONE },
        "conversation": { "id": conversation, "inbox_id": INBOX, "meta": { "team": { "id": team } } }
    })
}

fn entry_status(t: &T, id: i64) -> String {
    one(t, &format!("SELECT status FROM entries WHERE id = {id}"))
}

// W1 + W2 -------------------------------------------------------------------------------------

#[tokio::test]
async fn a_card_from_a_registered_mobile_becomes_a_draft_of_its_sender() {
    let w = wa_setup().await;
    w.conversation(101, USER_PHONE, TEAM);
    let id = w.card(101, 1001).await;

    // The draft belongs to the sender (user id 2) and holds what the model read.
    let (status, source, by, entity, mobile): (String, String, i64, String, String) = db::lock(&w.t.db)
        .query_row(&format!("SELECT status, source, submitted_by, entity, mobile FROM entries WHERE id = {id}"), [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap();
    assert_eq!((status.as_str(), source.as_str(), by), ("draft", "whatsapp", 2));
    assert_eq!((entity.as_str(), mobile.as_str()), ("شركة الطاقة التجريبية", "0551234567"));
    // The photo is kept with the draft, and never copied to the change log.
    let photo_len: i64 = one(&w.t, &format!("SELECT length(photo) FROM whatsapp_messages WHERE entry_id = {id}"));
    assert_eq!(photo_len as usize, PHOTO.len());
    let logged: String = one(&w.t, "SELECT group_concat(source || ' ' || after, ' | ') FROM change_log WHERE table_name = 'whatsapp_messages'");
    assert!(logged.starts_with("whatsapp") && !logged.contains("photo\":") && logged.contains("photo_type"), "{logged}");

    // The gateway got the photo, the lists and the schema, with our key and model.
    {
        let f = w.fake.lock().unwrap();
        assert_eq!(f.model_calls.len(), 1);
        let (auth, body) = &f.model_calls[0];
        assert_eq!(auth, &format!("Bearer {KEY}"));
        assert_eq!(body["model"], MODEL);
        assert_eq!(body["response_format"]["type"], "json_schema");
        let parts = &body["messages"][1]["content"];
        assert!(parts[0]["text"].as_str().unwrap().contains("شركة الطاقة التجريبية | Demo Energy Co"));
        assert!(parts[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
    }
    // One reply, in the same conversation, with what was read and what to do next.
    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    let (conv, text) = &sent[0];
    assert_eq!(*conv, 101);
    for part in ["سارة التجريبية", "نتيجة الفحص: جاهزة", "أرسل 1", "https://directory.example/grid.html#sent", &format!("رقم {id}")] {
        assert!(text.contains(part), "{part} not in {text}");
    }

    // W2: the same Bevatel message again does nothing.
    assert_eq!(w.wa.handle(event(101, 1001, TEAM)).await, Outcome::AlreadyHandled);
    assert_eq!((w.model_calls(), w.sent().len()), (1, 1));
    assert_eq!(one::<i64>(&w.t, "SELECT count(*) FROM entries WHERE source = 'whatsapp'"), 1);
}

// W11 (on demand) -----------------------------------------------------------------------------
// The internal reader (decision #34) in the whole flow. It needs the models, ONNX Runtime and the
// fake cards, so it runs only when asked:
//   python tools/make_fake_cards.py target/fake-cards
//   CARD_OCR_MODELS=<models folder> ORT_DYLIB_PATH=<onnxruntime library> cargo test --release -- --ignored internal_reader

#[tokio::test]
#[ignore = "needs CARD_OCR_MODELS, ORT_DYLIB_PATH and target/fake-cards"]
async fn the_internal_reader_reads_a_card_into_a_draft_without_any_model_call() {
    let settings = card_reader::Settings::from_lookup(|k| std::env::var(k).ok()).expect("set CARD_OCR_MODELS and ORT_DYLIB_PATH");
    let photo = std::fs::read("target/fake-cards/card03.jpg").expect("run tools/make_fake_cards.py target/fake-cards first");
    let w = wa_setup_with(Some(settings)).await;
    w.fake.lock().unwrap().photo = Some(photo);
    w.conversation(101, USER_PHONE, TEAM);
    let id = w.card(101, 1001).await;

    let (entity, title, mobile, email): (String, String, String, String) = db::lock(&w.t.db)
        .query_row(&format!("SELECT entity, title, mobile, email FROM entries WHERE id = {id}"), [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    assert_eq!(entity, "شركة الطاقة التجريبية");
    assert_eq!(title, "الرئيس التنفيذي");
    assert_eq!(mobile, "0561234503");
    assert_eq!(email, "f.aldossary@example.com");
    assert_eq!(w.model_calls(), 0, "the internal reader must not call the gateway");
    let (_, reply) = &w.sent()[0];
    assert!(reply.contains("فيصل محمد الدوسري") && reply.contains("Faisal Mohammed Aldossary"), "{reply}");
}

// W3 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn one_sends_the_draft_for_approval_and_frees_the_conversation() {
    let w = wa_setup().await;
    w.conversation(101, USER_PHONE, TEAM);
    let id = w.card(101, 1001).await;
    w.text_message(101, 1002, "١");
    assert_eq!(w.wa.handle(event(101, 1002, TEAM)).await, Outcome::Confirmed(id));
    assert_eq!(entry_status(&w.t, id), "pending");
    assert!(w.sent().last().unwrap().1.contains("لاعتماد مدير المنصة"));
    {
        let f = w.fake.lock().unwrap();
        assert_eq!(f.assignments, vec![(101, json!({ "team_id": null }))]);
        assert_eq!(f.statuses, vec![(101, json!({ "status": "resolved" }))]);
    }
    // The platform admin approves it like an Excel row; the sender is its creator.
    let admin = sign_in(&w.t, ADMIN, PW).await;
    let (s, _, out) = call(&w.t, "POST", &format!("/api/entries/{id}/decide"), Some(&admin), Some(json!({ "approve": true }))).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let person = out["person_id"].as_i64().unwrap();
    assert_eq!(one::<i64>(&w.t, &format!("SELECT created_by FROM persons WHERE id = {person}")), 2);
    // «1» again: nothing is waiting any more.
    w.text_message(101, 1003, "1");
    assert_eq!(w.wa.handle(event(101, 1003, TEAM)).await, Outcome::NothingWaiting);
}

// W4 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_draft_that_needs_correcting_stays_a_draft_and_its_sender_fixes_it_in_the_platform() {
    let w = wa_setup().await;
    w.fake.lock().unwrap().model_card["title"] = json!("");
    w.conversation(101, USER_PHONE, TEAM);
    let id = w.card(101, 1001).await;
    let reply = w.sent()[0].1.clone();
    assert!(reply.contains("تحتاج تصحيحًا") && reply.contains("المسمى الوظيفي مطلوب") && reply.contains("صحّحها"), "{reply}");

    w.text_message(101, 1002, "1");
    assert_eq!(w.wa.handle(event(101, 1002, TEAM)).await, Outcome::NotConfirmed(id));
    assert_eq!(entry_status(&w.t, id), "draft");
    assert!(w.sent().last().unwrap().1.contains("لم تُرسل للاعتماد"));
    assert!(w.fake.lock().unwrap().statuses.is_empty(), "a draft that is not sent keeps the conversation");

    // Only the sender edits, confirms or sees the photo of their draft (and the admin the photo).
    let user = sign_in(&w.t, USER, PW).await;
    let crm = sign_in(&w.t, CRM, PW).await;
    let admin = sign_in(&w.t, ADMIN, PW).await;
    let fix = json!({ "field": "title", "value": "الرئيس التنفيذي" });
    assert_eq!(call(&w.t, "PATCH", &format!("/api/entries/{id}"), Some(&crm), Some(fix.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&w.t, "PATCH", &format!("/api/entries/{id}"), Some(&admin), Some(fix.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&w.t, "POST", &format!("/api/entries/{id}/confirm"), Some(&crm), None).await.0, StatusCode::FORBIDDEN);
    let (s, _, out) = call(&w.t, "PATCH", &format!("/api/entries/{id}"), Some(&user), Some(fix)).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["check"]["status"], "ready");
    for (cookie, expected) in [(&user, StatusCode::OK), (&admin, StatusCode::OK), (&crm, StatusCode::FORBIDDEN)] {
        let (s, h, _) = call(&w.t, "GET", &format!("/api/entries/{id}/photo"), Some(cookie), None).await;
        assert_eq!(s, expected);
        if s == StatusCode::OK {
            assert_eq!(h.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
        }
    }
    let (_, _, listed) = call(&w.t, "GET", "/api/entries", Some(&user), None).await;
    let mine = listed.as_array().unwrap().iter().find(|e| e["id"] == id).unwrap().clone();
    assert_eq!((mine["status"].clone(), mine["has_photo"].clone()), (json!("draft"), json!(1)));
    // A draft is not listed for other users (the admin sees it).
    let (_, _, listed) = call(&w.t, "GET", "/api/entries", Some(&crm), None).await;
    assert!(!listed.as_array().unwrap().iter().any(|e| e["id"] == id));
    let (_, _, listed) = call(&w.t, "GET", "/api/entries", Some(&admin), None).await;
    assert!(listed.as_array().unwrap().iter().any(|e| e["id"] == id));
    // The admin cannot approve or reject a draft before its sender sends it.
    for approve in [true, false] {
        let (s, _, out) =
            call(&w.t, "POST", &format!("/api/entries/{id}/decide"), Some(&admin), Some(json!({ "approve": approve, "note": "x" }))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{out}");
    }
    let (s, _, out) = call(&w.t, "POST", &format!("/api/entries/{id}/confirm"), Some(&user), None).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(entry_status(&w.t, id), "pending");
    // Sent: the sender can no longer change it; the admin can.
    let late = json!({ "field": "department", "value": "x" });
    assert_eq!(call(&w.t, "PATCH", &format!("/api/entries/{id}"), Some(&user), Some(late.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&w.t, "PATCH", &format!("/api/entries/{id}"), Some(&admin), Some(late)).await.0, StatusCode::OK);
}

// W5 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn two_cancels_the_draft_without_deleting_it() {
    let w = wa_setup().await;
    w.conversation(101, USER_PHONE, TEAM);
    let id = w.card(101, 1001).await;
    w.text_message(101, 1002, "إلغاء");
    assert_eq!(w.wa.handle(event(101, 1002, TEAM)).await, Outcome::Cancelled(id));
    assert_eq!(entry_status(&w.t, id), "cancelled");
    assert_eq!(w.fake.lock().unwrap().statuses.len(), 1);
    // Any other text gets the instructions.
    w.text_message(101, 1003, "مرحبا");
    assert_eq!(w.wa.handle(event(101, 1003, TEAM)).await, Outcome::Help);
    assert!(w.sent().last().unwrap().1.contains("أرسل صورة واضحة لبطاقة العمل"));
}

// W6: the reworded acceptance criterion -----------------------------------------------------

#[tokio::test]
async fn an_unregistered_number_gets_nothing_and_leaves_nothing() {
    let w = wa_setup().await;
    w.conversation(102, "+966511111111", TEAM);
    w.photo_message(102, 2001);
    assert_eq!(w.wa.handle(event(102, 2001, TEAM)).await, Outcome::Ignored("unregistered number"));
    // A disabled user is unregistered too.
    db::lock(&w.t.db).execute("UPDATE users SET status = 'disabled' WHERE id = 2", []).unwrap();
    w.conversation(101, USER_PHONE, TEAM);
    w.photo_message(101, 2002);
    assert_eq!(w.wa.handle(event(101, 2002, TEAM)).await, Outcome::Ignored("unregistered number"));

    let f = w.fake.lock().unwrap();
    assert!(f.sent.is_empty() && f.model_calls.is_empty() && f.photo_calls == 0);
    assert_eq!(one::<i64>(&w.t, "SELECT count(*) FROM whatsapp_messages"), 0);
    assert_eq!(one::<i64>(&w.t, "SELECT count(*) FROM entries WHERE source = 'whatsapp'"), 0);
}

// W7 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn notifications_for_other_inboxes_teams_or_directions_are_ignored_without_any_call() {
    let w = wa_setup().await;
    w.conversation(101, USER_PHONE, TEAM);
    w.photo_message(101, 1001);
    let mut other_inbox = event(101, 1001, TEAM);
    other_inbox["inbox"]["id"] = json!(43653);
    let mut outgoing = event(101, 1001, TEAM);
    outgoing["message_type"] = json!("outgoing");
    let mut private = event(101, 1001, TEAM);
    private["private"] = json!(true);
    let mut other_event = event(101, 1001, TEAM);
    other_event["event"] = json!("conversation_updated");
    for ev in [other_inbox, event(101, 1001, 3), outgoing, private, other_event, json!({})] {
        assert!(matches!(w.wa.handle(ev.clone()).await, Outcome::Ignored(_)), "{ev}");
    }
    assert_eq!(w.fake.lock().unwrap().bevatel_calls, 0);
}

// W8 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_forged_notification_is_checked_against_bevatel() {
    let w = wa_setup().await;
    // The notification claims the team, Bevatel says otherwise.
    w.conversation(101, USER_PHONE, 3);
    w.photo_message(101, 1001);
    assert_eq!(w.wa.handle(event(101, 1001, TEAM)).await, Outcome::Ignored("conversation not in the inbox and team"));
    // A message id Bevatel does not have.
    w.conversation(103, USER_PHONE, TEAM);
    assert_eq!(w.wa.handle(event(103, 9999, TEAM)).await, Outcome::Ignored("message not found in Bevatel"));
    assert!(w.sent().is_empty());
    assert_eq!(w.model_calls(), 0);
}

// W9 ------------------------------------------------------------------------------------------

#[tokio::test]
async fn reading_failures_tell_the_sender_and_create_no_entry() {
    let w = wa_setup().await;
    w.conversation(101, USER_PHONE, TEAM);
    // The photo is not there at the first try: it is downloaded again.
    w.fake.lock().unwrap().photo_failures_left = 1;
    w.card(101, 1001).await;
    assert_eq!(w.fake.lock().unwrap().photo_calls, 2);

    // The gateway fails: the sender is told, nothing is created, the photo is not kept.
    w.fake.lock().unwrap().model_status = 503;
    w.photo_message(101, 1002);
    assert_eq!(w.wa.handle(event(101, 1002, TEAM)).await, Outcome::CardFailed);
    assert!(w.sent().last().unwrap().1.contains("تعذرت قراءة البطاقة"));
    // Not a business card.
    w.fake.lock().unwrap().model_status = 200;
    w.fake.lock().unwrap().model_card = json!({ "is_business_card": false });
    w.photo_message(101, 1003);
    assert_eq!(w.wa.handle(event(101, 1003, TEAM)).await, Outcome::CardFailed);
    assert!(w.sent().last().unwrap().1.contains("لا تبدو الصورة بطاقة عمل"));

    assert_eq!(one::<i64>(&w.t, "SELECT count(*) FROM entries WHERE source = 'whatsapp'"), 1);
    assert_eq!(one::<i64>(&w.t, "SELECT count(*) FROM whatsapp_messages WHERE photo IS NOT NULL"), 1);
    assert_eq!(one::<i64>(&w.t, "SELECT count(*) FROM whatsapp_messages"), 3);
}

// W10 -----------------------------------------------------------------------------------------

#[tokio::test]
async fn the_webhook_needs_its_secret_and_no_sign_in() {
    let w = wa_setup().await;
    let app = api::app_with(w.t.db.clone(), "static", Some(w.wa.clone()));
    let post = |uri: String, body: &'static str| {
        let app = app.clone();
        async move {
            let req = Request::builder().method("POST").uri(uri).header(header::CONTENT_TYPE, "application/json");
            app.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap().status()
        }
    };
    assert_eq!(post("/api/whatsapp/bevatel/wrong-secret-0123456789abcdef".into(), "{}").await, StatusCode::NOT_FOUND);
    assert_eq!(post(format!("/api/whatsapp/bevatel/{SECRET}"), r#"{"event":"conversation_updated"}"#).await, StatusCode::OK);
    assert_eq!(post(format!("/api/whatsapp/bevatel/{SECRET}"), "not json").await, StatusCode::OK);
    // Without the WhatsApp settings there is no webhook at all.
    let (s, _, _) = call(&w.t, "POST", &format!("/api/whatsapp/bevatel/{SECRET}"), None, Some(json!({}))).await;
    assert_ne!(s, StatusCode::OK);
}

// The older database ------------------------------------------------------------------------

#[test]
fn an_older_database_gets_the_new_entries_definition_with_its_rows() {
    let path = std::env::temp_dir().join(format!("sd-rebuild-{}.db", std::process::id()));
    let p = path.to_string_lossy().to_string();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{p}{suffix}"));
    }
    {
        // Make the database the way the previous version left it: entries without 'draft'.
        let c = db::open(&p, true).unwrap();
        let old = one_sql(&c, "SELECT sql FROM sqlite_master WHERE name = 'entries'")
            .replace("'draft', 'pending', 'approved', 'rejected', 'cancelled'", "'pending', 'approved', 'rejected'")
            .replace("CREATE TABLE entries (", "CREATE TABLE entries_old (");
        assert!(old.contains("entries_old"), "{old}");
        c.execute_batch(&format!(
            "PRAGMA foreign_keys = OFF; {old}; DROP TABLE entries; ALTER TABLE entries_old RENAME TO entries;
             INSERT INTO entries (source, name_ar, submitted_by) VALUES ('excel', 'صف قديم', 2); PRAGMA foreign_keys = ON;"
        ))
        .unwrap();
        assert!(c.execute("INSERT INTO entries (source, status) VALUES ('whatsapp', 'draft')", []).is_err());
        assert_eq!(db::outdated_tables(&c).unwrap(), vec!["entries"]);
    }
    let c = db::open(&p, true).unwrap();
    // Brought up to date once: nothing is rebuilt at the next start (as on MFD, 2026-12-09).
    assert!(db::outdated_tables(&c).unwrap().is_empty());
    assert!(one_sql(&c, "SELECT sql FROM sqlite_master WHERE name = 'entries'").contains("'draft'"));
    assert_eq!(one_sql(&c, "SELECT name_ar FROM entries WHERE source = 'excel'"), "صف قديم");
    c.execute("INSERT INTO entries (source, status, submitted_by) VALUES ('whatsapp', 'draft', 2)", []).unwrap();
    // The protection and the log are back on the rebuilt table.
    assert!(c.execute("DELETE FROM entries", []).is_err());
    assert!(one_sql(&c, "SELECT count(*) FROM change_log WHERE table_name = 'entries' AND action = 'insert'").parse::<i64>().unwrap() >= 1);
    let fk: i64 = c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0)).unwrap();
    assert_eq!(fk, 0);
    // Opening again changes nothing.
    let before = one_sql(&c, "SELECT sql FROM sqlite_master WHERE name = 'entries'");
    drop(c);
    let c = db::open(&p, true).unwrap();
    assert_eq!(one_sql(&c, "SELECT sql FROM sqlite_master WHERE name = 'entries'"), before);
    assert!(db::outdated_tables(&c).unwrap().is_empty());
    drop(c);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{p}{suffix}"));
    }
}

fn one_sql(c: &rusqlite::Connection, sql: &str) -> String {
    c.query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
        .map(|v| match v {
            rusqlite::types::Value::Text(s) => s,
            rusqlite::types::Value::Integer(i) => i.to_string(),
            other => format!("{other:?}"),
        })
        .unwrap()
}
