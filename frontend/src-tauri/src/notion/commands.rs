//! Tauri commands behind Settings → Notion and the meeting page's Notion menu.

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Runtime};

use super::client::{normalize_id, object_title, NotionClient};
use super::export::{self, ExportOutcome, Target};
use super::settings::{self, NotionSettings, ProjectConfig, TasksConfig};
use super::store::{self, ExportRecord, TaskLink};
use super::tasks::{self, ServerStatus};
use crate::state::AppState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotionStatus {
    pub settings: NotionSettings,
    pub token_present: bool,
    pub server: ServerStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInfo {
    pub workspace_name: Option<String>,
    pub user_name: Option<String>,
    pub token_kind: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedObject {
    pub id: String,
    pub name: String,
    pub url: Option<String>,
}

fn redacted(mut settings: NotionSettings) -> NotionSettings {
    settings.link_secret = String::new();
    settings
}

#[tauri::command]
pub async fn notion_get_status() -> Result<NotionStatus, String> {
    Ok(NotionStatus {
        settings: redacted(settings::load()),
        token_present: settings::read_token().is_some(),
        server: tasks::server_status(),
    })
}

#[tauri::command]
pub async fn notion_save_settings<R: Runtime>(app: AppHandle<R>, settings: NotionSettings) -> Result<NotionStatus, String> {
    let previous_port = settings::load().task_link_port;
    let saved = settings::save(settings)?;
    if saved.task_link_port != previous_port || !tasks::server_status().running {
        tasks::start_server(&app);
    }
    notion_get_status().await
}

async fn describe_connection(client: &NotionClient) -> Result<ConnectionInfo, String> {
    let me = client.me().await?;
    let kind = me["type"].as_str().unwrap_or("unknown").to_string();
    let workspace = me["bot"]["workspace_name"]
        .as_str()
        .map(str::to_string)
        .filter(|name| !name.is_empty());
    let user = me["name"].as_str().map(str::to_string).filter(|name| !name.is_empty());
    Ok(ConnectionInfo { workspace_name: workspace, user_name: user, token_kind: kind })
}

/// Validates a token against Notion, then stores it.
#[tauri::command]
pub async fn notion_set_token(token: String) -> Result<ConnectionInfo, String> {
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err("The token is empty".into());
    }
    let info = describe_connection(&NotionClient::new(&token)).await?;
    settings::store_token(&token)?;
    let workspace = info.workspace_name.clone();
    settings::update(move |s| {
        s.enabled = true;
        if workspace.is_some() {
            s.workspace_name = workspace;
        }
    })?;
    Ok(info)
}

#[tauri::command]
pub async fn notion_clear_token() -> Result<(), String> {
    settings::delete_token()?;
    settings::update(|s| s.enabled = false)?;
    Ok(())
}

#[tauri::command]
pub async fn notion_test_connection() -> Result<ConnectionInfo, String> {
    describe_connection(&export::client_from_settings()?).await
}

fn name_key(name: &str) -> String {
    let lowered = name.to_lowercase();
    lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty() && !matches!(*word, "workspace" | "project" | "проект" | "space" | "team"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Pairs a project with a task-tracker project of the same name ("Orion
/// workspace" ↔ "Orion", "Lumenly" ↔ "Lumen"). Returns None when unsure.
fn match_task_project<'a>(project: &str, candidates: &'a [NamedObject]) -> Option<&'a NamedObject> {
    let key = name_key(project);
    if key.chars().count() < 3 {
        return None;
    }
    let exact: Vec<&NamedObject> = candidates.iter().filter(|c| name_key(&c.name) == key).collect();
    if exact.len() == 1 {
        return exact.first().copied();
    }
    let prefixed: Vec<&NamedObject> = candidates
        .iter()
        .filter(|c| {
            let other = name_key(&c.name);
            other.chars().count() >= 3 && (key.starts_with(&other) || other.starts_with(&key))
        })
        .collect();
    if prefixed.len() == 1 {
        prefixed.first().copied()
    } else {
        None
    }
}

async fn task_projects(client: &NotionClient, tasks: &TasksConfig) -> Result<Vec<NamedObject>, String> {
    let Some(source) = tasks.projects_data_source_id.as_deref() else { return Ok(Vec::new()) };
    let rows = client.query_data_source_all(source, None, 5).await?;
    Ok(rows
        .iter()
        .filter(|row| !row["in_trash"].as_bool().unwrap_or(false))
        .map(|row| NamedObject {
            id: row["id"].as_str().unwrap_or_default().to_string(),
            name: object_title(row),
            url: row["url"].as_str().map(str::to_string),
        })
        .filter(|row| !row.id.is_empty() && !row.name.is_empty())
        .collect())
}

fn auto_map(projects: &mut [ProjectConfig], candidates: &[NamedObject]) {
    for project in projects.iter_mut().filter(|p| p.task_project_page_id.is_none()) {
        if let Some(found) = match_task_project(&project.name, candidates) {
            project.task_project_page_id = Some(found.id.clone());
            project.task_project_name = Some(found.name.clone());
        }
    }
}

/// Finds every page titled like `meetingNotesTitle` and treats its parent page
/// as a project. Existing per-project choices are kept.
#[tauri::command]
pub async fn notion_discover_projects() -> Result<Vec<ProjectConfig>, String> {
    let client = export::client_from_settings()?;
    let current = settings::load();
    let wanted = current.meeting_notes_title.trim().to_lowercase();
    let pages = client.search_all(&current.meeting_notes_title, Some("page"), 5).await?;

    let mut found: Vec<ProjectConfig> = Vec::new();
    for page in pages {
        if page["in_trash"].as_bool().unwrap_or(false) || object_title(&page).trim().to_lowercase() != wanted {
            continue;
        }
        let notes_id = page["id"].as_str().unwrap_or_default().to_string();
        let parent = if page["parent"].is_object() { page["parent"].clone() } else { client.page(&notes_id).await?["parent"].clone() };
        if parent["type"].as_str() != Some("page_id") {
            continue;
        }
        let project_id = parent["page_id"].as_str().unwrap_or_default().to_string();
        let Ok(project_page) = client.page(&project_id).await else { continue };
        let name = object_title(&project_page);
        let path = if project_page["parent"]["type"].as_str() == Some("page_id") {
            let grandparent = project_page["parent"]["page_id"].as_str().unwrap_or_default();
            client.page(grandparent).await.ok().map(|p| object_title(&p)).filter(|n| !n.is_empty())
        } else {
            None
        };
        found.push(ProjectConfig {
            page_id: project_id,
            name: if name.is_empty() { "Untitled".into() } else { name },
            meeting_notes_page_id: notes_id,
            meeting_notes_url: page["url"].as_str().map(str::to_string),
            path,
            enabled: true,
            ..Default::default()
        });
    }

    // Keep choices made earlier for projects that still exist.
    for project in found.iter_mut() {
        if let Some(old) = current.project_by_notes_page(&project.meeting_notes_page_id) {
            project.enabled = old.enabled;
            project.profile = old.profile.clone();
            project.task_project_page_id = old.task_project_page_id.clone();
            project.task_project_name = old.task_project_name.clone();
        }
    }
    if let Some(tasks) = &current.tasks {
        if let Ok(candidates) = task_projects(&client, tasks).await {
            auto_map(&mut found, &candidates);
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    let saved = settings::update(|s| s.projects = found)?;
    Ok(saved.projects)
}

#[tauri::command]
pub async fn notion_list_data_sources() -> Result<Vec<NamedObject>, String> {
    let client = export::client_from_settings()?;
    let sources = client.search_all("", Some("data_source"), 3).await?;
    let mut list: Vec<NamedObject> = sources
        .iter()
        .filter(|source| !source["in_trash"].as_bool().unwrap_or(false))
        .map(|source| NamedObject {
            id: source["id"].as_str().unwrap_or_default().to_string(),
            name: object_title(source),
            url: source["url"].as_str().map(str::to_string),
        })
        .filter(|source| !source.id.is_empty())
        .collect();
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(list)
}

fn pick_property(properties: &serde_json::Map<String, Value>, kind: &str, preferred: &[&str]) -> Option<String> {
    let of_kind: Vec<&String> = properties
        .iter()
        .filter(|(_, property)| property["type"].as_str() == Some(kind))
        .map(|(name, _)| name)
        .collect();
    for wanted in preferred {
        if let Some(name) = of_kind.iter().find(|name| name.to_lowercase().contains(wanted)) {
            return Some((*name).clone());
        }
    }
    of_kind.first().map(|name| (*name).clone())
}

/// Reads a task database's schema and picks the title, date, project and
/// description properties. The choices are saved and can be changed in the UI.
#[tauri::command]
pub async fn notion_configure_tasks(data_source_id: String) -> Result<TasksConfig, String> {
    let client = export::client_from_settings()?;
    let source = client.data_source(&data_source_id).await?;
    let properties = source["properties"].as_object().cloned().unwrap_or_default();
    let title_property = pick_property(&properties, "title", &[]).ok_or("That database has no title property")?;
    let due_property = pick_property(&properties, "date", &["due", "срок", "deadline", "date", "дата"]);
    let project_property = properties
        .iter()
        .filter(|(_, p)| p["type"].as_str() == Some("relation"))
        .find(|(name, _)| {
            let name = name.to_lowercase();
            name.contains("project") || name.contains("проект")
        })
        .map(|(name, _)| name.clone());
    let projects_data_source_id = project_property
        .as_ref()
        .and_then(|name| properties[name]["relation"]["data_source_id"].as_str().map(str::to_string));
    let description_property = pick_property(&properties, "rich_text", &["description", "описание", "note", "заметк"]);

    let config = TasksConfig {
        data_source_id: data_source_id.clone(),
        name: object_title(&source),
        title_property,
        due_property,
        project_property,
        description_property,
        projects_data_source_id,
    };
    let candidates = task_projects(&client, &config).await.unwrap_or_default();
    let stored = config.clone();
    settings::update(move |s| {
        s.tasks = Some(stored);
        auto_map(&mut s.projects, &candidates);
    })?;
    Ok(config)
}

#[tauri::command]
pub async fn notion_list_task_projects() -> Result<Vec<NamedObject>, String> {
    let client = export::client_from_settings()?;
    let tasks = settings::load().tasks.ok_or("Choose a task database first")?;
    task_projects(&client, &tasks).await
}

#[tauri::command]
pub async fn notion_search_pages(query: String) -> Result<Vec<NamedObject>, String> {
    let client = export::client_from_settings()?;
    let pages = client.search_all(&query, Some("page"), 1).await?;
    Ok(pages
        .iter()
        .filter(|page| !page["in_trash"].as_bool().unwrap_or(false))
        .filter(|page| page["parent"]["type"].as_str() != Some("data_source_id"))
        .map(|page| NamedObject {
            id: page["id"].as_str().unwrap_or_default().to_string(),
            name: object_title(page),
            url: page["url"].as_str().map(str::to_string),
        })
        .filter(|page| !page.id.is_empty() && !page.name.is_empty())
        .take(30)
        .collect())
}

/// Writes a profile for one project from its most recent meeting notes.
#[tauri::command]
pub async fn notion_build_project_profile(
    state: tauri::State<'_, AppState>,
    meeting_notes_page_id: String,
) -> Result<String, String> {
    let client = export::client_from_settings()?;
    let current = settings::load();
    let project = current
        .project_by_notes_page(&meeting_notes_page_id)
        .cloned()
        .ok_or("Unknown project")?;
    let children = client.block_children_all(&project.meeting_notes_page_id, 3).await?;
    let pages: Vec<(String, String)> = children
        .iter()
        .filter(|block| block["type"].as_str() == Some("child_page"))
        .map(|block| {
            (
                block["id"].as_str().unwrap_or_default().to_string(),
                block["child_page"]["title"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let mut notes: Vec<(String, String)> = Vec::new();
    for (id, title) in pages.iter().rev().take(6) {
        match client.page_markdown(id).await {
            Ok(body) if !body.trim().is_empty() => notes.push((title.clone(), body)),
            Ok(_) => {}
            Err(error) => log::warn!("Skipping meeting note {} for the profile: {}", id, error),
        }
    }
    let profile = super::classify::build_profile(state.db_manager.pool(), &project.name, &notes).await?;
    let target = normalize_id(&project.meeting_notes_page_id);
    let stored = profile.clone();
    settings::update(move |s| {
        if let Some(entry) = s.projects.iter_mut().find(|p| normalize_id(&p.meeting_notes_page_id) == target) {
            entry.profile = stored;
        }
    })?;
    Ok(profile)
}

/// `target`: None = choose automatically (or keep an earlier manual choice),
/// "inbox", or a project's meeting-notes page id.
#[tauri::command]
pub async fn notion_export_meeting<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
    target: Option<String>,
) -> Result<ExportOutcome, String> {
    let target = match target.as_deref().map(str::trim) {
        None | Some("") | Some("auto") => Target::Auto,
        Some("inbox") => Target::Inbox,
        Some(page) => Target::Project(page.to_string()),
    };
    export::export_and_report(&app, state.db_manager.pool(), &meeting_id, target, false).await
}

/// Re-runs project detection, discarding an earlier manual choice.
#[tauri::command]
pub async fn notion_reclassify_meeting<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<ExportOutcome, String> {
    let pool = state.db_manager.pool();
    if let Some(mut record) = store::export_record(pool, &meeting_id).await? {
        if record.project_source == "user" {
            record.project_source = "auto".into();
            store::save_export(pool, &record).await?;
        }
    }
    export::export_and_report(&app, pool, &meeting_id, Target::Auto, false).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingNotionState {
    pub export: Option<ExportRecord>,
    pub tasks: Vec<TaskLink>,
}

#[tauri::command]
pub async fn notion_get_meeting_state(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<MeetingNotionState, String> {
    let pool = state.db_manager.pool();
    Ok(MeetingNotionState {
        export: store::export_record(pool, &meeting_id).await?,
        tasks: store::task_links(pool, &meeting_id).await?,
    })
}

#[tauri::command]
pub async fn notion_create_task<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    link_id: String,
) -> Result<TaskLink, String> {
    tasks::create_task(&app, state.db_manager.pool(), &link_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> NamedObject {
        NamedObject { id: name.to_lowercase(), name: name.into(), url: None }
    }

    #[test]
    fn task_projects_match_by_name_without_workspace_suffix() {
        let candidates = vec![named("Northwind"), named("Lumen"), named("Orion"), named("K9"), named("Tundra")];
        assert_eq!(match_task_project("Orion workspace", &candidates).map(|c| c.name.as_str()), Some("Orion"));
        assert_eq!(match_task_project("Lumenly workspace", &candidates).map(|c| c.name.as_str()), Some("Lumen"));
        assert!(match_task_project("Helix workspace", &candidates).is_none());
        assert!(match_task_project("Workspace", &candidates).is_none());
    }

    #[test]
    fn property_picker_prefers_named_matches() {
        let properties: serde_json::Map<String, Value> = serde_json::from_value(serde_json::json!({
            "Name": { "type": "title" },
            "Created": { "type": "date" },
            "Due": { "type": "date" },
            "Notes": { "type": "rich_text" },
            "Description": { "type": "rich_text" }
        }))
        .unwrap();
        assert_eq!(pick_property(&properties, "title", &[]).as_deref(), Some("Name"));
        assert_eq!(pick_property(&properties, "date", &["due"]).as_deref(), Some("Due"));
        assert_eq!(pick_property(&properties, "rich_text", &["description"]).as_deref(), Some("Description"));
        assert_eq!(pick_property(&properties, "people", &[]), None);
    }
}
