//! Reviewable deployment-name decisions. Nothing is written until every group
//! has a choice and a fresh scan confirms that the reviewed state still holds.
use super::{deploy, targets};
use crate::{Workspace, config::AgentConfig, reconcile::Snapshot};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone)]
pub struct Change {
    pub agent: AgentConfig,
    pub project: Option<PathBuf>,
    pub before: targets::DeploymentState,
    pub after: targets::DeploymentState,
}
#[derive(Debug, Clone)]
pub struct Candidate {
    pub key: Option<String>,
    pub path: PathBuf,
    pub archive_hash: Option<String>,
}
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub directory: PathBuf,
    pub candidates: Vec<Candidate>,
}
#[derive(Debug, Clone)]
pub struct Pending {
    pub changes: Vec<Change>,
    pub groups: Vec<Group>,
}
impl std::fmt::Display for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} skill name conflicts require a choice",
            self.groups.len()
        )
    }
}
impl std::error::Error for Pending {}
fn identity(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.into())
}
fn fingerprint(path: &std::path::Path) -> Result<String> {
    let link = std::fs::read_link(path).ok();
    Ok(format!("{:?}:{}", link, crate::hash::hash_directory(path)?))
}
fn restore_archives(moved: &[(PathBuf, PathBuf)]) -> Vec<String> {
    let mut failures = Vec::new();
    for (original, archive) in moved.iter().rev() {
        match original.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Err(error) = std::fs::rename(archive, original) {
                    failures.push(format!("archive kept at {}: {error}", archive.display()));
                }
            }
            _ => failures.push(format!(
                "cannot restore {}; archive kept at {}",
                original.display(),
                archive.display()
            )),
        }
    }
    failures
}
impl Pending {
    pub fn for_actions(
        ws: &Workspace,
        snap: &Snapshot,
        actions: &[deploy::Action],
    ) -> Result<Option<Self>> {
        let mut changes = Vec::new();
        for agent in &ws.config.agents {
            let before = targets::deployed_in(snap, agent);
            let mut after = before.clone();
            for action in actions {
                match action {
                    deploy::Action::Link {
                        agent: key, skill, ..
                    } if key == &agent.key => {
                        after.insert(skill.clone());
                    }
                    deploy::Action::Unlink {
                        agent: key, skill, ..
                    }
                    | deploy::Action::Clean {
                        agent: key, skill, ..
                    } if key == &agent.key => {
                        after.remove(skill);
                    }
                    _ => {}
                }
            }
            if before != after {
                changes.push(Change {
                    agent: agent.clone(),
                    project: ws.project.clone(),
                    before,
                    after,
                });
            }
        }
        Self::from_plan(changes, snap, actions)
    }
    pub fn from_plan(
        changes: Vec<Change>,
        snap: &Snapshot,
        actions: &[deploy::Action],
    ) -> Result<Option<Self>> {
        type Candidates = BTreeMap<(PathBuf, Option<String>), Candidate>;
        let mut groups: BTreeMap<(PathBuf, String), Candidates> = BTreeMap::new();
        for conflict in deploy::name_conflicts(snap, actions) {
            let report = snap
                .agent(&conflict.agent)
                .ok_or_else(|| anyhow::anyhow!("agent no longer exists"))?;
            let directory = identity(&report.skills_dir);
            let name = conflict.name.clone();
            let options = groups.entry((directory.clone(), name.clone())).or_default();
            let path = directory.join(name);
            options
                .entry((path.clone(), Some(conflict.skill.clone())))
                .or_insert(Candidate {
                    key: Some(conflict.skill),
                    path,
                    archive_hash: None,
                });
            let path = directory.join(
                conflict
                    .other_path
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("invalid conflict path"))?,
            );
            let archive_hash = if conflict.other_skill.is_none() {
                Some(fingerprint(&path)?)
            } else {
                None
            };
            options
                .entry((path.clone(), conflict.other_skill.clone()))
                .or_insert(Candidate {
                    key: conflict.other_skill,
                    path,
                    archive_hash,
                });
        }
        if groups.is_empty() {
            return Ok(None);
        }
        let mut unique: BTreeMap<PathBuf, Change> = BTreeMap::new();
        for change in changes {
            let path = identity(&change.agent.skills_path());
            if let Some(existing) = unique.get(&path) {
                ensure!(
                    existing.before == change.before && existing.after == change.after,
                    "shared directory choices disagree"
                );
            } else {
                unique.insert(path, change);
            }
        }
        ensure!(
            groups
                .keys()
                .all(|(directory, _)| unique.contains_key(directory)),
            "conflicting target has no selection plan"
        );
        // Folder and declared-name conflicts can overlap; present each connected
        // set once so choosing in a later group cannot undo an earlier choice.
        let mut merged: Vec<Group> = Vec::new();
        for ((directory, name), candidates) in groups {
            let mut group = Group {
                directory,
                name,
                candidates: candidates.into_values().collect(),
            };
            let mut index = 0;
            while index < merged.len() {
                if merged[index].directory == group.directory
                    && merged[index].candidates.iter().any(|a| {
                        group
                            .candidates
                            .iter()
                            .any(|b| a.path == b.path && a.key == b.key)
                    })
                {
                    let previous = merged.remove(index);
                    for candidate in previous.candidates {
                        if !group
                            .candidates
                            .iter()
                            .any(|c| c.path == candidate.path && c.key == candidate.key)
                        {
                            group.candidates.push(candidate);
                        }
                    }
                    index = 0;
                } else {
                    index += 1;
                }
            }
            group
                .candidates
                .sort_by(|a, b| (&a.path, &a.key).cmp(&(&b.path, &b.key)));
            merged.push(group);
        }
        Ok(Some(Self {
            changes: unique.into_values().collect(),
            groups: merged,
        }))
    }

    pub fn keys(&self) -> Vec<String> {
        self.changes
            .iter()
            .flat_map(|c| c.before.symmetric_difference(&c.after))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    /// `None` explicitly means keep none. An agent-owned copy is archived,
    /// never deleted. Library source directories always remain in the library.
    pub fn apply(
        &self,
        ws: &Workspace,
        choices: &[Option<usize>],
    ) -> Result<(String, Option<crate::history::Intent>)> {
        ensure!(
            choices.len() == self.groups.len(),
            "choose every conflict first"
        );
        for change in &self.changes {
            ensure!(
                targets::scan_deployed(ws, &change.agent)? == change.before,
                "deployment state changed; refresh and retry"
            );
        }
        ensure!(
            self.groups.iter().all(|group| self
                .changes
                .iter()
                .any(|change| identity(&change.agent.skills_path()) == group.directory)),
            "deployment target changed since review; refresh and retry"
        );
        let mut changes = self.changes.clone();
        let mut archives = Vec::new();
        for (group, selected) in self.groups.iter().zip(choices) {
            ensure!(
                selected.is_none_or(|i| i < group.candidates.len()),
                "invalid choice"
            );
            for (index, candidate) in group.candidates.iter().enumerate() {
                if let Some(hash) = &candidate.archive_hash {
                    ensure!(
                        fingerprint(&candidate.path)? == *hash,
                        "{} changed since review; refresh and retry",
                        candidate.path.display()
                    );
                }
                if *selected == Some(index) {
                    continue;
                }
                if let Some(key) = &candidate.key {
                    for change in changes
                        .iter_mut()
                        .filter(|c| identity(&c.agent.skills_path()) == group.directory)
                    {
                        change.after.remove(key);
                    }
                } else {
                    archives.push(candidate.path.clone());
                }
            }
        }
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        for (i, path) in archives.into_iter().enumerate() {
            let backup = path
                .parent()
                .and_then(|p| p.parent())
                .ok_or_else(|| anyhow::anyhow!("invalid archive path"))?
                .join(".skills-manager-backups")
                .join(format!("{stamp}-{}", std::process::id()))
                .join(i.to_string())
                .join(path.file_name().unwrap());
            if let Err(error) = std::fs::create_dir_all(backup.parent().unwrap())
                .and_then(|_| std::fs::rename(&path, &backup))
            {
                let failures = restore_archives(&moved);
                if !failures.is_empty() {
                    return Err(anyhow::anyhow!("{error}; {}", failures.join("; ")));
                }
                return Err(error.into());
            }
            moved.push((path, backup));
        }
        let mut messages = Vec::new();
        let mut intents = Vec::new();
        let mut applied: Vec<Change> = Vec::new();
        for change in changes {
            match targets::restore_deployed(
                ws,
                &change.agent,
                change.project.as_deref(),
                &change.before,
                &change.after,
            ) {
                Ok(message) => {
                    applied.push(change.clone());
                    messages.push(message);
                    if change.before != change.after {
                        intents.push(crate::history::Intent::TargetDeployment {
                            agent: change.agent,
                            project: change.project,
                            before: change.before,
                            after: change.after,
                        });
                    }
                }
                Err(error) => {
                    let mut failures = Vec::new();
                    match targets::scan_deployed(ws, &change.agent) {
                        Ok(current) if current != change.before => applied.push(Change {
                            after: current,
                            ..change.clone()
                        }),
                        Err(e) => failures.push(format!("{}: {e:#}", change.agent.skills_dir)),
                        _ => {}
                    }
                    for done in applied.iter().rev() {
                        if let Err(rollback) = targets::restore_deployed(
                            ws,
                            &done.agent,
                            done.project.as_deref(),
                            &done.after,
                            &done.before,
                        ) {
                            failures.push(format!("{}: {rollback:#}", done.agent.skills_dir));
                        }
                    }
                    failures.extend(restore_archives(&moved));
                    return if failures.is_empty() {
                        Err(error)
                    } else {
                        Err(error
                            .context(format!("Rollback needs attention: {}", failures.join("; "))))
                    };
                }
            }
        }
        for (_, backup) in &moved {
            messages.push(format!(
                "Archived agent-owned entry to {}",
                backup.display()
            ));
        }
        let intent = if moved.is_empty() {
            (!intents.is_empty()).then_some(crate::history::Intent::Group(intents))
        } else {
            Some(crate::history::Intent::OneWay {
                what: messages.join("; "),
            })
        };
        Ok((messages.join("; "), intent))
    }
}
