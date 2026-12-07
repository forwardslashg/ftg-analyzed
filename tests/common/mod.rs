#![allow(dead_code)]
use discord_analyzer::{config::Config, db::Db, import};
use std::path::{Path, PathBuf};

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

pub fn setup() -> (tempfile::TempDir, Config, Db) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = dir.path().join("data");
    cfg.tz_offset_minutes = Some(0);
    cfg.summarizer.delay_ms = 0;
    let db = Db::open(&cfg.db_path()).unwrap();
    (dir, cfg, db)
}

pub fn import_paths(db: &Db, paths: &[PathBuf]) -> Vec<import::FileReport> {
    import::import_paths(db, paths, &import::ImportOptions::default(), |_, _| {}).unwrap()
}

pub fn count(db: &Db, sql: &str) -> i64 {
    db.conn().unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
}
