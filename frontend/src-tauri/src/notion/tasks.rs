//! "Add to task tracker" links on exported meeting pages.
//!
//! Notion's API cannot create button blocks, so every action item on a
//! meeting page carries a plain link to a loopback server run by this app:
//! `http://127.0.0.1:<port>/t/<link id>/<signature>`. Opening it creates the
//! task in the configured tracker (due today), swaps the link for a "✅ in
//! tracker" link on the meeting page, and redirects to the new task.
//!
//! The signature is an HMAC of the link id with a per-install secret, so a web
//! page cannot make the browser create tasks by guessing URLs. Links only work
//! while the app is running; the same action is available in the app.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use once_cell::sync::Lazy;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::client::{normalize_id, NotionClient};
use super::markdown::{self, Labels};
use super::settings;
use super::store::{self, TaskLink};

const SIGNATURE_HEX_CHARS: usize = 32;
const MAX_REQUEST_BYTES: usize = 8 * 1024;

static SERVER_GENERATION: AtomicU64 = AtomicU64::new(0);
static SERVER_STATUS: Lazy<Mutex<ServerStatus>> = Lazy::new(|| Mutex::new(ServerStatus::default()));

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub running: bool,
    pub port: u16,
    pub error: Option<String>,
}

pub fn server_status() -> ServerStatus {
    SERVER_STATUS.lock().unwrap().clone()
}

// ============================================================================
// Signing
// ============================================================================

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        padded[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK];
    let mut outer_pad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        inner_pad[i] ^= padded[i];
        outer_pad[i] ^= padded[i];
    }
    let inner = Sha256::new().chain_update(inner_pad).chain_update(message).finalize();
    Sha256::new().chain_update(outer_pad).chain_update(inner).finalize().into()
}

pub fn sign(secret: &str, link_id: &str) -> String {
    hmac_sha256(secret.as_bytes(), link_id.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..SIGNATURE_HEX_CHARS]
        .to_string()
}

pub fn verify(secret: &str, link_id: &str, signature: &str) -> bool {
    let expected = sign(secret, link_id);
    if expected.len() != signature.len() {
        return false;
    }
    // Constant-time comparison.
    expected
        .bytes()
        .zip(signature.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

// ============================================================================
// Creating a task
// ============================================================================

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskEvent {
    meeting_id: String,
    link: TaskLink,
}

fn rich_text(content: &str, link: Option<&str>) -> Value {
    let content: String = content.chars().take(1990).collect();
    let mut text = json!({ "content": content });
    if let Some(url) = link {
        text["link"] = json!({ "url": url });
    }
    json!([{ "type": "text", "text": text }])
}

static TASK_LINK_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[([^\]]*)\]\(([^)\s]*)\)").unwrap());

/// Replaces the link to `link_id` on the meeting page with a "✅ in tracker"
/// link. The page's stored Markdown is read first so the replacement targets
/// exactly what Notion has, whatever it normalised when the page was written.
pub(crate) async fn mark_link_done(client: &NotionClient, page_id: &str, link_id: &str, task_url: &str) -> Result<(), String> {
    let page = client.page_markdown(page_id).await?;
    let needle = format!("/t/{link_id}/");
    let found = TASK_LINK_RE
        .captures_iter(&page)
        .find(|captures| captures[2].contains(&needle))
        .map(|captures| (captures[0].to_string(), captures[1].to_string()));
    let Some((old, label)) = found else {
        return Err("The task link is no longer on the meeting page".into());
    };
    let labels = Labels::for_text(&label);
    client
        .update_markdown(
            page_id,
            &json!({
                "type": "update_content",
                "update_content": { "content_updates": [{
                    "old_str": old,
                    "new_str": markdown::task_done_marker(task_url, &labels)
                }] },
                "markdown_version": "v2"
            }),
        )
        .await?;
    Ok(())
}

/// Creates the tracker task for one link, or returns the existing one.
pub async fn create_task<R: Runtime>(app: &AppHandle<R>, pool: &SqlitePool, link_id: &str) -> Result<TaskLink, String> {
    let mut link = store::task_link(pool, link_id).await?.ok_or("This task link is unknown to Meetily")?;
    if link.task_url.is_some() {
        return Ok(link);
    }
    let settings = settings::load();
    let tasks = settings
        .tasks
        .clone()
        .filter(|tasks| !tasks.data_source_id.is_empty() && !tasks.title_property.is_empty())
        .ok_or("Choose a task database in Settings → Notion first.")?;
    let client = super::export::client_from_settings()?;
    let export = store::export_record(pool, &link.meeting_id).await?;
    let meeting = store::meeting(pool, &link.meeting_id).await?;

    let mut properties = Map::new();
    properties.insert(
        tasks.title_property.clone(),
        json!({ "title": rich_text(&markdown::strip_inline(&link.text), None) }),
    );
    if let Some(due) = tasks.due_property.as_deref().filter(|p| !p.is_empty()) {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        properties.insert(due.to_string(), json!({ "date": { "start": today } }));
    }
    if let (Some(property), Some(record)) = (tasks.project_property.as_deref().filter(|p| !p.is_empty()), &export) {
        let mapped = settings
            .project_by_notes_page(&record.parent_page_id)
            .and_then(|project| project.task_project_page_id.clone());
        if let Some(project_page) = mapped {
            properties.insert(property.to_string(), json!({ "relation": [{ "id": project_page }] }));
        }
    }
    if let Some(property) = tasks.description_property.as_deref().filter(|p| !p.is_empty()) {
        let title = meeting.as_ref().map(|m| m.title.trim().to_string()).unwrap_or_default();
        let russian = markdown::looks_russian(&format!("{} {}", link.text, title));
        let prefix = if russian { Labels::russian().from_meeting } else { Labels::english().from_meeting };
        let text = if title.is_empty() { prefix.to_string() } else { format!("{prefix}: {title}") };
        properties.insert(
            property.to_string(),
            json!({ "rich_text": rich_text(&text, export.as_ref().map(|r| r.page_url.as_str())) }),
        );
    }

    let page = client
        .create_page(&json!({
            "parent": { "data_source_id": tasks.data_source_id },
            "properties": Value::Object(properties)
        }))
        .await?;
    let task_id = page["id"].as_str().unwrap_or_default().to_string();
    if task_id.is_empty() {
        return Err("Notion returned no id for the new task".into());
    }
    let task_url = page["url"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://www.notion.so/{}", normalize_id(&task_id)));
    store::set_task_created(pool, &link.id, &task_id, &task_url).await?;
    link.task_page_id = Some(task_id);
    link.task_url = Some(task_url.clone());

    if let Some(record) = &export {
        if let Err(error) = mark_link_done(&client, &record.page_id, &link.id, &task_url).await {
            log::warn!("Task created, but the meeting page link was not updated: {}", error);
        }
    }
    let _ = app.emit(
        "notion-task-created",
        TaskEvent { meeting_id: link.meeting_id.clone(), link: link.clone() },
    );
    Ok(link)
}

// ============================================================================
// Loopback server
// ============================================================================

fn html_page(title: &str, body: &str, redirect: Option<&str>) -> String {
    let script = redirect
        .map(|url| format!("<script>setTimeout(function(){{location.href={};}},300);</script>", serde_json::to_string(url).unwrap_or_default()))
        .unwrap_or_default();
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title>\
         <style>body{{font:15px -apple-system,BlinkMacSystemFont,sans-serif;margin:48px;color:#1f1f1f}}a{{color:#2563eb}}</style>\
         </head><body>{}{}</body></html>",
        markdown::escape_text(title),
        body,
        script
    )
}

fn http_response(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Path of a GET request line, or None for anything else.
fn request_path(request: &str) -> Option<String> {
    let line = request.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    Some(parts.next()?.to_string())
}

async fn respond<R: Runtime>(app: &AppHandle<R>, path: &str) -> String {
    if path == "/health" {
        return http_response("200 OK", "text/plain; charset=utf-8", "ok");
    }
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (link_id, signature) = match segments.as_slice() {
        ["t", id, sig] => (*id, sig.split('?').next().unwrap_or_default()),
        _ => return http_response("404 Not Found", "text/plain; charset=utf-8", "not found"),
    };
    let secret = settings::load().link_secret;
    if !verify(&secret, link_id, signature) {
        let page = html_page("Meetily", "<p>This task link is not valid for this Meetily installation.</p>", None);
        return http_response("403 Forbidden", "text/html; charset=utf-8", &page);
    }
    let Some(state) = app.try_state::<crate::state::AppState>() else {
        return http_response("503 Service Unavailable", "text/plain; charset=utf-8", "starting");
    };
    let pool = state.db_manager.pool().clone();
    match create_task(app, &pool, link_id).await {
        Ok(link) => {
            let url = link.task_url.clone().unwrap_or_default();
            let name = markdown::escape_text(&markdown::strip_inline(&link.text));
            let russian = markdown::looks_russian(&link.text);
            let (title, lead, open) = if russian {
                ("Задача в трекере", "✅ Задача в трекере:", "Открыть в Notion")
            } else {
                ("Task in tracker", "✅ Task in tracker:", "Open in Notion")
            };
            let body = format!(
                "<p>{lead} <b>{name}</b></p><p><a href=\"{}\">{open}</a></p>",
                markdown::escape_text(&url)
            );
            let page = html_page(title, &body, Some(&super::client::desktop_link(&url)));
            http_response("200 OK", "text/html; charset=utf-8", &page)
        }
        Err(error) => {
            let page = html_page(
                "Meetily",
                &format!("<p>Could not create the task: {}</p>", markdown::escape_text(&error)),
                None,
            );
            http_response("500 Internal Server Error", "text/html; charset=utf-8", &page)
        }
    }
}

async fn handle_connection<R: Runtime>(app: AppHandle<R>, mut stream: tokio::net::TcpStream) {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    if buffer.windows(4).any(|w| w == b"\r\n\r\n") || buffer.len() >= MAX_REQUEST_BYTES {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
    .await;
    if read.is_err() {
        return;
    }
    let request = String::from_utf8_lossy(&buffer);
    let response = match request_path(&request) {
        Some(path) => respond(&app, &path).await,
        None => http_response("405 Method Not Allowed", "text/plain; charset=utf-8", "method not allowed"),
    };
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Starts (or restarts, after a port change) the loopback server.
pub fn start_server<R: Runtime>(app: &AppHandle<R>) {
    let generation = SERVER_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let port = settings::load().task_link_port;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => listener,
            Err(error) => {
                log::warn!("Notion task links: could not listen on 127.0.0.1:{}: {}", port, error);
                *SERVER_STATUS.lock().unwrap() = ServerStatus {
                    running: false,
                    port,
                    error: Some(format!("Port {port} is in use or blocked: {error}")),
                };
                return;
            }
        };
        log::info!("Notion task links listening on 127.0.0.1:{}", port);
        *SERVER_STATUS.lock().unwrap() = ServerStatus { running: true, port, error: None };
        loop {
            let accepted = tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await;
            if SERVER_GENERATION.load(Ordering::SeqCst) != generation {
                break;
            }
            if let Ok(Ok((stream, peer))) = accepted {
                if !peer.ip().is_loopback() {
                    continue;
                }
                tauri::async_runtime::spawn(handle_connection(app.clone(), stream));
            }
        }
        log::info!("Notion task link server on port {} stopped", port);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231_test_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn signatures_verify_only_for_their_link_and_secret() {
        let sig = sign("secret", "abc");
        assert_eq!(sig.len(), SIGNATURE_HEX_CHARS);
        assert!(verify("secret", "abc", &sig));
        assert!(!verify("secret", "abd", &sig));
        assert!(!verify("other", "abc", &sig));
        assert!(!verify("secret", "abc", &sig[..10]));
    }

    #[test]
    fn only_get_requests_are_served() {
        assert_eq!(request_path("GET /t/a/b HTTP/1.1\r\nHost: x\r\n\r\n").as_deref(), Some("/t/a/b"));
        assert_eq!(request_path("POST /t/a/b HTTP/1.1\r\n\r\n"), None);
        assert_eq!(request_path(""), None);
    }

    #[test]
    fn done_marker_regex_finds_the_link_by_id() {
        let page = "- [ ] Ship · [➕ В трекер](http://127.0.0.1:47321/t/abc123/sig)\n- [ ] Other · [➕ В трекер](http://127.0.0.1:47321/t/zzz/sig)";
        let found = TASK_LINK_RE
            .captures_iter(page)
            .find(|c| c[2].contains("/t/abc123/"))
            .map(|c| c[0].to_string());
        assert_eq!(found.as_deref(), Some("[➕ В трекер](http://127.0.0.1:47321/t/abc123/sig)"));
    }
}
