import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import {
  FormField,
  LogView,
  LogViewLine,
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@momoi-labs/kiso-react";

import { readJson } from "../lib/api.js";
import { Logs } from "./Logs.js";

/**
 * Multiple containers or native slots get a picker; switching replaces the stream.
 */
export function AppLogPane({ id, native = false, replicas = 1 }: { id: string; native?: boolean; replicas?: number }) {
  const list = useQuery({
    queryKey: ["apps", id, "containers"],
    queryFn: ({ signal }) => readJson<string[]>(`/apps/id/${encodeURIComponent(id)}/containers`, signal),
    enabled: !native,
  });
  const containers = list.data ?? null;
  const [chosen, setChosen] = useState("");
  const [chosenSlot, setChosenSlot] = useState("all");
  // The first container until the Operator picks one, and again if theirs is gone.
  const container = containers?.includes(chosen) ? chosen : (containers?.[0] ?? "");
  const slotCount = native ? Math.max(1, replicas) : 1;
  const validSlot = chosenSlot === "all" || (Number(chosenSlot) >= 1 && Number(chosenSlot) <= slotCount);
  const slot = validSlot ? chosenSlot : "all";

  if (list.isError && !containers) {
    return (
      <LogView>
        <LogViewLine className="log-error">
          Could not load containers. Reopen the application to retry.
        </LogViewLine>
      </LogView>
    );
  }

  return (
    <>
      {/* The tab is already called Logs. Only a Compose Application with
          several containers or a multi-slot native Application needs a picker
          above the stream. */}
      {!native && containers && containers.length > 1 ? (
        <Select value={container} onValueChange={setChosen}>
          <FormField id="log-container" label="Logs from container">
            <SelectTrigger className="mono">
              <SelectValue />
            </SelectTrigger>
          </FormField>
          <SelectContent>
            {containers.map((name) => (
              <SelectItem key={name} value={name}>
                {name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      ) : null}

      {native && slotCount > 1 ? (
        <Select value={slot} onValueChange={setChosenSlot}>
          <FormField id="log-slot" label="Logs from slot">
            <SelectTrigger className="mono">
              <SelectValue />
            </SelectTrigger>
          </FormField>
          <SelectContent>
            <SelectItem value="all">All slots</SelectItem>
            {Array.from({ length: slotCount }, (_, i) => String(i + 1)).map((n) => (
              <SelectItem key={n} value={n}>
                slot-{n}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      ) : null}

      <Logs
        label="Logs"
        url={
          native
            ? slot === "all"
              ? `/apps/id/${encodeURIComponent(id)}/logs`
              : `/apps/id/${encodeURIComponent(id)}/logs?slot=${encodeURIComponent(slot)}`
            : container
              ? `/apps/id/${encodeURIComponent(id)}/logs?container=${encodeURIComponent(container)}`
              : null
        }
      />
    </>
  );
}
