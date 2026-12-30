//! Ordinary deployments have two fixed destinations. Advanced per-agent
//! deployments keep the existing conflict choices and configuration.
use super::deploy::{self, Action};
use crate::{
    Workspace,
    bundle::{self, Bundle},
    paths,
    skill::SkillDoc,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Skills(Vec<String>),
    Bundle(String),
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Plan {
    pub project: Option<PathBuf>,
    pub destinations: Vec<PathBuf>,
    pub notices: Vec<String>,
    pub actions: Vec<Action>,
    #[serde(skip)]
    selection: Selection,
    #[serde(skip)]
    install: bool,
}

fn destinations(ws: &Workspace, project: Option<&Path>) -> Result<Vec<PathBuf>> {
    let base = match project {
        Some(dir) => dir.to_path_buf(),
        None => paths::home_dir().context("HOME is not set")?,
    };
    let base = fs::canonicalize(base).context("cannot resolve deployment base")?;
    ensure!(base.is_dir(), "expected a directory");
    let pair = [base.join(".agents/skills"), base.join(".claude/skills")];
    let mut result = vec![];
    for dir in &pair {
        paths::ensure_local_path(&base, dir)?;
        let parent = dir.parent().unwrap();
        ensure!(
            !parent.is_symlink(),
            "refusing linked parent {}",
            parent.display()
        );
        ensure!(
            !parent.try_exists()? || parent.is_dir(),
            "not a directory: {}",
            parent.display()
        );
        let physical = if dir.is_symlink() {
            let target = fs::canonicalize(dir)?;
            ensure!(
                pair.contains(&target),
                "{} is linked outside the destination pair",
                dir.display()
            );
            target
        } else {
            dir.clone()
        };
        ensure!(
            !physical.starts_with(&ws.root) && !ws.root.starts_with(&physical),
            "destination overlaps the Library"
        );
        ensure!(
            !physical.try_exists()? || physical.is_dir(),
            "not a directory: {}",
            physical.display()
        );
        if !result.contains(&physical) {
            result.push(physical);
        }
    }
    Ok(result)
}

/// Existing links to this Router entry in the Global pair, or in a project pair.
pub fn installed(ws: &Workspace, name: &str, project: Option<&Path>) -> Result<Vec<PathBuf>> {
    let target = fs::canonicalize(bundle::directory(&ws.root, name)?)?;
    Ok(destinations(ws, project)?
        .into_iter()
        .map(|dir| dir.join(name))
        .filter(|path| path.is_symlink() && fs::canonicalize(path).ok().as_ref() == Some(&target))
        .collect())
}

/// Global links plus the ones in the project this session looks at. Links in
/// other projects are not tracked.
pub fn linked(ws: &Workspace, name: &str) -> Vec<PathBuf> {
    let project = ws
        .inventory_project
        .clone()
        .or_else(|| ws.project.clone())
        .or_else(|| std::env::current_dir().ok());
    let mut links = installed(ws, name, None).unwrap_or_default();
    if let Some(dir) = project {
        links.extend(installed(ws, name, Some(&dir)).unwrap_or_default());
    }
    links.dedup();
    links
}

pub fn plan(
    ws: &Workspace,
    selection: Selection,
    project: Option<&Path>,
    install: bool,
) -> Result<Plan> {
    let project = project.map(fs::canonicalize).transpose()?;
    let destinations = destinations(ws, project.as_deref())?;
    let mut notices = vec![];
    if destinations.len() == 1 {
        notices.push(".agents/skills and .claude/skills share a directory. Change it once.".into());
    }
    let mut sources = BTreeMap::new();
    match &selection {
        Selection::Skills(keys) => {
            ensure!(!keys.is_empty(), "select at least one skill");
            for key in keys {
                super::require_key(key)?;
                let target = ws.skill_path(key);
                let name = SkillDoc::load(&target)?.name;
                if let Some(previous) = sources.insert(name.clone(), target.clone()) {
                    ensure!(
                        fs::canonicalize(previous)? == fs::canonicalize(target)?,
                        "multiple sources named {name}, choose a single Library key"
                    );
                }
            }
        }
        Selection::Bundle(name) => {
            let bundle = Bundle::open(&ws.root, name)?;
            let target = bundle::directory(&ws.root, name)?;
            if install {
                ensure!(SkillDoc::load(&target)?.name == *name, "entry name changed");
                let index = bundle.preview_index(&ws.root)?;
                ensure!(!index.members.is_empty(), "no available members");
                for key in index.unavailable.keys() {
                    notices.push(format!("{key} is unavailable. Restore or remove it."));
                }
                for member in index.members {
                    ensure!(
                        member.name != *name,
                        "bundle and member share the name {name}"
                    );
                    for dir in &destinations {
                        let path = dir.join(&member.name);
                        if crate::skill::valid_name(&member.name)
                            && (path.try_exists()? || path.is_symlink())
                        {
                            notices.push(format!(
                                "Already installed separately: {}. Leave it in place.",
                                path.display()
                            ));
                        }
                    }
                }
            }
            sources.insert(name.clone(), target);
        }
    }
    let mut actions = vec![];
    for dir in &destinations {
        let agent = paths::contract_tilde(dir);
        if install && !dir.exists() {
            actions.push(Action::Mkdir {
                agent: agent.clone(),
                path: dir.clone(),
            });
        }
        for (name, target) in &sources {
            let path = dir.join(name);
            let exists = path.is_symlink() || path.try_exists()?;
            if exists {
                ensure!(
                    path.is_symlink()
                        && fs::canonicalize(&path).ok().as_ref()
                            == Some(&fs::canonicalize(target)?),
                    "deployment conflict at {}. Existing entry kept",
                    path.display()
                );
            }
            if exists == install {
                notices.push(format!(
                    "{} already {}",
                    path.display(),
                    if install { "installed" } else { "absent" }
                ));
            } else if install {
                actions.push(Action::Link {
                    agent: agent.clone(),
                    skill: name.clone(),
                    path,
                    target: target.clone(),
                });
            } else {
                actions.push(Action::unlink(agent.clone(), name.clone(), path)?);
            }
        }
    }
    deploy::preflight(&actions)?;
    Ok(Plan {
        project,
        destinations,
        notices,
        actions,
        selection,
        install,
    })
}

impl Plan {
    pub fn lines(&self) -> Vec<String> {
        self.destinations
            .iter()
            .map(|path| format!("Target {}", path.display()))
            .chain(self.notices.iter().cloned())
            .chain(self.actions.iter().map(Action::describe))
            .collect()
    }

    pub fn apply(&self, ws: &Workspace) -> Result<String> {
        let fresh = plan(
            ws,
            self.selection.clone(),
            self.project.as_deref(),
            self.install,
        )?;
        ensure!(*self == fresh, "deployment changed, preview again");
        let mut journal = vec![];
        for action in &self.actions {
            if let Err(error) = self.step(ws, action, &mut journal) {
                let mut failures = vec![];
                for undo in journal.iter().rev() {
                    let result = match undo {
                        Action::Link { path, target, .. } => {
                            symlink(target, path).map_err(Into::into)
                        }
                        Action::Mkdir { path, .. } => fs::remove_dir(path).map_err(Into::into),
                        _ => deploy::apply(std::slice::from_ref(undo)).map(|_| ()),
                    };
                    if let Err(e) = result {
                        failures.push(format!("{}: {e}", undo.describe()));
                    }
                }
                if failures.is_empty() {
                    bail!("{error:#}. Rolled back this operation");
                }
                bail!(
                    "{error:#}. Partial rollback, review {}",
                    failures.join(", ")
                );
            }
        }
        Ok(deploy::summarize(&self.actions))
    }

    fn step(&self, ws: &Workspace, action: &Action, journal: &mut Vec<Action>) -> Result<()> {
        ensure!(
            destinations(ws, self.project.as_deref())? == self.destinations,
            "destination changed"
        );
        match action {
            Action::Mkdir { agent, path } => {
                for dir in [path.parent().unwrap(), path] {
                    if !dir.try_exists()? {
                        fs::create_dir(dir)
                            .with_context(|| format!("creating {}", dir.display()))?;
                        journal.push(Action::Mkdir {
                            agent: agent.clone(),
                            path: dir.into(),
                        });
                    }
                }
            }
            Action::Link {
                agent,
                skill,
                path,
                target,
            } => {
                // symlink fails on EEXIST, including a race after preflight.
                symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                journal.push(Action::unlink(agent.clone(), skill.clone(), path.clone())?);
            }
            Action::Unlink {
                agent,
                skill,
                path,
                target,
                ..
            } => {
                if deploy::apply(std::slice::from_ref(action))? > 0 {
                    journal.push(Action::Link {
                        agent: agent.clone(),
                        skill: skill.clone(),
                        path: path.clone(),
                        target: target.clone(),
                    });
                }
            }
            _ => unreachable!("only link changes are planned"),
        }
        Ok(())
    }
}
