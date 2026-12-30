//! Metadata edits (tags, notes, baseline), rename and remove.
//!
//! Removal deletes a skill's content last, after everything that refers to
//! it; `remove_with_policy` states the order and why. A removal that waited
//! for a confirmation is tied to what was confirmed by [`RemovalIdentity`].

use crate::Workspace;
use crate::config::Config;
use crate::hash::{HASH_ALGO, hash_directory};
use crate::meta::{Baseline, SkillMeta};
use crate::ops::{deploy, require_key};
use crate::reconcile::{AgentDirMode, EntryState, SkillStatus, Snapshot};
use anyhow::{Context, Result, bail};

/// Load metadata without registering a content baseline for local skills.
pub fn load_or_init(ws: &Workspace, key: &str) -> Result<SkillMeta> {
    require_key(key)?;
    if let Some(m) = ws.meta.load(key)? {
        return Ok(m);
    }
    if !ws.skill_path(key).is_dir() {
        bail!("no such skill: {key}");
    }
    Ok(SkillMeta {
        source: Some(crate::meta::Source::Local { path: None }),
        ..Default::default()
    })
}

/// Create an empty tag through the same store used by the TUI.
pub fn tag_create(ws: &Workspace, name: &str) -> Result<String> {
    let name = name.trim();
    anyhow::ensure!(ws.tags.load(name)?.is_none(), "tag {name} already exists");
    ws.tags.save(&crate::tag::Tag {
        name: name.into(),
        skills: vec![],
        color: None,
        description: None,
    })?;
    Ok(format!("created {name} — open Actions to edit skills"))
}

pub fn tag_description(ws: &Workspace, name: &str, text: Option<&str>) -> Result<String> {
    let mut tag = ws
        .tags
        .load(name)?
        .with_context(|| format!("no such tag: {name}"))?;
    tag.description = text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    ws.tags.save(&tag)?;
    Ok(format!("updated description of {name}"))
}

pub fn preset_color(ws: &Workspace, name: &str, color: Option<&str>) -> Result<String> {
    let mut preset = ws
        .presets
        .load(name)?
        .with_context(|| format!("no such preset: {name}"))?;
    preset.color = crate::config::group_color(color)?;
    ws.presets.save(&preset)?;
    Ok(format!("Updated colour of {name}"))
}

pub fn tag_add(ws: &Workspace, key: &str, tags: &[String]) -> Result<Vec<String>> {
    let mut current = Config::load(&ws.root)?.skill_tags(key);
    current.extend_from_slice(tags);
    tag_set(ws, key, &current)
}

pub fn tag_remove(ws: &Workspace, key: &str, tags: &[String]) -> Result<Vec<String>> {
    let mut current = Config::load(&ws.root)?.skill_tags(key);
    current.retain(|t| !tags.iter().any(|remove| remove.trim() == t));
    tag_set(ws, key, &current)
}

pub fn tag_set(ws: &Workspace, key: &str, tags: &[String]) -> Result<Vec<String>> {
    require_key(key)?;
    let config = Config::load(&ws.root)?;
    anyhow::ensure!(config.tags_enabled, "Tags are disabled in settings");
    anyhow::ensure!(
        ws.skill_path(key).is_dir() || !config.skill_tags(key).is_empty(),
        "no such skill: {key}"
    );
    let names: std::collections::BTreeSet<_> = tags
        .iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    Config::edit_tags(&ws.root, |groups| {
        for tag in groups.iter_mut() {
            tag.skills.retain(|s| s != key);
        }
        for name in &names {
            if let Some(tag) = groups.iter_mut().find(|t| &t.name == name) {
                tag.skills.push(key.into());
            } else {
                groups.push(crate::config::TagConfig {
                    name: name.clone(),
                    skills: vec![key.into()],
                    color: None,
                    description: None,
                });
            }
        }
    })?;
    Ok(names.into_iter().collect())
}

pub fn tag_rename(ws: &Workspace, old: &str, new: &str) -> Result<usize> {
    let new = new.trim();
    anyhow::ensure!(!new.is_empty(), "new tag name is empty");
    let count = ws.tags.load(old)?.map_or(0, |tag| tag.skills.len());
    ws.tags.rename(old, new)?;
    Ok(count)
}

pub fn tag_merge(ws: &Workspace, source: &str, target: &str) -> Result<usize> {
    let count = ws.tags.load(source)?.map_or(0, |tag| tag.skills.len());
    ws.tags.merge(source, target)?;
    Ok(count)
}

pub fn tag_delete(ws: &Workspace, tag: &str) -> Result<usize> {
    let mut count = 0;
    Config::edit_tags(&ws.root, |tags| {
        tags.retain(|t| {
            if t.name == tag {
                count = t.skills.len();
                false
            } else {
                true
            }
        });
    })?;
    Ok(count)
}

pub fn note_set(ws: &Workspace, key: &str, note: Option<&str>) -> Result<SkillMeta> {
    let mut meta = load_or_init(ws, key)?;
    anyhow::ensure!(
        meta.source
            .as_ref()
            .is_some_and(crate::meta::Source::is_remote),
        "Local skills do not store notes"
    );
    meta.note = note
        .map(|s| s.trim_end().to_string())
        .filter(|s| !s.is_empty());
    ws.meta.save(key, &meta)?;
    Ok(meta)
}

/// Record the current content hash as the new baseline ("accept local changes").
pub fn accept(ws: &Workspace, key: &str) -> Result<SkillMeta> {
    let mut meta = load_or_init(ws, key)?;
    if !meta
        .source
        .as_ref()
        .is_some_and(crate::meta::Source::is_remote)
    {
        bail!("local skills do not track a baseline");
    }
    let path = ws.skill_path(key);
    if !path.is_dir() {
        bail!("no such skill: {key}");
    }
    meta.baseline = Some(Baseline {
        hash: hash_directory(&path)?,
        hash_algo: HASH_ALGO,
    });
    ws.meta.save(key, &meta)?;
    Ok(meta)
}

/// Rename a skill: directory, metadata, and every agent link.
pub fn rename(ws: &Workspace, snap: &Snapshot, old: &str, new: &str) -> Result<Vec<String>> {
    require_key(old)?;
    require_key(new)?;
    let from = ws.skill_path(old);
    let to = ws.skill_path(new);
    if !from.is_dir() {
        bail!("no such skill: {old}");
    }
    if to.exists() || ws.meta.exists(new) {
        bail!("{new} already exists");
    }
    let deployment_name = snap
        .get(old)
        .and_then(|record| record.deployment_name())
        .context("skill has no valid declared name")?
        .to_string();
    let mut log = Vec::new();
    // Drop old links first so no agent sees a dangling link longer than necessary.
    let agents: Vec<String> = snap
        .agents
        .iter()
        .filter(|a| {
            a.mode == AgentDirMode::Real
                && matches!(a.entries.get(&deployment_name), Some(EntryState::Deployed))
        })
        .map(|a| a.key.clone())
        .collect();
    let unlink = deploy::plan_undeploy(ws, snap, &[old.to_string()], &agents)?;
    deploy::apply(&unlink)?;
    let parent = to.parent().context("missing parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating skill directory {}", parent.display()))?;
    std::fs::rename(&from, &to)
        .with_context(|| format!("renaming {} to {}", from.display(), to.display()))?;
    log.push(format!("renamed directory {old} -> {new}"));
    Config::rename_tag_skill(&ws.root, old, Some(new))?;
    ws.meta.rename(old, new)?;
    let mut linked = std::collections::BTreeSet::new();
    for a in &agents {
        let cfg = ws.config.agent(a).context("agent vanished")?;
        let link = cfg.skills_path().join(&deployment_name);
        if link == to || !linked.insert(link.clone()) {
            continue;
        }
        std::os::unix::fs::symlink(&to, &link)?;
        log.push(format!("relinked {a}/{new}"));
    }
    crate::bundle::change_key(ws, old, Some(new))?;
    // Presets refer to skills by key.
    for mut p in ws.presets.list()? {
        if p.skills.iter().any(|s| s == old) {
            for s in p.skills.iter_mut() {
                if s == old {
                    *s = new.to_string();
                }
            }
            ws.presets.save(&p)?;
            log.push(format!("updated preset {}", p.name));
        }
    }
    Ok(log)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RepositoryRemoveSummary {
    pub alias: String,
    pub keys: Vec<String>,
    pub modified: usize,
    pub missing: usize,
    pub attention: usize,
}

impl RepositoryRemoveSummary {
    pub fn from_snapshot(snap: &Snapshot, alias: &str) -> Result<Self> {
        anyhow::ensure!(
            crate::util::valid_skill_key(alias),
            "invalid repository alias: {alias:?}"
        );
        anyhow::ensure!(
            snap.repositories.contains_key(alias),
            "source not found: {alias}"
        );
        let mut keys = Vec::new();
        let mut modified = 0;
        let mut missing = 0;
        let mut attention = 0;
        for record in snap
            .skills
            .iter()
            .filter(|record| crate::repository::alias_of(&record.key) == Some(alias))
        {
            keys.push(record.key.clone());
            modified += usize::from(record.status == SkillStatus::Modified);
            missing += usize::from(record.status == SkillStatus::Missing);
            attention += usize::from(!matches!(
                record.status,
                SkillStatus::Repository | SkillStatus::Missing | SkillStatus::Modified
            ));
        }
        keys.sort();
        Ok(Self {
            alias: alias.to_string(),
            keys,
            modified,
            missing,
            attention,
        })
    }
}

/// Review only the selected repository's content, refusing unreadable baselines.
/// The same review feeds both front ends and is repeated before deletion.
pub fn review_repository_removal(ws: &Workspace, alias: &str) -> Result<RepositoryRemoveSummary> {
    RepositoryRemoveSummary::from_snapshot(&repository_removal_snapshot(ws, alias)?, alias)
}

fn repository_removal_snapshot(ws: &Workspace, alias: &str) -> Result<Snapshot> {
    let inventory = ws.inventory()?;
    let summary = RepositoryRemoveSummary::from_snapshot(&inventory, alias)?;
    let verified = ws.scan_selected(&summary.keys)?;
    let unreadable: Vec<_> = verified
        .skills
        .iter()
        .filter(|record| {
            crate::repository::alias_of(&record.key) == Some(alias)
                && record.status == SkillStatus::Unchecked
        })
        .map(|record| record.key.as_str())
        .collect();
    anyhow::ensure!(
        unreadable.is_empty(),
        "could not verify local changes for: {}",
        unreadable.join(", ")
    );
    Ok(verified)
}

pub fn remove_repository(ws: &Workspace, alias: &str) -> Result<RepositoryRemoveSummary> {
    let mut current = ws.clone();
    current.config = current.load_config()?;
    let snap = repository_removal_snapshot(&current, alias)?;
    let summary = RepositoryRemoveSummary::from_snapshot(&snap, alias)?;

    let storage = current.root.join("repos").join(alias);
    anyhow::ensure!(
        !crate::util::is_symlink(&storage),
        "repository storage is a symlink; refusing to remove source"
    );
    let storage_root = current.root.join("repos");
    if storage_root.exists() || crate::util::is_symlink(&storage_root) {
        let metadata = std::fs::symlink_metadata(&storage_root)?;
        anyhow::ensure!(
            metadata.file_type().is_dir() && !metadata.file_type().is_symlink(),
            "repository storage is not a real directory; refusing to remove source"
        );
    }

    for key in &summary.keys {
        remove_preserving_deployments(&current, &snap, key, false)
            .with_context(|| format!("removing source {alias} skill {key}"))?;
    }
    crate::repository::Repository::remove(&current, alias)?;
    Ok(summary)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeploymentRemoval {
    Undeploy,
    Preserve,
}

/// What stood at a skill's path when the user was asked to confirm removing it.
///
/// A confirmation stays open while other processes keep working, so the same
/// path may hold something else by the time it is answered. The identity is
/// that of the directory entry (device, inode, and whether it is a directory),
/// not of its content: editing files inside a skill leaves the directory in
/// place and it is still the skill that was confirmed, while a directory
/// swapped in under the same name is not. A path with nothing at it is an
/// identity too: confirming the removal of a Missing record must not delete a
/// directory that turned up afterwards.
#[derive(Debug, Clone)]
pub struct RemovalIdentity {
    entry: Option<(u64, u64, bool)>,
    /// A filesystem may give a freed inode number to the next directory it
    /// creates, which would make a directory deleted and created again look
    /// like the confirmed one. The confirmed directory is therefore held open
    /// for as long as the identity lives: an open directory keeps its inode,
    /// and so its number, from being freed. A link is not held; removing one
    /// deletes the link alone, never content.
    _held: Option<std::sync::Arc<std::fs::File>>,
}

impl RemovalIdentity {
    /// Read what stands at `path` now. A directory that cannot be opened, or
    /// that is replaced while it is being opened, is not held; it is then
    /// recognized by its numbers alone.
    pub fn read(path: &std::path::Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let entry =
            |metadata: &std::fs::Metadata| (metadata.dev(), metadata.ino(), metadata.is_dir());
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Self {
                entry: Some(entry(&metadata)),
                _held: metadata
                    .is_dir()
                    .then(|| std::fs::File::open(path).ok())
                    .flatten()
                    .filter(|held| {
                        held.metadata()
                            .is_ok_and(|held| entry(&held) == entry(&metadata))
                    })
                    .map(std::sync::Arc::new),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                entry: None,
                _held: None,
            }),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn still_at(&self, path: &std::path::Path, key: &str) -> Result<()> {
        anyhow::ensure!(
            Self::read(path)?.entry == self.entry,
            "{key} changed since it was confirmed; review and retry"
        );
        Ok(())
    }
}

/// Remove a skill: undeploy everywhere, then (unless kept) drop its group
/// references and metadata, and delete the directory last.
pub fn remove(ws: &Workspace, snap: &Snapshot, key: &str, keep_meta: bool) -> Result<Vec<String>> {
    remove_with_policy(ws, snap, key, keep_meta, DeploymentRemoval::Undeploy, None)
}

/// [`remove`] for a removal that was confirmed earlier, when `confirmed` was
/// read. The skill's path is compared with it twice. A mismatch found at the
/// start leaves everything in place. The comparison is repeated right before
/// the content is deleted, because the metadata writes in between take time;
/// a mismatch found there leaves the replacement content in place after the
/// agent links, the references and the record have already been removed. A
/// swap in the instant between that comparison and the delete is not seen.
pub fn remove_confirmed(
    ws: &Workspace,
    snap: &Snapshot,
    key: &str,
    confirmed: &RemovalIdentity,
) -> Result<Vec<String>> {
    remove_with_policy(
        ws,
        snap,
        key,
        false,
        DeploymentRemoval::Undeploy,
        Some(confirmed),
    )
}

fn remove_preserving_deployments(
    ws: &Workspace,
    snap: &Snapshot,
    key: &str,
    keep_meta: bool,
) -> Result<Vec<String>> {
    remove_with_policy(ws, snap, key, keep_meta, DeploymentRemoval::Preserve, None)
}

/// Each step removes something that is cheaper to bring back than what the
/// next one removes: agent links, then tag and preset references, then the
/// metadata record, then the content, which nothing can bring back. A write
/// that is refused before the last step therefore leaves the content in the
/// Library, still listed, and the same removal can be run again to finish. If
/// deleting the content itself fails, the references and the record are
/// already gone while the content stays; running the removal again finishes
/// it.
fn remove_with_policy(
    ws: &Workspace,
    snap: &Snapshot,
    key: &str,
    keep_meta: bool,
    deployment: DeploymentRemoval,
    confirmed: Option<&RemovalIdentity>,
) -> Result<Vec<String>> {
    require_key(key)?;
    let rec = snap
        .get(key)
        .with_context(|| format!("no such skill: {key}"))?;
    if let Some(confirmed) = confirmed {
        confirmed.still_at(&rec.path, key)?;
    }
    let mut log = Vec::new();
    if deployment == DeploymentRemoval::Undeploy {
        let agents: Vec<String> = snap
            .agents
            .iter()
            .filter(|a| {
                a.mode == AgentDirMode::Real
                    && rec
                        .deployment_name()
                        .is_some_and(|name| a.entries.contains_key(name))
            })
            .map(|a| a.key.clone())
            .collect();
        if !agents.is_empty() {
            let unlink = deploy::plan_undeploy(ws, snap, &[key.to_string()], &agents)?;
            for a in &unlink {
                if a.is_change() {
                    log.push(a.describe());
                }
            }
            deploy::apply(&unlink)?;
        }
    }
    if !keep_meta {
        // A kept metadata record represents a deliberately restorable Missing
        // skill, so keep its Tags and Preset memberships as well.
        crate::bundle::change_key(ws, key, None)?;
        Config::rename_tag_skill(&ws.root, key, None)?;
        for p in ws.presets.list()? {
            if ws.presets.remove_skill(&p.name, key)? {
                log.push(format!("updated preset {}", p.name));
            }
        }
        ws.meta.remove(key)?;
        log.push("removed metadata".into());
    }
    if rec.status.is_present() || rec.path.exists() {
        // The writes above took time; look again before the step that cannot
        // be taken back.
        if let Some(confirmed) = confirmed {
            confirmed.still_at(&rec.path, key)?;
        }
        if crate::util::is_symlink(&rec.path) {
            std::fs::remove_file(&rec.path)
                .with_context(|| format!("removing {}", rec.path.display()))?;
        } else {
            std::fs::remove_dir_all(&rec.path)
                .with_context(|| format!("removing {}", rec.path.display()))?;
        }
        log.push(format!("removed directory {}", rec.path.display()));
    }
    Ok(log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_set::{Step, with_hook};

    /// A local skill that a tag and a preset both name.
    fn grouped_skill(label: &str) -> (crate::ops::DownloadDir, Workspace) {
        let temp = crate::ops::DownloadDir::new(label).unwrap();
        let skill = temp.path().join("demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: demo\n---\nbody\n").unwrap();
        let ws = Workspace::open(temp.path()).unwrap();
        Config::edit_tags(&ws.root, |tags| {
            tags.push(crate::tag::Tag {
                name: "work".into(),
                skills: vec!["demo".into()],
                color: None,
                description: None,
            })
        })
        .unwrap();
        ws.presets
            .save(&crate::preset::Preset {
                name: "daily".into(),
                skills: vec!["demo".into()],
                ..Default::default()
            })
            .unwrap();
        (temp, ws)
    }

    /// Remove `demo` while publication into `store` fails.
    fn remove_with_failing_store(ws: &Workspace, store: std::path::PathBuf) -> anyhow::Error {
        let snapshot = ws.scan().unwrap();
        with_hook(
            Box::new(move |step, _, path| {
                if step == Step::Publish && path.starts_with(&store) {
                    Err(std::io::Error::other("injected publication failure"))
                } else {
                    Ok(())
                }
            }),
            || remove(ws, &snapshot, "demo", false),
        )
        .unwrap_err()
    }

    #[test]
    fn a_directory_swapped_in_during_the_metadata_writes_is_spared() {
        let (_temp, ws) = grouped_skill("remove-swapped-midway");
        let path = ws.skill_path("demo");
        let confirmed = RemovalIdentity::read(&path).unwrap();
        let snapshot = ws.scan().unwrap();
        let (store, skill, moved) = (
            ws.tags.dir.clone(),
            path.clone(),
            ws.root.join("moved-away"),
        );
        let error = with_hook(
            Box::new(move |step, _, published| {
                if step == Step::Publish && published.starts_with(&store) && !moved.exists() {
                    std::fs::rename(&skill, &moved)?;
                    std::fs::create_dir(&skill)?;
                    std::fs::write(skill.join("kept.txt"), "kept")?;
                }
                Ok(())
            }),
            || remove_confirmed(&ws, &snapshot, "demo", &confirmed),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "demo changed since it was confirmed; review and retry"
        );
        assert_eq!(
            std::fs::read_to_string(path.join("kept.txt")).unwrap(),
            "kept"
        );
        // The refusal came after the references and the record were dropped.
        assert!(
            Config::load(&ws.root)
                .unwrap()
                .skill_tags("demo")
                .is_empty()
        );
    }

    #[test]
    fn failed_tag_publication_leaves_the_skill_in_place() {
        let (_temp, ws) = grouped_skill("remove-tag-publication");
        let error = remove_with_failing_store(&ws, ws.tags.dir.clone());
        assert!(format!("{error:#}").contains("injected publication failure"));
        assert!(ws.skill_path("demo").join("SKILL.md").is_file());
        assert_eq!(Config::load(&ws.root).unwrap().skill_tags("demo"), ["work"]);
        assert_eq!(ws.presets.load("daily").unwrap().unwrap().skills, ["demo"]);
    }

    #[test]
    fn failed_preset_publication_leaves_the_skill_in_place() {
        let (_temp, ws) = grouped_skill("remove-preset-publication");
        let error = remove_with_failing_store(&ws, ws.presets.dir.clone());
        assert!(format!("{error:#}").contains("injected publication failure"));
        assert!(ws.skill_path("demo").join("SKILL.md").is_file());
        assert_eq!(ws.presets.load("daily").unwrap().unwrap().skills, ["demo"]);
        // Finishing the removal afterwards needs nothing but the same call.
        remove(&ws, &ws.scan().unwrap(), "demo", false).unwrap();
        assert!(!ws.skill_path("demo").exists());
        assert!(ws.presets.load("daily").unwrap().unwrap().skills.is_empty());
    }
}
