use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant},
};

use crossterm::{event::Event, terminal};
use signal_hook::iterator::{backend::SignalDelivery, exfiltrator::SignalOnly};

// The panic hook and the normal exit path share this record. A second cleanup must
// never pop the caller's Kitty flags or overwrite its modifyOtherKeys level.
const OFF: u8 = 0;
const KITTY: u8 = 1;
const XTERM: u8 = 2; // XTERM + the saved level (0..=3)
static MODE: AtomicU8 = AtomicU8::new(OFF);

pub(super) fn enable_keys() -> io::Result<()> {
    enable_kitty()?;
    let mut out = io::stderr().lock();
    // Query Kitty first, then xterm's current modifyOtherKeys level (XTQMODKEYS).
    // Answers arrive in the input stream. A silent terminal never delays the prompt.
    out.write_all(b"\x1b[?u\x1b[?4m")?;
    out.flush()
}

fn enable_kitty() -> io::Result<()> {
    if MODE.load(Ordering::Relaxed) == KITTY {
        return Ok(());
    }
    restore_keys()?;
    let mut out = io::stderr().lock();
    out.write_all(b"\x1b[>1u")?;
    MODE.store(KITTY, Ordering::Relaxed);
    out.flush()
}

fn enable_xterm(previous: u8) -> io::Result<()> {
    restore_keys()?;
    let mut out = io::stderr().lock();
    out.write_all(b"\x1b[>4;2m")?;
    MODE.store(XTERM + previous, Ordering::Relaxed);
    out.flush()
}

pub(super) fn restore_keys() -> io::Result<()> {
    let mut out = io::stderr().lock();
    match MODE.load(Ordering::Relaxed) {
        OFF => return Ok(()),
        KITTY => out.write_all(b"\x1b[<1u")?,
        saved => write!(out, "\x1b[>4;{}m", saved - XTERM)?,
    }
    out.flush()?;
    MODE.store(OFF, Ordering::Relaxed);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Message {
    Event(Event),
    Kitty,
    Xterm(u8),
    Cursor(u16, u16),
}

/// Decode a single, possibly incomplete input sequence. Protocol replies share the
/// same stream as ordinary keys, mouse reports and the cursor position reply.
fn decode(bytes: &[u8]) -> io::Result<Option<Message>> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    if let Some(params) = bytes.strip_prefix(b"\x1b[") {
        let last = params.last().copied().unwrap_or(0);
        if matches!(params.first(), Some(b'?' | b'>')) {
            if !(0x40..=0x7e).contains(&last) {
                return Ok(None);
            }
            if let Some(flags) = params.strip_prefix(b"?").and_then(|p| p.strip_suffix(b"u")) {
                if !flags.is_empty() && flags.iter().all(u8::is_ascii_digit) {
                    return Ok(Some(Message::Kitty));
                }
            }
            if let [b'>', b'4', b';', level @ b'0'..=b'3', b'm'] = params {
                return Ok(Some(Message::Xterm(level - b'0')));
            }
            return Err(invalid());
        }
        if let Some(report) = params.strip_suffix(b"R") {
            let pair = std::str::from_utf8(report)
                .ok()
                .and_then(|s| s.split_once(';'));
            if let Some((row, col)) = pair {
                let zero_based = |s: &str| s.parse::<u16>().ok()?.checked_sub(1);
                return Ok(Some(Message::Cursor(
                    zero_based(col).ok_or_else(invalid)?,
                    zero_based(row).ok_or_else(invalid)?,
                )));
            }
        }
        if let Some(key) = params
            .strip_prefix(b"27;")
            .and_then(|p| p.strip_suffix(b"~"))
        {
            let (modifier, code) = std::str::from_utf8(key)
                .ok()
                .and_then(|s| s.split_once(';'))
                .ok_or_else(invalid)?;
            let modifier: u8 = modifier.parse().map_err(|_| invalid())?;
            let code: u32 = code.parse().map_err(|_| invalid())?;
            if modifier == 0 || char::from_u32(code).is_none() {
                return Err(invalid());
            }
            return decode(format!("\x1b[{code};{modifier}u").as_bytes());
        }
    }
    terminput::Event::parse_from(bytes)?
        .map(|event| {
            terminput_crossterm::to_crossterm(event)
                .map(Message::Event)
                .map_err(|_| invalid())
        })
        .transpose()
}

pub(super) struct Input {
    tty: File,
    signals: SignalDelivery<UnixStream, SignalOnly>,
    pending: VecDeque<Event>,
    sequence: Vec<u8>,
    pasting: bool,
    escape_deadline: Option<Instant>,
    probing: bool,
    cursor: Option<(u16, u16)>,
}

impl Input {
    pub(super) fn open() -> io::Result<Self> {
        let tty = File::open("/dev/tty")
            .or_else(|_| io::stdin().as_fd().try_clone_to_owned().map(File::from))?;
        let (read, write) = UnixStream::pair()?;
        let signals = SignalDelivery::with_pipe(
            read,
            write,
            SignalOnly,
            [libc::SIGWINCH, libc::SIGTERM, libc::SIGINT, libc::SIGHUP],
        )?;
        Ok(Self {
            tty,
            signals,
            pending: VecDeque::new(),
            sequence: Vec::new(),
            pasting: false,
            escape_deadline: None,
            probing: true,
            cursor: None,
        })
    }

    fn receive(&mut self, bytes: &[u8]) -> io::Result<()> {
        for &byte in bytes {
            // The selector ignores bracketed pastes. Keep only a possible end marker,
            // so a long paste cannot turn embedded newlines into Enter presses.
            if self.pasting {
                if byte == 0x1b {
                    self.sequence.clear();
                }
                self.sequence.push(byte);
                if self.sequence == b"\x1b[201~" {
                    self.pasting = false;
                }
                if !self.pasting || !b"\x1b[201~".starts_with(&self.sequence) {
                    self.sequence.clear();
                }
                continue;
            }
            self.sequence.push(byte);
            self.escape_deadline = None;
            if self.sequence == b"\x1b[200~" {
                self.sequence.clear();
                self.pasting = true;
                continue;
            }
            if self.sequence == b"\x1b" {
                // ESC can also start an Alt key or a sequence split across SSH reads.
                self.escape_deadline = Some(Instant::now() + Duration::from_millis(50));
                continue;
            }
            match decode(&self.sequence) {
                Ok(None) if self.sequence.len() < 4096 => continue,
                Ok(Some(Message::Event(event))) => self.pending.push_back(event),
                Ok(Some(Message::Cursor(col, row))) => self.cursor = Some((col, row)),
                Ok(Some(Message::Kitty)) => {
                    self.probing = false;
                    enable_kitty()?;
                }
                Ok(Some(Message::Xterm(previous))) if self.probing => {
                    self.probing = false;
                    enable_xterm(previous)?;
                }
                _ => {}
            }
            self.sequence.clear();
        }
        Ok(())
    }

    fn pump(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        let until = deadline.into_iter().chain(self.escape_deadline).min();
        let timeout = until.map_or(-1, |t| {
            let left = t.saturating_duration_since(Instant::now());
            i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
        });
        let poll_in = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [
            poll_in(self.tty.as_raw_fd()),
            poll_in(self.signals.get_read().as_raw_fd()),
        ];
        // SAFETY: both descriptors are live and fds has exactly two entries.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(err)
            };
        }
        if fds[1].revents != 0 {
            for signal in self.signals.pending() {
                if signal == libc::SIGWINCH {
                    let (cols, rows) = terminal::size()?;
                    self.pending.push_back(Event::Resize(cols, rows));
                } else {
                    super::restore_terminal();
                    signal_hook::low_level::emulate_default_handler(signal)?;
                }
            }
        }
        if fds[0].revents != 0 {
            let mut buf = [0; 1024];
            let n = self.tty.read(&mut buf)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.receive(&buf[..n])?;
        } else if self.escape_deadline.is_some_and(|t| Instant::now() >= t) {
            self.escape_deadline = None;
            self.sequence.clear();
            self.pending
                .push_back(Event::Key(crossterm::event::KeyCode::Esc.into()));
        }
        Ok(())
    }

    pub(super) fn read(&mut self) -> io::Result<Event> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            self.pump(None)?;
        }
    }

    pub(super) fn has_pending(&mut self) -> io::Result<bool> {
        if self.pending.is_empty() {
            self.pump(Some(Instant::now()))?;
        }
        Ok(!self.pending.is_empty())
    }

    pub(super) fn cursor_position(&mut self) -> io::Result<Option<(u16, u16)>> {
        self.cursor = None;
        io::stderr().write_all(b"\x1b[6n")?;
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.cursor.is_none() && Instant::now() < deadline {
            self.pump(Some(deadline))?;
        }
        Ok(self.cursor.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn both_wire_formats_report_the_original_key_and_modifiers() {
        use KeyCode::{BackTab, Char, Enter};
        for (tilde, csi_u, code, modifiers) in [
            ("27;5;13~", "13;5u", Enter, KeyModifiers::CONTROL),
            ("27;2;13~", "13;2u", Enter, KeyModifiers::SHIFT),
            ("27;2;9~", "9;2u", BackTab, KeyModifiers::SHIFT),
            ("27;5;46~", "46;5u", Char('.'), KeyModifiers::CONTROL),
        ] {
            for report in [tilde, csi_u] {
                assert_eq!(
                    decode(format!("\x1b[{report}").as_bytes()).unwrap(),
                    Some(Message::Event(Event::Key(KeyEvent::new(code, modifiers))))
                );
            }
        }
    }

    #[test]
    fn incomplete_and_invalid_reports_are_not_keys() {
        assert_eq!(decode(b"\x1b[27;2;13").unwrap(), None);
        assert_eq!(decode(b"\x1b[>4;").unwrap(), None);
        assert!(decode(b"\x1b[27;2;13;1~").is_err());
        assert!(decode(b"\x1b[27;0;13~").is_err());
        assert!(decode(b"\x1b[27;2;1114112~").is_err());
        assert!(decode(b"\x1b[>4;9m").is_err());
        assert!(decode(b"\x1b[0;1R").is_err());
        assert_eq!(decode(b"\x1b[5;2R").unwrap(), Some(Message::Cursor(1, 4)));
    }
}
