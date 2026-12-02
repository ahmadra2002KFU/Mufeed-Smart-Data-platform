//! Smart Client Directory (دليل العملاء الذكي) — prototype server.
//!
//! Settings (environment variables):
//!   BIND        address to listen on      (default 127.0.0.1:PORT)
//!   PORT        port when BIND is not set (default 8080)
//!   DB_PATH     SQLite file               (default data/directory.db)
//!   BACKUP_DIR  daily copies              (default data/backups)
//!   STATIC_DIR  web pages                 (default static)
//! Flag: --demo  loads made-up test data when the database has no persons yet.

mod api;
mod db;
mod rows;
mod text;

use axum::{
    http::{HeaderValue, header::CACHE_CONTROL},
    response::Response,
};
use std::{path::PathBuf, sync::Arc, sync::Mutex, time::Duration};
use tower_http::services::ServeDir;

/// Browsers must check for a newer page, script or style sheet on every load (the answer is a
/// short 304 when nothing changed), so after an update nobody runs new pages with an old
/// app.js or style.css.
async fn revalidate(mut res: Response) -> Response {
    res.headers_mut().entry(CACHE_CONTROL).or_insert(HeaderValue::from_static("no-cache"));
    res
}

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

#[tokio::main]
async fn main() {
    let demo = std::env::args().any(|a| a == "--demo");
    let bind = env("BIND", &format!("127.0.0.1:{}", env("PORT", "8080")));
    let db_path = PathBuf::from(env("DB_PATH", "data/directory.db"));
    let backup_dir = PathBuf::from(env("BACKUP_DIR", "data/backups"));
    let static_dir = env("STATIC_DIR", "static");

    if let Some(dir) = db_path.parent() {
        std::fs::create_dir_all(dir).expect("cannot create the database folder");
    }
    let conn = db::open(&db_path.to_string_lossy(), demo).expect("cannot open the database");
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

    let app = api::router(db)
        .fallback_service(ServeDir::new(&static_dir))
        .layer(axum::middleware::map_response(revalidate));
    let listener = tokio::net::TcpListener::bind(&bind).await.expect("cannot listen on BIND address");
    println!("Smart Client Directory on http://{bind}  (database: {})", db_path.display());
    axum::serve(listener, app).await.expect("server stopped");
}
