//! Database access for the Notion export: reads meeting content and keeps the
//! local record of exported pages and task links (see the
//! `20261130000000_add_notion_sync` migration).

use serde::Serialize;
use serde_json::Value;
use sqlx::{Row, SqlitePool};

use super::markdown::TranscriptLine;

pub struct MeetingInfo {
    pub title: String,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn parse_timestamp(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{DateTime, NaiveDateTime, Utc};
    let raw = raw.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    None
}

pub async fn meeting(pool: &SqlitePool, meeting_id: &str) -> Result<Option<MeetingInfo>, String> {
    let row = sqlx::query("SELECT title, CAST(created_at AS TEXT) AS created_at FROM meetings WHERE id = ?")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.map(|row| MeetingInfo {
        title: row.try_get::<String, _>("title").unwrap_or_default(),
        created_at: row
            .try_get::<Option<String>, _>("created_at")
            .ok()
            .flatten()
            .and_then(|raw| parse_timestamp(&raw)),
    }))
}

/// Summary Markdown of a completed summary, if there is one.
pub async fn summary_markdown(pool: &SqlitePool, meeting_id: &str) -> Result<Option<String>, String> {
    let row = sqlx::query("SELECT status, result FROM summary_processes WHERE meeting_id = ?")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    let Some(row) = row else { return Ok(None) };
    let status: String = row.try_get("status").unwrap_or_default();
    let result: Option<String> = row.try_get("result").ok().flatten();
    if !status.eq_ignore_ascii_case("completed") {
        return Ok(None);
    }
    let Some(result) = result else { return Ok(None) };
    let value: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
    Ok(value["markdown"]
        .as_str()
        .map(str::to_string)
        .filter(|markdown| !markdown.trim().is_empty()))
}

pub async fn transcript_lines(pool: &SqlitePool, meeting_id: &str) -> Result<Vec<TranscriptLine>, String> {
    let rows = sqlx::query(
        "SELECT transcript, speaker, audio_start_time FROM transcripts \
         WHERE meeting_id = ? ORDER BY COALESCE(audio_start_time, 0), timestamp",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| TranscriptLine {
            speaker: row.try_get::<Option<String>, _>("speaker").ok().flatten(),
            start_seconds: row.try_get::<Option<f64>, _>("audio_start_time").ok().flatten(),
            text: row.try_get::<String, _>("transcript").unwrap_or_default(),
        })
        .collect())
}

/// Recording length in seconds, from the last transcript timestamp.
pub async fn duration_seconds(pool: &SqlitePool, meeting_id: &str) -> Option<f64> {
    sqlx::query_scalar::<_, Option<f64>>(
        "SELECT MAX(COALESCE(audio_end_time, audio_start_time)) FROM transcripts WHERE meeting_id = ?",
    )
    .bind(meeting_id)
    .fetch_one(pool)
    .await
    .ok()
    .flatten()
}

pub struct DbAction {
    pub text: String,
    pub owner_label: Option<String>,
    pub due_text: Option<String>,
    pub done: bool,
}

/// Action item rows the app already extracted (they include user edits).
pub async fn action_items(pool: &SqlitePool, meeting_id: &str) -> Result<Vec<DbAction>, String> {
    let rows = sqlx::query(
        "SELECT text, owner_label, due_text, done FROM action_items WHERE meeting_id = ? ORDER BY position, created_at",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| DbAction {
            text: row.try_get::<String, _>("text").unwrap_or_default(),
            owner_label: row.try_get::<Option<String>, _>("owner_label").ok().flatten(),
            due_text: row.try_get::<Option<String>, _>("due_text").ok().flatten(),
            done: row.try_get::<i64, _>("done").unwrap_or(0) != 0,
        })
        .collect())
}

// ============================================================================
// Export records
// ============================================================================

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRecord {
    pub meeting_id: String,
    pub page_id: String,
    pub page_url: String,
    pub transcript_page_id: Option<String>,
    pub parent_page_id: String,
    pub project_name: Option<String>,
    /// "auto", "user" or "inbox".
    pub project_source: String,
    pub confidence: Option<f64>,
    pub reason: Option<String>,
    pub exported_at: String,
    pub updated_at: String,
}

pub async fn export_record(pool: &SqlitePool, meeting_id: &str) -> Result<Option<ExportRecord>, String> {
    let row = sqlx::query(
        "SELECT meeting_id, page_id, page_url, transcript_page_id, parent_page_id, project_name, \
         project_source, confidence, reason, exported_at, updated_at FROM notion_exports WHERE meeting_id = ?",
    )
    .bind(meeting_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(row.map(|row| ExportRecord {
        meeting_id: row.get("meeting_id"),
        page_id: row.get("page_id"),
        page_url: row.get("page_url"),
        transcript_page_id: row.get("transcript_page_id"),
        parent_page_id: row.get("parent_page_id"),
        project_name: row.get("project_name"),
        project_source: row.get("project_source"),
        confidence: row.get("confidence"),
        reason: row.get("reason"),
        exported_at: row.get("exported_at"),
        updated_at: row.get("updated_at"),
    }))
}

pub async fn save_export(pool: &SqlitePool, record: &ExportRecord) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO notion_exports (meeting_id, page_id, page_url, transcript_page_id, parent_page_id, \
         project_name, project_source, confidence, reason, exported_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(meeting_id) DO UPDATE SET page_id = excluded.page_id, page_url = excluded.page_url, \
         transcript_page_id = excluded.transcript_page_id, parent_page_id = excluded.parent_page_id, \
         project_name = excluded.project_name, project_source = excluded.project_source, \
         confidence = excluded.confidence, reason = excluded.reason, updated_at = excluded.updated_at",
    )
    .bind(&record.meeting_id)
    .bind(&record.page_id)
    .bind(&record.page_url)
    .bind(&record.transcript_page_id)
    .bind(&record.parent_page_id)
    .bind(&record.project_name)
    .bind(&record.project_source)
    .bind(record.confidence)
    .bind(&record.reason)
    .bind(&record.exported_at)
    .bind(&record.updated_at)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ============================================================================
// Task links
// ============================================================================

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskLink {
    pub id: String,
    pub meeting_id: String,
    pub position: i64,
    /// Inline Markdown as shown on the meeting page.
    pub text: String,
    pub owner_label: Option<String>,
    pub due_text: Option<String>,
    pub task_page_id: Option<String>,
    pub task_url: Option<String>,
}

fn row_to_link(row: sqlx::sqlite::SqliteRow) -> TaskLink {
    TaskLink {
        id: row.get("id"),
        meeting_id: row.get("meeting_id"),
        position: row.get("position"),
        text: row.get("text"),
        owner_label: row.get("owner_label"),
        due_text: row.get("due_text"),
        task_page_id: row.get("task_page_id"),
        task_url: row.get("task_url"),
    }
}

pub async fn task_links(pool: &SqlitePool, meeting_id: &str) -> Result<Vec<TaskLink>, String> {
    let rows = sqlx::query(
        "SELECT id, meeting_id, position, text, owner_label, due_text, task_page_id, task_url \
         FROM notion_task_links WHERE meeting_id = ? ORDER BY position",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(row_to_link).collect())
}

pub async fn task_link(pool: &SqlitePool, id: &str) -> Result<Option<TaskLink>, String> {
    let row = sqlx::query(
        "SELECT id, meeting_id, position, text, owner_label, due_text, task_page_id, task_url \
         FROM notion_task_links WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(row.map(row_to_link))
}

/// One action item to show on the page.
pub struct TaskDraft {
    pub text: String,
    pub owner_label: Option<String>,
    pub due_text: Option<String>,
}

fn link_key(text: &str) -> String {
    super::markdown::strip_inline(text).to_lowercase()
}

/// Makes the stored links match `drafts`, in order. A link whose text is
/// unchanged keeps its id (so URLs already in Notion keep working) and its
/// created task. Links that disappeared are dropped unless a task was made
/// from them, in which case they stay as history.
pub async fn sync_task_links(pool: &SqlitePool, meeting_id: &str, drafts: &[TaskDraft]) -> Result<Vec<TaskLink>, String> {
    let existing = task_links(pool, meeting_id).await?;
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let mut used: Vec<String> = Vec::new();
    let mut result: Vec<TaskLink> = Vec::new();
    for (position, draft) in drafts.iter().enumerate() {
        let key = link_key(&draft.text);
        let reuse = existing
            .iter()
            .find(|link| !used.contains(&link.id) && link_key(&link.text) == key)
            .cloned();
        let link = match reuse {
            Some(mut link) => {
                used.push(link.id.clone());
                link.position = position as i64;
                link.text = draft.text.clone();
                link.owner_label = draft.owner_label.clone();
                link.due_text = draft.due_text.clone();
                sqlx::query(
                    "UPDATE notion_task_links SET position = ?, text = ?, owner_label = ?, due_text = ?, \
                     updated_at = datetime('now') WHERE id = ?",
                )
                .bind(link.position)
                .bind(&link.text)
                .bind(&link.owner_label)
                .bind(&link.due_text)
                .bind(&link.id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                link
            }
            None => {
                let link = TaskLink {
                    id: uuid::Uuid::new_v4().simple().to_string(),
                    meeting_id: meeting_id.to_string(),
                    position: position as i64,
                    text: draft.text.clone(),
                    owner_label: draft.owner_label.clone(),
                    due_text: draft.due_text.clone(),
                    task_page_id: None,
                    task_url: None,
                };
                sqlx::query(
                    "INSERT INTO notion_task_links (id, meeting_id, position, text, owner_label, due_text, \
                     created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))",
                )
                .bind(&link.id)
                .bind(&link.meeting_id)
                .bind(link.position)
                .bind(&link.text)
                .bind(&link.owner_label)
                .bind(&link.due_text)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                link
            }
        };
        result.push(link);
    }
    for stale in existing.iter().filter(|link| !used.contains(&link.id) && link.task_page_id.is_none()) {
        sqlx::query("DELETE FROM notion_task_links WHERE id = ?")
            .bind(&stale.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(result)
}

pub async fn set_task_created(pool: &SqlitePool, id: &str, task_page_id: &str, task_url: &str) -> Result<(), String> {
    sqlx::query("UPDATE notion_task_links SET task_page_id = ?, task_url = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(task_page_id)
        .bind(task_url)
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at) VALUES ('m1', 'Daily', '2026-11-30T09:30:00Z', '2026-11-30T09:30:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    fn draft(text: &str) -> TaskDraft {
        TaskDraft { text: text.into(), owner_label: None, due_text: None }
    }

    #[tokio::test]
    async fn task_links_keep_ids_for_unchanged_items_and_keep_created_tasks() {
        let pool = pool().await;
        let first = sync_task_links(&pool, "m1", &[draft("Ship it"), draft("**Sam**: write notes")]).await.unwrap();
        set_task_created(&pool, &first[1].id, "task-1", "https://notion.so/task1").await.unwrap();

        let second = sync_task_links(&pool, "m1", &[draft("Sam: write notes"), draft("New item")]).await.unwrap();
        assert_eq!(second[0].id, first[1].id, "same text (ignoring Markdown) keeps its id");
        assert_eq!(second[0].task_url.as_deref(), Some("https://notion.so/task1"));
        assert_ne!(second[1].id, first[0].id);
        let all = task_links(&pool, "m1").await.unwrap();
        assert_eq!(all.len(), 2, "the removed item without a task is gone");
        assert!(task_link(&pool, &first[0].id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn export_records_upsert_and_meetings_parse_timestamps() {
        let pool = pool().await;
        let mut record = ExportRecord {
            meeting_id: "m1".into(),
            page_id: "p".into(),
            page_url: "https://notion.so/p".into(),
            transcript_page_id: None,
            parent_page_id: "parent".into(),
            project_name: Some("Orion".into()),
            project_source: "auto".into(),
            confidence: Some(0.9),
            reason: Some("Stripe".into()),
            exported_at: "2026-11-30T10:00:00Z".into(),
            updated_at: "2026-11-30T10:00:00Z".into(),
        };
        save_export(&pool, &record).await.unwrap();
        record.project_source = "user".into();
        record.page_id = "p2".into();
        save_export(&pool, &record).await.unwrap();
        let stored = export_record(&pool, "m1").await.unwrap().unwrap();
        assert_eq!(stored.page_id, "p2");
        assert_eq!(stored.project_source, "user");

        let info = meeting(&pool, "m1").await.unwrap().unwrap();
        assert_eq!(info.title, "Daily");
        assert!(info.created_at.is_some());
        assert!(parse_timestamp("2026-11-30 09:30:00").is_some());
    }
}
