import { Fragment, useState, type KeyboardEvent, type ReactNode } from "react";
import { useQueries, useQuery } from "@tanstack/react-query";
import {
  Badge, Button, Card, CardContent, Diagram, DiagramColumn, DiagramEdge, DiagramNode, GridPane, KV, KVKey, KVValue, PaneGrid, Search, StatusBadge,
  Table, TableFrame, TableBody, TableCell, TableHead, TableHeader, TableRow,
  type DiagramKind, type DiagramStatus,
} from "@momoi-labs/kiso-react";
import { Layers, SquareTerminal, type LucideIcon } from "lucide-react";
import { join } from "shlex";

import { api, failureOf, readJson } from "../lib/api.js";
import { formatBytes } from "../lib/format.js";
import { databaseQuery } from "../lib/queries.js";
import { kindIcon, redirectFrom, redirectTo, routesOf, targetOf } from "../lib/routes.js";
import { statusLabel } from "../lib/status.js";
import { waitForTask } from "../lib/tasks.js";
import type { App, GitInspection, Inspection } from "../lib/types.js";
import { useNativeCapabilities } from "../lib/useNativeCapabilities.js";
import { useStoredLayout } from "../lib/useStoredLayout.js";
import { fetchEvents } from "../lib/useEvents.js";
import { addressesOf, canGrant, consumersOf, providersOf } from "../lib/privateAccess.js";
import { copyText } from "../lib/clipboard.js";
import { definitionOf, describeDefinition } from "./DefinitionPicker.js";
import { Fact, GroupCard, type GroupSection } from "./GroupCard.js";
import { Icon } from "./Icon.js";
import { ProcessCard } from "./ProcessCard.js";
import { RedirectDialog, type RedirectEditor } from "./RedirectDialog.js";
import { RouteDialog, type RouteEditor } from "./RouteDialog.js";
import { useToast } from "./Toasts.js";

/** How the diagram draws an Application: the kind kiso has for it, or an icon of its own. */
export function nodeOf(app: App): { kind: DiagramKind; icon?: LucideIcon; label: string } {
  const definition = definitionOf(app);
  const label = describeDefinition(definition).label;
  if (definition === "git") return { kind: "repository", label };
  if (definition === "compose") return { kind: "service", icon: Layers, label };
  if (definition === "native") return { kind: "service", icon: SquareTerminal, label };
  return { kind: "image", label };
}

/** A workload that is not up draws its node as stopped or failed. */
export function statusOf(status: string): DiagramStatus | undefined {
  return status === "stopped" ? "stopped" : status === "failed" ? "failed" : undefined;
}

/** Props that make a diagram node open something, by pointer or keyboard. */
export function opens(open: () => void) {
  return {
    role: "button" as const,
    tabIndex: 0,
    className: "card-interactive",
    onClick: open,
    onKeyDown: (event: KeyboardEvent<HTMLDivElement>) => {
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      open();
    },
  };
}

/** What the definition names: the command, the repository or the image. */
function sourceOf(app: App): string {
  if (app.runtime?.kind === "native") return app.runtime.worker?.config ?? join(app.runtime.command);
  return app.git?.repository ?? app.image;
}

/** One container (or the native process) of an Application, as the diagram draws it. */
/** `command` is what the definition runs; none means the image's own. A native process has no image. */
type Container = { name: string; image?: string; command?: string; state?: string; port?: string };

/**
 * The Application's containers: the services Docker reports, with the image
 * and ports the definition names, and the one requests reach marked by its
 * port. Before anything runs, the definition alone names them.
 */
function containersOf(app: App, inspected: Inspection | undefined): Container[] {
  if (app.runtime?.kind === "native") return [{ name: app.runtime.worker ? "worker" : "process", command: sourceOf(app), state: app.status, port: targetOf(app) }];
  const defined = new Map((inspected?.services ?? []).map((service) => [service.name, service]));
  const names = app.services?.length ? app.services.map((service) => service.service) : [...defined.keys()];
  if (names.length === 0) names.push(app.web_service ?? app.name);
  const receiving = app.web_service ?? (names.length === 1 ? names[0] : undefined);
  return [...new Set(names)].map((name) => {
    const service = defined.get(name);
    const declared = service?.ports.map((port) => `:${port.container}`).join(" ") || undefined;
    // An image the Host built is named after its source, so the source says more.
    const image = service?.image && !/^(sf-|self-host-dev-|sha256:)/.test(service.image) ? service.image : sourceOf(app);
    return {
      name,
      image,
      command: service?.command ?? (name === receiving ? app.development?.command : undefined),
      state: app.services?.find((one) => one.service === name)?.state,
      port: name === receiving ? `:${app.development?.web_port ?? app.web_port ?? 80}` : declared,
    };
  });
}


/**
 * An Application's Summary as a working view: what reaches it and what it
 * uses drawn at the top, then panes the Operator can move and resize, each
 * with the way to change what it shows.
 */
export function AppSummary({ app, apps, dnsSuffix, busy, reload, onOpenConfiguration, onOpenApp, onRebuild, onUpdate }: {
  app: App;
  apps: App[];
  dnsSuffix: string;
  /** Reads the Applications again once a route is added from the diagram. */
  reload: () => Promise<unknown>;
  /** An operation is running, so nothing new starts from here. */
  busy: boolean;
  onOpenConfiguration: () => void;
  onOpenApp: (id: string) => void;
  onRebuild: () => void;
  /** Opens the same check and build as the Update action. */
  onUpdate: () => void;
}) {
  const { capabilities } = useNativeCapabilities();
  const native = app.runtime?.kind === "native" ? app.runtime : null;
  const [layout, saveLayout] = useStoredLayout(native ? "summary:native" : "summary:container");
  const routes = routesOf(app);
  const [editor, setEditor] = useState<RouteEditor | null>(null);
  // Every way in: the hostnames, the paths and the redirects, each added from the route dialog set for it.
  // Where the app listens is said once, on its own node; a row names a target only when it is another one.
  // An Application has one Hostname, so it is a fact of the card, not a list to filter.
  const domainSections: GroupSection[] = [
    {
      key: "aliases", title: "Aliases", icon: kindIcon.alias, onAdd: () => setEditor({ app, action: "forward" }),
      lines: routes.filter((route) => route.kind === "alias").map((route) => ({ key: route.key, label: `${route.hostname}/` })),
    },
    {
      key: "paths", title: "Paths", icon: kindIcon.path, onAdd: () => setEditor({ app, action: "forward" }),
      lines: routes.filter((route) => route.kind === "path").map((route) => ({
        key: route.key, label: `${route.hostname}${route.path}`,
        to: route.target ? `→ ${route.target}${route.stripPrefix ? "" : route.path}` : route.stripPrefix ? undefined : `→ ${route.path}`,
      })),
    },
    {
      key: "redirects", title: "Redirects", icon: kindIcon.redirect, onAdd: () => setEditor({ app, action: "redirect" }),
      lines: (app.redirects ?? []).map((rule, index) => ({
        key: `redirect:${index}`, label: redirectFrom(rule), to: `↪ ${redirectTo(rule)} (${rule.permanent ? "301" : "302"})`,
      })),
    },
  ];
  const [patternEditor, setPatternEditor] = useState<RedirectEditor | null>(null);
  const notify = useToast();
  const node = nodeOf(app);
  // The definition names each service's image and ports; Docker only knows what runs.
  const inspected = useQuery({
    queryKey: ["compose-inspect", app.id, app.compose ?? ""],
    enabled: !!app.compose,
    staleTime: Infinity,
    queryFn: async ({ signal }) => {
      const response = await api("/compose/inspect", { method: "POST", body: JSON.stringify({ compose: app.compose }), signal });
      return response.ok ? (await response.json()) as Inspection : undefined;
    },
  }).data;
  const containers = containersOf(app, inspected);
  const main = containers.find((container) => container.name === app.web_service) ?? containers[0];
  // The commit the saved ref points at now, read from the remote the way Update does; a pinned commit has nothing to follow.
  const deployed = app.git_build?.revision;
  const latest = useQuery({
    queryKey: ["git-latest", app.id, app.git?.repository, app.git?.git_ref],
    enabled: !!app.git && !!deployed && !app.git.revision,
    staleTime: 5 * 60_000,
    refetchOnWindowFocus: false,
    retry: false,
    queryFn: async ({ signal }) => {
      const response = await api("/source/inspect", { method: "POST", signal, body: JSON.stringify({ git: { ...app.git, revision: null } }) });
      if (!response.ok) throw await failureOf(response);
      return (await response.json() as GitInspection).revision;
    },
  });
  const freshness = app.git?.revision ? "Pinned"
    : latest.isPending ? "Checking"
      : latest.isError ? "Not checked"
        : latest.data === deployed ? "Up to date" : "Update available";
  const rest = containers.filter((container) => container !== main);

  // A database's connections are the only record of who uses it.
  const databases = apps.filter((one) => one.managed_postgres);
  const details = useQueries({
    queries: databases.map((database) => ({ ...databaseQuery(database.id), refetchInterval: 15_000 })),
  });
  const connected = databases.flatMap((database, index) =>
    (details[index]?.data?.connections ?? [])
      .filter((connection) => connection.consumer_application_id === app.id && connection.status !== "revoked")
      .map((connection) => ({ database, variable: connection.variable })));
  const edit = <Button size="sm" variant="ghost" onClick={onOpenConfiguration}>Edit</Button>;

  return (
    <div className="panel-stack">
      <Diagram className="app-diagram" borderStyle="solid" shadowStyle="auto" cornerStyle="rounded" cornerSize="small" cornerMarks="none" background="crosses" strength="quiet" crossings="none" labels="auto" edges="orthogonal" arrow="stealth" label={`${app.name}: the domains that reach it and the databases it uses`}>
        {routes.length ? (
          // One node, so the line leaves from the middle of it: the Hostname leads and is always
          // shown, and aliases, paths and redirects fold under it.
          <DiagramColumn>
            <DiagramNode id="domains" title="" className="group-node">
              <span className="group-lead diagram-node-title"><Icon name={kindIcon.hostname} />{app.hostname}</span>
              {domainSections.some((section) => section.lines.length) ? <GroupCard title="Other routes" sections={domainSections} /> : null}
            </DiagramNode>
          </DiagramColumn>
        ) : null}
        {/* The container that receives requests is the node the arrow reaches; the rest hang under it as one card. */}
        <DiagramColumn className="card-stack">
          <DiagramNode id="receiver" className="facts-node" kind={node.kind} icon={node.icon} label={app.name} title={main.name} accent
            status={statusOf(app.status === "failed" || !main.state || main.state === "running" ? app.status : "stopped")}>
            <span className="group-section is-flat">
              {app.git ? <>
                <Fact icon="branch" label="Repository" value={app.git.repository} />
                <Fact icon="tag" label="Ref" value={app.git.revision ? undefined : app.git.git_ref} empty="Pinned commit" />
                <Fact icon="file-code" label={native?.worker ? "Worker config" : native ? "Context" : "Built from"} value={native ? native.worker?.config ?? app.git.context : app.git.compose_path || app.git.dockerfile} />
                <Fact icon="commit" label="Commit" value={app.git_build?.revision ? <>
                  {app.git_build.revision.slice(0, 12)}{" "}
                  {/* A ref that moved on is something to act on, not a state of the container, so it warns. */}
                  {freshness === "Update available"
                    ? <button type="button" className="badge-button" disabled={busy} onClick={onUpdate} title="Review and build the newer commit"><Badge variant="warning">{freshness}</Badge></button>
                    : <StatusBadge tone={freshness === "Up to date" ? "success" : "neutral"}>{freshness}</StatusBadge>}
                </> : undefined} empty="Not built yet" />
              </> : main.image ? <Fact icon="box" label="Image" value={main.image} /> : null}
              {main.port ? <Fact icon="plug" label="Port" value={main.port} /> : null}
              {native ? <Fact icon="user" label="Account" value={native.account} /> : null}
              {native && (native.replicas ?? 1) > 1 ? <Fact icon="layers" label="Replicas" value={String(native.replicas)} /> : null}
            </span>
          </DiagramNode>
          {/* What runs right now replaces the command the definition names. */}
          <ProcessCard id={app.id} native={!!native} />
          {rest.length ? (
            <DiagramNode id="containers" title="" className="group-node card-rest">
              <GroupCard title={native ? "Other processes" : "Other containers"} sections={[{
                key: "containers", title: "Containers", icon: "box", flat: true,
                lines: rest.map((container) => ({
                  key: container.name, label: container.name,
                  to: [container.image, container.port, container.state && container.state !== "running" ? container.state : ""].filter(Boolean).join(" "),
                })),
              }]} />
            </DiagramNode>
          ) : null}
        </DiagramColumn>
        {/* Databases show only once the Application is connected to one. */}
        {connected.length ? (
          <DiagramColumn>
            <DiagramNode id="databases" title="" className="group-node">
              <GroupCard title="Databases" sections={[{
                key: "postgres", title: "PostgreSQL", icon: "database", addHref: "/console/#databases",
                lines: connected.map(({ database, variable }) => ({
                  key: database.id, label: database.name, env: variable,
                  to: database.status === "running" ? undefined : database.status,
                  hint: `${app.name} reads ${database.name}'s connection URL from the environment variable ${variable}.`,
                  onOpen: () => onOpenApp(database.id),
                })),
              }]} />
            </DiagramNode>
          </DiagramColumn>
        ) : null}
        {routes.length ? <DiagramEdge from="domains" to="receiver" /> : null}
        {connected.length ? <DiagramEdge from="receiver" to="databases" /> : null}
      </Diagram>

      <PaneGrid aria-label={`${app.name} summary`} defaultLayout={layout} onLayoutChange={saveLayout}>
        {native ? (
          <GridPane id="start-command" title={native.worker ? "Worker or static site" : "Start command"} size={12} frame="none" actions={<>
            {app.git_build ? <Button size="sm" variant="ghost" disabled={busy} onClick={onRebuild}>Rebuild</Button> : null}
            <Button size="sm" variant="ghost" onClick={() => void navigator.clipboard?.writeText(sourceOf(app))}>Copy</Button>
            {edit}
          </>}>
            <Card><CardContent>
              <pre><code>{sourceOf(app)}</code></pre>
              <p className="muted t-label">Runs as <code>{native.account}</code> in {native.working_dir || (app.git ? "the repository context" : "the Application home")}{(native.replicas ?? 1) > 1 ? ` across ${native.replicas} parallel slots` : ""}</p>
              {capabilities?.resource_limits ? <p className="muted t-label">{limitsOf(native.limits)}</p> : null}
            </CardContent></Card>
          </GridPane>
        ) : (
          <GridPane id="what-runs" title="What runs" size={6} frame="none" actions={<>
            {app.git_build ? <Button size="sm" variant="ghost" disabled={busy} onClick={onRebuild}>Rebuild</Button> : null}
            {edit}
          </>}>
            <Card><CardContent><WhatRuns app={app} /></CardContent></Card>
          </GridPane>
        )}
        {native && ((native.replicas ?? 1) > 1 || (app.services ?? []).some((s) => s.slot != null)) ? (
          <GridPane id="slots" title="Slots" size={12} newRow frame="none" actions={edit}>
            <NativeSlots app={app} busy={busy} reload={reload} />
          </GridPane>
        ) : null}
        {native ? (
          <SearchPane id="packages" size={6} newRow title="Packages" noun="packages" action={edit} columns={["Package", "Version", "Options"]}
            rows={(native.recipe?.dependencies ?? []).map((dependency) => {
              const options = [
                ...(dependency.allow_builds?.length ? [`allow_builds=${dependency.allow_builds.join(",")}`] : []),
                ...Object.entries(dependency.options ?? {}).map(([name, values]) => `${name}=${values.join(",")}`),
              ].join(" ");
              return {
                key: dependency.tool,
                cells: [
                  <span className="mono">{dependency.tool}</span>,
                  <span className="mono">{dependency.version}</span>,
                  options ? <span className="mono">{options}</span> : <span className="muted">None</span>,
                ],
              };
            })} />
        ) : null}
        <Variables id="variables" size={6} app={app} />
        {consumersOf(app).length || providersOf(app, apps).length ? (
          <GridPane id="private-access" title="Private access" size={12} newRow frame="none"
            actions={canGrant(app) ? edit : undefined}>
            <PrivateAccess app={app} apps={apps} onOpenApp={onOpenApp} />
          </GridPane>
        ) : null}
      </PaneGrid>

      {native && capabilities?.metrics === false && capabilities.resource_limits === false ? (
        <p className="muted t-label summary-footnote">
          <Icon name="info" /> This Host has no resource controls for native processes, so CPU and memory are not measured or limited.
        </p>
      ) : null}
      <RouteDialog editor={editor} apps={apps} dnsSuffix={dnsSuffix} onClose={() => setEditor(null)}
        onPattern={(one) => { setEditor(null); setPatternEditor({ app: one }); }}
        onSaved={(message) => {
          setEditor(null);
          void reload().then(() => notify("success", message));
        }} />
      <RedirectDialog editor={patternEditor} onClose={() => setPatternEditor(null)}
        onSaved={(message) => {
          setPatternEditor(null);
          void reload().then(() => notify("success", message));
        }} />
    </div>
  );
}

/**
 * Who reaches whom over private networks, and at which address. The address
 * is a service's container name, so it is known once that service has run.
 */
function PrivateAccess({ app, apps, onOpenApp }: { app: App; apps: App[]; onOpenApp: (id: string) => void }) {
  const notify = useToast();
  const byId = new Map(apps.map((one) => [one.id, one]));
  const own = addressesOf(app);
  const rows: { key: string; who: ReactNode; access: string; address?: string }[] = [
    ...consumersOf(app).map((id) => ({
      key: `in-${id}`,
      who: <AppLink app={byId.get(id)} id={id} onOpenApp={onOpenApp} />,
      access: own.length ? `Reaches ${own.map((one) => one.service).join(", ")}` : "Has access",
    })),
    ...own.filter(() => consumersOf(app).length).map((one) => ({
      key: `own-${one.service}`, who: <span className="mono">{one.service}</span>,
      access: "Address its Applications use", address: one.address,
    })),
    ...providersOf(app, apps).flatMap((provider) => {
      const addresses = addressesOf(provider);
      return addresses.length
        ? addresses.map((one) => ({
          key: `out-${provider.id}-${one.service}`,
          who: <><AppLink app={provider} id={provider.id} onOpenApp={onOpenApp} /> <span className="muted mono">{one.service}</span></>,
          access: "This Application can reach it", address: one.address,
        }))
        : [{ key: `out-${provider.id}`, who: <AppLink app={provider} id={provider.id} onOpenApp={onOpenApp} />,
          access: "This Application can reach it once it runs" }];
    }),
  ];
  return (
    <TableFrame>
      <div className="table-scroll">
        <Table aria-label="Private access">
          <TableHeader>
            <TableRow>
              <TableHead scope="col">Application or service</TableHead>
              <TableHead scope="col">Access</TableHead>
              <TableHead scope="col">Address</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((row) => (
              <TableRow key={row.key}>
                <TableCell>{row.who}</TableCell>
                <TableCell>{row.access}</TableCell>
                <TableCell>
                  {row.address ? (
                    <>
                      <code>{row.address}</code>{" "}
                      <Button size="sm" variant="ghost" aria-label={`Copy ${row.address}`}
                        onClick={() => void copyText(row.address ?? "").then((copied) => copied
                          ? notify("success", "Copied", { error: row.address ?? "", caused_by: [] })
                          : notify("neutral", "Could not copy", { error: `Select ${row.address} and copy it by hand.`, caused_by: [] }))}>Copy</Button>
                    </>
                  ) : <span className="muted">None</span>}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </TableFrame>
  );
}

function AppLink({ app, id, onOpenApp }: { app?: App; id: string; onOpenApp: (id: string) => void }) {
  // A grant can name an Application that was renamed or is gone; the id still says which.
  if (!app) return <span className="mono muted">{id}</span>;
  return <Button size="sm" variant="ghost" className="btn-link" onClick={() => onOpenApp(app.id)}>{app.name}</Button>;
}

function formatUptime(seconds: number | null | undefined): string {
  if (seconds == null) return "—";
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ${Math.floor((seconds % 3600) / 60)}m`;
  return `${Math.floor(seconds / 86400)}d ${Math.floor((seconds % 86400) / 3600)}h`;
}

function slotTone(state: string, health?: string | null): "success" | "danger" | "neutral" {
  if (state === "running" && health !== "unhealthy") return "success";
  if (state === "failed" || health === "unhealthy") return "danger";
  return "neutral";
}

function NativeSlots({ app, busy, reload }: { app: App; busy: boolean; reload: () => Promise<unknown> }) {
  const notify = useToast();
  const [acting, setActing] = useState<string | null>(null);
  const slots = app.services ?? [];

  async function act(slot: number, verb: "start" | "stop" | "restart") {
    const key = `${slot}:${verb}`;
    setActing(key);
    try {
      const response = await api(`/apps/id/${encodeURIComponent(app.id)}/${verb}?slot=${slot}`, { method: "POST" });
      if (!response.ok) {
        notify("danger", `Slot ${slot} ${verb} failed`, await failureOf(response));
        return;
      }
      const accepted = await response.json() as { task_id: string };
      const outcome = await waitForTask(accepted.task_id, { events: fetchEvents });
      await reload();
      if (outcome.status === "failed") notify("danger", `Slot ${slot} ${verb} failed`, outcome.error);
      else notify("success", `Slot ${slot} ${verb} done`);
    } catch {
      notify("danger", `Slot ${slot} ${verb} failed`);
    } finally {
      setActing(null);
    }
  }

  return (
    <TableFrame>
      <div className="table-scroll">
        <Table aria-label="Native slots">
          <TableHeader>
            <TableRow>
              <TableHead scope="col">Slot</TableHead>
              <TableHead scope="col">Status</TableHead>
              <TableHead scope="col">PID</TableHead>
              <TableHead scope="col">Uptime</TableHead>
              <TableHead scope="col">Actions</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {slots.map((entry, idx) => {
              const slotNum = entry.slot ?? idx + 1;
              const disabled = busy || acting !== null;
              return (
                <TableRow key={entry.service}>
                  <TableCell><span className="mono">{entry.service}</span></TableCell>
                  <TableCell>
                    <StatusBadge tone={slotTone(entry.state, entry.health)}>
                      {statusLabel(entry.state)}
                    </StatusBadge>
                  </TableCell>
                  <TableCell><span className="mono">{entry.pid ?? "—"}</span></TableCell>
                  <TableCell><span className="mono">{formatUptime(entry.uptime_seconds)}</span></TableCell>
                  <TableCell>
                    <div className="row">
                      {entry.state === "running" ? (
                        <>
                          <Button size="sm" variant="ghost" disabled={disabled} onClick={() => void act(slotNum, "restart")}>Restart</Button>
                          <Button size="sm" variant="ghost" disabled={disabled} onClick={() => void act(slotNum, "stop")}>Stop</Button>
                        </>
                      ) : (
                        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => void act(slotNum, "start")}>Start</Button>
                      )}
                    </div>
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </div>
    </TableFrame>
  );
}

/** A native process tree's limits in one line; a limit that is not set is not one. */
function limitsOf(limits: { cpu_percent?: number; memory_bytes?: number; max_tasks?: number } | undefined): string {
  const set = [
    limits?.cpu_percent ? `CPU ${limits.cpu_percent}%` : null,
    limits?.memory_bytes ? `Memory ${formatBytes(limits.memory_bytes)}` : null,
    limits?.max_tasks ? `${limits.max_tasks} tasks` : null,
  ].filter(Boolean);
  return set.length ? `Limits: ${set.join(" · ")}` : "No resource limits";
}

/** The facts a container definition names: its image, its repository and build, or its services. */
function WhatRuns({ app }: { app: App }) {
  const definition = definitionOf(app);
  if (app.git) {
    return (
      <KV>
        <KVKey>Repository</KVKey><KVValue>{app.git.repository}</KVValue>
        <KVKey>Branch or tag</KVKey><KVValue>{app.git.git_ref}</KVValue>
        <KVKey>Built from</KVKey><KVValue>{app.git.compose_path || app.git.dockerfile}</KVValue>
        {app.git_build ? <>
          <KVKey>Deployed commit</KVKey><KVValue>{app.git_build.revision}</KVValue>
          <KVKey>Build result</KVKey>
          <KVValue><StatusBadge tone={app.git_build.status === "completed" ? "success" : "neutral"}>{statusLabel(app.git_build.status)}</StatusBadge></KVValue>
          {Object.entries(app.git_build.images).map(([service, image]) => (
            <Fragment key={service}><KVKey>{service} image</KVKey><KVValue>{image}</KVValue></Fragment>
          ))}
        </> : null}
      </KV>
    );
  }
  if (definition === "compose") {
    const services = [...new Set((app.services ?? []).map((service) => service.service))];
    return (
      <KV>
        <KVKey>Services</KVKey>
        <KVValue>{services.length
          ? <ul className="stack-xs value-list">{services.map((service) => <li key={service}>{service}</li>)}</ul>
          : <span className="muted">None running</span>}</KVValue>
        {app.web_service ? <><KVKey>Web service</KVKey><KVValue>{app.web_service}</KVValue></> : null}
      </KV>
    );
  }
  return (
    <KV>
      <KVKey>Image</KVKey><KVValue>{app.image}</KVValue>
      {app.development ? <><KVKey>Start command</KVKey><KVValue>{app.development.command}</KVValue></> : null}
    </KV>
  );
}

/**
 * The Application's variables by name. Values stay hidden until the
 * Operator asks for them, and the columns keep their width either way.
 */
function Variables({ id, size, app }: { id: string; size: number; app: App }) {
  const notify = useToast();
  const names = useQuery({
    queryKey: ["apps", app.id, "variable-names"],
    queryFn: ({ signal }) => readJson<string[]>(`/apps/id/${encodeURIComponent(app.id)}/variable-names`, signal),
  });
  const [values, setValues] = useState<Map<string, string> | null>(null);
  const [revealing, setRevealing] = useState(false);
  const list = names.data ?? [];

  async function toggle() {
    if (values) { setValues(null); return; }
    setRevealing(true);
    try {
      const response = await api(`/apps/id/${encodeURIComponent(app.id)}/env`);
      if (!response.ok) { notify("danger", "Could not show the values", await failureOf(response)); return; }
      setValues(new Map(await response.json() as [string, string][]));
    } catch (cause) {
      notify("danger", "Could not show the values", (cause as Error).message);
    } finally {
      setRevealing(false);
    }
  }

  return (
    <SearchPane id={id} size={size} title="Variables" noun="variables" columns={["Name", "Value"]} className="variables-table"
      message={names.isPending ? "Loading variables…" : names.isError ? "Could not load the variable names." : undefined}
      action={
        <Button size="sm" variant="ghost" className="btn-icon" aria-pressed={values !== null} disabled={!list.length || revealing}
          aria-label={values ? "Hide values" : "Show values"} title={values ? "Hide values" : "Show values"}
          onClick={() => void toggle()}>
          <Icon name={values ? "eye-off" : "eye"} />
        </Button>
      }
      rows={list.map((name) => ({
        key: name,
        cells: [
          <span className="mono">{name}</span>,
          values?.has(name)
            ? <span className="mono variable-value" title={values.get(name)}>{values.get(name)}</span>
            : <span className="mono muted">***************</span>,
        ],
      }))} />
  );
}

/**
 * A pane holding a short table: its title, a search and an action on the
 * pane's head, then the rows the search leaves. The search reads a row's
 * key, its name.
 */
function SearchPane({ id, size, newRow, title, noun, action, columns, rows, className, message }: {
  id: string;
  size: number;
  newRow?: boolean;
  title: string;
  noun: string;
  action: ReactNode;
  columns: string[];
  rows: { key: string; cells: ReactNode[] }[];
  className?: string;
  /** Said in place of the rows while they load or when they could not. */
  message?: string;
}) {
  const [query, setQuery] = useState("");
  const visible = rows.filter((row) => row.key.toLowerCase().includes(query.trim().toLowerCase()));
  return (
    <GridPane id={id} size={size} newRow={newRow} title={title} frame="none" actions={<>
      <Search aria-label={`Search ${noun}`} containerClassName="pane-search" placeholder={`Search ${noun}…`}
        value={query} disabled={!rows.length} onChange={(event) => setQuery(event.target.value)} />
      {action}
    </>}>
      <TableFrame><div className="table-scroll">
        <Table aria-label={title} className={className}>
          <TableHeader>
            <TableRow>{columns.map((column) => <TableHead key={column} scope="col">{column}</TableHead>)}</TableRow>
          </TableHeader>
          <TableBody>
            {message || visible.length === 0 ? (
              <TableRow>
                <TableCell colSpan={columns.length} className="muted">
                  {message ?? (rows.length ? `No ${noun} match your search.` : `No ${noun}.`)}
                </TableCell>
              </TableRow>
            ) : visible.map((row) => (
              <TableRow key={row.key}>{row.cells.map((cell, index) => <TableCell key={index}>{cell}</TableCell>)}</TableRow>
            ))}
          </TableBody>
        </Table>
      </div></TableFrame>
    </GridPane>
  );
}
