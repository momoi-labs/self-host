import { Checkbox, FormField, Input, Label, Textarea } from "@momoi-labs/kiso-react";
import { useQuery } from "@tanstack/react-query";
import { timeoutProblem } from "../lib/format.js";
import { settingsQuery } from "../lib/queries.js";
import type { GitSource } from "../lib/types.js";

export type GitFields = {
  repository: string;
  gitRef: string;
  revision: string;
  context: string;
  dockerfile: string;
  composePath: string;
  args: string;
  secrets: string;
  credentialId: string;
  registryCredentialId: string;
  username: string;
  token: string;
  target: string;
  buildTimeout: string;
  strict: boolean;
};

export function gitFieldsOf(source?: GitSource): GitFields {
  const lines = (values?: Record<string, string>) => Object.entries(values ?? {}).map(([name, value]) => `${name}=${value}`).join("\n");
  return {
    repository: source?.repository ?? "", gitRef: source?.git_ref ?? "HEAD",
    revision: source?.revision ?? "", context: source?.context ?? ".",
    dockerfile: source?.dockerfile ?? "Dockerfile", composePath: source?.compose_path ?? "",
    args: lines(source?.build_args), secrets: lines(source?.build_secrets),
    credentialId: source?.credential_id ?? "", registryCredentialId: source?.registry_credential_id ?? "",
    username: "", token: "", target: source?.build_target ?? "",
    buildTimeout: source?.build_timeout ?? "", strict: source?.strict_build ?? false,
  };
}

export function gitSourceOf(fields: GitFields): GitSource {
  const pairs = (text: string) => Object.fromEntries(text.split("\n").filter((line) => line.trim()).map((line) => {
    const separator = line.indexOf("=");
    if (separator < 1) throw new Error("Build inputs need one NAME=value per line.");
    return [line.slice(0, separator).trim(), line.slice(separator + 1)];
  }));
  return {
    repository: fields.repository.trim(), git_ref: fields.gitRef.trim() || "HEAD",
    context: fields.context.trim() || ".", dockerfile: fields.dockerfile.trim() || "Dockerfile",
    revision: fields.revision.trim() || undefined, compose_path: fields.composePath.trim() || undefined,
    build_args: pairs(fields.args), build_secrets: pairs(fields.secrets),
    credential_id: fields.credentialId.trim() || undefined,
    registry_credential_id: fields.registryCredentialId.trim() || undefined,
    build_target: fields.target.trim() || undefined,
    build_timeout: fields.buildTimeout.trim() || undefined,
    strict_build: fields.strict,
  };
}

export function GitSourceFields({ fields, onChange, includeRepository = true, section = "all", disabled = false }: {
  fields: GitFields;
  onChange: (fields: GitFields) => void;
  includeRepository?: boolean;
  disabled?: boolean;
  section?: "all" | "repository" | "build";
}) {
  const set = (key: Exclude<keyof GitFields, "strict">, value: string) => onChange({ ...fields, [key]: value });
  const platformTimeout = useQuery(settingsQuery).data?.buildTimeout.effective;
  return <>
    {section !== "build" ? <>
      {includeRepository ? <FormField id="f-git-repository" label="Repository URL" hint="HTTP or HTTPS URL.">
        <Input id="f-git-repository" type="url" required disabled={disabled} value={fields.repository} placeholder="https://git.example.invalid/team/app.git" onChange={(event) => set("repository", event.target.value)} />
      </FormField> : null}
      <div className="field-row">
        <FormField id="f-git-ref" label="Branch or tag" disabled={disabled} value={fields.gitRef} onChange={(event) => set("gitRef", event.target.value)} placeholder="HEAD" />
        <FormField id="f-git-revision" label="Pinned commit" className="mono" disabled={disabled} value={fields.revision} onChange={(event) => set("revision", event.target.value)} hint="Optional full commit id. Updates keep this commit until you change or clear it." />
      </div>
    </> : null}
    {section !== "repository" ? <>
      <FormField id="f-git-compose" label="Compose path" value={fields.composePath} onChange={(event) => set("composePath", event.target.value)} placeholder="compose.yaml" hint="Optional path inside the checkout. Its build and env_file inputs also stay inside the checkout." />
      {!fields.composePath.trim() ? <div className="field-row">
        <FormField id="f-git-context" label="Build context" value={fields.context} onChange={(event) => set("context", event.target.value)} placeholder="." />
        <FormField id="f-git-dockerfile" label="Dockerfile path" value={fields.dockerfile} onChange={(event) => set("dockerfile", event.target.value)} placeholder="Dockerfile" hint="Relative to the checkout root. The built stage needs a numeric nonzero USER." />
        <FormField id="f-git-target" label="Build target" value={fields.target} onChange={(event) => set("target", event.target.value)} placeholder="last stage" hint="Optional Dockerfile stage name." />
      </div> : null}
      <FormField id="f-git-args" label="Build arguments" hint="Ordinary inputs only. One NAME=value per line.">
        <Textarea id="f-git-args" className="mono" rows={3} value={fields.args} onChange={(event) => set("args", event.target.value)} />
      </FormField>
      <FormField id="f-git-secrets" label="Build secrets" hint="One BuildKit mount name=credential id per line. Secret values stay in private storage.">
        <Textarea id="f-git-secrets" className="mono" rows={3} value={fields.secrets} onChange={(event) => set("secrets", event.target.value)} />
      </FormField>
      <FormField id="f-registry-credential" label="Registry credential id" value={fields.registryCredentialId} onChange={(event) => set("registryCredentialId", event.target.value)} hint="Optional saved registry credential for private base images." />
      <FormField id="f-git-build-timeout" label="Build timeout" className="mono" value={fields.buildTimeout} onChange={(event) => set("buildTimeout", event.target.value)}
        placeholder={platformTimeout ?? ""} error={timeoutProblem(fields.buildTimeout)}
        hint={`Stops docker build after this long. Leave empty to use the Platform setting${platformTimeout ? `, ${platformTimeout}` : ""}.`} />
      <div className="field">
        <div className="check">
          <Checkbox id="f-git-strict" checked={fields.strict} aria-describedby="f-git-strict-help"
            onCheckedChange={(checked) => onChange({ ...fields, strict: checked === true })} />
          <Label htmlFor="f-git-strict">Strict build</Label>
        </div>
        <small className="field-hint" id="f-git-strict-help">
          For a repository you do not trust. Every RUN goes through the build guard, which refuses root and drops
          its privileges, and needs a numeric nonzero USER before it. Needs a Linux Host.
        </small>
      </div>
    </> : null}
  </>;
}
