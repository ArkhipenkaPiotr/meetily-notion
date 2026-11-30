'use client';

/**
 * Settings → Notion: connect a workspace, find the projects (pages that hold a
 * "Meeting notes" page), choose the task database for "add to tracker", and
 * tune where unmatched meetings go. All values live in native app data; the
 * token is kept in the Keychain on macOS.
 */
import { useCallback, useEffect, useMemo, useState } from 'react';
import { toast } from 'sonner';
import { ExternalLink, FolderSearch, Inbox, ListChecks, NotebookPen, RefreshCw, Sparkles, Unplug } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input, fieldClass } from '@/components/ui/input';
import { Textarea } from '@/components/ui/textarea';
import { Switch } from '@/components/ui/switch';
import { Badge } from '@/components/ui/badge';
import { cn } from '@/lib/utils';
import {
  notionApi,
  openExternal,
  type NotionNamedObject,
  type NotionProject,
  type NotionSettings as Settings,
  type NotionStatus,
} from '@/lib/notion-api';

const errorText = (error: unknown) => (error instanceof Error ? error.message : String(error));

function Card({ icon: Icon, title, description, children, action }: {
  icon: typeof NotebookPen;
  title: string;
  description?: string;
  children?: React.ReactNode;
  action?: React.ReactNode;
}) {
  return (
    <section className="rounded-2xl border border-af-border bg-af-panel-2/40 p-5">
      <div className="flex items-start gap-4">
        <span className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-af-accent/[0.12] text-af-accent">
          <Icon className="h-[18px] w-[18px]" />
        </span>
        <div className="min-w-0 flex-1">
          <h3 className="text-[15px] font-semibold text-af-text">{title}</h3>
          {description && <p className="mt-0.5 text-[13px] leading-relaxed text-af-text-3">{description}</p>}
        </div>
        {action}
      </div>
      {children && <div className="mt-4 space-y-4">{children}</div>}
    </section>
  );
}

function Row({ label, hint, children }: { label: string; hint?: string; children: React.ReactNode }) {
  return (
    <div className="flex items-center justify-between gap-4">
      <div className="min-w-0">
        <div className="text-sm text-af-text-2">{label}</div>
        {hint && <div className="text-xs text-af-text-4">{hint}</div>}
      </div>
      {children}
    </div>
  );
}

function ProjectRow({ project, taskProjects, tasksConfigured, onChange, onBuildProfile, building }: {
  project: NotionProject;
  taskProjects: NotionNamedObject[];
  tasksConfigured: boolean;
  onChange: (next: NotionProject) => void;
  onBuildProfile: () => void;
  building: boolean;
}) {
  const [profile, setProfile] = useState(project.profile);
  useEffect(() => setProfile(project.profile), [project.profile]);
  return (
    <li className={cn('rounded-xl border border-af-border bg-af-panel p-4', !project.enabled && 'opacity-60')}>
      <div className="flex items-center gap-3">
        <Switch
          checked={project.enabled}
          onCheckedChange={(enabled) => onChange({ ...project, enabled })}
          aria-label={`Use ${project.name}`}
        />
        <div className="min-w-0 flex-1">
          <div className="truncate text-sm font-medium text-af-text">{project.name}</div>
          {project.path && <div className="truncate text-xs text-af-text-4">{project.path}</div>}
        </div>
        {project.meetingNotesUrl && (
          <Button variant="ghost" size="icon-xs" aria-label="Open meeting notes in Notion" onClick={() => openExternal(project.meetingNotesUrl!)}>
            <ExternalLink />
          </Button>
        )}
      </div>
      {project.enabled && (
        <div className="mt-3 space-y-3">
          {tasksConfigured && (
            <Row label="Tasks go to project" hint="Used for the task tracker's project field">
              <select
                aria-label={`Task project for ${project.name}`}
                className={cn(fieldClass, 'w-48')}
                value={project.taskProjectPageId ?? ''}
                onChange={(event) => {
                  const chosen = taskProjects.find((item) => item.id === event.target.value);
                  onChange({ ...project, taskProjectPageId: chosen?.id ?? null, taskProjectName: chosen?.name ?? null });
                }}
              >
                <option value="">None</option>
                {taskProjects.map((item) => (
                  <option key={item.id} value={item.id}>{item.name}</option>
                ))}
              </select>
            </Row>
          )}
          <div>
            <div className="mb-1 flex items-center justify-between gap-2">
              <span className="text-sm text-af-text-2">Profile</span>
              <Button variant="ghost" size="xs" loading={building} onClick={onBuildProfile}>
                <Sparkles /> Write from past notes
              </Button>
            </div>
            <Textarea
              value={profile}
              rows={3}
              placeholder="Products, people, recurring meetings… This is how meetings are matched to the project."
              onChange={(event) => setProfile(event.target.value)}
              onBlur={() => profile !== project.profile && onChange({ ...project, profile })}
            />
          </div>
        </div>
      )}
    </li>
  );
}

export function NotionSettings() {
  const [status, setStatus] = useState<NotionStatus | null>(null);
  const [token, setToken] = useState('');
  const [busy, setBusy] = useState<string | null>(null);
  const [dataSources, setDataSources] = useState<NotionNamedObject[] | null>(null);
  const [taskProjects, setTaskProjects] = useState<NotionNamedObject[]>([]);
  const [pageQuery, setPageQuery] = useState('');
  const [pageResults, setPageResults] = useState<NotionNamedObject[] | null>(null);
  const [draft, setDraft] = useState<Partial<Settings>>({});

  const settings = status?.settings;
  const connected = !!status?.tokenPresent;

  const refresh = useCallback(async () => {
    try {
      const next = await notionApi.status();
      setStatus(next);
      setDraft({});
      if (next.tokenPresent && next.settings.tasks?.projectsDataSourceId) {
        notionApi.listTaskProjects().then(setTaskProjects).catch(() => setTaskProjects([]));
      }
    } catch (error) {
      toast.error('Could not load Notion settings', { description: errorText(error) });
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const save = useCallback(async (patch: Partial<Settings>) => {
    if (!status) return;
    try {
      const next = await notionApi.saveSettings({ ...status.settings, ...patch });
      setStatus(next);
    } catch (error) {
      toast.error('Could not save Notion settings', { description: errorText(error) });
    }
  }, [status]);

  const run = async <T,>(key: string, action: () => Promise<T>, success?: (value: T) => string | void) => {
    setBusy(key);
    try {
      const value = await action();
      const message = success?.(value);
      if (message) toast.success(message);
      await refresh();
      return value;
    } catch (error) {
      toast.error(errorText(error));
      return undefined;
    } finally {
      setBusy(null);
    }
  };

  const connect = () =>
    run('connect', () => notionApi.setToken(token), (info) => {
      setToken('');
      return `Connected to ${info.workspaceName || info.userName || 'Notion'}`;
    });

  const updateProject = (next: NotionProject) => {
    if (!settings) return;
    void save({ projects: settings.projects.map((project) => (project.meetingNotesPageId === next.meetingNotesPageId ? next : project)) });
  };

  const enabledProjects = useMemo(() => settings?.projects.filter((project) => project.enabled).length ?? 0, [settings]);

  if (!status || !settings) {
    return <div className="p-6 text-af-text-3">Loading…</div>;
  }

  const value = <K extends keyof Settings>(key: K): Settings[K] => (key in draft ? (draft[key] as Settings[K]) : settings[key]);

  return (
    <div className="space-y-5">
      <Card
        icon={NotebookPen}
        title="Notion workspace"
        description="Each summarised meeting is written under the matching project's “Meeting notes” page, with its action items and transcript."
        action={connected ? <Badge variant="accent" size="xs">Connected</Badge> : undefined}
      >
        {!connected ? (
          <div className="space-y-3">
            <ol className="list-decimal space-y-1 pl-5 text-[13px] leading-relaxed text-af-text-3">
              <li>
                Create a token: a <b>personal access token</b> at{' '}
                <button className="text-af-accent hover:underline" onClick={() => openExternal('https://www.notion.so/developers/tokens')}>
                  notion.so/developers/tokens
                </button>{' '}
                (sees what you see), or an internal connection that you share your project pages with.
              </li>
              <li>Paste it here. It is stored in your Keychain, not in Meetily&apos;s files.</li>
            </ol>
            <div className="flex gap-2">
              <Input
                type="password"
                autoComplete="off"
                placeholder="ntn_…"
                value={token}
                onChange={(event) => setToken(event.target.value)}
                onKeyDown={(event) => event.key === 'Enter' && token.trim() && void connect()}
              />
              <Button onClick={() => void connect()} disabled={!token.trim()} loading={busy === 'connect'}>
                Connect
              </Button>
            </div>
          </div>
        ) : (
          <>
            <Row label={settings.workspaceName ? `Workspace: ${settings.workspaceName}` : 'Connected'}>
              <div className="flex gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  loading={busy === 'test'}
                  onClick={() => void run('test', notionApi.testConnection, (info) => `Notion answered: ${info.workspaceName || info.userName || info.tokenKind}`)}
                >
                  Test
                </Button>
                <Button variant="danger-ghost" size="sm" onClick={() => void run('disconnect', notionApi.clearToken, () => 'Notion disconnected')}>
                  <Unplug /> Disconnect
                </Button>
              </div>
            </Row>
            <Row label="Export automatically" hint="After every summary. You can always export from a meeting's Notion menu.">
              <Switch checked={settings.autoExport} onCheckedChange={(autoExport) => void save({ autoExport })} />
            </Row>
            <Row label="Add the transcript" hint="As a sub-page of the meeting page">
              <Switch checked={settings.includeTranscript} onCheckedChange={(includeTranscript) => void save({ includeTranscript })} />
            </Row>
          </>
        )}
      </Card>

      {connected && (
        <>
          <Card
            icon={FolderSearch}
            title="Projects"
            description={`A project is any page with a child page named “${settings.meetingNotesTitle}”. The summary model reads each project's profile to decide where a meeting belongs.`}
            action={
              <Button
                variant="secondary"
                size="sm"
                loading={busy === 'discover'}
                onClick={() => void run('discover', notionApi.discoverProjects, (found) => `Found ${found.length} project${found.length === 1 ? '' : 's'}`)}
              >
                <RefreshCw /> Find projects
              </Button>
            }
          >
            <Row label="Marker page title" hint="Matched without regard to case">
              <Input
                className="w-48"
                value={value('meetingNotesTitle')}
                onChange={(event) => setDraft({ ...draft, meetingNotesTitle: event.target.value })}
                onBlur={() => draft.meetingNotesTitle !== undefined && void save({ meetingNotesTitle: draft.meetingNotesTitle })}
              />
            </Row>
            {settings.projects.length === 0 ? (
              <p className="text-[13px] text-af-text-3">No projects yet. Press “Find projects”.</p>
            ) : (
              <>
                <p className="text-xs text-af-text-4">{enabledProjects} of {settings.projects.length} projects in use</p>
                <ul className="space-y-2">
                  {settings.projects.map((project) => (
                    <ProjectRow
                      key={project.meetingNotesPageId}
                      project={project}
                      taskProjects={taskProjects}
                      tasksConfigured={!!settings.tasks?.projectProperty}
                      onChange={updateProject}
                      building={busy === `profile-${project.meetingNotesPageId}`}
                      onBuildProfile={() =>
                        void run(`profile-${project.meetingNotesPageId}`, () => notionApi.buildProfile(project.meetingNotesPageId), () => `Profile written for ${project.name}`)
                      }
                    />
                  ))}
                </ul>
              </>
            )}
          </Card>

          <Card
            icon={ListChecks}
            title="Task tracker"
            description="Every action item on a meeting page gets an “add to tracker” link. Opening it creates a task due that day."
            action={
              <Button
                variant="secondary"
                size="sm"
                loading={busy === 'sources'}
                onClick={() => void run('sources', async () => setDataSources(await notionApi.listDataSources()))}
              >
                {settings.tasks ? 'Change database' : 'Choose database'}
              </Button>
            }
          >
            {dataSources && (
              <select
                aria-label="Task database"
                className={fieldClass}
                value=""
                onChange={(event) =>
                  event.target.value &&
                  void run('tasks', () => notionApi.configureTasks(event.target.value), (config) => {
                    setDataSources(null);
                    return `Tasks will go to ${config.name}`;
                  })
                }
              >
                <option value="">Choose a database…</option>
                {dataSources.map((source) => (
                  <option key={source.id} value={source.id}>{source.name || source.id}</option>
                ))}
              </select>
            )}
            {settings.tasks ? (
              <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1 text-[13px]">
                <dt className="text-af-text-3">Database</dt>
                <dd className="text-af-text">{settings.tasks.name}</dd>
                <dt className="text-af-text-3">Task name</dt>
                <dd className="text-af-text">{settings.tasks.titleProperty}</dd>
                <dt className="text-af-text-3">Date (day of click)</dt>
                <dd className="text-af-text">{settings.tasks.dueProperty || '—'}</dd>
                <dt className="text-af-text-3">Project</dt>
                <dd className="text-af-text">{settings.tasks.projectProperty || '—'}</dd>
                <dt className="text-af-text-3">Link to meeting</dt>
                <dd className="text-af-text">{settings.tasks.descriptionProperty || '—'}</dd>
              </dl>
            ) : (
              !dataSources && <p className="text-[13px] text-af-text-3">No task database chosen; the links stay off until you pick one.</p>
            )}
            <p className="text-xs text-af-text-4">
              Links work while Meetily is running (it serves them on 127.0.0.1:{status.server.port || settings.taskLinkPort}).{' '}
              {status.server.running ? 'Listening.' : status.server.error || 'Not listening.'}
            </p>
          </Card>

          <Card icon={Inbox} title="Unmatched meetings" description="Meetings no project matches confidently go to an inbox page, where you can move them.">
            <Row label="Inbox page title">
              <Input
                className="w-56"
                value={value('inboxTitle')}
                onChange={(event) => setDraft({ ...draft, inboxTitle: event.target.value })}
                onBlur={() => draft.inboxTitle !== undefined && void save({ inboxTitle: draft.inboxTitle, inboxPageId: null, inboxUrl: null })}
              />
            </Row>
            {settings.inboxUrl && (
              <Row label="Inbox">
                <Button variant="link" size="sm" onClick={() => openExternal(settings.inboxUrl!)}>
                  Open in Notion <ExternalLink />
                </Button>
              </Row>
            )}
            {!settings.inboxPageId && (
              <div>
                <div className="text-sm text-af-text-2">Create the inbox inside</div>
                <div className="text-xs text-af-text-4">
                  Leave empty to create it at the top of your workspace (personal access tokens only).
                </div>
                <div className="mt-2 flex gap-2">
                  <Input placeholder="Search pages…" value={pageQuery} onChange={(event) => setPageQuery(event.target.value)} />
                  <Button
                    variant="secondary"
                    size="sm"
                    loading={busy === 'pages'}
                    onClick={() => void run('pages', async () => setPageResults(await notionApi.searchPages(pageQuery)))}
                  >
                    Search
                  </Button>
                </div>
                {pageResults && (
                  <select
                    aria-label="Inbox parent page"
                    className={cn(fieldClass, 'mt-2')}
                    value={settings.inboxParentPageId ?? ''}
                    onChange={(event) => void save({ inboxParentPageId: event.target.value || null })}
                  >
                    <option value="">Top of the workspace</option>
                    {pageResults.map((page) => (
                      <option key={page.id} value={page.id}>{page.name}</option>
                    ))}
                  </select>
                )}
              </div>
            )}
            <Row label="Minimum confidence" hint="Below this, a meeting goes to the inbox">
              <div className="flex items-center gap-2">
                <Input
                  type="number"
                  min={0}
                  max={100}
                  className="w-20"
                  value={Math.round(value('confidenceThreshold') * 100)}
                  onChange={(event) => setDraft({ ...draft, confidenceThreshold: Number(event.target.value) / 100 })}
                  onBlur={() =>
                    draft.confidenceThreshold !== undefined &&
                    void save({ confidenceThreshold: Math.min(1, Math.max(0, draft.confidenceThreshold || 0)) })
                  }
                />
                <span className="text-sm text-af-text-3">%</span>
              </div>
            </Row>
            <Row label="Task link port" hint="Change only if another app uses it">
              <Input
                type="number"
                min={1024}
                max={65535}
                className="w-24"
                value={value('taskLinkPort')}
                onChange={(event) => setDraft({ ...draft, taskLinkPort: Number(event.target.value) })}
                onBlur={() => draft.taskLinkPort !== undefined && void save({ taskLinkPort: draft.taskLinkPort })}
              />
            </Row>
          </Card>
        </>
      )}
    </div>
  );
}
