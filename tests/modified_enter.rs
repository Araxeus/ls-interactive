#![cfg(unix)]
#![allow(clippy::multiple_crate_versions)]

use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

// Give lsi a controlling terminal and capture stdout separately, just as the shell
// wrapper does. Keep the slave open so we can inspect terminal output after exit.
struct Session {
    master: File,
    _slave: File,
    child: Child,
    output: Vec<u8>,
}

impl Session {
    fn start() -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty initializes both descriptors on success.
        let status = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        assert_eq!(status, 0);
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ls-interactive"));
        cmd.args(["--no-exec", env!("CARGO_MANIFEST_DIR")])
            .stdin(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .stdout(Stdio::piped());
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut session = Self {
            master,
            _slave: slave,
            child: cmd.spawn().unwrap(),
            output: Vec::new(),
        };
        session.expect(b"\x1b[?4m");
        session
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }

    fn contains(&self, bytes: &[u8]) -> bool {
        self.output.windows(bytes.len()).any(|w| w == bytes)
    }

    fn expect(&mut self, bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.contains(bytes) {
            let mut poll = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            // SAFETY: poll points to one valid descriptor.
            assert!(
                unsafe {
                    libc::poll(
                        &raw mut poll,
                        1,
                        i32::try_from(remaining.as_millis()).unwrap(),
                    )
                } > 0,
                "missing {bytes:?} in {:?}",
                String::from_utf8_lossy(&self.output)
            );
            let mut buf = [0; 2048];
            let n = self.master.read(&mut buf).unwrap();
            self.output.extend_from_slice(&buf[..n]);
        }
    }

    fn selected(&mut self, directory: &str) {
        self.expect(b"\x1b[?25h");
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "selection did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(self.child.wait().unwrap().success());
        let mut selected = String::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut selected)
            .unwrap();
        assert_eq!(
            std::path::Path::new(&selected).file_name().unwrap(),
            directory
        );
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn xterm_selects_with_both_modifiers_and_restores_the_callers_level() {
    for modifier in *b"25" {
        let mut s = Session::start();
        s.send(b"s\x1b[>4;");
        s.send(b"1mrc");
        s.expect(b"\x1b[>4;2m");
        s.send(b"\x1b[27;");
        s.send(&[modifier]);
        s.send(b";13~");
        s.selected("src");
        s.expect(b"\x1b[>4;1m");
    }
}

#[test]
fn kitty_wins_when_it_answers_before_xterm() {
    let mut s = Session::start();
    s.send(b"\x1b[?1u\x1b[>4;0msrc\x1b[13;2u");
    s.selected("src");
    s.expect(b"\x1b[<1u");
    assert!(!s.contains(b"\x1b[>4;2m"));
}

#[test]
fn late_kitty_reply_restores_xterm_then_switches_to_kitty() {
    let mut s = Session::start();
    s.send(b"\x1b[>4;1m");
    s.expect(b"\x1b[>4;2m");
    s.send(b"s\x1b[?1u");
    s.expect(b"\x1b[>4;1m\x1b[>1u");
    s.output.clear(); // Check the cleanup for this second Kitty push.
    s.send(b"\x1b[?1u\x1b[>4;1mrc\x1b[13;2u");
    s.selected("src");
    s.expect(b"\x1b[<1u");
    assert!(!s.contains(b"\x1b[>1u"));
    assert!(!s.contains(b"\x1b[>4;2m"));
}

#[test]
fn silent_terminal_can_browse_and_select_without_a_reply() {
    let mut s = Session::start();
    s.send(b"src\r");
    s.expect(b"main.rs");
    s.send(b"\n"); // Ctrl+J on the parent row selects the current directory
    s.selected("src");
    assert!(!s.contains(b"\x1b[>4;2m"));
}

#[test]
fn terminal_replies_and_pasted_input_do_not_become_keystrokes() {
    let mut s = Session::start();
    s.send(b"\x1b[?1;2c\x1b[200~");
    s.send(&vec![b'x'; 5000]);
    s.send(b"\x03\r\x1b[201~src\x1b\r");
    s.selected("src");
    assert!(!s.contains(b"\x1b[>4;2m"));
}

#[test]
fn termination_signals_restore_the_keyboard_mode() {
    use std::os::unix::process::ExitStatusExt;
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let mut s = Session::start();
        s.send(b"\x1b[>4;0m");
        s.expect(b"\x1b[>4;2m");
        // SAFETY: the signal is sent to this test's live child process.
        assert_eq!(
            unsafe { libc::kill(i32::try_from(s.child.id()).unwrap(), signal) },
            0
        );
        s.expect(b"\x1b[>4;0m");
        assert_eq!(s.child.wait().unwrap().signal(), Some(signal));
    }
}
