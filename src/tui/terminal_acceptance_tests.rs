//! End-to-end checks of the terminal popup through real PTYs and the App.
//!
//! Coverage: canonical cwd and shell failures; exit/signal/HUP
//! lifecycle (including a slave retained by a background job); bounded paste and
//! output; reserved-key prompt transitions; mouse modes and outside clicks;
//! CJK/color/cursor/sizing; stale wakes, refresh and deferred task dialogs.
//! Fixtures never read SHELL or mutate the process environment.

use super::*;
use crate::tui::terminal::pty::{Output, Session};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

#[track_caller]
fn deadline(mut predicate: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !predicate() {
        assert!(Instant::now() < end, "acceptance deadline exceeded");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// A concurrent test's fork can briefly inherit the script's write descriptor.
// Retry only ETXTBSY; other spawn failures must remain visible immediately.
fn retry_executable_busy<T>(mut open: impl FnMut() -> anyhow::Result<T>) -> T {
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match open() {
            Ok(value) => return value,
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    error.kind() == std::io::ErrorKind::ExecutableFileBusy
                }) && Instant::now() < end =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("terminal fixture launch failed: {error:#}"),
        }
    }
}

fn pty_fixture() -> (skills::ops::DownloadDir, Session) {
    let dir = skills::ops::DownloadDir::new("terminal PTY spaces").unwrap();
    let script = dir.path().join("controlled shell");
    std::fs::write(&script, "#!/bin/sh\necho $$ > shell-pid\nexec /usr/bin/env -i PATH=\"$PATH\" HOME=\"$PWD\" TERM=\"$TERM\" HISTFILE=/dev/null PS1='TEST> ' BASH_SILENCE_DEPRECATION_WARNING=1 /bin/sh\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (tx, _) = std::sync::mpsc::channel();
    let session = retry_executable_busy(|| {
        Ok(Session::spawn(
            script.as_os_str(),
            dir.path(),
            24,
            80,
            tx.clone(),
        )?)
    });
    (dir, session)
}

#[track_caller]
fn read_until(session: &mut Session, needle: &str) -> String {
    let mut text = String::new();
    deadline(|| {
        session.flush();
        for output in session.drain() {
            if let Output::Data(data) = output {
                text.push_str(&String::from_utf8_lossy(&data));
            }
        }
        text.contains(needle)
    });
    text
}

// Keep reading while waiting, as the App does. On macOS a shell cannot run its
// next command or exit until its output has been read.
#[track_caller]
fn read_while_waiting(session: &mut Session, mut predicate: impl FnMut(&mut Session) -> bool) {
    deadline(|| {
        session.flush();
        session.drain();
        predicate(session)
    });
}

#[track_caller]
fn pid_file(session: &mut Session, dir: &std::path::Path, name: &str) -> i32 {
    let file = dir.join(name);
    read_while_waiting(session, |_| {
        std::fs::read_to_string(&file).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
    });
    std::fs::read_to_string(file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| stat.rsplit(')').next().unwrap().split_whitespace().next() != Some("Z"))
}

#[cfg(not(target_os = "linux"))]
fn running(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

// Failure cleanup owns only PIDs created inside this disposable test.
struct Cleanup(Vec<i32>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            if running(*pid) {
                unsafe {
                    libc::kill(*pid, libc::SIGKILL);
                }
            }
        }
    }
}

#[test]
fn terminal_acceptance_fixture_shells_get_a_fixed_environment() {
    let (dir, _session) = pty_fixture();
    super::terminal_app_tests::assert_fixed_environment(
        dir.path().join("controlled shell").as_os_str(),
        dir.path(),
    );
    let (root, mut app, _rx) = fixture();
    app_shell(&mut app, root.path());
    super::terminal_app_tests::assert_fixed_environment(
        app.terminal_shell.as_deref().unwrap(),
        &root.path().join("skill with spaces"),
    );
}

#[test]
fn terminal_acceptance_sigkill_is_detected_without_eof_dependency() {
    let (dir, mut session) = pty_fixture();
    read_until(&mut session, "TEST> ");
    let pid = pid_file(&mut session, dir.path(), "shell-pid");
    let _cleanup = Cleanup(vec![pid]);
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    let mut status = None;
    read_while_waiting(&mut session, |s| {
        status = s.try_wait().unwrap();
        status.is_some()
    });
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn terminal_acceptance_forced_close_reaps_shell_but_allows_hup_ignoring_job() {
    let (dir, mut session) = pty_fixture();
    read_until(&mut session, "TEST> ");
    session.write(b"trap '' HUP; sleep 100 & echo $! > job-pid; wait\r");
    let job = pid_file(&mut session, dir.path(), "job-pid");
    let shell = pid_file(&mut session, dir.path(), "shell-pid");
    let _cleanup = Cleanup(vec![job, shell]);
    let start = Instant::now();
    drop(session);
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "UI blocked on drop"
    );
    deadline(|| unsafe { libc::kill(shell, 0) == -1 });
    // B10a: closing a terminal is not a process-tree kill.
    assert!(running(job), "HUP-ignoring background job should survive");
}

#[test]
fn terminal_acceptance_forced_close_ends_running_foreground_sleep() {
    let (dir, mut session) = pty_fixture();
    read_until(&mut session, "TEST> ");
    session.write(b"sh -c 'echo $$ > job-pid; exec sleep 100'\r");
    let job = pid_file(&mut session, dir.path(), "job-pid");
    let shell = pid_file(&mut session, dir.path(), "shell-pid");
    let _cleanup = Cleanup(vec![job, shell]);
    drop(session);
    deadline(|| !running(shell) && !running(job));
}

#[test]
fn terminal_acceptance_natural_exit_reaps_shell_but_allows_background_job() {
    let (dir, mut session) = pty_fixture();
    read_until(&mut session, "TEST> ");
    session.write(b"sleep 100 & echo $! > job-pid; exit\r");
    let job = pid_file(&mut session, dir.path(), "job-pid");
    let shell = pid_file(&mut session, dir.path(), "shell-pid");
    let _cleanup = Cleanup(vec![job]);
    read_while_waiting(&mut session, |s| s.try_wait().unwrap().is_some());
    drop(session);
    assert_eq!(unsafe { libc::kill(shell, 0) }, -1, "shell was not reaped");
    assert!(
        running(job),
        "B10a permits the background job to retain the slave"
    );
}

#[test]
fn terminal_acceptance_paste_and_overflow_are_nonblocking() {
    let (dir, mut session) = pty_fixture();
    read_until(&mut session, "TEST> ");
    session.write(b"sleep 100 & echo $! > job-pid; wait\r");
    let job = pid_file(&mut session, dir.path(), "job-pid");
    let shell = pid_file(&mut session, dir.path(), "shell-pid");
    let _cleanup = Cleanup(vec![job, shell]);
    let start = Instant::now();
    session.write(&vec![b'x'; 200_000]);
    assert!(start.elapsed() < Duration::from_millis(200));
    session.write(&vec![b'x'; 2_000_000]);
    assert!(session.take_overflow());
    assert!(!session.take_overflow(), "overflow toast repeated");
}

#[test]
fn terminal_acceptance_spawn_errors_name_missing_and_nonexecutable_programs() {
    let dir = skills::ops::DownloadDir::new("terminal failed shell").unwrap();
    let path = dir.path().join("missing shell");
    let (tx, _) = std::sync::mpsc::channel();
    assert!(Session::spawn(path.as_os_str(), dir.path(), 24, 80, tx.clone()).is_err());
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Session::spawn(path.as_os_str(), dir.path(), 24, 80, tx).is_err());
}

#[test]
fn terminal_acceptance_bracketed_paste_cannot_reconstruct_end_marker() {
    use crate::tui::terminal::input;
    let encoded = input::paste("\x1b[20\x1b[201~1~", true);
    assert!(encoded.starts_with(b"\x1b[200~"));
    assert!(encoded.ends_with(b"\x1b[201~"));
    let body = &encoded[6..encoded.len() - 6];
    assert!(
        !body.contains(&27),
        "paste content retained an executable escape"
    );
    assert_eq!(
        encoded.windows(6).filter(|w| *w == b"\x1b[201~").count(),
        1,
        "nested end-marker removal reconstructed an early paste terminator"
    );
}

#[test]
fn terminal_acceptance_all_control_aliases_and_modified_keys() {
    use crate::tui::terminal::input;
    use crossterm::event::{KeyEventKind, KeyModifiers as M};
    for (chars, expected) in [
        (" @2", 0),
        ("[3", 27),
        ("\\4", 28),
        ("]5", 29),
        ("^6", 30),
        ("_/7", 31),
        ("?8", 127),
    ] {
        for c in chars.chars() {
            assert_eq!(
                input::key(KeyEvent::new(KeyCode::Char(c), M::CONTROL), false),
                [expected]
            );
            assert_eq!(
                input::key(KeyEvent::new(KeyCode::Char(c), M::CONTROL | M::ALT), true),
                [27, expected]
            );
        }
    }
    for c in 'a'..='z' {
        assert_eq!(
            input::key(KeyEvent::new(KeyCode::Char(c), M::CONTROL), false),
            [c as u8 - b'a' + 1]
        );
    }
    for (code, suffix) in [
        (KeyCode::Up, "A"),
        (KeyCode::Down, "B"),
        (KeyCode::Right, "C"),
        (KeyCode::Left, "D"),
        (KeyCode::Home, "H"),
        (KeyCode::End, "F"),
        (KeyCode::F(1), "P"),
        (KeyCode::F(4), "S"),
    ] {
        assert_eq!(
            input::key(KeyEvent::new(code, M::SHIFT | M::ALT | M::CONTROL), true),
            format!("\x1b[1;8{suffix}").as_bytes()
        );
    }
    assert_eq!(
        input::key(KeyEvent::new(KeyCode::Char('中'), M::ALT), false),
        "\x1b中".as_bytes()
    );
    let mut released = KeyEvent::new(KeyCode::Char('q'), M::NONE);
    released.kind = KeyEventKind::Release;
    assert!(input::key(released, false).is_empty());
    released.kind = KeyEventKind::Repeat;
    assert_eq!(input::key(released, false), b"q");
}

#[test]
fn terminal_acceptance_mouse_modes_edges_and_utf8_limit() {
    use crate::tui::terminal::input;
    use crossterm::event::{KeyModifiers as M, MouseEventKind as K};
    use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};
    let area = Rect::new(5, 7, 3000, 20);
    let mut event = MouseEvent {
        kind: K::Moved,
        column: 5,
        row: 7,
        modifiers: M::NONE,
    };
    for mode in [
        Mode::None,
        Mode::Press,
        Mode::PressRelease,
        Mode::ButtonMotion,
    ] {
        assert!(input::mouse(event, area, mode, Encoding::Sgr).is_empty());
    }
    assert_eq!(
        input::mouse(event, area, Mode::AnyMotion, Encoding::Sgr),
        b"\x1b[<35;1;1M"
    );
    event.kind = K::Drag(MouseButton::Right);
    event.modifiers = M::SHIFT | M::ALT | M::CONTROL;
    assert_eq!(
        input::mouse(event, area, Mode::ButtonMotion, Encoding::Sgr),
        b"\x1b[<62;1;1M"
    );
    event.kind = K::Up(MouseButton::Right);
    assert_eq!(
        input::mouse(event, area, Mode::PressRelease, Encoding::Sgr),
        b"\x1b[<30;1;1m"
    );
    event.modifiers = M::NONE;
    event.kind = K::Down(MouseButton::Left);
    event.column = area.x + 222;
    assert_eq!(
        input::mouse(event, area, Mode::Press, Encoding::Default),
        [27, 91, 77, 32, 255, 33]
    );
    event.column += 1;
    assert!(input::mouse(event, area, Mode::Press, Encoding::Default).is_empty());
    event.column = area.x + 2014;
    assert!(!input::mouse(event, area, Mode::Press, Encoding::Utf8).is_empty());
    event.column += 1;
    assert!(input::mouse(event, area, Mode::Press, Encoding::Utf8).is_empty());
    event.column = area.x - 1;
    assert!(input::mouse(event, area, Mode::AnyMotion, Encoding::Sgr).is_empty());
}

fn popup_fixture() -> (skills::ops::DownloadDir, crate::tui::terminal::Terminal) {
    let (dir, session) = pty_fixture();
    let parser = vt100::Parser::new_with_callbacks(
        std::num::NonZeroU16::new(24).unwrap(),
        std::num::NonZeroU16::new(80).unwrap(),
        1000,
        crate::tui::terminal::Replies::default(),
    );
    let terminal = crate::tui::terminal::Terminal {
        session,
        parser,
        key: "skill with spaces".into(),
        cwd: dir.path().canonicalize().unwrap(),
        close_prompt: false,
        mouse_pressed: false,
        content: Rect::new(4, 4, 80, 24),
    };
    (dir, terminal)
}

#[test]
fn terminal_acceptance_prompt_transitions_consume_paste_and_ignore_mouse() {
    use crossterm::event::{KeyModifiers as M, MouseEventKind};
    let (_dir, mut terminal) = popup_fixture();
    let close = KeyEvent::new(KeyCode::Char('4'), M::CONTROL);
    assert!(!terminal.on_key(close));
    assert!(terminal.close_prompt);
    terminal.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: M::NONE,
    });
    assert!(terminal.close_prompt, "mouse dismissed close prompt");
    read_until(&mut terminal.session, "TEST> ");
    terminal.on_paste("touch pasted-by-mistake\n");
    terminal.session.write(b"echo CHECKED\r");
    read_until(&mut terminal.session, "CHECKED\r\nTEST> ");
    assert!(!_dir.path().join("pasted-by-mistake").exists());
    assert!(!terminal.close_prompt);
    for key in [
        KeyCode::Char('n'),
        KeyCode::Esc,
        KeyCode::Char('q'),
        KeyCode::F(1),
    ] {
        terminal.on_key(close);
        assert!(!terminal.on_key(KeyEvent::new(key, M::NONE)));
        assert!(!terminal.close_prompt);
    }
    terminal.on_key(close);
    assert!(!terminal.on_key(close));
    assert!(!terminal.close_prompt);
    for modifiers in [M::CONTROL, M::ALT, M::SHIFT, M::CONTROL | M::ALT] {
        terminal.on_key(close);
        assert!(
            !terminal.on_key(KeyEvent::new(KeyCode::Char('y'), modifiers)),
            "modified y unexpectedly confirmed close"
        );
        assert!(!terminal.close_prompt);
    }
    terminal.on_key(close);
    assert!(terminal.on_key(KeyEvent::new(KeyCode::Char('y'), M::NONE)));
}

#[test]
fn terminal_acceptance_render_cursor_scrollback_and_tiny_geometry() {
    use crossterm::event::KeyModifiers as M;
    use ratatui::{
        Terminal as Renderer,
        backend::{Backend, TestBackend},
        style::{Color, Modifier},
    };
    let (_dir, mut popup) = popup_fixture();
    let theme = crate::tui::theme::Theme::default();
    let mut renderer = Renderer::new(TestBackend::new(120, 36)).unwrap();
    renderer.draw(|f| popup.draw(f, f.area(), &theme)).unwrap();
    popup
        .parser
        .process("\x1b[2J\x1b[H\x1b[38;2;1;2;3;48;5;42;7m中文".as_bytes());
    renderer.draw(|f| popup.draw(f, f.area(), &theme)).unwrap();
    let area = popup.content;
    let cell = &renderer.backend().buffer()[(area.x, area.y)];
    assert_eq!(cell.symbol(), "中");
    assert_eq!(cell.fg, Color::Rgb(1, 2, 3));
    assert_eq!(cell.bg, Color::Indexed(42));
    assert!(cell.modifier.contains(Modifier::REVERSED));
    assert_eq!(
        renderer.backend_mut().get_cursor_position().unwrap(),
        (area.x + 4, area.y).into()
    );
    for _ in 0..1100 {
        popup.parser.process(b"line\r\n");
    }
    popup.on_key(KeyEvent::new(KeyCode::PageUp, M::SHIFT));
    assert!(popup.parser.screen().scrollback() > 0);
    assert!(!popup.cursor_visible());
    renderer.draw(|f| popup.draw(f, f.area(), &theme)).unwrap();
    assert!(
        renderer
            .backend()
            .buffer()
            .content
            .iter()
            .any(|c| c.symbol().contains('↑'))
    );
    popup.on_paste("hello");
    assert_eq!(popup.parser.screen().scrollback(), 0);
    let last_size = popup.parser.screen().size();
    for (width, height) in [(1, 1), (2, 2), (10, 5), (20, 4)] {
        let mut tiny = Renderer::new(TestBackend::new(width, height)).unwrap();
        tiny.draw(|f| popup.draw(f, f.area(), &theme)).unwrap();
        assert_eq!(popup.parser.screen().size(), last_size);
        assert!(!popup.cursor_visible());
        assert!(popup.session.try_wait().unwrap().is_none());
    }
}

#[test]
fn terminal_acceptance_canonical_directory_fresh_validation_and_shell_defaults() {
    use crate::tui::terminal::{shell, skill_directory};
    use std::ffi::OsStr;
    let (root, app, _) = fixture();
    let expected = root
        .path()
        .join("skill with spaces")
        .canonicalize()
        .unwrap();
    assert_eq!(
        skill_directory(&app.ws, "skill with spaces").unwrap(),
        expected
    );
    assert!(skill_directory(&app.ws, "../missing").is_err());
    std::fs::remove_file(expected.join("SKILL.md")).unwrap();
    assert!(skill_directory(&app.ws, "skill with spaces").is_err());
    assert_eq!(shell(None), OsStr::new("/bin/sh"));
    assert_eq!(shell(Some(OsStr::new(""))), OsStr::new("/bin/sh"));
    assert_eq!(
        shell(Some(OsStr::new("/missing shell"))),
        OsStr::new("/missing shell")
    );
}

#[test]
fn terminal_acceptance_menu_item_available_only_for_library_skill() {
    use crate::tui::components::context_menu::{Command, Target};
    let (_root, mut app, _) = fixture();
    let ctx = Ctx {
        ws: &app.ws,
        snap: &app.snap,
        settings: &app.settings,
    };
    app.search.focus_list();
    app.search.set_query("sample", &ctx);
    let menu = app.search.actions_menu(&ctx).unwrap();
    assert!(matches!(menu.target, Target::Skill(_)));
    let terminal = menu
        .items
        .iter()
        .find(|i| i.command == Command::Terminal)
        .unwrap();
    assert_eq!(terminal.label, "Open terminal");
    assert_eq!(terminal.shortcut, KeyCode::Char('!'));
    assert!(terminal.disabled.is_none());
    app.search.restrict_agent("fake-agent".into());
    assert!(
        !app.search
            .actions_menu(&ctx)
            .unwrap()
            .items
            .iter()
            .any(|i| i.command == Command::Terminal)
    );
}

#[test]
fn terminal_acceptance_member_panel_menu_and_missing_files() {
    use crate::tui::components::context_menu::Command;
    use crate::tui::views::search::{SearchView, SkillPanelOptions};
    let (_root, mut app, _) = fixture();
    for scope in [
        LayoutScope::Tags,
        LayoutScope::Presets,
        LayoutScope::Repositories,
    ] {
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        let mut panel = SearchView::panel(
            SkillPanelOptions::new(vec!["skill with spaces".into()], "Members".into(), scope),
            &ctx,
        );
        panel.refresh(&ctx);
        panel.focus_list();
        assert!(panel.actions_menu(&ctx).unwrap().allows(Command::Terminal));
    }
    app.snap
        .skills
        .iter_mut()
        .find(|r| r.key == "skill with spaces")
        .unwrap()
        .status = skills::reconcile::SkillStatus::Missing;
    let ctx = Ctx {
        ws: &app.ws,
        snap: &app.snap,
        settings: &app.settings,
    };
    let mut missing_panel = SearchView::panel(
        SkillPanelOptions::new(
            vec!["skill with spaces".into()],
            "Missing members".into(),
            LayoutScope::Tags,
        ),
        &ctx,
    );
    missing_panel.focus_list();
    let menu = missing_panel.actions_menu(&ctx).unwrap();
    let item = menu
        .items
        .iter()
        .find(|i| i.command == Command::Terminal)
        .unwrap();
    assert_eq!(
        item.disabled.as_deref(),
        Some("Skill files are unavailable")
    );
}

fn draw_app(app: &mut App) -> String {
    let mut renderer = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
    renderer.draw(|f| app.draw(f)).unwrap();
    renderer
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}

fn service_until(
    app: &mut App,
    rx: &std::sync::mpsc::Receiver<Msg>,
    mut predicate: impl FnMut(&App) -> bool,
) {
    deadline(|| {
        if let Ok(msg) = rx.try_recv() {
            app.handle(msg);
        } else {
            app.handle(Msg::Tick);
        }
        predicate(app)
    });
}

fn app_shell(app: &mut App, root: &std::path::Path) {
    let script = root.join("controlled shell");
    std::fs::write(&script, "#!/bin/sh\nexec /usr/bin/env -i PATH=\"$PATH\" HOME=\"$PWD\" TERM=\"$TERM\" HISTFILE=/dev/null PS1='TEST> ' BASH_SILENCE_DEPRECATION_WARNING=1 /bin/sh\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    app.terminal_shell = Some(script.clone().into_os_string());
    draw_app(app);
    let cwd = crate::tui::terminal::skill_directory(&app.ws, "skill with spaces").unwrap();
    // Open at the Result-returning boundary so only ETXTBSY is retried, not
    // unrelated App error toasts. The fixture has no preexisting overlays.
    app.terminal = Some(retry_executable_busy(|| {
        crate::tui::terminal::Terminal::open(
            script.as_os_str(),
            "skill with spaces".into(),
            cwd.clone(),
            app.terminal_area,
            app.tx.clone(),
        )
    }));
}

#[test]
fn terminal_acceptance_app_raw_input_precedence_is_exact() {
    let (root, mut app, rx) = fixture();
    app_shell(&mut app, root.path());
    app.handle(Msg::Paste(
        "stty raw -echo; printf READY > ready; dd bs=1 count=7 of=keys 2>/dev/null; stty sane\n"
            .into(),
    ));
    let cwd = root.path().join("skill with spaces");
    service_until(&mut app, &rx, |_| cwd.join("ready").exists());
    for event in [
        KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    ] {
        app.handle(Msg::Key(event));
    }
    service_until(&mut app, &rx, |_| {
        std::fs::read(cwd.join("keys")).is_ok_and(|v| v.len() == 7)
    });
    assert_eq!(
        std::fs::read(cwd.join("keys")).unwrap(),
        b"\x1bOP\x03\x1bq\r"
    );
    assert!(!app.quit && app.context_help.is_none() && app.quit_prompt.is_none());
    assert!(app.task_ui_blocked());
}

#[test]
fn terminal_acceptance_app_output_is_not_activity_and_stale_wake_does_not_close() {
    let (root, mut app, rx) = fixture();
    app_shell(&mut app, root.path());
    let id = app.terminal.as_ref().unwrap().session.id;
    app.last_user_activity = Instant::now() - Duration::from_secs(3);
    let before = app.last_user_activity;
    app.handle(Msg::TerminalOutput(id + 999));
    assert_eq!(app.last_user_activity, before);
    assert_eq!(app.terminal.as_ref().unwrap().session.id, id);
    app.terminal
        .as_mut()
        .unwrap()
        .session
        .write(b"printf 'activity-test\\n'\r");
    service_until(&mut app, &rx, |a| {
        a.terminal
            .as_ref()
            .unwrap()
            .parser
            .screen()
            .contents()
            .contains("activity-test")
    });
    assert_eq!(app.last_user_activity, before);
    app.handle(Msg::Resize);
    draw_app(&mut app);
    assert_eq!(app.terminal.as_ref().unwrap().session.id, id);
}

#[test]
fn terminal_acceptance_app_refresh_defers_writes_and_drains_queued_ui() {
    let (root, mut app, rx) = fixture();
    app_shell(&mut app, root.path());
    app.single_write_running = true;
    app.pending_task_ui.push_back(Action::Search {
        query: "fresh".into(),
        focus_list: false,
    });
    app.handle(Msg::Paste("mkdir ../fresh; printf '%s\\n' '---' 'name: fresh' 'description: Fresh' '---' > ../fresh/SKILL.md; exit 3\n".into()));
    service_until(&mut app, &rx, |a| a.terminal.is_none());
    assert!(draw_app(&mut app).contains("status 3"));
    assert!(app.terminal_refresh_pending);
    assert!(app.snap.get("fresh").is_none());
    app.single_write_running = false;
    app.handle(Msg::Tick);
    service_until(&mut app, &rx, |a| a.snap.get("fresh").is_some());
    assert!(!app.terminal_refresh_pending);
    assert!(app.pending_task_ui.is_empty());
}

fn fixture() -> (
    skills::ops::DownloadDir,
    App,
    std::sync::mpsc::Receiver<Msg>,
) {
    let root = skills::ops::DownloadDir::new("terminal acceptance spaces").unwrap();
    Config {
        agents: vec![],
        ..Default::default()
    }
    .save(root.path())
    .unwrap();
    std::fs::create_dir_all(root.path().join("skill with spaces")).unwrap();
    std::fs::write(
        root.path().join("skill with spaces/SKILL.md"),
        "---\nname: sample\ndescription: Terminal acceptance\n---\nBody\n",
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let app = App::new_with_launch_directory(
        Workspace::open(root.path()).unwrap(),
        tx,
        Some(root.path()),
    )
    .unwrap();
    (root, app, rx)
}
