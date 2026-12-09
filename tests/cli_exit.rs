//! The `embed` CLI stops printing progress when the run is done and exits by
//! itself, also when Qdrant keeps indexing ("yellow") or sits at "grey".
//! Synthetic data, in-process mock Ollama and fake Qdrant.
mod common;
use common::*;
use std::process::Command;
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_discord-analyzer")
}

async fn run_embed(status: &str) -> (std::process::Output, Duration, std::sync::Arc<std::sync::Mutex<String>>) {
    let d = tempfile::tempdir().unwrap();
    let (addr, _c) = discord_analyzer::mock_ollama::spawn("127.0.0.1:0").await.unwrap();
    let (qurl, _store, st) = fake_qdrant_with_status(status).await;
    let fx = d.path().join("fx");
    let envs = [
        ("DA_DATA_DIR", d.path().join("data").to_string_lossy().to_string()),
        ("DA_OLLAMA_URL", format!("http://{addr}")),
        ("DA_QDRANT_URL", qurl),
        ("DA_EMBED_PROGRESS_SECS", "1".into()),
        ("DA_EMBED_INDEX_WAIT_SECS", "4".into()),
    ];
    let run = |args: &[&str]| {
        let mut c = Command::new(bin());
        c.args(args).current_dir(d.path()).env_remove("DA_BIND");
        for (k, v) in &envs {
            c.env(k, v);
        }
        c
    };
    // Scale 2 gives > 2000 chunks, so the bulk path (index wait) runs.
    assert!(run(&["gen-fixture", "--out", fx.to_str().unwrap(), "--set-scale", "2"]).output().unwrap().status.success());
    let fxs = fx.to_str().unwrap().to_string();
    let imp = tokio::task::spawn_blocking({ let mut c = run(&["import", &fxs]); move || c.output().unwrap() }).await.unwrap();
    assert!(imp.status.success(), "{}", String::from_utf8_lossy(&imp.stderr));
    let t0 = Instant::now();
    let mut c = run(&["embed"]);
    let child = c.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap());
    let out = tokio::time::timeout(Duration::from_secs(60), out).await.expect("embed did not exit within 60 s").unwrap();
    (out, t0.elapsed(), st)
}

fn progress_lines_after_finish(stderr: &str) -> usize {
    let Some(pos) = stderr.find("embedding finished").or_else(|| stderr.find("chunks sent; waiting")) else { return 0 };
    stderr[pos..].lines().filter(|l| l.trim_start().starts_with("embedded ")).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn embed_exits_and_stops_progress_while_qdrant_stays_yellow() {
    let (out, took, _) = run_embed("yellow").await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stderr}");
    assert!(stdout.contains("done: "), "{stdout}");
    assert!(took < Duration::from_secs(40), "took {took:?}");
    assert!(stdout.contains("still indexing in Qdrant (status yellow)") || stderr.contains("still indexing in Qdrant (status yellow)"), "the bulk index wait ran and gave up: {stdout}{stderr}");
    assert_eq!(progress_lines_after_finish(&stderr), 0, "{stderr}");
    // No line is printed twice in a row (unchanged progress is not repeated).
    let lines: Vec<&str> = stderr.lines().filter(|l| l.trim_start().starts_with("embedded ") || l.contains("chunks sent")).collect();
    assert!(lines.windows(2).all(|w| w[0] != w[1]), "{lines:?}");
    assert!(stderr.matches("chunks sent; waiting").count() <= 1, "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn embed_triggers_optimizer_when_collection_is_grey() {
    let (out, took, st) = run_embed("grey").await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(*st.lock().unwrap(), "green", "the grey collection got an optimizer trigger");
    assert!(took < Duration::from_secs(30), "took {took:?}");
}
