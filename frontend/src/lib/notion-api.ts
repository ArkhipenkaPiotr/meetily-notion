/**
 * Typed wrappers for the native Notion sync commands (`src-tauri/src/notion`).
 */
import { invoke } from '@tauri-apps/api/core';

export interface NotionProject {
  pageId: string;
  name: string;
  meetingNotesPageId: string;
  meetingNotesUrl?: string | null;
  path?: string | null;
  enabled: boolean;
  profile: string;
  taskProjectPageId?: string | null;
  taskProjectName?: string | null;
}

export interface NotionTasksConfig {
  dataSourceId: string;
  name: string;
  titleProperty: string;
  dueProperty?: string | null;
  projectProperty?: string | null;
  descriptionProperty?: string | null;
  projectsDataSourceId?: string | null;
}

export interface NotionSettings {
  enabled: boolean;
  autoExport: boolean;
  meetingNotesTitle: string;
  inboxTitle: string;
  inboxPageId?: string | null;
  inboxUrl?: string | null;
  inboxParentPageId?: string | null;
  confidenceThreshold: number;
  includeTranscript: boolean;
  projects: NotionProject[];
  tasks?: NotionTasksConfig | null;
  taskLinkPort: number;
  /** Always empty in responses; the native side keeps the real value. */
  linkSecret: string;
  workspaceName?: string | null;
}

export interface NotionStatus {
  settings: NotionSettings;
  tokenPresent: boolean;
  server: { running: boolean; port: number; error?: string | null };
}

export interface NotionConnectionInfo {
  workspaceName?: string | null;
  userName?: string | null;
  tokenKind: string;
}

export interface NotionNamedObject {
  id: string;
  name: string;
  url?: string | null;
}

export interface NotionExportRecord {
  meetingId: string;
  pageId: string;
  pageUrl: string;
  transcriptPageId?: string | null;
  parentPageId: string;
  projectName?: string | null;
  projectSource: 'auto' | 'user' | 'inbox';
  confidence?: number | null;
  reason?: string | null;
  exportedAt: string;
  updatedAt: string;
}

export interface NotionTaskLink {
  id: string;
  meetingId: string;
  position: number;
  text: string;
  ownerLabel?: string | null;
  dueText?: string | null;
  taskPageId?: string | null;
  taskUrl?: string | null;
}

export interface NotionExportOutcome {
  meetingId: string;
  pageUrl: string;
  projectName?: string | null;
  projectSource: 'auto' | 'user' | 'inbox';
  confidence?: number | null;
  reason?: string | null;
  taskCount: number;
}

export interface NotionMeetingState {
  export?: NotionExportRecord | null;
  tasks: NotionTaskLink[];
}

/** Payload of the `notion-export-updated` event. */
export interface NotionExportEvent {
  meetingId: string;
  status: 'running' | 'done' | 'error';
  message: string;
  outcome?: NotionExportOutcome | null;
}

export const notionApi = {
  status: () => invoke<NotionStatus>('notion_get_status'),
  saveSettings: (settings: NotionSettings) => invoke<NotionStatus>('notion_save_settings', { settings }),
  setToken: (token: string) => invoke<NotionConnectionInfo>('notion_set_token', { token }),
  clearToken: () => invoke<void>('notion_clear_token'),
  testConnection: () => invoke<NotionConnectionInfo>('notion_test_connection'),
  discoverProjects: () => invoke<NotionProject[]>('notion_discover_projects'),
  listDataSources: () => invoke<NotionNamedObject[]>('notion_list_data_sources'),
  configureTasks: (dataSourceId: string) => invoke<NotionTasksConfig>('notion_configure_tasks', { dataSourceId }),
  listTaskProjects: () => invoke<NotionNamedObject[]>('notion_list_task_projects'),
  searchPages: (query: string) => invoke<NotionNamedObject[]>('notion_search_pages', { query }),
  buildProfile: (meetingNotesPageId: string) => invoke<string>('notion_build_project_profile', { meetingNotesPageId }),
  /** `target`: undefined = automatic, 'inbox', or a project's meeting-notes page id. */
  exportMeeting: (meetingId: string, target?: string) =>
    invoke<NotionExportOutcome>('notion_export_meeting', { meetingId, target: target ?? null }),
  reclassifyMeeting: (meetingId: string) => invoke<NotionExportOutcome>('notion_reclassify_meeting', { meetingId }),
  meetingState: (meetingId: string) => invoke<NotionMeetingState>('notion_get_meeting_state', { meetingId }),
  createTask: (linkId: string) => invoke<NotionTaskLink>('notion_create_task', { linkId }),
};

export const openExternal = (url: string) =>
  invoke('open_external_url', { url }).catch((error) => console.error('Failed to open URL:', error));

/** Strips inline Markdown for display in the app. */
export const plainText = (markdown: string) =>
  markdown.replace(/\[([^\]]*)\]\([^)]*\)/g, '$1').replace(/\*\*|__|`/g, '').trim();
