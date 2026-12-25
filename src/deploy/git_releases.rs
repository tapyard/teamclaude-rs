//! Releases from a git repository (`src/deploy/git-releases.js`).

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::rc::Rc;

use super::layout::Layout;
use super::process::{Run, RunOptions, RunResult, args, basename, default_runner, dirname, is_below, join};
use crate::error::{Error, Result};

const COMMAND_TIMEOUT_MS: f64 = 120_000.0;

fn command_error(command: &str, argv: &[String], result: &RunResult) -> Error {
    let detail = [result.stderr.trim(), result.stdout.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map_or_else(|| format!("exit {}", result.code), str::to_string);
    Error::new(format!("{command} {} failed ({}): {detail}", argv.join(" "), result.code))
}

pub fn validate_remote_url(remote_url: &str) -> Result<()> {
    if remote_url.is_empty() || remote_url.contains(['\0', '\r', '\n']) {
        return Err(Error::new("Invalid Git remote URL"));
    }
    if is_scp_like(remote_url) {
        return Ok(());
    }
    let Ok(parsed) = url::Url::parse(remote_url) else {
        return Err(Error::new(format!("Invalid Git remote URL: {remote_url}")));
    };
    if !matches!(parsed.scheme(), "https" | "ssh" | "git" | "file") {
        return Err(Error::new(format!("Unsupported Git remote URL protocol: {}:", parsed.scheme())));
    }
    if parsed.scheme() == "https" && (!parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty()))
    {
        return Err(Error::new("Git remote URL must not contain credentials"));
    }
    Ok(())
}

pub const SWITCH_REMOTE_HINT: &str = "To move this deployment to another repository and keep its releases, repeat the \
                                     command with --switch-remote";

/// What `deploy install` was given, as a URL: the absolute path of a local repository becomes its `file://` URL, the
/// one form git, this program and the Node version all read. A bundle is refused with the way to use it: git fetches
/// from one only by its path, and a deployment goes on fetching from its remote.
pub fn local_source(source: &str) -> Result<String> {
    let path = match url::Url::parse(source) {
        Ok(url) if url.scheme() == "file" => url.to_file_path().ok(),
        Ok(_) => None,
        Err(_) => source.starts_with('/').then(|| source.into()),
    };
    let Some(path) = path else { return Ok(source.to_string()) };
    if path.is_file() {
        let shown = path.display();
        return Err(Error::new(format!(
            "{shown} is a file, not a Git repository. For a bundle, make a repository of it and install from that:\n  \
             git clone --mirror {shown} /srv/teamclaude.git\n  teamrouter deploy install /srv/teamclaude.git --ref <ref>"
        )));
    }
    if !source.starts_with('/') {
        return Ok(source.to_string());
    }
    if !path.is_dir() {
        return Err(Error::new(format!("No such local Git repository: {source}")));
    }
    url::Url::from_file_path(&path)
        .map(Into::into)
        .map_err(|()| Error::new(format!("Invalid Git remote URL: {source}")))
}

/// `user@host:path`.
fn is_scp_like(url: &str) -> bool {
    let Some((user, rest)) = url.split_once('@') else { return false };
    let Some((host, path)) = rest.split_once(':') else { return false };
    let plain = |s: &str, forbidden: char| !s.is_empty() && !s.contains(forbidden) && !s.contains(char::is_whitespace);
    plain(user, '/') && plain(host, ':') && !path.is_empty()
}

fn is_hex_commit(s: &str, min: usize) -> bool {
    (min..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn validate_requested_ref(git_ref: &str) -> Result<()> {
    if git_ref.is_empty() {
        return Err(Error::new("A Git ref is required"));
    }
    if git_ref.starts_with('-') {
        return Err(Error::new("Git refs must not start with -"));
    }
    let invalid = || Error::new(format!("Invalid ref: {git_ref}"));
    if git_ref.contains(['\0', '\r', '\n', '\\']) || git_ref.contains("..") || git_ref.contains("@{") {
        return Err(invalid());
    }
    if is_hex_commit(git_ref, 7) {
        return Ok(());
    }
    let argv = args(&["check-ref-format", &format!("refs/teamclaude/{git_ref}")]);
    let checked = super::process::spawn_sync("git", &argv, &RunOptions::default(), 5_000.0);
    if checked.code != 0 {
        return Err(invalid());
    }
    Ok(())
}

/// `20260827T103003Z`.
pub(super) fn timestamp(ms: f64) -> String {
    let iso = crate::js::date::iso_string(ms);
    let whole = iso.split_once('.').map_or(iso.as_str(), |(head, _)| head);
    format!("{}Z", whole.replace(['-', ':'], ""))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub current: Option<String>,
    pub previous: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub path: String,
    pub commit: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Repository {
    pub cloned: bool,
    pub remote_url: String,
}

/// The remote of a repository before `switch_remote`; its refs are kept under `REPLACED_REFS` until `drop_staged`.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteBefore {
    pub remote_url: String,
}

/// Where the refs of another repository are kept until it becomes the remote, and those it replaces until that is
/// final.
const STAGED_REFS: &str = "refs/teamclaude-staged";
const REPLACED_REFS: &str = "refs/teamclaude-replaced";

/// What the manager needs from a release store.
pub trait ReleaseStore {
    /// The configured remote; `None` without a repository.
    fn remote_url(&self) -> Result<Option<String>>;
    /// Fetch the branches and tags of another repository beside the ones in use.
    fn stage_remote(&self, remote_url: &str) -> Result<()>;
    fn resolve_staged_ref(&self, git_ref: &str) -> Result<String>;
    /// Make the staged repository the remote; undone before a failure is returned.
    fn switch_remote(&self, remote_url: &str) -> Result<RemoteBefore>;
    fn restore_remote(&self, before: &RemoteBefore) -> Result<()>;
    fn drop_staged(&self) -> Result<()>;
    fn ensure_repository(&self, remote_url: &str) -> Result<Repository>;
    fn fetch(&self) -> Result<()>;
    fn resolve_ref(&self, git_ref: &str) -> Result<String>;
    fn create_candidate(&self, commit: &str) -> Result<Release>;
    fn read_selection(&self) -> Result<Selection>;
    fn activate(&self, candidate_path: &str) -> Result<Selection>;
    fn swap_for_rollback(&self) -> Result<Selection>;
    fn restore_selection(&self, selection: &Selection) -> Result<()>;
    fn describe_release(&self, path: &str) -> Result<Release>;
}

pub type Rename = Rc<dyn Fn(&str, &str) -> io::Result<()>>;

pub struct GitReleaseStore {
    pub layout: Layout,
    pub run: Run,
    pub rename: Rename,
    pub now: Rc<dyn Fn() -> f64>,
}

impl GitReleaseStore {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            run: default_runner(COMMAND_TIMEOUT_MS),
            rename: Rc::new(|from, to| std::fs::rename(from, to)),
            now: Rc::new(crate::clock::now_ms),
        }
    }

    fn git(&self, argv: &[&str]) -> Result<(Vec<String>, RunResult)> {
        let argv = args(argv);
        // A clone or fetch may take longer than the manager's runner waits by default.
        let result = (self.run)("git", &argv, &RunOptions::timeout(COMMAND_TIMEOUT_MS))?;
        Ok((argv, result))
    }

    fn run_git(&self, argv: &[&str]) -> Result<String> {
        let (argv, result) = self.git(argv)?;
        if result.code != 0 {
            return Err(command_error("git", &argv, &result));
        }
        Ok(result.stdout.trim().to_string())
    }

    fn try_git(&self, argv: &[&str]) -> Result<Option<String>> {
        let (_, result) = self.git(argv)?;
        Ok((result.code == 0).then(|| result.stdout.trim().to_string()))
    }

    /// The configured remote of an existing repository.
    fn configured_remote(&self) -> Result<String> {
        let repo = &self.layout.repo;
        if self.try_git(&["-C", repo, "rev-parse", "--is-inside-work-tree"])?.as_deref() != Some("true") {
            return Err(Error::new(format!("{repo} is not a Git working tree")));
        }
        self.run_git(&["-C", repo, "remote", "get-url", "origin"])
    }

    /// Make the branches and tags below `to` exactly those below `from`. A fetch from the repository itself does it in
    /// one command and without the network; a tag that stands for another commit is replaced.
    fn mirror_refs(&self, from: (&str, &str), to: (&str, &str)) -> Result<()> {
        let heads = format!("+{}/*:{}/*", from.0, to.0);
        let tags = format!("+{}/*:{}/*", from.1, to.1);
        self.run_git(&["-C", &self.layout.repo, "fetch", "--prune", "--no-tags", ".", &heads, &tags]).map(drop)
    }

    fn resolve_among(&self, git_ref: &str, heads: &str, tags: &str) -> Result<String> {
        validate_requested_ref(git_ref)?;
        let mut candidates = vec![format!("{heads}/{git_ref}"), format!("{tags}/{git_ref}")];
        if is_hex_commit(git_ref, 7) {
            candidates.push(git_ref.to_string());
        }
        for candidate in candidates {
            let spec = format!("{candidate}^{{commit}}");
            let commit = self.try_git(&["-C", &self.layout.repo, "rev-parse", "--verify", "--quiet", &spec])?;
            if let Some(commit) = commit.filter(|c| is_hex_commit(c, 40)) {
                return Ok(commit);
            }
        }
        Err(Error::new(format!("Cannot resolve Git ref to a commit: {git_ref}")))
    }

    fn exists(path: &str) -> Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(Error::fs("lstat", path, &err)),
        }
    }

    fn mkdir(path: &str) -> Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(path)
            .map_err(|err| Error::fs("mkdir", path, &err))
    }

    /// The real path of a release, which must be a direct child of `releases`.
    fn safe_release(&self, path: &str, label: &str) -> Result<String> {
        let target = std::fs::canonicalize(path).map_err(|err| {
            Error::new(format!("{label} is dangling or cannot resolve: {path}"))
                .with_cause(Error::fs("realpath", path, &err))
        })?;
        let releases = &self.layout.releases;
        let releases = std::fs::canonicalize(releases).map_err(|err| {
            Error::new(format!("Releases directory cannot resolve: {releases}"))
                .with_cause(Error::fs("realpath", releases, &err))
        })?;
        let target = target.to_string_lossy().into_owned();
        let releases = releases.to_string_lossy().into_owned();
        if !is_below(&releases, &target) || dirname(&target) != releases {
            return Err(Error::new(format!("{label} resolves outside the releases directory: {target}")));
        }
        if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
            return Err(Error::new(format!("{label} is not a release directory: {target}")));
        }
        Ok(target)
    }

    fn read_link(&self, link: &str, label: &str) -> Result<Option<String>> {
        let stat = match std::fs::symlink_metadata(link) {
            Ok(stat) => stat,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(Error::fs("lstat", link, &err)),
        };
        if !stat.is_symlink() {
            return Err(Error::new(format!("{label} must be a symbolic link")));
        }
        self.safe_release(link, label).map(Some)
    }

    fn atomic_link(&self, link: &str, target: &str) -> Result<()> {
        let safe_target = self.safe_release(target, &basename(link))?;
        let temporary = format!("{link}.next-{}-{}", std::process::id(), crate::crypto::random_uuid());
        let made = std::os::unix::fs::symlink(&safe_target, &temporary)
            .map_err(|err| Error::fs("symlink", &temporary, &err))
            .and_then(|()| (self.rename)(&temporary, link).map_err(|err| rename_error(&temporary, &err)));
        if made.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        made
    }

    fn restore_link(&self, link: &str, target: Option<&str>) -> Result<()> {
        match target {
            Some(target) => self.atomic_link(link, target),
            None => match std::fs::remove_file(link) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(Error::fs("unlink", link, &err)),
                _ => Ok(()),
            },
        }
    }
}

fn rename_error(path: &str, err: &io::Error) -> Error {
    match err.raw_os_error() {
        Some(_) => Error::fs("rename", path, err),
        None => Error::new(err.to_string()),
    }
}

/// The branches and tags of the remote, where git keeps them.
const REMOTE_REFS: (&str, &str) = ("refs/remotes/origin", "refs/tags");

fn below(root: &str) -> (String, String) {
    (format!("{root}/heads"), format!("{root}/tags"))
}

impl ReleaseStore for GitReleaseStore {
    fn remote_url(&self) -> Result<Option<String>> {
        if !Self::exists(&self.layout.repo)? {
            return Ok(None);
        }
        self.configured_remote().map(Some)
    }

    fn stage_remote(&self, remote_url: &str) -> Result<()> {
        validate_remote_url(remote_url)?;
        self.drop_staged()?;
        let (heads, tags) = below(STAGED_REFS);
        let (heads, tags) = (format!("+refs/heads/*:{heads}/*"), format!("+refs/tags/*:{tags}/*"));
        let repo = &self.layout.repo;
        self.run_git(&["-C", repo, "fetch", "--no-tags", "--", remote_url, &heads, &tags]).map(drop)
    }

    fn resolve_staged_ref(&self, git_ref: &str) -> Result<String> {
        let (heads, tags) = below(STAGED_REFS);
        self.resolve_among(git_ref, &heads, &tags)
    }

    fn switch_remote(&self, remote_url: &str) -> Result<RemoteBefore> {
        validate_remote_url(remote_url)?;
        let before = RemoteBefore { remote_url: self.configured_remote()? };
        let (heads, tags) = below(REPLACED_REFS);
        self.mirror_refs(REMOTE_REFS, (&heads, &tags))?;
        let (heads, tags) = below(STAGED_REFS);
        let switched = self
            .mirror_refs((&heads, &tags), REMOTE_REFS)
            .and_then(|()| self.run_git(&["-C", &self.layout.repo, "remote", "set-url", "origin", remote_url]));
        if let Err(error) = switched {
            let _ = self.restore_remote(&before);
            return Err(error);
        }
        Ok(before)
    }

    fn restore_remote(&self, before: &RemoteBefore) -> Result<()> {
        // The address first: with it the refs are right again after the next fetch at the latest.
        self.run_git(&["-C", &self.layout.repo, "remote", "set-url", "origin", &before.remote_url])?;
        let (heads, tags) = below(REPLACED_REFS);
        self.mirror_refs((&heads, &tags), REMOTE_REFS)
    }

    fn drop_staged(&self) -> Result<()> {
        // An empty source and `--prune`: every ref below the two roots goes.
        let nothing = "refs/teamclaude-none/*";
        let (staged, replaced) = (format!("+{nothing}:{STAGED_REFS}/*"), format!("+{nothing}:{REPLACED_REFS}/*"));
        self.run_git(&["-C", &self.layout.repo, "fetch", "--prune", "--no-tags", ".", &staged, &replaced]).map(drop)
    }

    fn ensure_repository(&self, remote_url: &str) -> Result<Repository> {
        validate_remote_url(remote_url)?;
        let repo = &self.layout.repo;
        if !Self::exists(repo)? {
            Self::mkdir(&dirname(repo))?;
            self.run_git(&["clone", "--origin", "origin", "--", remote_url, repo])?;
            return Ok(Repository { cloned: true, remote_url: remote_url.to_string() });
        }
        let configured = self.configured_remote()?;
        if configured != remote_url {
            return Err(Error::new(format!(
                "Deployment repository uses a different remote: {configured}. {SWITCH_REMOTE_HINT}"
            )));
        }
        Ok(Repository { cloned: false, remote_url: configured })
    }

    fn fetch(&self) -> Result<()> {
        // Forced: git refuses a tag that moved in the remote, and would then refuse every later fetch.
        self.run_git(&["-C", &self.layout.repo, "fetch", "--force", "--prune", "--tags", "origin"]).map(drop)
    }

    fn resolve_ref(&self, git_ref: &str) -> Result<String> {
        self.resolve_among(git_ref, REMOTE_REFS.0, REMOTE_REFS.1)
    }

    fn create_candidate(&self, commit: &str) -> Result<Release> {
        if !is_hex_commit(commit, 40) {
            return Err(Error::new(format!("Invalid commit: {commit}")));
        }
        let repo = &self.layout.repo;
        let spec = format!("{commit}^{{commit}}");
        let verified = self
            .try_git(&["-C", repo, "rev-parse", "--verify", "--quiet", &spec])?
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Error::new(format!("Commit is not available in the deployment repository: {commit}")))?;
        Self::mkdir(&self.layout.releases)?;
        let short: String = verified.chars().take(12).collect();
        let base = format!("{}-{short}", timestamp((self.now)()));
        let mut path = join(&self.layout.releases, &base);
        let mut suffix = 1;
        while Self::exists(&path)? {
            path = join(&self.layout.releases, &format!("{base}-{suffix}"));
            suffix += 1;
        }
        self.run_git(&["-C", repo, "worktree", "add", "--detach", &path, &verified])?;
        Ok(Release { path, commit: verified })
    }

    fn read_selection(&self) -> Result<Selection> {
        Ok(Selection {
            current: self.read_link(&self.layout.current, "current")?,
            previous: self.read_link(&self.layout.previous, "previous")?,
        })
    }

    fn activate(&self, candidate_path: &str) -> Result<Selection> {
        let candidate = self.safe_release(candidate_path, "candidate")?;
        let original = self.read_selection()?;
        let (current, previous) = (&self.layout.current, &self.layout.previous);
        let switched = original
            .current
            .as_deref()
            .map_or(Ok(()), |was| self.atomic_link(previous, was))
            .and_then(|()| self.atomic_link(current, &candidate));
        if let Err(err) = switched {
            let _ = self.restore_link(previous, original.previous.as_deref());
            let _ = self.restore_link(current, original.current.as_deref());
            return Err(err);
        }
        Ok(Selection { current: Some(candidate), previous: original.current })
    }

    fn swap_for_rollback(&self) -> Result<Selection> {
        let original = self.read_selection()?;
        let (Some(was_current), Some(was_previous)) = (original.current.clone(), original.previous.clone()) else {
            return Err(Error::new("Both current and previous releases are required for rollback"));
        };
        let (current, previous) = (&self.layout.current, &self.layout.previous);
        let swapped = self.atomic_link(current, &was_previous).and_then(|()| self.atomic_link(previous, &was_current));
        if let Err(err) = swapped {
            let _ = self.restore_link(current, Some(&was_current));
            let _ = self.restore_link(previous, Some(&was_previous));
            return Err(err);
        }
        Ok(Selection { current: Some(was_previous), previous: Some(was_current) })
    }

    fn restore_selection(&self, selection: &Selection) -> Result<()> {
        if let Some(current) = &selection.current {
            self.safe_release(current, "current restore target")?;
        }
        if let Some(previous) = &selection.previous {
            self.safe_release(previous, "previous restore target")?;
        }
        let original = self.read_selection()?;
        let (current, previous) = (&self.layout.current, &self.layout.previous);
        let restored = self
            .restore_link(current, selection.current.as_deref())
            .and_then(|()| self.restore_link(previous, selection.previous.as_deref()));
        if restored.is_err() {
            let _ = self.restore_link(current, original.current.as_deref());
            let _ = self.restore_link(previous, original.previous.as_deref());
        }
        restored
    }

    fn describe_release(&self, path: &str) -> Result<Release> {
        let safe = self.safe_release(path, "release")?;
        let commit = self.run_git(&["-C", &safe, "rev-parse", "--verify", "HEAD^{commit}"])?;
        Ok(Release { path: safe, commit })
    }
}
