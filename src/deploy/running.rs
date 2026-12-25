//! What the service starts and what it runs. A drop-in (`systemctl edit`) can replace the unit's `ExecStart`, and then
//! the proxy answers in good health whatever release the links select: neither the state of the service nor the answer
//! tells, so both are asked for (docs/differences.md).

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::signal::unix::{SignalKind, signal};

use super::launcher::{NODE_ENTRY, release_binary, run_script_path};
use super::layout::Layout;
use super::process::{is_below, join};
use crate::console_error;
use crate::safe_text::safe_line;

/// The unit's `ExecStart` as systemd has it, all drop-ins applied.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartCommand {
    pub path: String,
    /// The words with a blank between them.
    pub argv: String,
    pub drop_ins: Vec<String>,
}

impl StartCommand {
    /// From the values of `systemctl show`: `{ path=/a ; argv[]=/a b ; ignore_errors=no ; … }`. `None` when there is no
    /// `ExecStart` to speak of, as for a unit that is not installed.
    pub fn parse(exec_start: &str, drop_ins: &str) -> Option<Self> {
        let (_, rest) = exec_start.split_once("path=")?;
        let (path, rest) = rest.split_once(" ;")?;
        let (_, rest) = rest.split_once("argv[]=")?;
        let (argv, _) = rest.split_once(" ; ignore_errors=").unwrap_or((rest, ""));
        let drop_ins = drop_ins.split_whitespace().map(str::to_string).collect();
        Some(Self { path: path.into(), argv: argv.into(), drop_ins })
    }

    /// Whether this starts whatever release is selected: with the run script, the way the Node version writes it, or
    /// with the deployment's own command.
    pub fn starts_the_selected(&self, layout: &Layout, launcher: Option<&str>) -> bool {
        self.path == run_script_path(layout)
            || launcher == Some(&self.path)
            || self.argv.contains(&format!("{}/", layout.current))
    }

    /// The drop-ins that set an `ExecStart` of their own.
    pub fn overriding(&self) -> Vec<&str> {
        let sets_it = |path: &&str| {
            super::launcher::read_lossy(path).is_ok_and(|text| {
                text.lines().any(|line| {
                    line.trim_start().strip_prefix("ExecStart").is_some_and(|rest| rest.trim_start().starts_with('='))
                })
            })
        };
        self.drop_ins.iter().map(String::as_str).filter(sets_it).collect()
    }
}

/// A process as `/proc` shows it; what cannot be read is missing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Process {
    pub exe: Option<String>,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

/// What a process has to do with a release.
#[derive(Clone, Debug, PartialEq)]
pub enum Running {
    /// It runs the release, or was started through the link that selects it.
    Selected,
    /// Another program, in words.
    Other(String),
    /// Nothing of it can be read.
    Unreadable,
}

impl Process {
    pub fn read(pid: i64) -> Self {
        let link = |name: &str| {
            std::fs::read_link(format!("/proc/{pid}/{name}")).ok().map(|path| path.to_string_lossy().into_owned())
        };
        let argv = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let argv = argv.strip_suffix(b"\0").unwrap_or(&argv).split(|b| *b == 0);
        let argv =
            argv.map(|word| String::from_utf8_lossy(word).into_owned()).filter(|word| !word.is_empty()).collect();
        Self { exe: link("exe"), argv, cwd: link("cwd") }
    }

    /// Whether this runs `release`. A binary is known by the file of the process. Node, or the interpreter of a script,
    /// is another file: there the words name the entry point, mostly through the link `current`, and the directory the
    /// unit starts it in, which `/proc` shows with the link resolved, tells which release that was.
    pub fn runs(&self, layout: &Layout, release: &str) -> Running {
        let real = |path: &str| {
            std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |path| path.to_string_lossy().into_owned())
        };
        if self.exe.as_deref() == Some(&real(&release_binary(release))) {
            return Running::Selected;
        }
        // The words are missing for a moment while a program replaces itself by another, too.
        if self.argv.is_empty() {
            return Running::Unreadable;
        }
        let entries = [release_binary, |release: &str| join(release, NODE_ENTRY)];
        let names = |release: &str| {
            // `/bin/sh -e script`, `node --flag script`: the entry is among the first words.
            self.argv.iter().take(4).any(|word| entries.iter().any(|entry| *word == entry(release)))
        };
        let elsewhere =
            self.cwd.as_deref().is_some_and(|cwd| cwd != real(release) && is_below(&real(&layout.releases), cwd));
        if names(release) || (names(&layout.current) && !elsewhere) {
            return Running::Selected;
        }
        Running::Other(self.describe())
    }

    fn describe(&self) -> String {
        let words = self.argv.join(" ");
        match &self.exe {
            // The first word is whatever the program was given as its name.
            Some(exe) if self.argv.first() != Some(exe) => safe_line(&format!("{exe} ({words})"), 300),
            _ => safe_line(&words, 300),
        }
    }
}

/// Whether children are kept out of the process group that a terminal signals.
static SHIELDED: AtomicBool = AtomicBool::new(false);

pub(super) fn children_are_shielded() -> bool {
    SHIELDED.load(Ordering::Relaxed)
}

/// Held between the change of the links and the end of the deploy or its rollback. The end of the operator's session,
/// Ctrl-C or a SIGTERM would leave an unchecked release selected; they wait instead, for a few minutes at most.
pub(super) struct Uninterrupted(Vec<tokio::task::JoinHandle<()>>);

impl Uninterrupted {
    pub fn begin() -> Self {
        SHIELDED.store(true, Ordering::Relaxed);
        // tokio's handler takes the signal from here on; the task only speaks.
        let listen = |(kind, is_hangup): (SignalKind, bool)| {
            let mut signals = signal(kind).ok()?;
            Some(tokio::task::spawn_local(async move {
                while signals.recv().await.is_some() {
                    if !is_hangup {
                        console_error!(
                            "teamclaude deploy: the releases are being switched; this ends by itself, with a rollback if the new one is not healthy"
                        );
                    }
                }
            }))
        };
        let kinds = [(SignalKind::hangup(), true), (SignalKind::interrupt(), false), (SignalKind::terminate(), false)];
        Self(kinds.into_iter().filter_map(listen).collect())
    }
}

impl Drop for Uninterrupted {
    fn drop(&mut self) {
        SHIELDED.store(false, Ordering::Relaxed);
        self.0.iter().for_each(tokio::task::JoinHandle::abort);
    }
}
