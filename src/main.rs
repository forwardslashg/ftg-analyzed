use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

use discord_analyzer::{config::Config, db::Db, embed, fixtures, import, mock_ollama, server, summarizer::Summarizer};

#[derive(Parser)]
#[command(name = "discord-analyzer", version, about = "Local Discord chat analyzer")]
struct Cli {
    /// Path to config.toml (config.local.toml next to it is merged on top).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Import DiscordChatExporter .json/.csv files or folders (streaming, resumable, idempotent).
    Import {
        paths: Vec<PathBuf>,
        /// Re-import files even if unchanged.
        #[arg(long)]
        force: bool,
    },
    /// Chunk messages and embed them into Qdrant (resumable).
    Embed {
        #[arg(long)]
        rebuild: bool,
        /// Try again the chunks an earlier run had to skip (the embedding
        /// model refused them even truncated).
        #[arg(long)]
        retry_skipped: bool,
    },
    /// Run the summarizer in the foreground until no jobs are left.
    Summarize {
        /// Only create/refresh jobs, don't run them.
        #[arg(long)]
        plan_only: bool,
        #[arg(long)]
        pause: bool,
        #[arg(long)]
        resume: bool,
        /// Re-plan summary jobs (and drop summaries whose day boundaries
        /// changed) for the current timezone setting.
        #[arg(long)]
        rebuild_tz: bool,
        /// Stop the model requests in flight now (also in a running server) and pause.
        #[arg(long)]
        cancel: bool,
        /// Put every chat in the summarize-all queue (most recent first) and resume.
        #[arg(long)]
        all: bool,
        /// Print the queue with progress and ETA.
        #[arg(long)]
        queue: bool,
        /// Move these chats (channel ids, comma separated) to the front of the queue.
        #[arg(long, value_delimiter = ',')]
        prioritize: Vec<String>,
        /// Re-queue summaries made before the structured format, to regenerate them.
        #[arg(long)]
        upgrade: bool,
        /// Re-queue summary jobs that ended in `error` (attempts reset; a stored
        /// loop escalation is kept, so retries use the escalated settings).
        #[arg(long)]
        retry_failed: bool,
    },
    /// Start the web UI + API.
    Serve,
    /// Print counts and job progress.
    Status,
    /// Print the configured Ollama model tags, one per line (used by setup.sh).
    Models,
    /// Delete one chat everywhere (SQLite, FTS, Qdrant, summaries).
    DeleteChat { channel_id: String },
    /// Time embeddings on a sample to estimate the full run.
    BenchEmbed {
        #[arg(long, default_value_t = 5000)]
        sample: usize,
    },
    /// Write synthetic DiscordChatExporter files (never needs real data).
    GenFixture {
        #[arg(long, default_value = "fixtures-out")]
        out: PathBuf,
        /// Write the standard small set (3 channels + 1 DM + 1 CSV) at this scale.
        #[arg(long)]
        set_scale: Option<u64>,
        /// Write ONE big channel file of at least this many MB.
        #[arg(long)]
        size_mb: Option<u64>,
        #[arg(long, default_value_t = 7)]
        seed: u64,
    },
    /// Run a fake Ollama (for trying the app without a GPU).
    /// List this app's unused Qdrant collections (old embedding models or
    /// dimensions). Pass --yes to drop them.
    Prune {
        #[arg(long)]
        yes: bool,
    },
    MockOllama {
        #[arg(long, default_value = "127.0.0.1:11435")]
        bind: String,
        /// Print this build's mock version/build id (JSON) and exit.
        #[arg(long)]
        print_version: bool,
        /// Allow binding to a non-loopback address (the mock has no auth).
        #[arg(long)]
        allow_remote: bool,
    },
    /// Print the configured server.bind (after config.local.toml and DA_BIND), for run.sh.
    #[command(hide = true)]
    PrintBind,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tower_http=warn".into()))
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;
    // Settings made in the UI (chat model, embedding dimensions, ...) also apply to the CLI.
    let cfg = if cfg.db_path().exists() {
        match Db::open(&cfg.db_path()).and_then(|d| d.conn()) {
            Ok(c) => discord_analyzer::settings::effective(&cfg, &c),
            Err(_) => cfg,
        }
    } else {
        cfg
    };
    if matches!(cli.cmd, Cmd::Serve | Cmd::Summarize { .. }) {
        if let Some(w) = discord_analyzer::config::old_summarizer_defaults_warning(&cfg, cli.config.as_deref()) {
            eprintln!("{w}");
        }
    }
    match cli.cmd {
        Cmd::Import { paths, force } => {
            anyhow::ensure!(!paths.is_empty(), "give at least one file or folder");
            let db = Db::open(&cfg.db_path())?;
            let opts = import::ImportOptions { force, ..Default::default() };
            let t = std::time::Instant::now();
            let reports = tokio::task::spawn_blocking(move || {
                import::import_paths(&db, &paths, &opts, |name, n| eprintln!("  {name}: {n} messages"))
            })
            .await??;
            let mut total = 0;
            let mut errors = 0;
            for r in &reports {
                println!("{:>10}  {:>8}  {}{}", r.status, r.messages, r.path, r.error.as_ref().map(|e| format!("  ERROR: {e}")).unwrap_or_default());
                total += r.messages;
                errors += (r.status == "error") as usize;
            }
            println!("{} files, {total} messages, {errors} errors, {:.1}s", reports.len(), t.elapsed().as_secs_f64());
            let db = Db::open(&cfg.db_path())?;
            let p = discord_analyzer::summarizer::plan_checked(&cfg, &mut db.conn()?)?;
            println!("summary jobs planned: {} days, {} weeks, {} months", p.day_jobs, p.week_jobs, p.month_jobs);
            println!("next: ./run.sh embed   (semantic search), then ./run.sh serve");
            if errors > 0 {
                std::process::exit(2);
            }
        }
        Cmd::Embed { rebuild, retry_skipped } => {
            let db = Db::open(&cfg.db_path())?;
            if retry_skipped {
                println!("cleared {} skipped chunks", embed::clear_skips(&db)?);
            }
            let h = embed::EmbedHandle::default();
            // Progress line every few seconds, only while the run is active
            // and only when something changed. Before, this loop printed the
            // same final count for as long as the run waited on Qdrant's
            // indexing (up to 10 min, forever-looking when the collection
            // sat at "grey"); it now stops once the run is done.
            let st = h.status.clone();
            let wait_secs = cfg.embedding.index_wait_secs;
            let every = std::env::var("DA_EMBED_PROGRESS_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(5).max(1);
            let ticker = tokio::spawn(async move {
                let mut last: Option<(i64, i64, String)> = None;
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(every)).await;
                    let s = st.lock().unwrap().clone();
                    if !s.running || s.phase == "done" {
                        break;
                    }
                    let now = (s.embedded_chunks, s.total_chunks, s.phase.clone());
                    if last.as_ref() == Some(&now) {
                        continue;
                    }
                    if s.phase == "indexing" {
                        eprintln!("  all {}/{} chunks sent; waiting for Qdrant to finish indexing (at most {wait_secs}s)", s.embedded_chunks, s.total_chunks);
                    } else {
                        eprintln!("  embedded {}/{} chunks", s.embedded_chunks, s.total_chunks);
                    }
                    last = Some(now);
                }
            });
            let r = embed::run_embedding(&cfg, &db, &h, rebuild, None).await;
            ticker.abort();
            let _ = ticker.await;
            let s = r?;
            println!("done: {}/{} chunks embedded into {}", s.embedded_chunks, s.total_chunks, s.collection);
            println!("this run: {} inputs truncated to fit the model's context, {} skipped", s.truncated, s.skipped);
            let skipped_all = embed::skipped_total(&db, &cfg.embed_model_tag()).unwrap_or(0);
            if skipped_all > 0 {
                println!("{skipped_all} chunks are skipped in total (see the warnings above; retry them with ./run.sh embed --retry-skipped)");
            }
        }
        Cmd::Summarize { plan_only, pause, resume, rebuild_tz, cancel, all, queue, prioritize, upgrade, retry_failed } => {
            let db = Db::open(&cfg.db_path())?;
            let c = db.conn()?;
            if rebuild_tz {
                let tz = discord_analyzer::tz::effective(&cfg, &c);
                let (j, sm, f) = discord_analyzer::settings::replan_summaries(&cfg, &mut db.conn()?, tz)?;
                println!("re-planned summaries for {}: {j} jobs changed, {sm} summaries removed, {f} files removed", tz.name());
                return Ok(());
            }
            if pause || resume {
                discord_analyzer::summarizer::set_paused(&c, pause)?;
                discord_analyzer::summarizer::set_cancelled(&c, false)?;
                println!("summarizer {}", if pause { "paused" } else { "resumed" });
                return Ok(());
            }
            if cancel {
                discord_analyzer::summarizer::request_cancel(&c)?;
                println!("summarizer cancel requested: requests in flight stop within a second and the summarizer is paused (resume with --resume)");
                return Ok(());
            }
            if retry_failed {
                let n = discord_analyzer::summarizer::retry_failed(&c)?;
                if discord_analyzer::summarizer::is_paused(&c)? {
                    println!("{n} failed {} re-queued; the summarizer is paused, resume to run them", if n == 1 { "job" } else { "jobs" });
                } else {
                    println!("re-queued {n} failed summary {} (attempts reset; stored loop escalation kept)", if n == 1 { "job" } else { "jobs" });
                }
            }
            if upgrade {
                let n = discord_analyzer::summarizer::upgrade_old(&c)?;
                println!("re-queued {n} summaries made before the structured format");
            }
            if all {
                let n = discord_analyzer::summarizer::queue_all(&c)?;
                println!("queued {n} more chats; summarizer resumed");
            }
            if !prioritize.is_empty() {
                discord_analyzer::summarizer::queue_order(&c, &prioritize)?;
                println!("moved {} chats to the front of the queue", prioritize.len());
            }
            if queue {
                let conc = cfg.summarizer.concurrency.clamp(1, 8);
                for (i, q) in discord_analyzer::summarizer::queue(&c, conc)?.iter().enumerate() {
                    let eta = q.eta_secs.map(|s| format!("~{}m{:02}s", s / 60, s % 60)).unwrap_or_else(|| "-".into());
                    println!(
                        "{:>3}. {}#{} ({})  {}/{} done, {} pending, {} errors{}  eta {eta}",
                        i + 1,
                        if q.guild_name.is_empty() { String::new() } else { format!("{} ", q.guild_name) },
                        q.channel_name,
                        q.channel_id,
                        q.done,
                        q.total,
                        q.pending + q.running,
                        q.errors,
                        if q.held { " (held)" } else { "" }
                    );
                }
                return Ok(());
            }
            if upgrade || all || !prioritize.is_empty() || retry_failed {
                // Only the queue changed; a running `serve` picks it up. Run
                // `summarize` without flags to work through it in the foreground.
                println!("queue updated; `serve` works through it, or run `summarize` (no flags) to do it in the foreground");
                return Ok(());
            }
            let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
            let (rec, p) = if plan_only { (0, s.plan_only()?) } else { s.startup()? };
            println!("re-queued {rec} interrupted jobs; planned {} days, {} weeks, {} months", p.day_jobs, p.week_jobs, p.month_jobs);
            if plan_only {
                println!("plan only: running jobs were not touched");
                return Ok(());
            }
            if discord_analyzer::summarizer::is_paused(&c)? {
                println!("note: summarizer is paused (run with --resume to unpause); waiting...");
            }
            let s2 = s.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                eprintln!("stopping: cancelling the requests in flight (finished pieces are cached; run again to continue)");
                s2.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                s2.cancel_in_flight();
            });
            let t0 = std::time::Instant::now();
            let n = s.run(true, None).await?;
            let st = &s.stats;
            use std::sync::atomic::Ordering::SeqCst;
            println!(
                "summarized {n} periods in {:.1}s ({} model calls, {} cache hits, {} trivial, {} reused, {} fallbacks); {:?}",
                t0.elapsed().as_secs_f64(),
                st.llm_calls.load(SeqCst),
                st.cache_hits.load(SeqCst),
                st.trivial.load(SeqCst),
                st.reused.load(SeqCst),
                st.fallbacks.load(SeqCst),
                discord_analyzer::summarizer::counts(&c)?
            );
        }
        Cmd::Prune { yes } => {
            let r = discord_analyzer::admin::prune_collections(&cfg, yes).await?;
            println!("current collections: {}", r.current.join(", "));
            if r.unused.is_empty() {
                println!("no unused collections");
            } else if yes {
                println!("dropped: {}", r.dropped.join(", "));
            } else {
                println!("unused collections (dry run; pass --yes to drop): {}", r.unused.join(", "));
            }
        }
        Cmd::Serve => server::serve(cfg).await?,
        Cmd::Models => {
            let mut m = vec![cfg.ollama.chat_model.clone(), cfg.ollama.embed_model.clone(), cfg.summarizer_model(), cfg.ask.smart_model.clone()];
            m.dedup();
            m.sort();
            m.dedup();
            for x in m {
                println!("{x}");
            }
        }
        Cmd::DeleteChat { channel_id } => {
            let db = Db::open(&cfg.db_path())?;
            let r = discord_analyzer::admin::delete_chat(&cfg, &db, &channel_id).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
        }
        Cmd::BenchEmbed { sample } => {
            let db = Db::open(&cfg.db_path())?;
            let texts: Vec<String> = {
                let c = db.conn()?;
                let mut st = c.prepare("SELECT COALESCE(a.nickname,a.name,'') || ': ' || m.content FROM messages m LEFT JOIN authors a ON a.id=m.author_id WHERE m.content<>'' ORDER BY random() LIMIT ?1")?;
                st.query_map([sample as i64], |r| r.get(0))?.collect::<Result<_, _>>()?
            };
            anyhow::ensure!(!texts.is_empty(), "import something first");
            let total_msgs: i64 = db.conn()?.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            let ol = discord_analyzer::llm::ollama::Ollama::from_config(&cfg);
            let chars: usize = texts.iter().map(|t| t.len() + cfg.embedding.doc_prefix.len()).sum();
            let t0 = std::time::Instant::now();
            for b in texts.chunks(cfg.embedding.batch_size.max(1)) {
                let inp: Vec<String> = b.iter().map(|t| format!("{}{}", cfg.embedding.doc_prefix, t)).collect();
                ol.embed(&inp).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            let secs = t0.elapsed().as_secs_f64();
            let per_s = texts.len() as f64 / secs;
            let tok_s = chars as f64 / 4.0 / secs;
            // Windows: ~1 per 8 messages, ~8x longer.
            let est = (total_msgs as f64 / per_s) * (1.0 + 1.0);
            println!("{} texts in {secs:.1}s = {per_s:.0} texts/s, ~{tok_s:.0} tokens/s (chars/4)", texts.len());
            println!("estimate for {total_msgs} messages + windows: ~{:.1} h (model {})", est / 3600.0, cfg.embed_model_tag());
        }
        Cmd::Status => {
            let db = Db::open(&cfg.db_path())?;
            let c = db.conn()?;
            let m: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            let ch: i64 = c.query_row("SELECT COUNT(*) FROM channels", [], |r| r.get(0))?;
            let (t, d) = embed::counts(&db, &cfg.embed_model_tag())?;
            let sk = embed::skipped_total(&db, &cfg.embed_model_tag()).unwrap_or(0);
            println!("messages: {m}\nchannels: {ch}\nchunks embedded: {d}/{t} ({}){}", cfg.embed_model_tag(), if sk > 0 { format!(", of which {sk} skipped") } else { String::new() });
            println!("summary jobs: {:?}", discord_analyzer::summarizer::counts(&c)?);
            println!("summarizer paused: {}", discord_analyzer::summarizer::is_paused(&c)?);
            println!("cloud enabled: {}", cfg.cloud.enabled);
        }
        Cmd::GenFixture { out, set_scale, size_mb, seed } => {
            std::fs::create_dir_all(&out)?;
            if let Some(mb) = size_mb {
                let p = out.join("Synthetic Guild - Text Channels - firehose [910000000000000099].json");
                let (n, b) = fixtures::generate(
                    &p,
                    &fixtures::GenOptions { channel_id: "910000000000000099", channel_name: "firehose", messages: None, min_bytes: Some(mb * 1024 * 1024), seed, id_base: 1_250_000_000_000_000_000, ..Default::default() },
                )?;
                println!("{}: {n} messages, {:.1} MB", p.display(), b as f64 / 1048576.0);
            }
            if set_scale.is_some() || size_mb.is_none() {
                for p in fixtures::generate_set(&out, set_scale.unwrap_or(1))? {
                    println!("{}", p.display());
                }
            }
        }
        Cmd::PrintBind => {
            println!("{}", cfg.server.bind);
        }
        Cmd::MockOllama { print_version: true, .. } => {
            println!("{}", serde_json::json!({"mock": "discord-analyzer", "version": mock_ollama::MOCK_VERSION, "build": mock_ollama::MOCK_BUILD}));
        }
        Cmd::MockOllama { bind, allow_remote, .. } => {
            let host = bind.rsplit_once(':').map(|(h, _)| h.trim_matches(|c| c == '[' || c == ']')).unwrap_or("");
            let loopback = matches!(host, "localhost" | "::1") || host.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false);
            if !loopback && !allow_remote {
                anyhow::bail!("mock-ollama --bind must be a loopback address (got {bind}); pass --allow-remote to listen elsewhere");
            }
            let (a, _) = mock_ollama::spawn_with(&bind, mock_ollama::MockOptions::from_env()).await?;
            println!("mock ollama on http://{a}  (set ollama.url to this)");
            tokio::signal::ctrl_c().await?;
        }
    }
    Ok(())
}
