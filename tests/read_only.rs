//! A Library that refuses writes has to say which path refused. "Permission
//! denied" on its own leaves the user guessing between the Library, an agent
//! directory and the configuration.
//!
//! Each test takes write permission off one directory. A user who ignores
//! permission bits (root) cannot be refused that way, so each test returns
//! early when the refusal does not take effect.

mod common;

use skills::{
    Workspace,
    config::Config,
    meta::SourceKind,
    ops::{DownloadDir, MutationScope, edit, install},
    repository::Repository,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn library(label: &str) -> (DownloadDir, Workspace) {
    let temp = DownloadDir::new(label).unwrap();
    Config {
        agents: vec![],
        ..Default::default()
    }
    .save(temp.path())
    .unwrap();
    let skill = temp.path().join("demo");
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: demo\n---\nBody\n").unwrap();
    let ws = Workspace::open(temp.path()).unwrap();
    (temp, ws)
}

/// Write permission taken off a directory until this is dropped.
struct Refused {
    path: PathBuf,
    mode: u32,
}

impl Refused {
    /// `None` when the current user is not bound by permission bits.
    fn writes_to(path: &Path) -> Option<Self> {
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555)).unwrap();
        let refused = Self {
            path: path.to_path_buf(),
            mode,
        };
        let trial = path.join(".write-trial");
        if std::fs::write(&trial, b"").is_ok() {
            std::fs::remove_file(&trial).unwrap();
            return None;
        }
        Some(refused)
    }
}

impl Drop for Refused {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

#[track_caller]
fn names(error: &anyhow::Error, path: &Path) {
    let message = format!("{error:#}");
    assert!(
        message.contains(&path.display().to_string()),
        "the refusal must name {}: {message}",
        path.display()
    );
}

#[test]
fn a_refused_first_tag_names_the_tag_directory() {
    let (_temp, ws) = library("read-only-tags");
    let meta = ws.root.join(".skills-meta");
    let Some(_refused) = Refused::writes_to(&meta) else {
        return;
    };
    let error = edit::tag_add(&ws, "demo", &["work".into()]).unwrap_err();
    names(&error, &meta.join("tags"));
}

#[test]
fn a_refused_first_preset_names_the_preset_directory() {
    let (_temp, ws) = library("read-only-presets");
    let meta = ws.root.join(".skills-meta");
    let Some(_refused) = Refused::writes_to(&meta) else {
        return;
    };
    let error = skills::history::preset_create(&ws, "daily").unwrap_err();
    names(&error, &meta.join("presets"));
}

#[test]
fn a_refused_metadata_directory_is_named() {
    let temp = DownloadDir::new("read-only-root").unwrap();
    let skill = temp.path().join("demo");
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: demo\n---\nBody\n").unwrap();
    let Some(_refused) = Refused::writes_to(temp.path()) else {
        return;
    };
    let ws = Workspace::open(temp.path()).unwrap();
    let error = edit::tag_add(&ws, "demo", &["work".into()]).unwrap_err();
    names(&error, &ws.root.join(".skills-meta"));
}

#[test]
fn a_refused_staging_directory_is_named() {
    let (_temp, ws) = library("read-only-staging");
    let meta = ws.root.join(".skills-meta");
    let Some(_refused) = Refused::writes_to(&meta) else {
        return;
    };
    let error = skills::ops::fresh_staging(&ws.root, "sample").unwrap_err();
    names(&error, &meta.join(".staging"));
}

#[test]
fn a_refused_rename_names_both_directories() {
    let (_temp, ws) = library("read-only-rename");
    let snapshot = ws.scan().unwrap();
    let Some(_refused) = Refused::writes_to(&ws.root) else {
        return;
    };
    let error = edit::rename(&ws, &snapshot, "demo", "renamed").unwrap_err();
    names(&error, &ws.skill_path("demo"));
    names(&error, &ws.skill_path("renamed"));
}

#[test]
fn a_refused_coordination_lock_is_named() {
    let (_temp, ws) = library("read-only-lock");
    let git = ws.root.join(".git");
    std::fs::create_dir(&git).unwrap();
    let Some(_refused) = Refused::writes_to(&git) else {
        return;
    };
    let error = MutationScope::Library
        .guard(&ws, "sample write")
        .map(|_| ())
        .unwrap_err();
    names(&error, &git.join("skills-sync.lock"));
}

#[test]
fn a_refused_rename_into_a_new_category_names_the_category() {
    let (_temp, ws) = library("read-only-category");
    let snapshot = ws.scan().unwrap();
    let Some(_refused) = Refused::writes_to(&ws.root) else {
        return;
    };
    let error = edit::rename(&ws, &snapshot, "demo", "local/tools/renamed").unwrap_err();
    names(&error, &ws.root.join("local/tools"));
}

#[test]
fn a_refused_stale_coordination_lock_is_named() {
    let (_temp, ws) = library("read-only-stale-lock");
    let git = ws.root.join(".git");
    std::fs::create_dir(&git).unwrap();
    // A lock left by a process that no longer exists.
    let lock = git.join("skills-sync.lock");
    std::fs::write(&lock, format!("{}\tgone\n", i32::MAX)).unwrap();
    let Some(_refused) = Refused::writes_to(&git) else {
        return;
    };
    let error = MutationScope::Library
        .guard(&ws, "sample write")
        .map(|_| ())
        .unwrap_err();
    names(&error, &lock);
}

/// A skill outside the Library, as `install` and `adopt` take one.
fn outside_skill(label: &str) -> (DownloadDir, PathBuf) {
    let temp = DownloadDir::new(label).unwrap();
    let skill = temp.path().join("outside");
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: outside\n---\nBody\n").unwrap();
    (temp, skill)
}

#[test]
fn a_refused_install_names_the_staging_path() {
    let (_temp, ws) = library("read-only-install");
    let (_outside, source) = outside_skill("read-only-install-source");
    // The staging directory already exists, so the copy into it is the first
    // write that is refused.
    let staging = skills::ops::staging_dir(&ws.root).unwrap();
    let Some(_refused) = Refused::writes_to(&staging) else {
        return;
    };
    let error = install::install(&ws, &install::InstallRef::Local(source), None).unwrap_err();
    names(&error, &staging);
}

#[test]
fn a_refused_adopt_names_the_staging_path() {
    let (_temp, ws) = library("read-only-adopt");
    let (_outside, source) = outside_skill("read-only-adopt-source");
    let staging = skills::ops::staging_dir(&ws.root).unwrap();
    let Some(_refused) = Refused::writes_to(&staging) else {
        return;
    };
    let error = install::adopt(&ws, &source, None).unwrap_err();
    names(&error, &staging);
    assert!(source.join("SKILL.md").is_file());
}

#[test]
fn a_refused_first_source_names_the_source_directory() {
    let (_temp, ws) = library("read-only-sources");
    let meta = ws.root.join(".skills-meta");
    let Some(_refused) = Refused::writes_to(&meta) else {
        return;
    };
    let error = Repository {
        alias: "source".into(),
        name: None,
        url: "https://example.test/source.git".into(),
        kind: SourceKind::Git,
        branch: "main".into(),
    }
    .save(&ws)
    .unwrap_err();
    names(&error, &meta.join("repos"));
}
