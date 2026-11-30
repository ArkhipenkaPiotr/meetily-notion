//! Pure rendering of a meeting into Notion-flavored Markdown.
//!
//! Nothing here talks to Notion or the database, so every rule is unit tested:
//! finding the action section in a summary (English and Russian headings),
//! escaping text for Notion, the task-link markup that a later click replaces,
//! and splitting long transcripts into request-sized chunks.

use once_cell::sync::Lazy;
use regex::Regex;

/// Notion rejects rich text longer than 2000 characters; keep a margin.
const MAX_PARAGRAPH_CHARS: usize = 1800;
/// Transcript chunk limits for one create/append request (the API caps a
/// payload at 1000 blocks and 500 KB).
const MAX_CHUNK_PARAGRAPHS: usize = 300;
const MAX_CHUNK_CHARS: usize = 120_000;

/// User-facing words written into Notion, in the summary's language.
#[derive(Debug, Clone, PartialEq)]
pub struct Labels {
    pub tasks: &'static str,
    pub add_to_tracker: &'static str,
    pub in_tracker: &'static str,
    pub transcript: &'static str,
    pub recorded: &'static str,
    pub minutes: &'static str,
    pub speakers: &'static str,
    pub auto_project: &'static str,
    pub inbox_note: &'static str,
    pub inbox_hint: &'static str,
    pub from_meeting: &'static str,
    pub due: &'static str,
    pub russian: bool,
}

impl Labels {
    pub fn english() -> Self {
        Self {
            tasks: "Action items",
            add_to_tracker: "➕ Add to tracker",
            in_tracker: "In tracker",
            transcript: "Transcript",
            recorded: "Recorded with Meetily",
            minutes: "min",
            speakers: "Speakers",
            auto_project: "Project chosen automatically",
            inbox_note: "No project matched confidently",
            inbox_hint: "move this page under the right project's meeting notes, or pick the project in Meetily",
            from_meeting: "From meeting",
            due: "due",
            russian: false,
        }
    }

    pub fn russian() -> Self {
        Self {
            tasks: "Задачи",
            add_to_tracker: "➕ В трекер",
            in_tracker: "В трекере",
            transcript: "Транскрипт",
            recorded: "Записано в Meetily",
            minutes: "мин",
            speakers: "Участники",
            auto_project: "Проект определён автоматически",
            inbox_note: "Проект не удалось определить уверенно",
            inbox_hint: "перенесите страницу в Meeting notes нужного проекта или выберите проект в Meetily",
            from_meeting: "Из встречи",
            due: "срок",
            russian: true,
        }
    }

    /// Russian labels when most letters of `sample` are Cyrillic.
    pub fn for_text(sample: &str) -> Self {
        if looks_russian(sample) {
            Self::russian()
        } else {
            Self::english()
        }
    }
}

pub fn looks_russian(text: &str) -> bool {
    let (mut cyrillic, mut latin) = (0usize, 0usize);
    for c in text.chars() {
        if ('\u{0400}'..='\u{04FF}').contains(&c) {
            cyrillic += 1;
        } else if c.is_ascii_alphabetic() {
            latin += 1;
        }
    }
    cyrillic > 0 && cyrillic * 10 >= (cyrillic + latin) * 4
}

// ============================================================================
// Action section
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAction {
    /// The item as written, inline Markdown kept, list marker removed.
    pub display: String,
    pub done: bool,
}

static HEADING_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(#{1,6})\s+(.+?)\s*#*\s*$").unwrap());
static BOLD_HEADING_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\*\*(.+?)\*\*:?\s*$").unwrap());
static LIST_ITEM_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(\s*)(?:[-*+•]|\d+[.)])\s+(?:\[([ xX])\]\s+)?(.*)$").unwrap());
static NONE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(?:none|n/a|нет|отсутствуют|no (?:action items?|actions|tasks|follow[- ]?ups?|next steps)\b.*|задач нет.*)\.?$")
        .unwrap()
});

/// Heading words that open an action section. Matched as a prefix of the
/// normalised heading, so "Задачи и следующие шаги" and "Action items & owners"
/// both count.
const ACTION_HEADINGS: &[&str] = &[
    "action items", "action item", "action points", "actions", "next steps", "next step",
    "to-dos", "to-do", "todos", "todo", "to do", "follow-ups", "follow-up", "follow ups",
    "tasks", "assignments", "commitments", "deliverables",
    "задачи", "задача", "следующие шаги", "дальнейшие шаги", "действия", "поручения",
    "план действий", "что сделать", "экшн айтемы", "экшн-айтемы", "договоренности и задачи",
];

static ASIDE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\([^)]*\)").unwrap());

fn normalize_heading(raw: &str) -> String {
    let lowered = raw.to_lowercase().replace('ё', "е");
    // Drop asides like "(owners)" and leading numbering such as "3." or "2)".
    let without_aside = ASIDE_RE.replace_all(&lowered, " ");
    let cleaned: String = without_aside
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '&' { c } else { ' ' })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ' || c == '-')
        .trim()
        .to_string()
}

/// Matches the frontend's rule (`lib/action-items.ts`): the heading is an
/// action keyword, optionally joined to a companion ("… и сроки",
/// "… & owners"). "Задачи бизнеса на квартал" is not an action section.
pub fn is_action_heading(raw: &str) -> bool {
    let heading = normalize_heading(raw);
    ACTION_HEADINGS.iter().any(|key| {
        if heading == *key {
            return true;
        }
        let Some(rest) = heading.strip_prefix(key) else { return false };
        let joined = [" и ", " & ", " and ", " - "].iter().any(|joiner| rest.starts_with(joiner));
        joined && rest.chars().count() <= 32
    })
}

/// Heading level of a line: 1-6 for `#` headings, 7 for a bold-only line.
fn heading_level(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim();
    if let Some(captures) = HEADING_RE.captures(trimmed) {
        return Some((captures[1].len(), captures[2].to_string()));
    }
    if let Some(captures) = BOLD_HEADING_RE.captures(trimmed) {
        return Some((7, captures[1].to_string()));
    }
    None
}

/// Finds the first action section in `markdown`. Returns the summary without
/// that section and the items it listed. When no section is recognised, or it
/// holds no list items, the summary is returned unchanged.
pub fn split_action_section(markdown: &str) -> (String, Vec<ParsedAction>) {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut in_fence = false;
    let mut start: Option<(usize, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((level, text)) = heading_level(line) {
            if is_action_heading(&text) {
                start = Some((index, level));
                break;
            }
        }
    }
    let Some((start, level)) = start else {
        return (markdown.to_string(), Vec::new());
    };

    let mut end = lines.len();
    for (offset, line) in lines[start + 1..].iter().enumerate() {
        if let Some((next_level, _)) = heading_level(line) {
            // A bold pseudo-heading section ends at any heading; a real one at
            // a heading of the same or higher rank.
            if next_level <= level || level == 7 {
                end = start + 1 + offset;
                break;
            }
        }
    }

    let items = parse_section_items(&lines[start + 1..end]);
    if items.is_empty() {
        return (markdown.to_string(), Vec::new());
    }

    let mut remaining: Vec<&str> = Vec::with_capacity(lines.len());
    remaining.extend_from_slice(&lines[..start]);
    remaining.extend_from_slice(&lines[end..]);
    (tidy_blank_lines(&remaining.join("\n")), items)
}

fn parse_section_items(lines: &[&str]) -> Vec<ParsedAction> {
    let mut items: Vec<ParsedAction> = Vec::new();
    let table: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.trim_start().starts_with('|'))
        .collect();
    if !table.is_empty() {
        items.extend(parse_table(&table));
    }
    for line in lines {
        if line.trim_start().starts_with('|') {
            continue;
        }
        if let Some(captures) = LIST_ITEM_RE.captures(line) {
            let text = captures[3].trim().to_string();
            if text.is_empty() || NONE_RE.is_match(&strip_inline(&text)) {
                continue;
            }
            let done = captures.get(2).map(|m| m.as_str().eq_ignore_ascii_case("x")).unwrap_or(false);
            items.push(ParsedAction { display: text, done });
        } else if !line.trim().is_empty() {
            // A wrapped continuation line belongs to the previous item.
            if let Some(last) = items.last_mut() {
                if line.starts_with(' ') || line.starts_with('\t') {
                    last.display.push(' ');
                    last.display.push_str(line.trim());
                }
            }
        }
    }
    items
}

fn split_row(row: &str) -> Vec<String> {
    row.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn parse_table(rows: &[&str]) -> Vec<ParsedAction> {
    let grid: Vec<Vec<String>> = rows
        .iter()
        .map(|row| split_row(row))
        .filter(|cells| !cells.iter().all(|cell| cell.chars().all(|c| matches!(c, '-' | ':' | ' '))))
        .collect();
    if grid.is_empty() {
        return Vec::new();
    }
    let header: Vec<String> = grid[0].iter().map(|cell| cell.to_lowercase()).collect();
    let find = |words: &[&str]| header.iter().position(|cell| words.iter().any(|w| cell.contains(w)));
    let task_at = find(&["task", "action", "item", "to-do", "todo", "задач", "действ", "что"]);
    let owner_at = find(&["owner", "assignee", "who", "responsible", "ответствен", "кто", "исполнит"]);
    let due_at = find(&["due", "deadline", "when", "срок", "когда", "дедлайн"]);
    let has_header = task_at.is_some() || owner_at.is_some() || due_at.is_some();
    let task_at = task_at.unwrap_or(0);
    grid.iter()
        .skip(usize::from(has_header))
        .filter_map(|cells| {
            let task = cells.get(task_at)?.trim().to_string();
            if task.is_empty() || task == "-" || task == "—" {
                return None;
            }
            let owner = owner_at.and_then(|i| cells.get(i)).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != "-");
            let due = due_at.and_then(|i| cells.get(i)).map(|s| s.trim()).filter(|s| !s.is_empty() && *s != "-");
            let mut display = match owner {
                Some(owner) => format!("**{owner}**: {task}"),
                None => task,
            };
            if let Some(due) = due {
                display.push_str(&format!(" ({due})"));
            }
            Some(ParsedAction { display, done: false })
        })
        .collect()
}

fn tidy_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.lines() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

static LINK_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());

/// Plain text of inline Markdown: links keep their label, emphasis and code
/// markers are dropped. Used for task names, which Notion stores as text.
pub fn strip_inline(text: &str) -> String {
    let unlinked = LINK_RE.replace_all(text, "$1");
    let mut plain = unlinked.replace("**", "").replace("__", "").replace('`', "");
    plain = plain
        .split_whitespace()
        .map(|word| word.trim_matches(|c| c == '*' || c == '_'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    plain.trim().to_string()
}

// ============================================================================
// Escaping
// ============================================================================

/// Escapes text so Notion keeps it literal: `<` would otherwise open a Notion
/// tag. Used for transcript lines and other plain text.
pub fn escape_text(text: &str) -> String {
    text.replace('<', "&lt;").replace('>', "&gt;")
}

/// Escapes `<` in Markdown outside fenced code, leaving Markdown syntax alone.
pub fn escape_markdown(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut in_fence = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
        } else if in_fence {
            out.push_str(line);
        } else {
            out.push_str(&line.replace('<', "&lt;"));
        }
        out.push('\n');
    }
    out
}

// ============================================================================
// Task links
// ============================================================================

/// A task as it appears on the meeting page.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskItem {
    pub link_id: String,
    /// Inline Markdown shown on the page.
    pub display: String,
    pub done: bool,
    /// Set once the task exists in the tracker.
    pub task_url: Option<String>,
}

/// The clickable "add to tracker" link. A click replaces exactly this string,
/// so it must stay stable and unique: the link id is part of the URL path.
pub fn task_button(url: &str, labels: &Labels) -> String {
    format!("[{}]({})", labels.add_to_tracker, url)
}

pub fn task_done_marker(task_url: &str, labels: &Labels) -> String {
    format!("✅ [{}]({})", labels.in_tracker, task_url)
}

pub fn render_task_line(item: &TaskItem, link_url: Option<&str>, labels: &Labels) -> String {
    let checkbox = if item.done { "- [x]" } else { "- [ ]" };
    let display = escape_markdown(&item.display).trim().to_string();
    let suffix = match (&item.task_url, link_url) {
        (Some(task_url), _) => format!(" · {}", task_done_marker(task_url, labels)),
        (None, Some(url)) if !item.done => format!(" · {}", task_button(url, labels)),
        _ => String::new(),
    };
    format!("{checkbox} {display}{suffix}")
}

// ============================================================================
// Meeting page
// ============================================================================

#[derive(Debug, Clone)]
pub enum Routing {
    /// Classifier picked a project with this confidence and reason.
    Auto { project: String, confidence: f32, reason: String },
    /// The user picked the project; no explanation needed.
    User,
    /// No confident match; the page sits in the inbox.
    Inbox { reason: String },
}

pub struct PageInput<'a> {
    pub labels: &'a Labels,
    /// e.g. "30.11.2026 16:30 · 42 мин · Участники: You, Speaker 1"
    pub meta_line: String,
    pub routing: &'a Routing,
    pub tasks: Vec<(TaskItem, Option<String>)>,
    /// Summary without its action section.
    pub summary: &'a str,
}

pub fn render_meeting_page(input: &PageInput<'_>) -> String {
    let labels = input.labels;
    let mut blocks: Vec<String> = Vec::new();

    let mut meta = format!("{} · {}", labels.recorded, escape_text(&input.meta_line));
    match input.routing {
        Routing::Auto { project, confidence, reason } => {
            meta.push_str(&format!(
                " · {}: {} ({:.0}%)",
                labels.auto_project,
                escape_text(project),
                confidence * 100.0
            ));
            if !reason.trim().is_empty() {
                meta.push_str(&format!(" — {}", escape_text(reason.trim())));
            }
        }
        Routing::User => {}
        Routing::Inbox { .. } => {}
    }
    blocks.push(format!("<span color=\"gray\">{meta}</span>"));

    if let Routing::Inbox { reason } = input.routing {
        let mut text = format!("{}: {}.", labels.inbox_note, labels.inbox_hint);
        if !reason.trim().is_empty() {
            text.push_str(&format!(" {}", escape_text(reason.trim())));
        }
        blocks.push(format!("<callout icon=\"🗂️\" color=\"yellow_bg\">\n{text}\n</callout>"));
    }

    if !input.tasks.is_empty() {
        blocks.push(format!("## {}", labels.tasks));
        let lines: Vec<String> = input
            .tasks
            .iter()
            .map(|(item, url)| render_task_line(item, url.as_deref(), labels))
            .collect();
        blocks.push(lines.join("\n"));
    }

    let summary = escape_markdown(input.summary);
    let summary = summary.trim();
    if !summary.is_empty() {
        blocks.push(summary.to_string());
    }

    blocks.join("\n\n")
}

// ============================================================================
// Transcript
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptLine {
    pub speaker: Option<String>,
    pub start_seconds: Option<f64>,
    pub text: String,
}

pub fn format_timestamp(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 { seconds as u64 } else { 0 };
    let (hours, minutes, secs) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

/// Splits `text` into pieces of at most `limit` characters, preferring
/// sentence, then word boundaries.
fn split_long(text: &str, limit: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest: &str = text.trim();
    while rest.chars().count() > limit {
        let byte_limit = rest.char_indices().nth(limit).map(|(i, _)| i).unwrap_or(rest.len());
        let window = &rest[..byte_limit];
        let cut = window
            .rfind(". ")
            .or_else(|| window.rfind("? "))
            .or_else(|| window.rfind("! "))
            .map(|i| i + 1)
            .filter(|i| *i > byte_limit / 2)
            .or_else(|| window.rfind(' ').filter(|i| *i > byte_limit / 2))
            .unwrap_or(byte_limit);
        pieces.push(rest[..cut].trim().to_string());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        pieces.push(rest.to_string());
    }
    pieces
}

/// Renders the transcript as speaker paragraphs, merging consecutive lines of
/// the same speaker, and splits the result into request-sized chunks.
pub fn render_transcript_chunks(lines: &[TranscriptLine]) -> Vec<String> {
    // Merge consecutive turns of one speaker into a paragraph.
    let mut turns: Vec<(Option<String>, Option<f64>, String)> = Vec::new();
    for line in lines {
        let text = line.text.trim();
        if text.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some((speaker, _, body))
                if *speaker == line.speaker && body.chars().count() + text.chars().count() < MAX_PARAGRAPH_CHARS =>
            {
                body.push(' ');
                body.push_str(text);
            }
            _ => turns.push((line.speaker.clone(), line.start_seconds, text.to_string())),
        }
    }

    let mut paragraphs: Vec<String> = Vec::new();
    for (speaker, start, body) in turns {
        let label = speaker.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("—");
        let time = start.map(format_timestamp).unwrap_or_default();
        let prefix = if time.is_empty() {
            format!("**{}**", escape_text(label))
        } else {
            format!("**{}** <span color=\"gray\">{}</span>", escape_text(label), time)
        };
        for (index, piece) in split_long(&body, MAX_PARAGRAPH_CHARS).into_iter().enumerate() {
            let piece = escape_text(&piece);
            if index == 0 {
                paragraphs.push(format!("{prefix}: {piece}"));
            } else {
                paragraphs.push(piece);
            }
        }
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_chars = 0;
    for paragraph in paragraphs {
        let size = paragraph.chars().count();
        if !current.is_empty() && (current.len() >= MAX_CHUNK_PARAGRAPHS || current_chars + size > MAX_CHUNK_CHARS) {
            chunks.push(current.join("\n\n"));
            current.clear();
            current_chars = 0;
        }
        current_chars += size;
        current.push(paragraph);
    }
    if !current.is_empty() {
        chunks.push(current.join("\n\n"));
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    const RU_SUMMARY: &str = "## Обзор\nОбсудили релиз.\n\n## Задачи и следующие шаги\n\n- [ ] Аня проверит Stripe после фикса\n- [ ] **Иван**: подготовит Android paywall\n  к понедельнику\n- [x] Обновить воронки\n\n## Релиз\n- Бэкенд в понедельник\n";

    #[test]
    fn finds_russian_action_sections_and_removes_them() {
        let (rest, items) = split_action_section(RU_SUMMARY);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].display, "Аня проверит Stripe после фикса");
        assert_eq!(items[1].display, "**Иван**: подготовит Android paywall к понедельнику");
        assert!(items[2].done);
        assert!(!rest.contains("Задачи"));
        assert!(rest.contains("## Обзор") && rest.contains("## Релиз") && rest.contains("Бэкенд"));
    }

    #[test]
    fn recognises_english_and_bold_headings() {
        assert!(is_action_heading("Action Items & Owners"));
        assert!(is_action_heading("3. Next steps"));
        assert!(is_action_heading("✅ Задачи"));
        assert!(is_action_heading("Следующие шаги (владельцы)"));
        assert!(!is_action_heading("Actionable insights from the market"));
        assert!(!is_action_heading("Релиз"));
        assert!(!is_action_heading("Задачи бизнеса на квартал"));
        assert!(is_action_heading("Задачи и ответственные"));
        let (rest, items) = split_action_section("Intro\n\n**Action items:**\n1. Ship it\n2) Write notes\n\n**Risks**\n- none\n");
        assert_eq!(items.iter().map(|i| i.display.as_str()).collect::<Vec<_>>(), vec!["Ship it", "Write notes"]);
        assert!(rest.contains("**Risks**"));
    }

    #[test]
    fn leaves_summary_alone_without_items() {
        let text = "## Tasks\nNothing was assigned today.\n\n## Notes\n- x";
        let (rest, items) = split_action_section(text);
        assert!(items.is_empty());
        assert_eq!(rest, text);
        let (_, items) = split_action_section("## Задачи\n- Нет\n");
        assert!(items.is_empty(), "a 'none' bullet is not a task");
    }

    #[test]
    fn parses_task_tables() {
        let md = "## Action items\n| Task | Owner | Due |\n|---|---|---|\n| Draft plan | Ann | Friday |\n| Review | - | - |\n";
        let (_, items) = split_action_section(md);
        assert_eq!(items[0].display, "**Ann**: Draft plan (Friday)");
        assert_eq!(items[1].display, "Review");
    }

    #[test]
    fn strips_inline_markdown_for_task_names() {
        assert_eq!(strip_inline("**Иван**: [воронка](https://x.y) `prod` _срочно_"), "Иван: воронка prod срочно");
    }

    #[test]
    fn task_lines_carry_a_replaceable_button_or_done_marker() {
        let labels = Labels::russian();
        let mut item = TaskItem { link_id: "a1".into(), display: "Сделать <b>это</b>".into(), done: false, task_url: None };
        let url = "http://127.0.0.1:47321/t/a1/sig";
        let line = render_task_line(&item, Some(url), &labels);
        assert_eq!(line, "- [ ] Сделать &lt;b>это&lt;/b> · [➕ В трекер](http://127.0.0.1:47321/t/a1/sig)");
        assert!(line.contains(&task_button(url, &labels)));
        item.task_url = Some("https://www.notion.so/x".into());
        assert!(render_task_line(&item, Some(url), &labels).ends_with("✅ [В трекере](https://www.notion.so/x)"));
        item.task_url = None;
        item.done = true;
        assert_eq!(render_task_line(&item, Some(url), &labels), "- [x] Сделать &lt;b>это&lt;/b>");
    }

    #[test]
    fn page_mentions_routing_and_escapes_summary() {
        let labels = Labels::english();
        let routing = Routing::Auto { project: "Orion".into(), confidence: 0.86, reason: "Stripe and Sam".into() };
        let page = render_meeting_page(&PageInput {
            labels: &labels,
            meta_line: "2026-11-30 16:30 · 42 min".into(),
            routing: &routing,
            tasks: vec![(TaskItem { link_id: "x".into(), display: "Ship".into(), done: false, task_url: None }, Some("http://127.0.0.1:1/t/x/s".into()))],
            summary: "## Notes\nUse a<b tag\n```\nkeep <this>\n```",
        });
        assert!(page.contains("Project chosen automatically: Orion (86%) — Stripe and Sam"));
        // Notion-flavored Markdown separates blocks with a blank line.
        assert!(page.contains("## Action items\n\n- [ ] Ship · [➕ Add to tracker](http://127.0.0.1:1/t/x/s)"));
        assert!(page.contains("a&lt;b tag") && page.contains("keep <this>"));
        let inbox = Routing::Inbox { reason: "Several projects fit".into() };
        let page = render_meeting_page(&PageInput { labels: &labels, meta_line: "m".into(), routing: &inbox, tasks: vec![], summary: "" });
        assert!(page.contains("<callout") && page.contains("Several projects fit"));
        assert!(!page.contains("## Action items"));
    }

    #[test]
    fn transcript_merges_speakers_and_splits_long_text() {
        let lines = vec![
            TranscriptLine { speaker: Some("You".into()), start_seconds: Some(5.0), text: "Привет".into() },
            TranscriptLine { speaker: Some("You".into()), start_seconds: Some(7.0), text: "как дела?".into() },
            TranscriptLine { speaker: Some("Speaker 1".into()), start_seconds: Some(3725.0), text: "x < y".into() },
            TranscriptLine { speaker: None, start_seconds: None, text: "  ".into() },
        ];
        let chunks = render_transcript_chunks(&lines);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0],
            "**You** <span color=\"gray\">00:05</span>: Привет как дела?\n\n**Speaker 1** <span color=\"gray\">1:02:05</span>: x &lt; y"
        );
        let long = "Слово. ".repeat(600);
        let pieces = split_long(&long, MAX_PARAGRAPH_CHARS);
        assert!(pieces.len() >= 2 && pieces.iter().all(|p| p.chars().count() <= MAX_PARAGRAPH_CHARS));
        let many: Vec<TranscriptLine> = (0..700)
            .map(|i| TranscriptLine { speaker: Some(format!("S{}", i % 2)), start_seconds: Some(i as f64), text: "text".into() })
            .collect();
        let chunks = render_transcript_chunks(&many);
        assert!(chunks.len() >= 3, "{}", chunks.len());
    }

    #[test]
    fn language_detection_prefers_cyrillic_majority() {
        assert!(looks_russian("Обсудили релиз Stripe и Android paywall"));
        assert!(!looks_russian("Discussed the release of Stripe"));
        assert!(!looks_russian(""));
    }
}
