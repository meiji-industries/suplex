import { useEffect, useState, type ReactElement, type ReactNode } from "react";
import type { ApiProfile, ApiModel } from "../../shell/view-shared.js";
import type { ProviderInstanceSchema } from "../../contracts/providers.js";
import type { z } from "zod";
import { readJsonUnchecked } from "../../lib/api.js";
import { Alert, AlertDescription } from "../../components/ui/alert.js";
import { InternalAgentsSection, DEFAULT_SLOT_LABELS } from "./internal-agents-section.js";
import { setDefaultAgent, type DefaultSlot } from "./lib/agent-api.js";
import type { ProfileDefaults } from "../../contracts/generated/ProfileDefaults.js";
import { toast } from "sonner";
import {
  InternalAgentDialog,
  type AgentAccountOption,
  type AgentProviderOption,
} from "./internal-agent-editor-dialog.js";

export function InternalAgentsManager({ agents, defaults = null, onSaved, renderCards }: { agents: readonly ApiProfile[]; defaults?: ProfileDefaults | null; onSaved: () => Promise<void>; renderCards?: (openNewAgent: () => void, openEditAgent: (agent: ApiProfile) => void) => ReactNode }): ReactElement {
  const [agentName, setAgentName] = useState("");
  const [agentRole, setAgentRole] = useState<"root" | "worker">("root");
  const [agentAvatarSeed, setAgentAvatarSeed] = useState("");
  const [agentModel, setAgentModel] = useState("gpt-5.6-sol");
  const [agentProvider, setAgentProvider] = useState<string>("codex");
  const [agentReasoning, setAgentReasoning] = useState("medium");
  const [agentPriority, setAgentPriority] = useState("default");
  const [agentAccountMode, setAgentAccountMode] = useState<"cascade" | "single">("cascade");
  const [agentInstanceId, setAgentInstanceId] = useState<string | null>(null);
  const [providerInstances, setProviderInstances] = useState<z.infer<typeof ProviderInstanceSchema>[]>([]);
  const [agentOpen, setAgentOpen] = useState(false);
  const [editingAgentId, setEditingAgentId] = useState<string | null>(null);
  const [archiveTarget, setArchiveTarget] = useState<ApiProfile | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<ApiProfile | null>(null);
  const [models, setModels] = useState<ApiModel[]>([]);
  const [error, setError] = useState("");
  const providerOptions: AgentProviderOption[] = [
    ...new Map(
      models.map((model) => [
        model.provider,
        {
          id: `provider:${model.provider}`,
          label: model.providerLabel,
          provider: model.provider,
          status: model.providerStatus,
        },
      ]),
    ).values(),
  ];
  const accountOptions: AgentAccountOption[] = [
    {
      id: "cascade",
      label: "All accounts",
      accountMode: "cascade",
      providerInstanceId: null,
    },
    {
      id: "single:system",
      label: "System login",
      accountMode: "single",
      providerInstanceId: null,
    },
    ...providerInstances
      .filter((instance) => instance.provider === agentProvider)
      .map((instance): AgentAccountOption => ({
        id: `single:${instance.id}`,
        label: instance.label,
        accountMode: "single",
        providerInstanceId: instance.id,
      })),
  ];
  useEffect(() => {
    if (!agentOpen) return;
    const controller = new AbortController();
    const options = { signal: controller.signal };
    void Promise.all([
      readJsonUnchecked<{ models: ApiModel[] }>("/api/admin/models", options),
      readJsonUnchecked<{ instances: z.infer<typeof ProviderInstanceSchema>[] }>("/api/admin/provider-instances", options),
    ]).then(([modelList, instanceList]) => {
      if (controller.signal.aborted) return;
      setModels(modelList.models);
      setProviderInstances(instanceList.instances);
    }).catch(reason => {
      if (!controller.signal.aborted) setError(reason instanceof Error ? reason.message : "Suplex cannot load the agent configuration.");
    });
    return () => controller.abort();
  }, [agentOpen]);
  const openNewAgent = (): void => {
    setEditingAgentId(null);
    setAgentName("");
    setAgentRole("root");
    setAgentAvatarSeed(crypto.randomUUID().replaceAll("-", ""));
    setAgentProvider("codex");
    setAgentModel("gpt-5.6-sol");
    setAgentReasoning("medium");
    setAgentPriority("default");
    setAgentAccountMode("cascade");
    setAgentInstanceId(null);
    setAgentOpen(true);
  };
  const openEditAgent = (agent: ApiProfile): void => {
    setEditingAgentId(agent.id);
    setAgentName(agent.name);
    setAgentRole(agent.role);
    setAgentAvatarSeed(agent.avatarSeed);
    setAgentProvider(agent.provider);
    setAgentModel(agent.model);
    setAgentReasoning(agent.reasoningLevel);
    setAgentPriority(agent.serviceTier);
    setAgentAccountMode(agent.accountMode ?? (agent.providerInstanceId ? "single" : "cascade"));
    setAgentInstanceId(agent.providerInstanceId ?? null);
    setAgentOpen(true);
  };
  const saveAgent = async (): Promise<void> => {
    const editing = editingAgentId !== null;
    try {
      await readJsonUnchecked(
        editing
          ? `/api/admin/profiles/${encodeURIComponent(editingAgentId)}`
          : "/api/admin/profiles",
        {
          method: editing ? "PATCH" : "POST",
          body: JSON.stringify({
            name: agentName,
            role: agentRole,
            avatarSeed: agentAvatarSeed,
            provider: agentProvider,
            model: agentModel,
            reasoningLevel: agentReasoning,
            serviceTier: agentPriority,
            accountMode: agentAccountMode,
            providerInstanceId: agentAccountMode === "cascade" ? null : agentInstanceId,
          }),
        },
      );
      setAgentOpen(false);
      setEditingAgentId(null);
      await onSaved();
    } catch {
      setError(editing ? "Unable to update agent" : "Unable to add agent");
    }
  };
  const patchAgent = async (
    agent: ApiProfile,
    body: Record<string, unknown>,
    fallback: string,
  ): Promise<void> => {
    try {
      await readJsonUnchecked(`/api/admin/profiles/${encodeURIComponent(agent.id)}`, {
        method: "PATCH",
        body: JSON.stringify(body),
      });
      setError("");
      await onSaved();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : fallback);
    }
  };
  const setDefault = async (agent: ApiProfile, slot: DefaultSlot): Promise<void> => {
    try {
      await setDefaultAgent(agent.id, slot);
      setError("");
      toast.success(`${agent.name} is now the default ${DEFAULT_SLOT_LABELS[slot]} for new projects.`);
      await onSaved();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "Unable to set the default agent");
    }
  };
  const duplicateAgent = async (agent: ApiProfile): Promise<void> => {
    try {
      await readJsonUnchecked(
        `/api/admin/profiles/${encodeURIComponent(agent.id)}/duplicate`,
        { method: "POST", body: "{}" },
      );
      setError("");
      await onSaved();
    } catch (reason) {
      setError(
        reason instanceof Error ? reason.message : "Unable to duplicate agent",
      );
    }
  };
  const deleteAgent = async (agent: ApiProfile): Promise<void> => {
    try {
      await readJsonUnchecked(`/api/admin/profiles/${encodeURIComponent(agent.id)}`, {
        method: "DELETE",
      });
      setError("");
      await onSaved();
    } catch (reason) {
      setError(
        reason instanceof Error ? reason.message : "Unable to delete agent",
      );
    }
  };

  const sortedAgents = [...agents].sort(
    (left, right) =>
      Number(Boolean(left.archivedAt)) - Number(Boolean(right.archivedAt)),
  );
  return <>
    {renderCards ? renderCards(openNewAgent, openEditAgent) : <InternalAgentsSection
      agents={agents}
      sortedAgents={sortedAgents}
      defaults={defaults}
      onSetDefault={setDefault}
      archiveTarget={archiveTarget}
      onArchiveTargetChange={setArchiveTarget}
      onOpenNewAgent={openNewAgent}
      onOpenEditAgent={openEditAgent}
      onPatchAgent={patchAgent}
      onDuplicateAgent={duplicateAgent}
      deleteTarget={deleteTarget}
      onDeleteTargetChange={setDeleteTarget}
      onDeleteAgent={deleteAgent}
    />}
    <InternalAgentDialog
      open={agentOpen}
      editingAgentId={editingAgentId}
      agentName={agentName}
      agentRole={agentRole}
      agentAvatarSeed={agentAvatarSeed}
      agentModel={agentModel}
      agentProvider={agentProvider}
      agentReasoning={agentReasoning}
      agentPriority={agentPriority}
      agentAccountMode={agentAccountMode}
      agentInstanceId={agentInstanceId}
      models={models}
      providerOptions={providerOptions}
      accountOptions={accountOptions}
      onOpenChange={(open) => {
        setAgentOpen(open);
        if (!open) setEditingAgentId(null);
      }}
      onAgentNameChange={setAgentName}
      onAgentRoleChange={setAgentRole}
      onAgentAvatarSeedChange={setAgentAvatarSeed}
      onAgentModelChange={setAgentModel}
      onAgentProviderChange={setAgentProvider}
      onAgentReasoningChange={setAgentReasoning}
      onAgentPriorityChange={setAgentPriority}
      onAgentAccountModeChange={setAgentAccountMode}
      onAgentInstanceIdChange={setAgentInstanceId}
      onSave={saveAgent}
    />
    {error ? <Alert variant="destructive"><AlertDescription>{error}</AlertDescription></Alert> : null}
  </>;
}
