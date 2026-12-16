import type { ReactElement } from "react";
import { Badge } from "../../components/ui/badge.js";

export function RatingBadge({ rating }: { rating: number | null | undefined }): ReactElement | null {
  if (rating == null) return null;
  return <Badge variant="secondary" className="tabular-nums shrink-0">{rating}/10</Badge>;
}
