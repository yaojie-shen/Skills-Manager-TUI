//! Removing a skill or a source when a write fails part-way. The content is the
//! one thing removal cannot bring back, so every failure has to leave it where
//! it was and leave a Library that the same command can finish later.
//!
//! Failures are produced by taking write permission off one directory. A user
//! who ignores permission bits (root) cannot be refused that way, so each test
//! returns early when the refusal does not take effect.
//!
//! The second half covers removals that waited for a confirmation: they must
//! remove what was confirmed and nothing that took its place in the meantime.

mod common;

use skills::{
    Workspace,
    config::{AgentConfig, Config, TagConfig},
    meta::{SkillMeta, Source, SourceKind},
    ops::{DownloadDir, edit},
    preset::Preset,
    reconcile::SkillStatus,
    repository::Repository,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const URL: &str = "https://example.test/source.git";

struct Fixture {
    temp: DownloadDir,
    agent: PathBuf,
    ws: Workspace,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let temp = DownloadDir::new(label).unwrap();
        let root = temp.path().join("root");
        let agent = temp.path().join("agent");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&agent).unwrap();
        Config {
            agents: vec![AgentConfig {
                key: "sample".into(),
                name: "Sample".into(),
                skills_dir: agent.display().to_string(),
            }],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        Self { temp, agent, ws }
    }

    fn skill(&self, key: &str) -> PathBuf {
        let path = self.ws.skill_path(key);
        let name = key.rsplit('/').next().unwrap();
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Sample skill\n---\nBody\n"),
        )
        .unwrap();
        path
    }

    /// A skill installed from the registered source `source`, with its record.
    fn repository_skill(&self, name: &str) -> String {
        if Repository::list(&self.ws.root).unwrap().is_empty() {
            Repository {
                alias: "source".into(),
                name: None,
                url: URL.into(),
                kind: SourceKind::Git,
                branch: "main".into(),
            }
            .save(&self.ws)
            .unwrap();
        }
        let key = format!("repos/source/{name}");
        self.skill(&key);
        self.ws
            .meta
            .save(
                &key,
                &SkillMeta {
                    note: Some("kept with the skill".into()),
                    source: Some(Source::Git {
                        url: URL.into(),
                        subpath: Some(name.into()),
                        branch: Some("main".into()),
                        revision: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        key
    }

    /// A skill kept outside the Library that the Library links to as `demo`.
    fn linked_skill(&self) -> (PathBuf, PathBuf) {
        let outside = self.temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("SKILL.md"), "---\nname: demo\n---\nBody\n").unwrap();
        let path = self.ws.skill_path("demo");
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        (outside, path)
    }

    fn group(&self, key: &str) {
        Config::edit_tags(&self.ws.root, |tags| {
            tags.push(TagConfig {
                name: "work".into(),
                skills: vec![key.into()],
                color: None,
                description: None,
            })
        })
        .unwrap();
        self.ws
            .presets
            .save(&Preset {
                name: "daily".into(),
                skills: vec![key.into()],
                ..Default::default()
            })
            .unwrap();
    }

    fn deploy(&self, key: &str) -> PathBuf {
        let link = self.agent.join(key.rsplit('/').next().unwrap());
        std::os::unix::fs::symlink(self.ws.skill_path(key), &link).unwrap();
        link
    }

    fn meta_dir(&self, name: &str) -> PathBuf {
        self.ws.root.join(".skills-meta").join(name)
    }

    fn tags(&self, key: &str) -> Vec<String> {
        Config::load(&self.ws.root).unwrap().skill_tags(key)
    }

    fn in_preset(&self, key: &str) -> bool {
        let preset = self.ws.presets.load("daily").unwrap().unwrap();
        preset.skills.iter().any(|skill| skill == key)
    }

    fn status(&self, key: &str) -> Option<SkillStatus> {
        let snapshot = self.ws.scan().unwrap();
        snapshot.get(key).map(|record| record.status.clone())
    }

    fn remove(&self, key: &str) -> anyhow::Result<Vec<String>> {
        edit::remove(&self.ws, &self.ws.scan_for_links().unwrap(), key, false)
    }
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

#[test]
fn refused_record_removal_keeps_the_repository_skill() {
    let fx = Fixture::new("removal-record");
    let key = fx.repository_skill("alpha");
    let path = fx.ws.skill_path(&key);
    let Some(refused) = Refused::writes_to(&fx.meta_dir("repos")) else {
        return;
    };

    let error = fx.remove(&key).unwrap_err();

    assert!(
        path.join("SKILL.md").is_file(),
        "content must outlive a removal that reported: {error:#}"
    );
    assert!(fx.ws.meta.load(&key).unwrap().is_some());
    assert_ne!(fx.status(&key), Some(SkillStatus::Missing));

    drop(refused);
    fx.remove(&key).unwrap();
    assert!(!path.exists());
    assert!(fx.ws.meta.load(&key).unwrap().is_none());
    assert_eq!(fx.status(&key), None);
}

#[test]
fn refused_tag_cleanup_keeps_the_skill_and_its_groups() {
    let fx = Fixture::new("removal-tags");
    let path = fx.skill("demo");
    fx.group("demo");
    let Some(refused) = Refused::writes_to(&fx.meta_dir("tags")) else {
        return;
    };

    let error = fx.remove("demo").unwrap_err();

    assert!(
        path.join("SKILL.md").is_file(),
        "content must outlive a removal that reported: {error:#}"
    );
    assert_eq!(fx.tags("demo"), ["work"]);
    assert!(fx.in_preset("demo"));
    assert_eq!(fx.status("demo"), Some(SkillStatus::Local));

    drop(refused);
    fx.remove("demo").unwrap();
    assert!(!path.exists());
    assert!(fx.tags("demo").is_empty());
    assert!(!fx.in_preset("demo"));
    assert_eq!(fx.status("demo"), None);
}

#[test]
fn refused_tag_cleanup_keeps_the_record_of_a_repository_skill() {
    let fx = Fixture::new("removal-tags-record");
    let key = fx.repository_skill("alpha");
    fx.group(&key);
    let Some(_refused) = Refused::writes_to(&fx.meta_dir("tags")) else {
        return;
    };

    fx.remove(&key).unwrap_err();

    assert!(fx.ws.skill_path(&key).join("SKILL.md").is_file());
    assert!(
        fx.ws.meta.load(&key).unwrap().is_some(),
        "the record goes after the references, so it is still there"
    );
}

#[test]
fn refused_preset_cleanup_keeps_the_skill() {
    let fx = Fixture::new("removal-presets");
    let path = fx.skill("demo");
    fx.group("demo");
    let Some(refused) = Refused::writes_to(&fx.meta_dir("presets")) else {
        return;
    };

    let error = fx.remove("demo").unwrap_err();

    assert!(
        path.join("SKILL.md").is_file(),
        "content must outlive a removal that reported: {error:#}"
    );
    assert!(fx.in_preset("demo"));
    assert_eq!(fx.status("demo"), Some(SkillStatus::Local));

    drop(refused);
    fx.remove("demo").unwrap();
    assert!(!path.exists());
    assert!(!fx.in_preset("demo"));
    assert_eq!(fx.status("demo"), None);
}

#[test]
fn refused_record_removal_keeps_every_skill_of_a_source() {
    let fx = Fixture::new("removal-source");
    let alpha = fx.repository_skill("alpha");
    let beta = fx.repository_skill("beta");
    let Some(refused) = Refused::writes_to(&fx.meta_dir("repos")) else {
        return;
    };

    let error = edit::remove_repository(&fx.ws, "source").unwrap_err();

    for key in [&alpha, &beta] {
        assert!(
            fx.ws.skill_path(key).join("SKILL.md").is_file(),
            "{key} must outlive a removal that reported: {error:#}"
        );
        assert!(fx.ws.meta.load(key).unwrap().is_some());
    }
    assert_eq!(Repository::list(&fx.ws.root).unwrap().len(), 1);

    drop(refused);
    let summary = edit::remove_repository(&fx.ws, "source").unwrap();
    assert_eq!(summary.keys, [alpha.clone(), beta.clone()]);
    assert_eq!(summary.missing, 0);
    assert!(!fx.ws.root.join("repos/source").exists());
    assert!(Repository::list(&fx.ws.root).unwrap().is_empty());
}

#[test]
fn a_removal_stopped_at_the_content_can_be_finished() {
    let fx = Fixture::new("removal-content");
    let key = fx.repository_skill("alpha");
    fx.group(&key);
    let path = fx.ws.skill_path(&key);
    // Nothing can be deleted from a directory without write permission.
    let Some(refused) = Refused::writes_to(&path) else {
        return;
    };

    let error = fx.remove(&key).unwrap_err();

    assert!(
        format!("{error:#}").contains(&path.display().to_string()),
        "{error:#}"
    );
    assert!(path.join("SKILL.md").is_file());
    // The references and the record went first; what is left is content
    // without a record, which the same removal finishes.
    assert!(fx.ws.meta.load(&key).unwrap().is_none());
    assert!(fx.tags(&key).is_empty());
    assert!(!fx.in_preset(&key));
    assert_eq!(fx.status(&key), Some(SkillStatus::MissingSource));

    drop(refused);
    fx.remove(&key).unwrap();
    assert!(!path.exists());
    assert_eq!(fx.status(&key), None);
}

#[test]
fn a_source_removal_stopped_at_the_content_can_be_finished() {
    let fx = Fixture::new("removal-source-content");
    let alpha = fx.repository_skill("alpha");
    let beta = fx.repository_skill("beta");
    // Nothing can be deleted from a directory without write permission, so the
    // first skill's directory outlives the attempt.
    let Some(refused) = Refused::writes_to(&fx.ws.root.join("repos/source")) else {
        return;
    };

    assert!(edit::remove_repository(&fx.ws, "source").is_err());
    assert!(fx.ws.skill_path(&alpha).is_dir());
    assert!(fx.ws.skill_path(&beta).join("SKILL.md").is_file());
    assert_eq!(Repository::list(&fx.ws.root).unwrap().len(), 1);

    drop(refused);
    let summary = edit::remove_repository(&fx.ws, "source").unwrap();
    assert_eq!(summary.keys, [alpha, beta]);
    assert!(!fx.ws.root.join("repos/source").exists());
    assert!(Repository::list(&fx.ws.root).unwrap().is_empty());
}

#[test]
fn a_refused_link_removal_names_the_link() {
    let fx = Fixture::new("removal-link");
    let (outside, path) = fx.linked_skill();
    let Some(_refused) = Refused::writes_to(&fx.ws.root) else {
        return;
    };

    let error = fx.remove("demo").unwrap_err();

    assert!(
        format!("{error:#}").contains(&path.display().to_string()),
        "{error:#}"
    );
    assert!(outside.join("SKILL.md").is_file());
}

#[test]
fn removal_unlinks_and_clears_every_reference() {
    let fx = Fixture::new("removal-complete");
    let key = fx.repository_skill("alpha");
    fx.group(&key);
    let link = fx.deploy(&key);

    let log = fx.remove(&key).unwrap();

    assert!(!fx.ws.skill_path(&key).exists());
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(fx.ws.meta.load(&key).unwrap().is_none());
    assert!(fx.tags(&key).is_empty());
    assert!(!fx.in_preset(&key));
    assert_eq!(fx.status(&key), None);
    for line in ["removed metadata", "updated preset daily"] {
        assert!(log.iter().any(|entry| entry == line), "{log:?}");
    }
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("removed directory "))
    );
}

/// Put different content at the skill's path, keeping the original alive
/// elsewhere so the replacement cannot be handed its inode number.
fn replace(fx: &Fixture, key: &str) -> PathBuf {
    let path = fx.ws.skill_path(key);
    std::fs::rename(&path, fx.ws.root.join("moved-away")).unwrap();
    fx.skill(key);
    std::fs::write(path.join("kept.txt"), "kept").unwrap();
    path
}

fn remove_confirmed(
    fx: &Fixture,
    key: &str,
    confirmed: &edit::RemovalIdentity,
) -> anyhow::Result<Vec<String>> {
    edit::remove_confirmed(&fx.ws, &fx.ws.scan_for_links().unwrap(), key, confirmed)
}

const CHANGED: &str = "demo changed since it was confirmed; review and retry";

#[test]
fn confirmed_removal_refuses_a_replaced_directory_before_touching_anything() {
    let fx = Fixture::new("removal-replaced");
    fx.skill("demo");
    fx.group("demo");
    let link = fx.deploy("demo");
    let confirmed = edit::RemovalIdentity::read(&fx.ws.skill_path("demo")).unwrap();

    let path = replace(&fx, "demo");
    let error = remove_confirmed(&fx, "demo", &confirmed).unwrap_err();

    assert_eq!(error.to_string(), CHANGED);
    assert_eq!(
        std::fs::read_to_string(path.join("kept.txt")).unwrap(),
        "kept"
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), path);
    assert_eq!(fx.tags("demo"), ["work"]);
    assert!(fx.in_preset("demo"));
}

#[test]
fn confirmed_removal_refuses_a_directory_recreated_under_the_same_name() {
    let fx = Fixture::new("removal-recreated");
    let path = fx.skill("demo");
    let confirmed = edit::RemovalIdentity::read(&path).unwrap();

    // Deleting first frees the inode number, which some filesystems hand to
    // the very next directory. The identity keeps the confirmed directory
    // open, so its number stays taken until the identity is dropped.
    std::fs::remove_dir_all(&path).unwrap();
    fx.skill("demo");
    std::fs::write(path.join("kept.txt"), "kept").unwrap();

    let error = remove_confirmed(&fx, "demo", &confirmed).unwrap_err();

    assert_eq!(error.to_string(), CHANGED);
    assert_eq!(
        std::fs::read_to_string(path.join("kept.txt")).unwrap(),
        "kept"
    );
}

#[test]
fn confirmed_removal_refuses_a_directory_that_replaced_a_linked_skill() {
    let fx = Fixture::new("removal-link-replaced");
    let (_outside, path) = fx.linked_skill();
    let confirmed = edit::RemovalIdentity::read(&path).unwrap();

    // A link is not held open, so the directory may get its inode number;
    // it is still told apart, as a directory where a link was confirmed.
    std::fs::remove_file(&path).unwrap();
    fx.skill("demo");
    std::fs::write(path.join("kept.txt"), "kept").unwrap();

    let error = remove_confirmed(&fx, "demo", &confirmed).unwrap_err();

    assert_eq!(error.to_string(), CHANGED);
    assert_eq!(
        std::fs::read_to_string(path.join("kept.txt")).unwrap(),
        "kept"
    );
}

#[test]
fn confirmed_removal_refuses_a_link_target_moved_into_the_place_of_its_link() {
    let fx = Fixture::new("removal-link-target-moved");
    let (outside, path) = fx.linked_skill();
    let confirmed = edit::RemovalIdentity::read(&path).unwrap();

    // The link was confirmed, and removing a link deletes no content. The
    // directory it led to is content: it must not pass for the link just
    // because the link resolved to it.
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&outside, &path).unwrap();

    let error = remove_confirmed(&fx, "demo", &confirmed).unwrap_err();

    assert_eq!(error.to_string(), CHANGED);
    assert!(path.join("SKILL.md").is_file());
}

/// The names of the entries in `dir`.
fn names(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    names
}

#[test]
fn confirmed_removal_accepts_edits_inside_the_directory() {
    let fx = Fixture::new("removal-edited");
    let library = names(&fx.ws.root);
    let path = fx.skill("demo");
    let link = fx.deploy("demo");
    let confirmed = edit::RemovalIdentity::read(&path).unwrap();

    std::fs::write(path.join("SKILL.md"), "---\nname: demo\n---\nEdited\n").unwrap();
    std::fs::write(path.join("notes.txt"), "added").unwrap();
    // An editor's atomic save: a new file renamed over the old one.
    std::fs::write(path.join("SKILL.md.new"), "---\nname: demo\n---\nSaved\n").unwrap();
    std::fs::rename(path.join("SKILL.md.new"), path.join("SKILL.md")).unwrap();

    remove_confirmed(&fx, "demo", &confirmed).unwrap();
    // The identity still holds the removed directory open at this point, and
    // that must not keep anything of it in the Library.
    assert_eq!(names(&fx.ws.root), library);
    assert!(std::fs::symlink_metadata(&link).is_err());
}

#[test]
fn confirmed_removal_of_a_missing_record_spares_a_directory_that_appeared() {
    let fx = Fixture::new("removal-appeared");
    fx.group("demo");
    assert_eq!(fx.status("demo"), Some(SkillStatus::Missing));
    let path = fx.ws.skill_path("demo");
    let confirmed = edit::RemovalIdentity::read(&path).unwrap();

    fx.skill("demo");
    let error = remove_confirmed(&fx, "demo", &confirmed).unwrap_err();

    assert_eq!(error.to_string(), CHANGED);
    assert!(path.join("SKILL.md").is_file());
    assert_eq!(fx.tags("demo"), ["work"]);
}

#[test]
fn confirmed_removal_clears_a_record_that_is_still_missing() {
    let fx = Fixture::new("removal-missing");
    fx.group("demo");
    let confirmed = edit::RemovalIdentity::read(&fx.ws.skill_path("demo")).unwrap();

    remove_confirmed(&fx, "demo", &confirmed).unwrap();

    assert!(fx.tags("demo").is_empty());
    assert!(!fx.in_preset("demo"));
    assert_eq!(fx.status("demo"), None);
}
