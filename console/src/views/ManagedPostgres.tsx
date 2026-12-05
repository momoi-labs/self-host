import { useCallback, useEffect, useRef, useState } from "react";
import { useToast } from "../components/Toasts.js";
import { useQuery } from "@tanstack/react-query";
import { Alert, AlertContent, AlertDescription, AlertTitle, AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle, Button, Card, Checkbox, FormField, Label, Lifecycle, PageHeader, PageHeaderTitle, StatusBadge, Tabs, TabsContent, TabsList, TabsTrigger } from "@momoi-labs/kiso-react";

import { api, asReport, failureOf } from "../lib/api.js";
import { databaseImportsQuery, databaseQuery } from "../lib/queries.js";
import { importRoute } from "../lib/importUploads.js";
import { statusLabel } from "../lib/status.js";
import type { App, Metrics, Report } from "../lib/types.js";
import { Glance } from "../components/Glance.js";
import { seriesFor } from "../lib/useMetrics.js";
import { useEvents } from "../lib/useEvents.js";
import { Failure } from "../components/Failure.js";
import { Icon } from "../components/Icon.js";
import { AppLogPane } from "../components/LogPane.js";

import { DatabaseBackups } from "../components/DatabaseBackups.js";
import { DatabaseConnections } from "../components/DatabaseConnections.js";
import { DatabaseImports } from "../components/DatabaseImports.js";
import { DatabaseOperation } from "../components/DatabaseOperation.js";
import { DatabaseSummary } from "../components/DatabaseSummary.js";

export function ManagedPostgres({ app, apps, metrics, reload, onRemoved, onOpenApp }: { app: App; apps: App[]; metrics: Metrics | null; reload: () => Promise<App[]>; onRemoved: () => void; onOpenApp: (id: string) => void }) {
  const notify = useToast();
  const [removalTask, setRemovalTask] = useState<string | null>(null);
  const detail = useQuery({ ...databaseQuery(app.id), refetchInterval: removalTask ? false : 3000 });
  const imports = useQuery({ ...databaseImportsQuery(app.id), refetchInterval: removalTask ? false : 3000 });
  const refetchImports = useCallback(() => { void imports.refetch(); }, [imports.refetch]);
  const database = detail.data ?? null;
  const gone = (detail.error as { status?: number } | null)?.status === 404;
  const loadFailure = detail.error && !gone ? asReport(detail.error) : null;
  const { refetch: load } = detail;
  const [failure, setFailure] = useState<Report | null>(null);
  const [tab, setTab] = useState(app.status === "pending" ? "last-operation" : "summary");
  const [busy, setBusy] = useState(false);
  const [connectionOperation, setConnectionOperation] = useState<{ id: string; previousTask: string | null } | null>(null);
  const [operationLabel, setOperationLabel] = useState(app.status === "pending" ? "Provisioning" : "Operation");
  const [taskId, setTaskId] = useState<string | null>(null);
  const handledTasks = useRef(new Set<string>());
  const [removing, setRemoving] = useState(false);
  const [confirmName, setConfirmName] = useState("");
  const [deleteData, setDeleteData] = useState(false);
  const { events, error: eventsError, reload: reloadEvents } = useEvents();
  const acceptedTask = taskId ? events.find((event) => event.id === taskId) ?? null : events.find((event) => event.subject.id === app.id && event.progress) ?? events.find((event) => event.subject.id === app.id) ?? null;
  const connectionTaskId = database?.connections.find((connection) => connection.id === connectionOperation?.id)?.task_id;
  const currentTask = acceptedTask?.status === "completed" && connectionTaskId && connectionTaskId !== connectionOperation?.previousTask ? events.find((event) => event.id === connectionTaskId) ?? acceptedTask : acceptedTask;
  const taskBusy = Boolean(taskId && !acceptedTask) || currentTask?.status === "pending" || currentTask?.status === "running";
  const phase = currentTask?.progress?.stages.find((stage) => stage.status === "running")?.label ?? (currentTask !== acceptedTask ? "Applying variable" : operationLabel);

  const left = useRef(false);
  const leave = useCallback(() => { if (left.current) return; left.current = true; onRemoved(); void reload(); }, [onRemoved, reload]);
  useEffect(() => { if (gone) leave(); }, [gone, leave]);

  useEffect(() => { if (!taskId || !currentTask || taskBusy || handledTasks.current.has(currentTask.id)) return; handledTasks.current.add(currentTask.id); if (currentTask.id === removalTask) { if (currentTask.status === "completed") { leave(); return; } setRemovalTask(null); } void load(); void reload().then((next) => { if (!next.some((candidate) => candidate.id === app.id)) onRemoved(); }); }, [currentTask, taskId, taskBusy, removalTask, app.id, load, reload, onRemoved, leave]);

  async function operation(path: string, method: string, body?: object | File): Promise<string | false> {
    if (busy || taskBusy) return false;
    setBusy(true); setFailure(null);
    try {
      const response = await api(path, { method, body: body instanceof File ? body : body ? JSON.stringify(body) : undefined, headers: body instanceof File ? { "Content-Type": "application/octet-stream" } : undefined });
      if (!response.ok) throw await failureOf(response);
      const accepted = await response.json() as { task_id: string; connection_id?: string };
      const connectionId = accepted.connection_id ?? (method === "DELETE" ? path.split("/connections/")[1] : undefined);
      setConnectionOperation(connectionId ? { id: connectionId, previousTask: database?.connections.find((connection) => connection.id === connectionId)?.task_id ?? null } : null);
      setOperationLabel(path.endsWith("/import") ? "Importing" : path.includes("/connections") ? method === "DELETE" ? "Disconnecting" : "Connecting" : path.endsWith("/stop") ? "Stopping" : path.endsWith("/start") ? "Starting" : path.endsWith("/restart") ? "Restarting" : path.endsWith("/redeploy") ? "Recreating" : "Removing");
      // An import's steps show on the Imports tab, next to the list it joins.
      setTaskId(accepted.task_id); setTab("last-operation"); reloadEvents();
      if (method === "DELETE" && path === `/databases/${app.id}`) { setRemovalTask(accepted.task_id); return accepted.task_id; }
      await load(); await reload();
      return accepted.task_id;
    } catch (error) { setFailure(asReport(error)); return false; }
    finally { setBusy(false); }
  }

  const samples = seriesFor(metrics, app.id);
  const active = database?.connections.filter((connection) => connection.status !== "revoked") ?? [];
  const ready = active.filter((connection) => connection.status === "ready");

  return <>
    <div className="between">
      <PageHeader><PageHeaderTitle>{app.name}</PageHeaderTitle>{samples ? <Glance samples={samples} /> : null}</PageHeader>
      <Lifecycle status={<><StatusBadge tone={app.status === "running" ? "success" : app.status === "failed" ? "danger" : "neutral"}>{statusLabel(app.status)}</StatusBadge>{app.status === "running" ? <StatusBadge tone={database?.readiness === "healthy" ? "success" : database?.readiness === "unhealthy" ? "danger" : "neutral"}>{database?.readiness === "healthy" ? "Ready" : database ? statusLabel(database.readiness) : "Checking"}</StatusBadge> : null}{taskBusy ? <StatusBadge tone="success" pulse>{phase}</StatusBadge> : null}</>}
        actions={taskBusy ? undefined : <>{app.status !== "running" ? <Button size="sm" disabled={busy || taskBusy} onClick={() => void operation(`/apps/id/${app.id}/start`, "POST")}>Start</Button> : <Button size="sm" disabled={busy || taskBusy} onClick={() => void operation(`/apps/id/${app.id}/stop`, "POST")}>Stop</Button>}<Button size="sm" disabled={busy || taskBusy} onClick={() => void operation(`/apps/id/${app.id}/restart`, "POST", { pull: false })}>Restart</Button><Button size="sm" disabled={busy || taskBusy} onClick={() => void operation(`/databases/${app.id}/redeploy`, "POST")}>Recreate</Button></>}
        destructive={<Button size="sm" variant="ghost" className="btn-danger-ghost" disabled={busy || taskBusy} onClick={() => { setConfirmName(""); setDeleteData(false); setRemoving(true); }}>Remove</Button>} />
    </div>
    {failure ? <Failure failure={failure} /> : null}
    {loadFailure ? <Failure failure={loadFailure} /> : null}
    {database?.image_outdated && !taskBusy && app.status === "running" ? <Alert variant="info">
      <Icon name="info" size="md" />
      <AlertContent>
        <AlertTitle>A newer PostgreSQL image is available</AlertTitle>
        <AlertDescription>Update recreates the server on the new image. Its data stays in the volume.</AlertDescription>
      </AlertContent>
      <div className="alert-actions"><Button size="sm" disabled={busy} onClick={() => void operation(`/databases/${app.id}/redeploy`, "POST")}>Update</Button></div>
    </Alert> : null}
    {app.last_error ? <Failure failure={app.last_error} incident={app.status === "running" ? "Last operation failed" : "Database is down"} blocking={app.status !== "running"} /> : null}
    <Card className="detail-tabs"><Tabs sections data-shadow-style="none" value={tab} onValueChange={setTab}>
      <TabsList aria-label="Database details"><TabsTrigger value="summary">Summary</TabsTrigger><TabsTrigger value="connections">Connections</TabsTrigger><TabsTrigger value="imports">Imports</TabsTrigger><TabsTrigger value="backups">Backups</TabsTrigger><TabsTrigger value="last-operation">Last operation</TabsTrigger><TabsTrigger value="logs">Logs</TabsTrigger></TabsList>
      <TabsContent value="summary"><DatabaseSummary app={app} apps={apps} database={database} onOpenApp={onOpenApp} onOpenConnections={() => setTab("connections")} /></TabsContent>
      <TabsContent value="connections">
        <DatabaseConnections app={app} apps={apps} connections={active} loading={database === null} busy={busy || taskBusy} failure={failure} onOperation={async (path, method, body) => Boolean(await operation(path, method, body))} />
      </TabsContent>
      <TabsContent value="imports">
        {/* An import only waits its turn behind other database work, so a running Task does not hold the form back. */}
        <DatabaseImports databaseId={app.id} apps={apps} onOpenConnections={() => setTab("connections")} connections={ready} imports={imports.data ?? []} loading={imports.isPending && !imports.error} failure={imports.error ? asReport(imports.error) : null} busy={busy}
          onImported={refetchImports}
          onImport={async (target, path, format, allOrNothing) => {
            try {
              const response = await api(`${importRoute(app.id, target)}/import-path`, { method: "POST", body: JSON.stringify({ path, format, all_or_nothing: allOrNothing }) });
              if (!response.ok) throw await failureOf(response);
              const accepted = await response.json() as { task_id: string };
              await imports.refetch();
              return { taskId: accepted.task_id };
            } catch (error) { return { failure: asReport(error) }; }
          }} />
      </TabsContent>
      <TabsContent value="backups"><DatabaseBackups databaseId={app.id} databaseName={app.name}
          onRestoring={(id, name) => { notify("success", `Creating ${name} from the backups of ${app.name}`); void reload().then(() => onOpenApp(id)); }}
          onStarted={(id, title) => { setOperationLabel(title); setTaskId(id); reloadEvents(); }}
          onOpenOperation={() => setTab("last-operation")} /></TabsContent>
      <TabsContent value="last-operation" className="detail-pane"><DatabaseOperation event={acceptedTask} child={currentTask !== acceptedTask ? currentTask : null} error={eventsError} /></TabsContent>
      <TabsContent value="logs" className="detail-logs"><div className="detail-log-pane"><AppLogPane id={app.id} /></div></TabsContent>
    </Tabs></Card>
    <AlertDialog open={removing} onOpenChange={setRemoving}><AlertDialogContent><AlertDialogHeader><AlertDialogTitle>Remove database</AlertDialogTitle></AlertDialogHeader><div className="dialog-body stack"><AlertDialogDescription>{active.length ? "Disconnect all consumers before removing this database." : "The container will be removed. Keep its data unless you explicitly choose deletion below."}</AlertDialogDescription><FormField id="confirm-database-name" label={<>Type <span className="mono">{app.name}</span> to confirm</>} className="mono" autoCapitalize="none" autoCorrect="off" spellCheck={false} autoComplete="off" value={confirmName} onChange={(event) => setConfirmName(event.target.value)} /><div className="check"><Checkbox id="delete-database-data" checked={deleteData} onCheckedChange={(checked) => setDeleteData(checked === true)} /><Label htmlFor="delete-database-data">Permanently delete the stored database data</Label></div></div><AlertDialogFooter><AlertDialogCancel>Cancel</AlertDialogCancel><AlertDialogAction className="btn-danger" disabled={active.length > 0 || !sameName(confirmName, app.name) || busy} onClick={() => { setRemoving(false); void operation(`/databases/${app.id}`, "DELETE", { confirm_name: confirmName, delete_data: deleteData }); }}>Remove database</AlertDialogAction></AlertDialogFooter></AlertDialogContent></AlertDialog>
  </>;
}

function asciiLower(text: string) {
  return text.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

function sameName(typed: string, name: string) {
  return asciiLower(typed.trim()) === asciiLower(name);
}
