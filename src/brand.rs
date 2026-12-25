//! The project's old and new names in one place (`src/brand.js`).
//!
//! TeamClaude is being renamed to TeamRouter. Phase 1: the new name is accepted wherever the old one is read
//! (environment, control routes, config path, CLI name), while the old one stays what the program writes.

use crate::env;

/// The name to come.
pub const NAME: &str = "teamrouter";
/// The name today; canonical until the rename's second phase.
pub const LEGACY_NAME: &str = "teamclaude";

pub const ENV_PREFIX: &str = "TEAMROUTER_";
pub const LEGACY_ENV_PREFIX: &str = "TEAMCLAUDE_";

pub const ROUTE_PREFIX: &str = "/teamrouter";
pub const LEGACY_ROUTE_PREFIX: &str = "/teamclaude";

/// One of the program's own environment variables by its name without the prefix. A variable that is set wins
/// over one that is not, even when set to the empty string: `TEAMROUTER_HOST=` masks an inherited
/// `TEAMCLAUDE_HOST`.
pub fn env_var(name: &str) -> Option<String> {
    env_var_in(name, env::var)
}

/// `env_var` over another environment.
pub fn env_var_in(name: &str, get: impl Fn(&str) -> Option<String>) -> Option<String> {
    get(&format!("{ENV_PREFIX}{name}")).or_else(|| get(&format!("{LEGACY_ENV_PREFIX}{name}")))
}

/// `Number(envVar(name))`, NaN when it is not set.
pub fn env_number(name: &str) -> f64 {
    env_var(name).map_or(f64::NAN, |v| crate::js::parse_number(&v))
}

/// The legacy spelling of a control-route URL given in the new one, or `None` when `url` is not under the new
/// prefix. The request handler rewrites with this once, so every route matches one spelling.
pub fn legacy_control_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix(ROUTE_PREFIX)?;
    if !rest.is_empty() && !rest.starts_with(['/', '?']) {
        return None;
    }
    Some(format!("{LEGACY_ROUTE_PREFIX}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // js: brand-rename.test.js:30
    #[test]
    fn env_var_reads_the_new_spelling_first_and_falls_back_to_the_old() {
        let read = |vars: &[(&str, &str)], name: &str| {
            env_var_in(name, |n| vars.iter().find(|(k, _)| *k == n).map(|(_, v)| (*v).to_string()))
        };
        assert_eq!(read(&[], "CONFIG"), None);
        assert_eq!(read(&[("TEAMCLAUDE_CONFIG", "/old")], "CONFIG").as_deref(), Some("/old"));
        assert_eq!(read(&[("TEAMROUTER_CONFIG", "/new")], "CONFIG").as_deref(), Some("/new"));
        let both = [("TEAMROUTER_CONFIG", "/new"), ("TEAMCLAUDE_CONFIG", "/old")];
        assert_eq!(read(&both, "CONFIG").as_deref(), Some("/new"));
        let masked = [("TEAMROUTER_HOST", ""), ("TEAMCLAUDE_HOST", "0.0.0.0")];
        assert_eq!(read(&masked, "HOST").as_deref(), Some(""));
    }

    // js: brand-rename.test.js:40
    #[test]
    fn legacy_control_url_maps_the_new_prefix_and_nothing_else() {
        for (url, expected) in [
            ("/teamrouter/status", Some("/teamclaude/status")),
            ("/teamrouter/mcp/?x=1", Some("/teamclaude/mcp/?x=1")),
            ("/teamrouter", Some("/teamclaude")),
            ("/teamrouter?x", Some("/teamclaude?x")),
            ("/teamrouterx/status", None),
            ("/teamclaude/status", None),
            ("/v1/messages", None),
            ("", None),
        ] {
            assert_eq!(legacy_control_url(url).as_deref(), expected, "{url}");
        }
    }
}
