//! Check file identities for this bundle alone. Cache misses read up to the
//! closing frontmatter delimiter. Only an explicit load reads a body.
use super::{Bundle, checked, in_branch};
use crate::{meta::MetaStore, ops, paths, read_cache::Identity, skill};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Member {
    pub key: String,
    pub aliases: BTreeSet<String>,
    pub branches: BTreeSet<String>,
    pub name: String,
    pub description: String,
    /// The Library tags and note. Matching reads them, so they can carry
    /// search words the description lacks, such as terms in another language.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub path: PathBuf,
}

#[derive(Debug, Default, Serialize)]
pub struct Index {
    pub members: Vec<Member>,
    pub unavailable: BTreeMap<String, String>,
    pub refreshed: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Header {
    name: String,
    description: String,
    path: PathBuf,
    identity: Identity,
}
type Cache = BTreeMap<String, Header>;

/// Never use cached paths for file access. An alias must still resolve to a
/// real Library source and cannot target another generated entry.
pub fn source(root: &Path, key: &str) -> Result<PathBuf> {
    ops::require_key(key)?;
    let file = fs::canonicalize(root.join(key).join(skill::SKILL_FILE))?;
    let relative = file
        .strip_prefix(root)
        .context("source is outside the Library")?;
    let parent = relative
        .parent()
        .and_then(Path::to_str)
        .context("invalid source path")?;
    ensure!(
        relative.file_name() == Some(skill::SKILL_FILE.as_ref())
            && crate::repository::valid_id(parent),
        "expected a Library SKILL.md"
    );
    ensure!(file.is_file(), "missing source file");
    Ok(file)
}

fn metadata(text: &str) -> Result<(String, String)> {
    let (mut fields, _) = skill::split_frontmatter(text)?;
    let name = fields.remove("name").context("missing name")?;
    // Plugin-qualified names are metadata only. They never become filenames.
    ensure!(
        !name.trim().is_empty() && !name.chars().any(char::is_control),
        "invalid name"
    );
    Ok((name, fields.remove("description").unwrap_or_default()))
}

fn header(path: PathBuf, previous: Option<&Header>) -> Result<(Header, bool)> {
    let identity = Identity::new(&fs::metadata(&path)?);
    if let Some(old) = previous
        && old.identity == identity
        && old.path == path
    {
        return Ok((old.clone(), false));
    }
    let mut reader = BufReader::new(fs::File::open(&path)?);
    let mut text = String::new();
    loop {
        let start = text.len();
        if reader.read_line(&mut text)? == 0 {
            break;
        }
        if text[start..].trim_end() == "---" {
            if start > 0 {
                break;
            }
        } else {
            ensure!(start > 0, "missing YAML frontmatter");
        }
    }
    let (name, description) = metadata(&text)?;
    ensure!(
        identity == Identity::new(&fs::metadata(&path)?),
        "source changed while indexing, retry"
    );
    Ok((
        Header {
            identity,
            name,
            description,
            path,
        },
        true,
    ))
}

impl Bundle {
    pub(super) fn cache_path(root: &Path, name: &str) -> Result<PathBuf> {
        ensure!(skill::valid_name(name), "invalid bundle name");
        checked(
            root,
            &[paths::META_DIR, ".bundle-cache", &format!("{name}.json")],
        )
    }

    pub fn index_path(&self, root: &Path) -> Result<PathBuf> {
        Self::cache_path(root, &self.name)
    }

    pub fn index(&self, root: &Path, force: bool) -> Result<Index> {
        self.build_index(root, force, true)
    }

    pub(crate) fn preview_index(&self, root: &Path) -> Result<Index> {
        self.build_index(root, false, false)
    }

    fn build_index(&self, root: &Path, force: bool, persist: bool) -> Result<Index> {
        let file = self.index_path(root)?;
        let old: Cache = if force {
            Cache::new()
        } else {
            fs::read(&file)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default()
        };
        let mut result = Index::default();
        let mut cache = Cache::new();
        let mut by_path = BTreeMap::<PathBuf, Member>::new();
        // Tags and notes change without touching SKILL.md, so they stay out
        // of the cache. Each metadata document is parsed once per build.
        let tags = crate::config::Config::load(root).map(|config| config.tags);
        let tags = tags.unwrap_or_default();
        let store = MetaStore::new(root);
        let mut documents = BTreeMap::new();
        let mut note = |key: &str| {
            let path = store.path(key);
            documents
                .entry(path.clone())
                .or_insert_with(|| MetaStore::read_value(&path).ok())
                .as_ref()
                .and_then(|doc| MetaStore::decode_skill(&doc.value, key).ok().flatten())
                .and_then(|meta| meta.note)
                .unwrap_or_default()
        };
        for (branch, keys) in &self.branches {
            for key in keys {
                let path = match source(root, key) {
                    Ok(path) => path,
                    Err(e) => {
                        result.unavailable.insert(key.clone(), format!("{e:#}"));
                        continue;
                    }
                };
                if let Some(member) = by_path.get_mut(&path) {
                    member.branches.insert(branch.clone());
                    if key != &member.key {
                        member.aliases.insert(key.clone());
                    }
                    continue;
                }
                match header(path.clone(), old.get(key)) {
                    Ok((data, changed)) => {
                        result.refreshed += usize::from(changed);
                        by_path.insert(
                            path.clone(),
                            Member {
                                key: key.clone(),
                                aliases: BTreeSet::new(),
                                branches: BTreeSet::from([branch.clone()]),
                                name: data.name.clone(),
                                description: data.description.clone(),
                                tags: tags
                                    .iter()
                                    .filter(|tag| tag.skills.contains(key))
                                    .map(|tag| tag.name.clone())
                                    .collect(),
                                note: note(key),
                                path,
                            },
                        );
                        cache.insert(key.clone(), data);
                    }
                    Err(e) => {
                        result.unavailable.insert(key.clone(), format!("{e:#}"));
                    }
                }
            }
        }
        result.members = by_path.into_values().collect();
        if persist
            && (force || cache != old || !file.exists())
            && let Err(e) = super::publish(&file, &serde_json::to_vec_pretty(&cache)?)
        {
            crate::warnings::push(format!("using in-memory bundle index: {e:#}"));
        }
        Ok(result)
    }

    pub fn load(&self, root: &Path, key: &str) -> Result<(PathBuf, String)> {
        ensure!(
            self.branches.values().any(|keys| keys.contains(key)),
            "key is not a bundle member"
        );
        let path = source(root, key)?;
        let text = fs::read_to_string(&path)?;
        metadata(&text)?;
        Ok((path, text))
    }

    /// Only the next level, with distinct descendant key counts.
    pub fn children(&self, branch: &str) -> BTreeMap<String, usize> {
        let mut children = BTreeMap::<String, BTreeSet<&String>>::new();
        for (path, keys) in &self.branches {
            if in_branch(path, branch) && path != branch {
                let rest = path[branch.len()..].trim_start_matches('/');
                let child = rest.split('/').next().unwrap_or_default();
                let full = if branch.is_empty() {
                    child.into()
                } else {
                    format!("{branch}/{child}")
                };
                children.entry(full).or_default().extend(keys);
            }
        }
        children.into_iter().map(|(k, s)| (k, s.len())).collect()
    }
}
