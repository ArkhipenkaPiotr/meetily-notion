-- Notion sync: which Notion page a meeting was exported to, and which
-- "add to task tracker" links that page carries.
--
-- Rows describe the local view of a remote page. Deleting a meeting removes
-- them (see delete_meeting_with_transaction) but never deletes Notion content.

CREATE TABLE IF NOT EXISTS notion_exports (
    meeting_id TEXT PRIMARY KEY,
    page_id TEXT NOT NULL,
    page_url TEXT NOT NULL,
    -- Child page holding the transcript; NULL when the transcript was empty.
    transcript_page_id TEXT,
    -- The "Meeting notes" page (or inbox page) the meeting page lives under.
    parent_page_id TEXT NOT NULL,
    project_name TEXT,
    -- 'auto' = chosen by the classifier, 'user' = picked manually,
    -- 'inbox' = no confident project, written to the inbox page.
    project_source TEXT NOT NULL DEFAULT 'auto'
        CHECK (project_source IN ('auto', 'user', 'inbox')),
    confidence REAL,
    reason TEXT,
    exported_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (meeting_id) REFERENCES meetings(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS notion_task_links (
    id TEXT PRIMARY KEY,
    meeting_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    text TEXT NOT NULL,
    owner_label TEXT,
    due_text TEXT,
    -- Set once the task page exists in the tracker; makes clicks idempotent.
    task_page_id TEXT,
    task_url TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (meeting_id) REFERENCES meetings(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_notion_task_links_meeting
    ON notion_task_links(meeting_id, position);
