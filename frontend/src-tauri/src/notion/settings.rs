//! Persisted Notion settings and token storage.
//!
//! Everything here is per-user configuration, so it lives in the install data
//! root (`notion_sync.json`), never in the repository. The token is a secret
//! and is kept out of that file: on macOS it goes to the login Keychain, on
//! other platforms to a separate file readable only by the user.

use std::sync::Mutex;

use rand::RngCore;
use serde::{Deserialize, Serialize};

const SETTINGS_FILE: &str = "notion_sync.json";
#[cfg(not(target_os = "macos"))]
const TOKEN_FILE: &str = "notion_token";
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Meetily Notion sync";
#[cfg(target_os = "macos")]
const KEYCHAIN_ACCOUNT: &str = "notion-token";

pub const DEFAULT_TASK_LINK_PORT: u16 = 47321;

static CACHE: Mutex<Option<NotionSettings>> = Mutex::new(None);

/// One project: a page that has a child page named like
/// `meeting_notes_title`. Meetings about it are written under that child.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectConfig {
    /// The project page (parent of "Meeting notes").
    pub page_id: String,
    pub name: String,
    pub meeting_notes_page_id: String,
    pub meeting_notes_url: Option<String>,
    /// Breadcrumb of the project page, e.g. "Acme workspace".
    pub path: Option<String>,
    /// Excluded projects are never chosen by the classifier.
    pub enabled: bool,
    /// Free text describing the project for the classifier: product names,
    /// people, recurring meetings. Generated from past notes or written by hand.
    pub profile: String,
    /// Matching page in the task tracker's projects database, if any.
    pub task_project_page_id: Option<String>,
    pub task_project_name: Option<String>,
}

/// Where "add to task tracker" creates tasks, and which properties it fills.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct TasksConfig {
    pub data_source_id: String,
    pub name: String,
    pub title_property: String,
    /// Date property set to the day the button is clicked.
    pub due_property: Option<String>,
    /// Relation property pointing at the projects database.
    pub project_property: Option<String>,
    /// Text property that receives a link back to the meeting.
    pub description_property: Option<String>,
    /// Data source the project relation points to.
    pub projects_data_source_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct NotionSettings {
    pub enabled: bool,
    /// Export automatically when a summary finishes.
    pub auto_export: bool,
    /// Child page title that marks a project, matched case-insensitively.
    pub meeting_notes_title: String,
    /// Page for meetings no project matched confidently.
    pub inbox_title: String,
    pub inbox_page_id: Option<String>,
    pub inbox_url: Option<String>,
    /// Where to create the inbox page. None = top level of the workspace,
    /// which works with personal access tokens only.
    pub inbox_parent_page_id: Option<String>,
    /// Classifier confidence below which a meeting goes to the inbox.
    pub confidence_threshold: f32,
    pub include_transcript: bool,
    pub projects: Vec<ProjectConfig>,
    pub tasks: Option<TasksConfig>,
    /// Loopback port serving the task links embedded in exported pages.
    pub task_link_port: u16,
    /// Key for signing task links. Generated on first use; never exported.
    pub link_secret: String,
    pub workspace_name: Option<String>,
}

impl Default for NotionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_export: true,
            meeting_notes_title: "Meeting notes".into(),
            inbox_title: "Unsorted meetings".into(),
            inbox_page_id: None,
            inbox_url: None,
            inbox_parent_page_id: None,
            confidence_threshold: 0.6,
            include_transcript: true,
            projects: Vec::new(),
            tasks: None,
            task_link_port: DEFAULT_TASK_LINK_PORT,
            link_secret: String::new(),
            workspace_name: None,
        }
    }
}

impl NotionSettings {
    pub fn enabled_projects(&self) -> impl Iterator<Item = &ProjectConfig> {
        self.projects.iter().filter(|project| project.enabled)
    }

    pub fn project_by_notes_page(&self, notes_page_id: &str) -> Option<&ProjectConfig> {
        let wanted = super::client::normalize_id(notes_page_id);
        self.projects
            .iter()
            .find(|project| super::client::normalize_id(&project.meeting_notes_page_id) == wanted)
    }

    fn sanitize(&mut self) {
        if self.meeting_notes_title.trim().is_empty() {
            self.meeting_notes_title = "Meeting notes".into();
        }
        if self.inbox_title.trim().is_empty() {
            self.inbox_title = "Unsorted meetings".into();
        }
        if !(0.0..=1.0).contains(&self.confidence_threshold) || self.confidence_threshold.is_nan() {
            self.confidence_threshold = 0.6;
        }
        if self.task_link_port < 1024 {
            self.task_link_port = DEFAULT_TASK_LINK_PORT;
        }
        if self.link_secret.len() < 32 {
            let mut bytes = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut bytes);
            self.link_secret = bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
}

fn settings_path() -> std::path::PathBuf {
    crate::paths::install_data_root().join(SETTINGS_FILE)
}

pub fn load() -> NotionSettings {
    if let Some(cached) = CACHE.lock().unwrap().clone() {
        return cached;
    }
    let mut settings = std::fs::read(settings_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<NotionSettings>(&bytes).ok())
        .unwrap_or_default();
    let before = settings.link_secret.clone();
    settings.sanitize();
    if settings.link_secret != before {
        // Persist the freshly generated link secret so earlier links keep working.
        let _ = write(&settings);
    }
    *CACHE.lock().unwrap() = Some(settings.clone());
    settings
}

fn write(settings: &NotionSettings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Saves settings. The link secret is kept from the stored copy: the UI never
/// sees it, and replacing it would break links already written to Notion.
pub fn save(mut settings: NotionSettings) -> Result<NotionSettings, String> {
    let current = load();
    settings.link_secret = current.link_secret;
    settings.sanitize();
    write(&settings)?;
    *CACHE.lock().unwrap() = Some(settings.clone());
    Ok(settings)
}

/// Applies `change` to the stored settings and saves the result.
pub fn update(change: impl FnOnce(&mut NotionSettings)) -> Result<NotionSettings, String> {
    let mut settings = load();
    change(&mut settings);
    save(settings)
}

// ============================================================================
// Token storage
// ============================================================================

/// Development and test override: a file holding the token. Keeps tests and
/// scripted setups away from the Keychain prompt a differently signed binary
/// would trigger. Never set in normal use.
const TOKEN_FILE_ENV: &str = "MEETILY_NOTION_TOKEN_FILE";

fn token_from_env_file() -> Option<String> {
    let path = std::env::var_os(TOKEN_FILE_ENV)?;
    std::fs::read_to_string(path)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

#[cfg(target_os = "macos")]
pub fn read_token() -> Option<String> {
    use security_framework::passwords::get_generic_password;
    if let Some(token) = token_from_env_file() {
        return Some(token);
    }
    get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

#[cfg(target_os = "macos")]
pub fn store_token(token: &str) -> Result<(), String> {
    use security_framework::passwords::set_generic_password;
    set_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, token.trim().as_bytes())
        .map_err(|e| format!("Could not save the Notion token to the Keychain: {e}"))
}

#[cfg(target_os = "macos")]
pub fn delete_token() -> Result<(), String> {
    use security_framework::passwords::delete_generic_password;
    match delete_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT) {
        Ok(()) => Ok(()),
        // errSecItemNotFound: nothing to delete.
        Err(error) if error.code() == -25300 => Ok(()),
        Err(error) => Err(format!("Could not remove the Notion token from the Keychain: {error}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn token_path() -> std::path::PathBuf {
    crate::paths::install_data_root().join(TOKEN_FILE)
}

#[cfg(not(target_os = "macos"))]
pub fn read_token() -> Option<String> {
    if let Some(token) = token_from_env_file() {
        return Some(token);
    }
    std::fs::read_to_string(token_path())
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

#[cfg(not(target_os = "macos"))]
pub fn store_token(token: &str) -> Result<(), String> {
    let path = token_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, token.trim()).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn delete_token() -> Result<(), String> {
    match std::fs::remove_file(token_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_fills_secret_and_repairs_bad_values() {
        let mut settings = NotionSettings {
            confidence_threshold: 3.0,
            task_link_port: 80,
            meeting_notes_title: "  ".into(),
            ..Default::default()
        };
        settings.sanitize();
        assert_eq!(settings.confidence_threshold, 0.6);
        assert_eq!(settings.task_link_port, DEFAULT_TASK_LINK_PORT);
        assert_eq!(settings.meeting_notes_title, "Meeting notes");
        assert_eq!(settings.link_secret.len(), 64);
        let secret = settings.link_secret.clone();
        settings.sanitize();
        assert_eq!(settings.link_secret, secret, "an existing secret is kept");
    }

    #[test]
    fn settings_round_trip_with_camel_case_and_missing_fields() {
        let parsed: NotionSettings =
            serde_json::from_str(r#"{"enabled":true,"meetingNotesTitle":"Встречи"}"#).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.meeting_notes_title, "Встречи");
        assert!(parsed.auto_export, "missing fields take defaults");
        assert_eq!(parsed.task_link_port, DEFAULT_TASK_LINK_PORT);
    }
}
