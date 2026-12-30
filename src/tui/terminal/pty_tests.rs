//! Disposable real-PTY transport tests; no process environment changes.
use super::*;

// Only these variables reach the shell: no inherited HISTFILE, ENV,
// PROMPT_COMMAND or readline settings; history goes to /dev/null.
fn fixed_environment(command: &mut Command, dir: &Path) {
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("TERM", "dumb")
        .env("HISTFILE", "/dev/null")
        .env("PS1", "PTY> ")
        .env("BASH_SILENCE_DEPRECATION_WARNING", "1");
}
fn fixture() -> (skills::ops::DownloadDir, Session) {
    let dir = skills::ops::DownloadDir::new("terminal spaces").unwrap();
    let mut command = Command::new("/bin/sh");
    fixed_environment(&mut command, dir.path());
    let (tx, _) = mpsc::channel();
    let session = Session::spawn_command(command, 24, 80, tx).unwrap();
    (dir, session)
}
#[test]
fn fixture_shell_gets_a_fixed_environment() {
    use std::io::Write;
    let dir = skills::ops::DownloadDir::new("terminal environment").unwrap();
    // This shell is started directly, so variables already set on its command
    // stand in for exported ones: `env_clear` drops both. The file they name does
    // not exist. A shell may export variables of its own, so only this value is
    // looked for.
    let exported = dir.path().join("exported by the caller");
    let mut command = Command::new("/bin/sh");
    for name in [
        "SKILLS_TEST_EXPORTED",
        "HISTFILE",
        "ENV",
        "BASH_ENV",
        "PROMPT_COMMAND",
    ] {
        command.env(name, &exported);
    }
    fixed_environment(&mut command, dir.path());
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"env\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let output = String::from_utf8_lossy(&output.stdout);
    let received: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(_, value)| Path::new(value) == exported)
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
#[track_caller]
fn until(mut test: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !test() {
        assert!(Instant::now() < deadline, "PTY deadline");
        thread::sleep(Duration::from_millis(10));
    }
}
// Keep reading while waiting, as the App does. On macOS a shell cannot run its
// next command or exit until its output has been read.
#[track_caller]
fn exit_status(session: &mut Session) -> ExitStatus {
    let mut status = None;
    until(|| {
        session.flush();
        session.drain();
        status = session.try_wait().unwrap();
        status.is_some()
    });
    status.unwrap()
}
#[track_caller]
fn output(session: &mut Session, needle: &str) -> String {
    let mut text = String::new();
    until(|| {
        session.flush();
        for chunk in session.drain() {
            if let Output::Data(bytes) = chunk {
                text.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        text.contains(needle)
    });
    text
}
#[test]
fn canonical_cwd_resize_and_exit() {
    let (dir, mut session) = fixture();
    output(&mut session, "PTY> ");
    session.write(b"pwd\r");
    let cwd = dir.path().canonicalize().unwrap().display().to_string();
    output(&mut session, &cwd);
    session.resize(19, 71).unwrap();
    session.write(b"stty size\r");
    output(&mut session, "19 71");
    session.write(b"exit 3\r");
    assert_eq!(exit_status(&mut session).code(), Some(3));
}
#[test]
fn interrupt_sleep_and_background_slave_exit() {
    let (_dir, mut session) = fixture();
    output(&mut session, "PTY> ");
    session.write(b"sleep 100\r");
    let shell_pid = session.child.as_ref().unwrap().id() as libc::pid_t;
    // Input echo precedes job-control setup: SIGINT must target sleep, not sh.
    until(|| {
        session.flush();
        session.drain();
        let foreground = unsafe { libc::tcgetpgrp(session.master.as_raw_fd()) };
        foreground > 0 && foreground != shell_pid
    });
    session.write(&[3]);
    output(&mut session, "PTY> ");
    session.write(b"sleep 2 & exit\r");
    exit_status(&mut session);
    let start = Instant::now();
    drop(session);
    assert!(start.elapsed() < Duration::from_secs(1));
}
#[test]
fn bounded_paste_and_hup_ignoring_reaper() {
    let (_dir, mut session) = fixture();
    output(&mut session, "PTY> ");
    session.write(b"trap '' HUP; echo READY; sleep 3\r");
    output(&mut session, "READY\r\n");
    let large = crate::tui::terminal::input::paste(&"你".repeat(super::CAPACITY), true);
    for _ in 0..2 {
        session.write_paste(&large);
        assert!(session.pending.is_empty());
        assert!(session.take_overflow());
        assert!(!session.take_overflow());
    }
    let start = Instant::now();
    session.write(&vec![b'x'; 200_000]);
    assert!(start.elapsed() < Duration::from_secs(1));
    let pid = session.child.as_ref().unwrap().id() as libc::pid_t;
    drop(session);
    until(|| unsafe { libc::kill(pid, 0) } == -1);
}
