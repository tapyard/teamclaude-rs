//! crates.io and the GitHub release on one loopback port, for the updater: the index, packages and binaries in memory.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::rc::Rc;

use serde_json::{Value, json};
use teamrouter::crypto::sha256_hex;
use teamrouter::js::stringify;

use super::{FakeUpstream, Reply};

pub const TARGET: &str =
    if cfg!(target_arch = "aarch64") { "aarch64-unknown-linux-musl" } else { "x86_64-unknown-linux-musl" };

const INDEX: &str = "/index/te/am/teamrouter-rs";

/// One file of a tar archive.
fn tar_file(out: &mut Vec<u8>, name: &str, data: &[u8]) {
    let mut header = [0_u8; 512];
    let mut put = |at: usize, text: &str| header[at..at + text.len()].copy_from_slice(text.as_bytes());
    put(0, name);
    put(100, "0000755\0");
    put(108, "0000000\0");
    put(116, "0000000\0");
    put(124, &format!("{:011o}\0", data.len()));
    put(136, "00000000000\0");
    put(148, "        ");
    put(156, "0");
    put(257, "ustar\x0000");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(512), 0);
}

pub fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in files {
        tar_file(&mut tar, name, data);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(&tar).expect("compress in memory");
    gzip.finish().expect("compress in memory")
}

/// A published version. A test changes a field before `publish` to stage what no honest release has.
#[derive(Clone)]
pub struct Version {
    pub version: String,
    pub archive_name: String,
    pub archive: Vec<u8>,
    pub binaries: Value,
    /// The `.crate`; made of `binaries` when `None`.
    pub package: Option<Vec<u8>>,
    pub yanked: bool,
}

impl Version {
    /// `program` is what the archive holds.
    pub fn new(version: &str, program: &[u8]) -> Self {
        let name = format!("teamrouter-rs-{version}-{TARGET}");
        let archive = tar_gz(&[(&format!("{name}/LICENSE"), b"MIT"), (&format!("{name}/teamrouter"), program)]);
        let entry = json!({
            "archive": format!("{name}.tar.gz"), "sha256": sha256_hex(&archive), "size": archive.len(),
            "programSha256": sha256_hex(program),
        });
        let binaries = json!({"version": version, "binaries": {TARGET: entry}});
        Self {
            version: version.into(),
            archive_name: format!("{name}.tar.gz"),
            archive,
            binaries,
            package: None,
            yanked: false,
        }
    }

    /// With a program that knows nothing but its version, `says`.
    pub fn saying(version: &str, says: &str) -> Self {
        Self::new(version, format!("#!/bin/sh\necho {says}\n").as_bytes())
    }

    pub fn package(&self) -> Vec<u8> {
        let root = format!("teamrouter-rs-{}", self.version);
        self.package.clone().unwrap_or_else(|| {
            let binaries = stringify(&self.binaries);
            tar_gz(&[
                (&format!("{root}/Cargo.toml"), b"[package]\n"),
                (&format!("{root}/release/binaries.json"), binaries.as_bytes()),
            ])
        })
    }

    pub fn row(&self) -> Value {
        json!({
            "name": "teamrouter-rs", "vers": self.version, "deps": [], "cksum": sha256_hex(self.package()),
            "features": {}, "yanked": self.yanked,
        })
    }
}

/// The server. A path nobody `put` anything on answers 404, the index too.
pub struct Published {
    pub server: FakeUpstream,
    replies: Rc<RefCell<HashMap<String, Reply>>>,
    rows: RefCell<String>,
}

impl Published {
    pub async fn start() -> Self {
        let replies: Rc<RefCell<HashMap<String, Reply>>> = Rc::default();
        let answers = replies.clone();
        let server = FakeUpstream::start(move |req| {
            answers.borrow().get(&req.path).cloned().unwrap_or_else(|| Reply::full(404, &[], "no such file"))
        })
        .await;
        Self { server, replies, rows: RefCell::default() }
    }

    pub async fn of(version: &Version) -> Self {
        let published = Self::start().await;
        published.publish(version);
        published
    }

    pub fn put(&self, path: &str, reply: Reply) {
        self.replies.borrow_mut().insert(path.into(), reply);
    }

    pub fn put_index(&self, reply: Reply) {
        self.put(INDEX, reply);
    }

    pub fn publish(&self, version: &Version) {
        self.rows.borrow_mut().push_str(&format!("{}\n", stringify(&version.row())));
        self.put_index(Reply::full(200, &[], self.rows.borrow().clone()));
        self.put(&Self::package_path(&version.version), Reply::full(200, &[], version.package()));
        self.put(&Self::archive_path(version), Reply::full(200, &[], version.archive.clone()));
    }

    pub fn package_path(version: &str) -> String {
        format!("/crates/teamrouter-rs/{version}/download")
    }

    pub fn archive_path(version: &Version) -> String {
        format!("/releases/v{}/{}", version.version, version.archive_name)
    }

    /// The paths asked for so far.
    pub fn asked(&self) -> Vec<String> {
        self.server.requests().into_iter().map(|req| req.path).collect()
    }
}
