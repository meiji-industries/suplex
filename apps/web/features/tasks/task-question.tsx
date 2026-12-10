import { useState } from "react";
import { CircleAlert } from "lucide-react";
import type { Task } from "../../contracts/tasks.js";
import type { ProviderAuthPrompt } from "../../contracts/generated/ProviderAuthPrompt.js";
import { Questionnaire, QuestionnaireActions, QuestionnaireChoice, QuestionnaireChoiceDescription, QuestionnaireChoices, QuestionnaireDescription, QuestionnaireError, QuestionnaireInput, QuestionnaireItem, QuestionnaireSubmit, QuestionnaireTitle } from "../../components/ui/questionnaire.js";
import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert.js";
import { Badge } from "../../components/ui/badge.js";
import { Checkbox } from "../../components/ui/checkbox.js";
import { Button } from "../../components/ui/button.js";
import { Input } from "../../components/ui/input.js";
import { Card, CardContent } from "../../components/ui/card.js";
import { Textarea } from "../../components/ui/textarea.js";
import { Markdown } from "../../components/app/markdown.js";
import { ProviderIcon } from "../../components/app/provider-icons.js";
import { useOptionalCompanyContext } from "../../shell/company-context.js";
import { ProviderReconnectDialog, type ProviderReconnectTarget } from "../settings/provider-reconnect-dialog.js";
import { roundSuggestedBudget, taskLimitQuestion } from "./lib/task-limit-presentation.js";
import type { TaskLimitDecision } from "../../contracts/task-limits.js";

export function TaskQuestion({
  question,
  busy,
  watchingPullRequest = false,
  providerAuthOverride,
  onAnswer,
  onLimitDecision,
  onProviderReconnected,
}: {
  question: NonNullable<Task["humanQuestion"]>;
  busy: boolean;
  watchingPullRequest?: boolean;
  providerAuthOverride?: ProviderAuthPrompt | undefined;
  onAnswer: (answer: { answer: string; confirmCommandsStopped: boolean }) => Promise<void>;
  onLimitDecision: (decision: TaskLimitDecision) => Promise<void>;
  onProviderReconnected?: (() => Promise<void> | void) | undefined;
}) {
  const context = useOptionalCompanyContext();
  const isAdmin = context?.user?.role === "admin";
  const [answered, setAnswered] = useState(false);
  const [commandsStopped, setCommandsStopped] = useState(false);
  const [reconnectTarget, setReconnectTarget] = useState<ProviderReconnectTarget | null>(null);
  const [customOpen, setCustomOpen] = useState(false);
  const [customAnswer, setCustomAnswer] = useState("");
  const [budgetUsd, setBudgetUsd] = useState(question.kind === "task_limit" ? String(question.pause.reason === "turns" ? question.pause.proposedLimits.budgetUsd : roundSuggestedBudget(question.pause.proposedLimits.budgetUsd, question.pause.usage.estimatedCostUsd ?? 0)) : "0");
  const [maxTurns, setMaxTurns] = useState(question.kind === "task_limit" ? String(question.pause.proposedLimits.maxTurns) : "0");
  if (question.kind === "task_limit") {
    const budget = Number(budgetUsd);
    const turns = Number(maxTurns);
    const validLimits = budgetUsd.trim() !== "" && Number.isFinite(budget) && budget >= 0 && maxTurns.trim() !== "" && Number.isInteger(turns) && turns >= 0;
    return <section aria-label="Task limit" className="space-y-3">
      <div className="space-y-1"><h3 className="text-sm font-medium">Task limit reached</h3><p className="text-xs text-muted-foreground">{taskLimitQuestion(question.pause)}</p></div>
      <div className="flex flex-wrap gap-2">
        <Button size="sm" disabled={busy} onClick={() => void onLimitDecision({ kind: "add_allowance" })}>Add allowance and continue</Button>
        <Button size="sm" variant="outline" disabled={busy} onClick={() => void onLimitDecision({ kind: "cancel_task" })}>Cancel task</Button>
      </div>
      <form className="flex flex-wrap items-end gap-2" onSubmit={event => { event.preventDefault(); if (validLimits && !busy) void onLimitDecision({ kind: "change_limits", limits: { budgetUsd: budget, maxTurns: turns } }); }}>
        <label className="grid gap-1 text-xs"><span>Budget in USD</span><Input aria-label="Task budget in USD" type="number" min="0" step="0.01" inputMode="decimal" value={budgetUsd} onChange={event => setBudgetUsd(event.target.value)} /></label>
        <label className="grid gap-1 text-xs"><span>Maximum turns</span><Input aria-label="Maximum task turns" type="number" min="0" step="1" inputMode="numeric" value={maxTurns} onChange={event => setMaxTurns(event.target.value)} /></label>
        <Button size="sm" variant="outline" type="submit" disabled={busy || !validLimits}>Change limits and continue</Button>
      </form>
      <p className="text-xs text-muted-foreground">Set either limit to 0 to disable it.</p>
    </section>;
  }

  const providerAuth = question.providerAuth ?? providerAuthOverride;
  if (providerAuth) {
    const retryContinue = (): Promise<void> => onAnswer({
      answer: `${providerAuth.label} is signed in. Retry the turn and continue.`,
      confirmCommandsStopped: false,
    });
    const openReconnect = (): void => {
      setReconnectTarget({
        provider: providerAuth.provider,
        providerInstanceId: providerAuth.providerInstanceId,
        label: providerAuth.label,
        summary: providerAuth.summary,
        authFailed: true,
      });
    };
    return <section aria-label="Provider sign-in" data-provider-auth-question className="space-y-3">
      <Alert variant="destructive">
        <CircleAlert />
        <AlertTitle>{providerAuth.label} is not signed in</AlertTitle>
        <AlertDescription>
          <div className="mt-1 space-y-3 text-foreground">
            <p className="text-muted-foreground">Suplex paused the {providerAuth.agentRole} turn because {providerAuth.label} could not authenticate. Sign in to {providerAuth.label}, then retry the task.</p>
            {providerAuth.summary ? (
              <p className="rounded-md border border-destructive/20 bg-destructive/5 px-2.5 py-2 font-mono text-xs text-foreground" data-provider-auth-summary>{providerAuth.summary}</p>
            ) : null}
            <div className="flex flex-wrap items-center gap-2">
              {isAdmin ? (
                <Button type="button" size="sm" disabled={busy} onClick={openReconnect}><ProviderIcon provider={providerAuth.provider} tone="mono" />Sign in to {providerAuth.label}</Button>
              ) : null}
              <Button type="button" size="sm" variant={isAdmin ? "outline" : "default"} disabled={busy} onClick={() => void retryContinue()}>Retry and continue</Button>
              <Button type="button" size="sm" variant="ghost" disabled={busy} onClick={() => setCustomOpen(open => !open)}>{customOpen ? "Hide answer" : "Write another answer"}</Button>
            </div>
            {!isAdmin ? (
              <p className="text-xs text-muted-foreground">Ask a Suplex administrator to sign in to {providerAuth.label} on this host. Then select Retry and continue.</p>
            ) : null}
            {customOpen ? (
              <form className="space-y-2 pt-1" onSubmit={event => {
                event.preventDefault();
                if (!busy && customAnswer.trim()) void onAnswer({ answer: customAnswer.trim(), confirmCommandsStopped: false });
              }}>
                <Textarea aria-label="Answer" placeholder="Write another answer" disabled={busy} value={customAnswer} onChange={event => setCustomAnswer(event.target.value)} />
                <Button type="submit" size="sm" variant="outline" disabled={busy || !customAnswer.trim()}>Answer and continue</Button>
              </form>
            ) : null}
          </div>
        </AlertDescription>
      </Alert>
      <ProviderReconnectDialog
        target={reconnectTarget}
        onOpenChange={open => { if (!open) setReconnectTarget(null); }}
        onReconnected={onProviderReconnected}
        onContinue={retryContinue}
        continueBusy={busy}
      />
    </section>;
  }

  const choices = question.options.map(choice => ({ ...choice, value: `${choice.label}: ${choice.description}` }));
  const items = [{ name: "answer", required: true, choices, input: { label: "Other", placeholder: "Write another answer" } }];
  const valid = answered && (!question.requiresCommandCleanup || commandsStopped);
  const [prompt = "", ...rest] = question.text.split(/\n\s*\n/);
  const body = rest.join("\n\n").trim();
  return <section aria-label="Question"><Questionnaire aria-label="Answer necessary" items={items} onSubmit={async event => {
    event.preventDefault();
    if (busy || !valid) return;
    const answer = new FormData(event.currentTarget).get("answer");
    if (typeof answer === "string" && answer.trim()) await onAnswer({ answer: answer.trim(), confirmCommandsStopped: commandsStopped });
  }}>
    <QuestionnaireItem name="answer" required disabled={busy} onStatusChange={status => setAnswered(status === "answered")}>
      <QuestionnaireTitle>Answer necessary</QuestionnaireTitle>
      <QuestionnaireDescription>{prompt.split("\n").flatMap((line, index) => index ? [<br key={index} />, line] : [line])}</QuestionnaireDescription>
      {body ? <Card size="sm"><CardContent><Markdown source={body} /></CardContent></Card> : null}
      {watchingPullRequest ? <p className="text-xs text-muted-foreground">Suplex watches the pull request. The question closes when checks or merge state change.</p> : null}
      <QuestionnaireChoices>
        {choices.map(choice => <QuestionnaireChoice key={choice.value} value={choice.value}><span>{choice.label} {choice.recommended ? <Badge variant="secondary">Recommended</Badge> : null}</span><QuestionnaireChoiceDescription>{choice.description}</QuestionnaireChoiceDescription></QuestionnaireChoice>)}
        <label className="grid gap-2"><span>Other</span><QuestionnaireInput aria-label="Answer" placeholder="Write another answer" /></label>
      </QuestionnaireChoices>
      <QuestionnaireError />
    </QuestionnaireItem>
    {question.requiresCommandCleanup ? <label className="flex items-center gap-2 text-xs"><Checkbox disabled={busy} checked={commandsStopped} onCheckedChange={checked => setCommandsStopped(checked === true)} />All commands from this session have stopped</label> : null}
    <QuestionnaireActions><QuestionnaireSubmit disabled={busy || !valid}>Answer and continue</QuestionnaireSubmit></QuestionnaireActions>
  </Questionnaire></section>;
}
