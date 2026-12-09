#!/usr/bin/env python3
"""Summarizer benchmark: old (090bb63, same summarizer as 02c576f) vs new,
same synthetic data, same mock Ollama latency model. Synthetic data only.

Latency model (estimates for qwen3.5:4b on an RTX 5060 8 GB):
  fixed overhead 150 ms per request, prefill 12 chars/ms (~3000 tok/s),
  decode 14 ms/token (~70 tok/s), every reply costs 350 output tokens
  (so old Markdown and new JSON replies cost the same to decode),
  2 parallel slots (OLLAMA_NUM_PARALLEL=2), each request 30% slower while
  both slots are busy.
"""
import os, sys, time, subprocess, shutil, sqlite3, json, signal

H = "/workspace/discord-analyzer-qa/round9/bench"
NEW = "/workspace/discord-analyzer/target/release/discord-analyzer"
OLD = f"{H}/old-src/target/release/discord-analyzer"
FX = os.environ.get("FX", f"{H}/fx/s1")
PORT = int(os.environ.get("PORT", "11477"))
env = {k: v for k, v in os.environ.items() if not k.startswith("DA_")}
env.update(DA_MOCK_LATENCY_MS=os.environ.get("LAT", "150"), DA_MOCK_PREFILL_CHARS_PER_MS=os.environ.get("PRE", "12"),
           DA_MOCK_TOKEN_MS=os.environ.get("TOK", "14"), DA_MOCK_SLOTS=os.environ.get("SLOTS", "2"),
           DA_MOCK_PARALLEL_PENALTY=os.environ.get("PEN", "0.3"), DA_MOCK_OUTPUT_TOKENS=os.environ.get("OUT", "350"))

mock = subprocess.Popen([NEW, "mock-ollama", "--bind", f"127.0.0.1:{PORT}"], env=env, stdout=open(f"{H}/mock.log", "w"), stderr=subprocess.STDOUT, start_new_session=True)
time.sleep(1)
results = []

def cfg(d, delay, conc):
    os.makedirs(d, exist_ok=True)
    p = f"{d}/config.toml"
    open(p, "w").write(f'''data_dir = "{d}/data"
tz_offset_minutes = 0
[ollama]
url = "http://127.0.0.1:{PORT}"
[qdrant]
url = "http://127.0.0.1:1"
[summarizer]
autostart = false
delay_ms = {delay}
concurrency = {conc}
''')
    return p

def summarize(name, binp, conf, d, log):
    t0 = time.time()
    r = subprocess.run([binp, "summarize", "--config", conf], env=env, capture_output=True, text=True)
    dt = time.time() - t0
    open(f"{d}/{log}", "w").write(r.stdout + r.stderr)
    db = sqlite3.connect(f"{d}/data/analyzer.sqlite")
    jobs = dict(db.execute("SELECT status, COUNT(*) FROM summary_jobs GROUP BY 1").fetchall())
    last = [l for l in r.stdout.splitlines() if l.startswith("summarized")]
    results.append({"name": name, "secs": round(dt, 1), "jobs": jobs, "line": last[-1] if last else r.stdout[-300:]})
    print(f"{name:20s} {dt:8.1f} s  jobs={jobs}  {last[-1][:150] if last else ''}", flush=True)

def run(name, binp, delay, conc):
    d = f"{H}/runs/{name}"
    shutil.rmtree(d, ignore_errors=True)
    conf = cfg(d, delay, conc)
    subprocess.run([binp, "import", "--config", conf, FX], env=env, capture_output=True, check=True)
    summarize(name, binp, conf, d, "summarize.log")
    return d, conf

try:
    which = sys.argv[1:] or ["old-default", "old-delay0", "new-conc1", "new-default"]
    plan = {"old-default": (OLD, 3000, 1), "old-delay0": (OLD, 0, 1), "new-conc1": (NEW, 0, 1), "new-default": (NEW, 0, 2)}
    for w in which:
        d, conf = run(w, *plan[w])
        if w == "new-default":
            db = sqlite3.connect(f"{d}/data/analyzer.sqlite")
            db.executescript("DELETE FROM summaries; DELETE FROM summaries_fts; UPDATE summary_jobs SET status='pending', attempts=0;")
            db.commit(); db.close()
            summarize("new-rerun-cached", NEW, conf, d, "rerun.log")
    json.dump(results, open(f"{H}/results.json", "w"), indent=1)
finally:
    os.killpg(mock.pid, signal.SIGTERM)
