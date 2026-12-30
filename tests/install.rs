//! Installing from a repository: subdirectory installs, the several-skills
//! question, name clashes, and the clean update path.
mod common;

use skills::Workspace;
use skills::config::{AgentConfig, Config};
use skills::hash::hash_directory;
use skills::meta::Source;
use skills::ops::install::{self, NotOneSkill};
use skills::ops::update::{self, Take};
use skills::reconcile::SkillStatus;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

/// A skills root with no agents: nothing here deploys, so agent directories
/// would only add noise to what install and update actually do.
struct Fixture {
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("skills-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("skills");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = Config {
            tags_enabled: true,
            schema: 1,
            agents: vec![],
            tags: vec![],
            search: Default::default(),
            ui: Default::default(),
            sync: Default::default(),
        };
        cfg.save(&root).unwrap();
        Self { base, root }
    }

    fn ws(&self) -> Workspace {
        Workspace::open(&self.root).unwrap()
    }

    fn staging_empty(&self) -> bool {
        !self
            .root
            .join(".skills-meta/.staging")
            .read_dir()
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
    }

    fn cli(&self, args: &[&str]) -> Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_skills"))
            .arg("--root")
            .arg(&self.root)
            .args(args)
            .current_dir(&self.base)
            .output()
            .unwrap()
    }

    /// Run a listing that must succeed and leave every file in the root as it was.
    fn list(&self, args: &[&str]) -> String {
        self.ws(); // The first open stamps the layout version.
        let before = tree(&self.root);
        let out = self.cli(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(tree(&self.root), before, "{args:?} changed the Library");
        String::from_utf8(out.stdout).unwrap()
    }
}

/// Every path below `dir`, hidden ones included, with file contents.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Option<String>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|entry| {
            let entry = entry.unwrap();
            let content = entry
                .file_type()
                .is_file()
                .then(|| std::fs::read_to_string(entry.path()).unwrap());
            (entry.into_path(), content)
        })
        .collect()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn git(args: &[&str], cwd: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn skill_md(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {body}\n---\n{body}\n")
}

/// Create a repository at `dir` with an initial commit, returning its revision.
fn init_repo(dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git(&["init", "-q", "-b", "main"], dir);
    git(&["config", "user.email", "t@example.com"], dir);
    git(&["config", "user.name", "t"], dir);
    commit(dir, "init")
}

fn commit(dir: &Path, msg: &str) -> String {
    git(&["add", "-A"], dir);
    git(&["commit", "-q", "--allow-empty", "-m", msg], dir);
    git(&["rev-parse", "HEAD"], dir)
}

fn url_of(dir: &Path) -> String {
    format!("file://{}", dir.display())
}

/// `Fetched` is not `Debug`, so `unwrap_err` cannot be used on a fetch.
fn fetch_err(ws: &Workspace, r: &install::InstallRef) -> anyhow::Error {
    match install::fetch(ws, r) {
        Ok(f) => panic!("expected a failure, fetched {}", f.skill_dir.display()),
        Err(e) => e,
    }
}

/// A repo whose skill lives in a subdirectory: the subdirectory alone lands in
/// the root, and everything needed to update it later is recorded.
#[test]
fn install_from_repo_subdirectory() {
    let f = Fixture::new("subdir");
    let ws = f.ws();
    let up = f.base.join("upstream");
    write(&up.join("README.md"), "not part of the skill\n");
    write(
        &up.join("skills/writer/SKILL.md"),
        &skill_md("writer", "v1"),
    );
    write(&up.join("skills/writer/ref/notes.md"), "notes v1\n");
    let rev = init_repo(&up);

    // No branch is passed, so the recorded branch has to come from the clone.
    let r = install::parse_ref(&url_of(&up), None, Some("skills/writer")).unwrap();
    let key = install::install(&ws, &r, None).unwrap();
    assert_eq!(key, "writer", "the subpath names the skill");

    let dir = f.root.join("writer");
    assert!(dir.join("SKILL.md").is_file());
    assert_eq!(
        std::fs::read_to_string(dir.join("ref/notes.md")).unwrap(),
        "notes v1\n",
        "nested files come across"
    );
    assert!(!dir.join("README.md").exists(), "only the subpath is taken");
    assert!(!dir.join(".git").exists());

    let snap = ws.scan().unwrap();
    let rec = snap.get("writer").unwrap();
    assert_eq!(rec.status, SkillStatus::Repository);
    match &rec.source {
        Some(Source::Git {
            url,
            subpath,
            branch,
            revision,
        }) => {
            assert_eq!(url, &url_of(&up));
            assert_eq!(subpath.as_deref(), Some("skills/writer"));
            assert_eq!(branch.as_deref(), Some("main"));
            assert_eq!(revision.as_deref(), Some(rev.as_str()));
        }
        other => panic!("unexpected source {other:?}"),
    }
    assert_eq!(
        rec.baseline_hash.as_deref(),
        Some(hash_directory(&dir).unwrap().as_str()),
        "baseline is the hash of what was installed"
    );
    assert!(f.staging_empty(), "staging cleaned");
}

/// Pointing at a repository of many skills is a question, not a failure.
#[test]
fn several_skills_reports_choices() {
    let f = Fixture::new("choices");
    let ws = f.ws();
    let up = f.base.join("many");
    write(&up.join("skills/beta/SKILL.md"), &skill_md("beta", "b"));
    write(&up.join("skills/alpha/SKILL.md"), &skill_md("alpha", "a"));
    write(&up.join("tools/gamma/SKILL.md"), &skill_md("gamma", "g"));
    // Hidden directories are not offered even though they hold a SKILL.md.
    write(&up.join(".archive/old/SKILL.md"), &skill_md("old", "o"));
    init_repo(&up);

    let r = install::parse_ref(&url_of(&up), None, None).unwrap();
    let err = fetch_err(&ws, &r);
    let choice = err
        .downcast_ref::<NotOneSkill>()
        .unwrap_or_else(|| panic!("expected NotOneSkill, got {err:#}"));
    assert_eq!(
        choice.choices,
        ["skills/alpha", "skills/beta", "tools/gamma"]
    );

    // Choices stay relative to the repository root even when the reference
    // already narrowed to a subdirectory, because that is what a caller passes
    // back as the subpath on the second attempt.
    let r = install::parse_ref(&url_of(&up), None, Some("skills")).unwrap();
    let err = fetch_err(&ws, &r);
    let choice = err.downcast_ref::<NotOneSkill>().unwrap();
    assert_eq!(choice.choices, ["skills/alpha", "skills/beta"]);

    // And that subpath really does install, which is the point of reporting it.
    let r = install::parse_ref(&url_of(&up), None, Some(&choice.choices[0])).unwrap();
    assert_eq!(install::install(&ws, &r, None).unwrap(), "alpha");

    // A repository holding no skill at all is an ordinary failure.
    let empty = f.base.join("empty");
    write(&empty.join("README.md"), "nothing here\n");
    init_repo(&empty);
    let r = install::parse_ref(&url_of(&empty), None, None).unwrap();
    let err = fetch_err(&ws, &r);
    assert!(
        err.downcast_ref::<NotOneSkill>().is_none(),
        "nothing to choose between"
    );
    assert!(
        format!("{err:#}").contains("no SKILL.md"),
        "unexpected message: {err:#}"
    );
    assert!(f.staging_empty(), "a failed fetch leaves no staging behind");
}

#[test]
fn discover_finds_nested_skills_and_skips_dot_dirs() {
    let f = Fixture::new("discover");
    let tree = f.base.join("tree");
    write(&tree.join("SKILL.md"), &skill_md("root", "r"));
    write(&tree.join("b/SKILL.md"), &skill_md("b", "b"));
    write(&tree.join("a/nested/SKILL.md"), &skill_md("nested", "n"));
    write(&tree.join(".hidden/SKILL.md"), &skill_md("hidden", "h"));
    write(&tree.join("c/.hidden/SKILL.md"), &skill_md("hidden", "h"));
    write(&tree.join("d/SKILL.md.bak"), "not a skill\n");

    assert_eq!(install::discover(&tree), ["a/nested", "b"]);
    assert_eq!(
        install::discover(&tree.join("d")),
        Vec::<String>::new(),
        "SKILL.md.bak is not SKILL.md"
    );
}

/// The second install must not damage the first one's directory or metadata.
#[test]
fn duplicate_name_fails_and_keeps_the_first() {
    let f = Fixture::new("dup");
    let ws = f.ws();
    let up = f.base.join("first");
    write(&up.join("SKILL.md"), &skill_md("dup", "first"));
    let rev = init_repo(&up);
    let r = install::parse_ref(&url_of(&up), Some("main"), None).unwrap();
    assert_eq!(install::install(&ws, &r, Some("dup")).unwrap(), "dup");

    // A different source, same name.
    let other = f.base.join("second");
    write(&other.join("SKILL.md"), &skill_md("dup", "second"));
    let r2 = install::parse_ref(other.to_str().unwrap(), None, None).unwrap();
    let err = install::install(&ws, &r2, Some("dup")).unwrap_err();
    assert!(
        format!("{err:#}").contains("already exists"),
        "unexpected message: {err:#}"
    );

    assert_eq!(
        std::fs::read_to_string(f.root.join("dup/SKILL.md")).unwrap(),
        skill_md("dup", "first"),
        "the installed skill is untouched"
    );
    let snap = ws.scan().unwrap();
    let rec = snap.get("dup").unwrap();
    assert_eq!(rec.status, SkillStatus::Repository);
    match &rec.source {
        Some(Source::Git { url, revision, .. }) => {
            assert_eq!(url, &url_of(&up));
            assert_eq!(revision.as_deref(), Some(rev.as_str()));
        }
        other => panic!("source was overwritten: {other:?}"),
    }
    assert!(
        f.staging_empty(),
        "the failed install cleaned up after itself"
    );
}

/// The uncomplicated update: nothing changed locally, so the upstream tree
/// simply replaces the local one and the recorded revision moves with it.
#[test]
fn check_and_update_without_local_changes() {
    let f = Fixture::new("update");
    let ws = f.ws();
    let up = f.base.join("upstream");
    write(&up.join("skills/up/SKILL.md"), &skill_md("up", "v1"));
    write(&up.join("skills/up/extra.md"), "extra v1\n");
    let rev1 = init_repo(&up);

    let r = install::parse_ref(&url_of(&up), Some("main"), Some("skills/up")).unwrap();
    assert_eq!(install::install(&ws, &r, None).unwrap(), "up");
    let dir = f.root.join("up");

    let c = update::check(&ws, "up").unwrap();
    assert!(!c.update_available);
    assert_eq!(c.remote, rev1);
    assert_eq!(c.installed.as_deref(), Some(rev1.as_str()));

    // Upstream rewrites SKILL.md, drops a file and adds another.
    write(&up.join("skills/up/SKILL.md"), &skill_md("up", "v2"));
    std::fs::remove_file(up.join("skills/up/extra.md")).unwrap();
    write(&up.join("skills/up/added.md"), "added v2\n");
    let rev2 = commit(&up, "v2");
    assert_ne!(rev1, rev2);

    let c = update::check(&ws, "up").unwrap();
    assert!(c.update_available);
    assert_eq!(c.remote, rev2);
    assert_eq!(c.branch.as_deref(), Some("main"));

    let snap = ws.scan().unwrap();
    let prepared = update::prepare(&ws, &snap, "up").unwrap();
    assert!(
        !prepared.needs_resolution(),
        "an unmodified skill has nothing to resolve"
    );
    assert_eq!(prepared.from_revision.as_deref(), Some(rev1.as_str()));
    assert_eq!(prepared.to_revision, rev2);
    assert!(!prepared.workdir.starts_with(&ws.root));
    assert_eq!(
        prepared.workdir.parent(),
        Some(std::env::temp_dir().as_path())
    );
    assert!(
        f.staging_empty(),
        "preparing an update writes nothing to central staging"
    );
    update::apply(&ws, &prepared, Take::Upstream, &Default::default()).unwrap();

    assert_eq!(
        std::fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        skill_md("up", "v2")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("added.md")).unwrap(),
        "added v2\n"
    );
    assert!(
        !dir.join("extra.md").exists(),
        "a file dropped upstream is dropped locally"
    );

    let snap = ws.scan().unwrap();
    let rec = snap.get("up").unwrap();
    assert_eq!(
        rec.status,
        SkillStatus::Repository,
        "the update is not a local modification"
    );
    assert_eq!(
        rec.baseline_hash.as_deref(),
        Some(hash_directory(&dir).unwrap().as_str())
    );
    match &rec.source {
        Some(Source::Git { revision, .. }) => assert_eq!(revision.as_deref(), Some(rev2.as_str())),
        other => panic!("unexpected source {other:?}"),
    }
    assert!(!update::check(&ws, "up").unwrap().update_available);
    assert!(
        !prepared.workdir.exists(),
        "download cleaned after applying"
    );
    assert!(f.staging_empty(), "staging cleaned");
}

/// Installing from a directory copies it; the original must survive so a
/// mistyped name cannot cost the user their working copy.
#[test]
fn install_from_local_directory_copies() {
    let f = Fixture::new("local");
    let ws = f.ws();
    let src = f.base.join("workshop/handy");
    write(&src.join("SKILL.md"), &skill_md("handy", "local"));
    write(&src.join("ref/data.txt"), "payload\n");

    let r = install::parse_ref(src.to_str().unwrap(), None, None).unwrap();
    assert_eq!(install::install(&ws, &r, None).unwrap(), "handy");

    assert!(
        src.join("SKILL.md").is_file(),
        "source was copied, not moved"
    );
    assert_eq!(
        std::fs::read_to_string(src.join("ref/data.txt")).unwrap(),
        "payload\n"
    );
    let dir = f.root.join("handy");
    assert_eq!(
        hash_directory(&dir).unwrap(),
        hash_directory(&src).unwrap(),
        "the copy is identical"
    );

    let snap = ws.scan().unwrap();
    let rec = snap.get("handy").unwrap();
    assert_eq!(rec.status, SkillStatus::Local);
    assert!(rec.source.is_none());
    assert_eq!(rec.baseline_hash.as_deref(), None);
    assert!(f.staging_empty(), "staging cleaned");
}

/// `--list` on a skill directory names it and installs nothing, whatever
/// install options come with it.
#[test]
fn listing_a_local_skill_does_not_install_it() {
    let f = Fixture::new("list-one");
    let agent = f.base.join("agent");
    let mut cfg = Config::load(&f.root).unwrap();
    cfg.agents.push(AgentConfig {
        key: "sample".into(),
        name: "Sample".into(),
        skills_dir: agent.display().to_string(),
    });
    cfg.save(&f.root).unwrap();
    write(&f.base.join("handy/SKILL.md"), &skill_md("handy", "local"));
    let src = f.base.join("handy").canonicalize().unwrap();

    let text = f.list(&["install", "./handy", "--list"]);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].ends_with(&format!("skills install {}", src.display())),
        "the only skill is installed by passing the same path: {text}"
    );
    assert_eq!(lines[1], ".");

    f.list(&[
        "install", "./handy", "--list", "--name", "other", "--deploy", "sample",
    ]);
    assert!(!agent.exists(), "nothing is deployed");

    let out = f.cli(&["install", "./handy"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(f.root.join("handy/SKILL.md").is_file());
}

/// A directory of skills is searched the way a fetched repository is.
#[test]
fn listing_a_local_directory_shows_every_skill_below_it() {
    let f = Fixture::new("list-many");
    let src = f.base.join("workshop");
    write(&src.join("writer/SKILL.md"), &skill_md("writer", "w"));
    write(
        &src.join("a/b/c/d/e/deep/SKILL.md"),
        &skill_md("deep", "nested"),
    );
    write(&src.join("broken/SKILL.md"), "no frontmatter here\n");
    write(&src.join(".hidden/SKILL.md"), &skill_md("hidden", "h"));
    std::os::unix::fs::symlink("writer", src.join("linked")).unwrap();
    let src = src.canonicalize().unwrap();

    let text = f.list(&["install", "./workshop", "--list"]);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(
        lines[1..],
        [
            "a/b/c/d/e/deep",
            "broken [invalid: no YAML frontmatter]",
            "writer"
        ]
    );
    assert!(
        lines[0].ends_with(&format!("skills install {}/SKILL", src.display())),
        "{text}"
    );
    assert!(
        !text.contains("--select") && !text.contains("--all"),
        "neither option applies to a local path: {text}"
    );

    let json: serde_json::Value =
        serde_json::from_str(&f.list(&["--json", "install", "./workshop", "--list"])).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "repository": null,
            "choices": ["a/b/c/d/e/deep", "broken", "writer"],
            "invalid": {"broken": "no YAML frontmatter"},
            "installed": [],
        })
    );

    // The directory itself counts, under the same empty path a repository root has.
    write(&src.join("SKILL.md"), &skill_md("workshop", "outer"));
    let json: serde_json::Value =
        serde_json::from_str(&f.list(&["--json", "install", "./workshop", "--list"])).unwrap();
    assert_eq!(
        json["choices"],
        serde_json::json!(["", "a/b/c/d/e/deep", "broken", "writer"])
    );
}

/// A listing with nothing valid in it must not tell the user to install it.
#[test]
fn listing_an_invalid_local_skill_suggests_no_install() {
    let f = Fixture::new("list-invalid");
    write(&f.base.join("broken/SKILL.md"), "no frontmatter here\n");
    let text = f.list(&["install", "./broken", "--list"]);
    assert!(
        text.ends_with("\n. [invalid: no YAML frontmatter]\n"),
        "{text}"
    );
    assert!(!text.contains("skills install"), "{text}");
}

#[test]
fn listing_a_local_path_without_skills_fails() {
    let f = Fixture::new("list-none");
    std::fs::create_dir_all(f.base.join("empty")).unwrap();
    write(&f.base.join("handy/SKILL.md"), &skill_md("handy", "local"));
    f.ws(); // The first open stamps the layout version.
    let before = tree(&f.root);
    for (path, reason) in [
        ("./empty", "no SKILL.md found"),
        ("./handy/SKILL.md", "is not a directory"),
    ] {
        let out = f.cli(&["install", path, "--list"]);
        assert!(!out.status.success(), "{path}");
        assert!(out.stdout.is_empty(), "{path}");
        assert!(stderr(&out).contains(reason), "{path}: {}", stderr(&out));
    }
    assert_eq!(tree(&f.root), before);
}

/// Downloading and preparing are independent of the destination filesystem;
/// only publishing requires its staging directory.
#[test]
fn git_download_and_update_prepare_do_not_need_central_staging() {
    let f = Fixture::new("download-local");
    let ws = f.ws();
    let up = f.base.join("upstream");
    write(&up.join("SKILL.md"), &skill_md("local-download", "v1"));
    init_repo(&up);
    commit(&up, "another revision");
    let r = install::parse_ref(&url_of(&up), Some("main"), None).unwrap();
    let staging = f.root.join(".skills-meta/.staging");
    write(&staging, "staging unavailable");
    let fetched = install::fetch(&ws, &r).unwrap();
    assert_eq!(
        fetched.workdir.parent(),
        Some(std::env::temp_dir().as_path())
    );
    assert!(!fetched.workdir.starts_with(&ws.root));
    assert_eq!(git(&["rev-list", "--count", "HEAD"], &fetched.workdir), "1");
    std::fs::remove_dir_all(&fetched.workdir).unwrap();
    std::fs::remove_file(&staging).unwrap();
    install::install(&ws, &r, None).unwrap();

    write(&up.join("SKILL.md"), &skill_md("local-download", "v2"));
    commit(&up, "v2");
    std::fs::remove_dir_all(&staging).unwrap();
    write(&staging, "staging unavailable");
    let prepared = update::prepare(&ws, &ws.scan().unwrap(), "local-download").unwrap();
    assert!(!prepared.workdir.starts_with(&ws.root));
    assert!(update::apply(&ws, &prepared, Take::Upstream, &Default::default()).is_err());
    assert_eq!(
        std::fs::read_to_string(ws.skill_path("local-download").join("SKILL.md")).unwrap(),
        skill_md("local-download", "v1")
    );
    std::fs::remove_file(&staging).unwrap();
    update::apply(&ws, &prepared, Take::Upstream, &Default::default()).unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.skill_path("local-download").join("SKILL.md")).unwrap(),
        skill_md("local-download", "v2")
    );
    assert!(!prepared.workdir.exists());
    let other = update::prepare(&ws, &ws.scan().unwrap(), "local-download").unwrap();
    let path = other.workdir.clone();
    let preview = other.clone();
    drop(other);
    assert!(path.is_dir());
    drop(preview);
    assert!(!path.exists());
    assert!(f.staging_empty());
}
