use std::ffi::{c_char, c_void};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::slice;
use std::thread;

use anyhow::{Context, Result};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{Bounds, KeyDownEvent, Keystroke, Modifiers, Pixels, Rgba, px};
use libc::{TIOCSWINSZ, ioctl, winsize};

use super::settings::Settings;
use super::{libghostty, libghostty_check};

const INITIAL_COLUMNS: u16 = 80;
const INITIAL_ROWS: u16 = 24;
const READ_BUFFER_SIZE: usize = 4096;

pub(crate) struct Pty {
    pub(crate) terminal: libghostty::GhosttyTerminal,
    key_encoder: libghostty::GhosttyKeyEncoder,
    key_event: libghostty::GhosttyKeyEvent,
    mouse_encoder: libghostty::GhosttyMouseEncoder,
    mouse_event: libghostty::GhosttyMouseEvent,
    master: File,
    child: Child,
    columns: u16,
    rows: u16,
    cell_width: u32,
    cell_height: u32,
}

impl Pty {
    /// Create the terminal, spawn the shell, and start reading its output.
    ///
    /// Returns the [`Pty`] along with a channel of raw shell output.
    /// The channel closes when the shell exits.
    pub(crate) fn new(settings: &Settings) -> Result<(Self, UnboundedReceiver<Vec<u8>>)> {
        let options = libghostty::GhosttyTerminalOptions {
            cols: INITIAL_COLUMNS,
            rows: INITIAL_ROWS,
            // No need for scrollback if we're using tmux.
            max_scrollback: 0,
        };
        let mut terminal: libghostty::GhosttyTerminal = null_mut();
        libghostty_check!(
            libghostty::ghostty_terminal_new(null(), &mut terminal, options),
            "ghostty_terminal_new"
        );

        // Apply the colors from the settings.
        // Start from Ghostty's built-in 256-color palette,
        // then overlay the configured colors so any unset high indices keep sensible defaults.
        let mut palette = [libghostty::GhosttyColorRgb { r: 0, g: 0, b: 0 }; 256];
        libghostty_check!(
            libghostty::ghostty_terminal_get(
                terminal,
                libghostty::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_COLOR_PALETTE_DEFAULT,
                palette.as_mut_ptr().cast(),
            ),
            "ghostty_terminal_get(COLOR_PALETTE_DEFAULT)"
        );
        for (slot, color) in palette.iter_mut().zip(&settings.colors) {
            *slot = ghostty_rgb(*color);
        }
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                palette.as_ptr().cast::<c_void>()
            ),
            "ghostty_terminal_set(COLOR_PALETTE)"
        );
        let background = ghostty_rgb(settings.colors[0]);
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                (&background as *const libghostty::GhosttyColorRgb).cast()
            ),
            "ghostty_terminal_set(COLOR_BACKGROUND)"
        );
        let foreground = ghostty_rgb(settings.colors[7]);
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                (&foreground as *const libghostty::GhosttyColorRgb).cast()
            ),
            "ghostty_terminal_set(COLOR_FOREGROUND)"
        );

        let mut key_encoder: libghostty::GhosttyKeyEncoder = null_mut();
        libghostty_check!(
            libghostty::ghostty_key_encoder_new(null(), &mut key_encoder),
            "ghostty_key_encoder_new"
        );

        let mut key_event: libghostty::GhosttyKeyEvent = null_mut();
        libghostty_check!(
            libghostty::ghostty_key_event_new(null(), &mut key_event),
            "ghostty_key_event_new"
        );

        let mut mouse_encoder: libghostty::GhosttyMouseEncoder = null_mut();
        libghostty_check!(
            libghostty::ghostty_mouse_encoder_new(null(), &mut mouse_encoder),
            "ghostty_mouse_encoder_new"
        );

        let mut mouse_event: libghostty::GhosttyMouseEvent = null_mut();
        libghostty_check!(
            libghostty::ghostty_mouse_event_new(null(), &mut mouse_event),
            "ghostty_mouse_event_new"
        );

        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_BELL,
                bell as *const c_void,
            ),
            "ghostty_terminal_set(BELL)"
        );

        let (master, child) = spawn_shell(settings)?;
        let (output_tx, output_rx) = unbounded();
        let reader = master.try_clone().context("Error duplicating PTY fd")?;
        thread::spawn(move || read_pty_loop(reader, output_tx));

        Ok((
            Self {
                terminal,
                key_encoder,
                key_event,
                mouse_encoder,
                mouse_event,
                master,
                child,
                columns: INITIAL_COLUMNS,
                rows: INITIAL_ROWS,
                cell_width: 0,
                cell_height: 0,
            },
            output_rx,
        ))
    }

    /// Feed raw shell output into the terminal state machine.
    pub(crate) fn process_output(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            unsafe {
                libghostty::ghostty_terminal_vt_write(self.terminal, bytes.as_ptr(), bytes.len());
            }
        }
    }

    pub(crate) fn columns(&self) -> u16 {
        self.columns
    }

    pub(crate) fn rows(&self) -> u16 {
        self.rows
    }

    pub(crate) fn resize_to_bounds(
        &mut self,
        bounds: Bounds<Pixels>,
        cell_width: Pixels,
        cell_height: Pixels,
    ) -> Result<()> {
        let columns = (bounds.size.width / cell_width)
            .floor()
            .clamp(1.0, f32::from(u16::MAX)) as u16;
        let rows = (bounds.size.height / cell_height)
            .floor()
            .clamp(1.0, f32::from(u16::MAX)) as u16;
        let cell_width = (cell_width / px(1.0)).ceil().max(1.0) as u32;
        let cell_height = (cell_height / px(1.0)).ceil().max(1.0) as u32;

        self.resize(columns, rows, cell_width, cell_height)
    }

    pub(crate) fn key_down(&mut self, event: &KeyDownEvent) -> Result<()> {
        let action = if event.is_held {
            libghostty::GhosttyKeyAction_GHOSTTY_KEY_ACTION_REPEAT
        } else {
            libghostty::GhosttyKeyAction_GHOSTTY_KEY_ACTION_PRESS
        };
        self.encode_key(&event.keystroke, action)
    }

    fn resize(&mut self, columns: u16, rows: u16, cell_width: u32, cell_height: u32) -> Result<()> {
        if self.columns == columns
            && self.rows == rows
            && self.cell_width == cell_width
            && self.cell_height == cell_height
        {
            return Ok(());
        }

        libghostty_check!(
            libghostty::ghostty_terminal_resize(
                self.terminal,
                columns.max(1),
                rows.max(1),
                cell_width.max(1),
                cell_height.max(1),
            ),
            "ghostty_terminal_resize"
        );

        let winsize = winsize {
            ws_row: rows.max(1),
            ws_col: columns.max(1),
            ws_xpixel: saturating_u16(u32::from(columns) * cell_width),
            ws_ypixel: saturating_u16(u32::from(rows) * cell_height),
        };
        let result = unsafe { ioctl(self.master.as_raw_fd(), TIOCSWINSZ, &winsize) };
        if result < 0 {
            return Err(Error::last_os_error()).context("Error resizing PTY");
        }

        self.columns = columns;
        self.rows = rows;
        self.cell_width = cell_width;
        self.cell_height = cell_height;

        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.master.write_all(bytes).context("Error writing to PTY")
    }

    fn encode_key(
        &mut self,
        keystroke: &Keystroke,
        action: libghostty::GhosttyKeyAction,
    ) -> Result<()> {
        let utf8 = printable_key_text(keystroke);
        let Some((key, unshifted_codepoint)) = key_to_ghostty(&keystroke.key) else {
            if let Some(text) = utf8 {
                self.write(text.as_bytes())?;
            }
            return Ok(());
        };

        unsafe {
            // Sync terminal modes (cursor key application mode, Kitty flags, etc.).
            libghostty::ghostty_key_encoder_setopt_from_terminal(self.key_encoder, self.terminal);

            // setopt_from_terminal resets macos_option_as_alt, so set it after.
            #[cfg(target_os = "macos")]
            {
                let option = libghostty::GhosttyOptionAsAlt_GHOSTTY_OPTION_AS_ALT_TRUE;
                libghostty::ghostty_key_encoder_setopt(
                    self.key_encoder,
                    libghostty::GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                    (&option as *const libghostty::GhosttyOptionAsAlt).cast(),
                );
            }

            libghostty::ghostty_key_event_set_key(self.key_event, key);
            libghostty::ghostty_key_event_set_action(self.key_event, action);
            libghostty::ghostty_key_event_set_mods(
                self.key_event,
                ghostty_mods(keystroke.modifiers),
            );
            libghostty::ghostty_key_event_set_unshifted_codepoint(
                self.key_event,
                unshifted_codepoint,
            );
            libghostty::ghostty_key_event_set_composing(self.key_event, false);

            // Shift is consumed when the platform already applied it to the text
            // (it turns 'a' into 'A').
            let consumed_mods = if utf8.is_some() && keystroke.modifiers.shift {
                libghostty::GHOSTTY_MODS_SHIFT as libghostty::GhosttyMods
            } else {
                0
            };
            libghostty::ghostty_key_event_set_consumed_mods(self.key_event, consumed_mods);
            match utf8 {
                Some(text) => libghostty::ghostty_key_event_set_utf8(
                    self.key_event,
                    text.as_ptr().cast(),
                    text.len(),
                ),
                None => libghostty::ghostty_key_event_set_utf8(self.key_event, null(), 0),
            }
        }

        if !self.encode_key_event()?
            && let Some(text) = utf8
        {
            self.write(text.as_bytes())?;
        }

        Ok(())
    }

    /// Encode the prepared key event and write the result to the PTY.
    /// Returns whether the encoder produced any bytes.
    fn encode_key_event(&mut self) -> Result<bool> {
        let mut buffer = [0 as c_char; 128];
        let mut written = 0;
        let result = unsafe {
            libghostty::ghostty_key_encoder_encode(
                self.key_encoder,
                self.key_event,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut written,
            )
        };

        if result == libghostty::GhosttyResult_GHOSTTY_OUT_OF_SPACE {
            let mut buffer = vec![0 as c_char; written];
            libghostty_check!(
                libghostty::ghostty_key_encoder_encode(
                    self.key_encoder,
                    self.key_event,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut written,
                ),
                "ghostty_key_encoder_encode"
            );
            let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), written) };
            self.write(bytes)?;
            return Ok(written > 0);
        }

        if result != libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            anyhow::bail!("ghostty_key_encoder_encode failed: {result}");
        }
        if written > 0 {
            let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), written) };
            self.write(bytes)?;
        }
        Ok(written > 0)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Killing the shell unblocks the reader thread, whose read then fails.
        let _ = self.child.kill();
        let _ = self.child.wait();

        unsafe {
            libghostty::ghostty_key_event_free(self.key_event);
            libghostty::ghostty_key_encoder_free(self.key_encoder);
            libghostty::ghostty_mouse_event_free(self.mouse_event);
            libghostty::ghostty_mouse_encoder_free(self.mouse_encoder);
            libghostty::ghostty_terminal_free(self.terminal);
        }
    }
}

/// Open a PTY and spawn the configured shell attached to it.
fn spawn_shell(settings: &Settings) -> Result<(File, Child)> {
    let mut master = -1;
    let mut slave = -1;
    let mut winsize = winsize {
        ws_row: INITIAL_ROWS,
        ws_col: INITIAL_COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            null_mut(),
            null_mut(),
            &mut winsize,
        )
    } < 0
    {
        return Err(Error::last_os_error()).context("Error opening PTY");
    }
    // SAFETY: openpty succeeded, so both descriptors are valid and unowned.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

    // Keep the master side out of the child.
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(Error::last_os_error()).context("Error configuring PTY fd");
    }

    let mut command = Command::new(&settings.shell);
    command
        .current_dir(&settings.home)
        .env("TERM", "xterm-256color");
    let slave_fd = slave.as_raw_fd();
    // SAFETY: login_tty (setsid, ioctl, dup2, close) is async-signal-safe,
    // as required for code running between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::login_tty(slave_fd) < 0 {
                Err(Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let child = command.spawn().context("Error spawning shell")?;

    Ok((File::from(master), child))
}

/// Read shell output until the shell exits, forwarding it to the UI.
/// Returning drops the sender, which closes the channel to signal the exit.
fn read_pty_loop(mut master: File, output: UnboundedSender<Vec<u8>>) {
    let mut buffer = [0; READ_BUFFER_SIZE];
    loop {
        match master.read(&mut buffer) {
            Ok(0) => return,
            Ok(count) => {
                if output.unbounded_send(buffer[..count].to_vec()).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            // The master reports EIO once the child exits; treat any error as EOF.
            Err(_) => return,
        }
    }
}

/// Ring the system bell.
unsafe extern "C" fn bell(_terminal: libghostty::GhosttyTerminal, _userdata: *mut c_void) {
    #[cfg(target_os = "linux")]
    {
        // Cache the context so repeated bells reuse one connection.
        use std::sync::OnceLock;
        static CONTEXT: OnceLock<*mut c_void> = OnceLock::new();
        let context = *CONTEXT.get_or_init(|| {
            let mut context: *mut c_void = null_mut();
            if unsafe { ca_context_create(&mut context) } != 0 {
                context = null_mut();
            }
            context
        });
        if !context.is_null() {
            unsafe {
                ca_context_play(
                    context,
                    0,
                    c"event.id".as_ptr(),
                    c"bell".as_ptr(),
                    null::<c_char>(),
                );
            }
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        NSBeep();
    }
}

#[cfg(target_os = "linux")]
#[link(name = "canberra")]
unsafe extern "C" {
    fn ca_context_create(context: *mut *mut c_void) -> i32;
    fn ca_context_play(context: *mut c_void, id: u32, ...) -> i32;
}

#[cfg(target_os = "macos")]
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    fn NSBeep();
}

fn saturating_u16(value: u32) -> u16 {
    value.min(u32::from(u16::MAX)) as u16
}

fn ghostty_rgb(color: Rgba) -> libghostty::GhosttyColorRgb {
    libghostty::GhosttyColorRgb {
        r: (color.r * 255.0).round() as u8,
        g: (color.g * 255.0).round() as u8,
        b: (color.b * 255.0).round() as u8,
    }
}

fn ghostty_mods(modifiers: Modifiers) -> libghostty::GhosttyMods {
    let mut mods = 0;
    if modifiers.shift {
        mods |= libghostty::GHOSTTY_MODS_SHIFT as libghostty::GhosttyMods;
    }
    if modifiers.control {
        mods |= libghostty::GHOSTTY_MODS_CTRL as libghostty::GhosttyMods;
    }
    if modifiers.alt {
        mods |= libghostty::GHOSTTY_MODS_ALT as libghostty::GhosttyMods;
    }
    if modifiers.platform {
        mods |= libghostty::GHOSTTY_MODS_SUPER as libghostty::GhosttyMods;
    }
    mods
}

fn printable_key_text(keystroke: &Keystroke) -> Option<&str> {
    let text = keystroke.key_char.as_deref()?;
    text.chars()
        .all(|character| !character.is_control() && !('\u{f700}'..='\u{f8ff}').contains(&character))
        .then_some(text)
}

/// Map a gpui key name to its Ghostty key code and unshifted codepoint
/// (the character the key produces with no modifiers, or 0 for special keys).
fn key_to_ghostty(key: &str) -> Option<(libghostty::GhosttyKey, u32)> {
    if key.len() == 1 {
        let byte = key.as_bytes()[0].to_ascii_lowercase();
        if byte.is_ascii_lowercase() {
            return Some((
                libghostty::GhosttyKey_GHOSTTY_KEY_A + u32::from(byte - b'a'),
                u32::from(byte),
            ));
        }
        if byte.is_ascii_digit() {
            return Some((
                libghostty::GhosttyKey_GHOSTTY_KEY_DIGIT_0 + u32::from(byte - b'0'),
                u32::from(byte),
            ));
        }
    }

    if let Some(number) = key
        .strip_prefix('f')
        .and_then(|number| number.parse::<u32>().ok())
        && (1..=25).contains(&number)
    {
        return Some((libghostty::GhosttyKey_GHOSTTY_KEY_F1 + number - 1, 0));
    }

    let (key, codepoint) = match key {
        "space" | " " => (libghostty::GhosttyKey_GHOSTTY_KEY_SPACE, b' '),
        "enter" | "return" => (libghostty::GhosttyKey_GHOSTTY_KEY_ENTER, 0),
        "tab" => (libghostty::GhosttyKey_GHOSTTY_KEY_TAB, 0),
        "backspace" => (libghostty::GhosttyKey_GHOSTTY_KEY_BACKSPACE, 0),
        "delete" | "del" => (libghostty::GhosttyKey_GHOSTTY_KEY_DELETE, 0),
        "escape" | "esc" => (libghostty::GhosttyKey_GHOSTTY_KEY_ESCAPE, 0),
        "up" | "arrowup" => (libghostty::GhosttyKey_GHOSTTY_KEY_ARROW_UP, 0),
        "down" | "arrowdown" => (libghostty::GhosttyKey_GHOSTTY_KEY_ARROW_DOWN, 0),
        "left" | "arrowleft" => (libghostty::GhosttyKey_GHOSTTY_KEY_ARROW_LEFT, 0),
        "right" | "arrowright" => (libghostty::GhosttyKey_GHOSTTY_KEY_ARROW_RIGHT, 0),
        "home" => (libghostty::GhosttyKey_GHOSTTY_KEY_HOME, 0),
        "end" => (libghostty::GhosttyKey_GHOSTTY_KEY_END, 0),
        "pageup" | "page-up" => (libghostty::GhosttyKey_GHOSTTY_KEY_PAGE_UP, 0),
        "pagedown" | "page-down" => (libghostty::GhosttyKey_GHOSTTY_KEY_PAGE_DOWN, 0),
        "insert" | "ins" => (libghostty::GhosttyKey_GHOSTTY_KEY_INSERT, 0),
        "-" | "_" => (libghostty::GhosttyKey_GHOSTTY_KEY_MINUS, b'-'),
        "=" | "+" => (libghostty::GhosttyKey_GHOSTTY_KEY_EQUAL, b'='),
        "[" | "{" => (libghostty::GhosttyKey_GHOSTTY_KEY_BRACKET_LEFT, b'['),
        "]" | "}" => (libghostty::GhosttyKey_GHOSTTY_KEY_BRACKET_RIGHT, b']'),
        "\\" | "|" => (libghostty::GhosttyKey_GHOSTTY_KEY_BACKSLASH, b'\\'),
        ";" | ":" => (libghostty::GhosttyKey_GHOSTTY_KEY_SEMICOLON, b';'),
        "'" | "\"" => (libghostty::GhosttyKey_GHOSTTY_KEY_QUOTE, b'\''),
        "," | "<" => (libghostty::GhosttyKey_GHOSTTY_KEY_COMMA, b','),
        "." | ">" => (libghostty::GhosttyKey_GHOSTTY_KEY_PERIOD, b'.'),
        "/" | "?" => (libghostty::GhosttyKey_GHOSTTY_KEY_SLASH, b'/'),
        "`" | "~" => (libghostty::GhosttyKey_GHOSTTY_KEY_BACKQUOTE, b'`'),
        _ => return None,
    };
    Some((key, u32::from(codepoint)))
}
