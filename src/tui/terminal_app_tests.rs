//! App-level terminal popup tests using disposable Libraries and explicit shells.
use super::*;
use std::time::Duration;

fn fixture() -> (
    skills::ops::DownloadDir,
    App,
    std::sync::mpsc::Receiver<Msg>,
) {
    fixture_with("/bin/sh")
}
fn fixture_with(
    shell: &str,
) -> (
    skills::ops::DownloadDir,
    App,
    std::sync::mpsc::Receiver<Msg>,
) {
    let root = skills::ops::DownloadDir::new("terminal app spaces").unwrap();
    Config {
        agents: vec![],
        ..Default::default()
    }
    .save(root.path())
    .unwrap();
    std::fs::create_dir(root.path().join("sample")).unwrap();
    std::fs::write(
        root.path().join("sample/SKILL.md"),
        "---\nname: sample\ndescription: Sample\n---\nBody",
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new_with_launch_directory(
        Workspace::open(root.path()).unwrap(),
        tx,
        Some(root.path()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let program = root.path().join("test shell");
    // Nothing of the caller's environment reaches the interactive shell: no HISTFILE,
    // ENV, PROMPT_COMMAND or readline settings; history goes to /dev/null.
    std::fs::write(&program, format!("#!/bin/sh\nexec /usr/bin/env -i PATH=\"$PATH\" HOME=\"$PWD\" TERM=\"$TERM\" HISTFILE=/dev/null PS1='APP> ' BASH_SILENCE_DEPRECATION_WARNING=1 {shell}\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    app.terminal_shell = Some(program.into_os_string());
    (root, app, rx)
}
/// Run a fixture shell script without a terminal while a marker, HISTFILE, ENV,
/// BASH_ENV and PROMPT_COMMAND are exported to it, and check that the shell it
/// starts receives none of them and keeps no history. A shell may export
/// variables of its own, so only the exported value is looked for.
pub(super) fn assert_fixed_environment(program: &std::ffi::OsStr, cwd: &std::path::Path) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    // The file does not exist; the path only has to be recognisable.
    let exported = cwd.join("exported by the caller");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut child = loop {
        match Command::new(program)
            .current_dir(cwd)
            .env("SKILLS_TEST_EXPORTED", &exported)
            .env("HISTFILE", &exported)
            .env("ENV", &exported)
            .env("BASH_ENV", &exported)
            .env("PROMPT_COMMAND", &exported)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => break child,
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("fixture shell spawn failed: {error}"),
        }
    };
    child.stdin.take().unwrap().write_all(b"env\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let output = String::from_utf8_lossy(&output.stdout);
    let received: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(_, value)| std::path::Path::new(value) == exported)
        .map(|(name, _)| name)
        .collect();
    assert!(
        received.is_empty(),
        "exported variables reached the shell: {received:?}"
    );
    assert!(
        output.lines().any(|line| line == "HISTFILE=/dev/null"),
        "shell history must go nowhere:\n{output}"
    );
}
#[test]
fn fixture_shell_gets_a_fixed_environment() {
    let (root, app, _rx) = fixture();
    assert_fixed_environment(
        app.terminal_shell.as_deref().unwrap(),
        &root.path().join("sample"),
    );
}
// App reports spawn errors as toasts. Use the fallible constructor for successful
// fixtures so only ETXTBSY is retried, never a different failure hidden by a toast.
fn open_fixture_terminal(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let program = app.terminal_shell.as_ref().unwrap();
    let cwd = super::super::terminal::skill_directory(&app.ws, "sample").unwrap();
    loop {
        match super::super::terminal::Terminal::open(
            program,
            "sample".into(),
            cwd.clone(),
            app.terminal_area,
            app.tx.clone(),
        ) {
            Ok(terminal) => {
                app.terminal = Some(terminal);
                return;
            }
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    error.kind() == std::io::ErrorKind::ExecutableFileBusy
                }) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("fixture terminal spawn failed: {error:#}"),
        }
    }
}

fn draw(app: &mut App, w: u16, h: u16) -> String {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}
fn until(
    app: &mut App,
    rx: &std::sync::mpsc::Receiver<Msg>,
    mut predicate: impl FnMut(&App) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !predicate(app) {
        assert!(Instant::now() < deadline, "application terminal deadline");
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(msg) => app.handle(msg),
            Err(_) => app.handle(Msg::Tick),
        }
    }
}
#[test]
fn popup_owns_input_resizes_and_refreshes_after_exit() {
    popup_round_trip("/bin/sh");
}
#[test]
fn popup_submits_pasted_commands_in_bash() {
    // bash 5 asks for bracketed paste, which the usual /bin/sh (dash) never does.
    // `--version` runs no startup file.
    let installed = std::process::Command::new("bash")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if installed {
        popup_round_trip("bash --norc --noprofile");
    }
}
fn popup_round_trip(shell: &str) {
    let (_root, mut app, rx) = fixture_with(shell);
    draw(&mut app, 120, 35);
    open_fixture_terminal(&mut app);
    assert!(app.task_ui_blocked());
    let rendered = draw(&mut app, 120, 35);
    assert!(rendered.contains("Terminal"));
    assert!(rendered.contains("sample"));
    assert!(!rendered.contains("F1 help"));
    let id = app.terminal.as_ref().unwrap().session.id;
    // Do not signal the startup wrapper before it has exec'd the interactive shell.
    until(&mut app, &rx, |a| {
        a.terminal
            .as_ref()
            .is_some_and(|t| t.parser.screen().contents().contains("APP> "))
    });
    app.handle(Msg::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)));
    app.handle(Msg::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    app.handle(Msg::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.context_help.is_none() && !app.should_quit());
    app.handle(Msg::Resize);
    assert!(draw(&mut app, 18, 5).contains("Resize"));
    assert_eq!(app.terminal.as_ref().unwrap().session.id, id);
    draw(&mut app, 100, 30);
    // Start a fresh shell for filesystem commands: queued control input above
    // must not race signal handling and flush the commands being tested below.
    app.on_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::CONTROL));
    app.on_key(KeyCode::Char('y').into());
    open_fixture_terminal(&mut app);
    until(&mut app, &rx, |a| {
        a.terminal
            .as_ref()
            .is_some_and(|t| t.parser.screen().contents().contains("APP> "))
    });
    // A shell with bracketed paste (bash 5, zsh) holds pasted newlines until
    // Enter, so every command is pasted as one line and submitted with a key.
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    app.handle(Msg::Paste("printf '\\033[2JREADY\\n'".into()));
    app.handle(Msg::Key(enter));
    // The cleared screen no longer shows the echoed command, only its output.
    until(&mut app, &rx, |a| {
        a.terminal.as_ref().is_some_and(|t| {
            let screen = t.parser.screen().contents();
            screen.contains("READY") && !screen.contains("printf")
        })
    });
    app.handle(Msg::Paste("mkdir ../created; printf '%s\\n' '---' 'name: created' 'description: Created' '---' > ../created/SKILL.md; exit 3".into()));
    app.handle(Msg::Key(enter));
    until(&mut app, &rx, |a| a.terminal.is_none());
    // Check the short-lived toast before a loaded worker finishes the scan.
    assert!(draw(&mut app, 140, 35).contains("Shell exited with status 3"));
    until(&mut app, &rx, |a| a.snap.get("created").is_some());
}
#[test]
fn prompt_consumes_paste_and_refresh_waits_for_tasks() {
    let (_root, mut app, _rx) = fixture();
    draw(&mut app, 100, 30);
    open_fixture_terminal(&mut app);
    let close = KeyEvent::new(KeyCode::Char('4'), KeyModifiers::CONTROL);
    app.on_key(close);
    assert!(app.terminal.as_ref().unwrap().close_prompt);
    app.on_paste("exit\n");
    assert!(!app.terminal.as_ref().unwrap().close_prompt);
    app.on_key(close);
    app.on_key(KeyCode::Esc.into());
    assert!(!app.terminal.as_ref().unwrap().close_prompt);
    app.on_key(close);
    app.on_key(close);
    assert!(!app.terminal.as_ref().unwrap().close_prompt);
    for modifiers in [
        KeyModifiers::CONTROL,
        KeyModifiers::ALT,
        KeyModifiers::SUPER,
    ] {
        app.on_key(close);
        app.on_key(KeyEvent::new(KeyCode::Char('y'), modifiers));
        assert!(app.terminal.is_some(), "modified y must not end the shell");
        assert!(!app.terminal.as_ref().unwrap().close_prompt);
    }
    app.tasks_running = 1;
    app.pending_task_ui.push_back(Action::Search {
        query: "created".into(),
        focus_list: false,
    });
    app.on_key(close);
    app.on_key(KeyCode::Char('y').into());
    assert!(app.terminal.is_none() && app.terminal_refresh_pending);
    app.tasks_running = 0;
    app.handle(Msg::Tick);
    assert!(!app.terminal_refresh_pending);
    assert!(app.pending_task_ui.is_empty());
}
#[test]
fn skill_actions_open_terminal_through_app_and_close_refreshes() {
    let (_root, mut app, _rx) = fixture();
    // A system binary cannot race a freshly written script. No shell is needed:
    // this test exercises App/menu routing and immediate lifecycle, and `cat`
    // reads no startup file and writes no history.
    app.terminal_shell = Some("cat".into());
    let ctx = Ctx {
        ws: &app.ws,
        snap: &app.snap,
        settings: &app.settings,
    };
    app.search.set_query("sample", &ctx);
    app.search.focus_list();
    draw(&mut app, 120, 35);
    app.handle(Msg::Key(KeyCode::Char('a').into()));
    assert!(app.context_menu.is_some());
    app.handle(Msg::Key(KeyCode::Char('!').into()));
    assert!(app.terminal.is_some());
    assert!(app.context_menu.is_none());
    assert!(app.command_palette.is_none());
    assert!(app.context_help.is_none());
    assert!(app.task_ui_blocked());
    assert!(draw(&mut app, 120, 35).contains("Terminal · sample"));

    app.handle(Msg::Key(KeyEvent::new(
        KeyCode::Char('4'),
        KeyModifiers::CONTROL,
    )));
    assert!(app.terminal.as_ref().unwrap().close_prompt);
    app.handle(Msg::Key(KeyCode::Char('y').into()));
    assert!(app.terminal.is_none());
    assert!(!app.terminal_refresh_pending);
    assert!(
        app.latest_scan_task.is_some(),
        "close must schedule the refresh"
    );
}

#[test]
fn missing_skill_and_shell_never_fallback() {
    let (_root, mut app, _rx) = fixture();
    app.open_terminal("absent".into());
    assert!(app.terminal.is_none());
    app.terminal_shell = Some("/not/a/shell".into());
    app.open_terminal("sample".into());
    assert!(app.terminal.is_none());
    assert_eq!(
        super::super::terminal::shell(None),
        std::ffi::OsStr::new("/bin/sh")
    );
    assert_eq!(
        super::super::terminal::shell(Some(std::ffi::OsStr::new(""))),
        std::ffi::OsStr::new("/bin/sh")
    );
}
