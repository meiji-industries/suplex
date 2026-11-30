import { EntityAvatar } from "../../components/app/entity-avatar.js";
import {
  SettingsDataTable,
  SettingsTableCell,
  SettingsTableEmpty,
  SettingsTableGroup,
  SettingsTableRow,
  type SettingsTableColumn,
} from "../../components/app/settings-table.js";
import { Button } from "../../components/ui/button.js";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "../../components/ui/dropdown-menu.js";
import { NewButton } from "../../components/ui/new-button.js";
import { SettingsSectionHeader } from "../settings/settings-layout.js";
import {
  adminDate,
  type ApiExternalAgent,
  type ApiProject,
} from "../../shell/view-shared.js";
import { Ellipsis, Key, Pencil, RotateCw, ShieldAlert } from "lucide-react";
import type { ReactElement } from "react";

const EXTERNAL_AGENT_AGENT_COLUMNS: SettingsTableColumn[] = [
  { key: "name", label: "Name ↓", width: 200 },
  { key: "status", label: "Status", width: 280 },
  { key: "projects", label: "Projects", width: 180 },
  { key: "credentialCreatedAt", label: "Connected with", width: 140 },
  { key: "lastUsed", label: "Last used", width: 140 },
  { key: "menu", width: 28 },
  { key: "end", width: 32 },
];

export function ExternalAgentsSection({
  agents,
  projects,
  pendingAction,
  onOpenNewAgent,
  onReissuePairing,
  onRotateAgent,
  onEditProjects,
  onEditAvatar,
  onSetAnswerGrant,
  onSetMovesGrant,
  onSetTranscriptsGrant,
  onSetProjectAgentsGrant,
  onSetProjectDeliveryDefaultsGrant,
  onSetSystemHealthGrant,
  onSetApplyUpdateGrant,
  onRevokeAgent,
  onClearPendingAction,
}: {
  agents: ApiExternalAgent[];
  projects: ApiProject[];
  pendingAction: string;
  onOpenNewAgent: () => void;
  onReissuePairing: (agent: ApiExternalAgent) => Promise<void>;
  onRotateAgent: (agent: ApiExternalAgent) => Promise<void>;
  onEditProjects: (agent: ApiExternalAgent) => void;
  onEditAvatar: (agent: ApiExternalAgent) => void;
  onSetAnswerGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onSetMovesGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onSetTranscriptsGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onSetProjectAgentsGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onSetProjectDeliveryDefaultsGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onSetSystemHealthGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onSetApplyUpdateGrant: (agent: ApiExternalAgent, granted: boolean) => Promise<void>;
  onRevokeAgent: (agent: ApiExternalAgent) => Promise<void>;
  onClearPendingAction: () => void;
}): ReactElement {
  return (
    <section className="mb-10">
      <SettingsSectionHeader
        title="External agents"
        description="An external agent connects to Suplex with its own credential. It can open only the projects that you select."
        actions={<NewButton onClick={onOpenNewAgent}>New external agent</NewButton>}
      />
      <SettingsDataTable
        label="External agents"
        columns={EXTERNAL_AGENT_AGENT_COLUMNS}
      >
        <SettingsTableGroup
          label="External agents"
          count={agents.length}
          columnCount={EXTERNAL_AGENT_AGENT_COLUMNS.length}
        >
          {agents.map((agent) => {
            const action = `externalAgent:revoke:${agent.id}`;
            const movesGrantedAt = agent.movesGrantedAt;
            const transcriptsGrantedAt = agent.transcriptsGrantedAt;
            const projectAgentsGrantedAt = agent.projectAgentsGrantedAt;
            const projectDeliveryDefaultsGrantedAt = agent.projectDeliveryDefaultsGrantedAt;
            const systemHealthGrantedAt = agent.systemHealthGrantedAt;
            const applyUpdateGrantedAt = agent.applyUpdateGrantedAt;
            return (
              <SettingsTableRow
                aria-label={`External agent ${agent.name}`}
                key={agent.id}
              >
                <SettingsTableCell>
                  <span className="flex items-center gap-3">
                    <EntityAvatar
                      kind="agent"
                      id={agent.id}
                      name={agent.name}
                      seed={agent.avatarSeed}
                    />
                    <span className="truncate font-medium">{agent.name}</span>
                  </span>
                </SettingsTableCell>
                <SettingsTableCell>
                  <span className="flex items-center gap-1.5 whitespace-nowrap text-muted-foreground">
                    <span
                      className={
                        agent.status === "paired"
                          ? "size-1.5 shrink-0 rounded-full bg-emerald-500"
                          : agent.status === "pending"
                            ? "size-1.5 shrink-0 rounded-full bg-amber-500"
                            : "size-1.5 shrink-0 rounded-full bg-muted-foreground"
                      }
                    />
                    <span>
                      {agent.status === "pending" && agent.pairingExpiresAt
                        ? `Pending until ${adminDate(agent.pairingExpiresAt)}`
                        : agent.status.charAt(0).toUpperCase() +
                          agent.status.slice(1)}
                    </span>
                  </span>
                </SettingsTableCell>
                <SettingsTableCell>
                  <span
                    className="truncate text-muted-foreground"
                    title={agent.projectIds
                      .map(
                        (id) =>
                          projects.find((project) => project.id === id)?.name ??
                          id,
                      )
                      .join(", ")}
                  >
                    {agent.projectIds.length === 0
                      ? "None"
                      : agent.projectIds
                          .map(
                            (id) =>
                              projects.find((project) => project.id === id)
                                ?.name ?? id,
                          )
                          .join(", ")}
                  </span>
                </SettingsTableCell>
                <SettingsTableCell className="truncate text-muted-foreground text-xs">
                  {agent.connectionKind === "oauth"
                    ? "OAuth"
                    : agent.credentialCreatedAt
                    ? adminDate(agent.credentialCreatedAt)
                    : "—"}
                </SettingsTableCell>
                <SettingsTableCell className="truncate text-muted-foreground text-xs">
                  {agent.lastUsedAt ? adminDate(agent.lastUsedAt) : "Never"}
                </SettingsTableCell>
                <SettingsTableCell className="p-0">
                  {agent.status !== "revoked" ? (
                    <DropdownMenu>
                      <DropdownMenuTrigger
                        render={
                          <Button
                            variant="ghost"
                            size="icon-xs"
                            aria-label={`${agent.name} actions`}
                            title={`${agent.name} actions`}
                          />
                        }
                      >
                        <Ellipsis className="size-4" />
                      </DropdownMenuTrigger>
                      <DropdownMenuContent align="end">
                        {agent.status === "pending" ? (
                          <DropdownMenuItem
                            onClick={() => void onReissuePairing(agent)}
                          >
                            <Key className="mr-2 size-3.5" /> Reissue pairing
                            code
                          </DropdownMenuItem>
                        ) : agent.connectionKind === "credential" ? (
                          <DropdownMenuItem
                            onClick={() => void onRotateAgent(agent)}
                          >
                            <RotateCw className="mr-2 size-3.5" /> Rotate
                            credential
                          </DropdownMenuItem>
                        ) : null}
                        <DropdownMenuItem onClick={() => onEditProjects(agent)}>
                          <Pencil className="mr-2 size-3.5" /> Edit project
                          scope
                        </DropdownMenuItem>
                        <DropdownMenuItem onClick={() => onEditAvatar(agent)}>
                          <Pencil className="mr-2 size-3.5" /> Edit avatar
                        </DropdownMenuItem>
                        <DropdownMenuCheckboxItem
                          checked={agent.answerGrantedAt !== null}
                          onCheckedChange={(checked) =>
                            void onSetAnswerGrant(agent, checked)
                          }
                        >
                          May answer questions on my behalf
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuCheckboxItem
                          checked={movesGrantedAt !== null && movesGrantedAt !== undefined}
                          onCheckedChange={(checked) => void onSetMovesGrant(agent, checked)}
                        >
                          Manage and run Moves
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuCheckboxItem
                          checked={transcriptsGrantedAt !== null && transcriptsGrantedAt !== undefined}
                          onCheckedChange={(checked) => void onSetTranscriptsGrant(agent, checked)}
                        >
                          Read task transcripts
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuCheckboxItem
                          checked={systemHealthGrantedAt !== null && systemHealthGrantedAt !== undefined}
                          onCheckedChange={(checked) => void onSetSystemHealthGrant(agent, checked)}
                        >
                          Read system health
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuCheckboxItem
                          checked={applyUpdateGrantedAt !== null && applyUpdateGrantedAt !== undefined}
                          onCheckedChange={(checked) => void onSetApplyUpdateGrant(agent, checked)}
                        >
                          Apply Suplex updates
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuCheckboxItem
                          checked={projectAgentsGrantedAt !== null && projectAgentsGrantedAt !== undefined}
                          onCheckedChange={(checked) => void onSetProjectAgentsGrant(agent, checked)}
                        >
                          Change project agents
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuCheckboxItem
                          checked={projectDeliveryDefaultsGrantedAt !== null && projectDeliveryDefaultsGrantedAt !== undefined}
                          onCheckedChange={(checked) => void onSetProjectDeliveryDefaultsGrant(agent, checked)}
                        >
                          Change project delivery defaults
                        </DropdownMenuCheckboxItem>
                        <DropdownMenuItem
                          variant="destructive"
                          onClick={() => void onRevokeAgent(agent)}
                        >
                          <ShieldAlert className="mr-2 size-3.5" />{" "}
                          {pendingAction === action
                            ? "Confirm revoke"
                            : "Revoke agent"}
                        </DropdownMenuItem>
                        {pendingAction === action ? (
                          <DropdownMenuItem onClick={onClearPendingAction}>
                            Cancel
                          </DropdownMenuItem>
                        ) : null}
                      </DropdownMenuContent>
                    </DropdownMenu>
                  ) : null}
                </SettingsTableCell>
                <SettingsTableCell className="p-0" />
              </SettingsTableRow>
            );
          })}
        </SettingsTableGroup>
        {agents.length === 0 ? (
          <SettingsTableEmpty columnCount={EXTERNAL_AGENT_AGENT_COLUMNS.length}>
            No external agents configured.
          </SettingsTableEmpty>
        ) : null}
      </SettingsDataTable>
    </section>
  );
}
