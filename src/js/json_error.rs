//! What V8 says about a text that is not JSON. People read these lines when they have broken their config by hand, and
//! the sample prints them as they are.
//!
//! The walk is V8's own (`json-parser.cc`), over UTF-16 code units, since its positions count those.

/// Context around the offending character, on each side.
const CONTEXT: usize = 10;

struct Walk {
    text: Vec<u16>,
    at: usize,
}

/// `Err` is the message.
type Step<T = ()> = Result<T, String>;

const QUOTE: u16 = b'"' as u16;

fn is_digit(c: Option<u16>) -> bool {
    c.is_some_and(|c| (u16::from(b'0')..=u16::from(b'9')).contains(&c))
}

/// The message of `JSON.parse(text)`, `None` when V8 has nothing against the text.
pub fn message(text: &str) -> Option<String> {
    let mut walk = Walk { text: text.encode_utf16().collect(), at: 0 };
    walk.document().err()
}

impl Walk {
    fn peek(&self) -> Option<u16> {
        self.text.get(self.at).copied()
    }

    fn is(&self, c: u8) -> bool {
        self.peek() == Some(c.into())
    }

    /// Take `c`, past whitespace, when it is next.
    fn check(&mut self, c: u8) -> bool {
        while matches!(self.peek(), Some(0x20 | 0x09 | 0x0a | 0x0d)) {
            self.at += 1;
        }
        let found = self.is(c);
        self.at += usize::from(found);
        found
    }

    fn slice(&self, from: usize, to: usize) -> String {
        String::from_utf16_lossy(self.text.get(from..to).unwrap_or_default())
    }

    /// An error with a message of its own.
    fn expected<T>(&self, what: &str) -> Step<T> {
        self.placed(&format!("{what} in JSON"))
    }

    /// `what`, and where.
    fn placed<T>(&self, what: &str) -> Step<T> {
        let (mut line, mut start, mut i) = (1, 0, 0);
        while i < self.at.min(self.text.len()) {
            let c = self.text[i];
            // `\r\n` is one line end, also with the place between the two.
            if c == 0x0d && self.at > i + 1 && self.text.get(i + 1) == Some(&0x0a) {
                i += 1;
            }
            if c == 0x0d || c == 0x0a {
                line += 1;
                start = i + 1;
            }
            i += 1;
        }
        Err(format!("{what} at position {} (line {line} column {})", self.at, 1 + self.at - start))
    }

    /// The general error about the character here.
    fn unexpected<T>(&self) -> Step<T> {
        let Some(c) = self.peek() else { return Err("Unexpected end of JSON input".into()) };
        if is_digit(Some(c)) || c == u16::from(b'-') {
            return self.expected("Unexpected number");
        }
        if c == QUOTE {
            return self.expected("Unexpected string");
        }
        let length = self.text.len();
        let all = self.slice(0, length);
        if matches!(all.as_str(), "NaN" | "Infinity" | "undefined" | "[object Object]") {
            return Err(format!("\"{all}\" is not valid JSON"));
        }
        let token = self.slice(self.at, self.at + 1);
        let shown = if length <= 2 * CONTEXT {
            format!("\"{all}\"")
        } else {
            let from = self.at.saturating_sub(CONTEXT);
            let to = (self.at + CONTEXT).min(length);
            let before = if self.at < CONTEXT { "" } else { "..." };
            let after = if self.at >= length - CONTEXT { "" } else { "..." };
            format!("{before}\"{}\"{after}", self.slice(from, to))
        };
        Err(format!("Unexpected token '{token}', {shown} is not valid JSON"))
    }

    fn document(&mut self) -> Step {
        self.value()?;
        self.check(0);
        if self.at < self.text.len() { self.placed("Unexpected non-whitespace character after JSON") } else { Ok(()) }
    }

    /// One value, without recursion: the text may nest without end.
    fn value(&mut self) -> Step {
        // Whether each open container is an object.
        let mut open: Vec<bool> = Vec::new();
        loop {
            if self.check(b'{') {
                if !self.check(b'}') {
                    self.key("Expected property name or '}'")?;
                    open.push(true);
                    continue;
                }
            } else if self.check(b'[') {
                if !self.check(b']') {
                    open.push(false);
                    continue;
                }
            } else {
                self.scalar()?;
            }
            loop {
                let Some(object) = open.last() else { return Ok(()) };
                let object = *object;
                if self.check(b',') {
                    if object {
                        self.key("Expected double-quoted property name")?;
                    }
                    break;
                }
                if !self.check(if object { b'}' } else { b']' }) {
                    return self.expected(if object {
                        "Expected ',' or '}' after property value"
                    } else {
                        "Expected ',' or ']' after array element"
                    });
                }
                open.pop();
            }
        }
    }

    fn key(&mut self, otherwise: &str) -> Step {
        if !self.check(b'"') {
            return self.expected(otherwise);
        }
        self.string()?;
        if self.check(b':') { Ok(()) } else { self.expected("Expected ':' after property name") }
    }

    /// Anything but a container, whitespace already skipped.
    fn scalar(&mut self) -> Step {
        for word in ["true", "false", "null"] {
            if self.peek() == word.bytes().next().map(u16::from) {
                for c in word.bytes() {
                    if !self.is(c) {
                        return self.unexpected();
                    }
                    self.at += 1;
                }
                return Ok(());
            }
        }
        if self.is(b'"') {
            self.at += 1;
            return self.string();
        }
        if self.is(b'-') || is_digit(self.peek()) { self.number() } else { self.unexpected() }
    }

    fn digits(&mut self, missing: &str) -> Step {
        if !is_digit(self.peek()) {
            return self.expected(missing);
        }
        while is_digit(self.peek()) {
            self.at += 1;
        }
        Ok(())
    }

    fn number(&mut self) -> Step {
        self.at += usize::from(self.is(b'-'));
        if self.is(b'0') {
            self.at += 1;
            if is_digit(self.peek()) {
                return self.expected("Unexpected number");
            }
        } else {
            self.digits("No number after minus sign")?;
        }
        if self.is(b'.') {
            self.at += 1;
            self.digits("Unterminated fractional number")?;
        }
        if self.is(b'e') || self.is(b'E') {
            self.at += 1;
            self.at += usize::from(self.is(b'+') || self.is(b'-'));
            self.digits("Exponent part is missing a number")?;
        }
        Ok(())
    }

    /// The rest of a string, its opening quote taken.
    fn string(&mut self) -> Step {
        loop {
            let Some(c) = self.peek() else { return self.expected("Unterminated string") };
            if c < 0x20 {
                return self.expected("Bad control character in string literal");
            }
            self.at += 1;
            if c == QUOTE {
                return Ok(());
            }
            if c != u16::from(b'\\') {
                continue;
            }
            let escaped = self.peek().and_then(|c| u8::try_from(c).ok());
            match escaped {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => self.at += 1,
                Some(b'u') => {
                    for _ in 0..4 {
                        self.at += 1;
                        let hex =
                            self.peek().and_then(|c| char::from_u32(c.into())).is_some_and(|c| c.is_ascii_hexdigit());
                        if !hex {
                            return self.expected("Bad Unicode escape");
                        }
                    }
                    self.at += 1;
                }
                _ if self.peek().is_none() => return self.unexpected(),
                _ => return self.expected("Bad escaped character"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken texts with what Node 26 says about each, `null` for a good one.
    #[test]
    fn the_messages_are_those_of_v8() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/json-errors.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let text = case[0].as_str().unwrap();
            assert_eq!(message(text).as_deref(), case[1].as_str(), "{text:?}");
        }
    }
}
