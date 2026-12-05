import { useEffect, useState } from "react";
import { Button, LogView, LogViewLine, Pane, Split, Splitter, StatusBadge, StepList } from "@momoi-labs/kiso-react";
import { runStages, shownStage, type PlatformEvent } from "../lib/platformEvents.js";
import { formatSeconds, seconds } from "../lib/runSteps.js";
import { useMediaQuery } from "../lib/useMediaQuery.js";

export function GitBuildRun({ event, error, busy, onRetry }: {
  event: PlatformEvent | null;
  error: string | null;
  busy: boolean;
  onRetry: () => void;
}) {
  const wide = useMediaQuery("(min-width: 1024px)");
  const [chosen, setChosen] = useState<string | null>(null);
  useEffect(() => setChosen(null), [event?.id]);
  if (!event) return <p className="muted run-empty">{error ?? "The build task appears here when the Host records it."}</p>;
  const active = event.status === "running" || event.status === "pending";
  const legacy = !event.progress?.stages.length;
  const stages = runStages(event, "Build and deploy");
  const shown = shownStage(stages, chosen);
  const output = <LogView aria-label={`${shown.label} output`} follow={shown.status === "running"}>
    <LogViewLine className="log-time">Started {new Date(shown.startedAt).toLocaleString()}</LogViewLine>
    {shown.output.map((line, index) => <LogViewLine key={index}>{line}</LogViewLine>)}
    {shown.error ? <><LogViewLine className="log-error">{shown.error.error}</LogViewLine>{shown.error.caused_by.filter((cause) => cause !== shown.error?.error).map((cause, index) => <LogViewLine key={index} className="log-error">{cause}</LogViewLine>)}</> : null}
    {legacy && !active ? <LogViewLine className="log-time">Detailed build output is not retained. Runtime output is in Logs.</LogViewLine> : null}
  </LogView>;
  const list = <StepList label="Git deployment task" selected={shown.id} onSelect={setChosen} steps={stages.map((stage) => ({
    key: stage.id, label: stage.label,
    state: stage.status === "completed" ? "done" : stage.status === "failed" ? "failed" : stage.status === "running" ? "running" : "pending",
    meta: stage.finishedAt ? formatSeconds(seconds(stage.startedAt, stage.finishedAt)) : undefined,
    detail: !wide && stage.id === shown.id ? output : undefined,
  }))} />;
  return <div className="run">
    <div className="run-head">
      <div><p className="run-title">Build and deploy <StatusBadge tone={event.status === "failed" ? "danger" : event.status === "completed" || active ? "success" : "neutral"} pulse={active}>{event.status === "pending" ? "Queued" : event.status === "running" ? "Building" : event.status === "failed" ? "Failed" : "Completed"}</StatusBadge></p>
        <p className="muted t-label">Started {new Date(event.startedAt ?? event.occurredAt).toLocaleString()}</p>
      </div>
      {event.status === "failed" ? <Button size="sm" disabled={busy} onClick={onRetry}>Review and retry</Button> : null}
    </div>
    {error ? <p className="muted">{error}</p> : null}
    {event.changes?.filter((change) => change.setting === "Git revision").map((change) => <dl className="summary-facts" key={change.setting}>
      <dt>Previous commit</dt><dd><code>{change.from}</code></dd>
      <dt>Deployed commit</dt><dd><code>{change.to}</code></dd>
    </dl>)}
    {wide ? <Split className="run-split"><Pane className="run-steps">{list}</Pane><Splitter defaultSize={36} aria-label="Resize the steps and output panes" /><Pane className="grow run-output">{output}</Pane></Split> : <div className="run-list">{list}</div>}
  </div>;
}
