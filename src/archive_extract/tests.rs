use std::path::PathBuf;

use super::fixtures::{Tar, Zip, gzip, make_tar_gz, make_zip};
use super::*;
use crate::support::TempDir;

struct Case {
    archive: PathBuf,
    out: PathBuf,
    dest: PathBuf,
    _dir: TempDir,
}

fn case(bytes: &[u8], wanted: &str) -> Case {
    let dir = TempDir::new();
    let archive = dir.write("a", bytes);
    let out = dir.join("out");
    std::fs::create_dir(&out).unwrap();
    Case { archive, dest: out.join(wanted), out, _dir: dir }
}

impl Case {
    async fn tar(&self) -> Result<u64> {
        extract_tar_gz_entry(&self.archive, "oxinfer", &self.dest, Limits::default()).await
    }

    async fn zip(&self) -> Result<u64> {
        extract_zip_entry(&self.archive, "oxinfer.exe", &self.dest, Limits::default()).await
    }

    fn written(&self) -> Vec<String> {
        std::fs::read_dir(&self.out).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }
}

fn binary() -> Vec<u8> {
    b"\x7fELF fake executable ".repeat(100)
}

fn refused(outcome: Result<u64>, contains: &str) {
    let error = outcome.unwrap_err();
    assert_eq!(error.name, ARCHIVE_ERROR, "{}", error.message);
    assert!(error.message.contains(contains), "{}", error.message);
}

// js: local-ai-archive.test.js:36
#[tokio::test(flavor = "local")]
async fn tar_gz_the_executable_inside_a_top_level_directory_is_extracted_and_nothing_else() {
    let bin = binary();
    let dir = "oxinfer-v0.0.36-linux-x86_64-static";
    let (top, readme, exe, license) =
        (format!("{dir}/"), format!("{dir}/README.md"), format!("{dir}/oxinfer"), format!("{dir}/LICENSE"));
    let c = case(
        &make_tar_gz(&[
            Tar::of(&top, b'5', ""),
            Tar::file(&readme, b"# readme"),
            Tar::file(&exe, &bin),
            Tar::file(&license, b"MIT"),
        ]),
        "oxinfer",
    );
    assert_eq!(c.tar().await.unwrap(), bin.len() as u64);
    assert_eq!(std::fs::read(&c.dest).unwrap(), bin);
    assert_eq!(c.written(), ["oxinfer"], "only the executable is written");
}

// js: local-ai-archive.test.js:49
#[tokio::test(flavor = "local")]
async fn tar_gz_the_executable_at_the_top_level_after_a_gnu_long_name_is_found() {
    let bin = binary();
    let long = format!("{}/notes.txt", "d".repeat(120));
    let c = case(&make_tar_gz(&[Tar::file(&long, b"x"), Tar::file("./oxinfer", &bin)]), "oxinfer");
    c.tar().await.unwrap();
    assert_eq!(std::fs::read(&c.dest).unwrap(), bin);
}

// js: local-ai-archive.test.js:58
#[tokio::test(flavor = "local")]
async fn tar_gz_an_entry_that_climbs_out_refuses_the_whole_archive() {
    let bin = binary();
    let c = case(&make_tar_gz(&[Tar::file("oxinfer", &bin), Tar::file("../evil", b"pwned")]), "oxinfer");
    refused(c.tar().await, "climbs out");
    // The executable came first and was being written: it is removed with the refusal.
    assert!(c.written().is_empty());
}

// js: local-ai-archive.test.js:68
#[tokio::test(flavor = "local")]
async fn tar_gz_an_absolute_entry_name_refuses_the_archive() {
    let c = case(&make_tar_gz(&[Tar::file("/etc/oxinfer", &binary())]), "oxinfer");
    refused(c.tar().await, "absolute path");
}

// js: local-ai-archive.test.js:73
#[tokio::test(flavor = "local")]
async fn tar_gz_a_symlink_under_the_executables_name_is_refused() {
    let c = case(&make_tar_gz(&[Tar::of("oxinfer", b'2', "/bin/sh")]), "oxinfer");
    refused(c.tar().await, "is a symlink");
    assert!(c.written().is_empty());
}

// js: local-ai-archive.test.js:79
#[tokio::test(flavor = "local")]
async fn tar_gz_a_hardlink_under_the_executables_name_is_refused() {
    let entries = [Tar::file("README.md", b"x"), Tar::of("oxinfer", b'1', "README.md")];
    let c = case(&make_tar_gz(&entries), "oxinfer");
    refused(c.tar().await, "is a hardlink");
}

// js: local-ai-archive.test.js:84
#[tokio::test(flavor = "local")]
async fn tar_gz_an_archive_without_the_executable_is_refused() {
    let c = case(&make_tar_gz(&[Tar::file("README.md", b"x")]), "oxinfer");
    refused(c.tar().await, "holds no \"oxinfer\"");
    assert!(c.written().is_empty());
}

// js: local-ai-archive.test.js:90
#[tokio::test(flavor = "local")]
async fn tar_gz_the_executable_deeper_than_one_directory_is_not_taken() {
    let c = case(&make_tar_gz(&[Tar::file("a/b/oxinfer", &binary())]), "oxinfer");
    refused(c.tar().await, "holds no \"oxinfer\"");
}

// js: local-ai-archive.test.js:95
#[tokio::test(flavor = "local")]
async fn tar_gz_a_garbage_file_is_not_read_as_a_tar() {
    let c = case(&gzip(&[0x41; 2048]), "oxinfer");
    refused(c.tar().await, "checksum");
}

// js: local-ai-archive.test.js:103
#[tokio::test(flavor = "local")]
async fn zip_a_deflated_executable_is_extracted_and_nothing_else() {
    let bin = binary();
    let c = case(
        &make_zip(&[
            Zip { name: "oxinfer-v0.0.36-windows-x86_64/", stored: true, ..Zip::default() },
            Zip { name: "oxinfer-v0.0.36-windows-x86_64/README.md", data: b"# readme", ..Zip::default() },
            Zip { name: "oxinfer-v0.0.36-windows-x86_64/oxinfer.exe", data: &bin, ..Zip::default() },
        ]),
        "oxinfer.exe",
    );
    assert_eq!(c.zip().await.unwrap(), bin.len() as u64);
    assert_eq!(std::fs::read(&c.dest).unwrap(), bin);
    assert_eq!(c.written(), ["oxinfer.exe"]);
}

fn one_entry(entry: Zip) -> Case {
    case(&make_zip(&[entry]), "oxinfer.exe")
}

// js: local-ai-archive.test.js:114
#[tokio::test(flavor = "local")]
async fn zip_a_stored_executable_is_extracted() {
    let bin = binary();
    let c = one_entry(Zip { name: "oxinfer.exe", data: &bin, stored: true, ..Zip::default() });
    c.zip().await.unwrap();
    assert_eq!(std::fs::read(&c.dest).unwrap(), bin);
}

// js: local-ai-archive.test.js:120
#[tokio::test(flavor = "local")]
async fn zip_an_entry_that_climbs_out_refuses_the_whole_archive() {
    let bin = binary();
    let entries = [
        Zip { name: "oxinfer.exe", data: &bin, ..Zip::default() },
        Zip { name: "../../evil.dll", data: b"x", ..Zip::default() },
    ];
    let c = case(&make_zip(&entries), "oxinfer.exe");
    refused(c.zip().await, "climbs out");
    assert!(c.written().is_empty());
}

// js: local-ai-archive.test.js:126
#[tokio::test(flavor = "local")]
async fn zip_a_symlink_under_the_executables_name_is_refused() {
    let data = b"C:/Windows/System32/cmd.exe";
    let c = one_entry(Zip { name: "oxinfer.exe", data, symlink: true, ..Zip::default() });
    refused(c.zip().await, "is a symlink");
}

// js: local-ai-archive.test.js:131
#[tokio::test(flavor = "local")]
async fn zip_an_archive_without_the_executable_is_refused() {
    let c = one_entry(Zip { name: "README.md", data: b"x", ..Zip::default() });
    refused(c.zip().await, "holds no \"oxinfer.exe\"");
}

// js: local-ai-archive.test.js:136
#[tokio::test(flavor = "local")]
async fn zip_a_crc_mismatch_is_refused() {
    let bin = binary();
    let c = one_entry(Zip { name: "oxinfer.exe", data: &bin, bad_crc: true, ..Zip::default() });
    refused(c.zip().await, "CRC-32");
    assert!(c.written().is_empty());
}

// js: local-ai-archive.test.js:141
#[test]
fn entry_names_what_is_refused_and_what_is_kept() {
    assert_eq!(safe_entry_segments("./a/b").unwrap(), ["a", "b"]);
    assert_eq!(safe_entry_segments("dir/").unwrap(), ["dir"]);
    for bad in ["../x", "a/../../x", "/abs", "C:/x", "a\\b", "a//b", "a\0b"] {
        assert_eq!(safe_entry_segments(bad).unwrap_err().name, ARCHIVE_ERROR, "{bad}");
    }
}

/// The caps hold while inflating, and a cut archive is not taken for a whole one.
#[tokio::test(flavor = "local")]
async fn a_capped_or_truncated_archive_leaves_nothing() {
    let bin = binary();
    let whole = make_tar_gz(&[Tar::file("oxinfer", &bin)]);
    let c = case(&whole, "oxinfer");
    let small = Limits { max_entry_bytes: 10, ..Limits::default() };
    let outcome = extract_tar_gz_entry(&c.archive, "oxinfer", &c.dest, small).await;
    refused(outcome, "is larger than 10 bytes");
    let small = Limits { max_total_bytes: 1024, ..Limits::default() };
    let outcome = extract_tar_gz_entry(&c.archive, "oxinfer", &c.dest, small).await;
    refused(outcome, "inflates past 1024 bytes");
    let cut = case(&whole[..whole.len() / 2], "oxinfer");
    assert!(cut.tar().await.is_err());
    assert!(c.written().is_empty() && cut.written().is_empty());
}
