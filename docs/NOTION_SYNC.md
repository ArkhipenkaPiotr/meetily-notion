# Notion meeting sync

Writes each summarised meeting into the user's Notion: under the right
project's **Meeting notes** page, with its action items (each with an
"add to task tracker" link) and the transcript as a sub-page. Native code lives
in `frontend/src-tauri/src/notion/`; the UI is `components/NotionSettings.tsx`
(Settings → Notion) and `components/meeting/NotionMeetingMenu.tsx` (meeting
header).

## Data flow

```text
summary/service.rs: summary saved (status completed)
  -> notion::export::schedule_auto_export (only if enabled + token + auto export)
     -> 20 s delay (title update and action-item extraction settle)
     -> export_meeting
        -> store.rs: meeting, summary markdown, transcript rows, action_items rows
        -> markdown::split_action_section (EN + RU headings) when the app has no rows
        -> routing: manual choice sticks; otherwise classify.rs asks the user's
           summary model (llm.rs) to pick a project from title, start time,
           speakers, summary and transcript excerpt + one profile per project
           -> confidence >= threshold: project's "Meeting notes" page
           -> else: inbox page (found by title or created on first use)
        -> store::sync_task_links: stable link ids per action item
        -> markdown::render_meeting_page -> POST /v1/pages (markdown v2)
           or PATCH /v1/pages/{id}/markdown replace_content on re-export
        -> transcript child page: first chunk on create, rest via insert_content
        -> notion_exports row; `notion-export-updated` event; notification
```

Task links (`tasks.rs`):

```text
meeting page: "- [ ] item · [➕ add to tracker](http://127.0.0.1:47321/t/<link>/<hmac>)"
browser GET -> loopback server (127.0.0.1 only, GET only, HMAC-SHA256 check)
  -> create page in the configured tasks data source:
     title = item text, date property = today, project relation = mapped
     task project, text property = "From meeting: <title>" linking the page
  -> notion_task_links.task_url set (a second click opens the same task)
  -> read the meeting page Markdown, find the link by id, update_content it
     to "✅ [in tracker](task url)"
  -> HTML page that redirects to notion://… (desktop app)
```

The model only answers a classification question; every write is a fixed API
call against pages discovered by title. Nothing personal is configured in the
repository: projects, profiles, mappings and the link secret live in
`<install data root>/notion_sync.json`, the token in the macOS Keychain
(service "Meetily Notion sync") or, on other platforms, a 0600 file.

## Interfaces

| Item | Where |
| --- | --- |
| Commands `notion_*` | `notion/commands.rs`, registered in `lib.rs` |
| Events `notion-export-updated`, `notion-task-created` | `export.rs`, `tasks.rs` |
| Tables `notion_exports`, `notion_task_links` | `migrations/20261130000000_add_notion_sync.sql`; deleted with the meeting in `delete_meeting_with_transaction` (Notion pages are kept) |
| Settings file | `notion/settings.rs` (`NotionSettings`) |
| Notion API version | `2026-03-11`, `markdown_version: "v2"` |

Projects are pages that have a child page titled `meetingNotesTitle`
(default "Meeting notes"). "Write from past notes" builds a profile from the
six most recent sub-pages of a project's meeting notes.

## Tests

- `cargo test -p meetily --lib notion::` — 30+ unit tests: action-section
  parsing (English, Russian, bold headings, tables, "none"), escaping, task-link
  markup and replacement regex, page rendering, transcript chunking, JSON
  parsing of classifier answers, HMAC (RFC 4231 vector), link verification,
  settings sanitising, task-link id stability (in-memory SQLite with the real
  migrations), task-project name matching, property picking.
- `notion::e2e_tests` (ignored): live API round trip in a scratch page that is
  trashed afterwards, task creation in a tracker, and classification against
  the tester's own projects with cases from `NOTION_TEST_CASES_FILE`.

## Limits

- Notion's API cannot create button blocks, so "buttons" are links served by
  the running app. With the app closed they open an error page.
- Re-exporting rewrites the meeting page; edits made in Notion are replaced.
  Moving a meeting to another project trashes the old page (restorable for
  30 days) and writes a new one.
- The native "meeting notes" block cannot take an external transcript through
  the API, so meetings are regular pages.
- Personal access tokens can create the inbox at the top of the workspace;
  internal connections need an inbox parent page chosen in Settings.
