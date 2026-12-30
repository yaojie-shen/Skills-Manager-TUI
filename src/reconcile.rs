//! Read-only reconciliation of the skills root, its metadata and every agent
//! directory. Scanning never writes anything.
//! Repository metadata and skill documents use a short-lived ordered pool of
//! at most 32 workers, each claiming batches of four reads. Workspace inventory
//! may reuse unchanged parsed documents; direct scans and mutation preflight
//! remain fresh. The optional read cache never covers baseline/shadow hashes.
//! Baseline hashes share one bounded pool of at most 32 workers across directory
//! discovery and file batches; completed hashes are reused only within this scan.

use crate::config::{AgentConfig, Config};
use crate::hash::{hash_directories, hash_directory};
use crate::meta::{MetaStore, SkillMeta};
use crate::skill::SkillDoc;
use crate::util::{is_symlink, link_target_abs, valid_skill_key};
use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub mod watch;

/// Shared health categories for CLI reports and the Health screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HealthClass {
    Fault,
    Review,
    Independent,
}
impl SkillStatus {
    pub fn health_class(&self) -> Option<HealthClass> {
        match self {
            Self::Repository | Self::Local => None,
            Self::Unchecked | Self::Modified | Self::Renamed { .. } => Some(HealthClass::Review),
            _ => Some(HealthClass::Fault),
        }
    }
}
impl EntryState {
    pub fn health_class(&self) -> Option<HealthClass> {
        match self {
            Self::Deployed => None,
            Self::Broken { .. } => Some(HealthClass::Fault),
            Self::Shadow { .. } => Some(HealthClass::Review),
            Self::Foreign { .. } | Self::AgentOnly => Some(HealthClass::Independent),
        }
    }
}
impl AgentDirMode {
    pub fn health_class(&self) -> Option<HealthClass> {
        match self {
            Self::Missing => Some(HealthClass::Review),
            Self::ReadOnly { .. } => Some(HealthClass::Review),
            Self::Real => None,
        }
    }
}

/// State of a skill relative to its metadata (§7.2).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SkillStatus {
    Local,
    Repository,
    /// Present remote skill whose local content has not been verified, or could
    /// not be read during verification.
    Unchecked,
    MissingBaseline,
    Modified,
    MissingSource,
    Missing,
    Renamed {
        to: String,
    },
    Invalid {
        reason: String,
    },
    CorruptMeta {
        error: String,
    },
}

impl SkillStatus {
    pub fn label(&self) -> &'static str {
        match self {
            SkillStatus::Local => "local",
            SkillStatus::Repository => "repository",
            SkillStatus::Unchecked => "unchecked",
            SkillStatus::MissingBaseline => "missing-baseline",
            SkillStatus::Modified => "modified",
            SkillStatus::MissingSource => "missing-source",
            SkillStatus::Missing => "missing",
            SkillStatus::Renamed { .. } => "renamed?",
            SkillStatus::Invalid { .. } => "invalid",
            SkillStatus::CorruptMeta { .. } => "corrupt-meta",
        }
    }
    pub fn is_healthy(&self) -> bool {
        matches!(self, SkillStatus::Local | SkillStatus::Repository)
    }
    /// Safe to show in ordinary Library browsing even when content verification
    /// has been deferred. Health still treats `Unchecked` as review work.
    pub fn is_browsable(&self) -> bool {
        self.is_healthy() || matches!(self, SkillStatus::Unchecked)
    }
    /// Skill directory exists with a readable SKILL.md.
    pub fn is_present(&self) -> bool {
        matches!(
            self,
            SkillStatus::Local
                | SkillStatus::Repository
                | SkillStatus::Unchecked
                | SkillStatus::MissingBaseline
                | SkillStatus::Modified
                | SkillStatus::MissingSource
                | SkillStatus::CorruptMeta { .. }
        )
    }
}

/// How a skill shows up in one agent's directory.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeployState {
    /// Symlink into the skills root (or the whole agent dir is linked).
    Deployed,
    NotDeployed,
    /// Real directory or copy in the agent dir with the same name.
    Shadow {
        same_content: bool,
    },
    /// Symlink to somewhere outside the root.
    Foreign,
    /// Symlink whose target no longer exists.
    Broken,
    /// Agent directory does not exist.
    NoAgentDir,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillRecord {
    pub key: String,
    pub path: PathBuf,
    pub status: SkillStatus,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(skip)]
    pub body: Option<String>,
    #[serde(skip)]
    pub document: Option<SkillDoc>,
    pub external: bool,
    pub tags: Vec<String>,
    /// Computed package membership from this snapshot's preset index.
    pub presets: Vec<String>,
    pub note: Option<String>,
    pub source: Option<crate::meta::Source>,
    /// Display identity from this snapshot's source metadata, independent of storage keys.
    pub source_name: Option<String>,
    /// Calculated only when needed for baseline, rename, or shadow comparison.
    pub current_hash: Option<String>,
    pub baseline_hash: Option<String>,
    /// agent key -> state
    pub deploy: BTreeMap<String, DeployState>,
    #[serde(skip)]
    pub meta: Option<SkillMeta>,
}

impl SkillRecord {
    pub fn source_display_name(&self) -> Option<&str> {
        self.source_name.as_deref()
    }

    pub fn source_kind(&self) -> &'static str {
        if self
            .source
            .as_ref()
            .is_some_and(crate::meta::Source::is_remote)
            || crate::repository::alias_of(&self.key).is_some()
        {
            "repository"
        } else {
            "local"
        }
    }

    pub fn deployment_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn deployed_to(&self) -> Vec<&str> {
        self.deploy
            .iter()
            .filter(|(_, s)| **s == DeployState::Deployed)
            .map(|(k, _)| k.as_str())
            .collect()
    }
}

/// Shape of an agent's skills directory (§7.4).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentDirMode {
    /// Directory does not exist.
    Missing,
    /// The configured path is not an independent directory that can be managed safely.
    ReadOnly {
        reason: String,
        resolved: Option<PathBuf>,
    },
    /// A real directory containing per-skill entries.
    Real,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EntryState {
    Deployed,
    Broken { target: PathBuf },
    Foreign { target: PathBuf },
    Shadow { same_content: bool },
    AgentOnly,
}

impl EntryState {
    pub fn label(&self) -> &'static str {
        match self {
            EntryState::Deployed => "deployed",
            EntryState::Broken { .. } => "broken",
            EntryState::Foreign { .. } => "foreign",
            EntryState::Shadow { .. } => "shadow",
            EntryState::AgentOnly => "agent-only",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentReport {
    pub key: String,
    pub name: String,
    pub skills_dir: PathBuf,
    pub mode: AgentDirMode,
    /// entry name -> state (only for `Real`).
    pub entries: BTreeMap<String, EntryState>,
    /// Successfully parsed skills; invalid entries remain in `entries` for Health.
    #[serde(skip)]
    pub documents: BTreeMap<String, crate::skill::SkillDoc>,
    /// Exact entry paths awaiting the best-effort fallback document read.
    #[serde(skip)]
    pending_documents: Vec<(String, PathBuf)>,
    /// Canonical target for entries classified as deployed, keyed by entry name.
    #[serde(skip)]
    deployed_targets: BTreeMap<String, PathBuf>,
}

impl AgentReport {
    pub fn valid_count(&self, pred: impl Fn(&EntryState) -> bool) -> usize {
        self.documents
            .keys()
            .filter(|key| self.entries.get(*key).is_some_and(&pred))
            .count()
    }
    pub fn count(&self, pred: impl Fn(&EntryState) -> bool) -> usize {
        self.entries.values().filter(|s| pred(s)).count()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub root: PathBuf,
    pub skills: Vec<SkillRecord>,
    pub agents: Vec<AgentReport>,
    pub presets: crate::preset::PresetIndex,
    pub repositories: BTreeMap<String, crate::repository::Repository>,
}

impl Snapshot {
    pub fn get(&self, key: &str) -> Option<&SkillRecord> {
        self.skills.iter().find(|s| s.key == key)
    }
    pub fn agent(&self, key: &str) -> Option<&AgentReport> {
        self.agents.iter().find(|a| a.key == key)
    }
    pub fn all_tags(&self) -> BTreeMap<String, usize> {
        let mut m = BTreeMap::new();
        for s in &self.skills {
            for t in &s.tags {
                *m.entry(t.clone()).or_insert(0) += 1;
            }
        }
        m
    }
}

/// Scan the root and every agent. Pure read.
pub fn scan(root: &Path, config: &Config) -> Result<Snapshot> {
    scan_inventory(
        root,
        config,
        &mut hash_directory,
        Verification::All,
        true,
        None,
    )
}

/// Read Library and deployment inventory without verifying remote baselines or
/// inferring content-based renames. Shadow copies are still compared freshly.
pub fn inventory(root: &Path, config: &Config) -> Result<Snapshot> {
    scan_inventory(
        root,
        config,
        &mut hash_directory,
        Verification::None,
        true,
        None,
    )
}

/// Inventory backed by the Workspace's process-local document cache.
pub(crate) fn inventory_cached(
    root: &Path,
    config: &Config,
    cache: &crate::read_cache::ReadCache,
) -> Result<Snapshot> {
    scan_inventory(
        root,
        config,
        &mut hash_directory,
        Verification::None,
        true,
        Some(cache),
    )
}

/// Verify only the selected remote skills. Other present remote skills remain
/// `Unchecked`; content-based rename inference is reserved for a full scan.
pub fn scan_selected(root: &Path, config: &Config, keys: &[String]) -> Result<Snapshot> {
    let keys: std::collections::HashSet<&str> = keys.iter().map(String::as_str).collect();
    scan_inventory(
        root,
        config,
        &mut hash_directory,
        Verification::Selected(&keys),
        true,
        None,
    )
}

/// Refresh deployment reports against an existing library snapshot. Scope browsing
/// does not need to reread every SKILL.md or hash every tracked source. Shadow
/// copies still get fresh comparisons; hashes are shared only within this call.
pub fn rescope(snapshot: &Snapshot, destinations: &[AgentConfig]) -> Result<Snapshot> {
    let mut records: BTreeMap<_, _> = snapshot
        .skills
        .iter()
        .map(|r| (r.key.clone(), r.clone()))
        .collect();
    let index = ScanIndex::new(&records);
    let mut hashes = HashMap::new();
    let mut agents = Vec::with_capacity(destinations.len());
    for agent in destinations {
        agents.push(scan_agent(
            &snapshot.root,
            agent,
            &index,
            &mut hashes,
            &mut hash_directory,
        )?);
    }
    load_agent_documents(&mut agents, true, None);
    for record in records.values_mut() {
        record.deploy.clear();
        for agent in &agents {
            record
                .deploy
                .insert(agent.key.clone(), deploy_state(agent, record, &index));
        }
    }
    Ok(Snapshot {
        root: snapshot.root.clone(),
        skills: records.into_values().collect(),
        agents,
        presets: snapshot.presets.clone(),
        repositories: snapshot.repositories.clone(),
    })
}

fn parallel_hashes(paths: &[PathBuf]) -> HashMap<PathBuf, Option<String>> {
    paths
        .iter()
        .cloned()
        .zip(hash_directories(paths, 32).into_iter().map(Result::ok))
        .collect()
}

// Cache only within this scan: a later scan must observe every content change.
fn cached_hash(
    path: &Path,
    hashes: &mut HashMap<PathBuf, Option<String>>,
    hash: &mut dyn FnMut(&Path) -> Result<String>,
) -> Option<String> {
    hashes
        .entry(path.to_path_buf())
        .or_insert_with(|| hash(path).ok())
        .clone()
}

/// Fresh inventory for link planning. Baseline/rename statuses are not verified:
/// use `scan` for display, health checks and content updates. Shadow comparisons
/// and actual destination inspection remain fresh, including before mutations.
pub fn scan_for_links(root: &Path, config: &Config) -> Result<Snapshot> {
    scan_inventory(
        root,
        config,
        &mut hash_directory,
        Verification::None,
        true,
        None,
    )
}

#[cfg(test)]
fn scan_with_hash(
    root: &Path,
    config: &Config,
    hash: &mut dyn FnMut(&Path) -> Result<String>,
) -> Result<Snapshot> {
    scan_inventory(root, config, hash, Verification::All, false, None)
}

#[derive(Clone, Copy)]
enum Verification<'a> {
    None,
    All,
    Selected(&'a std::collections::HashSet<&'a str>),
}

/// Use the directory stream's cached type for ordinary entries. Symlink
/// directories retain the previous follow-target behavior, and a transient
/// `file_type` error falls back to the same best-effort path check.
fn entry_is_dir(entry: &std::fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(file_type) if file_type.is_symlink() => entry.path().is_dir(),
        Ok(file_type) => file_type.is_dir(),
        Err(_) => entry.path().is_dir(),
    }
}

impl Verification<'_> {
    fn includes(self, key: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Selected(keys) => keys.contains(key),
        }
    }

    fn is_full(self) -> bool {
        matches!(self, Self::All)
    }
}

fn scan_inventory(
    root: &Path,
    config: &Config,
    hash: &mut dyn FnMut(&Path) -> Result<String>,
    verification: Verification<'_>,
    parallel: bool,
    cache: Option<&crate::read_cache::ReadCache>,
) -> Result<Snapshot> {
    let mut hashes = HashMap::new();
    // Compare canonical symlink targets with a canonical root, including when
    // this public function is called directly instead of through Workspace.
    let root = crate::paths::resolve_root(Some(root))?;
    let root = root.as_path();
    let store = MetaStore::new(root);
    let metadata = store.inventory(parallel, cache)?;
    let repositories: BTreeMap<_, _> = metadata
        .repositories
        .into_iter()
        .map(|repository| (repository.alias.clone(), repository))
        .collect();
    let mut records: BTreeMap<String, SkillRecord> = BTreeMap::new();

    // Preserve flat local skills; repository skill identities are relative paths.
    let mut discovered = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_skill_key(&name) || !entry_is_dir(&entry) {
            continue;
        }
        if name == "local" && !entry.path().join("SKILL.md").exists() && !is_symlink(&entry.path())
        {
            // Arbitrarily nested local categories; stop at each skill boundary.
            for node in walkdir::WalkDir::new(entry.path())
                .min_depth(1)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || (valid_skill_key(&e.file_name().to_string_lossy())
                            && !e
                                .path()
                                .parent()
                                .is_some_and(|p| p.join("SKILL.md").is_file()))
                })
            {
                let node = node?;
                if node.file_type().is_symlink() && node.path().join("SKILL.md").is_file() {
                    discovered.push((
                        node.path()
                            .strip_prefix(root)?
                            .to_string_lossy()
                            .into_owned(),
                        node.path().to_path_buf(),
                    ));
                    continue;
                }
                if !node.file_type().is_dir() {
                    continue;
                }
                let has_children = std::fs::read_dir(node.path())?.any(|e| {
                    e.is_ok_and(|e| {
                        e.file_type().is_ok_and(|t| {
                            t.is_dir() || (t.is_symlink() && e.path().join("SKILL.md").is_file())
                        })
                    })
                });
                if node.path().join("SKILL.md").exists() || !has_children {
                    discovered.push((
                        node.path()
                            .strip_prefix(root)?
                            .to_string_lossy()
                            .into_owned(),
                        node.path().to_path_buf(),
                    ));
                }
            }
            continue;
        }
        if name == "repos" && !entry.path().join("SKILL.md").exists() && !is_symlink(&entry.path())
        {
            for repo in std::fs::read_dir(entry.path())? {
                let repo = repo?;
                if !repo.file_type()?.is_dir()
                    || !valid_skill_key(&repo.file_name().to_string_lossy())
                {
                    continue;
                }
                for skill in std::fs::read_dir(repo.path())? {
                    let skill = skill?;
                    if entry_is_dir(&skill) && valid_skill_key(&skill.file_name().to_string_lossy())
                    {
                        discovered.push((
                            skill
                                .path()
                                .strip_prefix(root)?
                                .to_string_lossy()
                                .to_string(),
                            skill.path(),
                        ));
                    }
                }
            }
        } else {
            discovered.push((name, entry.path()));
        }
    }
    // Parse every discovered document once. Per-skill aliases into repository
    // storage are deployments, not second skills.
    let loaded_documents = crate::scan_io::map_ordered(&discovered, parallel, |(_, path)| {
        SkillDoc::load_cached(path, cache).map_err(|error| error.to_string())
    });
    let mut documents: HashMap<PathBuf, Result<SkillDoc, String>> = discovered
        .iter()
        .map(|(_, path)| path.clone())
        .zip(loaded_documents)
        .collect();
    let aliases: std::collections::BTreeSet<PathBuf> = discovered
        .iter()
        .filter(|(key, _)| key.contains('/'))
        .filter_map(|(_, path)| {
            let alias = documents
                .get(path)
                .and_then(|doc| doc.as_ref().ok())
                .map(|doc| root.join(&doc.name))?;
            (is_symlink(&alias)
                && std::fs::canonicalize(&alias).ok() == std::fs::canonicalize(path).ok())
            .then_some(alias)
        })
        .collect();
    for (name, path) in discovered {
        if aliases.contains(&path) {
            continue;
        }
        let external = is_symlink(&path);
        let (status, doc) = match documents.remove(&path).expect("discovered document parsed") {
            Ok(doc) => (SkillStatus::MissingSource, Some(doc)),
            Err(reason) => (SkillStatus::Invalid { reason }, None),
        };
        records.insert(
            name.clone(),
            SkillRecord {
                key: name,
                path,
                status,
                name: doc.as_ref().map(|d| d.name.clone()),
                description: doc
                    .as_ref()
                    .map(|d| d.description.trim().to_string())
                    .filter(|d| !d.is_empty()),
                body: doc.as_ref().map(|d| d.body.clone()),
                document: doc,
                external,
                tags: Vec::new(),
                presets: Vec::new(),
                note: None,
                source: None,
                source_name: None,
                current_hash: None,
                baseline_hash: None,
                deploy: BTreeMap::new(),
                meta: None,
            },
        );
    }

    // 2. Metadata files.
    for (key, meta) in metadata.skills {
        match meta {
            Ok(Some(meta)) => {
                let rec = records.entry(key.clone()).or_insert_with(|| SkillRecord {
                    key: key.clone(),
                    path: root.join(&key),
                    status: SkillStatus::Missing,
                    name: None,
                    description: None,
                    body: None,
                    document: None,
                    external: false,
                    tags: Vec::new(),
                    presets: Vec::new(),
                    note: None,
                    source: None,
                    source_name: None,
                    current_hash: None,
                    baseline_hash: None,
                    deploy: BTreeMap::new(),
                    meta: None,
                });

                rec.note = meta.note.clone();
                rec.source = meta.source.clone();
                rec.baseline_hash = meta.baseline.as_ref().map(|b| b.hash.clone());
                rec.meta = Some(meta);
            }
            Ok(None) => {}
            Err(e) => {
                let rec = records.entry(key.clone()).or_insert_with(|| SkillRecord {
                    key: key.clone(),
                    path: root.join(&key),
                    status: SkillStatus::Missing,
                    name: None,
                    description: None,
                    body: None,
                    document: None,
                    external: false,
                    tags: Vec::new(),
                    presets: Vec::new(),
                    note: None,
                    source: None,
                    source_name: None,
                    current_hash: None,
                    baseline_hash: None,
                    deploy: BTreeMap::new(),
                    meta: None,
                });
                rec.status = SkillStatus::CorruptMeta {
                    error: format!("{e:#}"),
                };
            }
        }
    }

    // The caller supplies one validated configuration snapshot, including any
    // explicit scope overrides. Do not mix its options with a second file read.
    let mut references: Vec<String> = config
        .tags
        .iter()
        .filter(|_| config.tags_enabled)
        .flat_map(|tag| tag.skills.clone())
        .collect();
    let presets = crate::preset::PresetIndex::new(
        crate::preset::PresetStore::new(root).list_with_cache(cache)?,
    );
    references.extend(presets.by_skill.keys().cloned());
    for key in references {
        if !crate::repository::valid_id(&key) {
            continue;
        }
        records.entry(key.clone()).or_insert_with(|| SkillRecord {
            key: key.clone(),
            path: root.join(&key),
            status: SkillStatus::Missing,
            name: None,
            description: None,
            body: None,
            document: None,
            external: false,
            tags: Vec::new(),
            presets: Vec::new(),
            note: None,
            source: None,
            source_name: None,
            current_hash: None,
            baseline_hash: None,
            deploy: BTreeMap::new(),
            meta: None,
        });
    }

    for rec in records.values_mut() {
        rec.source_name = crate::repository::alias_of(&rec.key)
            .and_then(|alias| repositories.get(alias))
            .map(crate::repository::Repository::display_name)
            .or_else(|| match &rec.source {
                Some(crate::meta::Source::Git { url, .. }) => Some(
                    crate::repository::default_display_name(crate::meta::SourceKind::Git, url),
                ),
                Some(crate::meta::Source::Archive { url, .. }) => Some(
                    crate::repository::default_display_name(crate::meta::SourceKind::Archive, url),
                ),
                _ => crate::repository::alias_of(&rec.key).map(|_| "Unregistered source".into()),
            });
        if rec.status == SkillStatus::MissingSource
            && crate::repository::alias_of(&rec.key).is_none()
            && !rec
                .source
                .as_ref()
                .is_some_and(crate::meta::Source::is_remote)
        {
            rec.status = SkillStatus::Local;
        }
    }

    for rec in records.values_mut() {
        rec.tags = if config.tags_enabled {
            config.skill_tags(&rec.key)
        } else {
            Vec::new()
        };
        rec.presets = presets.by_skill.get(&rec.key).cloned().unwrap_or_default();
    }

    // Collect baseline work once, then share completed hashes with agent/shadow
    // comparisons. Limit concurrency to avoid an unbounded disk/FD fan-out.
    if parallel {
        let paths: Vec<_> = records
            .values()
            .filter(|r| {
                r.status == SkillStatus::MissingSource
                    && r.source
                        .as_ref()
                        .is_some_and(crate::meta::Source::is_remote)
                    && verification.includes(&r.key)
            })
            .map(|r| r.path.clone())
            .collect();
        hashes.extend(parallel_hashes(&paths));
    }
    for rec in records.values_mut().filter(|r| {
        r.status == SkillStatus::MissingSource
            && r.source
                .as_ref()
                .is_some_and(crate::meta::Source::is_remote)
    }) {
        if verification.includes(&rec.key) {
            rec.current_hash = cached_hash(&rec.path, &mut hashes, hash);
        }
        rec.status = match (&rec.current_hash, &rec.baseline_hash) {
            (Some(cur), Some(base)) if cur == base => SkillStatus::Repository,
            (Some(_), Some(_)) => SkillStatus::Modified,
            _ if rec.baseline_hash.is_some() => SkillStatus::Unchecked,
            _ => SkillStatus::MissingBaseline,
        };
    }

    // 3. Only hash unidentified directories when a missing baseline needs rename candidates.
    // The candidates still have to be unique in both directions.
    if verification.is_full()
        && records
            .values()
            .any(|r| r.status == SkillStatus::Missing && r.baseline_hash.is_some())
    {
        for rec in records
            .values_mut()
            .filter(|r| r.status == SkillStatus::MissingSource)
        {
            rec.current_hash = cached_hash(&rec.path, &mut hashes, hash);
        }
    }
    let mut by_hash_candidates: HashMap<String, Vec<String>> = HashMap::new();
    for r in records.values() {
        if r.status == SkillStatus::MissingSource
            && let Some(h) = &r.current_hash
        {
            by_hash_candidates
                .entry(h.clone())
                .or_default()
                .push(r.key.clone());
        }
    }
    let mut by_hash_missing: HashMap<String, Vec<String>> = HashMap::new();
    for r in records.values() {
        if r.status == SkillStatus::Missing
            && let Some(h) = &r.baseline_hash
        {
            by_hash_missing
                .entry(h.clone())
                .or_default()
                .push(r.key.clone());
        }
    }
    let mut renames: Vec<(String, String)> = Vec::new();
    for (h, missing) in &by_hash_missing {
        if let Some(cands) = by_hash_candidates.get(h)
            && missing.len() == 1
            && cands.len() == 1
        {
            renames.push((missing[0].clone(), cands[0].clone()));
        }
    }
    for (old, new) in renames {
        if let Some(r) = records.get_mut(&old) {
            r.status = SkillStatus::Renamed { to: new };
        }
    }

    // 4. Agents. Build lookup tables once so each entry and record path is
    // canonicalized at most once during reconciliation.
    let index = ScanIndex::new(&records);
    let mut agents = if parallel {
        let (agents, agent_hashes) = scan_agents_parallel(root, &config.agents, &index, &hashes)?;
        hashes.extend(agent_hashes);
        agents
    } else {
        let mut agents = Vec::new();
        for agent in &config.agents {
            agents.push(scan_agent(root, agent, &index, &mut hashes, hash)?);
        }
        agents
    };
    load_agent_documents(&mut agents, parallel, cache);
    for rec in records.values_mut() {
        if rec.current_hash.is_none() {
            rec.current_hash = hashes.get(&rec.path).cloned().flatten();
        }
        for a in &agents {
            let state = deploy_state(a, rec, &index);
            rec.deploy.insert(a.key.clone(), state);
        }
    }

    Ok(Snapshot {
        root: root.to_path_buf(),
        skills: records.into_values().collect(),
        agents,
        presets,
        repositories,
    })
}

struct ScanIndex {
    by_name: HashMap<String, Vec<(String, PathBuf)>>,
    canonical_paths: HashMap<String, Option<PathBuf>>,
    documents: HashMap<String, SkillDoc>,
}

impl ScanIndex {
    fn new(records: &BTreeMap<String, SkillRecord>) -> Self {
        let mut by_name: HashMap<String, Vec<(String, PathBuf)>> = HashMap::new();
        let mut canonical_paths = HashMap::new();
        let mut documents = HashMap::new();
        for (key, record) in records {
            if let Some(name) = record.deployment_name() {
                by_name
                    .entry(name.to_string())
                    .or_default()
                    .push((key.clone(), record.path.clone()));
            }
            canonical_paths.insert(key.clone(), std::fs::canonicalize(&record.path).ok());
            if let Some(document) = &record.document {
                documents.insert(key.clone(), document.clone());
            }
        }
        Self {
            by_name,
            canonical_paths,
            documents,
        }
    }

    fn canonical_path(&self, record: &SkillRecord) -> Option<&PathBuf> {
        self.canonical_paths.get(&record.key)?.as_ref()
    }
}

type AgentScan = (Vec<AgentReport>, HashMap<PathBuf, Option<String>>);

fn scan_agents_parallel(
    root: &Path,
    agents: &[AgentConfig],
    index: &ScanIndex,
    verified: &HashMap<PathBuf, Option<String>>,
) -> Result<AgentScan> {
    if agents.is_empty() {
        return Ok((Vec::new(), HashMap::new()));
    }
    // Limit concurrent Agent scans to bound directory streams and open files.
    let workers = agents.len().min(2);
    let batches = std::thread::scope(|scope| {
        agents
            .chunks(agents.len().div_ceil(workers))
            .map(|chunk| {
                scope.spawn(move || {
                    let mut hashes = verified.clone();
                    let mut reports = Vec::with_capacity(chunk.len());
                    for agent in chunk {
                        reports.push(scan_agent(
                            root,
                            agent,
                            index,
                            &mut hashes,
                            &mut hash_directory,
                        )?);
                    }
                    Ok::<_, anyhow::Error>((reports, hashes))
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|job| job.join().expect("agent scan worker panicked"))
            .collect::<Result<Vec<_>>>()
    })?;
    let mut reports = Vec::with_capacity(agents.len());
    let mut hashes = HashMap::new();
    for (batch_reports, batch_hashes) in batches {
        reports.extend(batch_reports);
        hashes.extend(batch_hashes);
    }
    Ok((reports, hashes))
}

fn scan_agent(
    root: &Path,
    a: &AgentConfig,
    index: &ScanIndex,
    hashes: &mut HashMap<PathBuf, Option<String>>,
    hash: &mut dyn FnMut(&Path) -> Result<String>,
) -> Result<AgentReport> {
    let dir = a.skills_path();
    let normalized_dir = prospective_path(&dir);
    let mut report = AgentReport {
        key: a.key.clone(),
        name: a.display_name().to_string(),
        skills_dir: dir.clone(),
        mode: AgentDirMode::Missing,
        entries: BTreeMap::new(),
        documents: BTreeMap::new(),
        pending_documents: Vec::new(),
        deployed_targets: BTreeMap::new(),
    };
    if normalized_dir == root
        || normalized_dir.starts_with(root)
        || root.starts_with(&normalized_dir)
    {
        report.mode = AgentDirMode::ReadOnly {
            reason: "configured skills path overlaps the Library".into(),
            resolved: Some(normalized_dir),
        };
        return Ok(report);
    }
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(_) => return Ok(report),
    };
    if meta.file_type().is_symlink() {
        let target = link_target_abs(&dir);
        let resolved = std::fs::canonicalize(&dir).ok().or_else(|| target.clone());
        report.mode = AgentDirMode::ReadOnly {
            reason: "configured skills path is a symlink".into(),
            resolved,
        };
        return Ok(report);
    }
    if !meta.is_dir() {
        report.mode = AgentDirMode::ReadOnly {
            reason: "configured skills path is not a directory".into(),
            resolved: None,
        };
        return Ok(report);
    }
    let resolved = std::fs::canonicalize(&dir).ok();
    if resolved
        .as_deref()
        .is_none_or(|path| path == root || path.starts_with(root) || root.starts_with(path))
    {
        report.mode = AgentDirMode::ReadOnly {
            reason: "configured skills path overlaps the Library".into(),
            resolved,
        };
        return Ok(report);
    }
    report.mode = AgentDirMode::Real;
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => {
            report.mode = AgentDirMode::ReadOnly {
                reason: format!("cannot list {}: {e}", dir.display()),
                resolved,
            };
            return Ok(report);
        }
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let p = entry.path();
        let ft = entry.file_type()?;
        let state = if ft.is_symlink() {
            let target = link_target_abs(&p).unwrap_or_default();
            let resolved = std::fs::canonicalize(&p).ok();
            match resolved {
                None => EntryState::Broken { target },
                Some(res) => {
                    if let Some(key) = index.by_name.get(name.as_str()).and_then(|records| {
                        records.iter().find_map(|(key, _)| {
                            (index.canonical_paths.get(key).and_then(Option::as_ref) == Some(&res))
                                .then_some(key)
                        })
                    }) {
                        report.deployed_targets.insert(name.clone(), res);
                        if let Some(document) = index.documents.get(key) {
                            let mut document = document.clone();
                            document.key = name.clone();
                            document.path = p.clone();
                            document.external = true;
                            report.documents.insert(name.clone(), document);
                        }
                        EntryState::Deployed
                    } else if crate::bundle::directory(root, &name).is_ok_and(|dir| dir == res)
                        && crate::bundle::Bundle::open(root, &name).is_ok()
                    {
                        report.deployed_targets.insert(name.clone(), res);
                        EntryState::Deployed
                    } else if res.starts_with(root) {
                        // A managed target under a stale name is repaired explicitly.
                        EntryState::Foreign { target }
                    } else {
                        EntryState::Foreign { target }
                    }
                }
            }
        } else if ft.is_dir() {
            if let Some(records) = index.by_name.get(&name) {
                let local = cached_hash(&p, hashes, hash);
                let matched = records
                    .iter()
                    .find(|(_, path)| local.is_some() && local == cached_hash(path, hashes, hash));
                if let Some((key, _)) = matched
                    && let Some(Some(path)) = index.canonical_paths.get(key)
                {
                    report.deployed_targets.insert(name.clone(), path.clone());
                }
                EntryState::Shadow {
                    same_content: matched.is_some(),
                }
            } else if root.join(&name).is_dir() {
                EntryState::Shadow {
                    same_content: false,
                }
            } else {
                EntryState::AgentOnly
            }
        } else {
            continue;
        };
        if !report.documents.contains_key(&name) {
            report.pending_documents.push((name.clone(), p));
        }
        report.entries.insert(name, state);
    }
    Ok(report)
}

/// Load only documents that classification could not reuse from the Library.
/// Work is collected across every agent so one bounded pool serves the scan.
/// Keep this pool small to limit simultaneous document opens and tail latency.
fn load_agent_documents(
    agents: &mut [AgentReport],
    parallel: bool,
    cache: Option<&crate::read_cache::ReadCache>,
) {
    let pending: Vec<_> = agents
        .iter()
        .enumerate()
        .flat_map(|(agent_index, report)| {
            report
                .pending_documents
                .iter()
                .map(move |(name, path)| (agent_index, name.clone(), path.clone()))
        })
        .collect();
    let documents =
        crate::scan_io::map_ordered_with_limit(&pending, parallel, 2, |(_, _, path)| {
            SkillDoc::load_cached(path, cache).ok()
        });
    for ((agent_index, name, _), document) in pending.into_iter().zip(documents) {
        if let Some(document) = document {
            agents[agent_index]
                .documents
                .entry(name)
                .or_insert(document);
        }
    }
    for report in agents {
        report.pending_documents.clear();
    }
}

/// Resolve the nearest existing ancestor, then append the missing suffix.
/// This catches a not-yet-created Agent directory whose parent symlink points
/// into the Library before deployment has a chance to create it there.
fn prospective_path(path: &Path) -> PathBuf {
    let mut existing = path;
    while std::fs::symlink_metadata(existing).is_err() {
        let Some(parent) = existing.parent() else {
            return crate::util::normalize(path);
        };
        existing = parent;
    }
    let resolved = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    let suffix = path
        .strip_prefix(existing)
        .unwrap_or_else(|_| Path::new(""));
    crate::util::normalize(&resolved.join(suffix))
}

fn deploy_state(a: &AgentReport, record: &SkillRecord, index: &ScanIndex) -> DeployState {
    match &a.mode {
        AgentDirMode::Missing => DeployState::NoAgentDir,
        AgentDirMode::ReadOnly { .. } => DeployState::NotDeployed,
        AgentDirMode::Real => {
            let Some(name) = record.deployment_name() else {
                return DeployState::NotDeployed;
            };
            match a.entries.get(name) {
                None => DeployState::NotDeployed,
                Some(EntryState::Deployed) => {
                    if a.deployed_targets.get(name) == index.canonical_path(record) {
                        DeployState::Deployed
                    } else {
                        DeployState::NotDeployed
                    }
                }

                Some(EntryState::Broken { .. }) => DeployState::Broken,
                Some(EntryState::Foreign { .. }) => DeployState::Foreign,
                Some(EntryState::Shadow { same_content }) => DeployState::Shadow {
                    same_content: *same_content
                        && a.deployed_targets.get(name) == index.canonical_path(record),
                },
                Some(EntryState::AgentOnly) => DeployState::NotDeployed,
            }
        }
    }
}

#[cfg(test)]
mod scan_cost_tests {
    use super::*;
    use crate::meta::{Baseline, SkillMeta};

    fn skill(root: &Path, key: &str) -> PathBuf {
        named_skill(root, key, "example", "test", "Body\n")
    }

    fn named_skill(root: &Path, key: &str, name: &str, description: &str, body: &str) -> PathBuf {
        let path = root.join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn pooled_agent_documents_match_serial_and_refresh_on_rescope() {
        use std::os::unix::fs::symlink;

        let tmp = crate::ops::DownloadDir::new("agent-document-pool").unwrap();
        let root = tmp.path().join("root");
        let deployed = named_skill(&root, "one", "example", "central", "Central\n");
        named_skill(&root, "shadow-source", "shadow", "shadow", "Shadow\n");
        let external = named_skill(
            tmp.path(),
            "external",
            "foreign",
            "external one",
            "External one\n",
        );
        let agent = tmp.path().join("agent");
        named_skill(&agent, "agent-only", "agent-only", "agent", "Agent\n");
        named_skill(&agent, "shadow", "shadow", "shadow", "Shadow\n");
        std::fs::create_dir_all(agent.join("invalid")).unwrap();
        symlink(&deployed, agent.join("example")).unwrap();
        symlink(&external, agent.join("foreign")).unwrap();
        symlink(tmp.path().join("missing"), agent.join("broken")).unwrap();
        let config = Config {
            agents: vec![AgentConfig {
                key: "a".into(),
                name: "A".into(),
                skills_dir: agent.display().to_string(),
            }],
            ..Default::default()
        };

        let parallel = scan_inventory(
            &root,
            &config,
            &mut hash_directory,
            Verification::None,
            true,
            None,
        )
        .unwrap();
        let serial = scan_inventory(
            &root,
            &config,
            &mut hash_directory,
            Verification::None,
            false,
            None,
        )
        .unwrap();
        let signature = |report: &AgentReport| {
            report
                .documents
                .iter()
                .map(|(name, doc)| {
                    (
                        name.clone(),
                        doc.key.clone(),
                        doc.path.clone(),
                        doc.external,
                        doc.description.clone(),
                        doc.body.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let parallel_agent = parallel.agent("a").unwrap();
        let serial_agent = serial.agent("a").unwrap();
        assert_eq!(parallel_agent.entries, serial_agent.entries);
        assert_eq!(signature(parallel_agent), signature(serial_agent));
        assert_eq!(parallel_agent.documents.len(), 4);
        assert_eq!(parallel_agent.valid_count(|_| true), 4);
        assert_eq!(parallel_agent.entries["example"], EntryState::Deployed);
        assert!(matches!(
            parallel_agent.entries.get("foreign"),
            Some(EntryState::Foreign { .. })
        ));
        assert_eq!(
            parallel_agent.entries["shadow"],
            EntryState::Shadow { same_content: true }
        );
        assert_eq!(parallel_agent.entries["agent-only"], EntryState::AgentOnly);
        assert!(matches!(
            parallel_agent.entries.get("broken"),
            Some(EntryState::Broken { .. })
        ));
        assert!(!parallel_agent.documents.contains_key("broken"));
        assert!(!parallel_agent.documents.contains_key("invalid"));
        for (name, external) in [
            ("example", true),
            ("foreign", true),
            ("shadow", false),
            ("agent-only", false),
        ] {
            let document = &parallel_agent.documents[name];
            assert_eq!(document.key, name);
            assert_eq!(document.path, agent.join(name));
            assert_eq!(document.external, external);
        }

        named_skill(
            tmp.path(),
            "external",
            "foreign",
            "external two",
            "External two\n",
        );
        std::fs::remove_file(deployed.join("SKILL.md")).unwrap();
        let rescoped = rescope(&parallel, &config.agents).unwrap();
        let refreshed = &rescoped.agent("a").unwrap().documents["foreign"];
        assert_eq!(refreshed.description, "external two");
        assert_eq!(refreshed.body, "External two\n");
        assert_eq!(
            rescoped.agent("a").unwrap().documents["example"].description,
            "central"
        );
    }

    #[test]
    fn pooled_agent_documents_keep_first_successful_candidate_and_cached_document() {
        let tmp = crate::ops::DownloadDir::new("agent-document-collisions").unwrap();
        let first = named_skill(tmp.path(), "first/same", "first", "first", "First\n");
        let second = named_skill(tmp.path(), "second/same", "second", "second", "Second\n");
        let invalid = tmp.path().join("invalid/same");
        std::fs::create_dir_all(&invalid).unwrap();
        let cached_path = named_skill(tmp.path(), "cached/same", "cached", "cached", "Cached\n");
        let fallback = named_skill(
            tmp.path(),
            "fallback/same",
            "fallback",
            "fallback",
            "Fallback\n",
        );

        let report = |key: &str, pending_documents, documents| AgentReport {
            key: key.into(),
            name: key.into(),
            skills_dir: tmp.path().join(key),
            mode: AgentDirMode::Real,
            entries: BTreeMap::new(),
            documents,
            pending_documents,
            deployed_targets: BTreeMap::new(),
        };
        let mut cached_documents = BTreeMap::new();
        cached_documents.insert("same".into(), SkillDoc::load(&cached_path).unwrap());
        let mut agents = vec![
            report(
                "first-success",
                vec![
                    ("same".into(), first.clone()),
                    ("same".into(), second.clone()),
                ],
                BTreeMap::new(),
            ),
            report(
                "later-success",
                vec![("same".into(), invalid), ("same".into(), second.clone())],
                BTreeMap::new(),
            ),
            report("cached", vec![("same".into(), fallback)], cached_documents),
        ];

        load_agent_documents(&mut agents, true, None);

        assert_eq!(agents[0].documents["same"].path, first);
        assert_eq!(agents[0].documents["same"].description, "first");
        assert_eq!(agents[1].documents["same"].path, second);
        assert_eq!(agents[1].documents["same"].description, "second");
        assert_eq!(agents[2].documents["same"].path, cached_path);
        assert_eq!(agents[2].documents["same"].description, "cached");
        assert!(
            agents
                .iter()
                .all(|report| report.pending_documents.is_empty())
        );
    }

    #[cfg(unix)]
    #[test]
    fn cached_directory_entry_types_preserve_symlink_discovery() {
        use std::os::unix::fs::symlink;

        let tmp = crate::ops::DownloadDir::new("scan-entry-file-types").unwrap();
        let root = tmp.path().join("root");
        skill(&root, "repos/demo/real");
        let external_skill = skill(tmp.path(), "external-skill");
        symlink(&external_skill, root.join("flat-link")).unwrap();
        symlink(&external_skill, root.join("repos/demo/linked")).unwrap();
        std::fs::write(root.join("ordinary-file"), "ignored").unwrap();

        let external_repository = tmp.path().join("external-repository");
        skill(&external_repository, "hidden");
        symlink(&external_repository, root.join("repos/repository-link")).unwrap();

        let config = Config {
            agents: vec![],
            ..Default::default()
        };
        let snapshot = inventory(&root, &config).unwrap();
        assert!(snapshot.get("flat-link").is_some());
        assert!(snapshot.get("repos/demo/real").is_some());
        assert!(snapshot.get("repos/demo/linked").is_some());
        assert!(snapshot.get("ordinary-file").is_none());
        assert!(snapshot.get("repos/repository-link/hidden").is_none());
    }

    #[test]
    fn source_names_are_scanned_once_and_refresh_without_changing_skill_identity() {
        use crate::{meta::SourceKind, repository::Repository};
        let tmp = crate::ops::DownloadDir::new("source-display-names").unwrap();
        let mut ws = crate::Workspace::open(tmp.path()).unwrap();
        ws.config.agents.clear();
        for (alias, name, kind, url) in [
            (
                "larksuite--cli",
                None,
                SourceKind::Git,
                "https://github.com/larksuite/cli.git",
            ),
            (
                "skills-tar",
                Some("Merlin Skills"),
                SourceKind::Archive,
                "https://example.test/latest/skills.tar",
            ),
            (
                "legacy-archive",
                None,
                SourceKind::Archive,
                "https://example.test/latest/skills.tar",
            ),
        ] {
            let repository = Repository {
                alias: alias.into(),
                name: name.map(str::to_owned),
                kind,
                url: url.into(),
                branch: String::new(),
            };
            repository.save(&ws).unwrap();
            let key = format!("repos/{alias}/one");
            skill(&ws.root, &key);
            ws.meta
                .save(
                    &key,
                    &SkillMeta {
                        source: Some(repository.source("one", None)),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let first = ws.scan().unwrap();
        assert_eq!(first.repositories.len(), 3);
        assert_eq!(
            first
                .get("repos/larksuite--cli/one")
                .unwrap()
                .source_display_name(),
            Some("larksuite/cli")
        );
        let key = "repos/skills-tar/one";
        assert_eq!(
            first.get(key).unwrap().source_display_name(),
            Some("Merlin Skills")
        );
        assert_eq!(
            first
                .get("repos/legacy-archive/one")
                .unwrap()
                .source_display_name(),
            Some("Unnamed package")
        );
        Repository::rename(&ws, "skills-tar", "Training Tools").unwrap();
        let rescoped = rescope(&first, &[]).unwrap();
        assert_eq!(
            rescoped.get(key).unwrap().source_display_name(),
            Some("Merlin Skills")
        );
        assert_eq!(
            rescoped.repositories["skills-tar"].display_name(),
            "Merlin Skills"
        );
        let refreshed = ws.scan().unwrap();
        assert_eq!(
            refreshed.get(key).unwrap().source_display_name(),
            Some("Training Tools")
        );
        assert_eq!(
            first.get(key).unwrap().path,
            refreshed.get(key).unwrap().path
        );
        assert_eq!(
            first.get(key).unwrap().source,
            refreshed.get(key).unwrap().source
        );
    }

    #[test]
    fn link_planning_skips_unrelated_baselines_but_compares_shadow_contents() {
        let tmp = crate::ops::DownloadDir::new("link-scan-cost").unwrap();
        let root = tmp.path().join("root");
        let path = skill(&root, "one");
        let meta = SkillMeta {
            baseline: Some(Baseline {
                hash: hash_directory(&path).unwrap(),
                hash_algo: crate::hash::HASH_ALGO,
            }),
            ..Default::default()
        };
        MetaStore::new(&root).save("one", &meta).unwrap();
        std::fs::write(path.join("script.py"), "changed").unwrap();
        let mut config = Config {
            agents: vec![],
            ..Default::default()
        };
        let snap = scan_inventory(
            &root,
            &config,
            &mut |_| panic!("link planning must not hash unrelated baselines"),
            Verification::None,
            false,
            None,
        )
        .unwrap();
        assert!(snap.get("one").unwrap().status.is_present());
        assert!(snap.get("one").unwrap().current_hash.is_none());
        let agent = tmp.path().join("agent");
        skill(&agent, "example");
        config.agents.push(AgentConfig {
            key: "a".into(),
            name: "A".into(),
            skills_dir: agent.display().to_string(),
        });
        assert_eq!(
            scan_for_links(&root, &config)
                .unwrap()
                .get("one")
                .unwrap()
                .deploy["a"],
            DeployState::Shadow {
                same_content: false
            }
        );
        std::fs::write(agent.join("example/script.py"), "changed").unwrap();
        assert_eq!(
            scan_for_links(&root, &config)
                .unwrap()
                .get("one")
                .unwrap()
                .deploy["a"],
            DeployState::Shadow { same_content: true }
        );
        assert_eq!(
            scan(&root, &config).unwrap().get("one").unwrap().status,
            SkillStatus::Local
        );
    }

    #[test]
    fn parallel_scan_matches_serial_health_and_observes_later_content_changes() {
        let tmp = crate::ops::DownloadDir::new("parallel-scan").unwrap();
        let root = tmp.path();
        for i in 0..40 {
            let key = format!("repos/demo/skill-{i}");
            let path = skill(root, &key);
            std::fs::write(path.join("unique"), key.as_bytes()).unwrap();
            MetaStore::new(root)
                .save(
                    &key,
                    &SkillMeta {
                        source: Some(crate::meta::Source::Archive {
                            url: "https://example.com/demo.tar.gz".into(),
                            subpath: Some(format!("skill-{i}")),
                            revision: Some("sha256:archive-version".into()),
                        }),
                        baseline: Some(Baseline {
                            hash: hash_directory(&path).unwrap(),
                            hash_algo: crate::hash::HASH_ALGO,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        std::fs::rename(
            root.join("repos/demo/skill-0"),
            root.join("repos/demo/moved"),
        )
        .unwrap();
        std::fs::remove_dir_all(root.join("repos/demo/skill-1")).unwrap();
        let config = Config {
            agents: vec![],
            ..Default::default()
        };
        for body in ["edit one", "edit two, different bytes"] {
            std::fs::write(root.join("repos/demo/skill-2/unique"), body).unwrap();
            let parallel = scan(root, &config).unwrap();
            let serial = scan_with_hash(root, &config, &mut hash_directory).unwrap();
            assert_eq!(
                serde_json::to_value(&parallel).unwrap(),
                serde_json::to_value(&serial).unwrap()
            );
            assert_eq!(
                parallel.get("repos/demo/skill-2").unwrap().status,
                SkillStatus::Modified
            );
        }
    }

    #[test]
    fn inventory_defers_baselines_until_full_verification() {
        let tmp = crate::ops::DownloadDir::new("deferred-baselines").unwrap();
        let root = tmp.path();
        let clean = skill(root, "repos/demo/clean");
        let changed = skill(root, "repos/demo/changed");
        for (key, path) in [
            ("repos/demo/clean", &clean),
            ("repos/demo/changed", &changed),
        ] {
            MetaStore::new(root)
                .save(
                    key,
                    &SkillMeta {
                        source: Some(crate::meta::Source::Archive {
                            url: "https://example.com/demo.tar.gz".into(),
                            subpath: Some(key.into()),
                            revision: Some("v1".into()),
                        }),
                        baseline: Some(Baseline {
                            hash: hash_directory(path).unwrap(),
                            hash_algo: crate::hash::HASH_ALGO,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        std::fs::write(changed.join("edit"), b"changed").unwrap();
        let config = Config {
            agents: vec![],
            ..Default::default()
        };

        let inventory = scan_inventory(
            root,
            &config,
            &mut |path| panic!("inventory hashed baseline {}", path.display()),
            Verification::None,
            false,
            None,
        )
        .unwrap();
        for key in ["repos/demo/clean", "repos/demo/changed"] {
            let record = inventory.get(key).unwrap();
            assert_eq!(record.status, SkillStatus::Unchecked);
            assert!(record.current_hash.is_none());
            assert!(record.status.is_browsable());
            assert!(!record.status.is_healthy());
        }

        let verified = scan(root, &config).unwrap();
        assert_eq!(
            verified.get("repos/demo/clean").unwrap().status,
            SkillStatus::Repository
        );
        assert_eq!(
            verified.get("repos/demo/changed").unwrap().status,
            SkillStatus::Modified
        );
        std::fs::remove_file(changed.join("edit")).unwrap();
        assert_eq!(
            scan(root, &config)
                .unwrap()
                .get("repos/demo/changed")
                .unwrap()
                .status,
            SkillStatus::Repository
        );
    }

    #[test]
    fn selected_scan_hashes_only_the_requested_remote_skill() {
        let tmp = crate::ops::DownloadDir::new("selected-baseline").unwrap();
        let root = tmp.path();
        for key in ["repos/demo/one", "repos/demo/two"] {
            let path = skill(root, key);
            MetaStore::new(root)
                .save(
                    key,
                    &SkillMeta {
                        source: Some(crate::meta::Source::Archive {
                            url: "https://example.com/demo.tar.gz".into(),
                            subpath: Some(key.into()),
                            revision: Some("v1".into()),
                        }),
                        baseline: Some(Baseline {
                            hash: hash_directory(&path).unwrap(),
                            hash_algo: crate::hash::HASH_ALGO,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let config = Config {
            agents: vec![],
            ..Default::default()
        };
        let selected = std::collections::HashSet::from(["repos/demo/two"]);
        let mut hashed = Vec::new();
        let snapshot = scan_inventory(
            root,
            &config,
            &mut |path| {
                hashed.push(path.to_path_buf());
                hash_directory(path)
            },
            Verification::Selected(&selected),
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            hashed,
            vec![root.join("repos/demo/two").canonicalize().unwrap()]
        );
        assert_eq!(
            snapshot.get("repos/demo/one").unwrap().status,
            SkillStatus::Unchecked
        );
        assert_eq!(
            snapshot.get("repos/demo/two").unwrap().status,
            SkillStatus::Repository
        );
    }

    #[test]
    fn failed_content_hash_is_unchecked_instead_of_repository() {
        let tmp = crate::ops::DownloadDir::new("failed-baseline-hash").unwrap();
        let root = tmp.path();
        let key = "repos/demo/one";
        let path = skill(root, key);
        MetaStore::new(root)
            .save(
                key,
                &SkillMeta {
                    source: Some(crate::meta::Source::Archive {
                        url: "https://example.com/demo.tar.gz".into(),
                        subpath: Some("one".into()),
                        revision: Some("v1".into()),
                    }),
                    baseline: Some(Baseline {
                        hash: hash_directory(&path).unwrap(),
                        hash_algo: crate::hash::HASH_ALGO,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let config = Config {
            agents: vec![],
            ..Default::default()
        };
        let snapshot = scan_inventory(
            root,
            &config,
            &mut |_| anyhow::bail!("injected read failure"),
            Verification::All,
            false,
            None,
        )
        .unwrap();
        let record = snapshot.get(key).unwrap();
        assert_eq!(record.status, SkillStatus::Unchecked);
        assert!(record.current_hash.is_none());
    }

    #[test]
    fn browsing_without_comparisons_never_hashes_skill_trees() {
        let tmp = crate::ops::DownloadDir::new("scan-no-hash").unwrap();
        let root = tmp.path();
        skill(root, "repos/demo/one");
        skill(root, "two");
        MetaStore::new(root)
            .save("two", &SkillMeta::default())
            .unwrap();
        let config = Config {
            agents: vec![],
            ..Default::default()
        };
        let snap = scan_with_hash(root, &config, &mut |path| {
            panic!("browsing must not traverse {}", path.display())
        })
        .unwrap();
        assert_eq!(
            snap.get("repos/demo/one").unwrap().status,
            SkillStatus::MissingSource
        );
        assert_eq!(snap.get("two").unwrap().status, SkillStatus::Local);
        assert!(snap.skills.iter().all(|r| r.current_hash.is_none()));
    }

    #[test]
    fn archive_skills_track_modifications_notes_and_accepted_baselines() {
        let temp = crate::ops::DownloadDir::new("archive-scan").unwrap();
        let mut ws = crate::Workspace::open(temp.path()).unwrap();
        ws.config.agents.clear();
        let key = "repos/archive/one";
        let path = skill(&ws.root, key);
        ws.meta
            .save(
                key,
                &SkillMeta {
                    source: Some(crate::meta::Source::Archive {
                        url: "https://example.com/skills.tar.gz".into(),
                        subpath: Some("one".into()),
                        revision: Some("sha256:archive-version".into()),
                    }),
                    baseline: Some(Baseline {
                        hash: hash_directory(&path).unwrap(),
                        hash_algo: crate::hash::HASH_ALGO,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let snapshot = ws.scan().unwrap();
        let record = snapshot.get(key).unwrap();
        assert_eq!(record.source_kind(), "repository");
        assert_eq!(record.status, SkillStatus::Repository);
        std::fs::write(path.join("script.py"), "print('local change')").unwrap();
        assert_eq!(
            ws.scan().unwrap().get(key).unwrap().status,
            SkillStatus::Modified
        );
        crate::ops::edit::note_set(&ws, key, Some("review before update")).unwrap();
        crate::ops::edit::accept(&ws, key).unwrap();
        let snapshot = ws.scan().unwrap();
        let record = snapshot.get(key).unwrap();
        assert_eq!(record.status, SkillStatus::Repository);
        assert_eq!(record.note.as_deref(), Some("review before update"));
        assert_eq!(
            record.source.as_ref().unwrap().revision(),
            Some("sha256:archive-version")
        );
        let mut meta = ws.meta.load(key).unwrap().unwrap();
        meta.baseline = None;
        ws.meta.save(key, &meta).unwrap();
        assert_eq!(
            ws.scan().unwrap().get(key).unwrap().status,
            SkillStatus::MissingBaseline
        );
    }

    #[test]
    fn baseline_changes_and_rename_ambiguity_are_still_detected() {
        let tmp = crate::ops::DownloadDir::new("scan-required-hash").unwrap();
        let root = tmp.path();
        let path = skill(root, "repos/demo/one");
        let meta = SkillMeta {
            source: Some(crate::meta::Source::Git {
                url: "https://example.com/demo".into(),
                branch: None,
                subpath: Some("one".into()),
                revision: None,
            }),
            baseline: Some(Baseline {
                hash: hash_directory(&path).unwrap(),
                hash_algo: crate::hash::HASH_ALGO,
            }),
            ..Default::default()
        };
        MetaStore::new(root).save("repos/demo/one", &meta).unwrap();
        skill(root, "repos/demo/unrelated");
        let config = Config {
            agents: vec![],
            ..Default::default()
        };
        let mut reads = vec![];
        let snap = scan_with_hash(root, &config, &mut |path| {
            reads.push(path.to_path_buf());
            hash_directory(path)
        })
        .unwrap();
        assert_eq!(reads, vec![path.canonicalize().unwrap()]);
        assert_eq!(
            snap.get("repos/demo/one").unwrap().status,
            SkillStatus::Repository
        );
        std::fs::write(path.join("script.py"), "print('changed')").unwrap();
        assert_eq!(
            scan(root, &config)
                .unwrap()
                .get("repos/demo/one")
                .unwrap()
                .status,
            SkillStatus::Modified
        );
        std::fs::remove_file(path.join("script.py")).unwrap();
        std::fs::rename(&path, root.join("repos/demo/renamed")).unwrap();
        // Both unidentified directories have the same content, so no unique rename.
        assert_eq!(
            scan(root, &config)
                .unwrap()
                .get("repos/demo/one")
                .unwrap()
                .status,
            SkillStatus::Missing
        );
        std::fs::write(root.join("repos/demo/unrelated/extra.txt"), "different").unwrap();
        assert_eq!(
            scan(root, &config)
                .unwrap()
                .get("repos/demo/one")
                .unwrap()
                .status,
            SkillStatus::Renamed {
                to: "repos/demo/renamed".into()
            }
        );
    }

    #[test]
    fn shadow_comparisons_share_hashes_only_within_one_scan() {
        let tmp = crate::ops::DownloadDir::new("scan-shadows").unwrap();
        let root = tmp.path().join("root");
        let central = skill(&root, "one");
        let a = tmp.path().join("agent-a");
        let b = tmp.path().join("agent-b");
        skill(&a, "example");
        skill(&b, "example");
        let config = Config {
            agents: vec![
                AgentConfig {
                    key: "a".into(),
                    name: "A".into(),
                    skills_dir: a.display().to_string(),
                },
                AgentConfig {
                    key: "b".into(),
                    name: "B".into(),
                    skills_dir: b.display().to_string(),
                },
            ],
            ..Default::default()
        };
        let mut reads = vec![];
        let snap = scan_with_hash(&root, &config, &mut |path| {
            reads.push(path.to_path_buf());
            hash_directory(path)
        })
        .unwrap();
        assert_eq!(
            reads
                .iter()
                .filter(|p| **p == central.canonicalize().unwrap())
                .count(),
            1
        );
        assert_eq!(reads.len(), 3);
        assert_eq!(
            snap.get("one").unwrap().deploy["b"],
            DeployState::Shadow { same_content: true }
        );
        std::fs::write(b.join("example/changed.txt"), "changed").unwrap();
        assert_eq!(
            scan(&root, &config).unwrap().get("one").unwrap().deploy["b"],
            DeployState::Shadow {
                same_content: false
            }
        );
    }
}
