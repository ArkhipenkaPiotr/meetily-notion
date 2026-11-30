//! Exports one meeting to Notion: chooses the project, writes the meeting page
//! under that project's "Meeting notes" page (or the inbox), and adds a child
//! page with the transcript.
//!
//! Re-exporting a meeting rewrites the same page. A manual project choice
//! sticks: later automatic exports keep it instead of classifying again.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use once_cell::sync::Lazy;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Runtime};

use super::classify::{self, Candidate, MeetingFacts};
use super::client::{normalize_id, object_title, NotionClient};
use super::markdown::{self, Labels, PageInput, Routing, TaskItem};
use super::settings::{self, NotionSettings};
use super::store::{self, ExportRecord, TaskDraft};

/// Delay before an automatic export, so a freshly generated summary's title
/// and action-item extraction settle first.
const AUTO_EXPORT_DELAY: Duration = Duration::from_secs(20);

static RUNNING: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));

/// Holds the per-meeting export slot; released on drop.
struct ExportSlot(String);

impl ExportSlot {
    fn acquire(meeting_id: &str) -> Result<Self, String> {
        let mut running = RUNNING.lock().unwrap();
        if !running.insert(meeting_id.to_string()) {
            return Err("This meeting is already being exported to Notion.".into());
        }
        Ok(Self(meeting_id.to_string()))
    }
}

impl Drop for ExportSlot {
    fn drop(&mut self) {
        RUNNING.lock().unwrap().remove(&self.0);
    }
}

/// Where the user wants the meeting, when they choose it.
#[derive(Debug, Clone)]
pub enum Target {
    /// Classify (or keep an earlier manual choice).
    Auto,
    /// A project's meeting-notes page id.
    Project(String),
    Inbox,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutcome {
    pub meeting_id: String,
    pub page_url: String,
    pub project_name: Option<String>,
    pub project_source: String,
    pub confidence: Option<f64>,
    pub reason: Option<String>,
    pub task_count: usize,
    /// The page was written with Russian labels.
    pub russian: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportEvent {
    meeting_id: String,
    status: &'static str,
    message: String,
    outcome: Option<ExportOutcome>,
}

pub fn client_from_settings() -> Result<NotionClient, String> {
    let token = settings::read_token()
        .ok_or_else(|| "Connect Notion first: paste a token in Settings → Notion.".to_string())?;
    Ok(NotionClient::new(&token))
}

pub fn task_link_url(settings: &NotionSettings, link_id: &str) -> String {
    format!(
        "http://127.0.0.1:{}/t/{}/{}",
        settings.task_link_port,
        link_id,
        super::tasks::sign(&settings.link_secret, link_id)
    )
}

fn local_start(created_at: Option<DateTime<Utc>>) -> DateTime<Local> {
    created_at.map(|time| time.with_timezone(&Local)).unwrap_or_else(Local::now)
}

fn meta_line(start: &DateTime<Local>, duration_minutes: Option<u64>, speakers: &[String], labels: &Labels) -> String {
    let mut parts = vec![if labels.russian {
        start.format("%d.%m.%Y %H:%M").to_string()
    } else {
        start.format("%Y-%m-%d %H:%M").to_string()
    }];
    if let Some(minutes) = duration_minutes {
        parts.push(format!("{minutes} {}", labels.minutes));
    }
    if !speakers.is_empty() {
        parts.push(format!("{}: {}", labels.speakers, speakers.join(", ")));
    }
    parts.join(" · ")
}

/// Title of the meeting page: the meeting title followed by a date mention,
/// like the meeting notes Notion itself creates.
fn title_property(title: &str, start: &DateTime<Local>) -> Value {
    let text: String = title.trim().chars().take(1900).collect();
    let text = if text.is_empty() { "Meeting".to_string() } else { text };
    json!({
        "title": [
            { "type": "text", "text": { "content": format!("{text} ") } },
            { "type": "mention", "mention": { "type": "date", "date": { "start": start.to_rfc3339() } } }
        ]
    })
}

fn distinct_speakers(lines: &[markdown::TranscriptLine]) -> Vec<String> {
    let mut speakers: Vec<String> = Vec::new();
    for line in lines {
        if let Some(speaker) = line.speaker.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if !speakers.iter().any(|known| known == speaker) {
                speakers.push(speaker.to_string());
            }
        }
    }
    speakers.truncate(8);
    speakers
}

fn plain_transcript(lines: &[markdown::TranscriptLine]) -> String {
    lines
        .iter()
        .map(|line| match line.speaker.as_deref() {
            Some(speaker) => format!("{speaker}: {}", line.text.trim()),
            None => line.text.trim().to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Action items for the page: the app's own rows when it has them (they carry
/// the user's edits), otherwise the items listed in the summary.
fn task_drafts(db: Vec<store::DbAction>, parsed: &[markdown::ParsedAction]) -> Vec<(TaskDraft, bool)> {
    if !db.is_empty() {
        return db
            .into_iter()
            .filter(|item| !item.text.trim().is_empty())
            .map(|item| {
                let owner = item.owner_label.clone().filter(|o| !o.trim().is_empty());
                let mut display = match &owner {
                    Some(owner) => format!("**{}**: {}", owner.trim(), item.text.trim()),
                    None => item.text.trim().to_string(),
                };
                if let Some(due) = item.due_text.as_deref().filter(|d| !d.trim().is_empty()) {
                    display.push_str(&format!(" ({})", due.trim()));
                }
                (TaskDraft { text: display, owner_label: owner, due_text: item.due_text }, item.done)
            })
            .collect();
    }
    parsed
        .iter()
        .map(|item| (TaskDraft { text: item.display.clone(), owner_label: None, due_text: None }, item.done))
        .collect()
}

pub(crate) async fn page_is_live(client: &NotionClient, page_id: &str) -> bool {
    match client.page(page_id).await {
        Ok(page) => !page["in_trash"].as_bool().unwrap_or(false) && !page["archived"].as_bool().unwrap_or(false),
        Err(_) => false,
    }
}

/// The inbox page, found or created on first use.
async fn ensure_inbox(client: &NotionClient, settings: &NotionSettings) -> Result<(String, String), String> {
    if let Some(id) = settings.inbox_page_id.as_deref() {
        if page_is_live(client, id).await {
            let url = settings.inbox_url.clone().unwrap_or_else(|| format!("https://www.notion.so/{}", normalize_id(id)));
            return Ok((id.to_string(), url));
        }
    }
    let wanted = settings.inbox_title.trim().to_lowercase();
    let found = client
        .search_all(&settings.inbox_title, Some("page"), 2)
        .await?
        .into_iter()
        .find(|page| {
            object_title(page).trim().to_lowercase() == wanted && !page["in_trash"].as_bool().unwrap_or(false)
        });
    let (id, url) = match found {
        Some(page) => (
            page["id"].as_str().unwrap_or_default().to_string(),
            page["url"].as_str().unwrap_or_default().to_string(),
        ),
        None => {
            let parent = match settings.inbox_parent_page_id.as_deref() {
                Some(parent) => json!({ "page_id": parent }),
                None => json!({ "workspace": true }),
            };
            let page = client
                .create_page(&json!({
                    "parent": parent,
                    "properties": { "title": { "title": [{ "type": "text", "text": { "content": settings.inbox_title } }] } },
                    "icon": { "type": "emoji", "emoji": "🗂️" },
                    "markdown": "Meetings that Meetily could not match to a project. Move each page under the right project's meeting notes, or pick the project in Meetily.",
                    "markdown_version": "v2"
                }))
                .await
                .map_err(|e| {
                    format!(
                        "Could not create the inbox page \"{}\": {e}. Choose a parent page for it in Settings → Notion.",
                        settings.inbox_title
                    )
                })?;
            (
                page["id"].as_str().unwrap_or_default().to_string(),
                page["url"].as_str().unwrap_or_default().to_string(),
            )
        }
    };
    if id.is_empty() {
        return Err("Notion returned no id for the inbox page".into());
    }
    let (stored_id, stored_url) = (id.clone(), url.clone());
    settings::update(move |s| {
        s.inbox_page_id = Some(stored_id);
        s.inbox_url = Some(stored_url);
    })?;
    Ok((id, url))
}

pub(crate) async fn create_transcript_page(
    client: &NotionClient,
    parent_page_id: &str,
    labels: &Labels,
    lines: &[markdown::TranscriptLine],
) -> Result<Option<String>, String> {
    let chunks = markdown::render_transcript_chunks(lines);
    let Some(first) = chunks.first() else { return Ok(None) };
    let page = client
        .create_page(&json!({
            "parent": { "page_id": parent_page_id },
            "properties": { "title": { "title": [{ "type": "text", "text": { "content": labels.transcript } }] } },
            "markdown": first,
            "markdown_version": "v2"
        }))
        .await?;
    let id = page["id"].as_str().unwrap_or_default().to_string();
    for chunk in &chunks[1..] {
        client
            .update_markdown(
                &id,
                &json!({
                    "type": "insert_content",
                    "insert_content": { "content": chunk, "position": { "type": "end" } },
                    "markdown_version": "v2"
                }),
            )
            .await?;
    }
    Ok(Some(id))
}

pub async fn export_meeting(pool: &SqlitePool, meeting_id: &str, target: Target) -> Result<ExportOutcome, String> {
    let _slot = ExportSlot::acquire(meeting_id)?;
    let settings = settings::load();
    if !settings.enabled {
        return Err("Notion sync is turned off in Settings → Notion.".into());
    }
    let client = client_from_settings()?;

    let meeting = store::meeting(pool, meeting_id).await?.ok_or("Meeting not found")?;
    let summary = store::summary_markdown(pool, meeting_id).await?.unwrap_or_default();
    let transcript = store::transcript_lines(pool, meeting_id).await?;
    if summary.trim().is_empty() && transcript.iter().all(|line| line.text.trim().is_empty()) {
        return Err("Nothing to export yet: the meeting has no summary or transcript.".into());
    }

    let start = local_start(meeting.created_at);
    let duration_minutes = store::duration_seconds(pool, meeting_id)
        .await
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| ((seconds / 60.0).round() as u64).max(1));
    let speakers = distinct_speakers(&transcript);
    let transcript_text = plain_transcript(&transcript);
    let sample: String = format!("{summary}\n{transcript_text}").chars().take(4000).collect();
    let labels = Labels::for_text(&sample);

    let (summary_body, parsed_actions) = markdown::split_action_section(&summary);
    let drafts = task_drafts(store::action_items(pool, meeting_id).await?, &parsed_actions);
    let existing = store::export_record(pool, meeting_id).await?;

    // ---- Routing ---------------------------------------------------------
    let target = match (&target, &existing) {
        (Target::Auto, Some(record)) if record.project_source == "user" => {
            let was_inbox = settings
                .inbox_page_id
                .as_deref()
                .map(|inbox| normalize_id(inbox) == normalize_id(&record.parent_page_id))
                .unwrap_or(false);
            if was_inbox {
                Target::Inbox
            } else {
                Target::Project(record.parent_page_id.clone())
            }
        }
        _ => target,
    };
    let (parent_page_id, routing, project_name, source, confidence, reason) = match target {
        Target::Project(notes_page) => {
            let project = settings
                .project_by_notes_page(&notes_page)
                .ok_or("That project is not in the project list any more. Refresh projects in Settings → Notion.")?;
            (project.meeting_notes_page_id.clone(), Routing::User, Some(project.name.clone()), "user", None, None)
        }
        Target::Inbox => {
            let (inbox, _) = ensure_inbox(&client, &settings).await?;
            (inbox, Routing::Inbox { reason: String::new() }, None, "user", None, None)
        }
        Target::Auto => {
            let candidates: Vec<Candidate> = settings
                .enabled_projects()
                .enumerate()
                .map(|(index, project)| Candidate {
                    key: format!("p{}", index + 1),
                    name: project.name.clone(),
                    profile: project.profile.clone(),
                })
                .collect();
            let projects: Vec<_> = settings.enabled_projects().cloned().collect();
            let facts = MeetingFacts {
                title: meeting.title.clone(),
                start: start.format("%Y-%m-%d %H:%M (%A)").to_string(),
                duration_minutes,
                speakers: speakers.clone(),
                summary: summary.clone(),
                transcript: transcript_text.clone(),
            };
            let result = classify::classify(pool, &candidates, &facts).await?;
            let chosen = result
                .project_key
                .as_deref()
                .filter(|_| result.confidence >= settings.confidence_threshold)
                .and_then(|key| candidates.iter().position(|c| c.key == key))
                .map(|index| projects[index].clone());
            match chosen {
                Some(project) => (
                    project.meeting_notes_page_id.clone(),
                    Routing::Auto {
                        project: project.name.clone(),
                        confidence: result.confidence,
                        reason: result.reason.clone(),
                    },
                    Some(project.name.clone()),
                    "auto",
                    Some(result.confidence as f64),
                    Some(result.reason.clone()),
                ),
                None => {
                    let (inbox, _) = ensure_inbox(&client, &settings).await?;
                    let mut why = result.reason.clone();
                    if let Some(key) = result.project_key.as_deref() {
                        if let Some(candidate) = candidates.iter().find(|c| c.key == key) {
                            why = format!(
                                "{} ({}, {:.0}%) {}",
                                candidate.name,
                                if labels.russian { "уверенность" } else { "confidence" },
                                result.confidence * 100.0,
                                result.reason
                            )
                            .trim()
                            .to_string();
                        }
                    }
                    (
                        inbox,
                        Routing::Inbox { reason: why.clone() },
                        None,
                        "inbox",
                        Some(result.confidence as f64),
                        Some(why),
                    )
                }
            }
        }
    };

    // ---- Content ---------------------------------------------------------
    let links = store::sync_task_links(
        pool,
        meeting_id,
        &drafts.iter().map(|(draft, _)| TaskDraft {
            text: draft.text.clone(),
            owner_label: draft.owner_label.clone(),
            due_text: draft.due_text.clone(),
        }).collect::<Vec<_>>(),
    )
    .await?;
    let tasks: Vec<(TaskItem, Option<String>)> = links
        .iter()
        .zip(drafts.iter())
        .map(|(link, (_, done))| {
            (
                TaskItem {
                    link_id: link.id.clone(),
                    display: link.text.clone(),
                    done: *done,
                    task_url: link.task_url.clone(),
                },
                Some(task_link_url(&settings, &link.id)),
            )
        })
        .collect();
    let page_markdown = markdown::render_meeting_page(&PageInput {
        labels: &labels,
        meta_line: meta_line(&start, duration_minutes, &speakers, &labels),
        routing: &routing,
        tasks,
        summary: &summary_body,
    });
    let title = title_property(&meeting.title, &start);

    // ---- Write -------------------------------------------------------------
    let same_parent = existing
        .as_ref()
        .map(|record| normalize_id(&record.parent_page_id) == normalize_id(&parent_page_id))
        .unwrap_or(false);
    let reusable = match &existing {
        Some(record) if same_parent => page_is_live(&client, &record.page_id).await,
        _ => false,
    };

    let (page_id, page_url) = if reusable {
        let record = existing.as_ref().unwrap();
        client
            .update_page(&record.page_id, &json!({ "properties": { "title": title } }))
            .await?;
        client
            .update_markdown(
                &record.page_id,
                &json!({
                    "type": "replace_content",
                    "replace_content": { "new_str": page_markdown, "allow_deleting_content": true },
                    "markdown_version": "v2"
                }),
            )
            .await?;
        (record.page_id.clone(), record.page_url.clone())
    } else {
        if let Some(record) = &existing {
            // Moving between projects: the old page goes to Notion's trash
            // (restorable for 30 days) and a fresh one is written.
            if let Err(error) = client.trash_page(&record.page_id).await {
                log::warn!("Could not trash the previous Notion page {}: {}", record.page_id, error);
            }
        }
        let page = client
            .create_page(&json!({
                "parent": { "page_id": parent_page_id },
                "properties": { "title": title },
                "markdown": page_markdown,
                "markdown_version": "v2"
            }))
            .await?;
        let id = page["id"].as_str().unwrap_or_default().to_string();
        if id.is_empty() {
            return Err("Notion returned no id for the new page".into());
        }
        let url = page["url"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://www.notion.so/{}", normalize_id(&id)));
        (id, url)
    };

    let transcript_page_id = if settings.include_transcript {
        match create_transcript_page(&client, &page_id, &labels, &transcript).await {
            Ok(id) => id,
            Err(error) => {
                // The summary page is already written; a failed transcript
                // should not lose that, so it is reported in the log only.
                log::warn!("Notion transcript page for {} failed: {}", meeting_id, error);
                None
            }
        }
    } else {
        None
    };

    let now = Utc::now().to_rfc3339();
    let record = ExportRecord {
        meeting_id: meeting_id.to_string(),
        page_id,
        page_url: page_url.clone(),
        transcript_page_id,
        parent_page_id,
        project_name: project_name.clone(),
        project_source: source.to_string(),
        confidence,
        reason: reason.clone(),
        exported_at: existing.as_ref().map(|r| r.exported_at.clone()).unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    store::save_export(pool, &record).await?;

    Ok(ExportOutcome {
        meeting_id: meeting_id.to_string(),
        page_url,
        project_name,
        project_source: source.to_string(),
        confidence,
        reason,
        task_count: links.len(),
        russian: labels.russian,
    })
}

fn notify<R: Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(error) = app.notification().builder().title(title).body(body).show() {
        log::warn!("Could not show the Notion notification: {}", error);
    }
}

/// Runs an export and reports the result to the UI and as a notification.
pub async fn export_and_report<R: Runtime>(
    app: &AppHandle<R>,
    pool: &SqlitePool,
    meeting_id: &str,
    target: Target,
    automatic: bool,
) -> Result<ExportOutcome, String> {
    let result = export_meeting(pool, meeting_id, target).await;
    match &result {
        Ok(outcome) => {
            let inbox_title = settings::load().inbox_title;
            let body = match (&outcome.project_name, outcome.russian) {
                (Some(project), true) => format!("Записано в «{project}»"),
                (Some(project), false) => format!("Saved to “{project}”"),
                (None, true) => format!("Проект не определён — встреча в «{inbox_title}»"),
                (None, false) => format!("No project matched — saved to “{inbox_title}”"),
            };
            if automatic {
                notify(app, "Notion", &body);
            }
            let _ = app.emit(
                "notion-export-updated",
                ExportEvent { meeting_id: meeting_id.to_string(), status: "done", message: body, outcome: Some(outcome.clone()) },
            );
        }
        Err(error) => {
            log::error!("Notion export for {} failed: {}", meeting_id, error);
            if automatic {
                notify(app, "Notion export failed", error);
            }
            let _ = app.emit(
                "notion-export-updated",
                ExportEvent { meeting_id: meeting_id.to_string(), status: "error", message: error.clone(), outcome: None },
            );
        }
    }
    result
}

/// Called when a summary finishes. Exports after a short delay when automatic
/// export is on and Notion is connected.
pub fn schedule_auto_export<R: Runtime>(app: AppHandle<R>, pool: SqlitePool, meeting_id: String) {
    let settings = settings::load();
    if !settings.enabled || !settings.auto_export || settings::read_token().is_none() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(AUTO_EXPORT_DELAY).await;
        let _ = app.emit(
            "notion-export-updated",
            ExportEvent { meeting_id: meeting_id.clone(), status: "running", message: String::new(), outcome: None },
        );
        let _ = export_and_report(&app, &pool, &meeting_id, Target::Auto, true).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_items_win_over_parsed_ones_and_show_owner_and_due() {
        let db = vec![store::DbAction {
            text: "write notes".into(),
            owner_label: Some("Sam".into()),
            due_text: Some("Friday".into()),
            done: false,
        }];
        let parsed = vec![markdown::ParsedAction { display: "ignored".into(), done: false }];
        let drafts = task_drafts(db, &parsed);
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].0.text, "**Sam**: write notes (Friday)");
        let drafts = task_drafts(Vec::new(), &parsed);
        assert_eq!(drafts[0].0.text, "ignored");
    }

    #[test]
    fn title_has_a_date_mention_and_meta_line_is_localised() {
        let start = Local::now();
        let title = title_property("  Daily  ", &start);
        assert_eq!(title["title"][0]["text"]["content"], "Daily ");
        assert_eq!(title["title"][1]["mention"]["type"], "date");
        let line = meta_line(&start, Some(42), &["You".into()], &Labels::russian());
        assert!(line.contains("42 мин") && line.contains("Участники: You"));
    }
}
