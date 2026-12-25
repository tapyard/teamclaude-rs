//! Temporary directories.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A directory of its own, removed when dropped.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let path = std::env::temp_dir().join(format!("teamclaude-test-{}-{n}-{nanos:x}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create a temporary directory");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `path` inside the directory.
    pub fn join(&self, path: &str) -> PathBuf {
        self.path.join(path)
    }

    /// Write a file inside the directory and return its path.
    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let full = self.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create a parent directory");
        }
        std::fs::write(&full, content).expect("write a test file");
        full
    }

    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.join(path)).expect("read a test file")
    }
}

impl Default for TempDir {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A temporary HOME for the current thread: `HOME`, `XDG_CONFIG_HOME` and `TEAMCLAUDE_CONFIG` point into it, and
/// no proxy variable is set.
pub struct TempHome {
    pub dir: TempDir,
    _env: teamclaude::env::Scope,
}

impl TempHome {
    pub fn new() -> Self {
        let dir = TempDir::new();
        let text = |p: PathBuf| p.to_string_lossy().into_owned();
        let (home, xdg, config) =
            (text(dir.path().to_path_buf()), text(dir.join(".config")), text(dir.join("config.json")));
        let mut vars = vec![
            ("HOME", Some(home.as_str())),
            ("XDG_CONFIG_HOME", Some(xdg.as_str())),
            ("TEAMCLAUDE_CONFIG", Some(config.as_str())),
            ("TEAMROUTER_CONFIG", None),
        ];
        for name in
            ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"]
        {
            vars.push((name, None));
        }
        let env = teamclaude::env::scoped(&vars);
        Self { dir, _env: env }
    }

    /// Write the config file and return its path.
    pub fn write_config(&self, config: &serde_json::Value) -> PathBuf {
        self.dir.write("config.json", teamclaude::js::stringify(config))
    }

    pub fn read_config(&self) -> serde_json::Value {
        teamclaude::js::parse(&self.dir.read("config.json")).expect("a config of valid JSON")
    }
}

impl Default for TempHome {
    fn default() -> Self {
        Self::new()
    }
}

/// To be called once a test has written a program and made it executable. A child that another test starts while this process
/// has the file open for writing inherits the descriptor until its own exec, and until then the program is refused with
/// ETXTBSY. So another process makes the file that is run: this one never has it open.
pub fn runnable(program: impl AsRef<std::path::Path>) {
    let made = std::process::Command::new("/bin/sh")
        .args(["-c", r#"cp -p "$1" "$1.made" && mv "$1.made" "$1""#, "sh"])
        .arg(program.as_ref())
        .status()
        .expect("run sh");
    assert!(made.success(), "copy {}", program.as_ref().display());
}
