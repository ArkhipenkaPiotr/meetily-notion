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
        let paragraphs = transcript_md.matches("**You**").count() + transcript_md.matches("**Speaker 1**").count();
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
