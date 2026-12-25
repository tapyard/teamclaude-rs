//! Header lists as Node hands them to the sample: `req.headers` and the object given to `writeHead`.
//!
//! Names are lower case, order is that of first appearance, values are strings of latin1 characters. One name
//! holds one value; only `set-cookie` can hold several.

use http::header::{HeaderMap, HeaderName, HeaderValue};

use crate::error::Error;
use crate::js::string::{latin1_decode, latin1_encode};

/// A list of headers. `get`, `set` and `remove` take a name in any case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    entries: Vec<(String, Vec<String>)>,
}

/// Names of which Node keeps the first value and drops repeats.
const FIRST_ONLY: &[&str] = &[
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// `headers[name]`; the first value when there are several.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.position(name).and_then(|i| self.entries[i].1.first()).map(String::as_str)
    }

    /// `headers[name] || ''`.
    pub fn get_or_empty(&self, name: &str) -> &str {
        self.get(name).unwrap_or("")
    }

    pub fn contains(&self, name: &str) -> bool {
        self.position(name).is_some()
    }

    /// Every value of a name.
    pub fn get_all(&self, name: &str) -> &[String] {
        self.position(name).map_or(&[], |i| self.entries[i].1.as_slice())
    }

    /// `headers[name] = value`: replaces in place, or appends a new name.
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.set_all(name, vec![value.into()]);
    }

    /// `headers[name] = [values]`.
    pub fn set_all(&mut self, name: &str, values: Vec<String>) {
        match self.position(name) {
            Some(i) => self.entries[i].1 = values,
            None => self.entries.push((name.to_ascii_lowercase(), values)),
        }
    }

    /// `delete headers[name]`; returns the first value it held.
    pub fn remove(&mut self, name: &str) -> Option<String> {
        self.position(name).and_then(|i| self.entries.remove(i).1.into_iter().next())
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|(name, _)| keep(name));
    }

    /// `Object.entries(headers)` with several values joined by `, `.
    pub fn iter(&self) -> impl Iterator<Item = (&str, String)> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.join(", ")))
    }

    /// The names with their value lists.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_slice()))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(n, _)| n.as_str())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Several values of one name joined into one, as `upstreamFetch`'s response object shows them.
    pub fn flattened(self) -> Self {
        Self { entries: self.entries.into_iter().map(|(n, v)| (n, vec![v.join(", ")])).collect() }
    }

    /// Add a received header line by Node's rules for repeats.
    pub fn add_received(&mut self, name: &str, value: String) {
        let Some(i) = self.position(name) else {
            self.entries.push((name.to_ascii_lowercase(), vec![value]));
            return;
        };
        let (name, values) = &mut self.entries[i];
        if name == "set-cookie" {
            values.push(value);
        } else if !FIRST_ONLY.contains(&name.as_str()) {
            let separator = if name == "cookie" { "; " } else { ", " };
            values[0].push_str(separator);
            values[0].push_str(&value);
        }
    }

    /// The headers of a message received from the network.
    pub fn from_received(map: &HeaderMap) -> Self {
        let mut headers = Self { entries: Vec::with_capacity(map.keys_len()) };
        for (name, value) in map {
            headers.add_received(name.as_str(), latin1_decode(value.as_bytes()));
        }
        headers
    }

    /// The headers as they go on the wire. A name or value Node would refuse is the same error here.
    pub fn to_map(&self) -> Result<HeaderMap, Error> {
        let mut map = HeaderMap::with_capacity(self.entries.len());
        for (name, values) in &self.entries {
            let wire_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                Error::type_error(format!("Header name must be a valid HTTP token [\"{name}\"]"))
                    .with_code("ERR_INVALID_HTTP_TOKEN")
            })?;
            for value in values {
                let wire_value = latin1_encode(value).and_then(|bytes| HeaderValue::from_bytes(&bytes).ok());
                let wire_value = wire_value.ok_or_else(|| {
                    Error::type_error(format!("Invalid character in header content [\"{name}\"]"))
                        .with_code("ERR_INVALID_CHAR")
                })?;
                map.append(wire_name.clone(), wire_value);
            }
        }
        Ok(map)
    }
}

impl<N: AsRef<str>, V: Into<String>> FromIterator<(N, V)> for Headers {
    fn from_iter<T: IntoIterator<Item = (N, V)>>(iter: T) -> Self {
        let mut headers = Self::new();
        for (name, value) in iter {
            headers.set(name.as_ref(), value);
        }
        headers
    }
}

impl<const N: usize> From<[(&str, &str); N]> for Headers {
    fn from(list: [(&str, &str); N]) -> Self {
        list.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_follow_nodes_rules() {
        let mut h = Headers::new();
        for (name, value) in [
            ("Host", "a"),
            ("X-One", "1"),
            ("host", "b"),
            ("Set-Cookie", "a=1"),
            ("x-one", "2"),
            ("set-cookie", "b=2"),
            ("Cookie", "c"),
            ("cookie", "d"),
        ] {
            h.add_received(name, value.to_string());
        }
        assert_eq!(h.names().collect::<Vec<_>>(), ["host", "x-one", "set-cookie", "cookie"]);
        assert_eq!((h.get("HOST"), h.get("x-one"), h.get("cookie")), (Some("a"), Some("1, 2"), Some("c; d")));
        assert_eq!(h.get_all("set-cookie"), ["a=1", "b=2"]);
        assert_eq!(h.to_map().unwrap().get_all("set-cookie").iter().count(), 2);
        assert_eq!(h.flattened().get("set-cookie"), Some("a=1, b=2"));
    }

    #[test]
    fn set_keeps_the_place_and_remove_returns_the_value() {
        let mut h = Headers::from([("a", "1"), ("b", "2")]);
        h.set("A", "3");
        assert_eq!(h.iter().collect::<Vec<_>>(), [("a", "3".to_string()), ("b", "2".to_string())]);
        assert_eq!(h.remove("B").as_deref(), Some("2"));
        assert!(!h.contains("b"));
    }

    #[test]
    fn values_travel_as_latin1_and_bad_ones_are_named() {
        let mut h = Headers::new();
        h.set("x", "caf\u{e9}");
        assert_eq!(h.to_map().unwrap()["x"].as_bytes(), b"caf\xe9");
        h.set("x", "a\nb");
        let err = h.to_map().unwrap_err();
        assert_eq!((err.code(), err.name.as_ref()), (Some("ERR_INVALID_CHAR"), "TypeError"));
        assert!(err.message.contains("\"x\""));
        assert!(Headers::from([("a b", "1")]).to_map().unwrap_err().is("ERR_INVALID_HTTP_TOKEN"));
    }
}
