//! Managing tags as things in their own right: merging one into another,
//! and giving a tag a colour in `config.toml` without disturbing the rest of
//! the file.
mod common;

use skills::Workspace;
use skills::config::{AgentConfig, Config, TagConfig};
use skills::history::{self, History};
use skills::ops::edit;
use skills::tag::Tag;
use std::path::PathBuf;
use std::process::Command;

struct Fixture {
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("skills-tags-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("skills");
        std::fs::create_dir_all(&root).unwrap();
        Config {
            tags_enabled: true,
            schema: 1,
            agents: vec![AgentConfig {
                key: "a".into(),
                name: "Agent A".into(),
                skills_dir: base.join("agent-a").display().to_string(),
            }],
            tags: vec![TagConfig {
                skills: vec![],
                name: "storage".into(),
                color: Some("blue".into()),
                description: Some("keeps bytes".into()),
            }],
            search: Default::default(),
            ui: Default::default(),
            sync: Default::default(),
        }
        .save(&root)
        .unwrap();
        let fx = Self { base, root };
        for key in ["printer", "bicycle", "etcd"] {
            let dir = fx.root.join(key);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {key}\ndescription: a {key}\n---\n"),
            )
            .unwrap();
        }
        fx
    }

    fn ws(&self) -> Workspace {
        Workspace::open(&self.root).unwrap()
    }

    fn tags(&self, key: &str) -> Vec<String> {
        Config::load(&self.root).unwrap().skill_tags(key)
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(Config::path(&self.root)).unwrap()
    }

    fn color_of(&self, tag: &str) -> Option<String> {
        Config::load(&self.root)
            .unwrap()
            .tags
            .into_iter()
            .find(|t| t.name == tag)
            .and_then(|t| t.color)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn set_tags(ws: &Workspace, key: &str, tags: &[&str]) {
    let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
    edit::tag_set(ws, key, &tags).unwrap();
}

fn tag_files(fx: &Fixture) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(fx.root.join(".skills-meta/tags"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (
                path.file_name().unwrap().into(),
                std::fs::read(path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

#[test]
fn invalid_tag_names_are_rejected_without_writes() {
    for (i, (name, reason)) in [
        ("(untagged)", "reserved for untagged skills"),
        (" (untagged) ", "reserved for untagged skills"),
        ("a,b", "tag names cannot contain commas"),
    ]
    .into_iter()
    .enumerate()
    {
        for (op, run) in [("save", 0), ("rename", 1), ("add", 2)] {
            let fx = Fixture::new(&format!("invalid-{i}-{op}"));
            let ws = fx.ws();
            let before = tag_files(&fx);
            let error = match run {
                0 => ws.tags.save(&Tag {
                    name: name.into(),
                    skills: vec![],
                    color: None,
                    description: None,
                }),
                1 => edit::tag_rename(&ws, "storage", name).map(|_| ()),
                _ => edit::tag_add(&ws, "printer", &[name.into()]).map(|_| ()),
            }
            .unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("invalid tag name") && error.contains(reason),
                "{error}"
            );
            assert_eq!(tag_files(&fx), before);
        }
    }

    let fx = Fixture::new("invalid-cli");
    let out = Command::new(env!("CARGO_BIN_EXE_skills"))
        .args([
            "--root",
            fx.root.to_str().unwrap(),
            "tag",
            "rename",
            "storage",
            "a,b",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid tag name"));
}

#[test]
fn legacy_invalid_tag_names_remain_editable_and_renameable() {
    for (i, name) in ["(untagged)", "a,b"].into_iter().enumerate() {
        let fx = Fixture::new(&format!("legacy-{i}"));
        let ws = fx.ws();
        let path = ws.tags.dir.join(format!("legacy-{i}.toml"));
        std::fs::write(&path, format!("schema = 1\nname = {name:?}\nskills = []\n")).unwrap();
        assert!(ws.tags.load(name).unwrap().is_some());
        edit::tag_add(&ws, "printer", &[name.into()]).unwrap();
        assert_eq!(ws.tags.load(name).unwrap().unwrap().skills, ["printer"]);
        edit::tag_rename(&ws, name, &format!("valid-{i}")).unwrap();
        assert!(ws.tags.load(name).unwrap().is_none());
    }
}

#[test]
fn merging_onto_an_existing_tag_leaves_one_copy_and_comes_back_as_one_step() {
    let fx = Fixture::new("merge");
    let mut ws = fx.ws();
    set_tags(&ws, "printer", &["paper", "office"]);
    set_tags(&ws, "bicycle", &["paper"]);
    set_tags(&ws, "etcd", &["office"]);

    let mut log = History::default();
    let (_, intent) = history::tag_edit(&ws, |ws| {
        edit::tag_merge(ws, "paper", "office").map(|n| n.to_string())
    })
    .unwrap();
    log.record(intent.expect("a merge changes something"));

    // A skill carrying both ends up with the target once, not twice.
    assert_eq!(fx.tags("printer"), vec!["office"]);
    assert_eq!(fx.tags("bicycle"), vec!["office"]);
    assert_eq!(fx.tags("etcd"), vec!["office"]);

    ws.config = ws.load_config().unwrap();
    let snap = ws.scan().unwrap();
    match history::undo_plan(&ws, &snap, &log.last().unwrap().intent).unwrap() {
        history::Plan::Write { apply, .. } => {
            apply.apply(&ws).unwrap();
        }
        other => panic!("expected a write plan, got {}", plan_name(&other)),
    }
    assert_eq!(fx.tags("printer"), vec!["office", "paper"]);
    assert_eq!(fx.tags("bicycle"), vec!["paper"]);
    assert_eq!(fx.tags("etcd"), vec!["office"]);
}

fn plan_name(p: &history::Plan) -> &'static str {
    match p {
        history::Plan::Links(_) => "links",
        history::Plan::Write { .. } => "write",
        history::Plan::Nothing(_) => "nothing",
    }
}

#[test]
fn renaming_a_tag_carries_its_colour_and_merging_keeps_the_targets() {
    let fx = Fixture::new("rename-color");
    let ws = fx.ws();
    set_tags(&ws, "printer", &["storage"]);
    set_tags(&ws, "bicycle", &["disk"]);

    assert_eq!(edit::tag_rename(&ws, "storage", "bytes").unwrap(), 1);
    assert_eq!(fx.color_of("bytes").as_deref(), Some("blue"));
    assert_eq!(fx.color_of("storage"), None);

    // Merging into an uncoloured target leaves that target uncoloured.
    assert_eq!(edit::tag_merge(&ws, "bytes", "disk").unwrap(), 1);
    assert_eq!(fx.color_of("disk"), None);

    // Merging into a tag that has its own colour keeps the target's.
    Config::set_tag_color(&fx.root, "keep", Some("red")).unwrap();
    assert_eq!(edit::tag_merge(&ws, "disk", "keep").unwrap(), 2);
    assert_eq!(fx.color_of("keep").as_deref(), Some("red"));
    assert_eq!(fx.color_of("disk"), None);
    let cfg = Config::load(&fx.root).unwrap();
    assert_eq!(
        cfg.tags.len(),
        1,
        "the merged-away entry is gone: {:?}",
        cfg.tags
    );
}

#[test]
fn setting_a_colour_keeps_the_rest_of_the_file_as_written() {
    let fx = Fixture::new("color");
    let path = Config::path(&fx.root);
    let mut text = fx.config_text();
    text.insert_str(0, "# hand-written header\n");
    text.push_str("\n# trailing note\n");
    std::fs::write(&path, &text).unwrap();

    // A new entry for a tag with none.
    Config::set_tag_color(&fx.root, "paper", Some("#ff8800")).unwrap();
    assert_eq!(fx.color_of("paper").as_deref(), Some("#ff8800"));
    assert_eq!(fx.color_of("storage").as_deref(), Some("blue"));
    let after = fx.config_text();
    assert!(after.starts_with("# hand-written header\n"), "{after}");
    assert!(after.contains("# trailing note"), "{after}");
    assert!(
        !after.contains("keeps bytes"),
        "Tag data must leave config.toml"
    );
    assert!(
        std::fs::read_dir(fx.root.join(".skills-meta/tags"))
            .unwrap()
            .count()
            >= 2
    );

    // Changing an existing entry edits it in place rather than adding another.
    Config::set_tag_color(&fx.root, "storage", Some("green")).unwrap();
    assert_eq!(fx.color_of("storage").as_deref(), Some("green"));
    assert_eq!(Config::load(&fx.root).unwrap().tags.len(), 2);

    // Taking the colour away leaves the entry, and its description, behind.
    Config::set_tag_color(&fx.root, "storage", None).unwrap();
    assert_eq!(fx.color_of("storage"), None);
    let cfg = Config::load(&fx.root).unwrap();
    let storage = cfg.tags.iter().find(|t| t.name == "storage").unwrap();
    assert_eq!(storage.description.as_deref(), Some("keeps bytes"));

    // A named empty tag survives clearing its colour.
    Config::set_tag_color(&fx.root, "paper", None).unwrap();
    assert!(
        Config::load(&fx.root)
            .unwrap()
            .tags
            .iter()
            .any(|t| t.name == "paper" && t.color.is_none() && t.skills.is_empty())
    );

    // Clearing a colour that was never set is not a write.
    let before = fx.config_text();
    Config::set_tag_color(&fx.root, "nowhere", None).unwrap();
    assert_eq!(fx.config_text(), before);
    assert!(
        Config::load(&fx.root)
            .unwrap()
            .tags
            .iter()
            .all(|t| t.name != "nowhere")
    );
}

#[test]
fn a_colour_can_be_set_before_there_is_a_config_file() {
    let fx = Fixture::new("no-config");
    std::fs::remove_file(Config::path(&fx.root)).unwrap();
    Config::set_tag_color(&fx.root, "paper", Some("cyan")).unwrap();
    let cfg = Config::load(&fx.root).unwrap();
    assert_eq!(
        cfg.tags
            .iter()
            .find(|tag| tag.name == "paper")
            .and_then(|tag| tag.color.as_deref()),
        Some("cyan")
    );
    // The rest of the config is still the default, not an empty one.
    assert_eq!(cfg.agents.len(), 2);
}

#[test]
fn scans_use_the_explicit_config_until_the_caller_reloads_it() {
    let fx = Fixture::new("config-snapshot");
    let mut ws = fx.ws();
    ws.config.tags = vec![TagConfig {
        name: "snapshot".into(),
        color: Some("blue".into()),
        description: None,
        skills: vec!["printer".into(), "missing-snapshot".into()],
    }];
    // Scope overrides must survive a scan even though they are not on disk.
    ws.config.agents[0].key = "selected-scope".into();
    let mut newer = Config::load(&fx.root).unwrap();
    newer.tags = vec![TagConfig {
        name: "newer".into(),
        color: Some("red".into()),
        description: None,
        skills: vec!["bicycle".into(), "missing-newer".into()],
    }];
    newer.save(&fx.root).unwrap();

    let assert_snapshot = |ws: &Workspace| {
        for scan in [Workspace::scan, Workspace::scan_for_links] {
            let snap = scan(ws).unwrap();
            assert_eq!(snap.get("printer").unwrap().tags, vec!["snapshot"]);
            assert!(snap.get("bicycle").unwrap().tags.is_empty());
            assert_eq!(snap.get("missing-snapshot").unwrap().tags, vec!["snapshot"]);
            assert!(snap.get("missing-newer").is_none());
            assert!(snap.agent("selected-scope").is_some());
            assert!(snap.agent("a").is_none());
        }
    };
    assert_snapshot(&ws);

    // An incomplete external edit cannot invalidate the already-loaded config.
    std::fs::write(Config::path(&fx.root), "[unfinished").unwrap();
    assert!(ws.load_config().is_err());
    assert_snapshot(&ws);

    newer.save(&fx.root).unwrap();
    ws.config = ws.load_config().unwrap();
    for scan in [Workspace::scan, Workspace::scan_for_links] {
        let snap = scan(&ws).unwrap();
        assert!(snap.get("printer").unwrap().tags.is_empty());
        assert_eq!(snap.get("bicycle").unwrap().tags, vec!["newer"]);
        assert!(snap.get("missing-newer").is_some());
        assert!(snap.get("missing-snapshot").is_none());
        assert!(snap.agent("a").is_some());
    }
}

#[test]
fn empty_tag_and_description_have_distinct_undo_steps() {
    let fx = Fixture::new("undo-empty");
    let ws = fx.ws();
    let (_, create) = history::tag_edit(&ws, |ws| edit::tag_create(ws, "café")).unwrap();
    let (_, change) =
        history::tag_edit(&ws, |ws| edit::tag_description(ws, "café", Some("note"))).unwrap();
    for intent in [change, create] {
        let history::Plan::Write { apply, .. } =
            history::undo_plan(&ws, &ws.scan().unwrap(), &intent.unwrap()).unwrap()
        else {
            panic!()
        };
        apply.apply(&ws).unwrap();
    }
    assert!(ws.tags.load("café").unwrap().is_none());
    assert!(edit::tag_delete(&ws, "absent").is_err());
    assert!(edit::tag_rename(&ws, "absent", "other").is_err());
}
