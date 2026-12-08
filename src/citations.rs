//! Clamp inline citations ([2], [1][3], [1, 2], [1-3]) to the sources that
//! were actually given to the model. Numbers above the source count are
//! removed; a citation left with no valid number is removed entirely
//! (together with one preceding space).

use regex::Regex;
use std::sync::LazyLock;

static CITE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"( ?)\[(\d+(?:\s*[,\-–]\s*\d+)*)\]").unwrap());
static PART_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+|\s*[,\-–]\s*").unwrap());

pub fn clamp_citations(text: &str, sources: usize) -> String {
    let max = sources as u64;
    CITE_RE
        .replace_all(text, |c: &regex::Captures| {
            let space = &c[1];
            let inner = &c[2];
            // Tokens alternate numbers and separators; keep a separator only
            // between two kept numbers.
            let toks: Vec<&str> = PART_RE.find_iter(inner).map(|t| t.as_str()).collect();
            let mut out: Vec<String> = vec![];
            let mut kept = 0;
            let mut i = 0;
            while i < toks.len() {
                let tok = toks[i];
                if tok.chars().all(|ch| ch.is_ascii_digit()) {
                    let n: u64 = tok.parse().unwrap_or(u64::MAX);
                    let sep = toks.get(i + 1).copied().unwrap_or("");
                    let is_range = sep.contains('-') || sep.contains('–');
                    if is_range {
                        if let Some(end) = toks.get(i + 2).and_then(|e| e.parse::<u64>().ok()) {
                            let hi = end.min(max);
                            if n >= 1 && n <= max {
                                if n == hi {
                                    out.push(n.to_string());
                                } else {
                                    out.push(format!("{n}{sep}{hi}"));
                                }
                                kept += 1;
                            }
                            i += 3;
                            continue;
                        }
                    }
                    if n >= 1 && n <= max {
                        out.push(n.to_string());
                        kept += 1;
                    }
                    i += 1;
                } else {
                    // list separator: keep if something was kept and a kept number follows
                    if kept > 0 {
                        let next_kept = toks.get(i + 1).and_then(|e| e.parse::<u64>().ok()).map(|e| e >= 1 && e <= max).unwrap_or(false);
                        if next_kept {
                            out.push(tok.to_string());
                        }
                    }
                    i += 1;
                }
            }
            let out = out.concat();
            if kept == 0 {
                String::new()
            } else {
                format!("{space}[{out}]")
            }
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clamps() {
        let t = "Mock answer based on the sources [1]. Adjacent citations [1][2]. A list [1, 2]. A range [1-3].";
        assert_eq!(clamp_citations(t, 10), t);
        assert_eq!(clamp_citations(t, 2), "Mock answer based on the sources [1]. Adjacent citations [1][2]. A list [1, 2]. A range [1-2].");
        assert_eq!(clamp_citations(t, 1), "Mock answer based on the sources [1]. Adjacent citations [1]. A list [1]. A range [1].");
        assert_eq!(clamp_citations("none [4] here [2, 5] x [0]", 3), "none here [2] x");
        assert_eq!(clamp_citations("see [text](http://x) and [12]", 3), "see [text](http://x) and");
    }
}

#[cfg(test)]
mod tests2 {
    use super::*;
    #[test]
    fn more() {
        assert_eq!(clamp_citations("[2, 5, 1] [5-7] [2-5] [9][1]", 3), "[2, 1] [2-3][1]");
        assert_eq!(clamp_citations("a [1] b", 0), "a b");
    }
}
