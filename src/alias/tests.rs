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

/// `name` in `dir` as a command that starts this very program.
fn link_to_this_program(dir: &TempDir, name: &str) {
    std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), dir.join(name)).unwrap();
}

// js: alias.test.js:10
#[test]
fn alias_line_uses_the_right_syntax_per_shell() {
    assert_eq!(alias_line("bash", "teamrouter"), "alias claude='teamrouter run --'");
    assert_eq!(alias_line("zsh", "teamrouter"), "alias claude='teamrouter run --'");
    assert_eq!(alias_line("fish", "teamrouter"), "alias claude 'teamrouter run --'");
}

// js: alias.test.js:16
#[test]
fn alias_line_embeds_a_quoted_absolute_path_when_the_program_is_not_on_path() {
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
    let line = alias_line("bash", &program_ref_for(Some(&script)));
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
fn program_ref_escapes_what_the_shell_reads_inside_double_quotes() {
    let dir = TempDir::new();
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    assert_eq!(program_ref_for(Some("/opt/we$ird\"dir\\x/index.js")), "\"/opt/we\\$ird\\\"dir\\\\x/index.js\"");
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
fn program_ref_returns_the_bare_command_when_it_is_on_path() {
    let dir = TempDir::new();
    link_to_this_program(&dir, "teamrouter");
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    assert_eq!(program_ref(), "teamrouter");
}

// js: alias.test.js:99
#[test]
fn program_ref_falls_back_to_a_quoted_absolute_path_when_not_on_path() {
    let dir = TempDir::new();
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    let reference = program_ref();
    assert!(reference.starts_with('"') && reference.ends_with('"'));
    assert!(reference.contains('/'));
    assert_ne!(reference, "teamrouter");
}

// js: alias.test.js:114
#[test]
fn rc_path_for_shell_maps_shells_to_their_rc_files() {
    let _env = crate::env::scoped(&[("HOME", Some("/home/u")), ("XDG_CONFIG_HOME", None)]);
    assert_eq!(rc_path_for_shell("bash"), "/home/u/.bashrc");
    assert_eq!(rc_path_for_shell("zsh"), "/home/u/.zshrc");
    assert_eq!(rc_path_for_shell("sh"), "/home/u/.profile");
    assert_eq!(rc_path_for_shell("fish"), "/home/u/.config/fish/conf.d/teamrouter.fish");
}

// js: alias.test.js:131
#[test]
fn install_adds_the_alias_is_idempotent_and_uninstall_removes_it_cleanly() {
    let dir = TempDir::new();
    let rc = text(dir.write(".bashrc", "# existing user content\nexport FOO=1\n"));
    install_alias("bash", &rc).unwrap();
    let content = dir.read(".bashrc");
    assert!(content.lines().any(|l| l.starts_with("alias claude=") && l.contains("run --")));
    assert!(content.contains("# teamrouter alias"));
    assert!(content.contains("# existing user content"));

    install_alias("bash", &rc).unwrap();
    assert_eq!(dir.read(".bashrc").matches("alias claude=").count(), 1);

    uninstall_alias(&rc).unwrap();
    let content = dir.read(".bashrc");
    assert!(!content.contains("alias claude="));
    assert!(!content.contains("# teamrouter alias"));
    assert!(content.contains("export FOO=1"));
}

// js: alias.test.js:158
#[test]
fn uninstall_removes_our_block_even_if_the_embedded_path_differs() {
    let dir = TempDir::new();
    let block = "export FOO=1\n# teamrouter alias\nalias claude='\"/old/path/index.js\" run --'\n";
    let rc = text(dir.write(".bashrc", block));
    uninstall_alias(&rc).unwrap();
    let content = dir.read(".bashrc");
    assert!(!content.contains("alias claude="));
    assert!(!content.contains("# teamrouter alias"));
    assert!(content.contains("export FOO=1"));
}

// js: alias.test.js:175
#[test]
fn uninstall_of_a_dedicated_fish_drop_file_removes_the_file_when_empty() {
    let dir = TempDir::new();
    let rc = text(dir.join("teamrouter.fish"));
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

/// 0.1.0 and the sample mark their block `# teamclaude alias`.
#[test]
fn a_block_of_the_old_name_is_replaced_where_it_stands() {
    let dir = TempDir::new();
    link_to_this_program(&dir, "bin/teamrouter");
    let path = text(dir.join("bin"));
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    let old = "# teamclaude alias\nalias claude='teamclaude run --'\n";
    let rc = text(dir.write(".bashrc", format!("a=1\n{old}\nb=2 \n\n\n\nc=3\n{old}")));
    install_alias("bash", &rc).unwrap();
    let new = "# teamrouter alias\nalias claude='teamrouter run --'\n";
    assert_eq!(dir.read(".bashrc"), format!("a=1\n{new}\nb=2 \n\n\n\nc=3\n"));
    install_alias("bash", &rc).unwrap();
    assert_eq!(dir.read(".bashrc").matches("alias claude=").count(), 1);

    // And removed under either mark, both at once too.
    dir.write(".bashrc", format!("a=1\n{old}{new}"));
    uninstall_alias(&rc).unwrap();
    assert_eq!(dir.read(".bashrc").trim_end(), "a=1");
}

/// The block without a line break at its end, as the last of a file that an editor cut.
#[test]
fn an_old_block_at_the_very_end_is_replaced_too() {
    let dir = TempDir::new();
    let rc = text(dir.write(".zshrc", "# teamclaude alias\nalias claude='\"/opt/x\" run --'"));
    install_alias("zsh", &rc).unwrap();
    let content = dir.read(".zshrc");
    assert!(content.starts_with("# teamrouter alias\nalias claude=") && content.ends_with("run --'\n"), "{content}");
    assert!(!content.contains("/opt/x"), "{content}");
}

#[test]
fn fish_gets_a_file_of_the_new_name_and_loses_the_old_one() {
    let dir = TempDir::new();
    let (rc, old) = (text(dir.join("teamrouter.fish")), text(dir.join("teamclaude.fish")));
    let block = "# teamclaude alias\nalias claude 'teamclaude run --'\n";
    std::fs::write(&old, block).unwrap();
    install_alias("fish", &rc).unwrap();
    assert!(Path::new(&rc).exists() && !Path::new(&old).exists());
    // Somebody else's lines stay where they are.
    std::fs::write(&old, format!("set x 1\n{block}")).unwrap();
    uninstall_alias(&rc).unwrap();
    assert!(!Path::new(&rc).exists());
    assert_eq!(std::fs::read_to_string(&old).unwrap().trim_end(), "set x 1");
}

/// A copy that was updated in its place, and the launcher of a deployment, are called `teamclaude`.
#[test]
fn a_program_of_the_old_name_on_path_is_called_by_that_name() {
    let dir = TempDir::new();
    link_to_this_program(&dir, "teamclaude");
    let path = text(dir.path().to_path_buf());
    let _env = crate::env::scoped(&[("PATH", Some(&path))]);
    assert_eq!(program_ref(), "teamclaude");
    link_to_this_program(&dir, "teamrouter");
    assert_eq!(program_ref(), "teamrouter");
}

/// `teamrouter` run by its path, with an old `teamclaude` on PATH: the alias would start that.
#[test]
fn another_program_of_either_name_on_path_is_not_called() {
    let dir = TempDir::new();
    let program = text(dir.join("new/teamrouter"));
    dir.write("new/teamrouter", "");
    executable(&program, "#!/bin/sh\n");
    let quoted = format!("\"{}\"", std::fs::canonicalize(&program).unwrap().display());
    let (first, second) = (text(dir.join("first")), text(dir.join("second")));
    let _env = crate::env::scoped(&[("PATH", Some(&format!("{first}:{second}")))]);
    dir.write("first/teamclaude", "");
    executable(&text(dir.join("first/teamclaude")), "#!/bin/sh\n: 0.1.0\n");
    assert_eq!(program_ref_for(Some(&program)), quoted);
    // The first of a name is the one a shell takes.
    dir.write("first/teamrouter", "");
    executable(&text(dir.join("first/teamrouter")), "#!/bin/sh\n: the Node program\n");
    std::fs::create_dir(&second).unwrap();
    std::fs::hard_link(&program, dir.join("second/teamrouter")).unwrap();
    assert_eq!(program_ref_for(Some(&program)), quoted);
    // One that cannot be run is passed over, and a hard link is the same file.
    std::fs::set_permissions(dir.join("first/teamrouter"), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(program_ref_for(Some(&program)), "teamrouter");
}

/// The path of the program itself would lead past the wrapper, or to a release that a later deployment deletes.
#[test]
fn what_stands_in_front_of_the_program_is_called_by_its_name() {
    let dir = TempDir::new();
    let bin = text(dir.join("bin"));
    let _env = crate::env::scoped(&[("PATH", Some(&bin))]);
    for file in ["bin/teamrouter", "bin/.teamrouter-wrapped", "deploy/releases/r1/bin/teamclaude"] {
        dir.write(file, "");
        executable(&text(dir.join(file)), "#!/bin/sh\n");
    }
    assert_eq!(program_ref_for(Some(&text(dir.join("bin/.teamrouter-wrapped")))), "teamrouter");
    let release = text(std::fs::canonicalize(dir.path()).unwrap().join("deploy/releases/r1/bin/teamclaude"));
    let root = release.split_once("/releases/").unwrap().0.to_string();
    let current = |file: &str| format!("{root}/current/{file}");
    let launcher = crate::deploy::launcher::render_launcher(
        "/usr/bin/node",
        &current("src/index.js"),
        Some(&current("bin/teamclaude")),
    );
    dir.write("bin/teamclaude", "");
    executable(&text(dir.join("bin/teamclaude")), &launcher);
    assert_eq!(program_ref_for(Some(&release)), "teamclaude");
}
