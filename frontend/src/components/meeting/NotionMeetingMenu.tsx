'use client';

/**
 * The meeting header's Notion menu: where the meeting went, export or update
 * it, move it to another project, and send its action items to the tracker.
 * Hidden until Notion is connected in Settings → Notion.
 */
import { useCallback, useEffect, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { toast } from 'sonner';
import { CheckCircle2, ExternalLink, FolderInput, ListPlus, NotebookPen, RefreshCw, Sparkles, Upload } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Spinner } from '@/components/ui/spinner';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import {
  notionApi,
  openExternal,
  plainText,
  type NotionExportEvent,
  type NotionMeetingState,
  type NotionStatus,
} from '@/lib/notion-api';

const errorText = (error: unknown) => (error instanceof Error ? error.message : String(error));

export function NotionMeetingMenu({ meetingId, hasSummary }: { meetingId: string; hasSummary: boolean }) {
  const [status, setStatus] = useState<NotionStatus | null>(null);
  const [state, setState] = useState<NotionMeetingState | null>(null);
  const [working, setWorking] = useState(false);
  const manual = useRef(false);

  const load = useCallback(async () => {
    try {
      const [nextStatus, nextState] = await Promise.all([notionApi.status(), notionApi.meetingState(meetingId)]);
      setStatus(nextStatus);
      setState(nextState);
    } catch (error) {
      console.warn('[notion] Could not load meeting state', error);
    }
  }, [meetingId]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    const unlisteners = [
      listen<NotionExportEvent>('notion-export-updated', ({ payload }) => {
        if (payload.meetingId !== meetingId) return;
        if (payload.status === 'running') {
          setWorking(true);
          return;
        }
        setWorking(false);
        if (payload.status === 'error' && !manual.current) {
          toast.error('Notion export failed', { description: payload.message });
        }
        void load();
      }),
      listen<{ meetingId: string }>('notion-task-created', ({ payload }) => {
        if (payload.meetingId === meetingId) void load();
      }),
    ];
    return () => {
      unlisteners.forEach((promise) => void promise.then((unlisten) => unlisten()));
    };
  }, [meetingId, load]);

  if (!status?.tokenPresent || !status.settings.enabled) return null;

  const record = state?.export ?? null;
  const projects = status.settings.projects.filter((project) => project.enabled);
  const tasksReady = !!status.settings.tasks?.dataSourceId;

  const exportTo = async (target?: string, reclassify = false) => {
    manual.current = true;
    setWorking(true);
    try {
      const outcome = reclassify ? await notionApi.reclassifyMeeting(meetingId) : await notionApi.exportMeeting(meetingId, target);
      toast.success(outcome.projectName ? `Saved to ${outcome.projectName}` : `Saved to ${status.settings.inboxTitle}`, {
        description: outcome.projectSource === 'auto' && outcome.reason ? outcome.reason : undefined,
        action: { label: 'Open', onClick: () => openExternal(outcome.pageUrl) },
      });
    } catch (error) {
      toast.error('Notion export failed', { description: errorText(error) });
    } finally {
      manual.current = false;
      setWorking(false);
      void load();
    }
  };

  const createTask = async (linkId: string) => {
    try {
      const link = await notionApi.createTask(linkId);
      toast.success('Task added to the tracker', {
        description: plainText(link.text),
        action: link.taskUrl ? { label: 'Open', onClick: () => openExternal(link.taskUrl!) } : undefined,
      });
      void load();
    } catch (error) {
      toast.error('Could not create the task', { description: errorText(error) });
    }
  };

  const label = record ? record.projectName || status.settings.inboxTitle : 'Notion';

  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="secondary" size="sm" aria-label="Notion" disabled={!hasSummary && !record}>
          {working ? <Spinner size={14} /> : <NotebookPen />}
          <span className="max-w-[10rem] truncate">{label}</span>
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-72">
        <DropdownMenuLabel className="text-xs font-normal text-af-text-3">
          {record
            ? record.projectSource === 'auto' && record.confidence != null
              ? `Matched ${record.projectName} (${Math.round(record.confidence * 100)}%)`
              : record.projectName
                ? `In ${record.projectName}`
                : `In ${status.settings.inboxTitle}: no confident project`
            : 'Not in Notion yet'}
        </DropdownMenuLabel>
        {record && (
          <DropdownMenuItem onSelect={() => openExternal(record.pageUrl)}>
            <ExternalLink /> Open in Notion
          </DropdownMenuItem>
        )}
        <DropdownMenuItem disabled={working || !hasSummary} onSelect={() => void exportTo()}>
          {record ? <RefreshCw /> : <Upload />} {record ? 'Update in Notion' : 'Export to Notion'}
        </DropdownMenuItem>
        <DropdownMenuSub>
          <DropdownMenuSubTrigger disabled={working || !hasSummary}>
            <FolderInput /> {record ? 'Move to project' : 'Export to project'}
          </DropdownMenuSubTrigger>
          <DropdownMenuSubContent className="max-h-80 w-64 overflow-y-auto">
            {projects.length === 0 && <DropdownMenuLabel className="text-xs font-normal">Find projects in Settings → Notion</DropdownMenuLabel>}
            {projects.map((project) => (
              <DropdownMenuItem key={project.meetingNotesPageId} onSelect={() => void exportTo(project.meetingNotesPageId)}>
                <span className="truncate">{project.name}</span>
              </DropdownMenuItem>
            ))}
            <DropdownMenuSeparator />
            <DropdownMenuItem onSelect={() => void exportTo('inbox')}>{status.settings.inboxTitle}</DropdownMenuItem>
          </DropdownMenuSubContent>
        </DropdownMenuSub>
        {record?.projectSource === 'user' && (
          <DropdownMenuItem disabled={working} onSelect={() => void exportTo(undefined, true)}>
            <Sparkles /> Detect the project again
          </DropdownMenuItem>
        )}
        {record && state && state.tasks.length > 0 && (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuLabel className="text-xs font-normal text-af-text-3">
              {tasksReady ? 'Action items → task tracker' : 'Choose a task database in Settings → Notion'}
            </DropdownMenuLabel>
            {state.tasks.map((task) => (
              <DropdownMenuItem
                key={task.id}
                disabled={!tasksReady && !task.taskUrl}
                onSelect={() => (task.taskUrl ? openExternal(task.taskUrl) : void createTask(task.id))}
              >
                {task.taskUrl ? <CheckCircle2 className="text-af-success" /> : <ListPlus />}
                <span className="truncate">{plainText(task.text)}</span>
              </DropdownMenuItem>
            ))}
          </>
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
