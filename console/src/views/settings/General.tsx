import { useEffect, useRef, useState, type FormEvent } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Alert,
  AlertDescription,
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  Button,
  Form,
  FormActions,
  FormField,
  Input,
  KV,
  KVKey,
  KVValue,
  Label,
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
  Switch,
} from "@momoi-labs/kiso-react";

import { Changes, type Change } from "../../components/Changes.js";
import { Icon } from "../../components/Icon.js";
import { api, failureOf } from "../../lib/api.js";
import { timeoutProblem } from "../../lib/format.js";
import { settingsQuery } from "../../lib/queries.js";
import type { Settings } from "../../lib/types.js";
import { SettingCard } from "./SettingCard.js";

const DEFAULT_RETENTION = "30d";

type Unit = "d" | "h" | "m";
const units: { value: Unit; label: string }[] = [
  { value: "d", label: "days" },
  { value: "h", label: "hours" },
  { value: "m", label: "minutes" },
];

/** `45d` as the two controls hold it. Anything else reads as empty. */
function split(text: string): { amount: string; unit: Unit } {
  const match = /^(\d+)([dhm])$/.exec(text.trim());
  return match ? { amount: match[1], unit: match[2] as Unit } : { amount: "", unit: "d" };
}

function join(amount: string, unit: string): string {
  return amount.trim() ? `${amount.trim()}${unit}` : "";
}

export type PaneProps = { id: string };

/**
 * Precedence is PostgreSQL's:
 * the daemon flag outranks what is saved here, and what is saved here
 * outranks the default.
 *
 * It is a form: Save opens a confirmation that lists every setting about to
 * move, from what to what, because a shorter retention deletes events.
 */
export function AuditHistory({ id }: PaneProps) {
  const { data: settings, refetch } = useQuery(settingsQuery);
  const [amount, setAmount] = useState("");
  const [unit, setUnit] = useState<Unit>("d");
  const value = join(amount, unit);
  const setValue = (text: string) => {
    const parts = split(text);
    setAmount(parts.amount);
    setUnit(parts.unit);
  };
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  /** The write waiting for confirmation, or null. */
  const [pending, setPending] = useState<{ retention: string | null; changes: Change[] } | null>(null);

  // The field starts from what is saved, once, so a later read never undoes
  // an edit in progress.
  const started = useRef(false);
  useEffect(() => {
    if (!settings || started.current) return;
    started.current = true;
    setValue(settings.auditEventsMaxAge.setting ?? "");
  }, [settings]);

  const retention = settings?.auditEventsMaxAge;
  const pinned = retention?.source === "command-line";
  const saved = retention?.setting ?? "";
  const dirty = value.trim() !== saved;

  /** A retention as the confirmation reads it. */
  const describe = (setting: string) => (setting ? setting : `${DEFAULT_RETENTION} (default)`);

  function propose(next: string | null, event?: FormEvent) {
    event?.preventDefault();
    setError(null);
    setPending({
      retention: next,
      changes: [{ setting: "audit_events_max_age", from: describe(saved), to: describe(next ?? "") }],
    });
  }

  async function confirm() {
    if (!pending) return;
    setSaving(true);
    try {
      const res = await api("/settings", {
        method: "PUT",
        body: JSON.stringify({ auditEventsMaxAge: pending.retention }),
      });
      if (!res.ok) throw new Error((await failureOf(res)).error);
      const next = await refetch();
      setValue(next.data?.auditEventsMaxAge.setting ?? "");
      setPending(null);
    } catch (cause) {
      setError((cause as Error).message);
      setPending(null);
    } finally {
      setSaving(false);
    }
  }

  const message = pinned ? (
    <>
      <strong>Set by the daemon flag.</strong> Remove <code>--audit-events-max-age</code> from the
      service to change it here.
      {retention?.setting ? ` The value saved here, ${retention.setting}, applies again once the flag is gone.` : ""}
    </>
  ) : dirty ? (
    <><strong>Unsaved changes.</strong> Save shows what will change before anything is written.</>
  ) : retention?.source === "operator" ? (
    `Saved. Events are kept for ${retention.effective}.`
  ) : (
    "Using the default of 30 days."
  );

  return (
    <SettingCard id={id} title="Audit history">
      <Form id="general-settings" onSubmit={(event) => propose(value.trim() || null, event)}>
        <div className="form-body">
          <FormField
            id="audit-events-max-age"
            label="Keep audit events for"
            hint="At least 24 hours. Saving deletes events older than this right away."
          >
            <div className="settings-duration">
              <Input
                id="audit-events-max-age"
                type="number"
                min={1}
                inputMode="numeric"
                placeholder={pinned ? split(retention?.effective ?? "").amount : "30"}
                value={pinned ? split(retention?.effective ?? "").amount : amount}
                disabled={pinned || settings == null}
                onChange={(event) => setAmount(event.target.value)}
              />
              <Select
                value={pinned ? split(retention?.effective ?? "").unit : unit}
                disabled={pinned || settings == null}
                onValueChange={(next) => setUnit(next as Unit)}
              >
                <SelectTrigger aria-label="Time unit"><SelectValue /></SelectTrigger>
                <SelectContent>
                  {units.map((option) => <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>)}
                </SelectContent>
              </Select>
              {/* Each setting finds its own way back; the footer only saves
                  the form as a whole. */}
              {saved && !pinned ? (
                <Button size="sm" variant="ghost" type="button" disabled={saving} onClick={() => propose(null)}>
                  Reset to default ({DEFAULT_RETENTION})
                </Button>
              ) : null}
            </div>
          </FormField>

          {error ? (
            <Alert variant="error">
              <Icon name="alert" size="md" />
              <AlertDescription>{error}</AlertDescription>
            </Alert>
          ) : null}
        </div>

        <FormActions tone={dirty && !pinned ? "warning" : "neutral"} message={message}>
          {dirty && !pinned ? (
            <Button size="sm" type="button" onClick={() => setValue(saved)}>
              Discard
            </Button>
          ) : null}
          <Button size="sm" variant="primary" type="submit" disabled={pinned || saving || !dirty}>
            Save
          </Button>
        </FormActions>
      </Form>

      <AlertDialog open={pending !== null} onOpenChange={(open) => { if (!open) setPending(null); }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Apply these settings?</AlertDialogTitle>
          </AlertDialogHeader>
          <div className="dialog-body">
            <AlertDialogDescription>
              The change applies as soon as it is confirmed.
            </AlertDialogDescription>
            {pending ? <Changes changes={pending.changes} /> : null}
          </div>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction variant="primary" disabled={saving} onClick={() => void confirm()}>
              Apply
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </SettingCard>
  );
}

/** Defaults every Application follows unless it, or the request, chooses otherwise. A switch applies as soon as it is flipped. */
export function ApplicationDefaults({ id }: PaneProps) {
  const queryClient = useQueryClient();
  const { data: settings } = useQuery(settingsQuery);
  const [toggling, setToggling] = useState(false);
  const [toggleError, setToggleError] = useState<string | null>(null);

  async function toggle(change: { pullNewerImages: boolean } | { rewriteHost: boolean }) {
    setToggling(true);
    setToggleError(null);
    try {
      const res = await api("/settings", {
        method: "PUT",
        body: JSON.stringify(change),
      });
      if (!res.ok) throw new Error((await failureOf(res)).error);
      queryClient.setQueryData(settingsQuery.queryKey, (await res.json()) as Settings);
    } catch (cause) {
      setToggleError((cause as Error).message);
    } finally {
      setToggling(false);
    }
  }

  return (
    <SettingCard id={id} title="Applications">
      <KV>
        <KVKey className="kv-setting">
          <Label htmlFor="pull-newer-images">Pull newer images</Label>
          <p className="muted t-label">By default, "Restart" and "Save and redeploy" pull each image from its registry first.</p>
        </KVKey>
        <KVValue className="kv-switch">
          <Switch
            id="pull-newer-images"
            checked={settings?.pullNewerImages.effective ?? false}
            disabled={settings == null || toggling}
            onCheckedChange={(checked) => void toggle({ pullNewerImages: checked })}
          />
        </KVValue>
        <KVKey className="kv-setting">
          <Label htmlFor="rewrite-host">Use the target address as the HTTP Host header</Label>
          <p className="muted t-label">For Applications that answer only to their loopback address.</p>
        </KVKey>
        <KVValue className="kv-switch">
          <Switch
            id="rewrite-host"
            checked={settings?.rewriteHost.effective ?? false}
            disabled={settings == null || toggling}
            onCheckedChange={(checked) => void toggle({ rewriteHost: checked })}
          />
        </KVValue>
      </KV>
      {toggleError ? (
        <Alert variant="error">
          <Icon name="alert" size="md" />
          <AlertDescription>{toggleError}</AlertDescription>
        </Alert>
      ) : null}
    </SettingCard>
  );
}

export function NativeBuildLimits({ id }: PaneProps) {
  const queryClient = useQueryClient();
  const { data: settings, isError } = useQuery(settingsQuery);
  const saved = settings?.nativeBuildLimits;
  const [draft, setDraft] = useState({ source: "", files: "", payload: "" });
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (saved && !dirty) setDraft({ source: String(saved.max_source_bytes / 1048576), files: String(saved.max_files), payload: String(saved.max_input_bytes / 1048576) });
  }, [saved, dirty]);
  const values = { max_source_bytes: Number(draft.source) * 1048576, max_files: Number(draft.files), max_input_bytes: Number(draft.payload) * 1048576 };
  const valid = Object.values(values).every(value => Number.isSafeInteger(value) && value > 0);
  async function save(event: FormEvent) {
    event.preventDefault();
    if (!valid) return;
    setSaving(true); setError(null);
    try {
      const response = await api("/settings", { method: "PUT", body: JSON.stringify({ nativeBuildLimits: values }) });
      if (!response.ok) throw new Error((await failureOf(response)).error);
      queryClient.setQueryData(settingsQuery.queryKey, await response.json());
      setDirty(false);
    } catch (cause) { setError((cause as Error).message); }
    finally { setSaving(false); }
  }
  return (
    <SettingCard id={id} title="Native Git build limits">
      <Form onSubmit={save}>
        <div className="form-body">
          <p className="muted t-label">These limits apply to the next native Git build of any Application on this Host.</p>
          {error || isError || (settings && !saved) ? <Alert variant="error"><AlertDescription>{error ?? "Could not read native build limits. Check the Host configuration."}</AlertDescription></Alert> : null}
          <FormField id="native-source-limit" label="Source size limit (MiB)" hint="Total size of source files in the build context.">
            <Input id="native-source-limit" type="number" min="0.000001" step="any" value={draft.source} disabled={!settings || saving} onChange={event => { setDraft({ ...draft, source: event.target.value }); setDirty(true); }} />
          </FormField>
          <FormField id="native-files-limit" label="Source file count limit">
            <Input id="native-files-limit" type="number" min="1" step="1" value={draft.files} disabled={!settings || saving} onChange={event => { setDraft({ ...draft, files: event.target.value }); setDirty(true); }} />
          </FormField>
          <FormField id="native-payload-limit" label="Build payload limit (MiB)" hint="Set this above the source size limit to allow for encoded source and configuration.">
            <Input id="native-payload-limit" type="number" min="0.000001" step="any" value={draft.payload} disabled={!settings || saving} onChange={event => { setDraft({ ...draft, payload: event.target.value }); setDirty(true); }} />
          </FormField>
        </div>
        <FormActions tone={error ? "danger" : dirty ? "warning" : "neutral"} message={dirty ? "Unsaved changes." : settings ? "Saved." : "Loading..."}>
          {dirty ? <Button type="button" size="sm" disabled={saving || !saved} onClick={() => { setDirty(false); setError(null); }}>Discard</Button> : null}
          <Button type="submit" size="sm" variant="primary" disabled={!dirty || !valid || saving}>{saving ? "Saving..." : "Save build limits"}</Button>
        </FormActions>
      </Form>
    </SettingCard>
  );
}

/** What the console may do on the Host itself. Off until the Operator turns it on; the switch applies at once. */
export function HostAccess({ id }: PaneProps) {
  const queryClient = useQueryClient();
  const { data: settings } = useQuery(settingsQuery);
  const [toggling, setToggling] = useState(false);
  const [toggleError, setToggleError] = useState<string | null>(null);

  async function toggle(change: { remoteScreen: boolean } | { hostTerminal: boolean }) {
    setToggling(true);
    setToggleError(null);
    try {
      const res = await api("/settings", { method: "PUT", body: JSON.stringify(change) });
      if (!res.ok) throw new Error((await failureOf(res)).error);
      queryClient.setQueryData(settingsQuery.queryKey, (await res.json()) as Settings);
      void queryClient.invalidateQueries({ queryKey: ["host"] });
    } catch (cause) {
      setToggleError((cause as Error).message);
    } finally {
      setToggling(false);
    }
  }

  return (
    <SettingCard id={id} title="Host">
      <KV>
        <KVKey className="kv-setting">
          <Label htmlFor="remote-screen">Remote screen</Label>
          <p className="muted t-label">Open the Mac's screen in a separate window from the Host page and sign in with a Mac account.</p>
        </KVKey>
        <KVValue className="kv-switch">
          <Switch
            id="remote-screen"
            checked={settings?.remoteScreen.effective ?? false}
            disabled={settings == null || toggling}
            onCheckedChange={(checked) => void toggle({ remoteScreen: checked })}
          />
        </KVValue>
        <KVKey className="kv-setting">
          <Label htmlFor="host-terminal">Host terminal</Label>
          <p className="muted t-label">Allow a shell with the Platform account's full permissions, including root on Linux if the Platform runs as root.</p>
        </KVKey>
        <KVValue className="kv-switch">
          <Switch
            id="host-terminal"
            checked={settings?.hostTerminal.effective ?? false}
            disabled={settings == null || toggling}
            onCheckedChange={(checked) => void toggle({ hostTerminal: checked })}
          />
        </KVValue>
      </KV>
      {toggleError ? (
        <Alert variant="error">
          <Icon name="alert" size="md" />
          <AlertDescription>{toggleError}</AlertDescription>
        </Alert>
      ) : null}
    </SettingCard>
  );
}

type TimeoutKey = "buildTimeout" | "imageTimeout";
const timeoutFields: { key: TimeoutKey; id: string; label: string; hint: string; flag: string; fallback: string }[] = [
  {
    key: "buildTimeout",
    id: "build-timeout",
    label: "Stop a Docker build after",
    hint: "Each Application can set its own build timeout.",
    flag: "--build-timeout",
    fallback: "15m",
  },
  {
    key: "imageTimeout",
    id: "image-timeout",
    label: "Stop an image pull or inspect after",
    hint: "Applies to the base and Compose images of a Git build.",
    flag: "--image-timeout",
    fallback: "10m",
  },
];
type TimeoutUnit = "h" | "m" | "s";
const timeoutUnits: { value: TimeoutUnit; label: string }[] = [
  { value: "h", label: "hours" },
  { value: "m", label: "minutes" },
  { value: "s", label: "seconds" },
];

function splitTimeout(text: string): { amount: string; unit: TimeoutUnit } {
  const match = /^(\d+)([hms])$/.exec(text.trim());
  return match ? { amount: match[1], unit: match[2] as TimeoutUnit } : { amount: "", unit: "m" };
}

function timeoutError(amount: string, unit: TimeoutUnit): string | null {
  return timeoutProblem(join(amount, unit));
}

export function SourceBuildTimeouts({ id }: PaneProps) {
  const queryClient = useQueryClient();
  const { data: settings } = useQuery(settingsQuery);
  const [draft, setDraft] = useState<Record<TimeoutKey, { amount: string; unit: TimeoutUnit }>>({
    buildTimeout: { amount: "", unit: "m" },
    imageTimeout: { amount: "", unit: "m" },
  });
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const read = (next: Settings) => {
    setDraft({
      buildTimeout: splitTimeout(next.buildTimeout.setting ?? ""),
      imageTimeout: splitTimeout(next.imageTimeout.setting ?? ""),
    });
  };
  const started = useRef(false);
  useEffect(() => {
    if (!settings || started.current) return;
    started.current = true;
    read(settings);
  }, [settings]);

  const value = (key: TimeoutKey) => join(draft[key].amount, draft[key].unit);
  const editable = (key: TimeoutKey) => settings != null && settings[key].source !== "command-line";
  const changed = timeoutFields.filter(({ key }) => editable(key) && value(key) !== (settings?.[key].setting ?? ""));
  const invalid = changed.some(({ key }) => timeoutError(draft[key].amount, draft[key].unit));

  async function save(body: Partial<Record<TimeoutKey, string | null>>) {
    setSaving(true);
    setError(null);
    try {
      const res = await api("/settings", { method: "PUT", body: JSON.stringify(body) });
      if (!res.ok) throw new Error((await failureOf(res)).error);
      const next = (await res.json()) as Settings;
      queryClient.setQueryData(settingsQuery.queryKey, next);
      read(next);
    } catch (cause) {
      setError((cause as Error).message);
    } finally {
      setSaving(false);
    }
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (invalid) return;
    void save(Object.fromEntries(changed.map(({ key }) => [key, value(key) || null])));
  }

  const status = (key: TimeoutKey, flag: string) => {
    const current = settings?.[key];
    if (!current) return null;
    if (current.source === "command-line") return <>Set to {current.effective} by <code>{flag}</code>.</>;
    if (current.source === "operator") return `Saved as ${current.effective}.`;
    return null;
  };

  return (
    <SettingCard id={id} title="Docker build timeouts">
      <Form onSubmit={submit}>
        <div className="form-body">
          {timeoutFields.map((field) => {
            const pinned = settings?.[field.key].source === "command-line";
            const shown = pinned ? splitTimeout(settings?.[field.key].effective ?? "") : draft[field.key];
            const message = status(field.key, field.flag);
            return (
              <FormField
                key={field.key}
                id={field.id}
                label={field.label}
                hint={<>{field.hint} {message}</>}
                error={timeoutError(draft[field.key].amount, draft[field.key].unit)}
              >
                <div className="settings-duration">
                  <Input
                    id={field.id}
                    type="number"
                    min={1}
                    inputMode="numeric"
                    placeholder={splitTimeout(field.fallback).amount}
                    value={shown.amount}
                    disabled={!editable(field.key) || saving}
                    onChange={(event) => setDraft({ ...draft, [field.key]: { ...draft[field.key], amount: event.target.value } })}
                  />
                  <Select
                    value={shown.unit}
                    disabled={!editable(field.key) || saving}
                    onValueChange={(next) => setDraft({ ...draft, [field.key]: { ...draft[field.key], unit: next as TimeoutUnit } })}
                  >
                    <SelectTrigger aria-label="Time unit"><SelectValue /></SelectTrigger>
                    <SelectContent>
                      {timeoutUnits.map((option) => <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>)}
                    </SelectContent>
                  </Select>
                  {settings?.[field.key].setting && !pinned ? (
                    <Button size="sm" variant="ghost" type="button" disabled={saving} onClick={() => void save({ [field.key]: null })}>
                      Reset to default ({field.fallback})
                    </Button>
                  ) : null}
                </div>
              </FormField>
            );
          })}

          {error ? (
            <Alert variant="error">
              <Icon name="alert" size="md" />
              <AlertDescription>{error}</AlertDescription>
            </Alert>
          ) : null}
        </div>

        <FormActions tone={changed.length ? "warning" : "neutral"} message={changed.length ? "Unsaved changes." : "The next Git build uses these limits."}>
          {changed.length ? (
            <Button size="sm" type="button" disabled={saving} onClick={() => settings && read(settings)}>
              Discard
            </Button>
          ) : null}
          <Button size="sm" variant="primary" type="submit" disabled={saving || invalid || !changed.length}>
            Save
          </Button>
        </FormActions>
      </Form>
    </SettingCard>
  );
}
