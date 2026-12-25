//! The path a request is classified on (`src/classification-path.js`).
//!
//! Every routing decision is a prefix test on the path, while the request goes out as it arrived. So the test
//! reads the path the way whoever resolves it will: percent-decoded exactly once, then backslashes folded to
//! slashes, since the URL parser that builds the outgoing target folds them too. Decoding is a choice for the
//! safe side: a wrong match withholds a pooled credential, a missed one would put it on a path nobody checked.
//! Never twice: `%252e%252e` resolves to a literal segment everywhere.

use crate::js::decode_uri_component;

/// `url` without query and fragment, decoded once, backslashes folded.
pub fn classification_path(url: &str) -> String {
    let path = url.split('?').next().unwrap_or("").split('#').next().unwrap_or("");
    let decoded = decode_uri_component(path).unwrap_or_else(|_| {
        // One malformed escape makes the whole string undecodable; it must not shield the other segments.
        path.split_inclusive(['/', '\\'])
            .map(|part| {
                let (segment, separator) = match part.strip_suffix(['/', '\\']) {
                    Some(segment) => (segment, &part[segment.len()..]),
                    None => (part, ""),
                };
                format!("{}{separator}", decode_uri_component(segment).unwrap_or_else(|_| segment.to_string()))
            })
            .collect()
    });
    decoded.replace('\\', "/")
}
