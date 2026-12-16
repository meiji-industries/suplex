import { addTaskNote } from "./lib/task-api.js";
import { lazy, Suspense, useEffect, useRef, useState, type ReactNode } from "react";
import { z } from "zod";
import { CircleDashed, MessageSquare, Mic, Square } from "lucide-react";
import type { Task } from "../../contracts/tasks.js";
import type { TaskActivityResponse } from "../../contracts/generated/TaskActivityResponse.js";
import type { TaskWorkerAssignment } from "../../contracts/generated/TaskWorkerAssignment.js";
import type { TaskTurnAuthor } from "../../contracts/generated/TaskTurnAuthor.js";
import { useTaskDiff, useTaskDiffSummary } from "./lib/task-queries.js";
import { useTaskChecks } from "./lib/task-checks.js";
import { Alert, AlertDescription } from "../../components/ui/alert.js";
import { Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from "../../components/ui/empty.js";
import { Spinner } from "../../components/ui/spinner.js";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "../../components/ui/tabs.js";
import { Badge } from "../../components/ui/badge.js";
import { Markdown } from "../../components/app/markdown.js";
import { EntityAvatar } from "../../components/app/entity-avatar.js";
import { RootPlan, TaskTools, useTaskExecution } from "./task-execution.js";
import { WorkflowPlan } from "./workflow-plan.js";
import { TaskCheckResults } from "./task-check-results.js";
import { pullRequestHasMergeConflicts } from "./merge-conflict-badge.js";
import { TaskActivityTimeline } from "./task-activity-timeline.js";
import { activityRows, TaskActionRow } from "./task-activity-actions.js";
import { PromptInput, PromptInputButton, PromptInputFooter, PromptInputSubmit, PromptInputTextarea } from "../../components/ai-elements/prompt-input.js";
import { useDictation } from "./use-dictation.js";
import { PhosphorIcon, recordingCaret } from "../../components/app/phosphor-icon.js";
import { TaskArtifacts } from "./task-artifacts.js";
import { DispatchNoticeAlert } from "./dispatch-notice.js";
import { isPendingTaskTurn, isWorkingTaskTurn } from "./task-chat/live-pane-selection.js";
import { useCompanyContext } from "../../shell/company-context.js";
const DeveloperDiff = lazy(() => import("../../components/app/developer-diff.js").then(module => ({ default: module.DeveloperDiff })));
const MAX_TASK_NOTE_LENGTH = 20_000;

export type TaskActivity = TaskActivityResponse;
const turnLabels = { pending_prompt: "Queued", prompted: "In progress", unknown: "Observation not available", completed: "Turn ended", cancelled: "Cancelled" };
const answerLabels = { pending_prompt: "Queued", prompted: "Sent to Coordinator", unknown: "Delivery not confirmed", completed: "Sent to Coordinator", cancelled: "Cancelled" };
const ResultSchema = z.object({ text: z.string().optional() });

export function formatTurnDuration(milliseconds: number): string {
  const seconds = Math.round(milliseconds / 1_000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const remainingSeconds = seconds % 60;
  if (minutes < 60) return `${minutes}m ${String(remainingSeconds).padStart(2, "0")}s`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h ${String(minutes % 60).padStart(2, "0")}m ${String(remainingSeconds).padStart(2, "0")}s`;
}

export function turnLabel(turn: TaskActivity["turns"][number]): string {
  if (turn.status !== "completed" || !turn.promptedAt || !turn.completedAt) return turnLabels[turn.status];
  const duration = Date.parse(turn.completedAt) - Date.parse(turn.promptedAt);
  return Number.isFinite(duration) && duration >= 0 ? `Turn took ${formatTurnDuration(duration)}` : turnLabels.completed;
}

/** The turn label, with the full local date and time of the turn on hover. */
function TurnLabel({ turn }: { turn: TaskActivity["turns"][number] }) {
  const value = turn.status === "completed" && turn.completedAt ? turn.completedAt : turn.promptedAt;
  if (!value) return turnLabel(turn);
  return <time dateTime={value} title={new Date(value).toLocaleString()}>{turnLabel(turn)}</time>;
}

function resultText(result: string | null): string {
  if (!result) return "";
  try { const parsed = ResultSchema.safeParse(JSON.parse(result)); return parsed.success ? parsed.data.text ?? "" : ""; }
  catch { return ""; }
}

const AnswerSchema = z.object({
  question: z.string(),
  answer: z.string(),
  answeredBy: z.object({ agentId: z.string(), agentName: z.string(), userId: z.string(), userName: z.string() }).strict().optional(),
}).strict();

type HumanMessage = { author: string; text: string; user?: { id: string; name: string; seed?: string }; agentId?: string };

/** The person or granted agent who wrote a Coordinator prompt, and its text. The viewer sees their own messages as "You". */
export function humanMessage(prompt: string, author?: TaskTurnAuthor, viewerId?: string): HumanMessage | null {
  const person = (text: string): HumanMessage => author
    ? { author: author.id === viewerId ? "You" : author.name, text, user: { id: author.id, name: author.name, seed: author.avatarSeed } }
    : { author: "User", text };
  if (prompt.startsWith("Human note:\n")) return person(prompt.slice("Human note:\n".length));
  const agentNote = /^Agent note \(([^)\n]+)\):\n/.exec(prompt);
  if (agentNote) return { author: "Agent note", text: prompt.slice(agentNote[0].length), agentId: agentNote[1]! };
  try {
    const answer = AnswerSchema.safeParse(JSON.parse(prompt));
    if (!answer.success) return null;
    const by = answer.data.answeredBy;
    return by ? { author: `Answered by ${by.agentName} for ${by.userName}`, text: answer.data.answer, user: { id: by.userId, name: by.userName } } : person(answer.data.answer);
  } catch { return null; }
}

/** The Coordinator's delegation, shown once at the start of each Worker session. */
function WorkerAssignment({ assignment, worker, profileId }: { assignment: TaskWorkerAssignment; worker: string; profileId: string }) {
  return <article className="flex min-w-0 gap-3" data-worker-assignment={assignment.purpose}>
    <EntityAvatar kind="agent" id={profileId} name="Coordinator" size="sm" />
    <div className="min-w-0 flex-1 space-y-2">
      <header className="flex flex-wrap items-center gap-2 text-xs"><span className="font-medium">Coordinator</span><span className="text-muted-foreground">Assignment for {worker}</span>{assignment.mode === "direct" ? <Badge variant="secondary">Direct build</Badge> : null}{assignment.purpose === "verification" ? <Badge variant="secondary">Check only</Badge> : null}</header>
      {assignment.plan ? <section aria-label="Plan"><Markdown source={assignment.plan} /></section> : null}
      {assignment.acceptanceCriteria.length ? <section aria-label="Acceptance criteria" className="text-xs"><p className="font-medium">Acceptance criteria</p><ol className="list-decimal pl-4">{assignment.acceptanceCriteria.map((criterion, index) => <li key={index}>{criterion}</li>)}</ol></section> : null}
      <section aria-label="Instructions" className="text-xs"><p className="font-medium">Instructions</p><Markdown source={assignment.instruction} /></section>
    </div>
  </article>;
}

/** `current` is the pull request, queue, or question block. It shows below the workflow chart. */
export function TaskWork({ task, activity, onChange, current }: { task: Task; activity: TaskActivity; onChange: (task: Task) => void; current?: ReactNode }) {
  const [tab, setTab] = useState("chat");
  const { user } = useCompanyContext();
  const { execution, error: executionError } = useTaskExecution(task.id);
  const summaryQuery = useTaskDiffSummary(task);
  const diffSummary = summaryQuery.isError ? null : summaryQuery.data;
  const checksKey = task.pullRequest ? `${task.pullRequest.number}:${task.pullRequest.state}:${task.pullRequest.headSha}` : null;
  const pendingTurn = activity.turns.findLast(isPendingTaskTurn);
  const pendingSession = pendingTurn ? activity.sessions.find(session => session.id === pendingTurn.sessionId) : undefined;
  const pendingRole = pendingSession?.label ?? "Coordinator";
  const showConversationPlaceholder = !pendingTurn && !activity.turns.some(turn => turn.assignment || resultText(turn.result) || humanMessage(turn.prompt)?.text);
  const conversationHint = task.archivedAt ? "Open the archived task before you send a message." : task.status === "backlog" ? "Start the task to work with Coordinator." : task.status === "queued" ? "You can send a message after Suplex starts the task." : task.status === "waiting_human" ? "Answer the current decision to continue with Coordinator." : task.status === "cancelled" ? "The task is cancelled." : "Coordinator replies will appear here.";
  return <Tabs value={tab} onValueChange={value => setTab(String(value))} data-task-work-tabs>
    <WorkflowPlan key={`workflow-plan-${task.id}`} task={task} activity={activity} />
    {current}
    <TaskActivityTimeline task={task} taskId={task.id} createdAt={task.createdAt} checksKey={checksKey} />
    <div className="max-w-full border-b"><TabsList variant="line"><TabsTrigger value="chat">Chat</TabsTrigger><TabsTrigger value="activity">Activity <span className="text-xs text-muted-foreground">{activity.turns.length + activity.actions.length}</span></TabsTrigger><TabsTrigger value="diffs">Diffs{diffSummary?.available ? <span className="text-xs text-muted-foreground"> ({diffSummary.files})</span> : null}</TabsTrigger><TabsTrigger value="checks">Checks</TabsTrigger><TabsTrigger value="other">Other</TabsTrigger></TabsList></div>
    <TabsContent value="chat"><div className="grid min-w-0 gap-5 pt-3 pl-3" aria-label="Conversation">
      <RootPlan execution={execution} />
      {activity.turns.filter(turn => turn.assignment || resultText(turn.result) || humanMessage(turn.prompt)?.text).map(turn => {
        const session = activity.sessions.find(session => session.id === turn.sessionId);
        const role = session?.label ?? "Coordinator";
        const message = humanMessage(turn.prompt, turn.author, user?.id);
        return <div key={turn.id} className="grid min-w-0 gap-5">{turn.assignment ? <WorkerAssignment assignment={turn.assignment} worker={role} profileId={task.rootProfile.profileId} /> : null}{message?.text ? <article className="flex min-w-0 gap-3">{message.agentId ? <EntityAvatar kind="agent" id={message.agentId} name={turn.noteAgentName ?? "Agent"} size="sm" /> : <EntityAvatar kind="user" id={message.user?.id ?? "unknown-user"} name={message.user?.name ?? message.author} {...(message.user?.seed ? { seed: message.user.seed } : {})} size="sm" />}<div className="min-w-0 flex-1 space-y-2"><header className="flex items-center gap-2 text-xs"><span className="font-medium">{message.agentId ? turn.noteAgentName ?? message.author : message.author}</span><span className="text-muted-foreground">{answerLabels[turn.status]}</span></header><Markdown source={message.text} /></div></article> : null}{resultText(turn.result) ? <article className="flex min-w-0 gap-3"><EntityAvatar kind="agent" id={session?.profileId ?? task.rootProfile.profileId} name={role} size="sm" /><div className="min-w-0 flex-1 space-y-2"><header className="flex items-center gap-2 text-xs"><span className="font-medium">{role}</span><span className="text-muted-foreground"><TurnLabel turn={turn} /></span></header><Markdown source={resultText(turn.result)} /></div></article> : null}</div>;
      })}
      {showConversationPlaceholder ? <Empty><EmptyHeader><EmptyMedia variant="icon"><MessageSquare aria-hidden="true" /></EmptyMedia><EmptyTitle>No messages yet</EmptyTitle><EmptyDescription>{conversationHint}</EmptyDescription></EmptyHeader></Empty> : null}
      {pendingTurn ? <article className="flex min-w-0 gap-3" aria-busy="true" data-task-turn-pending={pendingTurn.status}><EntityAvatar kind="agent" id={pendingSession?.profileId ?? task.rootProfile.profileId} name={pendingRole} size="sm" /><div className="min-w-0 flex-1"><header className="flex items-center gap-2 text-xs"><span className="font-medium">{pendingRole}</span><Spinner /><span className="text-muted-foreground">{isWorkingTaskTurn(pendingTurn) ? "Working" : turnLabels.pending_prompt}</span></header></div></article> : null}
      {activity.dispatchNotice ? <DispatchNoticeAlert notice={activity.dispatchNotice} /> : null}
      <TaskNoteInput key={`task-note-input-${task.id}`} task={task} onChange={onChange} hideStatusHint={showConversationPlaceholder} />
      <TaskArtifacts task={task} />
    </div></TabsContent>
    <TabsContent value="activity"><section aria-label="Task activity" className="grid min-w-0 gap-0 pt-3">{activity.dispatchNotice ? <DispatchNoticeAlert notice={activity.dispatchNotice} /> : null}{activityRows(activity.turns, activity.actions).map(row => row.kind === "action" ? <TaskActionRow key={row.action.id} action={row.action} /> : <div key={row.turn.id} className="flex gap-3 border-b py-3 text-xs"><CircleDashed className="size-4 shrink-0 text-muted-foreground" /><span className="font-medium">{activity.sessions.find(session => session.id === row.turn.sessionId)?.label ?? "Coordinator"}</span><span className="text-muted-foreground"><TurnLabel turn={row.turn} /></span></div>)}{!activity.turns.length && !activity.actions.length && !execution?.sessions.some(session => session.tools.length) ? <p className="text-xs text-muted-foreground">No activity yet.</p> : null}<TaskTools execution={execution} error={executionError} /></section></TabsContent>
    <TabsContent value="diffs">{tab === "diffs" ? <TaskDiff task={task} /> : null}</TabsContent>
    <TabsContent value="checks">{tab === "checks" ? <TaskChecks task={task} checksKey={checksKey} /> : null}</TabsContent>
    <TabsContent value="other"><div className="grid min-w-0 gap-4 pt-3 text-xs"><details><summary className="cursor-pointer font-medium">Runtime diagnostics</summary><section aria-label="Sessions" className="grid gap-3 pt-3">{activity.sessions.map(session => <div key={session.id}><p>{session.label} {session.generation}</p><code className="break-all text-muted-foreground">{session.nativeSessionId ?? "Not started"}</code></div>)}</section>{activity.turns.map(turn => <details key={turn.id} className="border-b py-2"><summary className="cursor-pointer"><TurnLabel turn={turn} /> · Prompt</summary><Markdown source={turn.prompt} /></details>)}</details></div></TabsContent>
  </Tabs>;
}

export function TaskNoteInput({ task, onChange, hideStatusHint = false }: { task: Task; onChange: (task: Task) => void; hideStatusHint?: boolean }) {
  const [text, setText] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState("");
  const revision = useRef(0);
  const mounted = useRef(true);
  const currentTaskId = useRef(task.id);
  const inFlight = useRef(false);
  currentTaskId.current = task.id;
  // Each dictated phrase is an edit, so a send in flight keeps it.
  const field = useRef<HTMLTextAreaElement>(null);
  const dictation = useDictation(field, update => { revision.current += 1; setText(update); }, setError);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const eligible = ["active", "delivered"].includes(task.status) && !task.archivedAt;
  const trimmed = text.trim();
  const invalid = !trimmed || trimmed.length > MAX_TASK_NOTE_LENGTH;
  const submit = async ({ text: submittedText }: { text: string }) => {
    if (inFlight.current || !submittedText.trim() || submittedText.trim().length > MAX_TASK_NOTE_LENGTH || !eligible) return;
    dictation.stop();
    inFlight.current = true;
    const submittedTaskId = task.id;
    const submittedRevision = revision.current;
    setSubmitting(true); setError("");
    try {
      const next = await addTaskNote(submittedTaskId, submittedText);
      if (!mounted.current || submittedTaskId !== currentTaskId.current) return;
      onChange(next);
      if (submittedRevision === revision.current) setText("");
    } catch (error) {
      if (mounted.current && submittedTaskId === currentTaskId.current) setError(error instanceof Error ? error.message : "Suplex could not send the message. Retry the message.");
      throw error;
    } finally {
      inFlight.current = false;
      if (mounted.current && submittedTaskId === currentTaskId.current) setSubmitting(false);
    }
  };
  if (!eligible && hideStatusHint) return null;
  if (!eligible) return <p className="text-xs text-muted-foreground">{task.archivedAt ? "Open the archived task before you send a message." : task.status === "backlog" ? "Start the task before you send a message." : task.status === "queued" ? "Wait for Suplex to start the task before you send a message." : task.status === "waiting_human" ? "Answer the current decision before you send a message." : "This task cannot receive messages."}</p>;
  return <section className="border-t pt-3" aria-label="Message Coordinator">
    {error ? <Alert variant="destructive"><AlertDescription>{error}</AlertDescription></Alert> : null}
    <div className={error ? "mt-2" : undefined}><PromptInput maxFiles={0} onError={() => setError("Attachments are not supported. Send text only.")} onSubmit={submit}>
      <PromptInputTextarea ref={field} className={dictation.listening ? recordingCaret : undefined} aria-label="Message Coordinator" placeholder="What should we steer?" value={text} onChange={event => { revision.current += 1; setText(event.currentTarget.value); }} onPaste={event => { if (Array.from(event.clipboardData.items).some(item => item.kind === "file")) { event.preventDefault(); setError("Attachments are not supported. Send text only."); } }} aria-invalid={trimmed.length > MAX_TASK_NOTE_LENGTH || undefined} />
      <PromptInputFooter><span className="mr-auto text-xs text-muted-foreground">{trimmed.length.toLocaleString()} / {MAX_TASK_NOTE_LENGTH.toLocaleString()}</span>{dictation.supported ? <PromptInputButton variant="outline" aria-label={dictation.listening ? "Stop dictation" : "Start dictation"} title={dictation.listening ? "Stop dictation" : "Start dictation"} aria-pressed={dictation.listening} disabled={submitting} onClick={dictation.toggle}>{dictation.listening ? <PhosphorIcon icon={Square} color="red" filled /> : <Mic />}</PromptInputButton> : null}<PromptInputSubmit status={submitting ? "submitted" : "ready"} disabled={invalid || submitting} /></PromptInputFooter>
    </PromptInput></div>
  </section>;
}

function TaskDiff({ task }: { task: Task }) {
  const query = useTaskDiff(task.id);
  const diff = query.data;
  const error = query.error?.message ?? "";
  return <div className="min-w-0 space-y-3 pt-3" data-task-diff-panel>{error ? <Alert variant="destructive"><AlertDescription>{error}</AlertDescription></Alert> : !diff ? <p className="flex items-center gap-2 text-xs text-muted-foreground" aria-busy="true"><Spinner /><span>Loading changes…</span></p> : !diff.available ? <p className="text-xs text-muted-foreground">The worktree is not available.</p> : <Suspense fallback={null}><DeveloperDiff patch={diff.patch} /></Suspense>}</div>;
}

function TaskChecks({ task, checksKey }: { task: Task; checksKey: string | null }) {
  const { checks, error } = useTaskChecks(task.id, checksKey);
  const hasMergeConflicts = checks?.available
    ? checks.pullRequestState !== "merged" && checks.pullRequestState !== "closed" && Boolean(checks.hasMergeConflicts)
    : pullRequestHasMergeConflicts(task.pullRequest);
  const mergeBlocks = checks?.available && checks.pullRequestState !== "merged" ? checks.mergeBlocks ?? [] : [];
  if (error) {
    return <section aria-label="GitHub checks" className="space-y-3 pt-3">
      <Alert variant="destructive"><AlertDescription>{error}</AlertDescription></Alert>
      {hasMergeConflicts ? <TaskCheckResults runs={[]} hasMergeConflicts /> : null}
    </section>;
  }
  return <section aria-label="GitHub checks" className="space-y-3 pt-3">
    {!checks ? (
      <>
        {hasMergeConflicts ? <TaskCheckResults runs={[]} hasMergeConflicts /> : null}
        <p className="flex items-center gap-2 text-xs text-muted-foreground" aria-busy="true"><Spinner /><span>Loading checks…</span></p>
      </>
    ) : !checks.runs.length && !hasMergeConflicts && !mergeBlocks.length ? (
      <p className="text-xs text-muted-foreground">{checks.available ? "GitHub has no checks for this pull request." : "No pull request checks are available."}</p>
    ) : (
      <TaskCheckResults runs={checks.runs} mergeBlocks={mergeBlocks} hasMergeConflicts={hasMergeConflicts} />
    )}
  </section>;
}
