//! Notion meeting sync.
//!
//! After a summary is ready, the meeting is written to the user's Notion:
//!
//! 1. Projects are pages that contain a child page titled "Meeting notes"
//!    (configurable). They are discovered with the API, not configured by id.
//! 2. The user's summary model picks the project from the meeting's title,
//!    time, speakers, summary and transcript, using a short profile per
//!    project (`classify.rs`). Low-confidence answers go to an inbox page.
//! 3. The meeting page holds the summary and action items; each item links to
//!    a loopback URL that creates a task in the chosen task database
//!    (`tasks.rs`). A child page holds the transcript.
//!
//! The model never writes to Notion itself: it answers a question and this
//! module performs a fixed set of API calls against pages it discovered.

pub mod classify;
pub mod client;
pub mod commands;
pub mod export;
mod llm;
pub mod markdown;
pub mod settings;
pub mod store;
pub mod tasks;

#[cfg(test)]
mod e2e_tests;

use tauri::{AppHandle, Runtime};

/// Starts the task-link server. Called once at startup.
pub fn initialize<R: Runtime>(app: &AppHandle<R>) {
    tasks::start_server(app);
}
