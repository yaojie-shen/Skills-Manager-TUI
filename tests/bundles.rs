//! One entry per bundle, even for a client that follows directory links.
mod common;

use serde_json::Value;
use skills::ops::DownloadDir;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture {
    _temp: DownloadDir,
    library: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = DownloadDir::new("bundle").unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("home");
        let project = base.join("project");
        let library = base.join("library");
        for dir in [&home, &project, &library] {
            fs::create_dir(dir).unwrap();
        }
        Self {
            _temp: temp,
            library,
            home,
            project,
        }
    }

    fn write(&self, key: &str, name: &str, desc: &str, body: &str) {
        let dir = self.library.join(key);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n{body}"),
        )
        .unwrap();
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_skills"))
            .env("HOME", &self.home)
            .env("SKILLS_HOME", &self.library)
            .current_dir(&self.project)
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn fail(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn router_uses_only_headers_and_direct_load_uses_the_selected_source() {
    let f = Fixture::new();
    f.write(
        "one",
        "review",
        ">-\n  Translate letters.\n  翻译邀请函。",
        "[guide](references/guide.md)\n",
    );
    f.write("two", "review", "Review invoices", "OTHER_BODY");
    f.write("three", "mail", "Translate messages", "SECRET");
    let source = f.library.join("one");
    fs::create_dir(source.join("references")).unwrap();
    fs::write(source.join("references/guide.md"), "guide").unwrap();
    symlink(&source, f.library.join("alias")).unwrap();
    f.ok(&[
        "preset", "create", "pair", "--skill", "one", "--skill", "two",
    ]);
    f.ok(&[
        "bundle",
        "create",
        "router",
        "office",
        "--preset",
        "pair",
        "alias",
        "three",
        "-d",
        "Use for correspondence",
    ]);
    let show = f.ok(&["bundle", "show", "office"]);
    assert_eq!(show["members"].as_array().unwrap().len(), 3);
    assert_eq!(show["refreshed"], 0);
    let matched = f.ok(&["bundle", "find", "office", "请帮我翻译邀请函"]);
    let first = &matched["hits"][0];
    assert_eq!(first["description"], "Translate letters. 翻译邀请函。");
    assert_eq!(first["path"], source.join("SKILL.md").to_str().unwrap());
    assert_eq!(
        f.ok(&["bundle", "find", "office", "translate letters"])["hits"][0]["path"],
        first["path"]
    );
    assert_eq!(
        f.ok(&["bundle", "find", "office", "use review", "--limit", "1"])["status"],
        "ambiguous"
    );
    for task in ["", "absent", "OTHER_BODY", "SECRET"] {
        assert_eq!(
            f.ok(&["bundle", "find", "office", task])["status"],
            "no-match"
        );
    }
    // A body that cannot be decoded as UTF-8 cannot be used to build the index.
    fs::write(
        f.library.join("three/SKILL.md"),
        b"---\nname: mail\ndescription: Dispatch\n---\n\xff",
    )
    .unwrap();
    let index = f.ok(&["bundle", "show", "office"]);
    assert_eq!(index["refreshed"], 1);
    assert_eq!(index["unavailable"].as_object().unwrap().len(), 0);
    let loaded = f.ok(&["bundle", "load", "office", "--key", "one"]);
    assert_eq!(
        loaded["content"],
        fs::read_to_string(source.join("SKILL.md")).unwrap()
    );
    assert!(!loaded.to_string().contains("OTHER_BODY"));
    let path = PathBuf::from(loaded["path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(path.parent().unwrap().join("references/guide.md")).unwrap(),
        "guide"
    );
    f.fail(&["bundle", "load", "office", "--key", "../unknown"]);
}

#[test]
fn tree_reuses_sources_and_refreshes_affected_bundles_after_changes() {
    let mut f = Fixture::new();
    f.write("one", "review", "Letters", "alpha");
    f.write("two", "files", "Organize", "beta");
    f.ok(&[
        "bundle",
        "create",
        "tree",
        "work",
        "one",
        "--branch",
        "docs/review",
        "-d",
        "Use for work",
    ]);
    f.ok(&[
        "bundle",
        "create",
        "router",
        "tools",
        "one",
        "-d",
        "Use for letters",
    ]);
    for _ in 0..2 {
        f.ok(&["bundle", "add", "work", "one", "two", "--branch", "storage"]);
    }
    assert_eq!(
        f.ok(&["bundle", "branches", "work", "--branch", "docs"])["docs/review"],
        1
    );
    assert_eq!(
        f.ok(&["bundle", "show", "work"])["members"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        f.ok(&["bundle", "find", "work", "files", "--branch", "docs"])["status"],
        "no-match"
    );
    f.ok(&["bundle", "remove", "work", "one", "--branch", "storage"]);
    f.write("one", "updated", "底稿核对", "changed");
    for name in ["tools", "work"] {
        assert_eq!(
            f.ok(&["bundle", "find", name, "核对"])["hits"][0]["name"],
            "updated"
        );
        assert_eq!(f.ok(&["bundle", "show", name])["refreshed"], 0);
    }
    f.ok(&["rename", "one", "moved"]);
    let new = f.library.with_file_name("relocated");
    fs::rename(&f.library, &new).unwrap();
    f.library = new;
    for name in ["tools", "work"] {
        let result = f.ok(&["bundle", "find", name, "updated"]);
        assert_eq!(
            result["hits"][0]["path"],
            f.library.join("moved/SKILL.md").to_str().unwrap()
        );
        assert_eq!(result["hits"][0]["key"], "moved");
    }
    fs::rename(f.library.join("moved"), f.library.join("unknown")).unwrap();
    f.write("another", "updated", "底稿核对", "unrelated");
    let missing = f.ok(&["bundle", "find", "work", "updated"]);
    assert_eq!(missing["status"], "no-match");
    assert!(missing["unavailable"]["moved"].is_string());
    f.ok(&["bundle", "remove", "work", "moved"]);
    f.ok(&[
        "bundle",
        "add",
        "work",
        "unknown",
        "--branch",
        "docs/review",
    ]);
    assert_eq!(f.ok(&["bundle", "refresh", "work"])["refreshed"], 2);
}

#[test]
fn deployment_is_one_link_per_directory_and_preserves_independent_members() {
    let f = Fixture::new();
    f.write("one", "invoice", "Prepare documents", "private body");
    f.ok(&[
        "bundle",
        "create",
        "router",
        "office",
        "one",
        "-d",
        "Use for office tasks",
    ]);
    let dir = f.library.join(".skills-meta/bundles/office");
    for file in ["members.toml", "SKILL.md"] {
        let text = fs::read_to_string(dir.join(file)).unwrap();
        assert!(!text.contains(f.library.to_str().unwrap()));
        assert!(!text.contains("private body"));
    }
    f.ok(&["deploy", "one"]);
    for (scope, base) in [(&[][..], &f.home), (&["--local"][..], &f.project)] {
        let run = |args: &[&str]| f.ok(&[scope, args].concat());
        let preview = run(&["bundle", "deploy", "office", "--dry-run"]);
        assert!(!base.join(".claude/skills/office").exists());
        assert_eq!(preview["destinations"].as_array().unwrap().len(), 2);
        if scope.is_empty() {
            assert_eq!(preview["notices"].as_array().unwrap().len(), 2);
        }
        run(&["bundle", "deploy", "office"]);
        assert!(
            run(&["bundle", "deploy", "office"])["actions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        for target in [".agents/skills", ".claude/skills"] {
            let link = base.join(target).join("office");
            assert_eq!(link.canonicalize().unwrap(), dir);
            let files = walkdir::WalkDir::new(&link)
                .follow_links(true)
                .into_iter()
                .map(Result::unwrap)
                .filter(|e| e.file_name() == "SKILL.md")
                .count();
            assert_eq!(files, 1);
            assert!(
                fs::read_dir(&link)
                    .unwrap()
                    .all(|entry| !entry.unwrap().path().is_symlink())
            );
            let out = Command::new(env!("CARGO_BIN_EXE_skills"))
                .env_remove("SKILLS_HOME")
                .current_dir(&link)
                .args(["bundle", "load", "office", "--key", "one", "--from", "."])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(
                String::from_utf8(out.stdout)
                    .unwrap()
                    .contains("private body")
            );
        }
        run(&["bundle", "undeploy", "office"]);
        for target in [".agents/skills", ".claude/skills"] {
            assert_eq!(
                fs::symlink_metadata(base.join(target).join("office"))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::NotFound
            );
        }
        run(&["bundle", "undeploy", "office"]);
        assert_eq!(
            base.join(".agents/skills/invoice").is_symlink(),
            scope.is_empty()
        );
    }
    f.ok(&["undeploy", "one"]);
    assert!(f.library.join("one/SKILL.md").exists());
}

#[test]
fn paired_targets_are_preflighted_deduplicated_and_rolled_back() {
    let f = Fixture::new();
    f.write("one", "invoice", "Bills", "body");
    let a = f.project.join(".agents/skills");
    let b = f.project.join(".claude/skills");
    fs::create_dir_all(b.join("invoice")).unwrap();
    f.fail(&["--local", "deploy", "one"]);
    assert!(!a.exists());
    fs::remove_dir(b.join("invoice")).unwrap();
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(&b, fs::Permissions::from_mode(0o555)).unwrap();
        let error = f.run(&["--local", "deploy", "one"]);
        fs::set_permissions(&b, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!error.status.success());
        assert!(String::from_utf8_lossy(&error.stderr).contains("Rolled back"));
        assert!(!a.exists());
    }
    fs::create_dir_all(a.parent().unwrap()).unwrap();
    symlink(&b, &a).unwrap();
    let deployed = f.ok(&["--local", "deploy", "one"]);
    assert_eq!(deployed["destinations"].as_array().unwrap().len(), 1);
    f.ok(&["--local", "undeploy", "one"]);
    assert!(a.is_symlink());
    fs::remove_file(&a).unwrap();
    symlink(&f.home, &a).unwrap();
    f.fail(&["--local", "deploy", "one"]);
    assert!(!f.home.join("invoice").exists());
    assert!(!b.join("invoice").exists());
}

#[test]
fn unsafe_branches_alias_cycles_and_name_collisions_never_replace_data() {
    let f = Fixture::new();
    f.write("one", "invoice", "Bills", "body");
    symlink("loop", f.library.join("loop")).unwrap();
    symlink(&f.home, f.library.join("escape")).unwrap();
    fs::write(f.home.join("SKILL.md"), "---\nname: outside\n---\n").unwrap();
    f.write("../outside", "outside", "test", "body");
    f.write(".skills-meta/bundles/inside", "inside", "test", "body");
    for key in [
        "../outside",
        "loop",
        "escape",
        ".skills-meta/bundles/inside",
        ".skills-meta/bundles/work",
    ] {
        f.fail(&[
            "bundle",
            "create",
            "tree",
            "work",
            key,
            "-d",
            "Use for work",
        ]);
    }
    f.fail(&[
        "bundle",
        "create",
        "tree",
        "work",
        "one",
        "--branch",
        "work/../docs",
        "-d",
        "Use for docs",
    ]);
    f.fail(&[
        "bundle",
        "create",
        "tree",
        "invoice",
        "one",
        "-d",
        "Use for invoices",
    ]);
    f.ok(&[
        "bundle",
        "create",
        "tree",
        "work",
        "one",
        "-d",
        "Use for work",
    ]);
    f.fail(&[
        "bundle",
        "create",
        "router",
        "work",
        "one",
        "-d",
        "Use for work",
    ]);
    assert!(f.home.join("SKILL.md").exists());
}

#[test]
fn manager_update_is_visible_on_next_query_in_each_bundle() {
    use skills::{
        Workspace,
        ops::{
            git,
            install::{self, InstallRef},
            update::{self, Take, UpdateSession},
        },
    };
    let f = Fixture::new();
    let source = &f.project;
    git(&["init", "--initial-branch=main"], Some(source)).unwrap();
    let commit = |description: &str| {
        fs::write(
            source.join("SKILL.md"),
            format!("---\nname: letter\ndescription: {description}\n---\nBody {description}"),
        )
        .unwrap();
        git(&["add", "SKILL.md"], Some(source)).unwrap();
        git(
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                description,
            ],
            Some(source),
        )
        .unwrap();
    };
    commit("original");
    let mut ws = Workspace::open(&f.library).unwrap();
    ws.config.agents.clear();
    install::install(
        &ws,
        &InstallRef::Git {
            url: source.display().to_string(),
            branch: Some("main".into()),
            subpath: None,
        },
        Some("one"),
    )
    .unwrap();
    for kind in ["router", "tree"] {
        f.ok(&["bundle", "create", kind, kind, "one", "-d", "Write letters"]);
    }
    commit("replacement");
    let prepared = UpdateSession::default()
        .prepare(&ws.inventory().unwrap(), "one", &mut |_| {})
        .unwrap();
    update::apply(&ws, &prepared, Take::Upstream, &Default::default()).unwrap();
    for name in ["router", "tree"] {
        assert_eq!(
            f.ok(&["bundle", "find", name, "replacement"])["hits"][0]["key"],
            "one"
        );
        assert_eq!(
            f.ok(&["bundle", "find", name, "original"])["status"],
            "no-match"
        );
        assert!(
            f.ok(&["bundle", "load", name, "--key", "one"])["content"]
                .as_str()
                .unwrap()
                .ends_with("Body replacement")
        );
    }
}

#[test]
fn one_router_kind_grows_subdirectories_moves_renames_and_keeps_old_trees() {
    let f = Fixture::new();
    f.write("one", "review", "Review letters", "alpha");
    f.write("two", "files", "Organize folders", "beta");
    f.write("three", "tables", "Clean tables", "gamma");
    let text = |args: &[&str]| f.ok(args).to_string();

    // Empty first, then flat, without naming a kind. `router` is an alias.
    assert_eq!(
        f.ok(&["router", "create", "kit", "-d", "Office work"])["kind"],
        "router"
    );
    f.fail(&["bundle", "deploy", "kit", "--dry-run"]);
    f.ok(&["router", "add", "kit", "one", "two", "three"]);
    assert_eq!(f.ok(&["bundle", "branches", "kit"]), serde_json::json!({}));

    // Flat to nested: the key leaves the root and nothing else moves.
    f.ok(&["router", "move", "kit", "one", "--to", "docs/review"]);
    f.ok(&["router", "move", "kit", "three", "--to", "data"]);
    f.fail(&["router", "move", "kit", "one", "--to", "docs"]);
    assert_eq!(
        f.ok(&["bundle", "branches", "kit"]),
        serde_json::json!({"data": 1, "docs": 1})
    );
    let scoped = f.ok(&["bundle", "find", "kit", "review letters", "--dir", "docs"]);
    assert_eq!(scoped["hits"][0]["key"], "one");
    assert_eq!(
        f.ok(&[
            "bundle",
            "find",
            "kit",
            "review letters",
            "--branch",
            "data"
        ])["status"],
        "no-match"
    );
    assert_eq!(
        f.ok(&["bundle", "find", "kit", "organize folders"])["hits"][0]["key"],
        "two"
    );

    // A whole subdirectory moves with its levels and merges into the target.
    f.ok(&[
        "router", "move", "kit", "--branch", "docs", "--to", "writing",
    ]);
    f.fail(&[
        "router",
        "move",
        "kit",
        "--branch",
        "writing",
        "--to",
        "writing/x",
    ]);
    f.fail(&["router", "move", "kit", "--branch", "absent", "--to", "x"]);
    assert!(text(&["bundle", "show", "kit"]).contains("writing/review"));
    f.ok(&["router", "move", "kit", "--branch", "data", "--to", ""]);
    assert_eq!(
        f.ok(&["bundle", "branches", "kit"]),
        serde_json::json!({"writing": 1})
    );
    f.fail(&["router", "remove", "kit", "--all"]);
    f.ok(&["router", "remove", "kit", "--branch", "writing", "--all"]);
    assert_eq!(
        f.ok(&["bundle", "show", "kit"])["members"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Both destinations get the entry; a rename or delete waits for undeploy.
    f.ok(&["bundle", "deploy", "kit"]);
    for dir in [".agents/skills/kit", ".claude/skills/kit"] {
        assert!(f.home.join(dir).join("SKILL.md").is_file());
    }
    f.fail(&["router", "rename", "kit", "office"]);
    f.fail(&["router", "delete", "kit", "--yes"]);
    f.ok(&["bundle", "undeploy", "kit"]);
    f.ok(&["router", "rename", "kit", "office"]);
    f.ok(&["router", "describe", "office", "Everyday office work"]);
    let entry = f.library.join(".skills-meta/bundles/office/SKILL.md");
    let body = fs::read_to_string(&entry).unwrap();
    assert!(body.contains("name: office") && body.contains("Everyday office work"));
    assert!(!body.contains("kit") && !f.library.join(".skills-meta/bundles/kit").exists());
    assert_eq!(
        f.ok(&[
            "bundle",
            "find",
            "office",
            "organize folders",
            "--from",
            entry.parent().unwrap().to_str().unwrap()
        ])["hits"][0]["key"],
        "two"
    );
    // An entry edited by hand is never regenerated over.
    fs::write(&entry, format!("{body}\nmine\n")).unwrap();
    f.fail(&["router", "describe", "office", "Other"]);
    f.fail(&["router", "rename", "office", "kit"]);

    // The older Tree spelling still parses, lists and takes the new commands.
    f.ok(&[
        "bundle",
        "create",
        "tree",
        "old",
        "one",
        "--branch",
        "docs/review",
        "-d",
        "Old tree",
    ]);
    let manifest = f.library.join(".skills-meta/bundles/old/members.toml");
    assert!(
        fs::read_to_string(&manifest)
            .unwrap()
            .contains("kind = \"tree\"")
    );
    f.ok(&["router", "add", "old", "two"]);
    f.ok(&["router", "move", "old", "two", "--to", "docs"]);
    assert_eq!(
        f.ok(&["bundle", "branches", "old", "--branch", "docs"]),
        serde_json::json!({"docs/review": 1})
    );
    assert!(
        fs::read_to_string(&manifest)
            .unwrap()
            .contains("kind = \"tree\"")
    );

    // One damaged manifest neither hides the others nor blocks key renames.
    fs::write(
        f.library.join(".skills-meta/bundles/office/members.toml"),
        "broken",
    )
    .unwrap();
    let names: Vec<_> = f
        .ok(&["bundle", "list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["old"]);
    f.ok(&["rename", "two", "second"]);
    assert!(text(&["bundle", "show", "old"]).contains("second"));
    f.fail(&["router", "delete", "office"]);
    f.ok(&["router", "delete", "office", "--yes"]);
    assert!(!f.library.join(".skills-meta/bundles/office").exists());
}

#[test]
fn empty_subdirectories_persist_until_removed_and_tags_add_search_words() {
    let f = Fixture::new();
    f.write("asr", "video-asr", "Transcribe speech in a video", "alpha");
    f.write("fetch", "fetch", "Download files by contract_id", "beta");
    f.ok(&["router", "create", "kit", "-d", "Video work"]);

    // Created on their own, several levels deep, and still there on reopen.
    f.ok(&["router", "mkdir", "kit", "media/audio"]);
    f.ok(&["router", "mkdir", "kit", "drafts"]);
    f.fail(&["router", "mkdir", "kit", "media"]);
    f.fail(&["router", "mkdir", "kit", "../x"]);
    let branches = |path: &str| f.ok(&["router", "branches", "kit", "--dir", path]);
    assert_eq!(branches(""), serde_json::json!({"drafts": 0, "media": 0}));
    assert_eq!(branches("media"), serde_json::json!({"media/audio": 0}));

    // The last member leaving, by move or by removal, keeps the subdirectory.
    f.ok(&[
        "router",
        "add",
        "kit",
        "asr",
        "fetch",
        "--dir",
        "media/audio",
    ]);
    f.ok(&[
        "router",
        "move",
        "kit",
        "asr",
        "--dir",
        "media/audio",
        "--to",
        "drafts",
    ]);
    f.ok(&["router", "remove", "kit", "fetch"]);
    assert_eq!(branches("media"), serde_json::json!({"media/audio": 0}));
    f.ok(&["router", "remove", "kit", "asr", "--dir", "drafts"]);
    assert_eq!(branches(""), serde_json::json!({"drafts": 0, "media": 0}));

    // Empty ones rename, move and go like any other; deleting a skill keeps them.
    f.ok(&[
        "router",
        "move",
        "kit",
        "--dir",
        "drafts",
        "--to",
        "media/notes",
    ]);
    f.ok(&["router", "add", "kit", "asr", "--dir", "media/notes"]);
    f.ok(&["remove", "asr", "--yes"]);
    assert_eq!(
        branches("media"),
        serde_json::json!({"media/audio": 0, "media/notes": 0})
    );
    f.ok(&["router", "remove", "kit", "--dir", "media/audio", "--all"]);
    assert_eq!(branches("media"), serde_json::json!({"media/notes": 0}));
    // Taking the only child out leaves the parent, which the path implied.
    f.ok(&[
        "router",
        "move",
        "kit",
        "--dir",
        "media/notes",
        "--to",
        "notes",
    ]);
    assert_eq!(branches(""), serde_json::json!({"media": 0, "notes": 0}));
    f.ok(&["router", "remove", "kit", "--dir", "notes", "--all"]);
    f.ok(&["router", "remove", "kit", "--dir", "media", "--all"]);
    assert_eq!(branches(""), serde_json::json!({}));
    let manifest = f.library.join(".skills-meta/bundles/kit/members.toml");
    assert!(!fs::read_to_string(&manifest).unwrap().contains("media"));

    // A manifest written before empty subdirectories existed reads unchanged.
    fs::write(
        &manifest,
        "name = \"kit\"\nkind = \"tree\"\ndescription = \"Video work\"\n\n[branches]\n\"old/place\" = [\"fetch\"]\n",
    )
    .unwrap();
    assert_eq!(branches("old"), serde_json::json!({"old/place": 1}));

    // Words the description lacks come from Library tags (or a note).
    f.write("asr", "video-asr", "Transcribe speech in a video", "alpha");
    f.ok(&["router", "add", "kit", "asr"]);
    let status = |task: &str| f.ok(&["router", "find", "kit", task])["status"].clone();
    assert_eq!(status("转写字幕"), "no-match");
    assert_eq!(status("按合同号下载"), "no-match");
    f.ok(&["tag", "add", "asr", "转写字幕", "语音识别"]);
    f.ok(&["tag", "add", "fetch", "合同号下载"]);
    assert_eq!(
        f.ok(&["router", "find", "kit", "帮我转写字幕"])["hits"][0]["key"],
        "asr"
    );
    assert_eq!(
        f.ok(&["router", "find", "kit", "按合同号下载"])["hits"][0]["key"],
        "fetch"
    );
}

#[test]
fn rename_keeps_router_members_after_name_drift() {
    let f = Fixture::new();
    f.write("one", "original", "one", "body");
    f.write("two", "other", "two", "body");
    f.ok(&["router", "create", "work", "one", "two", "-d", "Test"]);
    let manifest = f.library.join(".skills-meta/bundles/work/members.toml");
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o640)).unwrap();
    f.write("one", "work", "changed", "body");
    f.ok(&["rename", "two", "second"]);
    assert!(fs::read_to_string(&manifest).unwrap().contains("second"));
    assert_eq!(
        manifest.metadata().unwrap().permissions().mode() & 0o777,
        0o640
    );
    f.ok(&["rename", "one", "first"]);
    assert!(fs::read_to_string(&manifest).unwrap().contains("first"));
}

#[test]
fn router_matches_plugin_names_in_mixed_case_sentences() {
    let f = Fixture::new();
    f.write("doc", "ACME:Review", "Read a file", "body");
    f.write("alternate", "other", "ACME:Review", "body");
    f.ok(&["router", "create", "kit", "doc", "alternate", "-d", "Test"]);
    let result = f.ok(&["router", "find", "kit", "please use acme:review"]);
    assert_eq!(result["status"], "match");
    assert_eq!(result["hits"][0]["key"], "doc");
    assert_eq!(result["hits"][0]["score"], 10000);
}
