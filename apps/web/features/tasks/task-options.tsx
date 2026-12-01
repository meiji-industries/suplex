import { Ellipsis, Link } from "lucide-react";
import type { Task } from "../../contracts/tasks.js";
import { taskActionDescriptors, taskOptionActions } from "./lib/task-actions.js";
import { useTaskActions } from "./task-action-host.js";
import { Button } from "../../components/ui/button.js";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "../../components/ui/dropdown-menu.js";

export { canSendToBacklog } from "./lib/task-actions.js";

export function TaskOptions({ task, onChange, onError }: { task: Task; onChange: (task: Task) => void; onError: (error: string) => void }) {
  const actions = useTaskActions({ task, onChange, onError });
  const items = taskOptionActions(task).filter(id => id !== "copy-url").map(id => taskActionDescriptors[id]);
  return <><Button type="button" size="icon" variant="outline" aria-label="Copy task URL" title="Copy task URL" onClick={() => actions.run("copy-url")}><Link className="size-3.5" /></Button><DropdownMenu><DropdownMenuTrigger render={<Button size="icon" variant="outline" aria-label="Task options" />}><Ellipsis className="size-3.5" /></DropdownMenuTrigger><DropdownMenuContent align="end" className="w-max">
    {items.map(({ id, label, icon: Icon }) => <DropdownMenuItem key={id} disabled={actions.busy} onClick={() => actions.run(id)}><Icon />{label}</DropdownMenuItem>)}
  </DropdownMenuContent></DropdownMenu>
    {actions.dialogs}</>;
}
