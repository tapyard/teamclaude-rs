//! What somebody added to a service by hand, and how a new definition keeps it.
//!
//! `service install` writes the whole definition anew. A line it did not write itself goes over as it stands, so that whatever
//! systemd or launchd reads in it (quotes, `%h`, `$NAME`) means the same as before. What cannot go over is named in `left`.

use std::path::Path;

use super::{HEADLESS, LEGACY_LABEL};
use crate::brand::{ENV_PREFIX, LEGACY_ENV_PREFIX};
use crate::deploy::process::basename;

const CONFIG: &str = "CONFIG";

/// The lines of every definition this command has written, here and in the sample, under either name.
const OWN_LINES: [(&str, &str); 8] = [
    ("Description", "TeamClaude multi-account Claude proxy"),
    ("Description", "TeamRouter multi-account Claude proxy"),
    ("Documentation", "https://github.com/KarpelesLab/teamclaude"),
    ("Documentation", "https://github.com/tapyard/teamrouter-rs"),
    ("After", "network-online.target"),
    ("Restart", "always"),
    ("RestartSec", "5"),
    ("WantedBy", "default.target"),
];
const SECTIONS: [&str; 3] = ["Unit", "Service", "Install"];

#[derive(Debug, Default, PartialEq)]
pub(super) struct Kept {
    /// Arguments of the server beyond `--headless`, as written.
    pub arguments: Vec<String>,
    /// Variables: the name, and the assignment as written.
    pub environment: Vec<(String, String)>,
    /// The directories of its `PATH`.
    pub path: Vec<String>,
    /// Other settings: the section (empty in a LaunchAgent), the name, the value as written.
    pub settings: Vec<(String, String, String)>,
    /// What has no place in the new definition, for the person who put it there.
    pub left: Vec<String>,
}

impl Kept {
    /// What went over, by name: a value may be a secret.
    pub fn names(&self) -> Vec<String> {
        let variables = self.environment.iter().map(|(name, _)| name.clone());
        let mut names: Vec<String> = self.arguments.iter().cloned().chain(variables).collect();
        names.extend(self.settings.iter().map(|(_, name, _)| name.clone()));
        names.retain(|name| !is_config(name));
        names.dedup();
        names
    }

    /// An explicit config named now takes the place of the one in the definition.
    pub fn without_config(mut self) -> Self {
        self.environment.retain(|(name, _)| !is_config(name));
        self
    }

    fn command(&mut self, words: Vec<Word>) {
        let Some(at) = words.iter().position(|word| word.text == "server").filter(|at| *at > 0) else {
            let command: Vec<String> = words.into_iter().map(|word| word.raw).collect();
            self.left.push(format!("the command `{}`", command.join(" ")));
            return;
        };
        let mut before = words;
        let after = before.split_off(at + 1);
        before.pop();
        // The program itself, or an interpreter with the script; both give way to this program.
        let interpreted = |words: &[Word]| matches!(words, [program, _] if ["node", "bun", "deno"].iter().any(|name| basename(&program.text).starts_with(name)));
        let plain = before.first().is_some_and(|word| !word.raw.starts_with(['-', '@', ':', '+', '!', '|']));
        if !plain || !(before.len() == 1 || interpreted(&before)) {
            let command: Vec<String> = before.into_iter().map(|word| word.raw).collect();
            self.left.push(format!("`{}` in front of `server`", command.join(" ")));
        }
        self.arguments = after.into_iter().filter(|word| word.text != HEADLESS).map(|word| word.raw).collect();
    }
}

fn is_config(name: &str) -> bool {
    [ENV_PREFIX, LEGACY_ENV_PREFIX].iter().any(|prefix| name.strip_prefix(prefix) == Some(CONFIG))
}

// ── systemd ──────────────────────────────────────────────────

/// One word of a value: as it is written, and as systemd reads it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Word {
    pub raw: String,
    pub text: String,
}

/// The words of a value (systemd.syntax(7), "Quoting"): blanks part them, unless they stand in single or double quotes.
pub(super) fn words(value: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut chars = value.trim_start().chars().peekable();
    while chars.peek().is_some() {
        let (mut raw, mut text, mut quote) = (String::new(), String::new(), None);
        while let Some(c) = chars.next_if(|c| quote.is_some() || !c.is_whitespace()) {
            raw.push(c);
            match c {
                '\\' => {
                    let Some(escaped) = chars.next() else { break };
                    raw.push(escaped);
                    text.push(match escaped {
                        's' => ' ',
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                }
                _ if quote == Some(c) => quote = None,
                '"' | '\'' if quote.is_none() => quote = Some(c),
                _ => text.push(c),
            }
        }
        words.push(Word { raw, text });
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
    }
    words
}

/// A setting of a unit: its section, its name, its value, and which lines it takes.
struct Directive {
    section: String,
    key: String,
    value: String,
    lines: std::ops::Range<usize>,
}

/// The settings in order. A line that ends in a backslash goes on in the next one; comments are passed over.
fn directives(unit: &str) -> Vec<Directive> {
    let comment = |line: &str| line.trim_start().starts_with(['#', ';']);
    let mut found = Vec::new();
    let mut section = String::new();
    let mut lines = unit.lines().enumerate();
    while let Some((at, line)) = lines.next() {
        let mut whole = String::new();
        let (mut part, mut end) = (line, at + 1);
        if part.trim().is_empty() || comment(part) {
            continue;
        }
        while let Some(continued) = part.strip_suffix('\\') {
            whole.push_str(continued);
            whole.push(' ');
            part = "";
            for (next, line) in lines.by_ref() {
                end = next + 1;
                if !comment(line) {
                    part = line;
                    break;
                }
            }
        }
        whole.push_str(part);
        if let Some(name) = whole.trim().strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            section = name.to_string();
        } else if let Some((key, value)) = whole.split_once('=') {
            let (key, value) = (key.trim().to_string(), value.trim().to_string());
            found.push(Directive { section: section.clone(), key, value, lines: at..end });
        }
    }
    found
}

/// The commands a unit starts, as words. An empty line takes back those before it.
fn commands(unit: &str) -> Vec<Vec<Word>> {
    let mut commands = Vec::new();
    for directive in directives(unit).into_iter().filter(|d| d.key == "ExecStart") {
        if directive.value.is_empty() {
            commands.clear();
        } else {
            commands.push(words(&directive.value));
        }
    }
    commands
}

/// What `service install` of 0.1.0 or of the sample wrote, whoever edited it since: the description of the unit, or the command.
pub(super) fn made_here(definition: &str) -> bool {
    let serves = |words: &Vec<Word>| {
        let mut words = words.iter().skip(1).skip_while(|word| word.text != "server");
        words.any(|word| word.text == HEADLESS)
    };
    let described = |d: &Directive| d.key == "Description" && OWN_LINES.contains(&(&d.key, &d.value));
    if directives(definition).iter().any(described) || commands(definition).iter().any(serves) {
        return true;
    }
    let squeezed: String = definition.lines().map(str::trim).collect();
    squeezed.contains(&format!("<key>Label</key><string>{LEGACY_LABEL}</string>"))
        && squeezed.contains("<string>server</string>")
        && squeezed.contains(&format!("<string>{HEADLESS}</string>"))
}

/// What the unit has beyond what this command writes. `drop_ins` are the files of its `.d` directory, in order: a variable set there,
/// or in a file one of them names, outranks the unit. With `taken_over` the unit goes away and so does a command set in a drop-in,
/// which was started in the place of the unit's own; else the drop-ins stay as they are.
pub(super) fn of_unit(unit: &str, drop_ins: &[String], taken_over: bool) -> Kept {
    let mut kept = Kept::default();
    let mut environment: Vec<Word> = Vec::new();
    for Directive { section, key, value, .. } in directives(unit) {
        match (section.as_str(), key.as_str()) {
            ("Service", "ExecStart") => {}
            ("Service", "Environment") if value.is_empty() => environment.clear(),
            ("Service", "Environment") => environment.extend(words(&value)),
            (section, _) if !SECTIONS.contains(&section) => kept.left.push(format!("[{section}] {key}")),
            _ => kept.settings.push((section, key, value)),
        }
    }
    // Our own line goes, unless somebody has put another of its kind beside it: then theirs are all there are.
    let own = |(_, key, value): &(String, String, String)| OWN_LINES.contains(&(key, value));
    let changed: Vec<String> = kept.settings.iter().filter(|line| !own(line)).map(|(_, key, _)| key.clone()).collect();
    kept.settings.retain(|line| changed.contains(&line.1));
    for word in environment {
        match word.text.split_once('=') {
            Some(("PATH", path)) => kept.path = path.split(':').map(str::to_string).collect(),
            Some((name, _)) => kept.environment.push((name.to_string(), word.raw)),
            None => kept.left.push(format!("`{}` in Environment=", word.raw)),
        }
    }
    // On lines of their own: a file may lack its last line break.
    let all = [&[unit.to_string()], drop_ins].concat().join("\n");
    if let Some(command) = commands(if taken_over { &all } else { unit }).pop() {
        kept.command(command);
    }
    let elsewhere = drop_ins.iter().any(|text| {
        let sets =
            |d: &Directive| d.key == "Environment" && words(&d.value).iter().any(|w| is_config(name_of(&w.text)));
        directives(text).iter().any(sets)
    }) || directives(&all).iter().any(|d| d.key == "EnvironmentFile");
    // Under its new name it would outrank the old one there.
    if !elsewhere {
        rename_config(&mut kept.environment);
    }
    kept
}

fn name_of(assignment: &str) -> &str {
    assignment.split('=').next().unwrap_or_default()
}

/// The config path under the new name of its variable, unless that is there too.
fn rename_config(environment: &mut [(String, String)]) {
    let (new, old) = (format!("{ENV_PREFIX}{CONFIG}"), format!("{LEGACY_ENV_PREFIX}{CONFIG}"));
    if environment.iter().any(|(name, _)| *name == new) {
        return;
    }
    for (name, raw) in environment.iter_mut().filter(|(name, _)| *name == old) {
        *raw = raw.replacen(&old, &new, 1);
        name.clone_from(&new);
    }
}

/// `unit`, as this command writes it, with what is kept.
pub(super) fn into_unit(unit: &str, kept: &Kept) -> String {
    let theirs = |section: &str, key: &str| kept.settings.iter().any(|(s, k, _)| s == section && k == key);
    let mut out = String::new();
    let mut section = String::new();
    let finish = |out: &mut String, section: &str| {
        for (_, key, value) in kept.settings.iter().filter(|(s, ..)| s == section) {
            out.push_str(&format!("{key}={value}\n"));
        }
        if section == "Service" {
            kept.environment.iter().for_each(|(_, raw)| out.push_str(&format!("Environment={raw}\n")));
        }
    };
    for line in unit.lines() {
        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            section = name.to_string();
        } else if line.is_empty() {
            finish(&mut out, &section);
            section.clear();
        } else if let Some((key, _)) = line.split_once('=') {
            if theirs(&section, key) {
                continue;
            }
            if key == "ExecStart" {
                let arguments = kept.arguments.iter().map(|raw| format!(" {raw}")).collect::<String>();
                out.push_str(&format!("{line}{arguments}\n"));
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    finish(&mut out, &section);
    out
}

/// A drop-in without the command it starts, which would be the old program; `None` when it names none.
pub(super) fn without_command(drop_in: &str) -> Option<String> {
    let commands: Vec<Directive> = directives(drop_in).into_iter().filter(|d| d.key == "ExecStart").collect();
    if commands.is_empty() {
        return None;
    }
    let lines = drop_in.lines().enumerate().filter(|(at, _)| !commands.iter().any(|d| d.lines.contains(at)));
    Some(lines.map(|(_, line)| format!("{line}\n")).collect())
}

/// Where the config of a unit is.
#[derive(Debug, PartialEq)]
pub(super) enum ConfigOf {
    /// The usual place.
    Usual,
    Path(String),
    /// Whatever this file says, which cannot be read here.
    File(String),
}

/// The config that a unit with these drop-ins uses. `home` stands for `%h`.
pub(super) fn config_of_unit(unit: &str, drop_ins: &[String], home: &str) -> ConfigOf {
    let expand = |text: &str| text.split("%%").map(|part| part.replace("%h", home)).collect::<Vec<_>>().join("%");
    let (mut set, mut files) = (Vec::new(), Vec::new());
    for text in [&[unit.to_string()], drop_ins].concat() {
        for Directive { key, value, .. } in directives(&text) {
            let into = match key.as_str() {
                "Environment" => &mut set,
                "EnvironmentFile" => &mut files,
                _ => continue,
            };
            if value.is_empty() {
                into.clear();
            } else if key == "Environment" {
                into.extend(words(&value).into_iter().map(|word| expand(&word.text)));
            } else {
                into.push(expand(&value));
            }
        }
    }
    // The files outrank the lines, wherever they stand.
    for file in files {
        let path = file.strip_prefix('-').unwrap_or(&file);
        match std::fs::read_to_string(path) {
            Ok(text) => set.extend(text.lines().filter_map(assignment_of_file)),
            Err(_) if file.starts_with('-') && !Path::new(path).exists() => {}
            Err(_) => return ConfigOf::File(path.to_string()),
        }
    }
    let value = |prefix: &str| {
        let name = format!("{prefix}{CONFIG}");
        set.iter().rev().find_map(|word| word.strip_prefix(&name)?.strip_prefix('=').map(str::to_string))
    };
    match value(ENV_PREFIX).or_else(|| value(LEGACY_ENV_PREFIX)).filter(|path| !path.is_empty()) {
        Some(path) => ConfigOf::Path(path),
        None => ConfigOf::Usual,
    }
}

/// `NAME=value` of a line of an EnvironmentFile, where quotes may stand around the value.
fn assignment_of_file(line: &str) -> Option<String> {
    let line = line.trim();
    let (name, value) = line.split_once('=').filter(|_| !line.starts_with(['#', ';']))?;
    let value = value.trim();
    let bare = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(value);
    Some(format!("{}={bare}", name.trim()))
}

// ── launchd ──────────────────────────────────────────────────

/// The keys of a property list's dictionary, each with its value as written. `None` for what is not written as `launchctl` and this
/// command do.
fn entries(dictionary: &str) -> Option<Vec<(String, String)>> {
    let mut found = Vec::new();
    let mut rest = without_comments(dictionary);
    loop {
        let text = rest.trim_start();
        if text.is_empty() {
            return Some(found);
        }
        let (key, after) = text.strip_prefix("<key>")?.split_once("</key>")?;
        let value = after.trim_start();
        let length = element(value)?;
        found.push((unescape(key.trim()), value.get(..length)?.to_string()));
        rest = value.get(length..)?.to_string();
    }
}

fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, comment)) = rest.split_once("<!--") {
        out.push_str(before);
        rest = comment.split_once("-->").map_or("", |(_, after)| after);
    }
    out + rest
}

/// How long the element is that `text` begins with.
fn element(text: &str) -> Option<usize> {
    let inside = text.strip_prefix('<')?;
    let end = inside.find('>')?;
    if inside.get(..end)?.ends_with('/') {
        return Some(end + 2);
    }
    let name = inside.get(..end)?.split_whitespace().next()?;
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let (mut at, mut depth) = (end + 2, 1);
    while depth > 0 {
        let rest = text.get(at..)?;
        let step = rest.find('<')?;
        let tag = rest.get(step..)?;
        if tag.starts_with(&close) {
            depth -= 1;
        } else if tag.starts_with(&open) {
            depth += 1;
        }
        at += step + tag.find('>')? + 1;
    }
    Some(at)
}

/// What stands between the tags of an element.
fn inside(element: &str) -> &str {
    let from = element.find('>').map_or(0, |at| at + 1);
    element.get(from..element.rfind("</").unwrap_or(from)).unwrap_or_default()
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// What the LaunchAgent has beyond what this command writes. `logs` are the files that this command has written there.
pub(super) fn of_agent(agent: &str, logs: &[String]) -> Kept {
    let mut kept = Kept::default();
    let dictionary = agent.split_once("<dict>").and_then(|(_, rest)| rest.rsplit_once("</dict>"));
    let Some(found) = dictionary.and_then(|(inside, _)| entries(inside)) else {
        kept.left.push("the settings of the old definition, which could not be read".into());
        return kept;
    };
    for (key, value) in found {
        let text = unescape(inside(&value).trim());
        match key.as_str() {
            "Label" => {}
            "ProgramArguments" => {
                let strings = inside(&value).split("</string>").filter_map(|part| part.split_once("<string>"));
                kept.command(strings.map(|(_, raw)| Word { raw: raw.into(), text: unescape(raw) }).collect());
            }
            "EnvironmentVariables" => match entries(inside(&value)) {
                Some(variables) => {
                    for (name, value) in variables {
                        if name == "PATH" {
                            kept.path = unescape(inside(&value)).split(':').map(str::to_string).collect();
                        } else {
                            kept.environment.push((name, value));
                        }
                    }
                }
                None => kept.left.push(key),
            },
            "RunAtLoad" | "KeepAlive" if value == "<true/>" => {}
            // It was Background before 1.1.
            "ProcessType" if text == "Standard" || text == "Background" => {}
            "StandardOutPath" | "StandardErrorPath" if logs.contains(&text) => {}
            _ => kept.settings.push((String::new(), key, value)),
        }
    }
    rename_agent_config(&mut kept.environment);
    kept
}

/// As `rename_config`; in a LaunchAgent the value does not hold the name.
fn rename_agent_config(environment: &mut [(String, String)]) {
    let new = format!("{ENV_PREFIX}{CONFIG}");
    if !environment.iter().any(|(name, _)| *name == new) {
        environment.iter_mut().filter(|(name, _)| is_config(name)).for_each(|(name, _)| name.clone_from(&new));
    }
}

/// `agent`, as this command writes it, with what is kept.
pub(super) fn into_agent(agent: &str, kept: &Kept) -> String {
    let mut out = agent.to_string();
    for raw in &kept.arguments {
        // After the last one.
        out = out.replacen("\n  </array>", &format!("\n    <string>{raw}</string>\n  </array>"), 1);
    }
    let variables = kept
        .environment
        .iter()
        .map(|(name, value)| format!("\n    <key>{}</key>\n    {value}", super::xml_escape(name)));
    out = out.replacen("\n  </dict>", &format!("{}\n  </dict>", variables.collect::<String>()), 1);
    for (_, key, value) in &kept.settings {
        let name = format!("  <key>{}</key>\n  ", super::xml_escape(key));
        let ours = out
            .split_once(&name)
            .and_then(|(before, rest)| Some((before.to_string(), rest.get(element(rest)?..)?.to_string())));
        out = match ours {
            Some((before, after)) => format!("{before}{name}{value}{after}"),
            None => out.replacen("\n</dict>\n</plist>", &format!("\n{name}{value}\n</dict>\n</plist>"), 1),
        };
    }
    out
}

/// The text of one key of a LaunchAgent, or of one of its variables.
pub(super) fn agent_text(agent: &str, key: &str) -> Option<String> {
    let (_, rest) = agent.split_once(&format!("<key>{key}</key>"))?;
    let value = rest.trim_start();
    Some(unescape(inside(value.get(..element(value)?)?).trim()))
}

pub(super) fn config_of_agent(agent: &str) -> ConfigOf {
    let value = |prefix: &str| agent_text(agent, &format!("{prefix}{CONFIG}"));
    match value(ENV_PREFIX).or_else(|| value(LEGACY_ENV_PREFIX)).filter(|path| !path.is_empty()) {
        Some(path) => ConfigOf::Path(path),
        None => ConfigOf::Usual,
    }
}
