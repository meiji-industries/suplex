import { useEffect, useState, type ReactElement } from "react";

import { SettingRow, SettingsContent, SettingsLayout, SettingsSection } from "./settings-layout.js";
import { useProviderUsage } from "../../components/app/provider-usage.js";
import { Switch } from "../../components/ui/switch.js";
import { withCompany } from "../../lib/api.js";
import { useCompanyContext } from "../../shell/company-context.js";
import { refreshExperiments } from "../../shell/experiments-api.js";
import { listExperiments, setExperimentEnabled, type ExperimentItem } from "./lib/experiments-api.js";

export function ExperimentsSettingsContent(): ReactElement {
  const usage = useProviderUsage();
  const [items, setItems] = useState<ExperimentItem[] | null>(null);
  const [pendingKey, setPendingKey] = useState<string | null>(null);
  const [message, setMessage] = useState("");

  useEffect(() => {
    void listExperiments()
      .then((response) => setItems(response.experiments))
      .catch((error: unknown) => setMessage(error instanceof Error ? error.message : "Suplex could not load the experiments."));
  }, []);

  const toggle = async (item: ExperimentItem, enabled: boolean): Promise<void> => {
    setPendingKey(item.key);
    setMessage("");
    setItems((current) => current?.map((entry) => entry.key === item.key ? { ...entry, enabled } : entry) ?? null);
    try {
      const saved = await setExperimentEnabled(item.key, enabled);
      setItems((current) => current?.map((entry) => entry.key === saved.key ? saved : entry) ?? null);
      void refreshExperiments();
      if (saved.key === "antigravity") void usage?.refresh();
    } catch (error) {
      setItems((current) => current?.map((entry) => entry.key === item.key ? { ...entry, enabled: item.enabled } : entry) ?? null);
      setMessage(error instanceof Error ? error.message : "Suplex could not save the experiment.");
    } finally {
      setPendingKey(null);
    }
  };

  return <SettingsContent title="Experiments" description="Try features that are not complete. Each setting applies to all users on this host.">
    <SettingsSection>
      {items === null ? (
        <p className="py-3 text-xs text-muted-foreground">Checking the experiments…</p>
      ) : items.length === 0 ? (
        <p className="py-3 text-xs text-muted-foreground">No experiments are available on this host.</p>
      ) : (
        items.map((item) => {
          const id = `experiment-${item.key}`;
          const description = item.overriddenByEnv && item.envOverride
            ? `${item.description} ${item.envOverride}=1 on this host keeps this experiment on.`
            : item.description;
          return <SettingRow key={item.key} label={item.label} description={description} htmlFor={id}>
            <Switch
              id={id}
              checked={item.enabled}
              disabled={item.overriddenByEnv || pendingKey === item.key}
              onCheckedChange={(checked) => void toggle(item, checked)}
            />
          </SettingRow>;
        })
      )}
    </SettingsSection>
    {message ? <p className="text-xs text-muted-foreground" role="status">{message}</p> : null}
  </SettingsContent>;
}

export function ExperimentsSettingsView(): ReactElement {
  const { currentCompany } = useCompanyContext();
  const companyId = currentCompany?.id ?? "";
  return <SettingsLayout title="Experiments" companyId={companyId} backHref={withCompany("/", companyId)} activeHref={withCompany("/admin/experiments", companyId)}>
    <ExperimentsSettingsContent />
  </SettingsLayout>;
}
