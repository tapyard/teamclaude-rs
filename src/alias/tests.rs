use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::*;
use crate::support::TempDir;

fn text(path: std::path::PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

fn executable(path: &str, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::support::runnable(path);
}

// js: alias.test.js:10
#[test]
fn alias_line_uses_the_right_syntax_per_shell() {
    assert_eq!(alias_line("bash", "teamclaude"), "alias claude='teamclaude run --'");
    assert_eq!(alias_line("zsh", "teamclaude"), "alias claude='teamclaude run --'");
    assert_eq!(alias_line("fish", "teamclaude"), "alias claude 'teamclaude run --'");
}

// js: alias.test.js:16
#[test]
fn alias_line_embeds_a_quoted_absolute_path_when_teamclaude_is_not_on_path() {
    assert_eq!(alias_line("bash", "\"/opt/tc/index.js\""), "alias claude='\"/opt/tc/index.js\" run --'");
    assert_eq!(alias_line("fish", "\"/opt/tc/index.js\""), "alias claude '\"/opt/tc/index.js\" run --'");
}

// js: alias.test.js:23
#[test]
fn alias_line_survives_a_quote_in_the_embedded_path_in_bash_and_in_fish() {
    let reference = "\"/home/o'brien/tc/index.js\"";
    assert_eq!(alias_line("bash", reference), "alias claude='\"/home/o'\"'\"'brien/tc/index.js\" run --'");
    assert_eq!(alias_line("fish", reference), "alias claude '\"/home/o'\"'\"'brien/tc/index.js\" run --'");
}

// js: alias.test.js:31
#[test]
fn an_alias_with_a_quote_and_a_space_in_the_path_runs_the_script_under_bash() {
    let dir = TempDir::new();
    let folder = dir.join("tc-o'brien has space");
    std::fs::create_dir(&folder).unwrap();
    let script = text(folder.join("index.js"));
    executable(&script, "#!/bin/sh\nprintf \"%s|\" \"$@\"\n");
    let _env = crate::env::scoped(&[("PATH", Some(""))]);
    let line = alias_line("bash", &teamclaude_ref_for(Some(&script)));
    let result = std::process::Command::new("bash")
        .args(["-O", "expand_aliases", "-c", &format!("{line}\nclaude one \"two words\"")])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "run|--|one|two words|");
}

// js: alias.test.js:47
#[test]
fn teamclaude_ref_escapes_what_the_shell_reads_inside_double_quotes() {
    let dir = TempDir::new();
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    assert_eq!(teamclaude_ref_for(Some("/opt/we$ird\"dir\\x/index.js")), "\"/opt/we\\$ird\\\"dir\\\\x/index.js\"");
}

// js: alias.test.js:63
#[test]
fn install_and_uninstall_replace_the_rc_file_whole_keeping_its_mode() {
    let dir = TempDir::new();
    let rc = text(dir.write(".bashrc", "export FOO=1\n"));
    std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::metadata(&rc).unwrap().ino();
    install_alias("bash", &rc).unwrap();
    let after = std::fs::metadata(&rc).unwrap();
    assert_ne!(after.ino(), before, "a new inode: written beside and renamed over");
    assert_eq!(after.mode() & 0o777, 0o600);
    assert!(dir.read(".bashrc").contains("alias claude="));
    uninstall_alias(&rc).unwrap();
    assert_eq!(std::fs::metadata(&rc).unwrap().mode() & 0o777, 0o600);
    assert_eq!(dir.read(".bashrc"), "export FOO=1\n");
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, [".bashrc"]);
}

// js: alias.test.js:84
#[test]
fn teamclaude_ref_returns_the_bare_command_when_it_is_on_path() {
    let dir = TempDir::new();
    executable(&text(dir.join("teamclaude")), "#!/bin/sh\n");
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    assert_eq!(teamclaude_ref(), "teamclaude");
}

// js: alias.test.js:99
#[test]
fn teamclaude_ref_falls_back_to_a_quoted_absolute_path_when_not_on_path() {
    let dir = TempDir::new();
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    let reference = teamclaude_ref();
    assert!(reference.starts_with('"') && reference.ends_with('"'));
    assert!(reference.contains('/'));
    assert_ne!(reference, "teamclaude");
}

// js: alias.test.js:114
#[test]
fn rc_path_for_shell_maps_shells_to_their_rc_files() {
    let _env = crate::env::scoped(&[("HOME", Some("/home/u")), ("XDG_CONFIG_HOME", None)]);
    assert_eq!(rc_path_for_shell("bash"), "/home/u/.bashrc");
    assert_eq!(rc_path_for_shell("zsh"), "/home/u/.zshrc");
    assert_eq!(rc_path_for_shell("sh"), "/home/u/.profile");
    assert_eq!(rc_path_for_shell("fish"), "/home/u/.config/fish/conf.d/teamclaude.fish");
}

// js: alias.test.js:131
#[test]
fn install_adds_the_alias_is_idempotent_and_uninstall_removes_it_cleanly() {
    let dir = TempDir::new();
    let rc = text(dir.write(".bashrc", "# existing user content\nexport FOO=1\n"));
    install_alias("bash", &rc).unwrap();
    let content = dir.read(".bashrc");
    assert!(content.lines().any(|l| l.starts_with("alias claude=") && l.contains("run --")));
    assert!(content.contains("# teamclaude alias"));
    assert!(content.contains("# existing user content"));

    install_alias("bash", &rc).unwrap();
    assert_eq!(dir.read(".bashrc").matches("alias claude=").count(), 1);

    uninstall_alias(&rc).unwrap();
    let content = dir.read(".bashrc");
    assert!(!content.contains("alias claude="));
    assert!(!content.contains("# teamclaude alias"));
    assert!(content.contains("export FOO=1"));
}

// js: alias.test.js:158
#[test]
fn uninstall_removes_our_block_even_if_the_embedded_path_differs() {
    let dir = TempDir::new();
    let block = "export FOO=1\n# teamclaude alias\nalias claude='\"/old/path/index.js\" run --'\n";
    let rc = text(dir.write(".bashrc", block));
    uninstall_alias(&rc).unwrap();
    let content = dir.read(".bashrc");
    assert!(!content.contains("alias claude="));
    assert!(!content.contains("# teamclaude alias"));
    assert!(content.contains("export FOO=1"));
}

// js: alias.test.js:175
#[test]
fn uninstall_of_a_dedicated_fish_drop_file_removes_the_file_when_empty() {
    let dir = TempDir::new();
    let rc = text(dir.join("teamclaude.fish"));
    install_alias("fish", &rc).unwrap();
    assert!(Path::new(&rc).exists());
    uninstall_alias(&rc).unwrap();
    assert!(!Path::new(&rc).exists());
}

/// Where the sample differs: see docs/differences.md.
#[test]
fn an_rc_file_without_the_alias_is_left_alone_and_a_linked_one_stays_linked() {
    let dir = TempDir::new();
    let untouched: &[u8] = b"a\n\n\n\nb \xff\n";
    let real = dir.write("dotfiles/bashrc", untouched);
    let link = text(dir.join(".bashrc"));
    std::os::unix::fs::symlink(&real, &link).unwrap();
    uninstall_alias(&link).unwrap();
    assert_eq!(std::fs::read(&real).unwrap(), untouched);
    install_alias("bash", &link).unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(std::fs::read(&real).unwrap().starts_with(untouched));
}

#[test]
fn the_shell_is_the_last_part_of_the_variable_and_bash_without_one() {
    let detected = |value| {
        let _env = crate::env::scoped(&[("SHELL", value)]);
        detect_shell()
    };
    assert_eq!(detected(Some("/usr/bin/zsh")), "zsh");
    assert_eq!(detected(Some("fish")), "fish");
    for none in [None, Some(""), Some("/bin/")] {
        assert_eq!(detected(none), "bash", "{none:?}");
    }
}
