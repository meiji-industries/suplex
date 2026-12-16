import type { ReactElement } from "react";
import { TriangleAlert } from "lucide-react";
import type { PullRequestReference } from "../../contracts/generated/PullRequestReference.js";
import { Badge } from "../../components/ui/badge.js";

export function pullRequestHasMergeConflicts(
  pullRequest: Pick<PullRequestReference, "state" | "hasMergeConflicts"> | null | undefined,
): boolean {
  return pullRequest?.state === "open" && Boolean(pullRequest.hasMergeConflicts);
}

export function MergeConflictBadge({
  pullRequest,
  hasConflicts,
}: {
  pullRequest?: Pick<PullRequestReference, "state" | "hasMergeConflicts"> | null | undefined;
  hasConflicts?: boolean | undefined;
}): ReactElement | null {
  const conflicting = hasConflicts ?? pullRequestHasMergeConflicts(pullRequest);
  if (!conflicting) return null;
  return <Badge variant="amber" data-merge-conflicts aria-label="Merge conflicts" title="Merge conflicts"><TriangleAlert aria-hidden="true" />Merge conflicts</Badge>;
}
