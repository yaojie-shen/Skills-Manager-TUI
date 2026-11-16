//! Disposable real-PTY transport tests; no process environment changes.
use super::*;

fn fixture() -> (skills::ops::DownloadDir, Session) {
    let dir = skills::ops::DownloadDir::new("terminal spaces").unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("ENV")
        .env("PS1", "PTY> ")
        .env("BASH_SILENCE_DEPRECATION_WARNING", "1");
    let (tx, _) = mpsc::channel();
    let session = Session::spawn_command(command, 24, 80, tx).unwrap();
    (dir, session)
}
fn until(mut test: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !test() {
        assert!(Instant::now() < deadline, "PTY deadline");
        thread::sleep(Duration::from_millis(10));
    }
}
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
    until(|| {
        session
            .try_wait()
            .unwrap()
            .is_some_and(|s| s.code() == Some(3))
    });
}
#[test]
fn interrupt_sleep_and_background_slave_exit() {
    let (_dir, mut session) = fixture();
    output(&mut session, "PTY> ");
    session.write(b"sleep 20\r");
    let shell_pid = session.child.as_ref().unwrap().id() as libc::pid_t;
    // Input echo precedes job-control setup: SIGINT must target sleep, not sh.
    until(|| {
        session.flush();
        let foreground = unsafe { libc::tcgetpgrp(session.master.as_raw_fd()) };
        foreground > 0 && foreground != shell_pid
    });
    session.write(&[3]);
    output(&mut session, "PTY> ");
    session.write(b"sleep 2 & exit\r");
    until(|| session.try_wait().unwrap().is_some());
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
    let start = Instant::now();
    session.write(&vec![b'x'; 200_000]);
    assert!(start.elapsed() < Duration::from_secs(1));
    let pid = session.child.as_ref().unwrap().id() as libc::pid_t;
    drop(session);
    until(|| unsafe { libc::kill(pid, 0) } == -1);
}
