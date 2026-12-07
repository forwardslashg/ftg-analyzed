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
    },
    /// Start the web UI + API.
    Serve,
    /// Print counts and job progress.
    Status,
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
    MockOllama {
        #[arg(long, default_value = "127.0.0.1:11435")]
        bind: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tower_http=warn".into()))
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;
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
            let p = discord_analyzer::summarizer::plan(&mut db.conn()?, cfg.tz_offset_secs())?;
            println!("summary jobs planned: {} days, {} weeks, {} months", p.day_jobs, p.week_jobs, p.month_jobs);
            println!("next: ./run.sh embed   (semantic search), then ./run.sh serve");
            if errors > 0 {
                std::process::exit(2);
            }
        }
        Cmd::Embed { rebuild } => {
            let db = Db::open(&cfg.db_path())?;
            let h = embed::EmbedHandle::default();
            let st = h.status.clone();
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    let s = st.lock().unwrap().clone();
                    eprintln!("  embedded {}/{} chunks", s.embedded_chunks, s.total_chunks);
                }
            });
            let r = embed::run_embedding(&cfg, &db, &h, rebuild, None).await;
            ticker.abort();
            let s = r?;
            println!("done: {}/{} chunks embedded into {}", s.embedded_chunks, s.total_chunks, s.collection);
        }
        Cmd::Summarize { plan_only, pause, resume } => {
            let db = Db::open(&cfg.db_path())?;
            let c = db.conn()?;
            if pause || resume {
                discord_analyzer::summarizer::set_paused(&c, pause)?;
                println!("summarizer {}", if pause { "paused" } else { "resumed" });
                return Ok(());
            }
            let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
            let (rec, p) = s.startup()?;
            println!("re-queued {rec} interrupted jobs; planned {} days, {} weeks, {} months", p.day_jobs, p.week_jobs, p.month_jobs);
            if plan_only {
                return Ok(());
            }
            if discord_analyzer::summarizer::is_paused(&c)? {
                println!("note: summarizer is paused (run with --resume to unpause); waiting...");
            }
            let stop = s.stop.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                eprintln!("stopping after the current job...");
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let n = s.run(true, None).await?;
            println!("summarized {n} periods; {:?}", discord_analyzer::summarizer::counts(&c)?);
        }
        Cmd::Serve => server::serve(cfg).await?,
        Cmd::Status => {
            let db = Db::open(&cfg.db_path())?;
            let c = db.conn()?;
            let m: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            let ch: i64 = c.query_row("SELECT COUNT(*) FROM channels", [], |r| r.get(0))?;
            let (t, d) = embed::counts(&db, &cfg.ollama.embed_model)?;
            println!("messages: {m}\nchannels: {ch}\nchunks embedded: {d}/{t} ({})", cfg.ollama.embed_model);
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
        Cmd::MockOllama { bind } => {
            let (a, _) = mock_ollama::spawn(&bind).await?;
            println!("mock ollama on http://{a}  (set ollama.url to this)");
            tokio::signal::ctrl_c().await?;
        }
    }
    Ok(())
}
