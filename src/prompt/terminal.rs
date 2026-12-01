//! The terminal side of the prompt: size, raw mode, mouse reporting, the cursor position and
//! input events, behind a trait so the prompt can be tested with a scripted terminal.

use std::io::{self, Write};
#[cfg(windows)]
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
use crossterm::event;
use crossterm::{
    event::{DisableMouseCapture, Event},
    execute, terminal,
};

/// The terminal side of the prompt: its size, raw mode, the cursor and input events.
pub trait Backend {
    fn size(&self) -> io::Result<(u16, u16)>;
    fn set_raw_mode(&mut self, enabled: bool) -> io::Result<()>;
    /// Turns mouse reporting on or off. While it is on, clicks arrive as events instead of being
    /// handled by the terminal, which would otherwise turn some of them into arrow keys.
    fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()>;
    /// Enables modified key reports or restores the previous keyboard mode.
    fn set_modified_keys(&mut self, enabled: bool) -> io::Result<()>;
    /// The cursor position as (column, row), or `None` if the terminal did not say.
    fn cursor_position(&mut self) -> io::Result<Option<(u16, u16)>>;
    /// Blocks until the next event.
    fn read(&mut self) -> io::Result<Event>;
    /// Whether [`read`](Self::read) would return without waiting.
    fn has_pending(&mut self) -> io::Result<bool>;
}

/// The real terminal.
#[derive(Default)]
pub struct Tty {
    #[cfg(unix)]
    input: Option<unix::Input>,
}

impl Backend for Tty {
    fn size(&self) -> io::Result<(u16, u16)> {
        terminal::size()
    }

    fn set_raw_mode(&mut self, enabled: bool) -> io::Result<()> {
        if enabled {
            terminal::enable_raw_mode()
        } else {
            terminal::disable_raw_mode()
        }
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        let mut stderr = io::stderr();
        if !enabled {
            return execute!(stderr, DisableMouseCapture);
        }

        // Windows consoles report the mouse through the console input mode
        #[cfg(windows)]
        return execute!(stderr, crossterm::event::EnableMouseCapture);

        // Presses and releases in the SGR format, without the motion reports that would flood a
        // slow connection
        #[cfg(not(windows))]
        {
            stderr.write_all(b"\x1b[?1000h\x1b[?1006h")?;
            stderr.flush()
        }
    }

    #[cfg(unix)]
    fn set_modified_keys(&mut self, enabled: bool) -> io::Result<()> {
        if enabled {
            self.input = Some(unix::Input::open()?);
            unix::enable_keys()
        } else {
            let restored = unix::restore_keys();
            self.input = None;
            restored
        }
    }

    #[cfg(windows)]
    fn set_modified_keys(&mut self, _enabled: bool) -> io::Result<()> {
        // The console reports every key with its modifiers
        Ok(())
    }

    #[cfg(unix)]
    fn cursor_position(&mut self) -> io::Result<Option<(u16, u16)>> {
        self.input().cursor_position()
    }

    #[cfg(windows)]
    fn cursor_position(&mut self) -> io::Result<Option<(u16, u16)>> {
        // The console answers directly, no round trip through the terminal
        crossterm::cursor::position().map(Some)
    }

    fn read(&mut self) -> io::Result<Event> {
        #[cfg(unix)]
        return self.input().read();
        #[cfg(windows)]
        event::read()
    }

    fn has_pending(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        return self.input().has_pending();
        #[cfg(windows)]
        event::poll(Duration::ZERO)
    }
}

#[cfg(unix)]
impl Tty {
    const fn input(&mut self) -> &mut unix::Input {
        self.input.as_mut().expect("input is open while prompting")
    }
}

/// Windows consoles only understand escape sequences once virtual terminal processing is turned
/// on for the handle that is written to. The prompt draws on stderr, since stdout carries the
/// result.
#[cfg(windows)]
pub fn enable_ansi_output() {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_ERROR_HANDLE,
    };

    // SAFETY: plain Win32 calls on the process's own stderr handle
    unsafe {
        if let Ok(handle) = GetStdHandle(STD_ERROR_HANDLE) {
            let mut mode = CONSOLE_MODE::default();
            if GetConsoleMode(handle, &raw mut mode).is_ok() {
                let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

/// Puts the terminal back in a usable state. For panic hooks, where the [`Ui`](super::Ui) cannot do it.
pub fn restore_terminal() {
    let mut stderr = io::stderr();
    #[cfg(unix)]
    let _ = unix::restore_keys();
    let _ = execute!(stderr, DisableMouseCapture);
    let _ = terminal::disable_raw_mode();
    let _ = stderr.write_all(b"\x1b[?25h");
    let _ = stderr.flush();
}
