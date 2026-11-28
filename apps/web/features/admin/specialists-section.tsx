import { useState, type ReactElement, type ReactNode } from "react";
import { BookOpen } from "lucide-react";
import { Badge } from "../../components/ui/badge.js";
import { Button } from "../../components/ui/button.js";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "../../components/ui/dialog.js";
import {
  SettingsDataTable,
  SettingsTableCell,
  SettingsTableEmpty,
  SettingsTableGroup,
  SettingsTableRow,
  type SettingsTableColumn,
} from "../../components/app/settings-table.js";
import { SettingsSectionHeader } from "../settings/settings-layout.js";
import type { SpecialistSummary } from "../../contracts/generated/SpecialistSummary.js";
import type { SpecialistTriggerStatus } from "../../contracts/generated/SpecialistTriggerStatus.js";
import type { SpecialistAction } from "../../contracts/generated/SpecialistAction.js";

const COLUMNS: SettingsTableColumn[] = [
  { key: "name", label: "Specialist", width: 200 },
  { key: "takes", label: "Takes", width: 280 },
  { key: "agents", label: "Agents", width: 200 },
  { key: "menu", width: 28 },
  { key: "end", width: 32 },
];

const TRIGGER_LABELS: Record<SpecialistTriggerStatus["kind"], string> = {
  task_type: "Task type",
  label: "Label",
  issue_comment: "Issue comment",
  schedule: "Schedule",
};

const ACTION_LABELS: Record<SpecialistAction, string> = {
  comment_on_issues: "Comment on issues",
  open_issues: "Open issues",
  reopen_issues: "Reopen issues",
  edit_issue_labels: "Change issue labels",
  open_pull_requests: "Open pull requests",
  comment_on_pull_requests: "Comment on pull requests",
};

function TriggerBadge({ trigger }: { trigger: SpecialistTriggerStatus }): ReactElement {
  const declared = trigger.dispatch === "declared";
  return (
    <Badge variant={declared ? "neutral" : "outline"} title={trigger.note}>
      {TRIGGER_LABELS[trigger.kind]}: {trigger.value}
      {declared ? " (not dispatched)" : ""}
    </Badge>
  );
}

function List({ title, items }: { title: string; items: readonly string[] }): ReactElement | null {
  if (items.length === 0) return null;
  return (
    <div className="grid gap-1">
      <h3 className="text-sm font-medium">{title}</h3>
      <ul className="list-disc pl-5 text-sm text-muted-foreground">
        {items.map((item) => <li key={item}>{item}</li>)}
      </ul>
    </div>
  );
}

function Block({ title, children }: { title: string; children: ReactNode }): ReactElement {
  return (
    <div className="grid gap-1">
      <h3 className="text-sm font-medium">{title}</h3>
      {children}
    </div>
  );
}

/** The full definition of one specialist and its routing. */
function SpecialistDialog({ summary, onClose }: { summary: SpecialistSummary | null; onClose: () => void }): ReactElement {
  const definition = summary?.definition;
  const scope = definition?.scope;
  const runs = summary?.agents.filter((agent) => !agent.archived) ?? [];
  return (
    <Dialog open={summary !== null} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{definition?.name}</DialogTitle>
          <DialogDescription>{definition?.purpose}</DialogDescription>
        </DialogHeader>
        {definition && scope && summary ? (
          <div className="grid max-h-[calc(100dvh-12rem)] gap-4 overflow-y-auto">
            <Block title="Agents">
              <p className="text-sm text-muted-foreground">
                {runs.length === 0
                  ? "No agent carries this specialist. Edit an agent to add it."
                  : runs.map((agent) => `${agent.name} (${agent.role === "root" ? "Coordinator" : "Worker"})`).join(", ")}
              </p>
            </Block>
            <Block title="Routing">
              {summary.triggers.length === 0 ? (
                <p className="text-sm text-muted-foreground">Only a task that selects this specialist uses it.</p>
              ) : (
                <ul className="grid gap-1 text-sm">
                  {summary.triggers.map((trigger) => (
                    <li key={`${trigger.kind}:${trigger.value}`} className="grid gap-0.5">
                      <span><TriggerBadge trigger={trigger} /></span>
                      <span className="text-muted-foreground">{trigger.note}</span>
                    </li>
                  ))}
                </ul>
              )}
            </Block>
            <Block title="Persona">
              <p className="whitespace-pre-wrap text-sm text-muted-foreground">{definition.persona.trim()}</p>
            </Block>
            <List title="Refusals" items={definition.refusals} />
            <List title="Inputs" items={definition.inputs} />
            <List title="Skills" items={definition.skills.map((skill) => `${skill.path}: ${skill.purpose}`)} />
            <List title="Passes" items={definition.passes.map((pass) => `${pass.name}: ${pass.instructions}`)} />
            <List
              title="Scope"
              items={[
                ...(scope.read.length ? [`Reads ${scope.read.join(", ")}`] : []),
                scope.write.length ? `Writes ${scope.write.join(", ")}` : "Writes no repository paths",
                ...scope.actions.map((action) => `Can: ${ACTION_LABELS[action]}`),
                ...scope.mustNotTouch.map((item) => `Does not touch: ${item}`),
                ...scope.forbiddenActions.map((action) => `Cannot: ${ACTION_LABELS[action]}`),
              ]}
            />
            <List
              title="Memory and context"
              items={[
                ...(definition.memory.context ? [definition.memory.context] : []),
                ...definition.memory.files.map((file) => `Reads and updates ${file}`),
              ]}
            />
            <List title="Output" items={definition.output} />
            <List title="Quality gates" items={definition.qualityGates} />
            <Block title="Recommended model">
              <p className="text-sm text-muted-foreground">
                {[definition.model.provider, definition.model.model, `${definition.model.reasoningLevel} reasoning`].filter(Boolean).join(", ")}. {definition.model.rationale}
              </p>
            </Block>
          </div>
        ) : null}
      </DialogContent>
    </Dialog>
  );
}

/** The specialist definitions, what work each one takes, and the agents that run it. */
export function SpecialistsSection({ specialists }: { specialists: readonly SpecialistSummary[] }): ReactElement {
  const [open, setOpen] = useState<SpecialistSummary | null>(null);
  return (
    <section className="mb-10">
      <SettingsSectionHeader
        title="Specialists"
        description="A specialist focuses an agent on one kind of work. Edit an agent to add or remove its specialist."
      />
      <SettingsDataTable label="Specialists" columns={COLUMNS}>
        <SettingsTableGroup columnCount={COLUMNS.length} count={specialists.length} label="Specialists">
          {specialists.map((summary) => {
            const agents = summary.agents.filter((agent) => !agent.archived);
            return (
              <SettingsTableRow key={summary.definition.id} size="member">
                <SettingsTableCell>
                  <span className="grid min-w-0">
                    <span className="truncate font-medium">{summary.definition.name}</span>
                    <span className="truncate text-xs text-muted-foreground">{summary.definition.purpose}</span>
                  </span>
                </SettingsTableCell>
                <SettingsTableCell>
                  <span className="flex flex-wrap gap-1">
                    {summary.triggers.map((trigger) => <TriggerBadge key={`${trigger.kind}:${trigger.value}`} trigger={trigger} />)}
                  </span>
                </SettingsTableCell>
                <SettingsTableCell className="truncate text-muted-foreground">
                  {agents.length === 0 ? "No agent" : agents.map((agent) => agent.name).join(", ")}
                </SettingsTableCell>
                <SettingsTableCell className="p-0">
                  <Button
                    variant="ghost"
                    size="icon-xs"
                    aria-label={`Open ${summary.definition.name}`}
                    title={`Open ${summary.definition.name}`}
                    onClick={() => setOpen(summary)}
                  >
                    <BookOpen />
                  </Button>
                </SettingsTableCell>
                <SettingsTableCell className="p-0" />
              </SettingsTableRow>
            );
          })}
        </SettingsTableGroup>
        {specialists.length === 0 ? <SettingsTableEmpty columnCount={COLUMNS.length}>No specialists are available.</SettingsTableEmpty> : null}
      </SettingsDataTable>
      <SpecialistDialog summary={open} onClose={() => setOpen(null)} />
    </section>
  );
}
