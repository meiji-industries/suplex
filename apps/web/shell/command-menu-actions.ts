import { useEffect, useSyncExternalStore } from "react";
import type { LucideIcon } from "lucide-react";

/** An action that the open view adds to the command menu, such as Archive move on a move page. */
export type CommandMenuAction = { id: string; label: string; icon: LucideIcon; run: () => void };

const registered = new Map<symbol, readonly CommandMenuAction[]>();
const listeners = new Set<() => void>();
let snapshot: readonly CommandMenuAction[] = [];

function publish(): void {
  snapshot = Array.from(registered.values()).flat();
  for (const listener of listeners) listener();
}

/** Adds `actions` to the command menu while the calling view is mounted. Pass a stable array, for example from `useMemo`. */
export function useCommandMenuActions(actions: readonly CommandMenuAction[]): void {
  useEffect(() => {
    if (!actions.length) return;
    const token = Symbol("command-menu-actions");
    registered.set(token, actions);
    publish();
    return () => { registered.delete(token); publish(); };
  }, [actions]);
}

/** The actions that the mounted views added, in the order they added them. */
export function useRegisteredCommandMenuActions(): readonly CommandMenuAction[] {
  return useSyncExternalStore(
    listener => { listeners.add(listener); return () => { listeners.delete(listener); }; },
    () => snapshot,
    () => snapshot,
  );
}
