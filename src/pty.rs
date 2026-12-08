//! A shell on a pseudoterminal of its own, for the floating terminal.
//!
//! The shell leads a new session, so everything started from it can be found
//! again by its session ID and ended with it: closing leaves nothing behind
//! but what moved to a session of its own on purpose (a daemon).

#[cfg(unix)]
pub(crate) use unix::Pty;
#[cfg(not(unix))]
pub(crate) use unsupported::Pty;

#[cfg(unix)]
mod unix {
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::{
            fd::{BorrowedFd, OwnedFd},
            unix::process::CommandExt,
        },
        process::{Child, Command, Stdio},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use rustix::{
        fs::{Mode, OFlags},
        io::FdFlags,
        process::{Pid, Signal},
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        termios::{LocalModes, Winsize, tcgetattr, tcgetpgrp, tcsetwinsize},
    };

    /// Output read ahead of the screen, in chunks. When it is full the
    /// reader waits, and so does a program that floods the terminal.
    const CHUNKS: usize = 32;
    /// How long processes get to end on SIGHUP before SIGKILL, and how long
    /// closing waits for them in all.
    const GRACE: Duration = Duration::from_millis(500);
    const GIVE_UP: Duration = Duration::from_millis(1500);

    pub(crate) struct Pty {
        master: OwnedFd,
        child: Child,
        session: Pid,
        output: mpsc::Receiver<Vec<u8>>,
        input: mpsc::Sender<Vec<u8>>,
        ended: bool,
    }

    /// A process of the shell's session.
    struct Member {
        pid: Pid,
        group: Pid,
        name: String,
    }

    impl Pty {
        pub(crate) fn spawn(mut command: Command, rows: u16, cols: u16) -> io::Result<Self> {
            let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
            // Held only here: the shell is hung up when lazygtd is gone.
            rustix::io::fcntl_setfd(&master, FdFlags::CLOEXEC)?;
            grantpt(&master)?;
            unlockpt(&master)?;
            let name = ptsname(&master, Vec::new())?;
            let slave = rustix::fs::open(
                name.as_c_str(),
                OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            // macOS takes a size only once the other side is open.
            tcsetwinsize(&master, size(rows, cols))?;
            command
                .stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave));
            // SAFETY: only system calls, which are safe between fork and
            // exec, on standard input, which is open by then.
            unsafe {
                command.pre_exec(|| {
                    rustix::process::setsid()?;
                    rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
                    Ok(())
                });
            }
            let mut reader = File::from(master.try_clone()?);
            let mut writer = File::from(master.try_clone()?);
            let child = command.spawn()?;
            let session = Pid::from_child(&child);
            let (sender, output) = mpsc::sync_channel(CHUNKS);
            thread::spawn(move || {
                let mut buffer = [0; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Ok(0) | Err(_) => break,
                        Ok(n) if sender.send(buffer[..n].to_vec()).is_err() => break,
                        Ok(_) => {}
                    }
                }
            });
            // Writing can block on a program that does not read its input.
            let (input, receiver) = mpsc::channel::<Vec<u8>>();
            thread::spawn(move || {
                for bytes in receiver {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                }
            });
            Ok(Pty {
                master,
                child,
                session,
                output,
                input,
                ended: false,
            })
        }

        /// The next output waiting, if any.
        pub(crate) fn read(&self) -> Option<Vec<u8>> {
            self.output.try_recv().ok()
        }

        pub(crate) fn write(&self, bytes: Vec<u8>) {
            let _ = self.input.send(bytes);
        }

        pub(crate) fn resize(&self, rows: u16, cols: u16) {
            let _ = tcsetwinsize(&self.master, size(rows, cols));
        }

        /// Whether the shell itself reads keys one by one: no command runs
        /// in front of it, and its line editor has taken over from the
        /// terminal's line mode, where a newline would hand a line over.
        pub(crate) fn editing_line(&self) -> bool {
            tcgetpgrp(&self.master).is_ok_and(|group| group == self.session)
                && tcgetattr(&self.master)
                    .is_ok_and(|t| !t.local_modes.contains(LocalModes::ICANON))
        }

        /// Whether the shell has exited.
        pub(crate) fn exited(&mut self) -> bool {
            !matches!(self.child.try_wait(), Ok(None))
        }

        /// The names of what runs in the terminal besides the shell.
        pub(crate) fn jobs(&self) -> Vec<String> {
            match self.members() {
                Ok(members) => members
                    .into_iter()
                    .filter(|m| m.pid != self.session)
                    .map(|m| m.name)
                    .collect(),
                // Without a list, at least what runs in front is known.
                Err(_) => match tcgetpgrp(&self.master) {
                    Ok(group) if group != self.session => vec!["コマンド".into()],
                    _ => Vec::new(),
                },
            }
        }

        /// The living processes of the shell's session, in the background
        /// and under nohup too. `ps -t` would lose them once the shell is
        /// gone, as they then have no terminal.
        fn members(&self) -> io::Result<Vec<Member>> {
            let out = Command::new("ps")
                .args(["-A", "-o", "pid=,pgid=,stat=,comm="])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()?;
            if !out.status.success() {
                return Err(io::Error::other("ps failed"));
            }
            let pid = |s: Option<&str>| Pid::from_raw(s?.parse().ok()?);
            Ok(String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| {
                    let mut fields = line.split_whitespace();
                    let (pid, group) = (pid(fields.next())?, pid(fields.next())?);
                    let zombie = fields.next()?.starts_with('Z');
                    let path = fields.collect::<Vec<_>>().join(" ");
                    let name = path.rsplit('/').next().unwrap_or_default().to_owned();
                    let ours = rustix::process::getsid(Some(pid)).ok()? == self.session;
                    (ours && !zombie).then_some(Member { pid, group, name })
                })
                .collect())
        }

        /// Ends the shell and everything in its session: SIGHUP first, as
        /// when a terminal window closes, then SIGKILL. Returns the names of
        /// what is still there (a root process, say).
        pub(crate) fn end(&mut self) -> Vec<String> {
            if std::mem::replace(&mut self.ended, true) {
                return Vec::new();
            }
            let start = Instant::now();
            let mut hung_up = Vec::new();
            let left = loop {
                // Keep the output moving: a process may wait to write it.
                while self.output.try_recv().is_ok() {}
                let late = start.elapsed() > GIVE_UP;
                let groups: Vec<Pid> = match self.members() {
                    Ok(members) if members.is_empty() => break Vec::new(),
                    Ok(members) if late => break members.into_iter().map(|m| m.name).collect(),
                    Ok(members) => members.into_iter().map(|m| m.group).collect(),
                    Err(_) if self.exited() => break Vec::new(),
                    Err(_) if late => break vec!["シェル".into()],
                    Err(_) => {
                        let front = tcgetpgrp(&self.master).ok();
                        front.into_iter().chain([self.session]).collect()
                    }
                };
                for group in groups {
                    if start.elapsed() > GRACE {
                        let _ = rustix::process::kill_process_group(group, Signal::KILL);
                    } else if !hung_up.contains(&group) {
                        let _ = rustix::process::kill_process_group(group, Signal::HUP);
                        // A stopped job gets the signal once it continues.
                        let _ = rustix::process::kill_process_group(group, Signal::CONT);
                        hung_up.push(group);
                    }
                }
                thread::sleep(Duration::from_millis(10));
            };
            // Reaped if it is gone; waiting for one that is not would hang.
            let _ = self.child.try_wait();
            left
        }
    }

    impl Drop for Pty {
        /// Also runs while a panic unwinds.
        fn drop(&mut self) {
            self.end();
        }
    }

    fn size(rows: u16, cols: u16) -> Winsize {
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

/// Windows has no such terminals; opening one says so.
#[cfg(not(unix))]
mod unsupported {
    use std::{io, process::Command};

    pub(crate) enum Pty {}

    impl Pty {
        pub(crate) fn spawn(_: Command, _: u16, _: u16) -> io::Result<Self> {
            Err(io::Error::other("この OS では使えません"))
        }
        pub(crate) fn read(&self) -> Option<Vec<u8>> {
            match *self {}
        }
        pub(crate) fn write(&self, _: Vec<u8>) {
            match *self {}
        }
        pub(crate) fn resize(&self, _: u16, _: u16) {
            match *self {}
        }
        pub(crate) fn editing_line(&self) -> bool {
            match *self {}
        }
        pub(crate) fn exited(&mut self) -> bool {
            match *self {}
        }
        pub(crate) fn jobs(&self) -> Vec<String> {
            match *self {}
        }
        pub(crate) fn end(&mut self) -> Vec<String> {
            match *self {}
        }
    }
}
