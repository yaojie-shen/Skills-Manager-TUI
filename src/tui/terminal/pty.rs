//! Nonblocking PTY transport. The UI owns/reaps the shell until handing it to a
//! detached hangup reaper. Only thread-creation failure falls back to synchronous
//! kill/wait so Drop cannot panic or abandon its child. A bounded reader
//! uses select (including on Darwin), a wake socket, and coalesced session IDs.
//! openpty has a short, unavoidable window before FD_CLOEXEC is installed.
//! Close always reaps the shell and hangs up its foreground job; background jobs
//! rely on shell forwarding, and HUP-ignoring processes may survive by design.

use super::super::event::Msg;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

const CHUNK: usize = 64 * 1024;
const CAPACITY: usize = 1024 * 1024;
const GRACE: Duration = Duration::from_secs(2);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub enum Output {
    Data(Vec<u8>),
    End,
}

pub struct Session {
    pub id: u64,
    master: OwnedFd,
    wake: Option<UnixStream>,
    output: Option<Receiver<Output>>,
    notified: Arc<AtomicBool>,
    child: Option<Child>,
    pending: VecDeque<u8>,
    overflow: bool,
    overflow_reported: bool,
}

fn check(value: libc::c_int) -> io::Result<()> {
    if value == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn window(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Session {
    pub fn spawn(
        program: &OsStr,
        cwd: &Path,
        rows: u16,
        cols: u16,
        tx: Sender<Msg>,
    ) -> io::Result<Self> {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env_remove("COLUMNS")
            .env_remove("LINES");
        Self::spawn_command(command, rows, cols, tx)
    }

    // Command injection keeps tests independent of HOME, ENV and the user's shell.
    pub(super) fn spawn_command(
        mut command: Command,
        rows: u16,
        cols: u16,
        tx: Sender<Msg>,
    ) -> io::Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        let mut size = window(rows, cols);
        unsafe {
            check(libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                // libc declares constness differently on macOS and Linux.
                std::ptr::addr_of_mut!(size) as _,
            ))?;
        }
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        unsafe {
            check(libc::fcntl(
                master.as_raw_fd(),
                libc::F_SETFD,
                libc::FD_CLOEXEC,
            ))?;
            check(libc::fcntl(
                slave.as_raw_fd(),
                libc::F_SETFD,
                libc::FD_CLOEXEC,
            ))?;
            let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            check(flags)?;
            check(libc::fcntl(
                master.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK,
            ))?;
        }
        let reader = master.try_clone()?;
        let (wake, reader_wake) = UnixStream::pair()?;
        for fd in [reader.as_raw_fd(), reader_wake.as_raw_fd()] {
            if fd as usize >= libc::FD_SETSIZE {
                return Err(io::Error::other("PTY descriptor exceeds select FD_SETSIZE"));
            }
        }
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        unsafe {
            command.pre_exec(|| {
                check(libc::setsid())?;
                check(libc::ioctl(0, libc::TIOCSCTTY as _, 0))?;
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut action.sa_mask);
                for signal in [
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTSTP,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                    libc::SIGHUP,
                    libc::SIGPIPE,
                    libc::SIGCHLD,
                ] {
                    check(libc::sigaction(signal, &action, std::ptr::null_mut()))?;
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        drop(command); // Drop every parent copy of the slave immediately.
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let notified = Arc::new(AtomicBool::new(false));
        let (out_tx, output) = mpsc::sync_channel(CAPACITY / CHUNK);
        let notify = notified.clone();
        let spawn = thread::Builder::new()
            .name(format!("terminal-reader-{id}"))
            .spawn(move || {
                let send = |output| {
                    if out_tx.send(output).is_err() {
                        return false;
                    }
                    if !notify.swap(true, Ordering::AcqRel) {
                        let _ = tx.send(Msg::TerminalOutput(id));
                    }
                    true
                };
                let mut bytes = vec![0; CHUNK];
                loop {
                    match ready(reader.as_raw_fd(), reader_wake.as_raw_fd()) {
                        Ok(false) => break,
                        Err(_) => {
                            send(Output::End);
                            break;
                        }
                        Ok(true) => {}
                    }
                    let n = unsafe {
                        libc::read(reader.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len())
                    };
                    if n > 0 {
                        if !send(Output::Data(bytes[..n as usize].to_vec())) {
                            break;
                        }
                    } else if n == 0 {
                        send(Output::End);
                        break;
                    } else {
                        let error = io::Error::last_os_error();
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) {
                            continue;
                        }
                        send(Output::End);
                        break;
                    }
                }
            });
        let session = Self {
            id,
            master,
            wake: Some(wake),
            output: Some(output),
            notified,
            child: Some(child),
            pending: VecDeque::new(),
            overflow: false,
            overflow_reported: false,
        };
        spawn?; // On thread creation failure, Session's drop still hangs up/reaps.
        Ok(session)
    }

    pub fn drain(&mut self) -> Vec<Output> {
        // Clear before draining: a concurrent send either gets drained or wakes us.
        self.notified.store(false, Ordering::Release);
        self.output
            .as_ref()
            .map(|rx| rx.try_iter().take(CAPACITY / CHUNK).collect())
            .unwrap_or_default()
    }

    /// Never leave the foreground program waiting for a paste terminator.
    pub fn write_paste(&mut self, bytes: &[u8]) {
        self.flush();
        if bytes.len() > CAPACITY - self.pending.len() {
            self.overflow = true;
            return;
        }
        self.write(bytes);
    }
    pub fn write(&mut self, bytes: &[u8]) {
        self.flush();
        let count = bytes.len().min(CAPACITY - self.pending.len());
        self.pending.extend(&bytes[..count]);
        self.overflow |= count != bytes.len();
        self.flush();
    }

    pub fn flush(&mut self) {
        if self.pending.is_empty() && self.overflow_reported {
            self.overflow = false;
            self.overflow_reported = false;
        }
        while !self.pending.is_empty() {
            let bytes = self.pending.as_slices().0;
            let n =
                unsafe { libc::write(self.master.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
            if n > 0 {
                self.pending.drain(..n as usize);
            } else if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            } else {
                break;
            }
        }
    }

    pub fn take_overflow(&mut self) -> bool {
        if self.overflow && !self.overflow_reported {
            self.overflow_reported = true;
            true
        } else {
            false
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        unsafe {
            check(libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &window(rows, cols),
            ))
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = match self.child.as_mut() {
            Some(child) => child.try_wait()?,
            None => None,
        };
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }
}

// select supports PTY devices on Darwin, unlike poll/kqueue.
fn ready(master: RawFd, wake: RawFd) -> io::Result<bool> {
    loop {
        unsafe {
            let mut set: libc::fd_set = std::mem::zeroed();
            libc::FD_ZERO(&mut set);
            libc::FD_SET(master, &mut set);
            libc::FD_SET(wake, &mut set);
            let n = libc::select(
                master.max(wake) + 1,
                &mut set,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if n >= 0 {
                return Ok(!libc::FD_ISSET(wake, &set));
            }
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Release a blocked channel send, and wake a reader waiting on the slave.
        self.output.take();
        self.wake.take();
        let Some(mut child) = self.child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        // The child has not been reaped: its process-group ID cannot be reused.
        unsafe {
            let foreground = libc::tcgetpgrp(self.master.as_raw_fd());
            if foreground > 0 && foreground != child.id() as libc::pid_t {
                libc::kill(-foreground, libc::SIGHUP);
                libc::kill(-foreground, libc::SIGCONT);
            }
            libc::kill(-(child.id() as libc::pid_t), libc::SIGHUP);
            libc::kill(-(child.id() as libc::pid_t), libc::SIGCONT);
        }
        // Transfer ownership only after the thread exists, retaining the child
        // for fallback if thread creation (or the handoff itself) fails.
        let (tx, rx) = mpsc::channel::<Child>();
        let reaper = thread::Builder::new()
            .name(format!("terminal-reaper-{}", self.id))
            .spawn(move || {
                let Ok(mut child) = rx.recv() else {
                    return;
                };
                let deadline = Instant::now() + GRACE;
                loop {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
            });
        if reaper.is_ok() {
            match tx.send(child) {
                Ok(()) => return,
                Err(error) => child = error.0,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
#[path = "pty_tests.rs"]
mod tests;
