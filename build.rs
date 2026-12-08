// Embed the git commit so `run.sh mock-serve` can detect a stale mock Ollama.
use std::process::Command;
fn main() {
    let id = Command::new("git").args(["rev-parse", "--short", "HEAD"]).output().ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    if !id.is_empty() {
        println!("cargo:rustc-env=DA_BUILD_ID={id}");
    }
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
}
