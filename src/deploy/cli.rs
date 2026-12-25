//! `teamrouter deploy` (`src/deploy/cli.js`).

use std::io::{BufRead, IsTerminal, Write};

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::layout::{LayoutOptions, resolve_deploy_layout};
use super::manager::{Dependencies, DeployManager, create_deploy_manager};
use crate::brand::command_name;
use crate::error::{Error, Result};
use crate::js;

const HELP: &str = "teamrouter deploy install <git-url> [--ref master] [--switch-remote]
teamrouter deploy ref <branch|tag|commit>
teamrouter deploy rollback
teamrouter deploy restart
teamrouter deploy logs [--lines 100] [--no-follow]
teamrouter deploy status [--json]
teamrouter deploy uninstall [--yes] [--restore-npm|--no-restore-npm]
teamrouter deploy help
";

#[derive(Clone, Debug, PartialEq)]
pub enum DeployCommand {
    Help,
    Install { remote_url: String, git_ref: String, switch_remote: bool },
    Ref { git_ref: String },
    Rollback,
    Restart,
    Logs { lines: f64, follow: bool },
    Status { json: bool },
    Uninstall { yes: bool, restore_npm: Option<bool> },
}

impl DeployCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::Install { .. } => "install",
            Self::Ref { .. } => "ref",
            Self::Rollback => "rollback",
            Self::Restart => "restart",
            Self::Logs { .. } => "logs",
            Self::Status { .. } => "status",
            Self::Uninstall { .. } => "uninstall",
        }
    }
}

fn usage_error(message: impl Into<String>) -> Error {
    let mut error = Error::new(message);
    error.exit_code = Some(64);
    error
}

struct Flag {
    found: bool,
    argv: Vec<String>,
    selected: Option<String>,
}

fn take_unique_flag(argv: Vec<String>, flag: &str, value: bool) -> Result<Flag> {
    let indices: Vec<usize> = argv.iter().enumerate().filter(|(_, a)| *a == flag).map(|(i, _)| i).collect();
    if indices.len() > 1 {
        return Err(usage_error(format!("Duplicate option: {flag}")));
    }
    let Some(&index) = indices.first() else { return Ok(Flag { found: false, argv, selected: None }) };
    let selected = if value {
        let selected = argv.get(index + 1).filter(|v| !v.is_empty() && !v.starts_with("--"));
        Some(selected.cloned().ok_or_else(|| usage_error(format!("{flag} requires a value")))?)
    } else {
        None
    };
    let skip = usize::from(value) + 1;
    let argv = argv.into_iter().enumerate().filter(|(i, _)| *i < index || *i >= index + skip).map(|(_, a)| a).collect();
    Ok(Flag { found: true, argv, selected })
}

pub fn parse_deploy_args(argv: &[String]) -> Result<DeployCommand> {
    let command = argv.first().map_or("help", String::as_str);
    let rest: Vec<String> = argv.iter().skip(1).cloned().collect();
    let no_extra = |parsed: DeployCommand, rest: &[String]| {
        if rest.is_empty() {
            Ok(parsed)
        } else {
            Err(usage_error(format!("Unexpected arguments for deploy {command}: {}", rest.join(" "))))
        }
    };
    match command {
        "help" => no_extra(DeployCommand::Help, &rest),
        "install" => {
            let switch = take_unique_flag(rest, "--switch-remote", false)?;
            let git_ref = take_unique_flag(switch.argv, "--ref", true)?;
            match git_ref.argv.as_slice() {
                [remote_url] if !remote_url.starts_with("--") => Ok(DeployCommand::Install {
                    remote_url: remote_url.clone(),
                    git_ref: git_ref.selected.unwrap_or_else(|| "master".into()),
                    switch_remote: switch.found,
                }),
                _ => Err(usage_error("deploy install requires exactly one <git-url>")),
            }
        }
        "ref" => match rest.as_slice() {
            [git_ref] if !git_ref.starts_with("--") => Ok(DeployCommand::Ref { git_ref: git_ref.clone() }),
            _ => Err(usage_error("deploy ref requires one branch, tag, or commit")),
        },
        "rollback" => no_extra(DeployCommand::Rollback, &rest),
        "restart" => no_extra(DeployCommand::Restart, &rest),
        "logs" => {
            let no_follow = take_unique_flag(rest, "--no-follow", false)?;
            let flag = take_unique_flag(no_follow.argv, "--lines", true)?;
            if let Some(unknown) = flag.argv.first() {
                return Err(usage_error(format!("Unknown deploy logs option: {unknown}")));
            }
            let lines = flag.selected.map_or(100.0, |s| js::number_of(&json!(s)));
            if !js::is_integer(lines) || !(1.0..=100_000.0).contains(&lines) {
                return Err(usage_error("--lines must be an integer from 1 to 100000"));
            }
            Ok(DeployCommand::Logs { lines, follow: !no_follow.found })
        }
        "status" => {
            let flag = take_unique_flag(rest, "--json", false)?;
            if let Some(unknown) = flag.argv.first() {
                return Err(usage_error(format!("Unknown deploy status option: {unknown}")));
            }
            Ok(DeployCommand::Status { json: flag.found })
        }
        "uninstall" => {
            let yes = take_unique_flag(rest, "--yes", false)?;
            let restore = take_unique_flag(yes.argv, "--restore-npm", false)?;
            let no_restore = take_unique_flag(restore.argv, "--no-restore-npm", false)?;
            if restore.found && no_restore.found {
                return Err(usage_error("--restore-npm and --no-restore-npm cannot be used together"));
            }
            if let Some(unknown) = no_restore.argv.first() {
                return Err(usage_error(format!("Unknown deploy uninstall option: {unknown}")));
            }
            let restore_npm = if restore.found {
                Some(true)
            } else if no_restore.found {
                Some(false)
            } else {
                None
            };
            Ok(DeployCommand::Uninstall { yes: yes.found, restore_npm })
        }
        _ => Err(usage_error(format!("Unknown deploy command: {command}"))),
    }
}

pub fn show_deploy_help(out: &mut dyn Write) {
    let _ = out.write_all(as_called(HELP).as_bytes());
}

/// `text` with the name this program was called by in its commands: a deployment puts it on the server as `teamclaude`.
fn as_called(text: &str) -> String {
    text.replace("teamrouter deploy", &format!("{} deploy", command_name()))
}

/// Ask until the answer is yes or no; `None` when the input ends first.
pub fn prompt_yes_no(
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    question: &str,
    default_value: bool,
) -> Result<Option<bool>> {
    loop {
        let _ = write!(output, "{question} ").and_then(|()| output.flush());
        let mut line = Vec::new();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        let answer = js::trim(&String::from_utf8_lossy(&line)).to_lowercase();
        match answer.as_str() {
            "" => return Ok(Some(default_value)),
            "y" | "yes" => return Ok(Some(true)),
            "n" | "no" => return Ok(Some(false)),
            _ => {
                let _ = output.write_all(b"Please answer yes or no.\n");
            }
        }
    }
}

/// The operations the command line reaches, so that a test can stand in for them.
pub trait Deployment {
    fn install<'a>(
        &'a self,
        remote_url: &'a str,
        git_ref: &'a str,
        switch_remote: bool,
    ) -> LocalBoxFuture<'a, Result<Value>>;
    fn deploy_ref<'a>(&'a self, git_ref: &'a str) -> LocalBoxFuture<'a, Result<Value>>;
    fn rollback(&self) -> LocalBoxFuture<'_, Result<Value>>;
    fn restart(&self) -> LocalBoxFuture<'_, Result<Value>>;
    fn logs(&self, lines: f64, follow: bool) -> LocalBoxFuture<'_, Result<Value>>;
    fn status(&self) -> LocalBoxFuture<'_, Result<Value>>;
    fn uninstall(&self, restore_npm: bool) -> LocalBoxFuture<'_, Result<Value>>;
}

impl Deployment for DeployManager {
    fn install<'a>(
        &'a self,
        remote_url: &'a str,
        git_ref: &'a str,
        switch_remote: bool,
    ) -> LocalBoxFuture<'a, Result<Value>> {
        Box::pin(self.install_from(remote_url, git_ref, switch_remote))
    }

    fn deploy_ref<'a>(&'a self, git_ref: &'a str) -> LocalBoxFuture<'a, Result<Value>> {
        Box::pin(DeployManager::deploy_ref(self, git_ref))
    }

    fn rollback(&self) -> LocalBoxFuture<'_, Result<Value>> {
        Box::pin(DeployManager::rollback(self))
    }

    fn restart(&self) -> LocalBoxFuture<'_, Result<Value>> {
        Box::pin(DeployManager::restart(self))
    }

    fn logs(&self, lines: f64, follow: bool) -> LocalBoxFuture<'_, Result<Value>> {
        Box::pin(DeployManager::logs(self, lines, follow))
    }

    fn status(&self) -> LocalBoxFuture<'_, Result<Value>> {
        Box::pin(DeployManager::status(self))
    }

    fn uninstall(&self, restore_npm: bool) -> LocalBoxFuture<'_, Result<Value>> {
        Box::pin(DeployManager::uninstall(self, Some(restore_npm)))
    }
}

pub fn default_manager() -> Result<Box<dyn Deployment>> {
    let layout = resolve_deploy_layout(LayoutOptions::default())?;
    Ok(Box::new(create_deploy_manager(Dependencies { shield: true, ..Dependencies::new(layout) })))
}

/// The streams of the command.
pub struct DeployIo<'a> {
    pub input: &'a mut dyn BufRead,
    pub input_is_tty: bool,
    /// Questions and failures: stderr.
    pub output: &'a mut dyn Write,
    pub stdout: &'a mut dyn Write,
}

/// A value as a template literal prints it.
fn text(value: &Value) -> String {
    js::string_of(value)
}

fn print_human_status(status: &Value, out: &mut dyn Write) {
    if status["installed"] == json!(false) {
        let _ = write!(
            out,
            "Status:       not installed\nPlatform:     {}\nRoot:         {}\n",
            text(&status["platform"]),
            text(&status["root"])
        );
        return;
    }
    let service = &status["service"];
    let fallback = if js::truthy(&service["running"]) { "running" } else { "stopped" };
    let service_text = Some(&service["detail"]).filter(|d| js::truthy(d)).map_or_else(|| fallback.into(), text);
    let release = |release: &Value| {
        if js::truthy(release) {
            format!("{}  {}", text(&release["commit"]), text(&release["path"]))
        } else {
            "-".into()
        }
    };
    let cleanup = if js::truthy(&status["npmCleanupPending"]) { "pending" } else { "complete" };
    let mut lines = vec![
        format!("Platform:     {}", text(&status["platform"])),
        format!("Root:         {}", text(&status["root"])),
        format!("Remote:       {}", text(&status["remoteUrl"])),
        format!("Requested:    {}", text(&status["requestedRef"])),
        format!("Current:      {}", release(&status["current"])),
        format!("Previous:     {}", release(&status["previous"])),
        format!("Service:      {service_text}"),
        format!("Node:         {}", text(&status["nodePath"])),
        format!("Launcher:     {}", text(&status["launcherPath"])),
        format!("Config:       {}", text(&status["configPath"])),
        format!("npm cleanup:  {cleanup}"),
    ];
    let mut remarks = Vec::new();
    if js::truthy(&service["otherProgram"]) {
        remarks.push(format!("NOT the current release; it runs {}", text(&service["otherProgram"])));
    }
    if js::truthy(&service["startsOther"]) {
        let by: Vec<String> = service["startsOtherBy"].as_array().into_iter().flatten().map(text).collect();
        let by = if by.is_empty() { String::new() } else { format!(", set by {}", by.join(", ")) };
        remarks.push(format!("a restart starts {}{by}", text(&service["startsOther"])));
    }
    // After the line of the service.
    lines.splice(7..7, remarks.into_iter().map(|remark| format!("              {remark}")));
    let _ = writeln!(out, "{}", lines.join("\n"));
}

fn print_deployment_result(result: &Value, out: &mut dyn Write) {
    for (label, key) in [("Commit: ", "commit"), ("Release: ", "releasePath"), ("", "warning")] {
        if js::truthy(&result[key]) {
            let _ = writeln!(out, "{label}{}", text(&result[key]));
        }
    }
}

fn exit_code(result: &Value) -> i32 {
    i32::from(!js::truthy(&result["ok"]))
}

/// The answer to the two uninstall questions: an exit code, or whether to restore npm.
fn resolve_uninstall(
    yes: bool,
    restore_npm: Option<bool>,
    io: &mut DeployIo,
) -> Result<std::result::Result<bool, i32>> {
    if !io.input_is_tty && (!yes || restore_npm.is_none()) {
        let usage = "Non-interactive uninstall requires one of:\n  teamrouter deploy uninstall --yes --restore-npm\n  \
                     teamrouter deploy uninstall --yes --no-restore-npm\n";
        let _ = io.output.write_all(as_called(usage).as_bytes());
        return Ok(Err(64));
    }
    if !yes {
        let question = "Remove the Git deployment, service, releases, and launcher? [y/N]";
        if prompt_yes_no(io.input, io.output, question, false)? != Some(true) {
            return Ok(Err(0));
        }
    }
    let restore = match restore_npm {
        Some(restore) => restore,
        None => {
            let question = "Restore @karpeleslab/teamclaude as a global npm package? [Y/n]";
            match prompt_yes_no(io.input, io.output, question, true)? {
                Some(restore) => restore,
                None => return Ok(Err(0)),
            }
        }
    };
    if !restore {
        let _ = io.output.write_all(b"The teamclaude command will be removed with the Git deployment.\n");
    }
    Ok(Ok(restore))
}

async fn dispatch(
    manager: &dyn Deployment,
    parsed: &DeployCommand,
    restore: bool,
    io: &mut DeployIo<'_>,
) -> Result<i32> {
    match parsed {
        DeployCommand::Help => Ok(0),
        DeployCommand::Install { remote_url, git_ref, switch_remote } => {
            let result = manager.install(remote_url, git_ref, *switch_remote).await?;
            let partial = js::truthy(&result["partial"]);
            print_deployment_result(&result, if partial { &mut *io.output } else { &mut *io.stdout });
            Ok(exit_code(&result))
        }
        DeployCommand::Ref { git_ref } => {
            let result = manager.deploy_ref(git_ref).await?;
            print_deployment_result(&result, io.stdout);
            Ok(exit_code(&result))
        }
        DeployCommand::Rollback => {
            let result = manager.rollback().await?;
            let _ =
                write!(io.stdout, "Current: {}\nPrevious: {}\n", text(&result["current"]), text(&result["previous"]));
            Ok(exit_code(&result))
        }
        DeployCommand::Restart => {
            let result = manager.restart().await?;
            if js::truthy(&result["ok"]) {
                let _ = io.stdout.write_all(b"TeamRouter restarted and is healthy.\n");
            }
            Ok(exit_code(&result))
        }
        DeployCommand::Logs { lines, follow } => {
            let result = manager.logs(*lines, *follow).await?;
            Ok(result["code"].as_i64().and_then(|c| i32::try_from(c).ok()).unwrap_or(1))
        }
        DeployCommand::Status { json } => {
            let status = manager.status().await?;
            if *json {
                let _ = writeln!(io.stdout, "{}", js::stringify_indent(&status, 2));
            } else {
                print_human_status(&status, io.stdout);
            }
            Ok(0)
        }
        DeployCommand::Uninstall { .. } => {
            let result = manager.uninstall(restore).await?;
            if js::truthy(&result["restoredNpm"]) {
                let _ = write!(
                    io.stdout,
                    "Restored: {}\nCommand: {}\n",
                    text(&result["packageSpec"]),
                    text(&result["commandPath"])
                );
            }
            if js::truthy(&result["restoredService"]) {
                let _ = io.stdout.write_all(b"The prior TeamRouter service was restored.\n");
            }
            let partial = js::truthy(&result["partial"]);
            if js::truthy(&result["warning"]) {
                let out = if partial { &mut *io.output } else { &mut *io.stdout };
                let _ = writeln!(out, "{}", text(&result["warning"]));
            }
            if partial {
                for path in result["remainingPaths"].as_array().into_iter().flatten() {
                    let _ = writeln!(io.output, "Remaining: {}", text(path));
                }
            }
            Ok(exit_code(&result))
        }
    }
}

pub async fn run_deploy_cli(
    argv: &[String],
    mut io: DeployIo<'_>,
    create_manager: impl FnOnce() -> Result<Box<dyn Deployment>>,
) -> i32 {
    let parsed = match parse_deploy_args(argv) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = writeln!(io.output, "{}", error.message);
            return error.exit_code.unwrap_or(64);
        }
    };
    if parsed == DeployCommand::Help {
        show_deploy_help(io.stdout);
        return 0;
    }
    let failed = |output: &mut dyn Write, error: &Error| {
        let text = format!("teamrouter deploy {} failed: {}", parsed.name(), error.message);
        let _ = writeln!(output, "{}", as_called(&text));
        1
    };
    let mut restore = false;
    if let DeployCommand::Uninstall { yes, restore_npm } = parsed {
        match resolve_uninstall(yes, restore_npm, &mut io) {
            Ok(Ok(decision)) => restore = decision,
            Ok(Err(code)) => return code,
            Err(error) => return failed(io.output, &error),
        }
    }
    let manager = match create_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(io.output, &error),
    };
    match dispatch(manager.as_ref(), &parsed, restore, &mut io).await {
        Ok(code) => code,
        Err(error) => failed(io.output, &error),
    }
}

/// `teamrouter deploy …` on the real terminal.
pub async fn deploy_command(argv: &[String]) -> i32 {
    let stdin = std::io::stdin();
    let input_is_tty = stdin.is_terminal();
    let mut input = stdin.lock();
    let mut output = std::io::stderr();
    let mut stdout = std::io::stdout();
    let io = DeployIo { input: &mut input, input_is_tty, output: &mut output, stdout: &mut stdout };
    let code = run_deploy_cli(argv, io, default_manager).await;
    let _ = stdout.flush();
    code
}
