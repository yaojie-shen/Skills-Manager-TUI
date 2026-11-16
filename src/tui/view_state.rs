//! Disposable, local Library and Agents-panel view preferences; never Library metadata.
//!
//! Only explicit preferences are stored, keyed by losslessly encoded canonical
//! roots, with independent Library and Agents entries. Missing Agents entries
//! default to preset grouping. Missing, corrupt or incompatible data loads defaults
//! and is recreated on the next preference save, without migration. Actual I/O
//! errors abort saves.
//! Under a nonblocking sibling lock, saves reread current-format data, preserve
//! other Libraries and atomically replace the file. Same-Library saves are
//! last-successful-save-wins; no shared-host/NFS guarantees or unlocked fallback.

use crate::tui::views::search::organization::{GroupId, GroupMode, GroupOrder, SortMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use skills::config::UiLayout;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Preferences {
    pub layout: Option<UiLayout>,
    pub grouping: GroupMode,
    pub sorting: SortMode,
    pub group_order: GroupOrder,
    pub collapsed: BTreeSet<GroupId>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            layout: None,
            grouping: GroupMode::Auto,
            sorting: SortMode::Auto,
            group_order: GroupOrder::Name,
            collapsed: BTreeSet::new(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    schema: u32,
    libraries: BTreeMap<String, Preferences>,
    #[serde(default)]
    agents: BTreeMap<String, Preferences>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            schema: 1,
            libraries: BTreeMap::new(),
            agents: BTreeMap::new(),
        }
    }
}

/// Pure resolver so tests never mutate process-global environment variables.
pub(crate) fn state_path(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let absolute = |value: &&OsStr| !value.is_empty() && Path::new(value).is_absolute();
    xdg.filter(absolute)
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(absolute)
                .map(|home| Path::new(home).join(".local/state"))
        })
        .map(|base| base.join("skills-tui/view-state.toml"))
}

pub(crate) struct Store {
    path: PathBuf,
    library: String,
}

/// Unlock explicitly: a concurrently spawned child may inherit the open file
/// description until exec, so closing our descriptor alone can retain its lock.
struct LocalLock(std::fs::File);

impl Drop for LocalLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Store {
    pub(crate) fn new(path: PathBuf, root: &Path) -> Result<Self> {
        let canonical = root
            .canonicalize()
            .context("canonicalizing Library view-state identity")?;
        use std::fmt::Write;
        let mut library = String::new();
        for byte in canonical.as_os_str().as_encoded_bytes() {
            write!(&mut library, "{byte:02x}").expect("writing to String");
        }
        Ok(Self { path, library })
    }

    fn read(&self) -> Result<Document> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Document::default());
            }
            Err(error) => return Err(error).context("reading local view state"),
        };
        Ok(std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| toml::from_str::<Document>(text).ok())
            .filter(|document| document.schema == 1)
            .unwrap_or_default())
    }

    pub(crate) fn load(&self) -> Result<(Preferences, Preferences)> {
        let mut document = self.read()?;
        Ok((
            document.libraries.remove(&self.library).unwrap_or_default(),
            document
                .agents
                .remove(&self.library)
                .unwrap_or_else(|| Preferences {
                    grouping: GroupMode::Preset,
                    ..Preferences::default()
                }),
        ))
    }

    pub(crate) fn save(&self, library: &Preferences, agents: &Preferences) -> Result<()> {
        let parent = self
            .path
            .parent()
            .context("view-state path has no parent")?;
        std::fs::create_dir_all(parent).context("creating local view-state directory")?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(parent.join("view-state.lock"))
            .context("opening local view-state lock")?;
        lock.try_lock()
            .context("locking local view state (retry on next preference change)")?;
        let _lock = LocalLock(lock);
        let mut document = self.read()?;
        document
            .libraries
            .insert(self.library.clone(), library.clone());
        document.agents.insert(self.library.clone(), agents.clone());
        skills::util::write_atomic(&self.path, toml::to_string(&document)?.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::views::search::organization::{GroupId, GroupMode, GroupOrder, SortMode};
    use skills::config::UiLayout;

    fn fixture() -> (skills::ops::DownloadDir, Store) {
        let dir = skills::ops::DownloadDir::new("view-state").unwrap();
        let store = Store::new(dir.path().join("state/view-state.toml"), dir.path()).unwrap();
        (dir, store)
    }

    fn preferences() -> Preferences {
        Preferences {
            layout: Some(UiLayout::Compact),
            grouping: GroupMode::Tag,
            sorting: SortMode::PathDesc,
            group_order: GroupOrder::Count,
            collapsed: [
                GroupId::Local,
                GroupId::Repository("same".into()),
                GroupId::Tag("same".into()),
                GroupId::Preset("same".into()),
                GroupId::Untagged,
                GroupId::NoPreset,
            ]
            .into(),
        }
    }

    fn agents_preferences() -> Preferences {
        Preferences {
            grouping: GroupMode::Preset,
            ..Preferences::default()
        }
    }

    #[test]
    fn both_pages_round_trip_with_independent_values_and_agent_owned_identity() {
        let (_dir, store) = fixture();
        assert_eq!(
            store.load().unwrap(),
            (Preferences::default(), agents_preferences())
        );
        let agents = Preferences {
            layout: Some(UiLayout::List),
            sorting: SortMode::NameDesc,
            collapsed: [GroupId::AgentOwned, GroupId::Preset("absent".into())].into(),
            ..agents_preferences()
        };
        store.save(&preferences(), &agents).unwrap();
        assert_eq!(store.load().unwrap(), (preferences(), agents));
    }

    #[test]
    fn old_documents_keep_library_preferences_and_new_documents_are_backward_readable() {
        #[derive(Serialize, Deserialize)]
        struct OldDocument {
            schema: u32,
            libraries: BTreeMap<String, Preferences>,
        }
        let (_dir, store) = fixture();
        let old = OldDocument {
            schema: 1,
            libraries: [(store.library.clone(), preferences())].into(),
        };
        std::fs::create_dir_all(store.path.parent().unwrap()).unwrap();
        let original = toml::to_string(&old).unwrap();
        std::fs::write(&store.path, &original).unwrap();
        assert_eq!(store.load().unwrap(), (preferences(), agents_preferences()));
        assert_eq!(std::fs::read_to_string(&store.path).unwrap(), original);
        let agents = Preferences {
            collapsed: [GroupId::AgentOwned].into(),
            ..agents_preferences()
        };
        store.save(&preferences(), &agents).unwrap();
        let text = std::fs::read_to_string(&store.path).unwrap();
        let backward: OldDocument = toml::from_str(&text).unwrap();
        assert_eq!(backward.schema, old.schema);
        assert_eq!(backward.libraries, old.libraries);
    }

    #[test]
    fn agents_save_preserves_library_tables_byte_for_byte_and_other_agents() {
        let (dir, first) = fixture();
        let other_root = dir.path().join("other");
        std::fs::create_dir(&other_root).unwrap();
        let other = Store::new(first.path.clone(), &other_root).unwrap();
        first.save(&preferences(), &agents_preferences()).unwrap();
        other.save(&Preferences::default(), &preferences()).unwrap();
        let before = std::fs::read_to_string(&first.path).unwrap();
        let agents = Preferences {
            layout: Some(UiLayout::List),
            collapsed: [GroupId::AgentOwned].into(),
            ..agents_preferences()
        };
        first.save(&first.load().unwrap().0, &agents).unwrap();
        let after = std::fs::read_to_string(&first.path).unwrap();
        // The serializer writes the unchanged libraries map before agents.
        assert_eq!(
            before.split("[agents.").next(),
            after.split("[agents.").next()
        );
        assert_eq!(first.load().unwrap(), (preferences(), agents));
        assert_eq!(
            other.load().unwrap(),
            (Preferences::default(), preferences())
        );
    }

    #[test]
    fn round_trip_preserves_all_preferences_and_distinct_group_identities() {
        let (_dir, store) = fixture();
        assert_eq!(store.load().unwrap().0, Preferences::default());
        assert!(!store.path.exists(), "loading must not save");
        store.save(&preferences(), &agents_preferences()).unwrap();
        assert_eq!(store.load().unwrap().0, preferences());
        store
            .save(&Preferences::default(), &agents_preferences())
            .unwrap();
        assert_eq!(store.load().unwrap().0.layout, None);
    }

    #[test]
    fn interleaved_saves_preserve_other_libraries() {
        let (dir, first) = fixture();
        let second_root = dir.path().join("second");
        std::fs::create_dir(&second_root).unwrap();
        let second = Store::new(first.path.clone(), &second_root).unwrap();
        first.save(&preferences(), &agents_preferences()).unwrap();
        assert_eq!(second.load().unwrap().0, Preferences::default());
        second
            .save(&Preferences::default(), &agents_preferences())
            .unwrap();
        first.save(&preferences(), &agents_preferences()).unwrap();
        assert_eq!(second.load().unwrap().0, Preferences::default());
        assert_eq!(first.load().unwrap().0, preferences());
    }

    #[test]
    fn malformed_and_incompatible_state_uses_defaults_until_next_save() {
        let (_dir, store) = fixture();
        std::fs::create_dir_all(store.path.parent().unwrap()).unwrap();
        for text in [
            "not toml {",
            "schema = 999\n[libraries]\n",
            "schema = 'bad'\n[libraries]\n",
            "\u{fffd}",
        ] {
            std::fs::write(&store.path, text).unwrap();
            assert_eq!(
                store.load().unwrap(),
                (Preferences::default(), agents_preferences())
            );
            assert_eq!(std::fs::read_to_string(&store.path).unwrap(), text);
            store.save(&preferences(), &agents_preferences()).unwrap();
            assert_eq!(store.load().unwrap().0, preferences());
        }
    }

    #[test]
    fn contention_and_io_errors_do_not_replace_state() {
        let (_dir, store) = fixture();
        store.save(&preferences(), &agents_preferences()).unwrap();
        let before = std::fs::read(&store.path).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(store.path.with_file_name("view-state.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(
            store
                .save(&Preferences::default(), &agents_preferences())
                .is_err()
        );
        assert_eq!(std::fs::read(&store.path).unwrap(), before);
        lock.unlock().unwrap();
        drop(lock);
        store
            .save(&Preferences::default(), &agents_preferences())
            .unwrap();
        std::fs::remove_file(&store.path).unwrap();
        std::fs::create_dir(&store.path).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&preferences(), &agents_preferences()).is_err());
        assert!(store.path.is_dir());
    }

    #[test]
    fn invalid_utf8_and_malformed_entries_are_recreated_on_save() {
        let (_dir, store) = fixture();
        std::fs::create_dir_all(store.path.parent().unwrap()).unwrap();
        let own = format!(
            "schema = 1\n[libraries]\n'{}' = 'invalid preferences'\n",
            store.library
        );
        for bytes in [vec![0xff, 0xfe], own.into_bytes()] {
            std::fs::write(&store.path, &bytes).unwrap();
            assert_eq!(
                store.load().unwrap(),
                (Preferences::default(), agents_preferences())
            );
            assert_eq!(std::fs::read(&store.path).unwrap(), bytes);
            store.save(&preferences(), &agents_preferences()).unwrap();
            assert_eq!(store.load().unwrap().0, preferences());
        }
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_state_and_unwritable_parent_are_non_destructive() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = fixture();
        store.save(&preferences(), &agents_preferences()).unwrap();
        let before = std::fs::read(&store.path).unwrap();
        std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // A root-runner can bypass Unix permissions; the directory-path test
        // still covers I/O failures on those runners.
        if unsafe { libc::geteuid() } != 0 {
            assert!(store.load().is_err());
            assert!(
                store
                    .save(&Preferences::default(), &agents_preferences())
                    .is_err()
            );
        }
        std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&store.path).unwrap(), before);
        let blocked = dir.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let unwritable = Store::new(blocked.join("view-state.toml"), dir.path()).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                unwritable
                    .save(&preferences(), &agents_preferences())
                    .is_err()
            );
            assert!(!unwritable.path.exists());
        }
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn path_resolution_rejects_relative_or_empty_locations() {
        use std::ffi::OsStr;
        assert_eq!(
            state_path(
                Some(OsStr::new("/tmp/state")),
                Some(OsStr::new("/tmp/home"))
            ),
            Some(PathBuf::from("/tmp/state/skills-tui/view-state.toml"))
        );
        for xdg in ["", "relative"] {
            assert_eq!(
                state_path(Some(OsStr::new(xdg)), Some(OsStr::new("/tmp/home"))),
                Some(PathBuf::from(
                    "/tmp/home/.local/state/skills-tui/view-state.toml"
                ))
            );
        }
        assert_eq!(state_path(None, None), None);
        assert_eq!(state_path(None, Some(OsStr::new("relative"))), None);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_identity_is_lossless_and_follows_symlink_aliases() {
        use std::os::unix::ffi::OsStringExt;
        let (dir, store) = fixture();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        assert_eq!(
            Store::new(store.path.clone(), &alias).unwrap().library,
            store.library
        );
        let a = dir
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'a', 0xff]));
        let b = dir
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'a', 0xfe]));
        // APFS and other UTF-8-only file systems reject these names.
        match std::fs::create_dir(&a) {
            Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => return,
            result => result.unwrap(),
        }
        std::fs::create_dir(&b).unwrap();
        assert_ne!(
            Store::new(store.path.clone(), &a).unwrap().library,
            Store::new(store.path.clone(), &b).unwrap().library
        );
    }
}
