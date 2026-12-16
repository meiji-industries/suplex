// @vitest-environment happy-dom
import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { fetchProviderUsage } from "../features/settings/lib/provider-usage-api.js";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, test, vi } from "vitest";

import {
  InlineQuotaBars,
  ProviderQuotaOverview,
  ProviderUsageIndicator,
  ProviderUsageProvider,
  QuotaWindowRow,
  TaskStickyAccountNotice,
  elapsedWindowPercent,
  formatResetCountdown,
  severityBarClass,
} from "../components/app/provider-usage.js";
import { agentSummary } from "../features/agents/agent-display.js";
import { isProfileAllowed } from "../features/projects/lib/provider-policy.js";
import type { AccountUsageSnapshot } from "../contracts/generated/AccountUsageSnapshot.js";
import type { UsageWindow } from "../contracts/generated/UsageWindow.js";

vi.mock("../features/settings/lib/provider-usage-api.js", () => ({ fetchProviderUsage: vi.fn() }));
vi.mock("../shell/company-context.js", () => ({ useOptionalCompanyContext: () => ({ user: { role: "admin" } }) }));
vi.mock("../components/ui/sidebar.js", () => ({
  useSidebar: () => ({ setOpenMobile: vi.fn() }),
  SidebarMenuButton: (props: { children: ReactNode }) => <button {...props} />,
}));

describe("provider usage presentation and cascade helpers", () => {
  test("shows the tightest Antigravity group in the sidebar and all groups in the overview and dialog", async () => {
    const windows: UsageWindow[] = [
      { id: "a", kind: "session", label: "5-hour", usedPercent: 10, remainingPercent: 90 },
      { id: "b", kind: "other", label: "Daily", usedPercent: 70, remainingPercent: 30 },
      { id: "c", kind: "model", label: "Weekly · Alpha", usedPercent: 95, remainingPercent: 5 },
    ];
    const account: AccountUsageSnapshot = { provider: "antigravity", label: "System", sortOrder: 0, status: "ready", windows, stale: false };
    const inline = renderToStaticMarkup(<InlineQuotaBars account={account} />);
    expect(inline).toContain("95%");
    expect(inline).toContain("70%");
    vi.mocked(fetchProviderUsage).mockResolvedValue({
      observedAt: new Date().toISOString(),
      providers: [{ provider: "antigravity", label: "Antigravity", accountCount: 1, availableAccounts: 1, pooledWindows: [windows[0]!], accounts: [account] }],
    });
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    try {
      await act(async () => root.render(<ProviderUsageProvider><ProviderQuotaOverview compact /><ProviderUsageIndicator /></ProviderUsageProvider>));
      const overview = container.querySelector('[data-provider-pool="antigravity"]');
      expect(overview?.textContent).toContain("Weekly · Alpha");
      expect(overview?.textContent).toContain("Daily");
      const trigger = container.querySelector<HTMLButtonElement>("[data-provider-usage-trigger]")!;
      expect(trigger.textContent).toContain("Antigravity");
      expect(trigger.textContent).not.toContain("Codex");
      expect(trigger.textContent).toContain("95% peak");
      await act(async () => trigger.click());
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain("Antigravity");
    } finally {
      await act(async () => root.unmount());
      container.remove();
    }
  });

  test("formats reset countdowns and elapsed window pacing", () => {
    const now = Date.parse("2026-12-15T18:00:00Z");
    expect(formatResetCountdown("2026-12-15T20:15:00Z", now)).toBe("Resets in 2h 15m");
    expect(formatResetCountdown("2026-12-15T18:40:00Z", now)).toBe("Resets in 40m");
    expect(formatResetCountdown("2026-12-15T18:00:30Z", now)).toBe("Resets soon");

    const fiveHour: UsageWindow = {
      id: "five_hour",
      kind: "session",
      label: "5-hour",
      usedPercent: 60,
      remainingPercent: 40,
      resetsAt: "2026-12-15T20:30:00Z",
      windowMinutes: 300,
    };
    // 2.5h left out of 5h -> 50% elapsed
    expect(elapsedWindowPercent(fiveHour, now)).toBeCloseTo(50, 1);
  });

  test("applies threshold severity classes and renders progress bars", () => {
    expect(severityBarClass(40)).toContain("emerald");
    expect(severityBarClass(78)).toContain("amber");
    expect(severityBarClass(95)).toContain("destructive");

    const account: AccountUsageSnapshot = {
      provider: "claude-code",
      label: "Work",
      sortOrder: 10,
      status: "ready",
      windows: [
        {
          id: "five_hour",
          kind: "session",
          label: "5-hour",
          usedPercent: 82,
          remainingPercent: 18,
          resetsAt: "2026-12-15T20:00:00Z",
          windowMinutes: 300,
        },
        {
          id: "seven_day",
          kind: "weekly",
          label: "Weekly",
          usedPercent: 34,
          remainingPercent: 66,
          resetsAt: "2026-12-20T00:00:00Z",
          windowMinutes: 10080,
        },
      ],
      stale: false,
    };
    const html = renderToStaticMarkup(<InlineQuotaBars account={account} />);
    expect(html).toContain("5-hour");
    expect(html).toContain("82%");
    expect(html).toContain("Weekly");
    expect(html).toContain("34%");

    const rowHtml = renderToStaticMarkup(<QuotaWindowRow window={account.windows[0]!} />);
    expect(rowHtml).toContain("5-hour usage 82%");
  });

  test("evaluates cascade profile eligibility against project provider policies", () => {
    const cascadeClaude = {
      provider: "claude-code" as const,
      providerInstanceId: null,
      accountMode: "cascade" as const,
    };
    const instances = [
      { id: "inst_a", provider: "claude-code" as const },
      { id: "inst_codex", provider: "codex" as const },
    ];
    expect(isProfileAllowed(null, cascadeClaude, instances)).toBe(true);
    expect(
      isProfileAllowed({ allowedProviders: ["claude-code"], allowedInstanceIds: [] }, cascadeClaude, instances),
    ).toBe(true);
    expect(
      isProfileAllowed({ allowedProviders: [], allowedInstanceIds: ["inst_a"] }, cascadeClaude, instances),
    ).toBe(true);
    expect(
      isProfileAllowed({ allowedProviders: ["codex"], allowedInstanceIds: ["inst_codex"] }, cascadeClaude, instances),
    ).toBe(false);
  });

  test("formats agent summary with account cascade scope", () => {
    expect(
      agentSummary({
        provider: "claude-code",
        model: "opus",
        reasoningLevel: "high",
        accountMode: "cascade",
        providerInstanceId: null,
      }),
    ).toBe("Claude Code (All accounts) · Opus High");
    expect(
      agentSummary({
        provider: "codex",
        model: "gpt-5.6-sol",
        reasoningLevel: "medium",
        accountMode: "single",
        providerInstanceId: null,
      }),
    ).toBe("Codex (System) · GPT-5.6 Sol Medium");
  });

  test("renders locked task-sticky account notice", () => {
    const html = renderToStaticMarkup(<TaskStickyAccountNotice id="sticky-test" />);
    expect(html).toContain("Keep each task on one account");
    expect(html).toContain("data-disabled");
    expect(html).toContain("data-checked");
  });
});
