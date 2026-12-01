import { useState, type ReactElement } from "react";
import type { Task } from "../../contracts/tasks.js";
import { withCompany } from "../../lib/api.js";
import { navigate } from "../../shell/navigation-state.js";
import { renameTask } from "./lib/task-api.js";
import { archivedTaskListPath, backlogMode, copyTaskUrl, openPullRequest, taskActionFailure, taskActionRequest, type TaskActionId } from "./lib/task-actions.js";
import { duplicateTaskDraft, editTaskDraft, type NewTaskDraft } from "./lib/duplicate-task-prefill.js";
import { ArchiveTaskDialog } from "./archive-task-dialog.js";
import { NewTaskDialog } from "./new-task-dialog.js";
import { Button } from "../../components/ui/button.js";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "../../components/ui/dialog.js";
import { Input } from "../../components/ui/input.js";

export type TaskActions = {
  busy: boolean;
  /** Runs the action, or opens its dialog. */
  run: (id: TaskActionId) => void;
  /** Sends one task request, reports its failure, and passes the changed task to `onChange`. */
  perform: (request: () => Promise<Task>, failure: string) => Promise<void>;
  /** The rename, archive, backlog, duplicate, and edit dialogs. Mount them where they stay after the control that opened them closes. */
  dialogs: ReactElement | null;
};

/** Runs the task actions of `lib/task-actions.ts` and owns their dialogs. */
export function useTaskActions({ task, onChange, onError }: { task: Task | null; onChange: (task: Task) => void; onError: (error: string) => void }): TaskActions {
  const [busy, setBusy] = useState(false);
  const [draft, setDraft] = useState<NewTaskDraft | null>(null);
  const [edit, setEdit] = useState<NewTaskDraft | null>(null);
  const [archiveOpen, setArchiveOpen] = useState(false);
  const [backlogOpen, setBacklogOpen] = useState(false);
  const [renameOpen, setRenameOpen] = useState(false);
  const [title, setTitle] = useState(task?.title ?? "");
  const perform = async (request: () => Promise<Task>, failure: string): Promise<void> => {
    if (busy) return;
    setBusy(true); onError("");
    try { onChange(await request()); }
    catch (error) { onError(error instanceof Error ? error.message : failure); }
    finally { setBusy(false); }
  };
  const duplicate = async (current: Task): Promise<void> => {
    if (busy) return;
    setBusy(true); onError("");
    try { setDraft(await duplicateTaskDraft(current)); }
    catch (error) { onError(error instanceof Error ? error.message : taskActionFailure("duplicate")); }
    finally { setBusy(false); }
  };
  const run = (id: TaskActionId): void => {
    if (!task) return;
    // Actions that act in the browser or open a dialog. The others send a task request.
    const local: Partial<Record<TaskActionId, () => void>> = {
      "copy-url": () => void copyTaskUrl(task),
      "open-pull-request": () => openPullRequest(task),
      rename: () => { setTitle(task.title); setRenameOpen(true); },
      duplicate: () => void duplicate(task),
      edit: () => setEdit(editTaskDraft(task)),
      archive: () => setArchiveOpen(true),
      ...(backlogMode(task) === "dialog" ? { backlog: () => setBacklogOpen(true) } : {}),
    };
    const open = local[id];
    if (open) { open(); return; }
    const request = taskActionRequest(task, id);
    if (request) void perform(request, taskActionFailure(id));
  };
  const rename = (current: Task): Promise<void> => perform(async () => { const renamed = await renameTask(current.id, title); setRenameOpen(false); return renamed; }, taskActionFailure("rename"));
  const dialogs = task ? <>
    <ArchiveTaskDialog task={task} open={archiveOpen} onOpenChange={setArchiveOpen} onArchived={archived => {
      onChange(archived);
      const list = archivedTaskListPath(task);
      if (list) navigate(withCompany(list, task.companyId));
    }} />
    <ArchiveTaskDialog kind="backlog" task={task} open={backlogOpen} onOpenChange={setBacklogOpen} onArchived={onChange} />
    <Dialog open={renameOpen} onOpenChange={open => { if (!busy) setRenameOpen(open); }}><DialogContent showCloseButton={false}><DialogHeader><DialogTitle>Rename task</DialogTitle></DialogHeader><form className="grid gap-6" onSubmit={event => { event.preventDefault(); void rename(task); }}><Input aria-label="Task title" autoFocus disabled={busy} value={title} onChange={event => setTitle(event.target.value)} required /><DialogFooter><Button type="button" variant="outline" disabled={busy} onClick={() => setRenameOpen(false)}>Cancel</Button><Button type="submit" disabled={busy}>{busy ? "Renaming…" : "Rename"}</Button></DialogFooter></form></DialogContent></Dialog>
    {draft ? <NewTaskDialog open onOpenChange={open => { if (!open) setDraft(null); }} companyId={task.companyId} initialDraft={draft} onCreated={created => { setDraft(null); navigate(withCompany(`/tasks/${created.id}`, created.companyId)); }} /> : null}
    {edit ? <NewTaskDialog open editTask={task} initialDraft={edit} companyId={task.companyId} onOpenChange={open => { if (!open) setEdit(null); }} onCreated={saved => { setEdit(null); onChange(saved); }} /> : null}
  </> : null;
  return { busy, run, perform, dialogs };
}
