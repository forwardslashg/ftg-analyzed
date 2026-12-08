mod common;
use common::*;
use discord_analyzer::tz::TzSpec;
use discord_analyzer::{db::Filters, search, stats};

fn ts(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
}

#[test]
fn fts_query_is_injection_safe() {
    assert_eq!(search::fts_query("ramen tonight", "AND").unwrap(), "\"ramen\" AND \"tonight\"");
    assert_eq!(search::fts_query("\"usual place\" ramen", "AND").unwrap(), "\"usual place\" AND \"ramen\"");
    assert!(search::fts_query("  ** () ", "AND").is_none());
    let (_d, _cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let c = db.conn().unwrap();
    // FTS operators in user text must not error.
    for q in ["NEAR(\"downtown\") OR *", "ramen AND", "\"unterminated", "col:value", "-ramen", "a OR b NOT c"] {
        search::keyword_search(&c, q, &Filters::default(), 10).unwrap();
    }
    assert_eq!(search::keyword_search(&c, "NEAR(\"downtown\")", &Filters::default(), 10).unwrap().len(), 1);
}

#[test]
fn keyword_search_with_filters() {
    let (_d, _cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json"), fixtures().join("set")]);
    let c = db.conn().unwrap();
    let all = search::keyword_search(&c, "ramen", &Filters::default(), 100).unwrap();
    let tiny = search::keyword_search(&c, "ramen", &Filters { channel: Some("500".into()), ..Default::default() }, 100).unwrap();
    assert_eq!(tiny.len(), 3);
    assert!(all.len() > tiny.len());
    let bob = search::keyword_search(&c, "ramen", &Filters { channel: Some("500".into()), author: Some("2".into()), ..Default::default() }, 100).unwrap();
    assert_eq!(bob.len(), 1);
    let april = search::keyword_search(&c, "ramen", &Filters { channel: Some("500".into()), from: Some(ts("2024-04-01T00:00:00Z")), ..Default::default() }, 100).unwrap();
    assert_eq!(april.len(), 1);
    let march = search::keyword_search(&c, "ramen", &Filters { channel: Some("500".into()), to: Some(ts("2024-04-01T00:00:00Z")), ..Default::default() }, 100).unwrap();
    assert_eq!(march.len(), 2);
    let att = search::keyword_search(&c, "menu", &Filters { has_attachment: Some(true), ..Default::default() }, 100).unwrap();
    assert_eq!(att.len(), 1);
    let guild = search::keyword_search(&c, "ramen", &Filters { guild: Some("50".into()), ..Default::default() }, 100).unwrap();
    assert_eq!(guild.len(), 3);
    // AND finds nothing -> OR fallback.
    assert!(!search::keyword_search(&c, "ramen zzzunknown", &Filters::default(), 10).unwrap().is_empty());
}

#[tokio::test]
async fn hybrid_search_degrades_to_keyword_when_semantic_is_down() {
    let (_d, mut cfg, db) = setup();
    cfg.ollama.url = "http://127.0.0.1:1".into();
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let r = search::search(&cfg, &db, &search::SearchRequest { q: "ramen".into(), ..Default::default() }).await.unwrap();
    assert_eq!(r.hits.len(), 3);
    assert!(r.warnings.iter().any(|w| w.contains("semantic search unavailable")));
    assert!(r.hits.iter().all(|h| h.matched_by == vec!["keyword"]));
}

#[test]
fn stats_on_known_data() {
    let (_d, _cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let c = db.conn().unwrap();
    let s = stats::compute(&c, &Filters::default(), TzSpec::Fixed(0), Some("day")).unwrap();
    assert_eq!(s.totals.messages, 10);
    assert_eq!(s.totals.authors, 2);
    assert_eq!(s.totals.attachments, 1);
    assert_eq!(s.totals.active_days, 4);
    assert_eq!(s.activity.iter().map(|a| a.count).sum::<i64>(), 10);
    assert_eq!(s.activity[0].key, "2024-03-04");
    assert_eq!(s.activity[0].count, 4);
    // Heatmap: 2024-03-04 is a Monday (1); 10:00 UTC has 3 messages.
    assert_eq!(s.heatmap.iter().flatten().sum::<i64>(), 10);
    assert_eq!(s.heatmap[1][10], 3);
    // Offset shifts buckets: +2h moves them to 12:00.
    let s2 = stats::compute(&c, &Filters::default(), TzSpec::Fixed(7200), Some("day")).unwrap();
    assert_eq!(s2.heatmap[1][12], 3);
    assert_eq!(s.top_authors[0].name, "Alice");
    assert_eq!(s.top_authors[0].messages, 6);
    assert!(s.words.iter().any(|w| w.key == "ramen" && w.count == 3));
    assert!(!s.words.iter().any(|w| w.key == "the"), "stopwords filtered");
    assert!(s.emojis.iter().any(|e| e.key == "😂" && e.count == 1));
    assert!(s.emojis.iter().any(|e| e.key == ":pog:" && e.count == 1));
    assert!(s.emojis.iter().any(|e| e.key == "🍜"));
    assert!(s.reaction_emojis.iter().any(|e| e.key == "👍" && e.count == 2));
    assert_eq!(s.reply_pairs.len(), 1);
    assert_eq!(s.reply_pairs[0].from, "bob");
    assert_eq!(s.reply_pairs[0].to, "Alice");
    assert_eq!(s.reply_pairs[0].count, 2);
    // Author switches: 101->102 30s, 102->103 300s, 103->104 6900s(>6h? no, 1.9h),
    // 104->105 next day (>6h, new convo), 105->106 600s, 106->107 20s, 107->108 >6h, 108->109 1200s, 109->110 same author.
    let rt = &s.response_times;
    let b: Vec<i64> = rt.buckets.iter().map(|b| b.count).collect();
    assert_eq!(b, vec![2, 0, 2, 1, 1], "{:?}", rt.buckets);
    assert_eq!(rt.conversation_starts.iter().map(|c| c.count).sum::<i64>(), 2);
}

#[test]
fn per_person_and_per_chat_views() {
    let (_d, _cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json"), fixtures().join("set")]);
    let c = db.conn().unwrap();
    let bob = stats::compute(&c, &Filters { channel: Some("500".into()), author: Some("2".into()), ..Default::default() }, TzSpec::Fixed(0), None).unwrap();
    assert_eq!(bob.totals.messages, 4);
    assert_eq!(bob.top_authors.len(), 1);
    // Bob's responses still measure against Alice's preceding messages.
    assert!(bob.response_times.buckets.iter().map(|b| b.count).sum::<i64>() >= 3);
    let general = stats::compute(&c, &Filters { channel: Some("910000000000000001".into()), ..Default::default() }, TzSpec::Fixed(0), None).unwrap();
    assert_eq!(general.totals.messages, 300);
    assert_eq!(general.top_channels.len(), 1);
    let digest = stats::digest(&general);
    assert!(digest.contains("300 messages"));
}
