//! What ships beside the program: the documentation, the example config, the licence and the skill.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failure here is a failed test")]

use std::collections::BTreeSet;

use serde_json::Value;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn shipped(path: &str) -> String {
    std::fs::read_to_string(format!("{ROOT}/{path}")).unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// The words after `teamrouter ` in code: lines of fenced blocks, and inline code spans.
fn commands_named(text: &str) -> BTreeSet<String> {
    let mut fenced = false;
    let mut code = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if fenced {
            code.push(line.trim_start().trim_start_matches("$ "));
        } else {
            code.extend(line.split('`').skip(1).step_by(2));
        }
    }
    let word =
        |rest: &str| rest.split(|c: char| !(c.is_ascii_alphabetic() || c == '-')).next().unwrap_or("").to_string();
    code.iter()
        .filter_map(|span| span.strip_prefix("teamrouter "))
        .map(word)
        .filter(|command| command.starts_with(|c: char| c.is_ascii_alphabetic()))
        .collect()
}

#[test]
fn every_command_the_documentation_and_the_skill_name_exists() {
    let pages = [
        "README.md",
        "docs/accounts.md",
        "docs/compliance.md",
        "docs/configuration.md",
        "docs/deployment.md",
        "docs/local-ai.md",
        "docs/proxy-modes.md",
        "docs/quota.md",
        "docs/routing.md",
        "docs/usage.md",
        "docs/vscode.md",
        "claude-code/skills/switch/SKILL.md",
        "nix/README.md",
        "CONTRIBUTING.md",
    ];
    let named: BTreeSet<String> = pages.iter().flat_map(|page| commands_named(&shipped(page))).collect();
    assert!(named.len() > 20, "{named:?}");
    let dispatcher = shipped("src/cli/mod.rs");
    for command in named {
        // The dashboard is named where the documentation says there is no such command; "teamrouter offline" is
        // what the status line prints.
        let not_a_command = ["dashboard", "offline"].contains(&command.as_str());
        assert!(not_a_command || dispatcher.contains(&format!("\"{command}\"")), "teamrouter {command}");
    }
}

#[test]
fn the_example_config_reads_and_the_licence_keeps_the_original_author() {
    let example: Value = teamrouter::js::parse(&shipped("config.example.json")).expect("valid JSON");
    assert_eq!(example["proxy"]["port"], 3456);
    assert!(example["accounts"].as_array().is_some_and(|accounts| !accounts.is_empty()));
    let licence = shipped("LICENSE");
    assert!(licence.starts_with("MIT License") && licence.contains("Karpel"), "{licence}");
}

/// The last package under the old name is made of the same sources. A program that asked cargo for its name would tell its clients
/// another one there than the prebuilt program of the same version does.
#[test]
fn the_program_does_not_call_itself_after_its_package() {
    fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let entries = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
        entries.flat_map(|path| if path.is_dir() { files(&path) } else { vec![path] }).collect()
    }
    let sources = files(format!("{ROOT}/src").as_ref());
    assert!(sources.len() > 200, "{}", sources.len());
    for file in sources {
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("env!(\"CARGO_PKG_NAME\")"), "{}", file.display());
    }
}

/// Every relative link of the documentation leads to a file of the repository.
#[test]
fn the_links_of_the_documentation_lead_somewhere() {
    let pages = ["README.md", "SECURITY.md", "CONTRIBUTING.md", "nix/README.md"].map(str::to_string).into_iter();
    let docs = ["accounts", "compliance", "configuration", "deployment", "local-ai", "proxy-modes", "quota", "routing"];
    let docs = docs.iter().chain(&["usage", "vscode", "design", "development"]).map(|name| format!("docs/{name}.md"));
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut seen = 0;
    for page in pages.chain(docs) {
        let text = shipped(&page);
        for link in text.split("](").skip(1).filter_map(|rest| rest.split(')').next()) {
            let path = link.split(['#', ' ']).next().unwrap_or_default();
            if path.is_empty() || path.contains("://") || path.starts_with("mailto:") {
                continue;
            }
            seen += 1;
            assert!(root.join(&page).with_file_name(path).exists(), "{page}: {link}");
        }
    }
    assert!(seen > 50, "{seen} links");
}
