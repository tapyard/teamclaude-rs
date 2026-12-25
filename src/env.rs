//! `process.env`, with a per-thread overlay for tests.
//!
//! The sample's tests set variables around a call; a Rust test process runs its tests in parallel threads, so a
//! real `set_var` is out. Everything reads the environment through here. Inside this crate's own unit tests the
//! real environment is not visible at all (except `PATH` and `TMPDIR`), so no test can find the developer's
//! HOME, proxy or TEAMROUTER_* settings.

use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    static OVERLAY: RefCell<HashMap<String, Option<String>>> = RefCell::default();
}

/// `process.env[name]`.
pub fn var(name: &str) -> Option<String> {
    if let Some(value) = OVERLAY.with_borrow(|o| o.get(name).cloned()) {
        return value;
    }
    if cfg!(test) && !matches!(name, "PATH" | "TMPDIR") {
        return None;
    }
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// Every variable, for a child process or an enumeration.
pub fn all() -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .filter(|(k, _)| !cfg!(test) || matches!(k.as_str(), "PATH" | "TMPDIR"))
        .collect();
    OVERLAY.with_borrow(|overlay| {
        vars.retain(|(k, _)| !overlay.contains_key(k));
        vars.extend(overlay.iter().filter_map(|(k, v)| Some((k.clone(), v.clone()?))));
    });
    vars
}

/// Set (or, with `None`, unset) variables for the current thread until the guard is dropped.
#[must_use = "the variables are restored when the guard is dropped"]
pub fn scoped(vars: &[(&str, Option<&str>)]) -> Scope {
    let previous = OVERLAY.with_borrow_mut(|overlay| {
        vars.iter()
            .map(|(name, value)| {
                let old = overlay.insert((*name).to_string(), value.map(str::to_string));
                ((*name).to_string(), old)
            })
            .collect()
    });
    Scope { previous }
}

/// Restores what `scoped` replaced.
pub struct Scope {
    previous: Vec<(String, Option<Option<String>>)>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        OVERLAY.with_borrow_mut(|overlay| {
            for (name, old) in self.previous.drain(..).rev() {
                match old {
                    Some(value) => overlay.insert(name, value),
                    None => overlay.remove(&name),
                };
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_values_nest_and_restore() {
        assert_eq!(var("HOME"), None);
        let _outer = scoped(&[("A", Some("1")), ("B", Some("2"))]);
        {
            let _inner = scoped(&[("A", None)]);
            assert_eq!((var("A"), var("B")), (None, Some("2".into())));
            assert!(!all().iter().any(|(k, _)| k == "A"));
        }
        assert_eq!(var("A"), Some("1".into()));
    }
}
