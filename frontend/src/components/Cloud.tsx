import { useState } from "react";
import { TriangleAlert } from "lucide-react";
import type { CloudStatus } from "../api";

/** Provider picker. "local" is always first and the default. */
export function ProviderSelect({ cloud, value, onChange }: { cloud: CloudStatus | null; value: string; onChange: (v: string) => void }) {
  const usable = cloud?.enabled ? cloud.providers.filter((p) => p.key_configured) : [];
  return (
    <select className="provider-select" value={value} onChange={(e) => onChange(e.target.value)} aria-label="AI provider">
      <option value="local">Local (Ollama)</option>
      {usable.map((p) => (
        <option key={p.name} value={`cloud:${p.name}`}>Cloud: {p.name} ({p.model})</option>
      ))}
    </select>
  );
}

export function Badge({ provider }: { provider: string }) {
  const cloud = provider.startsWith("cloud:");
  return <span className={cloud ? "badge badge-cloud" : "badge badge-local"} data-testid="ai-badge">{cloud ? `CLOUD · ${provider.slice(6)}` : "LOCAL"}</span>;
}

/** Shown under any AI action whenever a cloud provider is selected. */
export function CloudWarning({ provider }: { provider: string }) {
  if (!provider.startsWith("cloud:")) return null;
  return (
    <div className="cloud-warning" role="alert">
      <TriangleAlert size={16} strokeWidth={1.5} aria-hidden /> <span>Text will leave this machine: the matching messages/summaries from <b>opted-in chats only</b> are sent to <b>{provider.slice(6)}</b>. You will be asked to confirm each request.</span>
    </div>
  );
}

/** Per-request confirmation. Resolves true only on an explicit click. */
export function useCloudConfirm() {
  const [pending, setPending] = useState<{ provider: string; what: string; resolve: (ok: boolean) => void } | null>(null);
  const confirm = (provider: string, what: string) =>
    provider.startsWith("cloud:") ? new Promise<boolean>((resolve) => setPending({ provider, what, resolve })) : Promise.resolve(true);
  const modal = pending ? (
    <div className="modal-back">
      <div className="modal" role="dialog" aria-modal="true">
        <h3>Send to {pending.provider.slice(6)}?</h3>
        <p>{pending.what}</p>
        <p className="muted">This text leaves your computer and is processed under {pending.provider.slice(6)}'s terms. Local (Ollama) keeps everything on this machine.</p>
        <div className="row end">
          <button onClick={() => { pending.resolve(false); setPending(null); }}>Cancel</button>
          <button className="danger" onClick={() => { pending.resolve(true); setPending(null); }}>Send to cloud</button>
        </div>
      </div>
    </div>
  ) : null;
  return { confirm, modal };
}
