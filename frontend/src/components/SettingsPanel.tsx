import { X } from "lucide-react";
import { useEffect, useState } from "react";
import { api, type Channel, type CloudStatus, type Health, type PruneReport } from "../api";
import { ModelSettings } from "./ModelSettings";

export function SettingsPanel({ health, cloud, channel, onChanged, onClose }: { health: Health | null; cloud: CloudStatus | null; channel?: Channel; onChanged: () => void; onClose: () => void }) {
  const [embed, setEmbed] = useState<any>(null);
  const [confirmName, setConfirmName] = useState("");
  const [msg, setMsg] = useState<string | null>(null);
  const [prune, setPrune] = useState<PruneReport | null>(null);
  const [pruneErr, setPruneErr] = useState<string | null>(null);
  const [pruneAsk, setPruneAsk] = useState(false);
  const checkPrune = () => { setPruneErr(null); api.prunePreview().then(setPrune).catch((e) => setPruneErr(e.message)); };
  useEffect(() => {
    const load = () => api.embedStatus().then(setEmbed).catch(() => {});
    load();
    const t = setInterval(load, 3000);
    const esc = (e: KeyboardEvent) => { if (e.key === "Escape") onClose(); };
    window.addEventListener("keydown", esc);
    return () => { clearInterval(t); window.removeEventListener("keydown", esc); };
  }, []);
  return (
    <div className="modal-back" onClick={onClose}>
      <div className="modal wide-modal" onClick={(e) => e.stopPropagation()}>
        <div className="row"><h3 className="grow">Settings & status</h3><button className="icon-btn" aria-label="Close" title="Close (Esc)" onClick={onClose}><X size={16} strokeWidth={1.5} /></button></div>
        <section>
          <h4>Local services</h4>
          <div className="status"><span className={`sdot ${health?.ollama.ok ? "on" : "off"}`} />Ollama <span className="muted">{health?.ollama.url}</span> · chat <code>{health?.ollama.chat_model}</code> · embed <code>{health?.ollama.embed_model}</code></div>
          <div className="status"><span className={`sdot ${health?.qdrant.ok ? "on" : "off"}`} />Qdrant <span className="muted">{health?.qdrant.url}</span></div>
        </section>
        <ModelSettings onSaved={onChanged} />
        <section>
          <h4>Embeddings (semantic search)</h4>
          <div>{embed ? `${embed.embedded_chunks}/${embed.total_chunks} points embedded · ${embed.model}` : "…"} {embed?.running && "· running"}</div>
          {embed?.last_error && <div className="warn small">{embed.last_error}</div>}
          <div className="row"><button disabled={embed?.running} onClick={() => api.embedStart(false).then(() => setMsg("Embedding started"))}>Embed new messages</button></div>
        </section>
        <section>
          <h4>Cloud AI</h4>
          <div>Master switch: <b>{cloud?.enabled ? "ON" : "OFF"}</b> <span className="muted small">(cloud.enabled in config.local.toml; off by default)</span></div>
          <ul>{cloud?.providers.map((p) => <li key={p.name}>{p.name}: {p.key_configured ? "key configured" : "no key"} · {p.model}</li>)}</ul>
          {channel ? (
            <label className="optin">
              <input type="checkbox" checked={channel.cloud_opt_in} onChange={(e) => api.optIn(channel.id, e.target.checked).then(onChanged)} />
              <span>Allow cloud AI for <b>#{channel.name}</b>. Text from this chat may then be sent to a cloud provider <i>when you confirm a request</i>.</span>
            </label>
          ) : <div className="muted">Open a chat to change its cloud opt-in.</div>}
        </section>
        <section>
          <h4>Old Qdrant collections</h4>
          <div className="muted small">Collections left over from earlier embedding models or dimensions. Only this app's collections are listed; the current pair is kept.</div>
          <div className="row wrap">
            <button onClick={checkPrune}>Check for unused collections</button>
            {prune && prune.unused.length > 0 && prune.dry_run && (
              <button className="danger" onClick={() => setPruneAsk(true)}>
                Drop {prune.unused.length} unused collection(s)…
              </button>
            )}
          </div>
          {prune && (
            <div className="small">
              <div>In use: {prune.current.map((c) => <code key={c}>{c} </code>)}</div>
              {prune.dry_run
                ? <div>{prune.unused.length ? <>Unused: {prune.unused.map((c) => <code key={c}>{c} </code>)}</> : "No unused collections."}</div>
                : <div>Dropped: {prune.dropped.length ? prune.dropped.join(", ") : "nothing"}</div>}
            </div>
          )}
          {pruneErr && <div className="error small">{pruneErr}</div>}
        </section>
        {channel && (
          <section>
            <h4>Delete #{channel.name}</h4>
            <div className="muted small">Removes its messages, search index, vectors, summaries (files too) and import records from this app. Your export files are not touched.</div>
            <div className="row">
              <input placeholder={`type ${channel.name} to confirm`} value={confirmName} onChange={(e) => setConfirmName(e.target.value)} />
              <button className="danger" disabled={confirmName !== channel.name} onClick={() => api.deleteChat(channel.id).then(() => { setMsg("Deleted"); onChanged(); onClose(); }).catch((e) => setMsg(e.message))}>Delete chat</button>
            </div>
          </section>
        )}
        {msg && <div className="muted">{msg}</div>}
      </div>
      {pruneAsk && prune && (
        <div className="modal-back" onClick={() => setPruneAsk(false)}>
          <div className="modal" role="dialog" aria-modal="true" aria-label="Drop unused Qdrant collections" onClick={(e) => e.stopPropagation()}>
            <h3>Drop {prune.unused.length} unused Qdrant collection(s)?</h3>
            <ul>{prune.unused.map((c) => <li key={c}><code>{c}</code></li>)}</ul>
            <p className="muted">They can be rebuilt with <code>./run.sh embed</code> if you switch back. The collections in use are kept.</p>
            <div className="row end">
              <button onClick={() => setPruneAsk(false)}>Cancel</button>
              <button className="danger" onClick={() => { setPruneAsk(false); api.pruneApply().then(setPrune).catch((e) => setPruneErr(e.message)); }}>Drop</button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
