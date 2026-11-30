//! Minimal Notion REST client (API version 2026-03-11).
//!
//! Only the endpoints the meeting export needs are wrapped. Responses stay as
//! `serde_json::Value`: the API returns partial and full object variants for
//! the same endpoint, and the export reads only a handful of fields.

use std::time::Duration;

use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};

const API_BASE: &str = "https://api.notion.com/v1";
pub const NOTION_VERSION: &str = "2026-03-11";

/// Attempts for a request that hits a rate limit (429/529) or, for reads, a
/// transient server error.
const MAX_ATTEMPTS: u32 = 4;
/// Upper bound on a single Retry-After wait; longer waits fail the request so
/// the caller can report it instead of hanging an export for minutes.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct NotionError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for NotionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            0 => write!(f, "Notion request failed: {}", self.message),
            401 => write!(
                f,
                "Notion rejected the token ({}). Paste a new token in Settings → Notion.",
                self.message
            ),
            404 => write!(
                f,
                "Notion object not found or not shared with this token ({}).",
                self.message
            ),
            _ => write!(f, "Notion error {} {}: {}", self.status, self.code, self.message),
        }
    }
}

impl From<NotionError> for String {
    fn from(error: NotionError) -> Self {
        error.to_string()
    }
}

pub type NotionResult<T> = Result<T, NotionError>;

#[derive(Clone)]
pub struct NotionClient {
    http: Client,
    token: String,
}

impl NotionClient {
    pub fn new(token: &str) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            token: token.trim().to_string(),
        }
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> NotionResult<Value> {
        let url = format!("{API_BASE}{path}");
        let idempotent = method == Method::GET || method == Method::DELETE;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut request = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&self.token)
                .header("Notion-Version", NOTION_VERSION);
            if let Some(body) = body {
                request = request.json(body);
            }

            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    if idempotent && attempt < MAX_ATTEMPTS {
                        tokio::time::sleep(backoff(attempt)).await;
                        continue;
                    }
                    return Err(NotionError {
                        status: 0,
                        code: "network".into(),
                        message: error.to_string(),
                    });
                }
            };

            let status = response.status();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let text = response.text().await.unwrap_or_default();

            if status.is_success() {
                if text.trim().is_empty() {
                    return Ok(Value::Null);
                }
                return serde_json::from_str(&text).map_err(|error| NotionError {
                    status: status.as_u16(),
                    code: "invalid_json".into(),
                    message: format!("Unreadable Notion response: {error}"),
                });
            }

            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let error = NotionError {
                status: status.as_u16(),
                code: parsed["code"].as_str().unwrap_or("unknown").to_string(),
                message: parsed["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| truncate(&text, 300)),
            };

            let blocked = parsed["additional_data"]["rate_limit_reason"].as_str()
                == Some("public_api_request_blocked");
            let rate_limited = status == StatusCode::TOO_MANY_REQUESTS || status.as_u16() == 529;
            // A 5xx on a write may already be committed, so only reads retry it.
            let transient = idempotent && status.is_server_error();
            if attempt < MAX_ATTEMPTS && !blocked && (rate_limited || transient) {
                let wait = retry_after.unwrap_or_else(|| backoff(attempt));
                if wait > MAX_RETRY_WAIT {
                    return Err(error);
                }
                log::warn!(
                    "Notion {} {} returned {}; retrying in {:?}",
                    method,
                    path,
                    status,
                    wait
                );
                tokio::time::sleep(wait).await;
                continue;
            }
            return Err(error);
        }
    }

    /// The bot or person the token belongs to, plus the workspace name.
    pub async fn me(&self) -> NotionResult<Value> {
        self.send(Method::GET, "/users/me", None).await
    }

    /// One page of `POST /search`. `object` is "page" or "data_source".
    pub async fn search(
        &self,
        query: &str,
        object: Option<&str>,
        start_cursor: Option<&str>,
    ) -> NotionResult<Value> {
        let mut body = json!({ "page_size": 100 });
        if !query.trim().is_empty() {
            body["query"] = json!(query.trim());
        }
        if let Some(object) = object {
            body["filter"] = json!({ "property": "object", "value": object });
        }
        if let Some(cursor) = start_cursor {
            body["start_cursor"] = json!(cursor);
        }
        self.send(Method::POST, "/search", Some(&body)).await
    }

    /// All results of a search, following cursors up to `max_pages` pages.
    pub async fn search_all(
        &self,
        query: &str,
        object: Option<&str>,
        max_pages: usize,
    ) -> NotionResult<Vec<Value>> {
        let mut results = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..max_pages.max(1) {
            let page = self.search(query, object, cursor.as_deref()).await?;
            if let Some(items) = page["results"].as_array() {
                results.extend(items.iter().cloned());
            }
            match (page["has_more"].as_bool(), page["next_cursor"].as_str()) {
                (Some(true), Some(next)) => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(results)
    }

    pub async fn page(&self, page_id: &str) -> NotionResult<Value> {
        self.send(Method::GET, &format!("/pages/{}", encode_id(page_id)), None)
            .await
    }

    pub async fn create_page(&self, body: &Value) -> NotionResult<Value> {
        self.send(Method::POST, "/pages", Some(body)).await
    }

    pub async fn update_page(&self, page_id: &str, body: &Value) -> NotionResult<Value> {
        self.send(
            Method::PATCH,
            &format!("/pages/{}", encode_id(page_id)),
            Some(body),
        )
        .await
    }

    /// Moves a page to the trash. Notion keeps it restorable for 30 days.
    pub async fn trash_page(&self, page_id: &str) -> NotionResult<Value> {
        self.update_page(page_id, &json!({ "in_trash": true })).await
    }

    pub async fn page_markdown(&self, page_id: &str) -> NotionResult<String> {
        let value = self
            .send(
                Method::GET,
                &format!("/pages/{}/markdown?markdown_version=v2", encode_id(page_id)),
                None,
            )
            .await?;
        Ok(value["markdown"].as_str().unwrap_or_default().to_string())
    }

    pub async fn update_markdown(&self, page_id: &str, body: &Value) -> NotionResult<Value> {
        self.send(
            Method::PATCH,
            &format!("/pages/{}/markdown", encode_id(page_id)),
            Some(body),
        )
        .await
    }

    pub async fn database(&self, database_id: &str) -> NotionResult<Value> {
        self.send(
            Method::GET,
            &format!("/databases/{}", encode_id(database_id)),
            None,
        )
        .await
    }

    pub async fn data_source(&self, data_source_id: &str) -> NotionResult<Value> {
        self.send(
            Method::GET,
            &format!("/data_sources/{}", encode_id(data_source_id)),
            None,
        )
        .await
    }

    /// All pages of a data source query, up to `max_pages` pages of 100.
    pub async fn query_data_source_all(
        &self,
        data_source_id: &str,
        filter: Option<Value>,
        max_pages: usize,
    ) -> NotionResult<Vec<Value>> {
        let mut results = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..max_pages.max(1) {
            let mut body = json!({ "page_size": 100 });
            if let Some(filter) = &filter {
                body["filter"] = filter.clone();
            }
            if let Some(cursor) = &cursor {
                body["start_cursor"] = json!(cursor);
            }
            let page = self
                .send(
                    Method::POST,
                    &format!("/data_sources/{}/query", encode_id(data_source_id)),
                    Some(&body),
                )
                .await?;
            if let Some(items) = page["results"].as_array() {
                results.extend(items.iter().cloned());
            }
            match (page["has_more"].as_bool(), page["next_cursor"].as_str()) {
                (Some(true), Some(next)) => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(results)
    }

    /// Child blocks of a page, following cursors up to `max_pages` pages.
    pub async fn block_children_all(&self, block_id: &str, max_pages: usize) -> NotionResult<Vec<Value>> {
        let mut results = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..max_pages.max(1) {
            let mut path = format!("/blocks/{}/children?page_size=100", encode_id(block_id));
            if let Some(cursor) = &cursor {
                path.push_str("&start_cursor=");
                path.push_str(&urlencode(cursor));
            }
            let page = self.send(Method::GET, &path, None).await?;
            if let Some(items) = page["results"].as_array() {
                results.extend(items.iter().cloned());
            }
            match (page["has_more"].as_bool(), page["next_cursor"].as_str()) {
                (Some(true), Some(next)) => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(results)
    }
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(500 * 2u64.pow(attempt.saturating_sub(1).min(5)))
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit).collect();
    format!("{head}…")
}

/// IDs come from settings and API responses; keep only the characters a
/// Notion ID can contain so nothing else can reach the URL path.
fn encode_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

fn urlencode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Plain text of a rich-text array.
pub fn plain_text(rich_text: &Value) -> String {
    rich_text
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["plain_text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// Title of a page (the value of its `title`-typed property) or data source.
pub fn object_title(object: &Value) -> String {
    if let Some(title) = object.get("title") {
        if title.is_array() {
            return plain_text(title).trim().to_string();
        }
    }
    if let Some(properties) = object["properties"].as_object() {
        for property in properties.values() {
            if property["type"].as_str() == Some("title") {
                return plain_text(&property["title"]).trim().to_string();
            }
        }
    }
    String::new()
}

/// Canonical (dashless, lowercase) form for comparing Notion IDs.
pub fn normalize_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// `notion://` deep link that opens a page in the desktop app.
pub fn desktop_link(url: &str) -> String {
    url.replacen("https://", "notion://", 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_come_from_the_title_property_or_data_source_title() {
        let page = json!({
            "object": "page",
            "properties": {
                "Status": { "type": "status" },
                "Name": { "type": "title", "title": [
                    { "plain_text": "Meeting " }, { "plain_text": "notes" }
                ]}
            }
        });
        assert_eq!(object_title(&page), "Meeting notes");
        let data_source = json!({ "object": "data_source", "title": [{ "plain_text": "Tasks" }] });
        assert_eq!(object_title(&data_source), "Tasks");
    }

    #[test]
    fn ids_compare_without_dashes_or_case() {
        assert_eq!(
            normalize_id("7f3e2a10-9c4b-4d21-8B6e-5a1d0c9e7f42"),
            "7f3e2a109c4b4d218b6e5a1d0c9e7f42"
        );
        assert_eq!(encode_id("abc-123/../x?y"), "abc-123xy");
    }

    #[test]
    fn errors_explain_auth_and_sharing_problems() {
        let unauthorized = NotionError { status: 401, code: "unauthorized".into(), message: "bad".into() };
        assert!(unauthorized.to_string().contains("Settings → Notion"));
        let missing = NotionError { status: 404, code: "object_not_found".into(), message: "x".into() };
        assert!(missing.to_string().contains("not shared"));
    }
}
