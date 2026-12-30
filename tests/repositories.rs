mod common;
use skills::{
    Workspace,
    config::{AgentConfig, Config, TagConfig},
    ops::{deploy, edit, install, update},
    preset::Preset,
    reconcile::{DeployState, SkillStatus},
    repository::{FetchedRepository, Repository, RepositoryInventoryState},
};
use std::{collections::BTreeMap, path::PathBuf, process::Command};

struct Fixture {
    dir: PathBuf,
    ws: Workspace,
    repo: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT_FIXTURE: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_FIXTURE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "skills-repositories-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.join("root");
        let repo = dir.join("upstream");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        Config {
            agents: vec![AgentConfig {
                key: "sample".into(),
                name: "Sample".into(),
                skills_dir: dir.join("agent").display().to_string(),
            }],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        let f = Self { dir, ws, repo };
        f.git(&["init", "-q", "-b", "main"]);
        f
    }
    fn git(&self, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
    fn put(&self, path: &str, name: &str, body: &str) {
        let d = self.repo.join(path);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Sample skill\n---\n{body}\n"),
        )
        .unwrap();
    }
    fn commit(&self) {
        self.git(&["add", "."]);
        self.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Sample change",
        ]);
    }
    fn fetch(&self, alias: &str) -> FetchedRepository {
        FetchedRepository::fetch(
            &self.ws,
            &install::parse_ref(
                &format!("file://{}", self.repo.display()),
                Some("main"),
                None,
            )
            .unwrap(),
            Some(alias),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn repository_root_source_discovers_nested_skills_without_an_empty_path_filter() {
    let f = Fixture::new();
    f.put("skills/one", "one", "one");
    f.put("skills/two", "two", "two");
    f.commit();

    let repository = Repository {
        alias: "nested".into(),
        name: None,
        kind: Default::default(),
        url: format!("file://{}", f.repo.display()),
        branch: "main".into(),
    };
    let source = repository.source("", None);
    assert_eq!(source.subpath(), None);
    assert_eq!(
        repository.source("skills/one", None).subpath(),
        Some("skills/one")
    );
    let reference = install::InstallRef::from_source(&source).unwrap();
    let fetched = FetchedRepository::fetch(&f.ws, &reference, Some("nested")).unwrap();
    assert_eq!(fetched.choices, ["skills/one", "skills/two"]);
    fetched.cleanup();
}

#[test]
fn repository_install_refuses_a_link_escaping_the_selected_skill() {
    let f = Fixture::new();
    f.put("safe", "safe", "safe");
    f.put("unsafe", "unsafe", "unsafe");
    std::os::unix::fs::symlink("/etc/passwd", f.repo.join("unsafe/resource")).unwrap();
    f.commit();
    let fetched = f.fetch("links");

    let error = fetched
        .install(&f.ws, &["unsafe".into()], &BTreeMap::new())
        .unwrap_err();
    assert!(format!("{error:#}").contains("escapes the skill directory"));
    assert!(!f.ws.skill_path("repos/links/unsafe").exists());
    // Only the selected skill is checked, so an unsafe sibling does not block it.
    let keys = fetched
        .install(&f.ws, &["safe".into()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    assert_eq!(keys, ["repos/links/safe"]);
}

#[test]
fn repository_root_skill_uses_declared_name_instead_of_project_name() {
    let f = Fixture::new();
    f.put("", "review-article-architecture", "review");
    f.commit();
    let fetched = f.fetch("Boom5426--Nature-Paper-Skills");
    assert_eq!(fetched.local_name(""), "review-article-architecture");
    let keys = fetched
        .install(&f.ws, &[String::new()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    assert_eq!(
        keys,
        ["repos/Boom5426--Nature-Paper-Skills/review-article-architecture"]
    );
}

#[test]
fn repository_deployment_preserves_skill_name_without_source_prefix() {
    let f = Fixture::new();
    let name = "review-article-architecture";
    f.put(&format!("skills/{name}"), name, "review");
    f.commit();
    let fetched = f.fetch("Boom5426--Nature-Paper-Skills");
    let keys = fetched
        .install(&f.ws, &[format!("skills/{name}")], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    let snap = f.ws.scan().unwrap();
    assert_eq!(snap.get(&keys[0]).unwrap().deployment_name(), Some(name));
    let plan = deploy::plan_deploy(&f.ws, &snap, &keys, &["sample".into()]).unwrap();
    deploy::apply(&plan).unwrap();
    assert_eq!(
        std::fs::read_link(f.dir.join("agent").join(name)).unwrap(),
        f.ws.skill_path(&keys[0])
    );
    assert!(
        !f.dir
            .join("agent/Boom5426--Nature-Paper-Skills--review-article-architecture")
            .exists()
    );
    let snap = f.ws.scan().unwrap();
    assert_eq!(
        snap.get(&keys[0]).unwrap().deploy["sample"],
        DeployState::Deployed
    );
    edit::remove(&f.ws, &snap, &keys[0], false).unwrap();
    assert!(!f.dir.join("agent").join(name).is_symlink());
}

#[test]
fn reinstall_missing_repository_skill_restores_stable_key_and_metadata() {
    let f = Fixture::new();
    f.put("some/folder", "review", "review");
    f.commit();
    let first = f.fetch("first");
    let key = first
        .install(&f.ws, &["some/folder".into()], &BTreeMap::new())
        .unwrap()
        .pop()
        .unwrap();
    let mut meta = f.ws.meta.load(&key).unwrap().unwrap();
    meta.note = Some("keep this note".into());
    f.ws.meta.save(&key, &meta).unwrap();
    Config::edit_tags(&f.ws.root, |tags| {
        tags.push(TagConfig {
            name: "keepers".into(),
            skills: vec![key.clone()],
            color: Some("blue".into()),
            description: None,
        });
    })
    .unwrap();
    f.ws.presets
        .save(&Preset {
            name: "daily".into(),
            skills: vec![key.clone()],
            ..Default::default()
        })
        .unwrap();
    std::fs::remove_dir_all(f.ws.skill_path(&key)).unwrap();
    assert_eq!(
        f.ws.scan().unwrap().get(&key).unwrap().status,
        SkillStatus::Missing
    );

    let fetched = f.fetch("second");
    let restored_keys = fetched
        .install(&f.ws, &["some/folder".into()], &BTreeMap::new())
        .unwrap();
    assert_eq!(restored_keys.as_slice(), std::slice::from_ref(&key));

    assert!(f.ws.skill_path(&key).join("SKILL.md").is_file());
    let restored = f.ws.meta.load(&key).unwrap().unwrap();
    assert_eq!(restored.note.as_deref(), Some("keep this note"));
    assert_eq!(
        Config::load(&f.ws.root).unwrap().skill_tags(&key),
        ["keepers"]
    );
    assert_eq!(f.ws.presets.load("daily").unwrap().unwrap().skills, [key]);
    assert_eq!(
        f.ws.scan().unwrap().skills[0].status,
        SkillStatus::Repository
    );
    first.cleanup();
    fetched.cleanup();
}

#[test]
fn removing_repository_cascades_local_skills_links_and_references_only() {
    let f = Fixture::new();
    f.put("skills/clean", "clean", "clean");
    f.put("skills/modified", "modified", "base");
    f.put("skills/missing", "missing", "missing");
    f.commit();
    let upstream_head = Command::new("git")
        .args(["-C", f.repo.to_str().unwrap(), "rev-parse", "HEAD"])
        .output()
        .unwrap()
        .stdout;
    let fetched = f.fetch("cascade");
    let keys = fetched
        .install(
            &f.ws,
            &[
                "skills/clean".into(),
                "skills/modified".into(),
                "skills/missing".into(),
            ],
            &BTreeMap::new(),
        )
        .unwrap();
    fetched.cleanup();
    let clean = keys.iter().find(|key| key.ends_with("/clean")).unwrap();
    let modified = keys.iter().find(|key| key.ends_with("/modified")).unwrap();
    let missing = keys.iter().find(|key| key.ends_with("/missing")).unwrap();
    let snap = f.ws.scan().unwrap();
    deploy::apply(
        &deploy::plan_deploy(
            &f.ws,
            &snap,
            std::slice::from_ref(clean),
            &["sample".into()],
        )
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        f.ws.skill_path(modified).join("SKILL.md"),
        "---\nname: modified\ndescription: Sample skill\n---\nlocal change\n",
    )
    .unwrap();
    std::fs::remove_dir_all(f.ws.skill_path(missing)).unwrap();
    Config::edit_tags(&f.ws.root, |tags| {
        tags.push(TagConfig {
            name: "source-members".into(),
            skills: keys.clone(),
            color: None,
            description: None,
        });
    })
    .unwrap();
    f.ws.presets
        .save(&Preset {
            name: "source-members".into(),
            skills: keys.clone(),
            ..Default::default()
        })
        .unwrap();

    let summary =
        edit::RepositoryRemoveSummary::from_snapshot(&f.ws.scan().unwrap(), "cascade").unwrap();
    assert_eq!(summary.keys.len(), 3);
    assert_eq!(summary.modified, 1);
    assert_eq!(summary.missing, 1);

    let report = edit::remove_repository(&f.ws, "cascade").unwrap();
    assert_eq!(report.keys.len(), 3);
    assert!(Repository::list(&f.ws.root).unwrap().is_empty());
    assert!(!f.ws.root.join("repos/cascade").exists());
    let link = f.dir.join("agent/clean");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), f.ws.skill_path(clean));
    assert!(
        !link.exists(),
        "the preserved deployment now has a missing target"
    );
    let after = f.ws.scan().unwrap();
    assert!(after.skills.is_empty());
    assert!(matches!(
        after.agent("sample").unwrap().entries["clean"],
        skills::reconcile::EntryState::Broken { .. }
    ));
    assert!(
        Config::load(&f.ws.root)
            .unwrap()
            .skill_tags(clean)
            .is_empty()
    );
    assert!(
        f.ws.presets
            .load("source-members")
            .unwrap()
            .unwrap()
            .skills
            .is_empty()
    );
    assert_eq!(
        Command::new("git")
            .args(["-C", f.repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
        upstream_head
    );
}

#[test]
fn removing_an_empty_repository_uses_the_same_cascade_operation() {
    let f = Fixture::new();
    let repository = Repository {
        alias: "empty-source".into(),
        name: Some("Empty source".into()),
        url: "https://example.test/empty.git".into(),
        kind: skills::meta::SourceKind::Git,
        branch: "main".into(),
    };
    repository.save(&f.ws).unwrap();

    let report = edit::remove_repository(&f.ws, "empty-source").unwrap();

    assert!(report.keys.is_empty());
    assert!(Repository::list(&f.ws.root).unwrap().is_empty());
}

#[test]
fn reinstall_same_source_is_a_noop_even_with_another_alias() {
    let f = Fixture::new();
    f.put("some/folder", "review", "review");
    f.commit();
    let first = f.fetch("first");
    let keys = first
        .install(&f.ws, &["some/folder".into()], &BTreeMap::new())
        .unwrap();
    assert_eq!(keys, ["repos/first/review"]);
    let before = f.ws.meta.load(&keys[0]).unwrap();
    let second = f.fetch("second");
    assert!(
        second
            .install(&f.ws, &["some/folder".into()], &BTreeMap::new())
            .unwrap()
            .is_empty()
    );
    assert_eq!(f.ws.meta.load(&keys[0]).unwrap(), before);
    assert!(!f.ws.root.join("repos/second").exists());
    first.cleanup();
    second.cleanup();
}

#[test]
fn repository_inventory_is_scoped_to_its_stable_alias() {
    let f = Fixture::new();
    f.put("one", "one", "one-v1");
    f.put("two", "two", "two-v1");
    f.commit();

    let first = f.fetch("first");
    first
        .install(&f.ws, &["one".into()], &BTreeMap::new())
        .unwrap();
    first.cleanup();
    let second = f.fetch("second");
    second
        .install(&f.ws, &["two".into()], &BTreeMap::new())
        .unwrap();
    second.cleanup();

    f.put("two", "two", "two-v2");
    f.commit();
    let snapshot = f.ws.scan().unwrap();
    let first = f.fetch("first");
    let first_inventory = first.inventory(&snapshot).unwrap();
    assert!(first_inventory.entries.iter().all(|entry| {
        !matches!(
            &entry.state,
            RepositoryInventoryState::Update { key }
                | RepositoryInventoryState::Changed { key, .. }
                | RepositoryInventoryState::MissingUpstream { key }
                | RepositoryInventoryState::PossibleMove { key, .. }
                if key.starts_with("repos/second/")
        )
    }));
    first.cleanup();

    let second = f.fetch("second");
    let second_inventory = second.inventory(&snapshot).unwrap();
    assert!(second_inventory.entries.iter().any(|entry| {
        matches!(
            &entry.state,
            RepositoryInventoryState::Update { key } if key == "repos/second/two"
        )
    }));
    second.cleanup();
}

#[test]
fn repositories_preserve_sources_and_aliases_through_update_deployment_and_undo() {
    let mut f = Fixture::new();
    f.put("frontend/review", "review", "first");
    f.put("backend/review", "review", "second");
    f.commit();
    let fetched = f.fetch("sample--tools");
    let keys = fetched
        .install(
            &f.ws,
            &["frontend/review".into(), "backend/review".into()],
            &BTreeMap::new(),
        )
        .unwrap();
    fetched.cleanup();
    assert_eq!(
        keys,
        [
            "repos/sample--tools/frontend--review",
            "repos/sample--tools/review"
        ]
    );
    let snap = f.ws.scan().unwrap();
    assert_eq!(snap.skills.len(), 2);
    assert_eq!(f.ws.meta.list_keys().unwrap().len(), 2);
    assert_eq!(Repository::list(&f.ws.root).unwrap().len(), 1);
    let first = &keys[0];
    let second = &keys[1];
    let agent = vec!["sample".into()];
    let plan = deploy::plan_deploy(&f.ws, &snap, std::slice::from_ref(first), &agent).unwrap();
    deploy::apply(&plan).unwrap();
    let snap = f.ws.scan().unwrap();
    assert_eq!(
        snap.get(first).unwrap().deploy["sample"],
        DeployState::Deployed
    );
    let link = plan
        .iter()
        .find_map(|action| match action {
            deploy::Action::Link { path, .. } => Some(path),
            _ => None,
        })
        .unwrap();
    let link_before = std::fs::read_link(link).unwrap();
    let meta_before = f.ws.meta.load(first).unwrap();
    Repository::rename(&f.ws, "sample--tools", "Sample tools").unwrap();
    assert_eq!(std::fs::read_link(link).unwrap(), link_before);
    assert_eq!(f.ws.meta.load(first).unwrap(), meta_before);
    let refresh = f.fetch("sample--tools");
    assert_eq!(refresh.repository.name.as_deref(), Some("Sample tools"));
    refresh.repository.validate(&f.ws).unwrap();
    refresh.cleanup();
    let plan = deploy::plan_deploy(&f.ws, &snap, std::slice::from_ref(second), &agent).unwrap();
    assert!(deploy::resolve_names(&snap, &plan, None).is_err());
    assert!(deploy::resolve_names(&snap, &plan, Some("coexist")).is_err());
    let replace = deploy::resolve_names(&snap, &plan, Some("replace")).unwrap();
    let intent = skills::history::Intent::from_actions(&replace).unwrap();
    deploy::apply(&replace).unwrap();
    assert!(f.ws.skill_path(first).is_dir());
    assert!(f.ws.skill_path(second).is_dir());
    let snap = f.ws.scan().unwrap();
    assert_eq!(
        snap.get(first).unwrap().deploy["sample"],
        DeployState::NotDeployed
    );
    let skills::history::Plan::Links(undo) =
        skills::history::undo_plan(&f.ws, &snap, &intent).unwrap()
    else {
        panic!("expected link undo")
    };
    deploy::apply(&undo).unwrap();
    assert_eq!(
        f.ws.scan().unwrap().get(first).unwrap().deploy["sample"],
        DeployState::Deployed
    );
    edit::tag_set(&f.ws, first, &["sample".into()]).unwrap();
    f.ws.config = f.ws.load_config().unwrap();
    f.put("frontend/review", "review", "updated");
    f.commit();
    assert!(update::check(&f.ws, first).unwrap().update_available);
    let prepared = update::prepare(&f.ws, &f.ws.scan().unwrap(), first).unwrap();
    update::apply(&f.ws, &prepared, update::Take::Upstream, &BTreeMap::new()).unwrap();
    let snap = f.ws.scan().unwrap();
    assert!(
        snap.get(first)
            .unwrap()
            .body
            .as_ref()
            .unwrap()
            .contains("updated")
    );
    assert_eq!(snap.get(first).unwrap().tags, ["sample"]);
    assert_eq!(
        Repository::list(&f.ws.root).unwrap()[0].display_name(),
        "Sample tools"
    );
    assert_eq!(
        snap.get(first).unwrap().deploy["sample"],
        DeployState::Deployed
    );
}

#[test]
fn nested_choices_are_rejected_and_basename_installs_keep_nested_contents() {
    let f = Fixture::new();
    for path in [
        "tools",
        "tools/reader",
        "tools/reader/formatter",
        "other/printer",
        "a/b",
        "a--b",
    ] {
        f.put(path, "sample", "body");
    }
    f.commit();
    let fetched = f.fetch("sample--tools");
    assert!(fetched.choices.contains(&"tools/reader/formatter".into()));
    assert!(
        fetched
            .install(
                &f.ws,
                &["tools".into(), "tools/reader/formatter".into()],
                &BTreeMap::new()
            )
            .is_err()
    );
    assert!(!f.ws.root.join("repos").exists());
    let names = BTreeMap::from([("a--b".into(), "literal-a--b".into())]);
    let keys = fetched
        .install(
            &f.ws,
            &[
                "a/b".into(),
                "a--b".into(),
                "tools/reader".into(),
                "other/printer".into(),
            ],
            &names,
        )
        .unwrap();
    assert_eq!(keys.len(), 4);
    assert!(
        f.ws.skill_path(&keys[2])
            .join("formatter/SKILL.md")
            .is_file()
    );
    assert_eq!(f.ws.scan().unwrap().skills.len(), 4); // nested contents are not scanned twice
    assert!(
        fetched
            .install(&f.ws, &["a/b".into()], &BTreeMap::new())
            .unwrap()
            .is_empty()
    );
    fetched.cleanup();
}

#[test]
fn repo_alias_is_a_label_and_cli_lists_then_installs_selected_paths() {
    let f = Fixture::new();
    f.put("reader", "reader", "body");
    f.put("printer", "printer", "body");
    f.commit();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_skills"))
            .arg("--root")
            .arg(&f.ws.root)
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };
    let url = format!("file://{}", f.repo.display());
    let out = cli(&[
        "install",
        &url,
        "--list",
        "--repo-alias",
        "owner--repo--name",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!f.ws.root.join("repos").exists());
    let out = cli(&[
        "install",
        &url,
        "--select",
        "reader",
        "--repo-alias",
        "owner--repo--name",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        f.ws.root
            .join("repos/owner--repo--name/reader/SKILL.md")
            .is_file()
    );
    let out = cli(&["list", "repo:owner--repo--name"]);
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(list.to_string().contains("repos/owner--repo--name/reader"));
    let mut other = f.fetch("owner--repo--name");
    other.repository.url = "https://example.com/different.git".into();
    assert!(
        other
            .install(&f.ws, &["printer".into()], &BTreeMap::new())
            .is_err()
    );
    other.cleanup();
}

#[test]
fn replace_never_deletes_an_agents_own_same_named_directory() {
    let f = Fixture::new();
    f.put("printer", "printer", "body");
    f.commit();
    let fetched = f.fetch("sample--tools");
    let keys = fetched
        .install(&f.ws, &["printer".into()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    let own = f.dir.join("agent/own-printer");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::copy(
        f.ws.skill_path(&keys[0]).join("SKILL.md"),
        own.join("SKILL.md"),
    )
    .unwrap();
    let snap = f.ws.scan().unwrap();
    let plan = deploy::plan_deploy(&f.ws, &snap, &keys, &["sample".into()]).unwrap();
    assert!(deploy::resolve_names(&snap, &plan, Some("replace")).is_err());
    assert!(deploy::resolve_names(&snap, &plan, Some("coexist")).is_err());
    assert!(own.is_dir());
}

#[test]
fn repository_work_reports_clone_scan_and_install_stages() {
    let f = Fixture::new();
    f.put("tools/printer", "printer", "body");
    f.commit();
    let reference =
        install::parse_ref(&format!("file://{}", f.repo.display()), None, None).unwrap();
    let mut messages = Vec::new();
    let fetched =
        FetchedRepository::fetch_with_progress(&f.ws, &reference, Some("progress"), &mut |s| {
            messages.push(s.to_string())
        })
        .unwrap();
    assert!(fetched.workdir.starts_with(std::env::temp_dir()));
    assert!(!fetched.workdir.starts_with(&f.ws.root));
    assert!(
        !f.ws.root.join(".skills-meta/.staging").exists(),
        "discovery should not write staging in the tracked root"
    );
    assert!(messages.iter().any(|s| s.starts_with("Clone:")));
    assert!(
        messages
            .iter()
            .any(|s| s.starts_with("Scan: found tools/printer"))
    );
    fetched
        .install_with_progress(
            &f.ws,
            &["tools/printer".into()],
            &BTreeMap::new(),
            &mut |s| messages.push(s.to_string()),
        )
        .unwrap();
    assert!(messages.iter().any(|s| s.starts_with("Copy: 1/1")));
    assert!(messages.iter().any(|s| s.starts_with("Save: 1/1")));
    assert!(f.ws.root.join("repos/progress/printer/SKILL.md").is_file());
    fetched.cleanup();
    assert!(!fetched.workdir.exists());
}

#[test]
fn download_workspace_cleans_up_on_error_and_can_transfer_ownership() {
    let path = {
        let dir = skills::ops::DownloadDir::new("test-cleanup").unwrap();
        let path = dir.path().to_path_buf();
        std::fs::write(path.join("partial-download"), "partial").unwrap();
        path
    };
    assert!(!path.exists());
    let dir = skills::ops::DownloadDir::new("test-keep").unwrap();
    let path = dir.keep();
    assert!(path.is_dir());
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn invalid_skill_fixtures_are_reported_with_paths_before_installation() {
    let f = Fixture::new();
    f.put("skills/good", "good", "real skill");
    f.put("tests/bad", "bad", "fixture");
    std::fs::write(
        f.repo.join("tests/bad/SKILL.md"),
        "---\ndescription: missing name\n---\nfixture",
    )
    .unwrap();
    f.commit();
    let fetched = f.fetch("validation");
    assert!(fetched.choices.contains(&"tests/bad".into()));
    assert_eq!(
        fetched.invalid.get("tests/bad").unwrap(),
        "frontmatter has no `name`"
    );
    let error = fetched
        .install(&f.ws, &["tests/bad".into()], &BTreeMap::new())
        .unwrap_err();
    assert!(format!("{error:#}").contains("tests/bad/SKILL.md"));
    assert!(!f.ws.root.join("repos/validation").exists());
    let output = Command::new(env!("CARGO_BIN_EXE_skills"))
        .args(["--root", f.ws.root.to_str().unwrap(), "--json", "install"])
        .arg(format!("file://{}", f.repo.display()))
        .args(["--repo-alias", "cli-valid", "--all"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result["installed"],
        serde_json::json!(["repos/cli-valid/good"])
    );

    fetched
        .install(
            &f.ws,
            &["skills/good".into()],
            &BTreeMap::from([("skills/good".into(), "validation-good".into())]),
        )
        .unwrap();
    fetched.cleanup();
}

#[test]
fn local_names_resolve_basename_collisions_deterministically() {
    use skills::repository::resolve_local_names;
    use std::collections::BTreeSet;
    let paths = vec!["z/review".into(), "a/review".into(), "solo/printer".into()];
    let declared = BTreeMap::from([
        ("a/review".into(), "review".into()),
        ("z/review".into(), "review".into()),
        ("solo/printer".into(), "printer".into()),
        ("".into(), "root".into()),
    ]);
    let names = resolve_local_names(&paths, &BTreeMap::new(), &BTreeSet::new(), &declared).unwrap();
    assert_eq!(names["a/review"], "review");
    assert_eq!(names["z/review"], "z--review");
    assert_eq!(names["solo/printer"], "printer");
    let reversed: Vec<_> = paths.iter().rev().cloned().collect();
    assert_eq!(
        names,
        resolve_local_names(&reversed, &BTreeMap::new(), &BTreeSet::new(), &declared).unwrap()
    );
    let occupied = BTreeSet::from(["review".into(), "a--review".into(), "a--review--2".into()]);
    let names = resolve_local_names(&paths, &BTreeMap::new(), &occupied, &declared).unwrap();
    assert_eq!(names["a/review"], "a--review--3");
    assert_eq!(names["z/review"], "z--review");
    let roots = resolve_local_names(
        &["".into()],
        &BTreeMap::new(),
        &BTreeSet::from(["root".into()]),
        &declared,
    )
    .unwrap();
    assert_eq!(roots[""], "root--2");
}

#[test]
fn explicit_local_names_are_reserved_and_never_silently_changed() {
    use skills::repository::resolve_local_names;
    use std::collections::BTreeSet;
    let paths = vec!["a/review".into(), "z/custom".into()];
    let declared = BTreeMap::from([
        ("a/review".into(), "review".into()),
        ("z/custom".into(), "custom".into()),
    ]);
    let overrides = BTreeMap::from([
        ("z/custom".into(), "review".into()),
        ("not-selected".into(), "../ignored".into()),
    ]);
    let names = resolve_local_names(&paths, &overrides, &BTreeSet::new(), &declared).unwrap();
    assert_eq!(names["z/custom"], "review");
    assert_eq!(names["a/review"], "a--review");
    assert!(
        resolve_local_names(
            &paths,
            &overrides,
            &BTreeSet::from(["review".into()]),
            &declared
        )
        .is_err()
    );
    let duplicate = BTreeMap::from([
        ("a/review".into(), "chosen".into()),
        ("z/custom".into(), "chosen".into()),
    ]);
    assert!(resolve_local_names(&paths, &duplicate, &BTreeSet::new(), &declared).is_err());
    let invalid = BTreeMap::from([("a/review".into(), "../escape".into())]);
    assert!(resolve_local_names(&paths, &invalid, &BTreeSet::new(), &declared).is_err());
}

#[test]
fn later_installs_reserve_existing_files_symlinks_and_metadata_names() {
    let f = Fixture::new();
    for path in ["a/review", "b/review", "c/review"] {
        f.put(path, "review", "body");
    }
    f.commit();
    let fetched = f.fetch("reserved");
    let first = fetched
        .install(&f.ws, &["a/review".into()], &BTreeMap::new())
        .unwrap();
    assert_eq!(first, ["repos/reserved/review"]);
    let root = f.ws.root.join("repos/reserved");
    std::fs::write(root.join("b--review"), "keep this file").unwrap();
    std::os::unix::fs::symlink(root.join("missing"), root.join("b--review--2")).unwrap();
    f.ws.meta
        .save("repos/reserved/b--review--3", &Default::default())
        .unwrap();
    let paths = vec!["b/review".into()];
    let names = fetched
        .resolved_names(&f.ws, &paths, &BTreeMap::new())
        .unwrap();
    assert_eq!(names["b/review"], "b--review--4");
    let second = fetched.install(&f.ws, &paths, &BTreeMap::new()).unwrap();
    assert_eq!(second, ["repos/reserved/b--review--4"]);
    assert_eq!(
        std::fs::read_to_string(root.join("b--review")).unwrap(),
        "keep this file"
    );
    assert!(root.join("b--review--2").is_symlink());
    assert!(f.ws.skill_path(&first[0]).join("SKILL.md").is_file());
    let collision = BTreeMap::from([("c/review".into(), "review".into())]);
    assert!(
        fetched
            .install(&f.ws, &["c/review".into()], &collision)
            .is_err()
    );
    fetched.cleanup();
}

#[test]
fn updates_preserve_local_skill_and_deployment_when_upstream_identity_breaks() {
    for case in ["rename", "move", "delete", "invalid", "illegal-name"] {
        let f = Fixture::new();
        f.put("tools/review", "review", "original");
        f.commit();
        let fetched = f.fetch("fixed-source");
        let keys = fetched
            .install(&f.ws, &["tools/review".into()], &BTreeMap::new())
            .unwrap();
        fetched.cleanup();
        let key = &keys[0];
        let snap = f.ws.scan().unwrap();
        deploy::apply(&deploy::plan_deploy(&f.ws, &snap, &keys, &["sample".into()]).unwrap())
            .unwrap();
        let original = std::fs::read(f.ws.skill_path(key).join("SKILL.md")).unwrap();
        let metadata = std::fs::read(f.ws.meta.path(key)).unwrap();
        let link = f.ws.config.agents[0].skills_path().join("review");
        let target = std::fs::read_link(&link).unwrap();
        match case {
            "rename" => f.put("tools/review", "audit", "new"),
            "move" => {
                std::fs::rename(f.repo.join("tools/review"), f.repo.join("tools/moved")).unwrap()
            }
            "delete" => std::fs::remove_dir_all(f.repo.join("tools/review")).unwrap(),
            "invalid" => {
                std::fs::write(f.repo.join("tools/review/SKILL.md"), "not a skill").unwrap()
            }
            "illegal-name" => f.put("tools/review", "bad/name", "new"),
            _ => unreachable!(),
        }
        f.commit();
        let error = update::prepare(&f.ws, &f.ws.scan().unwrap(), key).unwrap_err();
        assert!(
            format!("{error:#}").contains("keeping local"),
            "{case}: {error:#}"
        );
        assert_eq!(
            std::fs::read(f.ws.skill_path(key).join("SKILL.md")).unwrap(),
            original
        );
        assert_eq!(std::fs::read(f.ws.meta.path(key)).unwrap(), metadata);
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert!(link.join("SKILL.md").is_file());
    }
}

#[test]
fn modified_skill_can_restore_upstream_at_the_same_revision() {
    let f = Fixture::new();
    f.put("tools/review", "review", "upstream");
    f.commit();
    let fetched = f.fetch("restore-current");
    let key = fetched
        .install(&f.ws, &["tools/review".into()], &BTreeMap::new())
        .unwrap()
        .remove(0);
    fetched.cleanup();
    std::fs::write(
        f.ws.skill_path(&key).join("SKILL.md"),
        "---\nname: review\ndescription: Sample skill\n---\nlocal drift\n",
    )
    .unwrap();
    let snap = f.ws.scan().unwrap();
    assert_eq!(
        snap.get(&key).unwrap().status,
        skills::reconcile::SkillStatus::Modified
    );

    let prepared = update::prepare(&f.ws, &snap, &key).unwrap();
    assert_eq!(
        prepared.from_revision.as_deref(),
        Some(prepared.to_revision.as_str())
    );
    assert!(prepared.needs_resolution());
    assert!(prepared.upstream_dir.join("SKILL.md").is_file());
    update::apply(&f.ws, &prepared, update::Take::Upstream, &BTreeMap::new()).unwrap();

    assert!(
        std::fs::read_to_string(f.ws.skill_path(&key).join("SKILL.md"))
            .unwrap()
            .contains("upstream")
    );
    assert_eq!(
        f.ws.scan().unwrap().get(&key).unwrap().status,
        skills::reconcile::SkillStatus::Repository
    );
}

#[test]
fn update_rechecks_local_state_and_prepared_name_before_writing() {
    let f = Fixture::new();
    f.put("tools/review", "review", "original");
    f.commit();
    let fetched = f.fetch("fixed-source");
    let keys = fetched
        .install(&f.ws, &["tools/review".into()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    let key = &keys[0];
    f.put("tools/review", "review", "new");
    f.commit();
    let prepared = update::prepare(&f.ws, &f.ws.scan().unwrap(), key).unwrap();
    let document = f.ws.skill_path(key).join("SKILL.md");
    let original = std::fs::read(&document).unwrap();
    std::fs::write(&document, "---\nname: review\n---\nuser edit").unwrap();
    assert!(update::apply(&f.ws, &prepared, update::Take::Upstream, &BTreeMap::new()).is_err());
    assert!(
        std::fs::read_to_string(&document)
            .unwrap()
            .contains("user edit")
    );
    std::fs::write(&document, &original).unwrap();
    std::fs::write(
        prepared.upstream_dir.join("SKILL.md"),
        "---\nname: renamed\n---\nchanged",
    )
    .unwrap();
    assert!(update::apply(&f.ws, &prepared, update::Take::Upstream, &BTreeMap::new()).is_err());
    assert_eq!(std::fs::read(&document).unwrap(), original);
    prepared.cleanup();
}

#[test]
fn declared_names_aliases_and_invalid_names_are_handled_before_install() {
    let f = Fixture::new();
    f.put("z/unrelated-folder", "review", "second");
    f.put("a/another-folder", "review", "first");
    for (path, name) in [
        ("invalid-space", "Bad Name"),
        ("invalid-path", "../escape"),
        ("invalid-empty", ""),
        ("invalid-hyphen", "bad--name"),
    ] {
        f.put(path, name, "invalid");
    }
    f.commit();
    let fetched = f.fetch("names");
    assert_eq!(fetched.invalid.len(), 4);
    let paths = vec!["z/unrelated-folder".into(), "a/another-folder".into()];
    let preview = fetched
        .resolved_names(&f.ws, &paths, &BTreeMap::new())
        .unwrap();
    assert_eq!(preview["a/another-folder"], "review");
    let mut notices = Vec::new();
    let keys = fetched
        .install_with_progress(&f.ws, &paths, &BTreeMap::new(), &mut |s| {
            notices.push(s.to_string())
        })
        .unwrap();
    assert!(notices.iter().any(|s| s.starts_with("Warning:")));
    for (path, key) in paths.iter().zip(&keys) {
        let doc = skills::skill::SkillDoc::load(&f.ws.skill_path(key)).unwrap();
        assert_eq!(doc.name, "review");
        let meta = f.ws.meta.load(key).unwrap().unwrap();
        assert_eq!(meta.installed_name.as_deref(), Some("review"));
        assert!(
            matches!(meta.source, Some(skills::meta::Source::Git { subpath: Some(p), .. }) if &p == path)
        );
    }
    assert!(
        fetched
            .install(&f.ws, &["invalid-path".into()], &BTreeMap::new())
            .is_err()
    );
    fetched.cleanup();
}

#[test]
fn same_folder_different_names_deploy_without_choice_and_track_actual_link() {
    let f = Fixture::new();
    f.put("first", "review", "first");
    f.put("second", "audit", "second");
    f.commit();
    let first = f.fetch("one");
    let a = first
        .install(&f.ws, &["first".into()], &BTreeMap::new())
        .unwrap()
        .remove(0);
    let second = f.fetch("two");
    let b = second
        .install(
            &f.ws,
            &["second".into()],
            &BTreeMap::from([("second".into(), "review".into())]),
        )
        .unwrap()
        .remove(0);
    let snap = f.ws.scan().unwrap();
    let both =
        deploy::plan_deploy(&f.ws, &snap, &[a.clone(), b.clone()], &["sample".into()]).unwrap();
    assert!(
        skills::ops::name_choices::Pending::for_actions(&f.ws, &snap, &both)
            .unwrap()
            .is_none(),
        "folder/key aliases do not create a Name conflict"
    );
    deploy::apply(&both).unwrap();
    assert_eq!(
        std::fs::read_link(f.dir.join("agent/review")).unwrap(),
        f.ws.skill_path(&a)
    );
    assert_eq!(
        std::fs::read_link(f.dir.join("agent/audit")).unwrap(),
        f.ws.skill_path(&b)
    );
    let snap = f.ws.scan().unwrap();
    let remove_a =
        deploy::plan_undeploy(&f.ws, &snap, std::slice::from_ref(&a), &["sample".into()]).unwrap();
    deploy::apply(&remove_a).unwrap();
    assert_eq!(
        std::fs::read_link(f.dir.join("agent/audit")).unwrap(),
        f.ws.skill_path(&b)
    );
    assert!(f.ws.skill_path(&a).is_dir());
    first.cleanup();
    second.cleanup();
}

#[test]
fn local_name_changes_cannot_redefine_the_update_identity() {
    let f = Fixture::new();
    f.put("folder", "original", "v1");
    f.commit();
    let fetched = f.fetch("identity");
    let key = fetched
        .install(&f.ws, &["folder".into()], &BTreeMap::new())
        .unwrap()
        .remove(0);
    fetched.cleanup();
    std::fs::write(
        f.ws.skill_path(&key).join("SKILL.md"),
        "---\nname: renamed\n---\nlocal",
    )
    .unwrap();
    f.put("folder", "renamed", "v2");
    f.commit();
    let before = f.ws.meta.load(&key).unwrap();
    assert!(update::prepare(&f.ws, &f.ws.scan().unwrap(), &key).is_err());
    assert_eq!(f.ws.meta.load(&key).unwrap(), before);
}

#[test]
fn repository_inventory_is_read_only_and_classifies_source_changes() {
    let f = Fixture::new();
    f.put("same", "same", "same");
    f.put("local", "local", "base");
    f.put("upstream", "upstream", "base");
    f.put("moved-from", "moved", "move");
    f.put("gone", "gone", "gone");
    f.commit();
    let fetched = f.fetch("inventory");
    fetched
        .install(
            &f.ws,
            &[
                "same".into(),
                "local".into(),
                "upstream".into(),
                "moved-from".into(),
                "gone".into(),
            ],
            &BTreeMap::new(),
        )
        .unwrap();
    fetched.cleanup();

    std::fs::write(
        f.ws.root.join("repos/inventory/local/SKILL.md"),
        "---\nname: local\ndescription: Sample skill\n---\nchanged locally\n",
    )
    .unwrap();
    std::fs::remove_dir_all(f.repo.join("moved-from")).unwrap();
    std::fs::rename(f.repo.join("gone"), f.repo.join("moved-to")).unwrap();
    f.put("upstream", "upstream", "changed upstream");
    f.put("available", "available", "new");
    std::fs::create_dir_all(f.repo.join("invalid")).unwrap();
    std::fs::write(f.repo.join("invalid/SKILL.md"), "not frontmatter").unwrap();
    std::fs::write(f.repo.join("same/SKILL.md"), "not frontmatter").unwrap();
    f.commit();

    let before = directory_fingerprint(&f.ws.root);
    let fetched = f.fetch("inventory");
    let inventory = fetched.inventory(&f.ws.scan().unwrap()).unwrap();
    assert_eq!(directory_fingerprint(&f.ws.root), before);

    let state = |path: &str| {
        &inventory
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .unwrap()
            .state
    };
    assert!(matches!(
        state("same"),
        RepositoryInventoryState::Invalid { key: Some(key), .. }
            if key == "repos/inventory/same"
    ));
    assert!(matches!(
        state("local"),
        RepositoryInventoryState::Changed {
            update_available: false,
            ..
        }
    ));
    assert!(matches!(
        state("upstream"),
        RepositoryInventoryState::Update { .. }
    ));
    assert!(matches!(
        state("available"),
        RepositoryInventoryState::Available
    ));
    assert!(matches!(
        state("invalid"),
        RepositoryInventoryState::Invalid { key: None, .. }
    ));
    assert!(
        matches!(state("moved-to"), RepositoryInventoryState::PossibleMove { from, .. } if from == "gone")
    );
    assert!(
        inventory.entries.iter().all(|entry| entry.path != "gone"),
        "a paired move must not also be reported as missing upstream"
    );
    assert!(matches!(
        state("moved-from"),
        RepositoryInventoryState::MissingUpstream { .. }
    ));
    fetched.cleanup();
}

#[test]
fn inventory_does_not_treat_two_missing_hashes_as_a_clean_update() {
    let f = Fixture::new();
    f.put("skill", "skill", "remote");
    f.commit();
    let fetched = f.fetch("missing-baseline");
    let mut snapshot = f.ws.scan().unwrap();
    snapshot.skills.push(skills::reconcile::SkillRecord {
        key: "repos/missing-baseline/skill".into(),
        path: f.ws.root.join("repos/missing-baseline/skill"),
        status: skills::reconcile::SkillStatus::MissingBaseline,
        name: Some("skill".into()),
        description: Some("Sample skill".into()),
        body: None,
        document: None,
        external: false,
        tags: vec![],
        presets: vec![],
        note: None,
        source: Some(fetched.repository.source("skill", None)),
        source_name: Some(fetched.repository.display_name()),
        current_hash: None,
        baseline_hash: None,
        deploy: BTreeMap::new(),
        meta: None,
    });
    let inventory = fetched.inventory(&snapshot).unwrap();
    assert!(matches!(
        inventory.entries[0].state,
        RepositoryInventoryState::Changed { .. }
    ));
    fetched.cleanup();
}

fn directory_fingerprint(root: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            (
                entry.path().strip_prefix(root).unwrap().to_path_buf(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn install_all(f: &Fixture, alias: &str, paths: &[&str]) {
    let fetched = f.fetch(alias);
    let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
    fetched.install(&f.ws, &paths, &BTreeMap::new()).unwrap();
    fetched.cleanup();
}

fn edit_installed(f: &Fixture, key: &str, name: &str) {
    std::fs::write(
        f.ws.skill_path(key).join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Sample skill\n---\nchanged locally\n"),
    )
    .unwrap();
}

#[test]
fn repository_refresh_compares_installed_content_without_prior_verification() {
    let f = Fixture::new();
    for name in ["same", "upstream", "local", "both"] {
        f.put(name, name, "base");
    }
    f.put("old-place", "moved", "base");
    f.commit();
    install_all(
        &f,
        "example",
        &["same", "upstream", "local", "both", "old-place"],
    );

    f.put("upstream", "upstream", "changed upstream");
    f.put("both", "both", "changed upstream");
    std::fs::rename(f.repo.join("old-place"), f.repo.join("new-place")).unwrap();
    f.commit();
    edit_installed(&f, "repos/example/local", "local");
    edit_installed(&f, "repos/example/both", "both");

    // Startup and browsing never hash repository content; refresh must not
    // depend on an earlier verification or on a same-named agent directory.
    let browsing = f.ws.inventory().unwrap();
    assert_eq!(browsing.skills.len(), 5);
    assert!(
        browsing
            .skills
            .iter()
            .all(|record| record.current_hash.is_none())
    );

    let before = directory_fingerprint(&f.ws.root);
    let stamp = skills::reconcile::watch::stamp(&f.ws.root, &f.ws.config).unwrap();
    let states: BTreeMap<_, _> = Repository::refresh_inventory(&f.ws, "example", &mut |_| {})
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| (entry.path, entry.state))
        .collect();
    assert_eq!(directory_fingerprint(&f.ws.root), before);
    // Reading content must not look like a Library change to the TUI's
    // poller: the rescan it triggers would discard this very result.
    assert!(skills::reconcile::watch::stamp(&f.ws.root, &f.ws.config).unwrap() == stamp);

    let key = |name: &str| format!("repos/example/{name}");
    assert_eq!(
        states,
        BTreeMap::from([
            (
                "both".to_string(),
                RepositoryInventoryState::Changed {
                    key: key("both"),
                    update_available: true,
                }
            ),
            (
                "local".to_string(),
                RepositoryInventoryState::Changed {
                    key: key("local"),
                    update_available: false,
                }
            ),
            (
                // The old path is paired with the new one instead of being
                // listed as missing upstream next to an available skill.
                "new-place".to_string(),
                RepositoryInventoryState::PossibleMove {
                    key: key("moved"),
                    from: "old-place".into(),
                }
            ),
            (
                // Content equal to the baseline and to upstream is not a
                // local change.
                "same".to_string(),
                RepositoryInventoryState::Installed {
                    key: key("same"),
                    covered: false,
                }
            ),
            (
                // An unmodified skill with a newer upstream is a plain update.
                "upstream".to_string(),
                RepositoryInventoryState::Update {
                    key: key("upstream"),
                }
            ),
        ])
    );
}

#[test]
fn cli_repository_refresh_reports_content_state_without_prior_verification() {
    let f = Fixture::new();
    f.put("clean", "clean", "base");
    f.put("stale", "stale", "base");
    f.put("edited", "edited", "base");
    f.commit();
    install_all(&f, "example", &["clean", "stale", "edited"]);
    f.put("stale", "stale", "changed upstream");
    f.commit();
    edit_installed(&f, "repos/example/edited", "edited");

    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_skills"))
            .env("HOME", f.dir.join("fake-home"))
            .arg("--root")
            .arg(&f.ws.root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let report: serde_json::Value =
        serde_json::from_str(&run(&["--json", "repos", "refresh", "example"])).unwrap();
    let kinds: BTreeMap<_, _> = report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap().to_string(),
                entry["state"]["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        BTreeMap::from([
            ("clean".to_string(), "installed".to_string()),
            ("edited".to_string(), "changed".to_string()),
            ("stale".to_string(), "update".to_string()),
        ])
    );
    assert_eq!(
        run(&["repos", "refresh", "example"]),
        "clean: installed\nedited: changed\nstale: update\n"
    );
}

#[test]
fn explicit_scopes_share_content_without_registering_or_installing_new_upstream_skills() {
    let f = Fixture::new();
    f.put("original-folder", "review", "v1");
    f.commit();
    let fetched = f.fetch("scopes");
    let keys = fetched
        .install(&f.ws, &["original-folder".into()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    skills::ops::targets::set_deployed(&f.ws, &f.ws.config.agents[0], None, &keys, true).unwrap();
    let project = f.dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let local = AgentConfig {
        key: "sample-local".into(),
        name: "Sample local".into(),
        skills_dir: project.join(".agents/skills").display().to_string(),
    };
    let (message, _) =
        skills::ops::targets::set_deployed(&f.ws, &local, Some(&project), &keys, true).unwrap();
    assert!(message.contains("added"), "{message}");
    assert!(local.skills_path().join("review").is_symlink());
    assert!(f.dir.join("agent/review").is_symlink());
    f.put("original-folder", "review", "v2");
    f.put("new-folder", "new-skill", "new");
    f.commit();
    let prepared = update::prepare(&f.ws, &f.ws.scan().unwrap(), &keys[0]).unwrap();
    assert_eq!(prepared.new_skills, ["new-folder"]);
    update::apply(&f.ws, &prepared, update::Take::Upstream, &BTreeMap::new()).unwrap();
    assert_eq!(f.ws.scan().unwrap().skills.len(), 1);
    for path in [
        local.skills_path().join("review"),
        f.dir.join("agent/review"),
    ] {
        assert_eq!(
            skills::skill::SkillDoc::load(&path).unwrap().body.trim(),
            "v2"
        );
    }
}

#[test]
fn cli_check_preserves_partial_results_and_update_requires_resolution() {
    let f = Fixture::new();
    f.put("one", "one", "original");
    f.commit();
    let fetched = f.fetch("example");
    let keys = fetched
        .install(&f.ws, &["one".into()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    let key = &keys[0];
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_skills"))
            .env("HOME", f.dir.join("fake-home"))
            .arg("--root")
            .arg(&f.ws.root)
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        vec!["check", key],
        vec!["check", "--repo", "example"],
        vec!["check", "--all"],
    ] {
        let out = cli(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["results"].as_array().unwrap().len(), 1);
        assert!(report["errors"].as_array().unwrap().is_empty());
    }
    let outputs = update::check_batch(&f.ws, &["missing".into(), key.clone()], &mut |_| {});
    assert!(outputs[0].result.is_err());
    assert!(outputs[1].result.is_ok());
    assert!(outputs[1].matches(f.ws.inventory().unwrap().get(key).unwrap()));
    let mut bad = f.ws.meta.load(key).unwrap().unwrap();
    bad.source = Some(skills::meta::Source::Git {
        url: f.dir.join("missing-upstream").display().to_string(),
        branch: None,
        subpath: None,
        revision: None,
    });
    std::fs::create_dir_all(f.ws.root.join("unavailable")).unwrap();
    std::fs::write(
        f.ws.root.join("unavailable/SKILL.md"),
        "---\nname: unavailable\n---\nbody",
    )
    .unwrap();
    f.ws.meta.save("unavailable", &bad).unwrap();
    let out = cli(&["check", "--all"]);
    assert!(!out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["results"].as_array().unwrap().len(), 1);
    assert_eq!(report["errors"][0]["skill"], "unavailable");
    for command in ["check", "update"] {
        assert!(!cli(&[command, "--repo", "unknown"]).status.success());
        assert!(!cli(&[command, key, "--all"]).status.success());
    }
    std::fs::write(f.ws.skill_path(key).join("mine.txt"), "local edit").unwrap();
    let out = cli(&["update", key]);
    assert!(!out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report[0]["result"], "needs-resolution");
    assert!(cli(&["update", key, "--dry-run"]).status.success());
    assert!(
        !cli(&["update", key, "--force", "--take", "local"])
            .status
            .success()
    );
    assert!(cli(&["update", key, "--take", "local"]).status.success());
    assert!(f.ws.skill_path(key).join("mine.txt").exists());
}

#[test]
fn cli_repository_refresh_and_removal_match_tui_workflows() {
    let f = Fixture::new();
    f.put("one", "one", "original");
    f.put("two", "two", "available");
    f.commit();
    let fetched = f.fetch("example");
    let keys = fetched
        .install(&f.ws, &["one".into()], &BTreeMap::new())
        .unwrap();
    fetched.cleanup();
    let key = &keys[0];
    let actions = deploy::plan_deploy(
        &f.ws,
        &f.ws.scan_for_links().unwrap(),
        &keys,
        &["sample".into()],
    )
    .unwrap();
    deploy::apply(&actions).unwrap();
    std::fs::write(f.ws.skill_path(key).join("mine.txt"), "local").unwrap();
    edit::tag_add(&f.ws, key, &["work".into()]).unwrap();
    skills::history::preset_create_with(&f.ws, "daily", None, keys.clone()).unwrap();
    let cli = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_skills"))
            .env("HOME", f.dir.join("fake-home"))
            .arg("--root")
            .arg(&f.ws.root)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let inventory = cli(&["repos", "refresh", "example"]);
    assert!(
        inventory["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "two" && e["state"]["kind"] == "available")
    );
    assert!(
        inventory["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "one" && e["state"]["kind"] == "changed")
    );
    assert!(!f.ws.root.join("repos/example/two").exists());
    for args in [
        vec!["repos", "remove", "example"],
        vec!["repos", "remove", "example", "--yes", "--dry-run"],
    ] {
        let report = cli(&args);
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["summary"]["modified"], 1);
        assert_eq!(
            report["summary"],
            serde_json::to_value(edit::review_repository_removal(&f.ws, "example").unwrap())
                .unwrap()
        );
        assert!(f.ws.skill_path(key).exists());
    }
    let report = cli(&["repos", "remove", "example", "--yes"]);
    assert_eq!(report["dry_run"], false);
    assert!(!f.ws.skill_path(key).exists());
    assert!(f.dir.join("agent/one").is_symlink());
    assert!(
        f.ws.presets
            .load("daily")
            .unwrap()
            .unwrap()
            .skills
            .is_empty()
    );
    assert!(f.ws.load_config().unwrap().skill_tags(key).is_empty());
    assert!(Repository::list(&f.ws.root).unwrap().is_empty());
    assert!(f.repo.join("one/SKILL.md").exists());
}

/// Write a skill by hand and record the fixture repository as its source, so
/// it has neither an installed revision nor a baseline.
fn hand_written_with_source(f: &Fixture, name: &str, body: &str) -> PathBuf {
    let dir = f.ws.skill_path(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Sample skill\n---\n{body}\n"),
    )
    .unwrap();
    let url = format!("file://{}", f.repo.display());
    let out = skills_cli(
        f,
        &[
            "set-source",
            name,
            &url,
            "--branch",
            "main",
            "--subpath",
            name,
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

fn skills_cli(f: &Fixture, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_skills"))
        .env("HOME", f.dir.join("fake-home"))
        .arg("--root")
        .arg(&f.ws.root)
        .args(args)
        .output()
        .unwrap()
}

fn update_report(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn update_keeps_differing_content_without_a_baseline_until_a_side_is_chosen() {
    let f = Fixture::new();
    f.put("notes", "notes", "upstream text");
    std::fs::write(f.repo.join("notes/shared.md"), "same on both sides").unwrap();
    f.commit();
    let dir = hand_written_with_source(&f, "notes", "my own text");
    std::fs::write(dir.join("shared.md"), "same on both sides").unwrap();
    std::fs::write(dir.join("mine.md"), "only here").unwrap();
    let content = directory_fingerprint(&dir);
    let meta = f.ws.meta.load("notes").unwrap();
    let assert_untouched = || {
        assert_eq!(directory_fingerprint(&dir), content);
        assert_eq!(f.ws.meta.load("notes").unwrap(), meta);
    };

    for (args, succeeds, result) in [
        (vec!["update", "notes"], false, "needs-resolution"),
        (vec!["update", "notes", "--dry-run"], true, "dry-run"),
    ] {
        let out = skills_cli(&f, &args);
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.success(), succeeds, "{args:?}: {text}");
        assert!(text.contains(result), "{text}");
        for file in ["SKILL.md", "mine.md"] {
            assert!(
                text.lines()
                    .any(|line| line.split_whitespace().eq(["differs", file])),
                "{args:?} must name {file}: {text}"
            );
        }
        assert!(!text.contains("shared.md"), "{text}");
        assert_untouched();
    }

    let out = skills_cli(&f, &["--json", "update", "notes"]);
    assert!(!out.status.success());
    let report = update_report(&out);
    assert_eq!(report[0]["result"], "needs-resolution");
    assert_eq!(report[0]["status"], "missing-baseline");
    assert_eq!(
        report[0]["files"],
        serde_json::json!({
            "SKILL.md": "differs", "mine.md": "differs", "shared.md": "unchanged"
        })
    );
    assert_untouched();

    let out = skills_cli(&f, &["--json", "update", "notes", "--take", "local"]);
    assert!(out.status.success());
    assert_eq!(update_report(&out)[0]["result"], "skipped-local");
    assert_untouched();

    let out = skills_cli(&f, &["--json", "update", "notes", "--take", "upstream"]);
    assert!(out.status.success());
    assert_eq!(update_report(&out)[0]["result"], "updated");
    assert_eq!(
        directory_fingerprint(&dir),
        directory_fingerprint(&f.repo.join("notes"))
    );
    let snap = f.ws.scan().unwrap();
    let record = snap.get("notes").unwrap();
    assert_eq!(record.status, SkillStatus::Repository);
    assert!(record.source.as_ref().unwrap().revision().is_some());
}

#[test]
fn update_records_a_baseline_without_asking_when_content_matches_upstream() {
    let f = Fixture::new();
    f.put("notes", "notes", "same text");
    f.commit();
    hand_written_with_source(&f, "notes", "same text");

    let out = skills_cli(&f, &["--json", "update", "notes"]);
    assert!(out.status.success());
    assert_eq!(update_report(&out)[0]["result"], "updated");
    let snap = f.ws.scan().unwrap();
    let record = snap.get("notes").unwrap();
    assert_eq!(record.status, SkillStatus::Repository);
    assert!(record.source.as_ref().unwrap().revision().is_some());

    let out = skills_cli(&f, &["--json", "update", "notes"]);
    assert!(out.status.success());
    assert_eq!(update_report(&out)[0]["result"], "up-to-date");
}

#[test]
fn update_all_updates_clean_skills_and_reports_one_without_a_baseline() {
    let f = Fixture::new();
    f.put("clean", "clean", "v1");
    f.put("notes", "notes", "upstream text");
    f.commit();
    install_all(&f, "example", &["clean"]);
    f.put("clean", "clean", "v2");
    f.commit();
    let dir = hand_written_with_source(&f, "notes", "my own text");
    let content = directory_fingerprint(&dir);

    let out = skills_cli(&f, &["--json", "update", "--all"]);
    assert!(!out.status.success());
    let results: BTreeMap<_, _> = update_report(&out)
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["skill"].as_str().unwrap().to_string(),
                entry["result"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        results,
        BTreeMap::from([
            ("notes".to_string(), "needs-resolution".to_string()),
            ("repos/example/clean".to_string(), "updated".to_string()),
        ])
    );
    assert_eq!(directory_fingerprint(&dir), content);
    assert_eq!(
        directory_fingerprint(&f.ws.skill_path("repos/example/clean")),
        directory_fingerprint(&f.repo.join("clean"))
    );
}

#[test]
fn update_asks_when_only_a_symlink_differs() {
    let f = Fixture::new();
    f.put("notes", "notes", "same text");
    f.commit();
    let dir = hand_written_with_source(&f, "notes", "same text");
    std::os::unix::fs::symlink("SKILL.md", dir.join("README.md")).unwrap();

    let out = skills_cli(&f, &["--json", "update", "notes"]);
    assert!(!out.status.success());
    let report = update_report(&out);
    assert_eq!(report[0]["result"], "needs-resolution");
    assert_eq!(report[0]["files"]["README.md"], "differs");
    assert_eq!(
        std::fs::read_link(dir.join("README.md")).unwrap(),
        PathBuf::from("SKILL.md")
    );
}

#[test]
fn cross_source_rename_keeps_the_original_metadata_link_and_directory() {
    let f = Fixture::new();
    f.put("one", "one", "data");
    f.commit();
    let first = f.fetch("first");
    let keys = first
        .install(&f.ws, &["one".into()], &BTreeMap::new())
        .unwrap();
    first.cleanup();
    let mut other = first.repository.clone();
    other.alias = "second".into();
    other.url = "https://example.invalid/unrelated.git".into();
    other.save(&f.ws).unwrap();
    deploy::apply(
        &deploy::plan_deploy(&f.ws, &f.ws.scan().unwrap(), &keys, &["sample".into()]).unwrap(),
    )
    .unwrap();
    let before = f.ws.meta.load(&keys[0]).unwrap();
    assert!(edit::rename(&f.ws, &f.ws.scan().unwrap(), &keys[0], "repos/second/one").is_err());
    assert_eq!(f.ws.meta.load(&keys[0]).unwrap(), before);
    assert_eq!(
        f.dir.join("agent/one").canonicalize().unwrap(),
        f.ws.skill_path(&keys[0])
    );
    assert!(!f.ws.skill_path("repos/second/one").exists());
}

#[test]
fn reinstall_deploys_an_existing_key_and_rejects_unselected_names() {
    let f = Fixture::new();
    f.put("pkg/a", "alpha", "original");
    f.put("pkg/b", "beta", "original");
    f.commit();
    let url = format!("file://{}", f.repo.display());
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_skills"))
            .arg("--root")
            .arg(&f.ws.root)
            .args([
                "--json",
                "install",
                &url,
                "--repo-alias",
                "src",
                "--select",
                "pkg/a",
            ])
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&["--local-name", "pkg/b=bad"]).status.success());
    assert!(run(&["--name", "custom"]).status.success());
    let out = run(&["--deploy", "sample"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["installed"], serde_json::json!([]));
    assert_eq!(
        f.dir.join("agent/alpha").canonicalize().unwrap(),
        f.ws.skill_path("repos/src/custom")
    );
    f.put("pkg/a", "alpha", "new");
    f.commit();
    let status = Command::new(env!("CARGO_BIN_EXE_skills"))
        .arg("--root")
        .arg(&f.ws.root)
        .args(["update", "repos/src/custom", "--take", "local"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        std::fs::read_to_string(f.ws.skill_path("repos/src/custom").join("SKILL.md"))
            .unwrap()
            .contains("new")
    );
}
