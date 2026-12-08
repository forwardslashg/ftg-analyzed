import { useCallback, useEffect, useMemo, useState } from "react";
import { api, type CatalogResponse, type Settings } from "../api";

const TIMEZONES = [
  "America/Chicago", "America/New_York", "America/Denver", "America/Los_Angeles", "America/Anchorage", "Pacific/Honolulu",
  "UTC", "Europe/London", "Europe/Paris", "Europe/Berlin", "Asia/Tokyo", "Asia/Shanghai", "Australia/Sydney",
];

/** Local models, embedding size, day-boundary timezone and the default cloud provider. */
export function ModelSettings({ onSaved }: { onSaved?: () => void } = {}) {
  const [s, setS] = useState<Settings | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [msg, setMsg] = useState<string | null>(null);
  const [tz, setTz] = useState("");
  const [tzCustom, setTzCustom] = useState("");
  const [pendingTz, setPendingTz] = useState<{ tz: string; reason: string } | null>(null);
  const [chat, setChat] = useState("");
  const [chatCustom, setChatCustom] = useState("");
  const [dims, setDims] = useState("768");
  const load = useCallback(() => {
    api.settings().then((v) => {
      setS(v);
      setTz(TIMEZONES.includes(v.timezone.value) ? v.timezone.value : "__custom");
      setTzCustom(TIMEZONES.includes(v.timezone.value) ? "" : v.timezone.value);
      setChat(v.chat_model.options.includes(v.chat_model.value) ? v.chat_model.value : "__custom");
      setChatCustom(v.chat_model.options.includes(v.chat_model.value) ? "" : v.chat_model.value);
      setDims(v.embed.dimensions == null ? "native" : String(v.embed.dimensions));
    }).catch((e) => setErr(e.message));
  }, []);
  useEffect(load, [load]);

  const save = async (patch: Parameters<typeof api.saveSettings>[0], ok = "Saved") => {
    setErr(null); setMsg(null);
    try {
      const v = await api.saveSettings(patch);
      setS(v);
      setPendingTz(null);
      onSaved?.();
      const tc = v.timezone_change;
      setMsg(tc?.rebuilt ? `Saved. Summaries re-planned for ${v.timezone.value}: ${tc.summaries_removed ?? 0} old summaries removed.` : ok);
      return v;
    } catch (e: any) {
      setErr(e.message);
      throw e;
    }
  };

  const saveTz = async () => {
    const want = tz === "__custom" ? tzCustom.trim() : tz;
    if (!want || !s) return;
    try {
      await save({ timezone: want }, `Timezone set to ${want}`);
    } catch (e: any) {
      if (e.status === 409 || /rebuild summaries/i.test(e.message)) setPendingTz({ tz: want, reason: e.message });
    }
  };

  if (!s) return <section><h4>Models & timezone</h4><div className="muted">{err ?? "…"}</div></section>;
  const chatWant = chat === "__custom" ? chatCustom.trim() : chat;
  return (
    <>
      <section>
        <h4>Local models (Ollama)</h4>
        <div className="row wrap">
          <label>Chat model&nbsp;
            <select value={chat} onChange={(e) => setChat(e.target.value)} aria-label="Local chat model">
              {s.chat_model.options.map((o) => <option key={o} value={o}>{o}{o === "qwen3.5:4b" ? " (default)" : o === "qwen3.5:9b" ? " (alternative)" : ""}</option>)}
              <option value="__custom">other…</option>
            </select>
          </label>
          {chat === "__custom" && <input value={chatCustom} onChange={(e) => setChatCustom(e.target.value)} placeholder="model tag, e.g. qwen3:8b" aria-label="Custom chat model" />}
          <button disabled={!chatWant || chatWant === s.chat_model.value} onClick={() => save({ chat_model: chatWant }, `Chat model: ${chatWant}`)}>Save</button>
        </div>
        <div className="row wrap">
          <label>Embedding dimensions&nbsp;
            <select value={dims} onChange={(e) => setDims(e.target.value)} aria-label="Embedding dimensions">
              {["768", "512", "256", "128"].map((d) => <option key={d} value={d}>{d}{d === "768" ? " (default)" : ""}</option>)}
              <option value="native">model native</option>
              {!["768", "512", "256", "128", "native"].includes(dims) && <option value={dims}>{dims}</option>}
            </select>
          </label>
          <button disabled={dims === (s.embed.dimensions == null ? "native" : String(s.embed.dimensions))} onClick={() => save({ embed_dimensions: dims }, `Embedding dimensions: ${dims}`)}>Save</button>
          <span className="muted small">Model <code>{s.embed.model}</code>. Each size gets its own Qdrant collection; after changing it, run “Embed new messages” to fill the new one.</span>
        </div>
      </section>
      <section>
        <h4>Day / week / month timezone</h4>
        <div className="muted small">Stats and summaries split days, weeks and months at midnight in this timezone (daylight saving included). Default: America/Chicago.</div>
        <div className="row wrap">
          <select value={tz} onChange={(e) => setTz(e.target.value)} aria-label="Timezone">
            {TIMEZONES.map((t) => <option key={t} value={t}>{t}</option>)}
            <option value="__custom">other IANA zone…</option>
          </select>
          {tz === "__custom" && <input value={tzCustom} onChange={(e) => setTzCustom(e.target.value)} placeholder="e.g. Europe/Madrid" aria-label="Custom timezone" />}
          <button onClick={saveTz}>Save timezone</button>
          <span className="muted small">Current: <b>{s.timezone.value}</b> ({s.timezone.source})</span>
        </div>
        {s.summaries_timezone_mismatch && (
          <div className="warn small">Existing summaries were planned in <b>{s.summaries_timezone}</b>, but the timezone is <b>{s.timezone.value}</b>. Rebuild them so day boundaries match.</div>
        )}
        {pendingTz && (
          <div className="warn" role="alertdialog" aria-label="Rebuild summaries?">
            <div>{pendingTz.reason}</div>
            <div className="row">
              <button className="danger" onClick={() => save({ timezone: pendingTz.tz, rebuild_summaries: true }).catch(() => {})}>Change to {pendingTz.tz} and rebuild summaries</button>
              <button onClick={() => { setPendingTz(null); setErr(null); load(); }}>Keep {s.timezone.value}</button>
            </div>
          </div>
        )}
      </section>
      <CloudModelSettings s={s} onSaved={(v) => { setS(v); onSaved?.(); }} />
      {err && <div className="error small">{err}</div>}
      {msg && <div className="muted small">{msg}</div>}
    </>
  );
}

/** Default cloud provider + searchable model catalog (cached on disk). */
function CloudModelSettings({ s, onSaved }: { s: Settings; onSaved: (s: Settings) => void }) {
  const providers = useMemo(() => {
    const list = [...s.cloud.providers];
    list.sort((a, b) => (a.name === s.cloud.default_provider ? -1 : b.name === s.cloud.default_provider ? 1 : a.name.localeCompare(b.name)));
    return list;
  }, [s]);
  const [prov, setProv] = useState(s.cloud.default_provider);
  const [cat, setCat] = useState<CatalogResponse | null>(null);
  const [q, setQ] = useState("");
  const [manual, setManual] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const p = providers.find((x) => x.name === prov);
  const loadCat = useCallback((refresh: boolean, query = "") => {
    api.cloudModels({ provider: prov, q: query, refresh }).then(setCat).catch((e) => setErr(e.message));
  }, [prov]);
  useEffect(() => { setCat(null); setManual(""); loadCat(false); }, [loadCat]);
  useEffect(() => {
    const t = setTimeout(() => loadCat(false, q), 200);
    return () => clearTimeout(t);
  }, [q, loadCat]);
  const choose = async (model: string) => {
    setErr(null); setBusy(true);
    try {
      const v = await api.saveSettings({ cloud_models: { [prov]: model } });
      onSaved(v);
    } catch (e: any) { setErr(e.message); } finally { setBusy(false); }
  };
  const shown = cat?.models.slice(0, 200) ?? [];
  return (
    <section>
      <h4>Cloud AI provider & model</h4>
      <div className="muted small">
        Cloud stays <b>{s.cloud.enabled ? "ON" : "OFF"}</b> unless <code>cloud.enabled = true</code> in config.local.toml. Even then each chat must be opted in and every request confirmed.
        Picking a provider or model here sends nothing.
      </div>
      <div className="row wrap">
        <label>Default cloud provider&nbsp;
          <select value={s.cloud.default_provider} aria-label="Default cloud provider" onChange={(e) => api.saveSettings({ cloud_default_provider: e.target.value }).then(onSaved).catch((e) => setErr(e.message))}>
            {providers.map((x) => <option key={x.name} value={x.name}>{x.name}{x.name === "featherless" ? " (Featherless AI)" : ""}</option>)}
          </select>
        </label>
        <label>Edit model for&nbsp;
          <select value={prov} onChange={(e) => setProv(e.target.value)} aria-label="Provider to edit">
            {providers.map((x) => <option key={x.name} value={x.name}>{x.name}</option>)}
          </select>
        </label>
      </div>
      {p && (
        <div className="small">
          Current model for <b>{p.name}</b>: <code>{p.model || "(none)"}</code> · key: {p.key_configured ? "configured" : <span>not set (env <code>{p.api_key_env}</code> or <code>[cloud.keys]</code> in config.local.toml)</span>}
        </div>
      )}
      <div className="row wrap">
        <input className="grow" value={q} onChange={(e) => setQ(e.target.value)} placeholder="Search models…" aria-label="Search cloud models" />
        <button disabled={busy || !s.cloud.enabled} title={s.cloud.enabled ? undefined : "Cloud AI is off"} onClick={() => { setBusy(true); api.cloudModels({ provider: prov, q, refresh: true }).then(setCat).catch((e) => setErr(e.message)).finally(() => setBusy(false)); }}>
          Load model list from {prov}
        </button>
      </div>
      {!s.cloud.enabled && (
        <div className="muted small" data-testid="catalog-disabled">
          “Load model list” is disabled because cloud AI is off: downloading the list is a request to {prov}. Turn on <code>cloud.enabled</code> in config.local.toml to use it, or type a model id below.
        </div>
      )}
      {cat?.note && <div className="warn small">{cat.note}</div>}
      {cat && cat.source !== "none" && (
        <div className="muted small">
          {cat.total} models cached{cat.fetched_at ? ` · loaded ${new Date(cat.fetched_at).toLocaleString()}` : ""}{cat.stale ? " · older than a day, reload to refresh" : ""}
        </div>
      )}
      {shown.length > 0 && (
        <ul className="model-list" aria-label="Cloud models">
          {shown.map((m) => (
            <li key={m.id}>
              <button className={`model-pick ${p?.model === m.id ? "active" : ""}`} disabled={busy} onClick={() => choose(m.id)} title="Use this model">
                <code>{m.id}</code>
                {m.context_length ? <span className="muted small"> · {(m.context_length / 1024).toFixed(0)}k ctx</span> : null}
                {m.available_on_current_plan === false ? <span className="muted small"> · not on your plan</span> : null}
              </button>
            </li>
          ))}
        </ul>
      )}
      <div className="row wrap">
        <input className="grow" value={manual} onChange={(e) => setManual(e.target.value)} placeholder="Or type any model id, e.g. Qwen/Qwen3-8B" aria-label="Manual cloud model id" />
        <button disabled={busy || !manual.trim()} onClick={() => choose(manual.trim())}>Use this model id</button>
      </div>
      {err && <div className="error small">{err}</div>}
    </section>
  );
}
