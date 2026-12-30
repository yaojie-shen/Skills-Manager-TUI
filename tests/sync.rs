mod common;
use skills::{
    Workspace,
    ops::{
        DownloadDir, git,
        sync::{self, Mode},
    },
};
use std::{fs, path::Path, process::Command};
fn ws(path: &Path) -> Workspace {
    fs::create_dir_all(path).unwrap();
    Workspace::open(path).unwrap()
}
fn write(ws: &Workspace, name: &str, text: &str) {
    let path = ws.root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn run(ws: &Workspace) -> anyhow::Result<sync::Report> {
    sync::run(ws, Mode::Sync, false, &mut |_| {})
}

fn automatic_input(status: sync::Status) -> sync::AutomaticSyncInput {
    sync::AutomaticSyncInput {
        snapshot: status.worktree.expect("configured status has a snapshot"),
    }
}
fn directory_entries(root: &Path) -> Vec<String> {
    fn visit(root: &Path, path: &Path, entries: &mut Vec<String>) {
        let mut children: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        children.sort();
        for child in children {
            entries.push(
                child
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            if child.is_dir() {
                visit(root, &child, entries);
            }
        }
    }
    let mut entries = Vec::new();
    visit(root, root, &mut entries);
    entries
}
fn remote(path: &Path) {
    git(
        &[
            "init",
            "--bare",
            "--initial-branch=main",
            path.to_str().unwrap(),
        ],
        None,
    )
    .unwrap();
}
fn configure(ws: &Workspace, path: &Path) {
    sync::configure(ws, path.to_str().unwrap(), "main").unwrap();
}
fn head(ws: &Workspace) -> String {
    git(&["rev-parse", "HEAD"], Some(&ws.root)).unwrap()
}

fn commit(ws: &Workspace, message: &str) {
    git(&["add", "-A"], Some(&ws.root)).unwrap();
    git(
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-m",
            message,
        ],
        Some(&ws.root),
    )
    .unwrap();
}

#[test]
fn status_reports_local_and_remote_work_without_mutating_repository_refs() {
    let tmp = DownloadDir::new("root-status").unwrap();
    let unconfigured = ws(&tmp.path().join("unconfigured"));
    let status = sync::status(&unconfigured, true).unwrap();
    assert!(status.settings.url.is_none());
    assert!(status.changes.is_empty());

    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "base", "base");
    run(&one).unwrap();

    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    run(&two).unwrap();
    write(&two, "uncommitted", "change");
    let local = sync::status(&two, false).unwrap();
    assert_eq!(local.changes, vec!["?? uncommitted"]);
    assert_eq!((local.ahead, local.behind), (0, 0));
    assert!(!local.remote_checked);

    write(&two, "ahead", "local commit");
    commit(&two, "local");
    let ahead = sync::status(&two, true).unwrap();
    assert_eq!((ahead.ahead, ahead.behind), (1, 0));
    assert!(ahead.remote_checked);
    let cache = two.root.join(".git/skills-sync-cache");
    assert!(cache.join("HEAD").exists());

    write(&one, "behind", "remote commit");
    run(&one).unwrap();
    let tracked_ref = two.root.join(".git/refs/remotes/origin/skills-root-sync");
    let tracked_before = fs::read(&tracked_ref).unwrap();
    let index_before = fs::read(two.root.join(".git/index")).unwrap();
    let diverged = sync::status(&two, true).unwrap();
    assert_eq!((diverged.ahead, diverged.behind), (1, 1));
    assert_eq!(fs::read(&tracked_ref).unwrap(), tracked_before);
    assert_eq!(fs::read(two.root.join(".git/index")).unwrap(), index_before);
    assert!(!two.root.join(".git/index.lock").exists());

    fs::remove_dir_all(&cache).unwrap();
    fs::write(&cache, "damaged cache").unwrap();
    let rebuilt = sync::status(&two, true).unwrap();
    assert_eq!((rebuilt.ahead, rebuilt.behind), (1, 1));
    assert!(cache.is_dir());
    assert!(cache.join("HEAD").exists());
    assert!(!two.root.join(".git/skills-sync-cache.lock").exists());
}

#[test]
fn semantic_snapshot_tracks_content_without_mutating_the_real_index() {
    let tmp = DownloadDir::new("root-semantic-snapshot").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let root = ws(&tmp.path().join("root"));
    configure(&root, &repo);
    write(&root, "skill/SKILL.md", "first");
    run(&root).unwrap();

    write(&root, "skill/SKILL.md", "second");
    git(&["add", "skill/SKILL.md"], Some(&root.root)).unwrap();
    write(&root, "skill/SKILL.md", "third");
    write(&root, "new-skill/SKILL.md", "draft one");
    let index_before = fs::read(root.root.join(".git/index")).unwrap();
    let status_before = git(&["status", "--short"], Some(&root.root)).unwrap();
    let objects_before = directory_entries(&root.root.join(".git/objects"));

    let first = sync::status(&root, false).unwrap();
    write(&root, "new-skill/SKILL.md", "draft two");
    let second = sync::status(&root, false).unwrap();

    assert_eq!(first.changes, second.changes);
    assert_ne!(first.worktree, second.worktree);
    assert_eq!(
        fs::read(root.root.join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(
        git(&["status", "--short"], Some(&root.root)).unwrap(),
        status_before
    );
    assert_eq!(
        directory_entries(&root.root.join(".git/objects")),
        objects_before
    );
    assert!(!root.root.join(".git").read_dir().unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("skills-sync-snapshot-")
    }));
}

#[test]
fn automatic_sync_uses_the_probed_cache_and_rejects_later_tree_changes() {
    let tmp = DownloadDir::new("root-auto-cache").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "base", "base");
    run(&one).unwrap();

    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    run(&two).unwrap();
    write(&one, "remote-change", "downloaded by probe");
    run(&one).unwrap();

    let expected = automatic_input(sync::status(&two, true).unwrap());
    let offline = tmp.path().join("offline.git");
    fs::rename(&repo, &offline).unwrap();
    let report = sync::run_automatic(&two, &expected, &mut || {}, &mut |_| {}).unwrap_err();
    assert_eq!(report.disposition, sync::AutoSyncDisposition::Transient);
    assert!(
        !report.to_string().contains("WorkingTreeChanged"),
        "cached reconcile should reach only the offline publish step"
    );
    assert_eq!(
        fs::read_to_string(two.root.join("remote-change")).unwrap(),
        "downloaded by probe"
    );

    fs::rename(&offline, &repo).unwrap();
    let expected = automatic_input(sync::status(&two, true).unwrap());
    fs::remove_dir_all(two.root.join(".git/skills-sync-cache")).unwrap();
    let cache_error = sync::run_automatic(&two, &expected, &mut || {}, &mut |_| {}).unwrap_err();
    assert_eq!(
        cache_error.disposition,
        sync::AutoSyncDisposition::Transient
    );

    sync::status(&two, true).unwrap();
    let expected = automatic_input(sync::status(&two, false).unwrap());
    write(&two, "unexpected", "external");
    let before = head(&two);
    let error = sync::run_automatic(&two, &expected, &mut || {}, &mut |_| {}).unwrap_err();
    assert_eq!(
        error.disposition,
        sync::AutoSyncDisposition::WorkingTreeChanged,
        "{error:#}"
    );
    assert_eq!(head(&two), before);
    assert!(
        git(&["ls-files", "unexpected"], Some(&two.root))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn whole_root_roundtrip_includes_metadata_deletions_and_merges_independent_edits() {
    let tmp = DownloadDir::new("root-sync").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "local/a/SKILL.md", "initial");
    write(&one, ".skills-meta/notes.toml", "note = 'shared'");
    write(
        &one,
        ".skills-meta/presets/sample.toml",
        "name = 'sample'\nskills = []",
    );
    for name in [
        ".skills-meta/.staging/tmp",
        ".skills-meta/.repair-backups/old.toml",
        ".skills-meta/backups/old.toml",
        ".skills-meta/.sync/settings.json",
        ".skills-meta/.metadata.lock",
    ] {
        write(&one, name, "runtime");
    }
    assert!(run(&one).unwrap().committed);
    let tree = git(&["ls-tree", "-r", "--name-only", "HEAD"], Some(&one.root)).unwrap();
    assert!(
        tree.contains("local/a/SKILL.md")
            && tree.contains(".skills-meta/notes.toml")
            && tree.contains(".skills-meta/presets/sample.toml")
    );
    assert!(
        !tree.contains(".staging")
            && !tree.contains(".repair-backups")
            && !tree.contains("backups/")
            && !tree.contains(".sync/")
            && !tree.contains(".lock")
    );
    let before = head(&one);
    assert!(!run(&one).unwrap().committed);
    assert_eq!(before, head(&one));
    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    assert!(run(&two).unwrap().pulled);
    assert_eq!(
        fs::read_to_string(two.root.join(".skills-meta/notes.toml")).unwrap(),
        "note = 'shared'"
    );
    write(&one, "first.txt", "first machine");
    run(&one).unwrap();
    write(&two, "second.txt", "second machine");
    let report = run(&two).unwrap();
    assert!(report.committed && report.pulled && report.pushed);
    run(&one).unwrap();
    assert!(one.root.join("second.txt").exists());
    fs::remove_dir_all(one.root.join("local/a")).unwrap();
    run(&one).unwrap();
    run(&two).unwrap();
    assert!(!two.root.join("local/a").exists());
}
#[test]
fn conflicts_abort_merge_and_retain_local_backup_then_allow_retry() {
    let tmp = DownloadDir::new("root-conflict").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "shared", "base\n");
    run(&one).unwrap();
    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    run(&two).unwrap();
    write(&one, "shared", "remote\n");
    run(&one).unwrap();
    sync::status(&two, true).unwrap();
    write(&two, "shared", "local\n");
    let expected = automatic_input(sync::status(&two, false).unwrap());
    let conflict = sync::run_automatic(&two, &expected, &mut || {}, &mut |_| {}).unwrap_err();
    assert_eq!(conflict.disposition, sync::AutoSyncDisposition::Fatal);
    assert!(conflict.to_string().contains("local backup retained"));
    assert_eq!(
        fs::read_to_string(two.root.join("shared")).unwrap(),
        "local\n"
    );
    assert!(!two.root.join(".git/MERGE_HEAD").exists());
    assert!(
        git(&["status", "--porcelain"], Some(&two.root))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        git(&["show", "HEAD:shared"], Some(&repo)).unwrap(),
        "remote\n"
    );
    git(
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgSign=false",
            "merge",
            "--no-edit",
            "-X",
            "ours",
            "refs/remotes/origin/skills-root-sync",
        ],
        Some(&two.root),
    )
    .unwrap();
    run(&two).unwrap();
    run(&one).unwrap();
    assert_eq!(
        fs::read_to_string(one.root.join("shared")).unwrap(),
        "local\n"
    );
}
#[test]
fn preview_disable_offline_and_lock_preserve_work() {
    let tmp = DownloadDir::new("root-offline").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "file", "first");
    run(&one).unwrap();
    let before = head(&one);
    write(&one, "file", "next");
    let preview = sync::run(&one, Mode::Sync, true, &mut |_| {}).unwrap();
    assert!(preview.preview);
    assert_eq!(before, head(&one));
    sync::disable(&one).unwrap();
    assert!(sync::automatic(&one).unwrap().is_none());
    assert_eq!(before, head(&one));
    configure(&one, &repo);
    fs::write(
        one.root.join(".git/skills-sync.lock"),
        format!("{}\ttest lock", std::process::id()),
    )
    .unwrap();
    assert!(run(&one).is_err());
    fs::remove_file(one.root.join(".git/skills-sync.lock")).unwrap();
    fs::rename(&repo, tmp.path().join("offline.git")).unwrap();
    assert!(run(&one).is_err());
    assert_ne!(before, head(&one));
    assert_eq!(
        git(&["show", "HEAD:file"], Some(&one.root)).unwrap(),
        "next"
    );
    assert!(!one.root.join(".git/skills-sync.lock").exists());
    fs::rename(tmp.path().join("offline.git"), &repo).unwrap();
    run(&one).unwrap();
}

#[test]
fn stale_skills_lock_is_recovered_without_touching_git_index_lock() {
    let tmp = DownloadDir::new("root-stale-lock").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "file", "first");

    fs::write(
        one.root.join(".git/skills-sync.lock"),
        "2147483647\tstale test",
    )
    .unwrap();
    run(&one).unwrap();
    assert!(!one.root.join(".git/skills-sync.lock").exists());

    fs::write(one.root.join(".git/index.lock"), "").unwrap();
    let error = run(&one).unwrap_err().to_string();
    assert!(error.contains("index.lock"));
    assert!(one.root.join(".git/index.lock").exists());
    fs::remove_file(one.root.join(".git/index.lock")).unwrap();
}
#[test]
fn rejects_nested_repos_wrong_branch_and_unrelated_remote_without_overwrite() {
    let tmp = DownloadDir::new("root-guards").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "file", "remote");
    run(&one).unwrap();
    let two = ws(&tmp.path().join("two"));
    let unrelated = ws(&tmp.path().join("unrelated"));
    configure(&unrelated, &repo);
    write(&unrelated, "separate", "independent");
    commit(&unrelated, "unrelated commit");
    let remote_head = git(&["rev-parse", "HEAD"], Some(&repo)).unwrap();
    let error = run(&unrelated).unwrap_err();
    assert!(
        format!("{error:#}").contains("unrelated histories"),
        "{error:#}"
    );
    assert_eq!(
        git(&["rev-parse", "HEAD"], Some(&repo)).unwrap(),
        remote_head
    );
    write(&two, "file", "local");
    configure(&two, &repo);
    assert!(run(&two).is_err());
    assert_eq!(fs::read_to_string(two.root.join("file")).unwrap(), "local");
    git(&["checkout", "-b", "other"], Some(&one.root)).unwrap();
    assert!(run(&one).is_err());
    git(&["checkout", "main"], Some(&one.root)).unwrap();
    let nested = one.root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    git(&["init"], Some(&nested)).unwrap();
    assert!(run(&one).unwrap_err().to_string().contains("nested Git"));
}
#[test]
fn cli_operations_back_up_automatically_but_preview_is_read_only() {
    let tmp = DownloadDir::new("root-cli").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(
        &one,
        "a/SKILL.md",
        "---\nname: a\ndescription: sample\n---\nBody",
    );
    one.meta
        .save(
            "a",
            &skills::meta::SkillMeta {
                source: Some(skills::meta::Source::Git {
                    url: "https://example.invalid/skills.git".into(),
                    branch: None,
                    subpath: None,
                    revision: None,
                }),
                ..Default::default()
            },
        )
        .unwrap();
    run(&one).unwrap();
    let initial = head(&one);
    let output = Command::new(env!("CARGO_BIN_EXE_skills"))
        .args([
            "--root",
            one.root.to_str().unwrap(),
            "note",
            "set",
            "a",
            "backed up note",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let remote_files = git(&["ls-tree", "-r", "--name-only", "HEAD"], Some(&repo)).unwrap();
    assert!(remote_files.contains(".skills-meta/"));
    assert_ne!(initial, head(&one));
    assert!(git(&["grep", "backed up note", "HEAD"], Some(&repo)).is_ok());
    assert_eq!(
        head(&one),
        git(&["rev-parse", "HEAD"], Some(&repo)).unwrap()
    );
    let before = head(&one);
    write(&one, "unsaved", "change");
    let output = Command::new(env!("CARGO_BIN_EXE_skills"))
        .args(["--root", one.root.to_str().unwrap(), "repair"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(before, head(&one));
}

#[test]
fn explicit_pull_does_not_push_and_push_does_not_overwrite_remote_history() {
    let tmp = DownloadDir::new("root-direction").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "one", "base");
    run(&one).unwrap();
    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    run(&two).unwrap();
    write(&one, "one", "remote");
    run(&one).unwrap();
    let remote_head = git(&["rev-parse", "HEAD"], Some(&repo)).unwrap();
    write(&two, "two", "local");
    assert!(sync::run(&two, Mode::Push, false, &mut |_| {}).is_err());
    assert_eq!(
        git(&["rev-parse", "HEAD"], Some(&repo)).unwrap(),
        remote_head
    );
    let report = sync::run(&two, Mode::Pull, false, &mut |_| {}).unwrap();
    assert!(report.pulled && !report.pushed);
    assert_eq!(
        git(&["rev-parse", "HEAD"], Some(&repo)).unwrap(),
        remote_head
    );
    assert_eq!(fs::read_to_string(two.root.join("one")).unwrap(), "remote");
    run(&two).unwrap();
    assert_eq!(git(&["show", "HEAD:two"], Some(&repo)).unwrap(), "local");
}

#[test]
fn refuses_remote_runtime_files_and_metadata_symlinks_before_checkout() {
    let tmp = DownloadDir::new("root-unsafe").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "one", "safe");
    run(&one).unwrap();
    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    run(&two).unwrap();
    write(&one, ".skills-meta/.staging/unwanted", "transient");
    git(
        &["add", "-f", ".skills-meta/.staging/unwanted"],
        Some(&one.root),
    )
    .unwrap();
    git(
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-m",
            "bad runtime data",
        ],
        Some(&one.root),
    )
    .unwrap();
    git(&["push", "origin", "main"], Some(&one.root)).unwrap();
    let before = head(&two);
    assert!(run(&two).unwrap_err().to_string().contains("runtime file"));
    assert_eq!(before, head(&two));
    assert!(!two.root.join(".skills-meta/.staging/unwanted").exists());
    git(
        &["rm", "--cached", ".skills-meta/.staging/unwanted"],
        Some(&one.root),
    )
    .unwrap();
    fs::create_dir_all(one.root.join(".skills-meta")).unwrap();
    std::os::unix::fs::symlink("/tmp", one.root.join(".skills-meta/escape")).unwrap();
    git(&["add", ".skills-meta/escape"], Some(&one.root)).unwrap();
    git(
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-m",
            "bad metadata symlink",
        ],
        Some(&one.root),
    )
    .unwrap();
    git(&["push", "origin", "main"], Some(&one.root)).unwrap();
    assert!(
        run(&two)
            .unwrap_err()
            .to_string()
            .contains("metadata cannot be a symlink")
    );
    assert_eq!(before, head(&two));
}

#[test]
fn first_pull_accepts_generated_layout_declaration_tracked_by_remote() {
    use skills::tag::Tag;

    let tmp = DownloadDir::new("root-bootstrap-declaration").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);

    let remote_home = ws(&tmp.path().join("remote"));
    remote_home
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "remote".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let remote_home = ws(&remote_home.root);
    configure(&remote_home, &repo);
    run(&remote_home).unwrap();

    let local = ws(&tmp.path().join("local"));
    local
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "local".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let local = ws(&local.root);
    let declaration = fs::read(local.root.join(".skills-meta/format.toml")).unwrap();
    configure(&local, &repo);

    run(&local).unwrap();

    assert!(local.tags.load("local").unwrap().is_some());
    assert!(local.tags.load("remote").unwrap().is_some());
    assert_eq!(
        fs::read(local.root.join(".skills-meta/format.toml")).unwrap(),
        declaration
    );
    assert_eq!(
        git(
            &["ls-files", "--", ".skills-meta/format.toml"],
            Some(&local.root)
        )
        .unwrap()
        .trim(),
        ".skills-meta/format.toml"
    );
    assert!(
        git(&["status", "--short"], Some(&local.root))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn first_pull_drops_generated_declaration_for_a_pre_format_remote() {
    use skills::tag::Tag;

    let tmp = DownloadDir::new("root-bootstrap-pre-format").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);

    // A remote last written by a build that predates format.toml.
    let remote_home = ws(&tmp.path().join("remote"));
    configure(&remote_home, &repo);
    assert!(!remote_home.root.join(".skills-meta/format.toml").exists());
    write(
        &remote_home,
        ".skills-meta/config.toml",
        "schema = 1\ntags = [{ name = 'remote', skills = ['one'] }]\n",
    );
    commit(&remote_home, "pre-format metadata");
    git(
        &["push", "origin", "HEAD:refs/heads/main"],
        Some(&remote_home.root),
    )
    .unwrap();

    let local = ws(&tmp.path().join("local"));
    local
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "local".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let local = ws(&local.root);
    assert!(local.root.join(".skills-meta/format.toml").exists());
    configure(&local, &repo);

    run(&local).unwrap();

    assert!(!local.root.join(".skills-meta/format.toml").exists());
    assert!(
        git(
            &["ls-files", "--", ".skills-meta/format.toml"],
            Some(&local.root)
        )
        .unwrap()
        .trim()
        .is_empty()
    );
    let reopened = Workspace::open(&local.root).unwrap();
    assert!(reopened.migration.is_some());
    assert!(reopened.tags.load("remote").unwrap().is_some());
    assert!(reopened.tags.load("local").unwrap().is_some());
    assert!(local.root.join(".skills-meta/format.toml").exists());
}

#[test]
fn failed_first_pull_restores_generated_declaration_and_preserves_different_config() {
    use skills::tag::Tag;

    let tmp = DownloadDir::new("root-bootstrap-restore-declaration").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);

    let remote_home = ws(&tmp.path().join("remote"));
    remote_home
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "remote".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let remote_home = ws(&remote_home.root);
    write(
        &remote_home,
        ".skills-meta/config.toml",
        "# remote config\n",
    );
    configure(&remote_home, &repo);
    run(&remote_home).unwrap();

    let local = ws(&tmp.path().join("local"));
    local
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "local".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let local = ws(&local.root);
    let declaration = fs::read(local.root.join(".skills-meta/format.toml")).unwrap();
    let local_config = b"# local config\n";
    fs::write(local.root.join(".skills-meta/config.toml"), local_config).unwrap();
    configure(&local, &repo);

    let error = run(&local).unwrap_err().to_string();

    assert!(error.contains("untracked working tree files would be overwritten"));
    assert_eq!(
        fs::read(local.root.join(".skills-meta/format.toml")).unwrap(),
        declaration
    );
    assert_eq!(
        fs::read(local.root.join(".skills-meta/config.toml")).unwrap(),
        local_config
    );
}

#[test]
fn first_pull_refuses_a_different_local_layout_declaration() {
    use skills::tag::Tag;

    let tmp = DownloadDir::new("root-bootstrap-different-declaration").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);

    let remote_home = ws(&tmp.path().join("remote"));
    remote_home
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "remote".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let remote_home = ws(&remote_home.root);
    configure(&remote_home, &repo);
    run(&remote_home).unwrap();

    let local = ws(&tmp.path().join("local"));
    local
        .tags
        .save(&Tag {
            skills: Vec::new(),
            name: "local".into(),
            color: None,
            description: None,
        })
        .unwrap();
    let local = ws(&local.root);
    let edited = b"# local edit\nlayout = 1\n";
    fs::write(local.root.join(".skills-meta/format.toml"), edited).unwrap();
    configure(&local, &repo);

    let error = run(&local).unwrap_err().to_string();

    assert!(error.contains("untracked working tree files would be overwritten"));
    assert_eq!(
        fs::read(local.root.join(".skills-meta/format.toml")).unwrap(),
        edited
    );
}

#[test]
fn first_pull_preserves_ignored_local_files_and_legacy_backups_require_migration() {
    let tmp = DownloadDir::new("root-bootstrap").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    configure(&one, &repo);
    write(&one, "private.txt", "remote contents");
    run(&one).unwrap();
    let two = ws(&tmp.path().join("two"));
    configure(&two, &repo);
    let exclude = two.root.join(".git/info/exclude");
    let mut text = fs::read_to_string(&exclude).unwrap();
    text.push_str("\n/private.txt\n");
    fs::write(exclude, text).unwrap();
    write(&two, "private.txt", "local private contents");
    assert!(run(&two).is_err());
    assert_eq!(
        fs::read_to_string(two.root.join("private.txt")).unwrap(),
        "local private contents"
    );
    write(&one, ".skills-sync.json", "{\"skills\":{}}");
    git(&["add", ".skills-sync.json"], Some(&one.root)).unwrap();
    git(
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-m",
            "legacy layout",
        ],
        Some(&one.root),
    )
    .unwrap();
    git(&["push", "origin", "main"], Some(&one.root)).unwrap();
    let three = ws(&tmp.path().join("three"));
    configure(&three, &repo);
    assert!(
        run(&three)
            .unwrap_err()
            .to_string()
            .contains("legacy per-skill backup")
    );
    assert!(!three.root.join(".skills-sync.json").exists());
}

fn cli_configure(root: &Path, url: &Path, branch: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_skills"))
        .arg("--root")
        .arg(root)
        .args(["sync", "configure"])
        .arg(url)
        .args(["--branch", branch])
        .output()
        .unwrap()
}

fn assert_configures(root: &Path, url: &Path, branch: &str) {
    let output = cli_configure(root, url, branch);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn configure_error(root: &Path, url: &Path, branch: &str) -> String {
    let output = cli_configure(root, url, branch);
    assert!(!output.status.success(), "configure should have failed");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Origin URL, sync branch and the raw automatic-sync value.
fn sync_settings(root: &Path) -> [Option<String>; 3] {
    ["remote.origin.url", "skills.sync-branch", "skills.autosync"].map(|key| {
        git(&["config", "--local", "--get", key], Some(root))
            .ok()
            .map(|value| value.trim().to_owned())
    })
}

fn expected_settings(url: &Path, branch: &str, automatic: &str) -> [Option<String>; 3] {
    [url.to_str().unwrap(), branch, automatic].map(|value| Some(value.to_owned()))
}

fn reject_pushes(repo: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let hook = repo.join("hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho 'pushes are closed' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn configure_with_an_unusable_remote_leaves_a_fresh_root_untouched() {
    let tmp = DownloadDir::new("root-configure-remote").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    write(&one, "one", "first machine");
    let before = directory_entries(&one.root);

    let error = configure_error(&one.root, &tmp.path().join("missing.git"), "main");
    assert!(error.contains("missing.git"), "{error}");
    assert_eq!(directory_entries(&one.root), before);

    assert_configures(&one.root, &repo, "main");
    assert_eq!(
        sync_settings(&one.root),
        expected_settings(&repo, "main", "true")
    );
    assert_eq!(
        git(&["show", "main:one"], Some(&repo)).unwrap(),
        "first machine"
    );

    let two = ws(&tmp.path().join("two"));
    write(&two, "two", "second machine");
    let before = directory_entries(&two.root);
    let error = configure_error(&two.root, &repo, "mian");
    assert!(error.contains("configured branch is missing"), "{error}");
    assert_eq!(directory_entries(&two.root), before);
}

#[test]
fn configure_does_not_print_credentials_from_the_url() {
    let tmp = DownloadDir::new("root-configure-credentials").unwrap();
    let one = ws(&tmp.path().join("one"));
    let error = configure_error(
        &one.root,
        Path::new("http://user:sample-token@127.0.0.1:1/backup.git"),
        "main",
    );
    assert!(error.contains("ls-remote"), "{error}");
    assert!(!error.contains("sample-token"), "{error}");
}

#[test]
fn configure_with_a_wrong_branch_can_be_corrected() {
    let tmp = DownloadDir::new("root-configure-branch").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    write(&one, "one", "first machine");
    assert_configures(&one.root, &repo, "main");

    let two = ws(&tmp.path().join("two"));
    configure_error(&two.root, &repo, "mian");
    assert_configures(&two.root, &repo, "main");
    assert_eq!(
        sync_settings(&two.root),
        expected_settings(&repo, "main", "true")
    );
    assert_eq!(
        fs::read_to_string(two.root.join("one")).unwrap(),
        "first machine"
    );
}

#[test]
fn configure_resolves_a_relative_url_from_a_fresh_root_inside_another_repository() {
    let tmp = DownloadDir::new("root-configure-relative").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let parent = tmp.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    git(&["init", "--initial-branch=main"], Some(&parent)).unwrap();
    let one = ws(&parent.join("one"));
    write(&one, "file", "content");

    let url = Path::new("../../remote.git");
    assert_configures(&one.root, url, "main");
    assert_eq!(
        sync_settings(&one.root),
        expected_settings(url, "main", "true")
    );
    assert_eq!(sync_settings(&parent), [None, None, None]);
    assert_eq!(git(&["show", "main:file"], Some(&repo)).unwrap(), "content");
}

#[test]
fn configure_applies_git_settings_selected_by_the_origin_url() {
    let tmp = DownloadDir::new("root-configure-include").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    write(&one, "file", "content");
    let included = tmp.path().join("work.gitconfig");
    fs::write(
        &included,
        format!(
            "[url \"{}/\"]\n\tinsteadOf = work://\n",
            tmp.path().display()
        ),
    )
    .unwrap();
    let global = tmp.path().join("global.gitconfig");
    fs::write(
        &global,
        format!(
            "[includeIf \"hasconfig:remote.*.url:work://**\"]\n\tpath = {}\n",
            included.display()
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_skills"))
        .env("GIT_CONFIG_GLOBAL", &global)
        .arg("--root")
        .arg(&one.root)
        .args(["sync", "configure", "work://remote.git"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        sync_settings(&one.root),
        expected_settings(Path::new("work://remote.git"), "main", "true")
    );
    assert_eq!(git(&["show", "main:file"], Some(&repo)).unwrap(), "content");
}

#[test]
fn configure_refused_by_the_remote_keeps_the_backup_commit_but_no_settings() {
    let tmp = DownloadDir::new("root-configure-push").unwrap();
    let closed = tmp.path().join("closed.git");
    remote(&closed);
    reject_pushes(&closed);
    let one = ws(&tmp.path().join("one"));
    write(
        &one,
        "a/SKILL.md",
        "---\nname: a\ndescription: sample\n---\nBody",
    );

    let error = configure_error(&one.root, &closed, "main");
    assert!(error.contains("pushes are closed"), "{error}");
    assert!(error.contains("backup settings"), "{error}");
    assert_eq!(sync_settings(&one.root), [None, None, None]);
    assert!(git(&["remote"], Some(&one.root)).unwrap().trim().is_empty());
    assert!(
        git(&["show", "HEAD:a/SKILL.md"], Some(&one.root))
            .unwrap()
            .contains("Body")
    );

    let output = Command::new(env!("CARGO_BIN_EXE_skills"))
        .arg("--root")
        .arg(&one.root)
        .args(["tag", "add", "a", "sample"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("Root backup pending"), "{stderr}");

    let open = tmp.path().join("open.git");
    remote(&open);
    assert_configures(&one.root, &open, "main");
    assert_eq!(
        sync_settings(&one.root),
        expected_settings(&open, "main", "true")
    );
    assert_eq!(
        head(&one),
        git(&["rev-parse", "main"], Some(&open)).unwrap()
    );
}

#[test]
fn configure_blocked_by_a_local_file_can_be_repeated_after_removing_it() {
    let tmp = DownloadDir::new("root-configure-checkout").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    write(&one, "shared", "remote");
    assert_configures(&one.root, &repo, "main");

    let two = ws(&tmp.path().join("two"));
    write(&two, "shared", "local");
    let error = configure_error(&two.root, &repo, "main");
    assert!(error.contains("shared"), "{error}");
    assert_eq!(sync_settings(&two.root), [None, None, None]);
    assert_eq!(
        fs::read_to_string(two.root.join("shared")).unwrap(),
        "local"
    );

    fs::remove_file(two.root.join("shared")).unwrap();
    assert_configures(&two.root, &repo, "main");
    assert_eq!(
        fs::read_to_string(two.root.join("shared")).unwrap(),
        "remote"
    );
}

#[test]
fn failed_configure_keeps_the_settings_of_a_configured_root() {
    let tmp = DownloadDir::new("root-configure-again").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let one = ws(&tmp.path().join("one"));
    write(&one, "file", "first");
    assert_configures(&one.root, &repo, "main");
    git(&["branch", "other", "main"], Some(&repo)).unwrap();
    let enabled = expected_settings(&repo, "main", "true");

    let another = tmp.path().join("another.git");
    remote(&another);
    let error = configure_error(&one.root, &another, "main");
    assert!(error.contains("origin already points"), "{error}");
    assert_eq!(sync_settings(&one.root), enabled);

    reject_pushes(&repo);
    write(&one, "file", "second");
    let error = configure_error(&one.root, &repo, "main");
    assert!(error.contains("pushes are closed"), "{error}");
    assert_eq!(sync_settings(&one.root), enabled);

    git(&["checkout", "-b", "other"], Some(&one.root)).unwrap();
    let error = configure_error(&one.root, &repo, "other");
    assert!(error.contains("pushes are closed"), "{error}");
    assert_eq!(sync_settings(&one.root), enabled);
    git(&["checkout", "main"], Some(&one.root)).unwrap();

    sync::disable(&one).unwrap();
    let disabled = expected_settings(&repo, "main", "false");
    let error = configure_error(&one.root, &repo, "main");
    assert!(error.contains("pushes are closed"), "{error}");
    assert_eq!(sync_settings(&one.root), disabled);
    let offline = tmp.path().join("offline.git");
    fs::rename(&repo, &offline).unwrap();
    configure_error(&one.root, &repo, "main");
    assert_eq!(sync_settings(&one.root), disabled);

    fs::rename(&offline, &repo).unwrap();
    fs::remove_file(repo.join("hooks/pre-receive")).unwrap();
    assert_configures(&one.root, &repo, "main");
    assert_eq!(sync_settings(&one.root), enabled);
    assert_eq!(git(&["show", "main:file"], Some(&repo)).unwrap(), "second");
}

#[test]
fn sync_snapshots_accept_colons_and_ignore_status_branch() {
    let tmp = DownloadDir::new("root-colon").unwrap();
    let repo = tmp.path().join("remote.git");
    remote(&repo);
    let root = ws(&tmp.path().join("a:b"));
    configure(&root, &repo);
    write(&root, "file", "one");
    run(&root).unwrap();
    git(&["config", "status.branch", "true"], Some(&root.root)).unwrap();
    assert!(sync::status(&root, false).unwrap().changes.is_empty());
    write(&root, ".skills-meta/.metadata.lock", "locked");
    assert!(!sync::worktree_snapshot(&root).unwrap().has_local_changes);
    let lock = root.root.join(".git/skills-sync.lock");
    fs::write(&lock, "").unwrap();
    let guard = sync::MutationGuard::acquire(&root, "first").unwrap();
    assert!(sync::MutationGuard::acquire(&root, "second").is_err());
    drop(guard);
    assert!(!lock.exists());
}
