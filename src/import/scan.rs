//! Minimal streaming JSON scanner used to cut the top-level export object
//! into raw values (one `messages[]` element at a time) **with a byte cap per
//! value**, so a single huge or deeply nested message can't be buffered whole
//! before the per-message caps apply (L5). serde_json then parses each small
//! slice, which also keeps its depth limit (128) in force.

use std::io::{BufRead, BufReader, Read};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    ObjOpen,
    ObjClose,
    ArrOpen,
    ArrClose,
    Comma,
    Colon,
    Eof,
}

pub struct Scanner<R: Read> {
    r: BufReader<R>,
}

pub struct Raw {
    pub bytes: Vec<u8>,
    /// The value was larger than the cap; `bytes` is empty.
    pub too_large: bool,
    pub size: u64,
}

impl<R: Read> Scanner<R> {
    pub fn new(r: R) -> Self {
        Self { r: BufReader::with_capacity(1 << 20, r) }
    }

    fn peek(&mut self) -> std::io::Result<Option<u8>> {
        Ok(self.r.fill_buf()?.first().copied())
    }
    fn bump(&mut self) {
        self.r.consume(1);
    }

    fn skip_ws(&mut self) -> std::io::Result<()> {
        loop {
            let buf = self.r.fill_buf()?;
            let n = buf.iter().take_while(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t')).count();
            if n == 0 {
                return Ok(());
            }
            self.r.consume(n);
        }
    }

    /// Look at the next structural token without consuming it. Returns a
    /// placeholder for value starts (strings, numbers, literals).
    pub fn peek_tok(&mut self) -> anyhow::Result<Tok> {
        self.skip_ws()?;
        let Some(b) = self.peek()? else { return Ok(Tok::Eof) };
        Ok(match b {
            b'{' => Tok::ObjOpen,
            b'}' => Tok::ObjClose,
            b'[' => Tok::ArrOpen,
            b']' => Tok::ArrClose,
            b',' => Tok::Comma,
            b':' => Tok::Colon,
            _ => Tok::ObjOpen, // value start; caller doesn't care which
        })
    }

    /// Next structural token (outside of strings). Commas are consumed.
    pub fn token(&mut self) -> anyhow::Result<Tok> {
        self.skip_ws()?;
        let Some(b) = self.peek()? else { return Ok(Tok::Eof) };
        let t = match b {
            b'{' => Tok::ObjOpen,
            b'}' => Tok::ObjClose,
            b'[' => Tok::ArrOpen,
            b']' => Tok::ArrClose,
            b',' => Tok::Comma,
            b':' => Tok::Colon,
            _ => anyhow::bail!("unexpected byte {:?} in JSON structure", b as char),
        };
        self.bump();
        Ok(t)
    }

    /// Read a string token (including quotes) and return its decoded value.
    pub fn string(&mut self) -> anyhow::Result<String> {
        self.skip_ws()?;
        if self.peek()? != Some(b'"') {
            anyhow::bail!("expected a JSON string");
        }
        let raw = self.value(1 << 20)?;
        if raw.too_large {
            anyhow::bail!("JSON key too long");
        }
        Ok(serde_json::from_slice(&raw.bytes)?)
    }

    /// Capture the next complete JSON value. If it exceeds `cap` bytes it is
    /// skipped (not stored) and `too_large` is set.
    pub fn value(&mut self, cap: usize) -> anyhow::Result<Raw> {
        self.skip_ws()?;
        let mut out: Vec<u8> = Vec::new();
        let mut size: u64 = 0;
        let mut too_large = false;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escape = false;
        let mut started = false;
        loop {
            let buf = self.r.fill_buf()?;
            if buf.is_empty() {
                if !started || depth > 0 || in_string {
                    anyhow::bail!("unexpected end of JSON");
                }
                break;
            }
            let mut take = 0usize; // bytes of this buffer that belong to the value
            let mut done = false;
            for &b in buf {
                if in_string {
                    take += 1;
                    if escape {
                        escape = false;
                    } else if b == b'\\' {
                        escape = true;
                    } else if b == b'"' {
                        in_string = false;
                        if depth == 0 {
                            done = true;
                            break;
                        }
                    }
                    continue;
                }
                match b {
                    b'"' => {
                        started = true;
                        in_string = true;
                        take += 1;
                    }
                    b'{' | b'[' => {
                        started = true;
                        depth += 1;
                        take += 1;
                    }
                    b'}' | b']' => {
                        if depth == 0 {
                            // closing bracket of the enclosing container
                            done = true;
                            break;
                        }
                        depth -= 1;
                        take += 1;
                        if depth == 0 {
                            done = true;
                            break;
                        }
                    }
                    b',' | b' ' | b'\n' | b'\r' | b'\t' if depth == 0 => {
                        if !started {
                            anyhow::bail!("expected a JSON value");
                        }
                        done = true;
                        break;
                    }
                    _ => {
                        started = true;
                        take += 1;
                    }
                }
            }
            size += take as u64;
            if !too_large {
                if out.len() + take > cap {
                    too_large = true;
                    out = Vec::new();
                } else {
                    out.extend_from_slice(&buf[..take]);
                }
            }
            self.r.consume(take);
            if done {
                break;
            }
        }
        Ok(Raw { bytes: out, too_large, size })
    }
}
