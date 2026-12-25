//! The new and the old name in one place (`src/brand.js`).
//!
//! The program is TeamRouter from 0.2.0 on; before, it was TeamClaude, as the Node program still is at the version this port
//! reproduces. The new name is what people read and what is made anew. The old one is accepted wherever it was written down:
//! environment, control routes, headers, config path, services, shell aliases, the file name of the program.

use crate::env;

pub const NAME: &str = "teamrouter";
/// The name up to 0.1.0, and the Node program's.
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

/// The spelling in which `name` is set, for a message; the new one when neither is.
pub fn env_name_in(name: &str, get: impl Fn(&str) -> Option<String>) -> String {
    let legacy = format!("{LEGACY_ENV_PREFIX}{name}");
    let renamed = format!("{ENV_PREFIX}{name}");
    if get(&renamed).is_none() && get(&legacy).is_some() { legacy } else { renamed }
}

/// `Number(envVar(name))`, NaN when it is not set.
pub fn env_number(name: &str) -> f64 {
    env_var(name).map_or(f64::NAN, |v| crate::js::parse_number(&v))
}

/// The legacy spelling of a control-route URL given in the new one, or `None` when `url` is not under the new
/// prefix. The request handler rewrites with this once, so every route matches one spelling: the old one, which status also
/// lists in `caller.refused`.
pub fn legacy_control_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix(ROUTE_PREFIX)?;
    if !rest.is_empty() && !rest.starts_with(['/', '?']) {
        return None;
    }
    Some(format!("{LEGACY_ROUTE_PREFIX}{rest}"))
}

/// The name this program was called by, when it is one of its two, else the new one. For a command that something runs as printed.
pub fn command_name() -> &'static str {
    command_name_of(std::env::args_os().next().as_deref())
}

fn command_name_of(program: Option<&std::ffi::OsStr>) -> &'static str {
    let file = program.map(std::path::Path::new).and_then(std::path::Path::file_name);
    if file.is_some_and(|file| file == LEGACY_NAME) { LEGACY_NAME } else { NAME }
}

/// Both spellings of a request header of ours, the new one first; one that is not ours is itself. Answers carry the old
/// spelling: clients look for it.
pub fn header_names(name: &str) -> Vec<String> {
    let rest = [NAME, LEGACY_NAME].iter().find_map(|brand| name.strip_prefix(&format!("x-{brand}-")));
    match rest {
        Some(rest) => vec![format!("x-{NAME}-{rest}"), format!("x-{LEGACY_NAME}-{rest}")],
        None => vec![name.to_string()],
    }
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

    #[test]
    fn a_command_to_run_has_the_name_this_program_was_called_by() {
        for (program, expected) in [
            (Some("/usr/local/bin/teamclaude"), "teamclaude"),
            (Some("teamclaude"), "teamclaude"),
            (Some("/opt/teamrouter"), "teamrouter"),
            (Some("tr"), "teamrouter"),
            (None, "teamrouter"),
        ] {
            assert_eq!(command_name_of(program.map(std::ffi::OsStr::new)), expected, "{program:?}");
        }
    }

    #[test]
    fn a_header_of_ours_has_two_names_and_any_other_one() {
        let both = ["x-teamrouter-project", "x-teamclaude-project"];
        assert_eq!(header_names("x-teamclaude-project"), both);
        assert_eq!(header_names("x-teamrouter-project"), both);
        assert_eq!(header_names("x-project"), ["x-project"]);
    }

    #[test]
    fn a_message_names_the_spelling_that_is_set() {
        let set = |spelling: &'static str| move |name: &str| (name == spelling).then(String::new);
        assert_eq!(env_name_in("HOST", set("TEAMCLAUDE_HOST")), "TEAMCLAUDE_HOST");
        assert_eq!(env_name_in("HOST", set("TEAMROUTER_HOST")), "TEAMROUTER_HOST");
        assert_eq!(env_name_in("HOST", set("HOST")), "TEAMROUTER_HOST");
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
