//! Parser for Python `repr` of dicts and lists, e.g. `{'cache_read': 1024, 'x': None}`.
//! LangSmith's OTel exporter writes `gen_ai.usage.input_token_details` this way instead of
//! JSON. Supports str (single or double quotes), int, float, True, False, None, dict, list
//! and tuple. Anything else fails, and the caller keeps the raw text.

use serde_json::{Map, Number, Value as Json};

/// Parses `text` as a Python literal. `None` if it is not one this parser understands.
#[must_use]
pub(crate) fn parse(text: &str) -> Option<Json> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
        depth: 0,
    };
    let v = p.value()?;
    p.ws();
    (p.i == p.s.len()).then_some(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

const MAX_DEPTH: usize = 64;

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Option<Json> {
        self.ws();
        match self.peek()? {
            b'{' => self.dict(),
            b'[' => self.seq(b']'),
            b'(' => self.seq(b')'),
            b'\'' | b'"' => self.string().map(Json::String),
            _ => self.atom(),
        }
    }

    fn enter(&mut self) -> Option<()> {
        self.depth += 1;
        (self.depth <= MAX_DEPTH).then_some(())
    }

    fn dict(&mut self) -> Option<Json> {
        self.enter()?;
        self.i += 1;
        let mut map = Map::new();
        loop {
            if self.eat(b'}') {
                break;
            }
            let key = match self.value()? {
                Json::String(s) => s,
                other => other.to_string(),
            };
            if !self.eat(b':') {
                return None;
            }
            let v = self.value()?;
            map.insert(key, v);
            if self.eat(b',') {
                continue;
            }
            if self.eat(b'}') {
                break;
            }
            return None;
        }
        self.depth -= 1;
        Some(Json::Object(map))
    }

    fn seq(&mut self, close: u8) -> Option<Json> {
        self.enter()?;
        self.i += 1;
        let mut out = Vec::new();
        loop {
            if self.eat(close) {
                break;
            }
            out.push(self.value()?);
            if self.eat(b',') {
                continue;
            }
            if self.eat(close) {
                break;
            }
            return None;
        }
        self.depth -= 1;
        Some(Json::Array(out))
    }

    fn string(&mut self) -> Option<String> {
        let quote = self.peek()?;
        self.i += 1;
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            self.i += 1;
            if c == quote {
                return String::from_utf8(out).ok();
            }
            if c == b'\\' {
                let e = self.peek()?;
                self.i += 1;
                out.push(match e {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'0' => 0,
                    other => other,
                });
            } else {
                out.push(c);
            }
        }
        None
    }

    fn atom(&mut self) -> Option<Json> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+' | b'_') {
                self.i += 1;
            } else {
                break;
            }
        }
        let word = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        match word {
            "True" => Some(Json::Bool(true)),
            "False" => Some(Json::Bool(false)),
            "None" => Some(Json::Null),
            _ => {
                if let Ok(i) = word.parse::<i64>() {
                    Some(Json::Number(i.into()))
                } else {
                    word.parse::<f64>()
                        .ok()
                        .and_then(Number::from_f64)
                        .map(Json::Number)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn langsmith_token_details() {
        assert_eq!(
            parse("{'cache_read': 1024, 'cache_creation': 0}").unwrap(),
            json!({"cache_read":1024,"cache_creation":0})
        );
        assert_eq!(
            parse("{'a': [1, 2.5, True, None, \"x'y\"], 'b': (3,)}").unwrap(),
            json!({"a":[1,2.5,true,null,"x'y"],"b":[3]})
        );
        assert!(parse("{'a': }").is_none());
        assert!(parse("{'a': 1} trailing").is_none());
    }

    #[test]
    fn deep_nesting_is_refused() {
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(parse(&deep).is_none());
    }
}
