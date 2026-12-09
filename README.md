# discord-analyzer

A local analyzer for your own DiscordChatExporter (DCE) exports. You get a Discord-looking web UI with these parts:

- **Browse** chats.
- **Hybrid search:** keyword plus semantic search, merged with RRF.
- **Ask** questions about your chats, with answers that cite the messages they used. **Fast** answers from one search and streams; **Smart** plans, runs several tool steps (searches, summaries, stats, context) on `qwen3.5:9b` and shows its thinking.
- **Daily, weekly and monthly summaries** with topics, key events, who said what and quotes, each citing the message it came from; also written as Markdown files.
- **Stats:** activity, heatmaps, authors, words, emojis, reply and response times, and AI-written narratives.

Everything runs on your machine by default: Rust (axum) + SQLite FTS5 + Qdrant (native binary) + Ollama on your GPU.
Cloud AI providers are **off by default**. You turn them on per chat, and you confirm each request.

> Status: first working draft. See [What's done / stubbed](#whats-done--whats-stubbed).

## Install on your PC (CachyOS)

The target repo is `https://github.com/forwardslashg/ftg-analyzed.git` (private). If you got the code as a git bundle instead, see [From a bundle](#from-a-bundle) below.

```bash
# 1. Get the code
git clone https://github.com/forwardslashg/ftg-analyzed.git
cd ftg-analyzed

# 2. Install everything (idempotent: safe to re-run)
./setup.sh            # pacman deps, rustup, ollama-cuda + systemd env, Qdrant binary,
                      # secrets, config.toml, pulls qwen3.5:4b + embeddinggemma-2, release build + frontend

# 3. Import your DiscordChatExporter exports (streaming, resumable, dedupes by content)
./run.sh import /home/slash/Downloads/projectGoon/exports

# 4. Build the semantic index (Ctrl-C safe, resumes)
./run.sh bench-embed  # optional: estimates how long the full run takes
./run.sh embed

# 5. Start the app
./run.sh serve        # open http://127.0.0.1:8484
```

Summaries are generated in the background by `serve` (throttled, resumable). `./run.sh status` shows progress.

**Defaults** (all can be changed in **Settings** in the UI):

| setting | default | alternative |
|---|---|---|
| local chat / RAG / summaries | `qwen3.5:4b` | `qwen3.5:9b` |
| embedding dimensions | 768 (`embeddinggemma-2:270m`) | 512 / 256 / 128 / model native |
| day / week / month boundaries | `America/Chicago` | any IANA timezone |
| default cloud provider | Featherless AI | OpenAI, Anthropic, Gemini, xAI, OpenRouter |

If you change the timezone in Settings and existing summaries were built with different day boundaries, Settings asks before rebuilding them (it removes the affected summaries and re-queues their jobs). From the command line: `./run.sh summarize --rebuild-tz`.

### Featherless AI key (optional, cloud stays off)

Cloud AI is **off by default**. To make Featherless available at all:

1. Get a key at <https://featherless.ai/account/api-keys>.
2. Put it in git-ignored `config.local.toml` (create it from `config.local.example.toml`):

   ```toml
   [cloud]
   enabled = true

   [cloud.keys]
   featherless = "paste-your-key-here"
   ```

   ```bash
   chmod 600 config.local.toml
   ```

   Or export `FEATHERLESS_API_KEY` in the shell that runs `./run.sh serve` (env wins over the file). Never put keys in `config.toml`; the app refuses to start if you do.
3. In **Settings → Cloud AI provider & model**, pick the default cloud provider (Featherless) and a model. **Load model list from featherless** downloads the catalogue from `GET https://api.featherless.ai/v1/models` (all active models, paged) and caches it in `data/cache/` for a day. You can search it, or type any model id by hand. The list is only downloaded while `cloud.enabled = true`, because it is still a request to a cloud service (it sends no chat text).
4. Allow cloud AI for a chat with the per-chat toggle, and confirm every request in the red "leaves your machine" dialog.

### From a bundle

```bash
git clone discord-analyzer.bundle ftg-analyzed && cd ftg-analyzed
git remote set-url origin https://github.com/forwardslashg/ftg-analyzed.git
./setup.sh
```

## Quick start (Arch / CachyOS)

```bash
git clone https://github.com/forwardslashg/ftg-analyzed.git && cd ftg-analyzed
./setup.sh                          # idempotent: pacman deps, rustup, ollama-cuda + systemd env,
                                    # Qdrant binary, secrets, config, models, release build
./run.sh import ~/path/to/exports   # streaming + resumable; re-running only imports what changed
./run.sh bench-embed                # times 5k messages and estimates the full embedding run
./run.sh embed                      # builds the semantic index (Ctrl-C safe, resumes)
./run.sh serve                      # http://127.0.0.1:8484
```

`setup.sh` options:
- `--no-system` skips pacman, systemd and sudo.
- `--no-models` skips `ollama pull`.

**GPU check:** while embedding or summarizing, `ollama ps` must show `100% GPU`.
If it shows a CPU/GPU split, the model doesn't fit in VRAM:
- Close other GPU apps.
- Stay on `qwen3.5:4b`.
- Make sure the NVIDIA driver is recent. Newer cards such as Blackwell need a current driver and CUDA 12.8+.

### run.sh commands

| command | what it does |
|---|---|
| `serve` (default) | starts Qdrant if it isn't running, checks Ollama, serves the UI and API on 127.0.0.1:8484; the summarizer worker runs in the background |
| `import <paths..> [--force]` | imports `.json` / `.csv` DCE files or folders (recursive) |
| `embed [--rebuild] [--retry-skipped]` | chunks new messages and embeds them into Qdrant (resumable; append-only; see "Embedding limits and resume" below). Plain `./run.sh embed` talks to the real Ollama on :11434; when testing against `mock-serve`, set `DA_OLLAMA_URL=http://127.0.0.1:11435` (mock-serve prints the exact line) |
| `summarize [--pause\|--resume\|--plan-only\|--rebuild-tz]` | runs the summarizer in the foreground, toggles the persistent pause flag, or re-plans summaries for the current timezone. Ctrl-C cancels the requests in flight; finished pieces are cached, so the next run continues |
| `summarize --cancel` | stops the model requests in flight now (also inside a running `serve`) and pauses; `--resume` continues |
| `summarize --all` / `--queue` / `--prioritize <id,id>` | queues every chat (most recent first), prints the queue with progress and ETA, or moves chats to the front. Same as the queue in the Summaries tab |
| `summarize --upgrade` | re-queues summaries written before the structured format (nothing is redone unless you run this or press the button in the Summaries tab) |
| `summarize --retry-failed` | "Retry failed": summary jobs that ended in `error` go back to pending with attempts reset. A stored loop escalation is kept, so the retries start with the escalated settings. Running jobs are not touched. It does not unpause a paused summarizer; if it is paused, the message says so ("… the summarizer is paused, resume to run them"). Same as the "Retry failed" button in the Summaries tab (`POST /api/summarizer/retry-failed`) |
| `status` | counts, embedding progress, summary job states |
| `delete-chat <channel_id>` | removes a chat everywhere: Qdrant (both collections), SQLite, FTS, chunks, summaries and their files, jobs, import records and the cloud opt-in; then VACUUMs |
| `bench-embed [--sample 5000]` | measures embedding throughput and projects the time for the full run |
| `gen-fixture --out DIR [--set-scale N] [--size-mb N]` | writes **synthetic** DCE exports |
| `gen-fixture` note | The generated fixture is a snapshot: its "today"/"yesterday" QA messages (in #general) get the dates of the day `gen-fixture` ran. If you generate it on an earlier day, rerun `gen-fixture` and re-import to see "Today at"/"Yesterday at". |
| `mock-serve` | no GPU needed: runs a fake Ollama on :11435, embeds, then serves (for testing and demos). A mock Ollama already on :11435 is reused only if it reports this build's mock version; a stale one is restarted only if this checkout's `run.sh` started it (recorded in `data/mock-ollama.pid`). Otherwise `mock-serve` stops with a message; use `DA_MOCK_PORT=<port>` to pick another port. It checks that the serve port (`server.bind`, default 8484) is free before starting the mock. To test the embedder's recovery, start the mock with `DA_MOCK_MAX_INPUT_CHARS=<n>` (answers 413 to any `/api/embed` input longer than n characters) and/or `DA_MOCK_REJECT_MARKER=<text>` (413 for any input containing it). When it exits it stops the mock it started (not a reused one); set `DA_KEEP_MOCK=1` to leave it running |
| `qdrant` / `stop` | starts the bundled Qdrant; `stop` stops only the Qdrant that this `run.sh` started (the pid in `data/qdrant/qdrant.pid` must be a live qdrant using this repo's `data/qdrant/config.yaml`) |
| `prune [--yes]` | lists this app's unused Qdrant collections (older embedding models or dimensions); `--yes` drops them (also in Settings → Old Qdrant collections) |

## Architecture

```
DCE .json/.csv ──stream──▶ importer ──batched upserts──▶ SQLite (WAL)
                                                         ├─ messages / authors / channels / guilds
                                                         ├─ messages_fts (FTS5, external content, triggers)
                                                         ├─ chunks (message + window chunks), import_files (resume)
                                                         └─ summary_jobs / job_deps / worker_state
chunks ──batched /api/embed──▶ Ollama (embeddinggemma-2) ──▶ Qdrant {prefix}_{model}_messages / _windows
query ──▶ FTS5 BM25 ┐
       ──▶ Qdrant windows ├─ RRF (k=60) + filters ──▶ /api/search, and RAG context for /api/ask
       ──▶ Qdrant messages ┘
Ask: Fast = retrieve + stream; Smart = plan ─▶ tool steps (search/summaries/stats/context) ─▶ streamed answer, over SSE
summarizer worker (N concurrent, queue, pause/cancel, cache) ──▶ Ollama ──▶ data/summaries/<guild>/<channel>/{day,week,month}/*.md
axum server (127.0.0.1 only) ──▶ /api/* + React/Vite SPA (frontend/dist)
```

- **Importer** (`src/import`)
  - JSON is parsed by a small streaming scanner (`src/import/scan.rs`). Each element of `messages[]` goes straight to a batched writer, so the whole file is never in memory, and a single message element over 8 MB is skipped while streaming instead of being buffered.
    - Measured on a 60 MB, 103k-message synthetic file: 5.5 s in a debug build, with RSS growth of about 39 MB.
    - If the header comes *after* `messages[]`, a second pass handles it.
  - CSV support covers DCE CSV. Guild, channel and id come from the DCE filename. Rows that duplicate a JSON-imported message are skipped.
  - **Idempotent:** messages are upserted by id.
  - **Resumable:** `import_files` stores a fingerprint (size + mtime + sha256 of the first and last 64 KB) and `messages_done`, which is committed with each batch. An interrupted import skips what it already wrote. An unchanged file is skipped entirely.
  - **Limits:**
    - content is capped at 64 KB per message
    - arrays are capped at 200 per message
    - files are capped at 8 GiB
    - JSON depth is capped at 128
    - paths are canonicalized and must stay under the import root (symlink escapes are rejected)
- **Why SQLite FTS5 over tantivy**
  - One file, no second store to keep in sync.
  - Keyword index updates are transactional with the message upserts (triggers), so a crash can't leave them out of step.
  - Filters (chat, author, date, attachments) are plain SQL joins.
  - `delete-chat` is one transaction.
  - BM25 ranking is built in. For ~700k short messages FTS5 is fast (milliseconds), so tantivy's extra speed and features don't pay for a second index. This can be revisited if fuzzy or typo-tolerant search becomes a must.
- **Chunking** (`src/chunks.rs`)
  - "message" points: one per non-system message.
  - "window" points: sessions split at gaps longer than 30 min; up to 10 messages or 1,600 chars; 2 messages of overlap.
  - Replies get a `↩ author: parent…` prefix (200 chars) so the context survives.
  - Settings are hashed into `chunker_sig`. If you change them, `embed` asks you to run `--rebuild`.
- **Qdrant** (`src/qdrant.rs`, over REST)
  - Cosine distance; vectors on disk; int8 scalar quantization kept in RAM.
  - Payload indexes are created *before* loading: kind, guild_id, channel_id, author_ids, is_bot, ts, ts_start, ts_end, has_attachments.
  - Bulk mode: `indexing_threshold=0` while loading, then back to 10000, then wait for green.
  - Sends an API key. Refuses non-loopback URLs unless `allow_remote = true`.
  - The query embedding must come from the same model and dimension as the index, or search falls back to keyword-only with a warning.
- **Search** (`src/search.rs`)
  - RRF over three lists: semantic windows, semantic messages and FTS5.
  - Keyword or message hits that fall inside a window also boost that window.
  - Filters: chat, author, date range, has-attachment.
  - Degrades to keyword-only if Ollama or Qdrant is down.
- **RAG** (`src/rag.rs`): retrieves the top windows, numbers them `[1]…[n]`, and the answer links each `[n]` back to the messages (click to jump).
- **Summarizer** (`src/summarizer.rs`, prompt version `sum-v2.1`)
  - Jobs live in SQLite (`summary_jobs`, `job_deps`); the summarize-all order lives in `summary_queue`.
  - Claim is an atomic `UPDATE … RETURNING`, in queue order, skipping held chats.
  - **Hierarchical map-reduce with structured JSON.** A day is split into conversation sessions (a quiet gap of `session_gap_secs`), small sessions are batched up to `batch_min_chars`, and no piece is over `max_input_chars`. Pieces are summarized concurrently (map), then merged (reduce). Weeks roll up days; months roll up weeks. The model answers in a JSON schema (`overview`, `topics`, `events`, `people`, `quotes`, `tone`); every event and quote cites a message id (`m123`), invented ids are dropped, and the UI turns them into links that jump to the message.
  - **Fewer calls:** days with ≤ 3 messages and < 40 characters are summarized without the model; a week or month with a single active child reuses that child's summary.
  - **Cache:** every model call is cached by sha256(prompt version, model, prompt) in `summary_cache`, so a cancelled, crashed or repeated run never pays twice for the same piece.
  - **Concurrency:** one semaphore of `concurrency` slots shared by all jobs and pieces (match it to `OLLAMA_NUM_PARALLEL`). `delay_ms` is now 0 by default.
  - **Pause / resume / cancel** from the UI or the CLI. Cancel aborts the requests in flight; their jobs go back to pending without using up an attempt. It yields while embedding runs and while a Smart answer is running.
  - **ETA** from the measured average job time (`summary_jobs.duration_ms`) and the concurrency.
  - Each job stores an input signature, so new messages re-queue only that day plus its week and month.
  - Jobs left `running` after a crash are re-queued on startup. Failures retry up to `max_attempts`.
  - `.md` files are written atomically (temp file + rename).
  - **Local by default.** It uses a cloud provider only when `[summarizer] use_cloud = true`, `[cloud] enabled = true` and the chat is opted in.
- **Stats** (`src/stats.rs`)
  - activity per day, week or month
  - hour × weekday heatmap (local timezone)
  - top authors
  - words (with a stopword list) and emojis (unicode + custom)
  - reply pairs
  - response times between different authors
  - per-chat and per-person views via filters
  - "Narrative" sends **only the aggregate numbers** to the LLM, never message text
- **Ask** (`src/agent.rs`, `POST /api/ask/stream`, server-sent events)
  - **Fast:** one hybrid retrieval, then the answer streams token by token (`qwen3.5:4b`, no thinking).
  - **Smart:** an agent loop. The model returns one JSON step at a time (`thought`, `action`, `args`) and gets the tool result back: `search` (it rewrites the query and can filter by chat, author or dates), `summaries`, `stats`, `context` (messages around one), then `answer`. At most `smart_max_steps` steps; when the budget runs out it answers with what it has. Sources are numbered across all steps, and the final answer cites them `[n]`.
  - Events: `meta`, `plan`, `step`, `thinking`, `token`, `sources`, `warning`, `done`, `error`.
  - **Stop** (`POST /api/ask/cancel/{run}`, or closing the stream) cancels the loop and aborts the Ollama request.
  - Conversations are kept in SQLite (`conversations`, `conv_messages`) with rename, delete, regenerate and thumbs feedback.
  - Cloud only through `privacy::gate`: cloud enabled, the chat opted in, and confirmed for the request.
- **Frontend** (`frontend/`): React 19 + Vite + TS, lucide icons. Tabs: Chat, Search, Ask, Summaries, Stats, Settings.
  - Navigation: quick switcher (Ctrl/Cmd-K), jump to a date, jump to any cited message (it loads the page around it if it isn't loaded, scrolls and highlights it), Alt+↑/↓ between chats.
  - Search operators `from:` `in:` `has:attachment` `after:` `before:` `on:` `during:` become removable filter chips.
  - Press `?` for all keyboard shortcuts.
  - Markdown is rendered to React nodes; there is no `innerHTML`.
  - Links are http(s) only and use `rel=noreferrer`.

## Using the UI

**Keyboard shortcuts** (press `?` in the app for this list):

| keys | what |
|---|---|
| Ctrl-K (Cmd-K on a Mac) | quick switcher: type part of a chat, DM or view name, Enter opens it |
| `/` | go to Search and focus the box |
| Alt+↑ / Alt+↓ | previous or next chat |
| Enter / Shift+Enter | send a question / new line (Ask) |
| Esc | stop the answer that is streaming, or close a dialog |
| `?` | show the shortcuts |

**Common flows in fewer clicks:**
- Every citation (Ask chips and `[n]`, summary citation chips, which show the cited message's author and date, search results) opens the chat at that message, loads it if needed, and highlights it.
- The calendar button next to the chat name jumps to a date; "Jump to present" returns.
- In Search, type `from:alice in:#general has:attachment during:2024-03 pizza`; the operators turn into chips you can remove with one click. Each new search from the box replaces the previous operator chips (a plain query clears them); filters you set in the filter bar stay. "Clear all" removes every chip. Date operators use the app's timezone.
- In Summaries, "Summarize all" queues every chat; reorder with the arrows, hold a chat, pause, resume or cancel, and see the ETA.
- On the Ask tab the sidebar becomes your question history (rename, delete). The composer has the Fast/Smart switch and a filter button to limit a question to a chat, author or dates.

## Design

The UI was redesigned in round 9 with **unslop by Damir Sokolovsky (@heydamir), CC BY 4.0**, a guide for removing the generic machine-made look: one graphite ramp, one muted accent (`#9b94e8`), 8% hairlines, three radii (4/8/12), one easing curve, lucide icons at 16 px with 1.5 stroke, sentence case, tabular numbers, keycaps for shortcuts, no emoji or exclamation marks in the interface. It still looks and behaves like Discord (servers, channels, members, message grouping). The tokens and the reasoning are at the top of `frontend/src/styles.css`.

## Privacy: what leaves your machine, and when

**By default: nothing.** Here is what keeps it that way:

- Ollama and Qdrant URLs must be loopback (`127.0.0.1`, `localhost`, `::1`) unless you set `allow_remote = true` for that service.
- The server only binds to loopback. It returns 421 for any Host header other than 127.0.0.1, localhost or ::1, which blocks DNS rebinding.
- Writes need an `x-da-client` header and a same-origin `Origin`. CORS is never opened.
- CSP is `default-src 'self'; img-src 'self' data:; connect-src 'self'`.
- **Remote media is not loaded.** Avatars and attachments from `cdn.discordapp.com` would reveal your IP to Discord, so they're replaced with placeholders. Local files exported with `--media` are served from disk. Set `[media] load_remote = true` to opt in.
- **Cloud AI** (Featherless AI, the default, plus OpenAI, Anthropic, Gemini, xAI, OpenRouter) is used only when **all** of these are true. One function, `privacy::gate`, checks them for every outbound AI call:
  1. `[cloud] enabled = true` (the master switch, off by default)
  2. that provider's key is present (env or `config.local.toml`)
  3. the chat is opted in (Settings → per-chat toggle, stored in SQLite)
  4. the request carries `confirm_cloud: true`. The UI shows a red "leaves your machine" confirmation every time, and replies carry a Local/Cloud badge.

  Earlier turns of the same conversation, cloud or local, are only included in a cloud prompt if the chats that turn could draw on are known and all opted in and in the current scope. Each saved answer records the union of its own reach and the reach of the earlier turns that went into its prompt (since schema v7; older answers count as unknown), so a later, narrower answer cannot carry broader earlier text forward, and a chat that is opted out later is no longer re-sent through history. Otherwise the turn is left out and the answer shows a short notice.
  Retrieval for a cloud request is restricted to opted-in chats, so a non-opted chat can never be mixed in. Smart mode's tools are restricted the same way. Summaries use cloud only with `[summarizer] use_cloud = true`, and only for opted-in chats. Tests assert zero outbound calls with the default config.
- **Keys**
  - Keys come from env vars (`FEATHERLESS_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `XAI_API_KEY`, `OPENROUTER_API_KEY`, `QDRANT_API_KEY`) or from git-ignored `config.local.toml`, which must be `chmod 600`. Keys in `config.toml` are rejected.
  - Keys are held in a zeroize-on-drop `Secret` type whose Debug/Display print `[REDACTED]`.
  - Error bodies and logs go through `redact()`, which masks known keys and common key patterns (`sk-…`, `xai-…`, `AIza…`, Bearer tokens).
- **Data at rest**
  - `data/` and its subfolders are `chmod 700`; the DB is `600`.
  - `data/` and `config.local.toml` are git-ignored.
  - `delete-chat` deletes a chat everywhere and VACUUMs.

## Security hardening (review fixes)

Fixed after the security review of commit `98439cf`. Each item has a regression test.

- **M1 `/api/media`:** only serves files inside an import root that the user actually passed and that imported successfully. The root is recorded in SQLite (`import_files.root`, `import_roots`). Both the candidate and the root are canonicalized, so symlink escapes are refused. An export-supplied `localPath` is ignored; `localPath` is only derived from a safe relative, non-remote attachment url. A `localPath` whose url is remote (`http://`, `https://`, `//`) is treated as remote. Responses are limited to an image/audio/video type allowlist with `nosniff`.

  **Round 2 (duplicate-content imports):** importing an identical copy from another folder no longer records that folder as a media root. `/api/media` now checks each attachment against the roots of the successful imports of **its own channel** (`import_roots` joined with `import_files.channel_id`), not the union of all roots. Tests cover the duplicate case (including a legacy row whose hash is backfilled), a root from another channel, prefix siblings (`exports` vs `exports-evil`), encoded `..`, and Windows/UNC paths.
  **Round 4:** schema v3 runs once per database. It rebuilds `import_roots` from scratch from `import_files.root` of successful imports, which removes stale roots left by the a2e1f80 duplicate bug. A root is kept only if it is absolute and canonical, not `/`, and has no `.` or `..` components. Each message records the import that wrote it (`messages.import_path`), and `/api/media` checks the attachment against that import's root only. So a different export that claims an existing channel id can serve only the attachments it wrote itself. Older messages are linked to their import only when their channel has exactly one successful import. Otherwise they keep the per-channel check.
- **Legacy attachments that now return 404:** in old databases, a message without recorded provenance (`messages.import_path` NULL or '') whose channel was imported from several folders gets no local media. To restore it, delete the chat (Settings → Delete chat, or `./run.sh delete-chat <channel_id>`) and import the original export again. The re-import records provenance for each message.
- **Old databases:** the migrations backfill `import_roots` from `import_files.root` of successful imports. Imports from drafts that never recorded a root get none, so their local media returns 404 until that export is imported again (an "unchanged" re-import records the root).
- **Catalog cache:** written atomically and privately: a temp file created with `create_new` and mode 600, then renamed into place, so a planted symlink is never followed or written through.
- **L1:** `Ollama::health()` applies the loopback guard.
- **L2:** loopback checks parse the URL with the `url` crate, accept only http(s), reject URLs with a username or password (`http://localhost:80@host/`), and check the parsed host.
- **L3:** delete-chat removes `*.md.tmp` files and emptied summary folders.
- **L4:** the Vite dev server runs with `server.cors: false` and no longer strips `Origin`, and it forwards the browser's Host.
- **L5:** each JSON message element is capped (8 MB) while streaming.
- **L6:** every outbound HTTP client (Qdrant, Ollama, cloud providers, model catalog) uses `redirect(Policy::none())` and ignores environment proxies, so `api-key` / `x-api-key` / `x-goog-api-key` / Bearer headers can't be carried to another host.
- **I1:** delete-chat clears the chat from every embedding model's Qdrant collections. **I2:** reply parents resolve only within the same channel. **I3:** the cloud confirmation for the stats narrative lists the author names and top words it will send. **I4:** summary folders are 700 and files 600. **I5:** static files can't escape `frontend/dist` through symlinks. **I6:** `run.sh` passes the Qdrant key to curl on stdin (`-H @-`), not on the command line. **I7:** the Host check is case-insensitive. **swap (d):** an `api_key` under `[cloud.providers.*]` in `config.toml` is refused.
- Bad query strings and bodies (for example filter values) return JSON `{"error": "…"}` with a readable message instead of raw serde text; 413/415 are kept for oversized or non-JSON bodies. `messages?limit=abc` and `/api/messages/abc` too. `has_attachment` accepts only `true` or `false`.
- `run.sh stop` only stops the Qdrant started by this `run.sh` (see the command table).

## Config

Copy `config.example.toml` → `config.toml` (setup.sh does this). Secrets go in `config.local.toml`; see `config.local.example.toml`.

Env overrides: `DA_OLLAMA_URL`, `DA_QDRANT_URL`, `DA_DATA_DIR`, `DA_BIND`, `DA_EMBED_MAX_CHARS` (default 4000), `DA_EMBED_CONTEXT_TOKENS` (default 2048), `DA_SMART_MODEL`, `DA_SMART_NUM_CTX`, `DA_SUMMARIZER_CONCURRENCY`; see "Embedding limits and resume".

**Upgrading an existing `config.toml`:** it is not overwritten by `git pull`. Older copies have `concurrency = 1` and `delay_ms = 3000` under `[summarizer]`, which override the new defaults and keep the summarizer slow. Change them to `concurrency = 2` and `delay_ms = 0` (or delete both lines), lower `max_input_chars` to `12000`, and copy the new `[ask]` section from `config.example.toml` if you want to change the Smart settings. Database migrations run automatically on start.

**Model defaults** (decided by Slash, Dec 2026; switchable in Settings):

| role | default | alternate |
|---|---|---|
| chat / RAG / summaries / Ask Fast | `qwen3.5:4b` (Q4_K_M), `think=false`, `num_ctx=16384` | `qwen3.5:9b` (tighter on 8 GB) |
| Ask Smart | `qwen3.5:9b` (Q4_K_M), thinking on, `num_ctx=8192` | `qwen3.5:4b` (`smart_model`), or a cloud model for opted-in chats |
| embeddings | `embeddinggemma-2:270m` (Q8_0), 768 dims (Matryoshka → 512 possible), doc/query prefixes | `qwen3-embedding:0.6b` |

- Ollama needs to be ≥ 0.40.4 for embeddinggemma-2.
- `setup.sh` writes the systemd override:
  `OLLAMA_HOST=127.0.0.1:11434 OLLAMA_FLASH_ATTENTION=1 OLLAMA_KV_CACHE_TYPE=q8_0 OLLAMA_CONTEXT_LENGTH=16384 OLLAMA_NUM_PARALLEL=2 OLLAMA_MAX_LOADED_MODELS=2`
  (`OLLAMA_NUM_PARALLEL` was 1 before round 9; re-run `./setup.sh` or edit it by hand, see below.)
- Changing the embed model or dims creates a *new* pair of collections, named by model and dims, so the old index isn't corrupted. Then run `./run.sh embed`.

### Recommended Ollama environment (8 GB GPU)

```bash
sudo systemctl edit ollama     # then, under [Service]:
#   Environment="OLLAMA_FLASH_ATTENTION=1"
#   Environment="OLLAMA_KV_CACHE_TYPE=q8_0"
#   Environment="OLLAMA_CONTEXT_LENGTH=16384"
#   Environment="OLLAMA_NUM_PARALLEL=2"
#   Environment="OLLAMA_MAX_LOADED_MODELS=2"
sudo systemctl restart ollama
ollama pull qwen3.5:9b         # for Smart mode (about 6.5 GB download, estimate)
```

`./setup.sh` writes exactly this override and pulls the models listed by `discord-analyzer models` (which now includes the Smart model).

### VRAM math (estimates)

| | weights (Q4_K_M) | KV cache (q8_0) | total |
|---|---|---|---|
| `qwen3.5:4b`, 2 slots × 16k context | ≈ 3.4 GB | ≈ 1 GB | ≈ 4.5 GB |
| `qwen3.5:9b`, 1 request × 8k context | ≈ 5.6 GB + 0.9 GB vision projector | ≈ 32 KB/token → ≈ 0.26 GB | ≈ 7.2 GB incl. ~0.4 GB compute buffers |
| `embeddinggemma-2:270m` | ≈ 0.3 GB | small | ≈ 0.4 GB |

So the 4b with two parallel slots (summarizer `concurrency = 2`) fits comfortably, but the 9b and the 4b do not fit in 8 GB together. That is why, by default, Smart mode first unloads the 4b (`keep_alive: 0`) and the summarizer yields until the Smart answer is done (`unload_chat_model_for_smart`, `pause_summarizer_for_smart`). The next Fast question or summary loads the 4b again (a few seconds). Only qwen3.5's attention layers keep a KV cache, which is why the per-token figure is small; these numbers are estimates, not measurements on your card. If `ollama ps` shows a CPU/GPU split during Smart answers, set `smart_num_ctx = 4096`, or `smart_model = "qwen3.5:4b"`.

**Benchmark.** On the same synthetic data and a mock latency model, the new defaults finish a full run in 274 s against 525 s for the old defaults (1.9x), and a repeat run costs 0.3 s thanks to the cache; at equal concurrency the new code makes more calls (81 vs 64) and is not faster. Method and caveats: `docs/summarizer-benchmark.md`.

### Fast vs Smart

| | Fast | Smart |
|---|---|---|
| model | `qwen3.5:4b`, no thinking | `qwen3.5:9b`, thinking on |
| retrieval | one hybrid search (top 10) | up to 8 steps: rewritten searches with filters, summaries, stats, context around a message |
| first token | about 1–2 s on an 8 GB card [estimate] | after the plan and tool steps, typically 20–60 s [estimate] |
| good for | "what did X say about Y", finding a message | "how did the plan change over the month", "who argued about what", counts plus examples |

Smart is better when the answer needs several searches or numbers (it can ask for stats and summaries and look at the context around a hit); Fast is better when one search finds it. Both cite messages the same way. The latency numbers above are estimates from the mock latency model and typical 8 GB throughput, not measurements on real models.

**Throughput:** for ~694k messages, Beatrice's estimate is **1–3 h [estimate]** on an 8 GB GPU. Measure yours with `./run.sh bench-embed`. It embeds a 5k sample and prints texts/s and the projected total. `[embed] batch_size` is 128; values from 64 to 256 are reasonable. Embedding commits progress per batch, so Ctrl-C and resume are safe.

### Embedding limits and resume

**Input limits.** `embed` never sends more than the model can take. Every input (doc prefix + chunk text) is cut to at most `[embedding] max_input_chars` characters (default 4000, env `DA_EMBED_MAX_CHARS`) and to an *estimated* 85% of `context_tokens` (default 2048, env `DA_EMBED_CONTEXT_TOKENS`; set it to your model's real context). There is no tokenizer for the model on this machine, so the estimate is deliberately high: letters and spaces count 0.3 token, digits and punctuation 0.7, non-ASCII characters (CJK, accents) 1, characters outside the BMP (most emoji) 2. Plain chat is barely touched; walls of emoji, CJK or URLs are cut. The stored chunk text and what search shows are never cut. Every `/api/embed` request also carries `"truncate": true`.

**If Ollama still refuses** (`413 Payload Too Large`, "input length exceeds the context length"), the batch is split in half and retried, recursively. A single input that still fails is cut to half and then a quarter, and if that also fails it is **skipped**: a `WARN` names its chunk and message ids and it is recorded in `chunks.embed_skip_model`, so reruns do not retry it. One bad input never aborts the run. Other errors (Ollama down, model missing) still stop it, and a rerun resumes. At the end, `embed` prints how many inputs were truncated and skipped in this run, and `status` shows the number skipped overall. `./run.sh embed --retry-skipped` puts skipped chunks back in the queue, for example after raising `DA_EMBED_CONTEXT_TOKENS`.

**How resume decides what is done.** The marker is local: `chunks.embed_model` in SQLite. A chunk counts as done when it carries the current model tag (`model@dims`). The marker is written only after the batch's points are in Qdrant (point id = chunk id), so every point written before a crash or Ctrl-C counts as done, and the batch in flight at that moment (at most one) is simply embedded again, which overwrites the same point ids. On start, `embed` re-chunks only channels whose message count changed (an unchanged import changes nothing, and the chunk ids stay), then embeds the chunks without the marker, one collection at a time (messages, then windows), shortest first. It does not ask Qdrant which ids exist. The one exception: if a Qdrant collection does not exist (storage wiped), its chunks lose the marker and are embedded again. Changing the chunker settings or the model/dims is what forces a full re-embed (`--rebuild`); changing `DA_EMBED_*` limits is not.

## Tests

```bash
cargo test                                   # Rust: importer, search, stats, summarizer, privacy, server, chunks
DA_QDRANT_URL=http://127.0.0.1:6333 DA_QDRANT_KEY=$(cat data/secrets/qdrant.key) cargo test --test qdrant_it
cd frontend && npm test                      # vitest
cd frontend && npx tsc -b                    # type check
```

- All tests use **synthetic** fixtures (`tests/fixtures`, plus the `gen-fixture` generator). The large-file test generates a ~60 MB export at test time.
- Ollama and the cloud providers are mocked by an in-process HTTP server (`src/mock_ollama.rs`); no real API calls are made.

To stress the importer by hand:

```bash
scripts/gen-large-fixture.sh 60 /tmp/da-big
/usr/bin/time -v ./run.sh import /tmp/da-big
```

## Summarizer: Ollama "prediction aborted, token repeat limit reached"

Sometimes qwen loops and Ollama answers HTTP 500 `prediction aborted, token repeat limit reached`. The summarizer detects this error and changes the request on each retry of that job instead of resending the same one:

The level goes up by one for each repeat-limit failure of that job (it is not tied to the attempt number):

- **Level 1** (after one repeat-limit failure): `repeat_penalty` = `loop_repeat_penalty` (1.2), temperature 0.2 + `loop_temperature_boost` (0.2), capped at `loop_temperature_max` (0.8), and `num_predict` = `loop_num_predict` (900).
- **Level 2 and later** (after two or more repeat-limit failures): also smaller input pieces: this job's `max_input_chars` is divided by `loop_split_divisor` (2) per level (level 2 halves it, level 3 quarters it, never below 1000). The pieces are summarized separately and merged (map/reduce).

Every normal summary request also sends `num_predict` = `max_output_tokens` (900), so a loop can't generate forever. Each escalation is logged as a WARN naming the level and the settings used. The level is stored per job (`summary_jobs.escalation`, schema v11, added automatically), so after "Retry failed" (which resets attempts) the job's retries start escalated. Other errors (timeouts, `model runner has unexpectedly stopped`, …) retry with the normal request and leave the level unchanged; a job that escalated earlier because of a repeat-limit error keeps that level.

To reproduce with mock-ollama (synthetic data only), see `tests/loop_escalation.rs`: the mock returns that exact 500 for inputs containing `DA_MOCK_REPEAT_LIMIT_MARKER`, unless `options.repeat_penalty` is above `DA_MOCK_REPEAT_LIMIT_PENALTY_ABOVE` or the input is shorter than `DA_MOCK_REPEAT_LIMIT_BELOW_CHARS`.

## Troubleshooting

- **`ollama ps` shows CPU or a split.** VRAM is full: close games or browsers using the GPU, use `qwen3.5:4b`, and set `OLLAMA_NUM_PARALLEL=1` with `[summarizer] concurrency = 1`. For Smart mode, see "VRAM math". Check `nvidia-smi` and the driver version.
- **"Ollama is not answering".** Run `sudo systemctl status ollama` and `journalctl -u ollama -e`. Check that `curl 127.0.0.1:11434/api/version` answers.
- **Model not found.** Run `ollama pull $(./target/release/discord-analyzer models)`, or update Ollama if it's older than 0.40.4.
- **Qdrant 401.** The key in `data/secrets/qdrant.key` must match the one the running Qdrant was started with. Run `./run.sh stop && ./run.sh qdrant`.
- **Qdrant binary fails with a GLIBC error.** setup.sh falls back to the static musl build automatically.
- **Search says "keyword-only".** Ollama or Qdrant is down, or the embedding model changed. Run `./run.sh embed`.
- **"chunker settings changed".** Run `./run.sh embed --rebuild`.
- **Import shows errors.** Each failing file is reported and the others continue. Re-run after fixing. Use `--force` to re-import unchanged files.
- **Summaries are slow.** That's on purpose: concurrency 1 plus `delay_ms`. Pause or resume from the Summaries tab or with `./run.sh summarize --pause` / `--resume`.
- **421 Misdirected Request.** Open `http://127.0.0.1:8484`, not a LAN IP or hostname.

## What's done / what's stubbed

**Working:**
- streaming JSON + CSV import (resumable, idempotent)
- FTS5
- chunking v2
- batched, resumable embeddings into two Qdrant collections
- hybrid RRF search with filters
- RAG with citations
- throttled, resumable summarizer with the day→week→month rollup and .md output
- all the stats plus AI narratives
- the privacy gate, key redaction and security middleware
- delete-chat
- the Discord-style UI (redesigned in round 9, see "Design")
- Ask Fast and Smart with streaming, Stop and history
- structured summaries with citations, the summarize-all queue, and the summarizer cache
- setup.sh / run.sh
- mock Ollama

**Not done or simplified (deviations from Beatrice's picks, on purpose for this draft):**
- Qdrant is used over REST (`reqwest`), not `qdrant-client`, so no protoc or gRPC build is needed.
- Keyword ranking is SQLite FTS5 BM25, not Qdrant's full-text/BM25 index.
- Point ids are SQLite chunk ids, not snowflake or UUIDv5 ids, because CSV rows have no numeric ids.
- `ts` is stored as integer ms.
- Uses its own `Secret` type plus zeroize instead of the `secrecy` crate. **No OS keyring yet:** keys come from env or a chmod-600 file.
- Uses serde_json streaming instead of `struson`.
- No `ammonia`: the React renderer escapes everything and has tests.
- No zip import yet: unzip first.
- CSV date parsing for older DCE date formats is best-effort.
- Summaries are not embedded into Qdrant yet. Fast mode cites messages only; Smart mode can read summaries through its `summaries` tool.
- In append mode, windows don't overlap across the boundary between embed runs. `--rebuild` fixes that.
- The cloud providers' request code is tested against mocks only; it hasn't been exercised against the real APIs.
