//! Live tests against a real Notion workspace. Ignored by default.
//!
//! Run with a token in a file (never on the command line):
//!
//! ```sh
//! NOTION_TEST_TOKEN_FILE=/path/to/token cargo test -p meetily --lib notion::e2e_tests -- --ignored --nocapture
//! ```
//!
//! They create a private top-level page "Meetily E2E test (safe to delete)",
//! write to it, and move it to the trash at the end. The task test creates one
//! task in `NOTION_TEST_TASKS_DATA_SOURCE` (if set) and trashes it too.

use serde_json::json;

use super::client::{object_title, NotionClient};
use super::markdown::{self, Labels, PageInput, Routing, TaskItem, TranscriptLine};

fn client() -> Option<NotionClient> {
    let path = std::env::var("NOTION_TEST_TOKEN_FILE").ok()?;
    let token = std::fs::read_to_string(path).ok()?;
    Some(NotionClient::new(token.trim()))
}

async fn scratch_page(client: &NotionClient) -> String {
    let page = client
        .create_page(&json!({
            "parent": { "workspace": true },
            "properties": { "title": { "title": [{ "type": "text", "text": { "content": "Meetily E2E test (safe to delete)" } }] } },
            "markdown": "Temporary page written by Meetily's live tests.",
            "markdown_version": "v2"
        }))
        .await
        .expect("create scratch page");
    page["id"].as_str().unwrap().to_string()
}

#[tokio::test]
#[ignore = "Needs a live Notion token (NOTION_TEST_TOKEN_FILE)"]
async fn rest_round_trip_meeting_page_transcript_and_link_swap() {
    let Some(client) = client() else { panic!("set NOTION_TEST_TOKEN_FILE") };
    let me = client.me().await.expect("users/me");
    println!("token type: {}, name: {}", me["type"], me["name"]);

    let meeting_notes = client.search_all("Meeting notes", Some("page"), 2).await.expect("search");
    let titled: Vec<String> = meeting_notes
        .iter()
        .filter(|p| object_title(p).eq_ignore_ascii_case("meeting notes"))
        .map(|p| format!("{} (parent {})", p["id"], p["parent"]["type"]))
        .collect();
    println!("meeting notes pages: {titled:?}");

    let scratch = scratch_page(&client).await;
    let result = async {
        let labels = Labels::russian();
        let link_url = "http://127.0.0.1:47321/t/e2elink1/0123456789abcdef0123456789abcdef";
        let routing = Routing::Auto { project: "Orion workspace".into(), confidence: 0.91, reason: "обсуждали Stripe".into() };
        let page_md = markdown::render_meeting_page(&PageInput {
            labels: &labels,
            meta_line: "30.11.2026 16:30 · 15 мин · Участники: You, Speaker 1".into(),
            routing: &routing,
            tasks: vec![
                (TaskItem { link_id: "e2elink1".into(), display: "**Аня**: проверить Stripe".into(), done: false, task_url: None }, Some(link_url.into())),
                (TaskItem { link_id: "e2elink2".into(), display: "Обновить воронки".into(), done: true, task_url: None }, Some("http://127.0.0.1:47321/t/e2elink2/x".into())),
            ],
            summary: "## Обзор\nОбсудили релиз и **Stripe**. Сравнение: a < b.\n\n## Решения\n- Бэкенд в понедельник",
        });
        let start = chrono::Local::now();
        let page = client
            .create_page(&json!({
                "parent": { "page_id": scratch },
                "properties": { "title": { "title": [
                    { "type": "text", "text": { "content": "Daily " } },
                    { "type": "mention", "mention": { "type": "date", "date": { "start": start.to_rfc3339() } } }
                ] } },
                "markdown": page_md,
                "markdown_version": "v2"
            }))
            .await
            .map_err(|e| format!("create meeting page: {e}"))?;
        let page_id = page["id"].as_str().unwrap().to_string();
        println!("meeting page: {}", page["url"]);
        println!("title as stored: {:?}", object_title(&page));

        let lines: Vec<TranscriptLine> = (0..650)
            .map(|i| TranscriptLine {
                speaker: Some(if i % 2 == 0 { "You".into() } else { "Speaker 1".into() }),
                start_seconds: Some(i as f64 * 4.0),
                text: format!("Реплика номер {i} про релиз <тест>."),
            })
            .collect();
        let transcript_id = super::export::create_transcript_page(&client, &page_id, &labels, &lines)
            .await?
            .ok_or("no transcript page")?;
        let transcript_md = client.page_markdown(&transcript_id).await?;
        println!("--- transcript markdown (first 600 chars) ---\n{}\n---", transcript_md.chars().take(600).collect::<String>());
        let paragraphs = transcript_md.matches("Реплика номер").count();
        println!("transcript paragraphs stored: {paragraphs} (chunks: {})", markdown::render_transcript_chunks(&lines).len());
        if paragraphs < 600 {
            return Err(format!("transcript lost paragraphs: {paragraphs}"));
        }

        let stored = client.page_markdown(&page_id).await?;
        println!("--- stored meeting markdown ---\n{stored}\n---");
        if !stored.contains("/t/e2elink1/") {
            return Err("task link missing from stored page".into());
        }
        super::tasks::mark_link_done(&client, &page_id, "e2elink1", "https://www.notion.so/0123456789abcdef0123456789abcdef").await?;
        let after = client.page_markdown(&page_id).await?;
        if after.contains("/t/e2elink1/") || !after.contains("В трекере") {
            return Err(format!("link was not swapped:\n{after}"));
        }

        // Re-export path: replace the whole page, which also drops the transcript child.
        client
            .update_markdown(&page_id, &json!({
                "type": "replace_content",
                "replace_content": { "new_str": "## Обновлено\nНовый текст.", "allow_deleting_content": true },
                "markdown_version": "v2"
            }))
            .await
            .map_err(|e| format!("replace_content: {e}"))?;
        let replaced = client.page_markdown(&page_id).await?;
        println!("after replace: {replaced}");
        if !replaced.contains("Обновлено") || replaced.contains("<page") {
            return Err(format!("replace_content kept old content:\n{replaced}"));
        }
        Ok::<(), String>(())
    }
    .await;
    client.trash_page(&scratch).await.expect("trash scratch page");
    result.expect("round trip");
}

#[tokio::test]
#[ignore = "Needs a live Notion token and NOTION_TEST_TASKS_DATA_SOURCE"]
async fn task_creation_in_a_real_tracker() {
    let Some(client) = client() else { panic!("set NOTION_TEST_TOKEN_FILE") };
    let Ok(source_id) = std::env::var("NOTION_TEST_TASKS_DATA_SOURCE") else { panic!("set NOTION_TEST_TASKS_DATA_SOURCE") };
    let source = client.data_source(&source_id).await.expect("data source");
    let properties = source["properties"].as_object().cloned().unwrap_or_default();
    let title = properties.iter().find(|(_, p)| p["type"] == "title").map(|(n, _)| n.clone()).expect("title");
    let due = properties.iter().find(|(n, p)| p["type"] == "date" && n.to_lowercase().contains("due")).map(|(n, _)| n.clone());
    let mut props = serde_json::Map::new();
    props.insert(title, json!({ "title": [{ "type": "text", "text": { "content": "Meetily E2E test task (safe to delete)" } }] }));
    if let Some(due) = due {
        props.insert(due, json!({ "date": { "start": chrono::Local::now().format("%Y-%m-%d").to_string() } }));
    }
    let page = client
        .create_page(&json!({ "parent": { "data_source_id": source_id }, "properties": serde_json::Value::Object(props) }))
        .await
        .expect("create task");
    println!("task: {}", page["url"]);
    client.trash_page(page["id"].as_str().unwrap()).await.expect("trash task");
}

#[tokio::test]
#[ignore = "Needs a live Notion token and a signed-in Claude Code CLI"]
async fn classify_synthetic_meetings_with_real_profiles() {
    use super::classify::{build_classify_prompt, parse_classification, profile_prompt, Candidate, MeetingFacts, CLASSIFY_SYSTEM_PROMPT, PROFILE_SYSTEM_PROMPT};
    let Some(client) = client() else { panic!("set NOTION_TEST_TOKEN_FILE") };
    let model = std::env::var("NOTION_TEST_MODEL").unwrap_or_else(|_| "sonnet".into());

    let pages = client.search_all("Meeting notes", Some("page"), 2).await.expect("search");
    let mut candidates = Vec::new();
    for page in pages.iter().filter(|p| object_title(p).eq_ignore_ascii_case("meeting notes")) {
        if page["parent"]["type"] != "page_id" {
            continue;
        }
        let project = client.page(page["parent"]["page_id"].as_str().unwrap()).await.expect("project page");
        let name = object_title(&project);
        let children = client.block_children_all(page["id"].as_str().unwrap(), 2).await.expect("children");
        let mut notes = Vec::new();
        for block in children.iter().filter(|b| b["type"] == "child_page").rev().take(4) {
            if let Ok(body) = client.page_markdown(block["id"].as_str().unwrap()).await {
                notes.push((block["child_page"]["title"].as_str().unwrap_or_default().to_string(), body));
            }
        }
        let profile = if notes.is_empty() {
            String::new()
        } else {
            crate::claude_cli::generate(None, &model, PROFILE_SYSTEM_PROMPT, &profile_prompt(&name, &notes), None)
                .await
                .expect("profile")
        };
        println!("PROFILE {name}: {profile}\n");
        candidates.push(Candidate { key: format!("p{}", candidates.len() + 1), name, profile });
    }
    assert!(!candidates.is_empty(), "no projects found");

    // Cases live outside the repository: they describe the tester's own projects.
    // JSON: [{"title": "...", "transcript": "...", "expected": "<project name part or empty>"}]
    let cases_path = std::env::var("NOTION_TEST_CASES_FILE").expect("set NOTION_TEST_CASES_FILE");
    let cases: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(cases_path).expect("cases file")).expect("cases JSON");
    let meetings: Vec<(String, String, String)> = cases
        .iter()
        .map(|case| (
            case["title"].as_str().unwrap_or_default().to_string(),
            case["transcript"].as_str().unwrap_or_default().to_string(),
            case["expected"].as_str().unwrap_or_default().to_string(),
        ))
        .collect();
    for (title, transcript, expected) in meetings {
        let facts = MeetingFacts {
            title: title.clone(),
            start: chrono::Local::now().format("%Y-%m-%d %H:%M (%A)").to_string(),
            duration_minutes: Some(12),
            speakers: vec!["You".into(), "Speaker 1".into()],
            summary: transcript.clone(),
            transcript: format!("Speaker 1: {transcript}"),
        };
        let answer = crate::claude_cli::generate(None, &model, CLASSIFY_SYSTEM_PROMPT, &build_classify_prompt(&candidates, &facts), None)
            .await
            .expect("classify");
        let parsed = parse_classification(&answer, &candidates).expect("parse");
        let chosen = parsed.project_key.as_deref().and_then(|k| candidates.iter().find(|c| c.key == k)).map(|c| c.name.clone());
        println!("{title}: chosen={chosen:?} confidence={} reason={}", parsed.confidence, parsed.reason);
        if expected.is_empty() {
            assert!(chosen.is_none() || parsed.confidence < 0.6, "personal meeting should not match a project");
        } else {
            assert!(chosen.as_deref().unwrap_or_default().contains(expected.as_str()), "expected {expected}, got {chosen:?}");
        }
    }
}

/// The whole path inside the installed app: a synthetic meeting is written to
/// the app's own database, exported with the app's real settings (projects,
/// profiles, inbox) and summary model, and its task link is opened against the
/// running app's loopback server, which reads the token from the Keychain.
/// The meeting describes a personal errand so no project matches: the page
/// goes to the inbox. Everything created is trashed or deleted afterwards.
#[tokio::test]
#[ignore = "Needs the installed app running, its database (MEETILY_APP_DB) and NOTION_TEST_TOKEN_FILE"]
async fn full_pipeline_against_the_running_app() {
    let Some(client) = client() else { panic!("set NOTION_TEST_TOKEN_FILE") };
    let db_path = std::env::var("MEETILY_APP_DB").expect("set MEETILY_APP_DB");
    // export_meeting reads the token like the app does; point it at the file.
    std::env::set_var("MEETILY_NOTION_TOKEN_FILE", std::env::var("NOTION_TEST_TOKEN_FILE").unwrap());
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{db_path}"))
        .await
        .expect("open app database");

    let meeting_id = format!("e2e-{}", uuid::Uuid::new_v4().simple());
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at) VALUES (?, 'E2E: ремонт ванной', ?, ?)")
        .bind(&meeting_id).bind(&now).bind(&now).execute(&pool).await.expect("meeting");
    for (i, (speaker, text)) in [
        ("You", "Мастер сказал, что плитку привезут в субботу."),
        ("Speaker 1", "Тогда до пятницы нужно выбрать смеситель и купить затирку."),
    ].iter().enumerate() {
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, speaker, audio_start_time, audio_end_time) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(format!("{meeting_id}-{i}")).bind(&meeting_id).bind(text).bind(&now).bind(speaker)
            .bind(i as f64 * 30.0).bind(i as f64 * 30.0 + 25.0)
            .execute(&pool).await.expect("transcript");
    }
    let summary = serde_json::json!({ "markdown": "## Обзор\nОбсудили ремонт ванной: плитку привезут в субботу.\n\n## Задачи\n- [ ] Выбрать смеситель до пятницы\n- [ ] Купить затирку" });
    sqlx::query("INSERT INTO summary_processes (meeting_id, status, created_at, updated_at, result) VALUES (?, 'completed', ?, ?, ?)")
        .bind(&meeting_id).bind(&now).bind(&now).bind(summary.to_string())
        .execute(&pool).await.expect("summary");

    let mut created_task: Option<String> = None;
    let mut page: Option<String> = None;
    let result = async {
        let outcome = super::export::export_meeting(&pool, &meeting_id, super::export::Target::Auto).await?;
        println!("export: {} source={} project={:?} reason={:?}", outcome.page_url, outcome.project_source, outcome.project_name, outcome.reason);
        let record = super::store::export_record(&pool, &meeting_id).await?.ok_or("no export record")?;
        page = Some(record.page_id.clone());
        if outcome.project_source != "inbox" {
            return Err(format!("a personal errand should go to the inbox, went to {:?}", outcome.project_name));
        }
        let links = super::store::task_links(&pool, &meeting_id).await?;
        println!("task links: {}", links.len());
        let link = links.first().ok_or("no task links")?;
        let url = super::export::task_link_url(&super::settings::load(), &link.id);
        let response = reqwest::get(&url).await.map_err(|e| format!("app server: {e}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        println!("task link → {status}");
        if !status.is_success() {
            return Err(format!("app server answered {status}: {body}"));
        }
        let updated = super::store::task_link(&pool, &link.id).await?.ok_or("link vanished")?;
        created_task = updated.task_page_id.clone();
        println!("task created by the app: {:?}", updated.task_url);
        let markdown = client.page_markdown(&record.page_id).await?;
        println!("--- exported page ---\n{markdown}\n---");
        if !markdown.contains("В трекере") {
            return Err("the meeting page does not show the done marker".into());
        }
        Ok::<(), String>(())
    }
    .await;

    if let Some(task) = &created_task {
        let _ = client.trash_page(task).await;
    }
    if let Some(page) = &page {
        let _ = client.trash_page(page).await;
    }
    for table in ["notion_task_links", "notion_exports", "summary_processes", "transcripts"] {
        let _ = sqlx::query(&format!("DELETE FROM {table} WHERE meeting_id = ?")).bind(&meeting_id).execute(&pool).await;
    }
    let _ = sqlx::query("DELETE FROM meetings WHERE id = ?").bind(&meeting_id).execute(&pool).await;
    result.expect("full pipeline");
}
