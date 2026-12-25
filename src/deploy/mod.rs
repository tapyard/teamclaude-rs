//! Deployments from git with a launcher and rollback (`src/deploy/`).
//!
//! A release is a git worktree below `releases/`. The sample starts it with Node; here a release holds either a
//! Node source tree (`src/index.js`) or a prebuilt binary (`bin/teamclaude`), and both the unit and the
//! `teamclaude` command start whichever `current` has, so that a layout made by the Node version can be taken over
//! and rolled back (docs/differences.md).

pub mod cli;
pub mod git_releases;
pub mod launcher;
pub mod layout;
pub mod manager;
pub mod process;
pub mod running;
pub mod service;

#[cfg(test)]
mod cli_tests;
#[cfg(test)]
mod git_releases_tests;
#[cfg(test)]
mod launcher_tests;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod manager_tests;
#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod running_tests;
#[cfg(test)]
mod service_tests;
#[cfg(test)]
mod uninstall_tests;
