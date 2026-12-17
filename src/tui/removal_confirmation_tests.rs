//! A removal confirmation stays open for as long as the user reads it. These
//! tests change the Library underneath an open confirmation and check that
//! confirming removes only what the dialog was opened for.

use super::*;
use std::path::Path;
use std::sync::mpsc::Receiver;

/// A Library beside an agent directory, with the channel background writes
/// report on. `populate` fills the Library before the application opens it.
fn fixture(
    populate: impl FnOnce(&Workspace, &Path),
) -> (skills::ops::DownloadDir, App, Receiver<Msg>) {
    let temp = skills::ops::DownloadDir::new("removal-confirmation").unwrap();
    let agent = temp.path().join("agent");
    let library = temp.path().join("library");
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&library).unwrap();
    Config {
        agents: vec![skills::config::AgentConfig {
            key: "sample-agent".into(),
            name: "Sample agent".into(),
            skills_dir: agent.display().to_string(),
        }],
        ..Default::default()
    }
    .save(&library)
    .unwrap();
    let ws = Workspace::open(&library).unwrap();
    populate(&ws, &agent);
    let (tx, rx) = std::sync::mpsc::channel();
    let app = App::new_with_launch_directory(ws, tx, Some(&library)).unwrap();
    (temp, app, rx)
}

fn write_skill(path: &Path, description: &str) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(
        path.join("SKILL.md"),
        format!("---\nname: sample\ndescription: {description}\n---\nBody"),
    )
    .unwrap();
}

fn deployed_sample(ws: &Workspace, agent: &Path) {
    write_skill(&ws.skill_path("sample"), "Sample skill");
    std::os::unix::fs::symlink(ws.skill_path("sample"), agent.join("sample")).unwrap();
}

fn key(app: &mut App, code: KeyCode) {
    app.handle(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

/// Open the confirmation for the selected Library skill with the `x` key.
fn open_library_removal(app: &mut App) {
    // Enter leaves the search input for the result list, where x removes.
    key(app, KeyCode::Enter);
    key(app, KeyCode::Char('x'));
    assert!(
        matches!(&app.modal, Some(Modal::ConfirmWrite { title, .. }) if title.contains("remove sample")),
        "x opens the removal confirmation"
    );
}

/// Open the confirmation for the selected Health row with the `x` key.
fn open_health_discard(app: &mut App, rx: &Receiver<Msg>) {
    app.apply(Action::SwitchTab(Tab::Health));
    app.benchmark_drain(rx);
    app.enter_page();
    key(app, KeyCode::Char('x'));
    assert!(
        matches!(&app.modal, Some(Modal::ConfirmWrite { title, .. }) if title.contains("discard sample")),
        "x opens the discard confirmation"
    );
}

fn confirm(app: &mut App, rx: &Receiver<Msg>) {
    key(app, KeyCode::Char('y'));
    app.benchmark_drain(rx);
}

/// Move the directory away and put different content at its path. The original
/// stays alive under another name, so the replacement gets its own inode.
fn replace(skill: &Path, moved: &Path) {
    std::fs::rename(skill, moved).unwrap();
    write_skill(skill, "Replacement");
    std::fs::write(skill.join("kept.txt"), "kept").unwrap();
}

fn kept(skill: &Path) -> Option<String> {
    std::fs::read_to_string(skill.join("kept.txt")).ok()
}

#[test]
fn removal_spares_a_directory_that_replaced_the_skill() {
    let (temp, mut app, rx) = fixture(deployed_sample);
    let skill = app.ws.skill_path("sample");
    let link = temp.path().join("agent/sample");
    open_library_removal(&mut app);

    replace(&skill, &app.ws.root.join("moved-away"));
    confirm(&mut app, &rx);

    assert_eq!(
        kept(&skill).as_deref(),
        Some("kept"),
        "the replacement was never confirmed for removal"
    );
    assert_eq!(
        std::fs::read_link(&link).ok().as_deref(),
        Some(skill.as_path()),
        "a refused removal must leave agent links in place"
    );
}

#[test]
fn removal_still_removes_a_skill_edited_in_place() {
    let (temp, mut app, rx) = fixture(deployed_sample);
    let skill = app.ws.skill_path("sample");
    open_library_removal(&mut app);

    // Editing a file, or adding one, keeps the directory the user confirmed.
    write_skill(&skill, "Edited while the confirmation was open");
    std::fs::write(skill.join("notes.txt"), "added").unwrap();
    confirm(&mut app, &rx);

    assert!(!skill.exists());
    assert!(std::fs::symlink_metadata(temp.path().join("agent/sample")).is_err());
}

#[test]
fn discard_spares_a_directory_that_replaced_the_invalid_one() {
    let (_temp, mut app, rx) = fixture(|ws, _| {
        std::fs::create_dir(ws.skill_path("sample")).unwrap();
    });
    let skill = app.ws.skill_path("sample");
    open_health_discard(&mut app, &rx);

    replace(&skill, &app.ws.root.join("moved-away"));
    confirm(&mut app, &rx);

    assert_eq!(kept(&skill).as_deref(), Some("kept"));
}

#[test]
fn discard_spares_a_directory_repaired_in_place() {
    let (_temp, mut app, rx) = fixture(|ws, _| {
        std::fs::create_dir(ws.skill_path("sample")).unwrap();
    });
    let skill = app.ws.skill_path("sample");
    open_health_discard(&mut app, &rx);

    // The same directory becomes a usable skill before the user confirms
    // deleting "a directory that is not a usable skill".
    write_skill(&skill, "Restored");
    confirm(&mut app, &rx);

    assert!(skill.join("SKILL.md").is_file());
}

#[test]
fn discard_still_deletes_the_invalid_directory() {
    let (_temp, mut app, rx) = fixture(|ws, _| {
        std::fs::create_dir(ws.skill_path("sample")).unwrap();
    });
    let skill = app.ws.skill_path("sample");
    open_health_discard(&mut app, &rx);
    confirm(&mut app, &rx);
    assert!(!skill.exists());
}

#[test]
fn discard_spares_an_invalid_directory_that_replaced_the_invalid_one() {
    let (_temp, mut app, rx) = fixture(|ws, _| {
        std::fs::create_dir(ws.skill_path("sample")).unwrap();
    });
    let skill = app.ws.skill_path("sample");
    open_health_discard(&mut app, &rx);

    // The replacement is no more a usable skill than the directory it
    // replaced, but it is not the directory the dialog was opened for.
    std::fs::rename(&skill, app.ws.root.join("moved-away")).unwrap();
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(skill.join("kept.txt"), "kept").unwrap();
    confirm(&mut app, &rx);

    assert_eq!(kept(&skill).as_deref(), Some("kept"));
}
