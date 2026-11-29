import { skipToken, useQuery, useQueryClient, type UseQueryResult } from "@tanstack/react-query";

import type { MoveResponse } from "../../../contracts/generated/MoveResponse.js";
import type { MoveRunResponse } from "../../../contracts/generated/MoveRunResponse.js";
import type { MoveRunner } from "../../../contracts/generated/MoveRunner.js";
import { useOptionalCompanyContext } from "../../../shell/company-context.js";
import { syncedPolling, useSyncLive } from "../../../shell/sync.js";
import { archiveMoveRun, endMoveRun, listMoveRuns, listMoves } from "./move-api.js";

/** Prompts and scripts run in a terminal. Pull request and task moves start tasks instead. */
export const runsInTerminal = (runner: MoveRunner): boolean => runner === "prompt" || runner === "script";

export const movesKey = (userId: string | undefined, companyId: string | undefined) => ["moves", userId, companyId] as const;

/**
 * Every move of the company with its last run. The sync socket pushes the list on each change, also for a change by an
 * agent. Without the socket, the list polls. A display observation: never gate a command on it.
 */
export function useMoves(companyId: string | undefined): UseQueryResult<MoveResponse[]> {
  const user = useOptionalCompanyContext()?.user;
  return useQuery({
    queryKey: movesKey(user?.id, companyId),
    queryFn: companyId ? ({ signal }) => listMoves(companyId, signal) : skipToken,
    ...syncedPolling(useSyncLive()),
  });
}

/** Each move's latest terminal run. Other runners show through the tasks they start. */
export function useShellRuns(companyId: string | undefined): Array<{ move: MoveResponse; run: MoveRunResponse }> {
  const moves = useMoves(companyId);
  return (moves.data ?? []).flatMap(move => move.lastRun && runsInTerminal(move.lastRun.runner) ? [{ move, run: move.lastRun }] : []);
}

export const moveRunsKey = (userId: string | undefined, moveId: string | undefined) => ["move-runs", userId, moveId] as const;

/**
 * The run history of one move. The socket does not push it: it polls, and reads again at once when the move's last run
 * changes its id, `live`, or `status`, so a run that an agent starts or ends shows without a reload. An earlier run that is still live polls too.
 */
export function useMoveRuns(move: MoveResponse | undefined): UseQueryResult<MoveRunResponse[]> {
  const user = useOptionalCompanyContext()?.user;
  const timing = syncedPolling(useSyncLive());
  const moveId = move?.id;
  const lastRun = move?.lastRun;
  return useQuery({
    queryKey: [...moveRunsKey(user?.id, moveId), lastRun?.id ?? null, lastRun?.live ?? null, lastRun?.status ?? null],
    queryFn: moveId ? ({ signal }) => listMoveRuns(moveId, signal) : skipToken,
    placeholderData: (previous, previousQuery) => previousQuery?.queryKey[2] === moveId ? previous : undefined,
    ...timing,
    // The push reports only the last run. Another live run ends without a push.
    refetchInterval: query => query.state.data?.some(run => run.live && run.id !== lastRun?.id) ? 3000 : timing.refetchInterval,
  });
}

/** Stop ends a live run's terminal. Archive hides the run and ends a live terminal too. Both refresh every list of moves. */
export function useRunActions(): { stop: (runId: string) => Promise<void>; archive: (runId: string) => Promise<void> } {
  const queries = useQueryClient();
  const then = (operation: (runId: string) => Promise<void>) => async (runId: string): Promise<void> => {
    await operation(runId);
    await Promise.all([queries.invalidateQueries({ queryKey: ["moves"] }), queries.invalidateQueries({ queryKey: ["move-runs"] })]);
  };
  return { stop: then(endMoveRun), archive: then(archiveMoveRun) };
}
