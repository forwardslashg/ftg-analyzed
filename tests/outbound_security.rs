//! L6 / L1 / L2: outbound HTTP safety. Fake "remote" recorders run on the
//! box's non-loopback address; no real network calls.
mod common;
use discord_analyzer::{config::Config, llm::ollama::Ollama, qdrant::Qdrant};
use std::sync::{Arc, Mutex};

fn non_loopback_ip() -> Option<String> {
    // Pick a local address that is not loopback by asking the kernel which
    // source address a route would use (UDP connect sends nothing).
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback()).then(|| ip.to_string())
}

/// Records every request it receives and answers with `response`.
async fn recorder(bind: &str, response: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = l.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { break };
            let log = log2.clone();
            let resp = response.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                log.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), log)
}

fn ok_json(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
}

#[tokio::test]
async fn qdrant_redirect_does_not_leak_api_key() {
    let Some(ip) = non_loopback_ip() else { eprintln!("no non-loopback address; skipping"); return };
    let (remote, remote_log) = recorder(&format!("{ip}:0"), ok_json("{\"result\":{\"collections\":[]}}")).await;
    let redirect = format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: {remote}/collections\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (local, _) = recorder("127.0.0.1:0", redirect).await;
    let mut cfg = Config::default();
    cfg.qdrant.url = local;
    cfg.qdrant.api_key = Some(discord_analyzer::llm::secret::Secret::new("qdrant-secret-key-123".into()));
    let q = Qdrant::from_config(&cfg, "windows");
    let ok = q.healthy().await;
    let _ = q.exists().await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let hits = remote_log.lock().unwrap().clone();
    assert!(hits.is_empty(), "redirect to {remote} was followed: {hits:?}");
    assert!(!ok, "a redirect must not count as healthy");
}

#[tokio::test]
async fn ollama_redirect_is_not_followed() {
    let Some(ip) = non_loopback_ip() else { return };
    let (remote, remote_log) = recorder(&format!("{ip}:0"), ok_json("{\"models\":[]}")).await;
    let redirect = format!("HTTP/1.1 302 Found\r\nlocation: {remote}/api/tags\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (local, _) = recorder("127.0.0.1:0", redirect).await;
    let mut cfg = Config::default();
    cfg.ollama.url = local;
    let ol = Ollama::from_config(&cfg);
    assert!(ol.health().await.is_err());
    assert!(ol.embed(&["x".into()]).await.is_err());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(remote_log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cloud_redirect_does_not_leak_key() {
    let Some(ip) = non_loopback_ip() else { return };
    let (remote, remote_log) = recorder(&format!("{ip}:0"), ok_json("{}")).await;
    let redirect = format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: {remote}/v1/chat/completions\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (local, _) = recorder("127.0.0.1:0", redirect).await;
    let mut cfg = Config::default();
    cfg.cloud.enabled = true;
    for p in cfg.cloud.providers.values_mut() {
        p.base_url = local.clone();
    }
    for name in ["openai", "anthropic", "gemini"] {
        cfg.cloud.keys.insert(name.into(), discord_analyzer::llm::secret::Secret::new("sk-cloud-secret-abcdef".into()));
    }
    for name in ["openai", "anthropic", "gemini"] {
        let p = discord_analyzer::llm::resolve_provider(&cfg, Some(&format!("cloud:{name}"))).unwrap();
        assert!(p.chat(&[discord_analyzer::llm::ChatMsg::user("hi")]).await.is_err(), "{name}");
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(remote_log.lock().unwrap().is_empty());
}

#[test]
fn loopback_check_parses_urls_and_rejects_userinfo() {
    use discord_analyzer::config::is_loopback_url as lb;
    for ok in ["http://127.0.0.1:11434", "http://localhost:6333/x", "http://[::1]:6333", "https://localhost", "http://127.0.0.2:1", "http://LOCALHOST:80"] {
        assert!(lb(ok), "{ok}");
    }
    for bad in [
        "http://localhost:80@172.30.0.2/",
        "http://127.0.0.1:1@172.30.0.2",
        "http://user:pw@localhost:11434",
        "http://localhost@evil.example/",
        "http://127.0.0.1.evil.com:80",
        "http://localhost.evil.com/",
        "ftp://localhost/",
        "file:///etc/passwd",
        "localhost:11434",
        "",
    ] {
        assert!(!lb(bad), "{bad}");
    }
}

#[tokio::test]
async fn health_does_not_contact_remote_ollama() {
    let Some(ip) = non_loopback_ip() else { return };
    let (remote, remote_log) = recorder(&format!("{ip}:0"), ok_json("{\"models\":[]}")).await;
    let mut cfg = Config::default();
    cfg.ollama.url = remote;
    let ol = Ollama::from_config(&cfg);
    assert!(ol.health().await.unwrap_err().to_string().contains("not on this machine"));
    // userinfo trick in config
    cfg.ollama.url = format!("http://localhost:80@{}/", ip);
    let ol = Ollama::from_config(&cfg);
    assert!(ol.health().await.is_err());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(remote_log.lock().unwrap().is_empty());
}
