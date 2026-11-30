// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, test } from "vitest";
import type { SpecialistSummary } from "../contracts/generated/SpecialistSummary.js";
import { SpecialistsSection } from "../features/admin/specialists-section.js";

const content = {
  definition: {
    id: "content",
    name: "Content Specialist",
    purpose: "Author, ship, and edit blog posts.",
    persona: "You write posts.",
    refusals: ["Do not change pricing."],
    skills: [{ path: ".agents/skills/blog-authoring/SKILL.md", purpose: "Copy rules." }],
    passes: [{ name: "unslop", instructions: "Verify every claim." }],
    inputs: [],
    scope: { read: [], write: ["server/content/blog"], actions: ["open_pull_requests"], mustNotTouch: ["Pricing"], forbiddenActions: ["reopen_issues"] },
    memory: { context: "Slugs never change.", files: [] },
    triggers: { taskTypes: ["blog_post"], labels: ["seo:approved"], issueComments: [{ label: "seo:shipped", state: "closed" }], schedules: [] },
    output: ["Markdown posts."],
    qualityGates: ["Every factual claim is verified."],
    model: { provider: "claude-code", model: "claude-opus-5-5", reasoningLevel: "high", rationale: "Long-form writing." },
  },
  agents: [
    { profileId: "writer", name: "Writer", role: "worker", archived: false },
    { profileId: "old", name: "Old writer", role: "worker", archived: true },
  ],
  triggers: [
    { kind: "label", value: "seo:approved", dispatch: "task_creation", note: "Routes a task created with this label." },
    { kind: "issue_comment", value: "seo:shipped (closed)", dispatch: "declared", note: "Declared only." },
  ],
} satisfies SpecialistSummary;

afterEach(async () => {
  await act(async () => {
    document.body.replaceChildren();
  });
});

test("Specialists lists routing and agents and opens the full definition", async () => {
  const container = document.createElement("div");
  document.body.append(container);
  await act(async () => {
    createRoot(container).render(<SpecialistsSection specialists={[content]} />);
  });
  const row = document.body.textContent ?? "";
  expect(row).toContain("Content Specialist");
  expect(row).toContain("Label: seo:approved");
  expect(row).toContain("Issue comment: seo:shipped (closed) (not dispatched)");
  expect(row).toContain("Writer");
  expect(row).not.toContain("Old writer");
  await act(async () => {
    document.body.querySelector<HTMLButtonElement>('[aria-label="Open Content Specialist"]')!.click();
  });
  const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  for (const text of ["You write posts.", "Writes server/content/blog", "Does not touch: Pricing", "Cannot: Reopen issues", "unslop: Verify every claim.", "Every factual claim is verified.", "Declared only.", "Writer (Worker)"]) {
    expect(dialog.textContent).toContain(text);
  }
});
