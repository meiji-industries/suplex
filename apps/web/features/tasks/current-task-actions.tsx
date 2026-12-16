import { QueryClientContext } from "@tanstack/react-query";
import { useCallback, useContext, useEffect, useState, type ReactElement } from "react";
import { toast } from "sonner";
import type { Task } from "../../contracts/tasks.js";
import { useOptionalCompanyContext } from "../../shell/company-context.js";
import { shortcutItemSelector } from "../../shell/shortcuts.js";
import { getTask } from "./lib/task-api.js";
import { availableTaskActions, usePullRequestChecks, type TaskActionDescriptor, type TaskActionId } from "./lib/task-actions.js";
import { useTaskActions } from "./task-action-host.js";
import { updateTaskCache } from "./task-data.js";

const taskPath = /^\/(?:tasks|board)\/([^/]+)$/;

function decodeSegment(segment: string): string {
  try { return decodeURIComponent(segment); } catch { return segment; }
}

/**
 * The task that the command menu acts on: the task of the open task page, or else the task row or card that has focus.
 * Read it before the menu opens, because the menu then takes the focus.
 */
export function currentTaskId(): string | null {
  const page = taskPath.exec(window.location.pathname)?.[1];
  if (page) return decodeSegment(page);
  const row = document.activeElement instanceof Element ? document.activeElement.closest(shortcutItemSelector) : null;
  const href = row?.getAttribute("href");
  const segment = href ? taskPath.exec(new URL(href, window.location.href).pathname)?.[1] : undefined;
  return segment ? decodeSegment(segment) : null;
}

/** One menu opening for one task. Each opening reads the task again. */
export type CurrentTaskTarget = { id: string };

export type CurrentTaskActions = {
  task: Task | null;
  /** Empty until the task read succeeds, and after it fails. */
  entries: TaskActionDescriptor[];
  busy: boolean;
  run: (id: TaskActionId) => void;
  /** Mount outside the menu, so a dialog stays open after the menu closes. */
  dialogs: ReactElement | null;
};

/**
 * The actions of the current task for the command menu. It reads the full task and, for a pull request, the same
 * checks as the pull request card, so the menu offers the same actions as the task page. A changed task goes to the
 * task cache, so the open task page shows it.
 */
export function useCurrentTaskActions(target: CurrentTaskTarget | null, open: boolean): CurrentTaskActions {
  const [loaded, setLoaded] = useState<{ target: CurrentTaskTarget; task: Task } | null>(null);
  const client = useContext(QueryClientContext);
  const userId = useOptionalCompanyContext()?.user?.id;
  useEffect(() => {
    if (!target) return;
    const controller = new AbortController();
    // A failed read shows no task actions. The other menu entries stay.
    getTask(target.id, controller.signal).then(task => setLoaded({ target, task }), () => undefined);
    return () => controller.abort();
  }, [target]);
  const task = loaded && loaded.target === target ? loaded.task : null;
  const { checks } = usePullRequestChecks(open ? task : null);
  const onChange = useCallback((next: Task) => {
    setLoaded(current => current && current.task.id === next.id ? { ...current, task: next } : current);
    // Display synchronization must not turn a successful command into a failure.
    if (client && userId) void updateTaskCache(client, userId, next).catch(() => undefined);
  }, [client, userId]);
  const onError = useCallback((error: string) => { if (error) toast.error(error); }, []);
  const actions = useTaskActions({ task, onChange, onError });
  return { task, entries: task ? availableTaskActions(task, checks) : [], busy: actions.busy, run: actions.run, dialogs: actions.dialogs };
}
