//! Taking metadata writes back: tags, notes and preset membership, against a
//! tree that may have moved on in between.
mod common;

use skills::Workspace;
use skills::config::{AgentConfig, Config};
use skills::history::{self, History, Plan};
use skills::meta::{Baseline, SkillMeta, Source};
use skills::ops::install::InstallRef;
use skills::ops::{deploy, edit};
use skills::preset::Preset;
use std::path::PathBuf;

struct Fixture {
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("skills-undo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("skills");
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let cfg = Config {
            tags_enabled: true,
            schema: 1,
            agents: vec![AgentConfig {
                key: "a".into(),
                name: "Agent A".into(),
                skills_dir: base.join("agent-a").display().to_string(),
            }],
            tags: vec![],
            search: Default::default(),
            ui: Default::default(),
            sync: Default::default(),
        };
        cfg.save(&root).unwrap();
        let fx = Self { base, root };
        for key in ["printer", "bicycle"] {
            fx.add_skill(key);
        }
        fx
    }

    fn add_skill(&self, key: &str) {
        let dir = self.root.join(key);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {key}\ndescription: a {key}\n---\n# {key}\n"),
        )
        .unwrap();
    }

    fn ws(&self) -> Workspace {
        Workspace::open(&self.root).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// One history step, as the TUI takes it: plan against the tree as it stands
/// now, apply, then move the entry between the stacks.
fn step(ws: &Workspace, log: &mut History, undo: bool) -> String {
    let entry = if undo { log.last() } else { log.next_redo() };
    let intent = entry.expect("a step to take").intent.clone();
    let snap = ws.scan().unwrap();
    let plan = if undo {
        history::undo_plan(ws, &snap, &intent)
    } else {
        history::redo_plan(ws, &snap, &intent)
    }
    .unwrap();
    let message = match plan {
        Plan::Write { apply, .. } => apply.apply(ws).unwrap(),
        Plan::Nothing(why) => why,
        Plan::Links(_) => panic!("a metadata step planned links"),
    };
    if undo {
        log.commit_undo();
    } else {
        log.commit_redo();
    }
    message
}

fn tags(ws: &Workspace, key: &str) -> Vec<String> {
    Config::load(&ws.root).unwrap().skill_tags(key)
}

fn note(ws: &Workspace, key: &str) -> Option<String> {
    ws.meta.load(key).unwrap().and_then(|m| m.note)
}

fn tag_set(ws: &Workspace, log: &mut History, key: &str, tags: &[&str]) {
    let owned: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
    let (_, intent) = history::tag_edit(ws, |ws| {
        edit::tag_set(ws, key, &owned).map(|_| String::new())
    })
    .unwrap();
    if let Some(intent) = intent {
        log.record(intent);
    }
}

fn note_set(ws: &Workspace, log: &mut History, key: &str, text: Option<&str>) {
    if ws.meta.load(key).unwrap().is_none() {
        ws.meta
            .save(
                key,
                &skills::meta::SkillMeta {
                    source: Some(Source::Git {
                        url: "https://example.com/repo".into(),
                        branch: None,
                        subpath: Some(key.into()),
                        revision: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let (_, intent) = history::note_edit(ws, key, text).unwrap();
    if let Some(intent) = intent {
        log.record(intent);
    }
}

#[test]
fn adding_a_tag_that_is_already_there_is_not_a_step_and_undo_leaves_it() {
    let fx = Fixture::new("tag-present");
    let ws = fx.ws();
    let mut log = History::default();

    tag_set(&ws, &mut log, "printer", &["office"]);
    let (_, again) = history::tag_edit(&ws, |ws| {
        edit::tag_add(ws, "printer", &["office".to_string()]).map(|_| String::new())
    })
    .unwrap();
    assert!(
        again.is_none(),
        "a write that left the file as it was is not a step"
    );

    // Adding a second tag records only that tag, so undoing it takes back the
    // one thing it did and leaves the tag that was already there.
    tag_set(&ws, &mut log, "printer", &["office", "paper"]);
    step(&ws, &mut log, true);
    assert_eq!(tags(&ws, "printer"), ["office"]);
}

#[test]
fn undoing_a_note_puts_the_previous_text_back() {
    let fx = Fixture::new("note-restore");
    let ws = fx.ws();
    let mut log = History::default();

    note_set(&ws, &mut log, "printer", Some("out of paper"));
    note_set(&ws, &mut log, "printer", Some("jams on thick stock"));
    assert_eq!(note(&ws, "printer").as_deref(), Some("jams on thick stock"));

    step(&ws, &mut log, true);
    assert_eq!(note(&ws, "printer").as_deref(), Some("out of paper"));
    step(&ws, &mut log, false);
    assert_eq!(note(&ws, "printer").as_deref(), Some("jams on thick stock"));
}

#[test]
fn undoing_the_first_note_leaves_the_skill_with_none() {
    let fx = Fixture::new("note-first");
    let ws = fx.ws();
    let mut log = History::default();

    note_set(&ws, &mut log, "bicycle", Some("rear wheel is true"));
    step(&ws, &mut log, true);
    assert_eq!(
        note(&ws, "bicycle"),
        None,
        "there was no note to go back to"
    );
    assert!(
        ws.meta.exists("bicycle"),
        "the metadata file itself stays; only the note was taken back"
    );

    step(&ws, &mut log, false);
    assert_eq!(note(&ws, "bicycle").as_deref(), Some("rear wheel is true"));
}

#[test]
fn clearing_a_note_and_taking_it_back() {
    let fx = Fixture::new("note-clear");
    let ws = fx.ws();
    let mut log = History::default();

    note_set(&ws, &mut log, "printer", Some("needs a new drum"));
    note_set(&ws, &mut log, "printer", None);
    assert_eq!(note(&ws, "printer"), None);
    step(&ws, &mut log, true);
    assert_eq!(note(&ws, "printer").as_deref(), Some("needs a new drum"));
}

#[test]
fn repeated_undo_walks_back_through_every_kind_of_write() {
    let fx = Fixture::new("repeated");
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            ..Default::default()
        })
        .unwrap();

    tag_set(&ws, &mut log, "printer", &["office"]);
    note_set(&ws, &mut log, "printer", Some("second floor"));
    let (_, intent) = history::preset_edit(&ws, "commute", |m| m.push("bicycle".into())).unwrap();
    log.record(intent.unwrap());

    step(&ws, &mut log, true);
    assert!(
        ws.presets
            .load("commute")
            .unwrap()
            .unwrap()
            .skills
            .is_empty()
    );
    step(&ws, &mut log, true);
    assert_eq!(note(&ws, "printer"), None);
    step(&ws, &mut log, true);
    assert!(tags(&ws, "printer").is_empty());
    assert!(log.is_empty());

    // And forward again, in the order they were done.
    for _ in 0..3 {
        step(&ws, &mut log, false);
    }
    assert_eq!(tags(&ws, "printer"), ["office"]);
    assert_eq!(note(&ws, "printer").as_deref(), Some("second floor"));
    assert_eq!(
        ws.presets.load("commute").unwrap().unwrap().skills,
        ["bicycle"]
    );

    // A second round over the same entries behaves the same way.
    step(&ws, &mut log, true);
    step(&ws, &mut log, false);
    assert_eq!(
        ws.presets.load("commute").unwrap().unwrap().skills,
        ["bicycle"]
    );
}

#[test]
fn a_note_edited_behind_the_tools_back_is_left_alone() {
    let fx = Fixture::new("note-behind");
    let ws = fx.ws();
    let mut log = History::default();

    note_set(&ws, &mut log, "printer", Some("out of paper"));
    note_set(&ws, &mut log, "printer", Some("jams on thick stock"));

    // As if the file were edited in $EDITOR, or pulled in from another machine.
    let path = ws.meta.path("printer");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace("jams on thick stock", "sent for repair"),
    )
    .unwrap();

    let message = step(&ws, &mut log, true);
    assert_eq!(
        note(&ws, "printer").as_deref(),
        Some("sent for repair"),
        "undo must not discard what someone else wrote"
    );
    assert!(
        message.contains("changed since"),
        "the reason has to reach the user: {message}"
    );
}

#[test]
fn tags_added_by_hand_survive_an_undo_of_the_write_around_them() {
    let fx = Fixture::new("tags-behind");
    let ws = fx.ws();
    let mut log = History::default();

    tag_set(&ws, &mut log, "bicycle", &["outdoor"]);
    tag_set(&ws, &mut log, "bicycle", &["outdoor", "commute"]);
    edit::tag_add(&ws, "bicycle", &["steel".to_string()]).unwrap();

    // Tags are a set, so undo takes off the one tag the step put on and leaves
    // everything else where it is.
    step(&ws, &mut log, true);
    assert_eq!(tags(&ws, "bicycle"), ["outdoor", "steel"]);
}

#[test]
fn a_step_someone_else_already_took_is_dropped_with_a_reason() {
    let fx = Fixture::new("already");
    let ws = fx.ws();
    let mut log = History::default();

    tag_set(&ws, &mut log, "printer", &["office"]);
    edit::tag_remove(&ws, "printer", &["office".to_string()]).unwrap();

    let message = step(&ws, &mut log, true);
    assert!(message.starts_with("already done"), "{message}");
    assert!(log.is_empty());
    assert!(tags(&ws, "printer").is_empty());
}

#[test]
fn renaming_a_tag_across_skills_comes_back_as_one_step() {
    let fx = Fixture::new("tag-rename");
    let ws = fx.ws();
    let mut log = History::default();

    tag_set(&ws, &mut log, "printer", &["paper"]);
    tag_set(&ws, &mut log, "bicycle", &["paper"]);
    let (_, intent) = history::tag_edit(&ws, |ws| {
        edit::tag_rename(ws, "paper", "stationery").map(|n| n.to_string())
    })
    .unwrap();
    log.record(intent.expect("a rename that touched two skills"));
    assert_eq!(tags(&ws, "printer"), ["stationery"]);

    step(&ws, &mut log, true);
    assert_eq!(tags(&ws, "printer"), ["paper"]);
    assert_eq!(tags(&ws, "bicycle"), ["paper"]);
}

#[test]
fn undoing_a_tag_rename_carries_the_colour_entry_back() {
    let fx = Fixture::new("tag-entry");
    let ws = fx.ws();
    let mut log = History::default();

    tag_set(&ws, &mut log, "printer", &["paper"]);
    Config::set_tag_color(&ws.root, "paper", Some("blue")).unwrap();
    let (_, intent) = history::tag_edit(&ws, |ws| {
        edit::tag_rename(ws, "paper", "stationery").map(|n| n.to_string())
    })
    .unwrap();
    log.record(intent.expect("a rename"));
    let names = |ws: &Workspace| -> Vec<String> {
        Config::load(&ws.root)
            .unwrap()
            .tags
            .into_iter()
            .map(|t| t.name)
            .collect()
    };
    assert_eq!(names(&ws), ["stationery"], "the entry followed the rename");

    // Undo puts the skill's tag back and the entry with it; redo moves both on again.
    step(&ws, &mut log, true);
    assert_eq!(tags(&ws, "printer"), ["paper"]);
    assert_eq!(names(&ws), ["paper"]);
    step(&ws, &mut log, false);
    assert_eq!(names(&ws), ["stationery"]);

    // A merge into a tag that already has an entry is not a move: the target
    // keeps its own, so undoing must not hand it to the old name.
    Config::set_tag_color(&ws.root, "office", Some("red")).unwrap();
    let (_, intent) = history::tag_edit(&ws, |ws| {
        edit::tag_merge(ws, "stationery", "office").map(|n| n.to_string())
    })
    .unwrap();
    log.record(intent.expect("a merge"));
    step(&ws, &mut log, true);
    assert_eq!(tags(&ws, "printer"), ["stationery"]);
    assert_eq!(
        names(&ws),
        ["office", "stationery"],
        "undo restores the source group membership without stealing the target color"
    );
}

#[test]
fn preset_membership_goes_back_and_forth() {
    let fx = Fixture::new("preset");
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            skills: vec!["bicycle".into()],
            ..Default::default()
        })
        .unwrap();

    let (message, intent) =
        history::preset_edit(&ws, "commute", |m| m.retain(|s| s != "bicycle")).unwrap();
    assert_eq!(message, "removed bicycle from commute");
    log.record(intent.unwrap());

    step(&ws, &mut log, true);
    assert_eq!(
        ws.presets.load("commute").unwrap().unwrap().skills,
        ["bicycle"]
    );
    step(&ws, &mut log, false);
    assert!(
        ws.presets
            .load("commute")
            .unwrap()
            .unwrap()
            .skills
            .is_empty()
    );

    // A preset deleted in between is not recreated by undoing a change to it.
    ws.presets.remove("commute").unwrap();
    let message = step(&ws, &mut log, true);
    assert!(message.contains("is gone"), "{message}");
    assert!(ws.presets.load("commute").unwrap().is_none());
}

/// Rename through the core the way the TUI's confirmation does, and log it.
fn rename(ws: &Workspace, log: &mut History, from: &str, to: &str) {
    let snap = ws.scan().unwrap();
    edit::rename(ws, &snap, from, to).unwrap();
    log.record(history::Intent::Rename {
        from: from.into(),
        to: to.into(),
    });
}

fn source(ws: &Workspace, key: &str) -> Option<Source> {
    ws.meta.load(key).unwrap().and_then(|m| m.source)
}

#[test]
fn renaming_a_skill_goes_back_and_forth_with_its_link() {
    let fx = Fixture::new("rename");
    let ws = fx.ws();
    let mut log = History::default();
    let agent = fx.base.join("agent-a");
    tag_set(&ws, &mut log, "printer", &["office"]);
    let snap = ws.scan().unwrap();
    let plan = deploy::plan_deploy(&ws, &snap, &["printer".into()], &["a".into()]).unwrap();
    deploy::apply(&plan).unwrap();

    rename(&ws, &mut log, "printer", "etcd");
    assert!(fx.root.join("etcd").is_dir());
    assert!(!fx.root.join("printer").exists());
    assert_eq!(tags(&ws, "etcd"), ["office"], "metadata moved with it");
    assert_eq!(
        std::fs::read_link(agent.join("printer")).unwrap(),
        fx.root.join("etcd")
    );
    assert!(!agent.join("etcd").exists());

    // Back: the directory and metadata return to the old key. The deployment
    // filename stays on the declared Skill Name throughout.
    let message = step(&ws, &mut log, true);
    assert_eq!(message, "renamed etcd to printer");
    assert!(fx.root.join("printer").is_dir());
    assert!(!fx.root.join("etcd").exists());
    assert_eq!(tags(&ws, "printer"), ["office"]);
    assert_eq!(
        std::fs::read_link(agent.join("printer")).unwrap(),
        fx.root.join("printer")
    );
    assert!(!agent.join("etcd").exists());

    // And forward again.
    step(&ws, &mut log, false);
    assert!(fx.root.join("etcd").is_dir());
    assert_eq!(
        std::fs::read_link(agent.join("printer")).unwrap(),
        fx.root.join("etcd")
    );
    assert!(!agent.join("etcd").exists());
    assert!(!fx.root.join("printer").exists());
}

#[test]
fn undoing_a_rename_stops_when_the_old_name_is_taken() {
    let fx = Fixture::new("rename-taken");
    let ws = fx.ws();
    let mut log = History::default();

    rename(&ws, &mut log, "printer", "etcd");
    // Something new has moved in under the old name since.
    fx.add_skill("printer");
    std::fs::write(fx.root.join("printer").join("extra.txt"), "new one").unwrap();

    let message = step(&ws, &mut log, true);
    assert!(message.contains("printer is taken"), "{message}");
    assert!(
        fx.root.join("printer").join("extra.txt").is_file(),
        "the skill that took the name is left alone"
    );
    assert!(
        fx.root.join("etcd").is_dir(),
        "and the renamed one stays put"
    );
    assert!(log.is_empty(), "a step with nothing to do is dropped");
}

#[test]
fn setting_a_source_goes_back_and_forth_with_its_revision() {
    let fx = Fixture::new("source");
    let ws = fx.ws();
    let mut log = History::default();
    let installed = Source::Git {
        url: "https://github.com/acme/printer".into(),
        subpath: None,
        branch: Some("main".into()),
        revision: Some("0123456789abcdef".into()),
    };
    ws.meta
        .save(
            "printer",
            &SkillMeta {
                source: Some(installed.clone()),
                baseline: Some(Baseline {
                    hash: "x".into(),
                    hash_algo: 1,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    let (message, intent) = history::source_edit(
        &ws,
        "printer",
        &InstallRef::Git {
            url: "https://github.com/acme/printers".into(),
            branch: None,
            subpath: Some("printer".into()),
        },
    )
    .unwrap();
    assert_eq!(
        message,
        "source of printer set to https://github.com/acme/printers/printer"
    );
    log.record(intent.expect("a different source is a step"));
    assert!(matches!(
        source(&ws, "printer"),
        Some(Source::Git { revision: None, .. })
    ));

    // Undo brings the whole recorded source back, revision included.
    step(&ws, &mut log, true);
    assert_eq!(source(&ws, "printer"), Some(installed));
    step(&ws, &mut log, false);
    assert!(matches!(
        source(&ws, "printer"),
        Some(Source::Git { ref url, .. }) if url == "https://github.com/acme/printers"
    ));

    // A skill that never had metadata gets its source taken back to none.
    let (_, intent) = history::source_edit(
        &ws,
        "bicycle",
        &InstallRef::Git {
            url: "https://github.com/acme/bicycle".into(),
            branch: None,
            subpath: None,
        },
    )
    .unwrap();
    log.record(intent.unwrap());
    step(&ws, &mut log, true);
    assert_eq!(source(&ws, "bicycle"), None);
    assert!(
        !ws.meta.exists("bicycle"),
        "removing the upstream returns to a local skill without metadata"
    );
}

fn description(ws: &Workspace, name: &str) -> Option<String> {
    ws.presets.load(name).unwrap().unwrap().description
}

fn describe(ws: &Workspace, log: &mut History, name: &str, text: Option<&str>) -> String {
    let (message, intent) = history::preset_description_edit(ws, name, text).unwrap();
    if let Some(intent) = intent {
        log.record(intent);
    }
    message
}

#[test]
fn a_preset_description_goes_back_and_forth() {
    let fx = Fixture::new("preset-description");
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(
        describe(&ws, &mut log, "commute", Some("rides to work")),
        "description saved on commute"
    );
    describe(&ws, &mut log, "commute", Some("  weekend rides  "));
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("weekend rides"),
        "the prompt's padding is not part of the sentence"
    );
    assert!(
        history::preset_description_edit(&ws, "commute", Some("weekend rides"))
            .unwrap()
            .1
            .is_none(),
        "saving the same text is not a step"
    );

    step(&ws, &mut log, true);
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("rides to work")
    );
    step(&ws, &mut log, true);
    assert_eq!(
        description(&ws, "commute"),
        None,
        "there was no description to go back to"
    );
    step(&ws, &mut log, false);
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("rides to work")
    );
    step(&ws, &mut log, false);
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("weekend rides")
    );

    // Clearing through the prompt is an empty field, and comes back too.
    assert_eq!(
        describe(&ws, &mut log, "commute", Some("   ")),
        "description cleared on commute"
    );
    assert_eq!(description(&ws, "commute"), None);
    step(&ws, &mut log, true);
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("weekend rides")
    );
}

#[test]
fn a_preset_description_edited_behind_the_tools_back_is_left_alone() {
    let fx = Fixture::new("preset-description-behind");
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            ..Default::default()
        })
        .unwrap();
    describe(&ws, &mut log, "commute", Some("rides to work"));
    describe(&ws, &mut log, "commute", Some("weekend rides"));

    // As if the file were edited in $EDITOR, or pulled in from another machine.
    let path = ws.presets.path("commute");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("weekend rides", "rides in the rain")).unwrap();

    let message = step(&ws, &mut log, true);
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("rides in the rain"),
        "undo must not discard what someone else wrote"
    );
    assert!(
        message.contains("changed since"),
        "the reason has to reach the user: {message}"
    );
}

/// A config written by hand: the auto-deploy list names the preset and
/// carries a comment, which a rename has to leave in place.
fn config_by_hand(fx: &Fixture) {
    let agent = fx.base.join("agent-a").display().to_string();
    std::fs::write(
        Config::path(&fx.root),
        format!(
            "schema = 1\n\n[[agents]]\nkey = \"a\"\nname = \"Agent A\"\nskills_dir = \"{agent}\"\n\n\
             [deploy]\nall_to_all = false\n# the everyday set\npresets = [\"commute\"] # goes first\n"
        ),
    )
    .unwrap();
}

#[test]
fn preset_case_only_rename_preserves_contents_references_and_history() {
    let fx = Fixture::new("preset-case-rename");
    config_by_hand(&fx);
    let ws = fx.ws();
    let original = Preset {
        color: Some("#b87e54".into()),
        name: "commute".into(),
        description: Some("Daily tools".into()),
        skills: vec!["bicycle".into()],
    };
    ws.presets.save(&original).unwrap();
    let (_, intent) = history::preset_rename(&ws, "commute", "Commute").unwrap();
    let mut log = History::default();
    log.record(intent.unwrap());
    for (name, previous) in [
        ("Commute", "commute"),
        ("commute", "Commute"),
        ("Commute", "commute"),
    ] {
        assert!(ws.presets.contains_name(name).unwrap());
        assert!(!ws.presets.contains_name(previous).unwrap());
        let expected = Preset {
            name: name.into(),
            ..original.clone()
        };
        assert_eq!(ws.presets.list().unwrap(), vec![expected]);
        if name == "commute" {
            step(&ws, &mut log, false);
        } else {
            step(&ws, &mut log, true);
        }
    }
}

#[test]
fn tag_case_only_rename_preserves_style_members_and_history() {
    let fx = Fixture::new("tag-case-rename");
    let ws = fx.ws();
    Config::edit_tags(&ws.root, |tags| {
        tags.push(skills::config::TagConfig {
            name: "work".into(),
            skills: vec!["bicycle".into()],
            color: Some("cyan".into()),
            description: Some("Daily tools".into()),
        })
    })
    .unwrap();
    let (_, intent) = history::tag_edit(&ws, |ws| {
        edit::tag_rename(ws, "work", "Work").map(|n| n.to_string())
    })
    .unwrap();
    let mut log = History::default();
    log.record(intent.unwrap());
    for (name, undo) in [("Work", true), ("work", false), ("Work", true)] {
        let tags = Config::load(&ws.root).unwrap().tags;
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, name);
        assert_eq!(tags[0].skills, vec!["bicycle"]);
        assert_eq!(tags[0].color.as_deref(), Some("cyan"));
        assert_eq!(tags[0].description.as_deref(), Some("Daily tools"));
        step(&ws, &mut log, undo);
    }
}

#[test]
fn renaming_a_preset_uses_migrated_config_without_legacy_deploy() {
    let fx = Fixture::new("preset-rename");
    config_by_hand(&fx);
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            description: Some("rides to work".into()),
            skills: vec!["bicycle".into()],
            ..Default::default()
        })
        .unwrap();

    let (message, intent) = history::preset_rename(&ws, "commute", "errands").unwrap();
    assert_eq!(message, "renamed preset commute to errands");
    log.record(intent.unwrap());
    let moved = ws.presets.load("errands").unwrap().unwrap();
    assert_eq!(moved.name, "errands", "the name inside the file moved too");
    assert_eq!(moved.description.as_deref(), Some("rides to work"));
    assert_eq!(moved.skills, ["bicycle"]);
    assert!(ws.presets.load("commute").unwrap().is_none());
    let text = std::fs::read_to_string(Config::path(&fx.root)).unwrap();
    assert!(text.contains("schema = 2"), "{text}");
    assert!(!text.contains("[deploy]"), "{text}");

    // Back: the file and the config entry both return to the old name.
    let message = step(&ws, &mut log, true);
    assert_eq!(message, "renamed preset errands to commute");
    assert_eq!(
        ws.presets.load("commute").unwrap().unwrap().skills,
        ["bicycle"]
    );
    assert!(ws.presets.load("errands").unwrap().is_none());

    // And forward again.
    step(&ws, &mut log, false);
    assert!(ws.presets.load("errands").unwrap().is_some());
    assert!(ws.presets.load("commute").unwrap().is_none());

    // A preset the config does not list leaves the config alone.
    let before = std::fs::read_to_string(Config::path(&fx.root)).unwrap();
    ws.presets
        .save(&Preset {
            name: "weekend".into(),
            ..Default::default()
        })
        .unwrap();
    let (message, _) = history::preset_rename(&ws, "weekend", "sunday").unwrap();
    assert_eq!(message, "renamed preset weekend to sunday");
    assert_eq!(
        std::fs::read_to_string(Config::path(&fx.root)).unwrap(),
        before
    );
}

#[test]
fn undoing_a_preset_rename_stops_when_the_old_name_is_taken() {
    let fx = Fixture::new("preset-rename-taken");
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            skills: vec!["bicycle".into()],
            ..Default::default()
        })
        .unwrap();
    let (_, intent) = history::preset_rename(&ws, "commute", "errands").unwrap();
    log.record(intent.unwrap());

    // Something new has moved in under the old name since.
    ws.presets
        .save(&Preset {
            name: "commute".into(),
            description: Some("the new one".into()),
            ..Default::default()
        })
        .unwrap();

    let message = step(&ws, &mut log, true);
    assert!(message.contains("preset commute is taken"), "{message}");
    assert_eq!(
        description(&ws, "commute").as_deref(),
        Some("the new one"),
        "the preset that took the name is left alone"
    );
    assert_eq!(
        ws.presets.load("errands").unwrap().unwrap().skills,
        ["bicycle"],
        "and the renamed one stays put"
    );
    assert!(log.is_empty(), "a step with nothing to do is dropped");

    // Renaming onto a name that exists is refused outright, before anything
    // moves.
    let err = history::preset_rename(&ws, "errands", "commute").unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err:#}");
    assert!(ws.presets.load("errands").unwrap().is_some());
}

#[test]
fn preset_merge_round_trips_as_one_step() {
    let fx = Fixture::new("preset-merge");
    let ws = fx.ws();
    let mut log = History::default();
    ws.presets
        .save(&Preset {
            name: "source".into(),
            description: Some("source description".into()),
            color: Some("blue".into()),
            skills: vec!["one".into(), "both".into()],
        })
        .unwrap();
    ws.presets
        .save(&Preset {
            name: "target".into(),
            description: Some("target description".into()),
            color: Some("red".into()),
            skills: vec!["two".into(), "both".into()],
        })
        .unwrap();
    let (_, intent) = history::preset_merge(&ws, "source", "target").unwrap();
    log.record(intent.unwrap());
    assert!(ws.presets.load("source").unwrap().is_none());
    let target = ws.presets.load("target").unwrap().unwrap();
    assert_eq!(target.skills, ["both", "one", "two"]);
    assert_eq!(target.color.as_deref(), Some("red"));
    assert_eq!(target.description.as_deref(), Some("target description"));
    step(&ws, &mut log, true);
    let source = ws.presets.load("source").unwrap().unwrap();
    assert_eq!(source.skills, ["both", "one"]);
    assert_eq!(source.color.as_deref(), Some("blue"));
    assert_eq!(
        ws.presets.load("target").unwrap().unwrap().skills,
        ["both", "two"]
    );
    step(&ws, &mut log, false);
    assert!(ws.presets.load("source").unwrap().is_none());
    assert_eq!(
        ws.presets.load("target").unwrap().unwrap().skills,
        ["both", "one", "two"]
    );
}

#[test]
fn preset_merge_definition_conflicts_block_membership_changes() {
    for redo in [false, true] {
        let fx = Fixture::new(if redo {
            "preset-merge-redo-conflict"
        } else {
            "preset-merge-undo-conflict"
        });
        let ws = fx.ws();
        let mut log = History::default();
        ws.presets
            .save(&Preset {
                name: "source".into(),
                skills: vec!["one".into()],
                ..Default::default()
            })
            .unwrap();
        ws.presets
            .save(&Preset {
                name: "target".into(),
                skills: vec!["two".into()],
                ..Default::default()
            })
            .unwrap();
        let (_, intent) = history::preset_merge(&ws, "source", "target").unwrap();
        log.record(intent.unwrap());
        if redo {
            step(&ws, &mut log, true);
            let mut source = ws.presets.load("source").unwrap().unwrap();
            source.description = Some("changed".into());
            ws.presets.save(&source).unwrap();
        } else {
            ws.presets
                .save(&Preset {
                    name: "source".into(),
                    description: Some("replacement".into()),
                    ..Default::default()
                })
                .unwrap();
        }
        let message = step(&ws, &mut log, !redo);
        assert!(
            message.contains("related preset changes left as they are"),
            "{message}"
        );
        assert_eq!(
            ws.presets.load("target").unwrap().unwrap().skills,
            if redo {
                vec!["two"]
            } else {
                vec!["one", "two"]
            }
        );
    }
}

/// A group document the way a person would leave it: a comment, keys in an
/// order of their own, and (presets accept one) a key this tool does not know.
fn written_by_hand(ws: &Workspace, store: &str, name: &str, extra: &str) -> (PathBuf, String) {
    let dir = ws.root.join(".skills-meta").join(store);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.toml"));
    let text = format!(
        "# written by hand\nskills = [\"printer\"] # the one that matters\n{extra}name = \"{name}\"\nschema = 1\n"
    );
    std::fs::write(&path, &text).unwrap();
    (path, text)
}

fn tag_write(
    ws: &Workspace,
    log: &mut History,
    write: impl FnOnce(&Workspace) -> anyhow::Result<usize>,
) {
    let (_, intent) = history::tag_edit(ws, |ws| write(ws).map(|_| String::new())).unwrap();
    log.record(intent.expect("a tag step"));
}

#[test]
fn undoing_a_preset_delete_restores_the_document_as_written() {
    let fx = Fixture::new("preset-delete-document");
    let ws = fx.ws();
    let mut log = History::default();
    let (path, text) = written_by_hand(&ws, "presets", "daily", "owner = \"me\"\n");

    let (_, intent) = history::preset_delete(&ws, "daily").unwrap();
    log.record(intent.unwrap());
    assert!(!path.exists());

    step(&ws, &mut log, true);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

    // Redo deletes it again and a second undo brings the same document back.
    step(&ws, &mut log, false);
    assert!(!path.exists());
    step(&ws, &mut log, true);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn undoing_a_tag_delete_restores_the_document_as_written() {
    let fx = Fixture::new("tag-delete-document");
    let ws = fx.ws();
    let mut log = History::default();
    let (path, text) = written_by_hand(&ws, "tags", "work", "");

    tag_write(&ws, &mut log, |ws| edit::tag_delete(ws, "work"));
    assert!(!path.exists());

    step(&ws, &mut log, true);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(tags(&ws, "printer"), ["work"]);

    step(&ws, &mut log, false);
    assert!(!path.exists());
    step(&ws, &mut log, true);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn undoing_a_preset_merge_restores_the_source_document_as_written() {
    let fx = Fixture::new("preset-merge-document");
    let ws = fx.ws();
    let mut log = History::default();
    let (path, text) = written_by_hand(&ws, "presets", "source", "owner = \"me\"\n");
    ws.presets
        .save(&Preset {
            name: "target".into(),
            skills: vec!["bicycle".into()],
            ..Default::default()
        })
        .unwrap();

    let (_, intent) = history::preset_merge(&ws, "source", "target").unwrap();
    log.record(intent.unwrap());
    assert!(!path.exists());

    step(&ws, &mut log, true);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(
        ws.presets.load("target").unwrap().unwrap().skills,
        ["bicycle"]
    );
}

#[test]
fn undoing_a_tag_merge_restores_the_source_document_as_written() {
    let fx = Fixture::new("tag-merge-document");
    let ws = fx.ws();
    let mut log = History::default();
    let (path, text) = written_by_hand(&ws, "tags", "source", "");
    let mut setup = History::default();
    tag_set(&ws, &mut setup, "bicycle", &["target"]);

    tag_write(&ws, &mut log, |ws| edit::tag_merge(ws, "source", "target"));
    assert!(!path.exists());
    assert_eq!(tags(&ws, "printer"), ["target"]);

    step(&ws, &mut log, true);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(tags(&ws, "printer"), ["source"]);
    assert_eq!(tags(&ws, "bicycle"), ["target"]);
}

#[test]
fn undoing_a_delete_leaves_a_definition_created_since_alone() {
    // Restoring a document must still refuse to write over a definition that
    // someone created under the same name in between.
    let fx = Fixture::new("preset-delete-conflict");
    let ws = fx.ws();
    let mut log = History::default();
    written_by_hand(&ws, "presets", "daily", "");
    let (_, intent) = history::preset_delete(&ws, "daily").unwrap();
    log.record(intent.unwrap());
    ws.presets
        .save(&Preset {
            name: "daily".into(),
            skills: vec!["bicycle".into()],
            ..Default::default()
        })
        .unwrap();

    let message = step(&ws, &mut log, true);

    assert!(message.contains("changed since"), "{message}");
    assert_eq!(
        ws.presets.load("daily").unwrap().unwrap().skills,
        ["bicycle"]
    );
}
