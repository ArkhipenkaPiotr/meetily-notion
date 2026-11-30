//! Picks the project a meeting belongs to, and writes project profiles.
//!
//! The model only answers a question; it never touches Notion. The export
//! writes to the chosen project's "Meeting notes" page, or to the inbox when
//! the answer is missing, unknown or below the confidence threshold.

use serde_json::Value;
use sqlx::SqlitePool;

const MAX_PROFILE_CHARS: usize = 1200;
const MAX_SUMMARY_CHARS: usize = 6000;
const TRANSCRIPT_HEAD_CHARS: usize = 3000;
const TRANSCRIPT_TAIL_CHARS: usize = 1500;
const MAX_NOTE_CHARS: usize = 2500;

#[derive(Debug, Clone)]
pub struct Candidate {
    pub key: String,
    pub name: String,
    pub profile: String,
}

#[derive(Debug, Clone, Default)]
pub struct MeetingFacts {
    pub title: String,
    /// Local start time, e.g. "2026-11-30 16:30 (Monday)".
    pub start: String,
    pub duration_minutes: Option<u64>,
    pub speakers: Vec<String>,
    pub summary: String,
    pub transcript: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    /// Key of the chosen candidate; None means "no confident project".
    pub project_key: Option<String>,
    pub confidence: f32,
    pub reason: String,
}

pub(crate) const CLASSIFY_SYSTEM_PROMPT: &str = "You file meeting notes into the right project of a personal Notion workspace.\n\
You receive a list of PROJECTS (key, name, profile) and one MEETING (title, start time, duration, speakers, summary, transcript excerpt).\n\
Choose the single project the meeting is about.\n\
Base the choice on concrete evidence: product, company or codebase names; people's names; recurring meeting patterns such as a daily stand-up at the same time; topics and terms named in a profile.\n\
If no project fits, or two projects fit about equally well, answer null.\n\
Confidence: 0.9 or more = explicit evidence (a project or product name, its people); 0.6-0.9 = strong indirect evidence; below 0.6 = a guess.\n\
Reply with one JSON object and nothing else:\n\
{\"project\": \"<key>\" or null, \"confidence\": <number 0..1>, \"reason\": \"<one short sentence in the meeting's language>\"}";

pub(crate) const PROFILE_SYSTEM_PROMPT: &str = "You write short routing profiles for projects in a personal Notion workspace.\n\
A profile helps a later model decide which project a new meeting belongs to.\n\
From the meeting notes you receive, write at most 120 words of plain text: what the project is; product, company and component names; people and their roles; recurring meetings with weekday and time if visible; distinctive terms.\n\
Write in the language of the notes. No headings, no Markdown, no preamble.";

fn clip(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit).collect();
    format!("{head}…")
}

fn transcript_excerpt(transcript: &str) -> String {
    let total = transcript.chars().count();
    if total <= TRANSCRIPT_HEAD_CHARS + TRANSCRIPT_TAIL_CHARS {
        return transcript.trim().to_string();
    }
    let head: String = transcript.chars().take(TRANSCRIPT_HEAD_CHARS).collect();
    let tail: String = transcript.chars().skip(total - TRANSCRIPT_TAIL_CHARS).collect();
    format!("{head}\n[…]\n{tail}")
}

pub fn build_classify_prompt(candidates: &[Candidate], meeting: &MeetingFacts) -> String {
    let mut prompt = String::from("PROJECTS:\n");
    for candidate in candidates {
        prompt.push_str(&format!("- key: {}\n  name: {}\n", candidate.key, candidate.name));
        let profile = clip(&candidate.profile, MAX_PROFILE_CHARS);
        if !profile.is_empty() {
            prompt.push_str(&format!("  profile: {}\n", profile.replace('\n', " ")));
        }
    }
    prompt.push_str("\nMEETING:\n");
    prompt.push_str(&format!("title: {}\n", meeting.title.trim()));
    if !meeting.start.is_empty() {
        prompt.push_str(&format!("start: {}\n", meeting.start));
    }
    if let Some(minutes) = meeting.duration_minutes {
        prompt.push_str(&format!("duration: {minutes} min\n"));
    }
    if !meeting.speakers.is_empty() {
        prompt.push_str(&format!("speakers: {}\n", meeting.speakers.join(", ")));
    }
    prompt.push_str(&format!("\nSUMMARY:\n{}\n", clip(&meeting.summary, MAX_SUMMARY_CHARS)));
    let excerpt = transcript_excerpt(&meeting.transcript);
    if !excerpt.is_empty() {
        prompt.push_str(&format!("\nTRANSCRIPT EXCERPT:\n{excerpt}\n"));
    }
    prompt
}

/// Reads the model's answer. Unknown keys and malformed confidence values
/// degrade to "no project" rather than failing the export.
pub fn parse_classification(answer: &str, candidates: &[Candidate]) -> Result<Classification, String> {
    let start = answer.find('{').ok_or_else(|| format!("The model did not return JSON: {}", clip(answer, 200)))?;
    let end = answer.rfind('}').filter(|end| *end > start).ok_or_else(|| "Incomplete JSON from the model".to_string())?;
    let value: Value = serde_json::from_str(&answer[start..=end])
        .map_err(|e| format!("Unreadable JSON from the model ({e}): {}", clip(answer, 200)))?;

    let reason = value["reason"].as_str().unwrap_or_default().trim().to_string();
    let confidence = value["confidence"]
        .as_f64()
        .or_else(|| value["confidence"].as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .map(|c| if c > 1.0 && c <= 100.0 { c / 100.0 } else { c })
        .filter(|c| c.is_finite())
        .map(|c| c.clamp(0.0, 1.0) as f32)
        .unwrap_or(0.0);

    let wanted = value["project"].as_str().map(str::trim).filter(|key| !key.is_empty() && *key != "null");
    let project_key = wanted.and_then(|key| {
        candidates
            .iter()
            .find(|candidate| candidate.key.eq_ignore_ascii_case(key) || candidate.name.eq_ignore_ascii_case(key))
            .map(|candidate| candidate.key.clone())
    });
    let confidence = if project_key.is_some() { confidence } else { 0.0 };
    Ok(Classification { project_key, confidence, reason })
}

pub async fn classify(
    pool: &SqlitePool,
    candidates: &[Candidate],
    meeting: &MeetingFacts,
) -> Result<Classification, String> {
    if candidates.is_empty() {
        return Ok(Classification {
            project_key: None,
            confidence: 0.0,
            reason: String::new(),
        });
    }
    let prompt = build_classify_prompt(candidates, meeting);
    let answer = super::llm::complete(pool, CLASSIFY_SYSTEM_PROMPT, &prompt).await?;
    parse_classification(&answer, candidates)
}

pub(crate) fn profile_prompt(project_name: &str, notes: &[(String, String)]) -> String {
    let mut prompt = format!("PROJECT: {project_name}\n\nMEETING NOTES:\n");
    for (title, body) in notes {
        prompt.push_str(&format!("\n### {}\n{}\n", title.trim(), clip(body, MAX_NOTE_CHARS)));
    }
    prompt
}

/// Writes a profile for one project from a few of its past meeting notes.
pub async fn build_profile(pool: &SqlitePool, project_name: &str, notes: &[(String, String)]) -> Result<String, String> {
    if notes.is_empty() {
        return Err("This project has no meeting notes yet to learn from. Write the profile by hand.".into());
    }
    let answer = super::llm::complete(pool, PROFILE_SYSTEM_PROMPT, &profile_prompt(project_name, notes)).await?;
    Ok(answer.trim().trim_matches('"').trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates() -> Vec<Candidate> {
        vec![
            Candidate { key: "p1".into(), name: "Orion workspace".into(), profile: "Stripe, Sam, daily 16:30".into() },
            Candidate { key: "p2".into(), name: "Helix workspace".into(), profile: String::new() },
        ]
    }

    #[test]
    fn parses_fenced_json_and_scales_percentages() {
        let answer = "```json\n{\"project\": \"p1\", \"confidence\": 86, \"reason\": \"Обсуждали Stripe\"}\n```";
        let parsed = parse_classification(answer, &candidates()).unwrap();
        assert_eq!(parsed.project_key.as_deref(), Some("p1"));
        assert!((parsed.confidence - 0.86).abs() < 1e-6);
        assert_eq!(parsed.reason, "Обсуждали Stripe");
    }

    #[test]
    fn unknown_or_null_projects_mean_no_project() {
        let parsed = parse_classification(r#"{"project": "p9", "confidence": 0.9, "reason": "?"}"#, &candidates()).unwrap();
        assert_eq!(parsed.project_key, None);
        assert_eq!(parsed.confidence, 0.0);
        let parsed = parse_classification(r#"{"project": null, "confidence": 0.3, "reason": "two fit"}"#, &candidates()).unwrap();
        assert_eq!(parsed.project_key, None);
        let by_name = parse_classification(r#"{"project": "Helix workspace", "confidence": "0.7"}"#, &candidates()).unwrap();
        assert_eq!(by_name.project_key.as_deref(), Some("p2"));
        assert!(parse_classification("I think it's Orion", &candidates()).is_err());
    }

    #[test]
    fn prompt_lists_projects_and_clips_long_transcripts() {
        let meeting = MeetingFacts {
            title: "Daily".into(),
            start: "2026-11-30 16:30 (Monday)".into(),
            duration_minutes: Some(15),
            speakers: vec!["You".into(), "Speaker 1".into()],
            summary: "Обсудили релиз".into(),
            transcript: "а".repeat(10_000),
        };
        let prompt = build_classify_prompt(&candidates(), &meeting);
        assert!(prompt.contains("- key: p1\n  name: Orion workspace\n  profile: Stripe, Sam, daily 16:30"));
        assert!(prompt.contains("duration: 15 min") && prompt.contains("speakers: You, Speaker 1"));
        assert!(prompt.contains("[…]"));
        assert!(prompt.chars().count() < 6000);
    }
}
