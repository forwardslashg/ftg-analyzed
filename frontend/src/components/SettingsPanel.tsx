import { useEffect, useState } from "react";
import { api, type Channel, type CloudStatus, type Health } from "../api";

export function SettingsPanel({ health, cloud, channel, onChanged, onClose }: { health: Health | null; cloud: CloudStatus | null; channel?: Channel; onChanged: () => void; onClose: () => void }) {
  const [embed, setEmbed] = useState<any>(null);
  const [confirmName, setConfirmName] = useState("");
  const [msg, setMsg] = useState<string | null>(null);
  useEffect(() => {
    const load = () => api.embedStatus().then(setEmbed).catch(() => {});
    load();
    const t = setInterval(load, 3000);
    return () => clearInterval(t);
  }, []);
  return (
    <div className="modal-back" onClick={onClose}>
      <div className="modal wide-modal" onClick={(e) => e.stopPropagation()}>
        <div className="row"><h3 className="grow">Settings & status</h3><button onClick={onClose}>✕</button></div>
        <section>
          <h4>Local services</h4>
          <div>Ollama {health?.ollama.ok ? "🟢" : "🔴"} <span className="muted">{health?.ollama.url}</span> · chat <code>{health?.ollama.chat_model}</code> · embed <code>{health?.ollama.embed_model}</code></div>
          <div>Qdrant {health?.qdrant.ok ? "🟢" : "🔴"} <span className="muted">{health?.qdrant.url}</span></div>
          <div className="muted small">Models are set in config.toml (defaults are Beatrice's provisional picks).</div>
        </section>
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
              Allow cloud AI for <b>#{channel.name}</b>. Text from this chat may then be sent to a cloud provider <i>when you confirm a request</i>.
            </label>
          ) : <div className="muted">Open a chat to change its cloud opt-in.</div>}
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
    </div>
  );
}
