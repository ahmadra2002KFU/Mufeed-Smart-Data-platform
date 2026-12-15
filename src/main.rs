//! Smart Client Directory (دليل العملاء الذكي) — prototype server.
//!
//! Settings (environment variables):
//!   BIND           address to listen on               (default 127.0.0.1:PORT)
//!   PORT           port when BIND is not set          (default 8080)
//!   DB_PATH        SQLite file                        (default data/directory.db)
//!   BACKUP_DIR     daily copies                       (default data/backups)
//!   STATIC_DIR     web pages                          (default static)
//!   SESSION_HOURS  how long a sign-in lasts           (default 12)
//!   COOKIE_SECURE  1 = send the sign-in cookie over HTTPS only (set it when behind HTTPS)
//! WhatsApp business cards (src/whatsapp.rs). All of these, or none (the feature is then off):
//!   WHATSAPP_WEBHOOK_SECRET  secret part of the webhook address (24+ letters, digits, - or _)
//!   BEVATEL_URL              Bevatel's chat address, e.g. https://chat.bevatel.com
//!   BEVATEL_ACCOUNT_ID, BEVATEL_INBOX_ID, BEVATEL_TEAM_ID   numbers from Bevatel
//!   BEVATEL_API_TOKEN        access token of the Bevatel user made for the platform
//!   PUBLIC_URL               the platform's public address, for links in replies
//!   CARD_READER              what reads the card photos: omniroute (the default) or internal
//!   With CARD_READER=omniroute (decision #26):
//!     OMNIROUTE_BASE_URL     OpenAI-compatible model gateway, e.g. https://gateway.example/v1
//!     OMNIROUTE_API_KEY      its key
//!     CARD_MODEL             exact model id from the gateway's /v1/models (must read images)
//!   With CARD_READER=internal (decision #34; the photo is read on this server, sent nowhere):
//!     CARD_OCR_MODELS        folder of the PaddleOCR models (see src/card_reader.rs)
//!     ORT_DYLIB_PATH         Microsoft's ONNX Runtime library (libonnxruntime.so / onnxruntime.dll)
//!   Optional: CARD_JSON_SCHEMA=0 (model refuses response_format), BEVATEL_CLOSE_WHEN_DONE=0
//!   (keep the conversation open after «1» or «2»).
//! Flags:
//!   --demo            loads made-up test data when the database has no persons yet, and prints a
//!                     temporary password for every test user that has none
//!   --admin <email>   makes the user with this email platform admin (creating it if needed),
//!                     prints a temporary password, and stops. Use it for the first admin or a
//!                     lost admin password. The email is the sign-in name.
//!   --set-password <email|all>
//!                     reads one line from standard input and makes it the password of that user
//!                     (or of every active user with an email), with no change asked at sign-in;
//!                     their sessions end. Then it stops. Example:
//!                       printf '%s\n' 'the-password' | smart_directory --set-password all
//!   --demo-data <email>
//!                     adds the larger made-up test data set (demo/data.json: entities, people,
//!                     consultants and their links) in the name of that user, who must be allowed
//!                     to add people and manage consultants. It goes through the same checks as
//!                     the pages, works on a database that already has data, and adds only what is
//!                     missing when run again (see src/demo.rs). Then it stops.
//!   --read-cards <folder>
//!                     reads every card photo in the folder with the internal reader
//!                     (CARD_OCR_MODELS, ORT_DYLIB_PATH) and the database's lists, writes
//!                     readings.xlsx there and, with truth.xlsx (the correct values), prints the
//!                     share of fields read correctly and the time per photo. Then it stops.

mod api;
mod auth;
#[cfg(test)]
mod auth_tests;
mod card_reader;
#[cfg(test)]
mod test_util;
#[cfg(test)]
mod workflow_tests;
mod db;
mod demo;
mod rows;
mod text;
mod whatsapp;
#[cfg(test)]
mod whatsapp_tests;

use std::{path::PathBuf, sync::Arc, sync::Mutex, time::Duration};

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let demo = args.iter().any(|a| a == "--demo");
    let admin = args.iter().position(|a| a == "--admin").map(|i| args.get(i + 1).cloned().unwrap_or_default());
    let set_password =
        args.iter().position(|a| a == "--set-password").map(|i| args.get(i + 1).cloned().unwrap_or_default());
    let demo_data = args.iter().position(|a| a == "--demo-data").map(|i| args.get(i + 1).cloned().unwrap_or_default());
    let read_cards = args.iter().position(|a| a == "--read-cards").map(|i| args.get(i + 1).cloned().unwrap_or_default());
    let bind = env("BIND", &format!("127.0.0.1:{}", env("PORT", "8080")));
    let db_path = PathBuf::from(env("DB_PATH", "data/directory.db"));
    let backup_dir = PathBuf::from(env("BACKUP_DIR", "data/backups"));
    let static_dir = env("STATIC_DIR", "static");

    if let Some(dir) = db_path.parent() {
        std::fs::create_dir_all(dir).expect("cannot create the database folder");
    }
    let mut conn = db::open(&db_path.to_string_lossy(), demo).expect("cannot open the database");

    if let Some(email) = admin {
        match auth::bootstrap_admin(&mut conn, &email) {
            Ok((name, temp)) => {
                println!("Platform admin: {name}");
                println!("  sign in with email {}", text::email(&email).unwrap_or_default());
                println!("  temporary password: {temp}");
                println!("  (shown once; a new password must be set at the first sign-in)");
            }
            Err(e) => {
                eprintln!("--admin failed: {}", e.1);
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(target) = set_password {
        use std::io::{BufRead, IsTerminal, Write};
        if std::io::stdin().is_terminal() {
            eprint!("New password (visible while typing): ");
            let _ = std::io::stderr().flush();
        }
        let mut line = String::new();
        if let Err(e) = std::io::stdin().lock().read_line(&mut line) {
            eprintln!("--set-password failed: cannot read the password from standard input: {e}");
            std::process::exit(1);
        }
        // Windows PowerShell puts a byte-order mark before piped text; it is never part of a password.
        let password = line.trim_start_matches('\u{feff}').trim_end_matches(['\r', '\n']);
        match auth::set_password(&mut conn, &target, password) {
            Ok(emails) => {
                println!("Password set for {} user(s); no change is asked at sign-in, and their sessions ended:", emails.len());
                for email in emails {
                    println!("  {email}");
                }
                if password.chars().count() < auth::MIN_PASSWORD {
                    println!(
                        "Warning: this password is shorter than the {} characters the app asks of its users. \
                         Use it for testing only.",
                        auth::MIN_PASSWORD
                    );
                }
            }
            Err(e) => {
                eprintln!("--set-password failed: {}", e.1);
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(email) = demo_data {
        match demo::add(&mut conn, &email) {
            Ok(added) => print!("Test data added in the name of {}:\n{added}", email.trim()),
            Err(e) => {
                eprintln!("--demo-data failed: {}", e.1);
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(folder) = read_cards {
        let result = card_reader::Settings::from_lookup(|k| std::env::var(k).ok())
            .and_then(|s| card_reader::Reader::load(&s))
            .and_then(|reader| {
                let lists = whatsapp::lists(&conn).map_err(|e| format!("database: {e}"))?;
                card_reader::measure(&reader, &lists, std::path::Path::new(&folder))
            });
        match result {
            Ok(report) => print!("{report}"),
            Err(e) => {
                eprintln!("--read-cards failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if demo {
        match auth::demo_sign_ins(&mut conn) {
            Ok(list) if !list.is_empty() => {
                println!("Test sign-ins (temporary passwords, shown once; each user sets a new one at the first sign-in):");
                for (email, name, role, temp) in list {
                    println!("  {email}  {temp}  {role}  {name}");
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("test sign-ins failed: {}", e.1),
        }
    }
    if !auth::admin_can_sign_in(&conn).unwrap_or(false) {
        eprintln!("No platform admin can sign in yet. Stop the server and run it once with: --admin <email>");
    }

    let db: db::Db = Arc::new(Mutex::new(conn));

    // Daily backup: checked at start-up and then every hour; one file per day.
    let backup_db = db.clone();
    tokio::spawn(async move {
        loop {
            match api::daily_backup(&backup_db, &backup_dir) {
                Ok(Some(file)) => println!("backup written: {file}"),
                Ok(None) => {}
                Err(e) => eprintln!("backup failed: {}", e.1),
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });

    // WhatsApp business cards through Bevatel (FR-05): on only when every setting is present.
    let whatsapp = match whatsapp::Config::from_env() {
        Ok(None) => None,
        Ok(Some(cfg)) => match whatsapp::Wa::new(db.clone(), cfg) {
            Ok(wa) => {
                println!("WhatsApp cards: on, {} (webhook path /api/whatsapp/bevatel/<secret>)", wa.reader_name());
                Some(wa)
            }
            Err(e) => {
                eprintln!("WhatsApp cards: off ({e})");
                None
            }
        },
        Err(e) => {
            eprintln!("WhatsApp cards: off ({e})");
            None
        }
    };
    let app = api::app_with(db, &static_dir, whatsapp);
    let listener = tokio::net::TcpListener::bind(&bind).await.expect("cannot listen on BIND address");
    println!("Smart Client Directory on http://{bind}  (database: {})", db_path.display());
    axum::serve(listener, app).await.expect("server stopped");
}
