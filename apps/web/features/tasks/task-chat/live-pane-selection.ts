import type { TaskActivitySession } from "../../../contracts/generated/TaskActivitySession.js";
import type { TaskActivityTurn } from "../../../contracts/generated/TaskActivityTurn.js";

/** A turn currently running in a session (prompted and without a recorded result). */
export function isWorkingTaskTurn(turn: TaskActivityTurn): boolean {
  return turn.status === "prompted" && !turn.result;
}

/** A turn that is either actively working or queued to run, without a recorded result. */
export function isPendingTaskTurn(turn: TaskActivityTurn): boolean {
  return isWorkingTaskTurn(turn) || (turn.status === "pending_prompt" && !turn.result);
}

/**
 * Selects the default visible session tab for LivePaneDock.
 *
 * Turns arrive oldest-first from the server; inputs are never mutated.
 * Priority:
 * 1. Newest working turn on a visible non-root session (Worker or Advisor).
 * 2. Newest working turn on any visible session (including Coordinator).
 * 3. Visible session of the newest turn in `turns`.
 * 4. Latest current non-advisor worker -> latest current worker/advisor -> latest current session -> last visible session.
 */
export function defaultLivePaneSession(
  sessions: readonly TaskActivitySession[],
  turns: readonly TaskActivityTurn[],
): TaskActivitySession | undefined {
  if (!sessions.length) return undefined;
  const byId = new Map(sessions.map(session => [session.id, session]));
  let workingRoot: TaskActivitySession | undefined;
  let latest: TaskActivitySession | undefined;

  for (let index = turns.length - 1; index >= 0; index -= 1) {
    const turn = turns[index];
    if (!turn) continue;
    const session = byId.get(turn.sessionId);
    if (!session) continue;
    latest ??= session;
    if (isWorkingTaskTurn(turn)) {
      if (session.kind !== "root") return session;
      workingRoot ??= session;
    }
  }

  return workingRoot
    ?? latest
    ?? sessions.findLast(session => session.current && session.kind === "worker" && !session.advisorRole)
    ?? sessions.findLast(session => session.current && session.kind === "worker")
    ?? sessions.findLast(session => session.current)
    ?? sessions.at(-1);
}
