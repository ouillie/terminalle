use std::ffi::{c_char, c_void};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::slice;
use std::sync::OnceLock;
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{Bounds, KeyDownEvent, Keystroke, Modifiers, Pixels, Point, Rgba, px};
use libc::{TIOCSWINSZ, ioctl, winsize};

use super::gui::grid_origin;
use super::settings::Settings;
use super::{libghostty, libghostty_check, libghostty_sized};

const INITIAL_COLUMNS: u16 = 80;
const INITIAL_ROWS: u16 = 24;
const READ_BUFFER_SIZE: usize = 4096;
/// Bracketed paste mode (DEC private mode 2004).
const BRACKETED_PASTE_MODE: libghostty::GhosttyMode = 2004;
/// Extra room for the bracketed paste prefix and suffix.
const PASTE_WRAPPER_SIZE: usize = 12;

pub(crate) struct Pty {
    pub(crate) terminal: libghostty::GhosttyTerminal,
    key_encoder: libghostty::GhosttyKeyEncoder,
    key_event: libghostty::GhosttyKeyEvent,
    mouse_encoder: libghostty::GhosttyMouseEncoder,
    mouse_event: libghostty::GhosttyMouseEvent,
    selection_gesture: libghostty::GhosttySelectionGesture,
    selection_press_event: libghostty::GhosttySelectionGestureEvent,
    selection_drag_event: libghostty::GhosttySelectionGestureEvent,
    selection_release_event: libghostty::GhosttySelectionGestureEvent,
    /// Position of a press in the padding outside the cell grid,
    /// deferred so that a following drag starts at the nearest cell.
    pending_press: Option<Point<Pixels>>,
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

        let mut selection_gesture: libghostty::GhosttySelectionGesture = null_mut();
        libghostty_check!(
            libghostty::ghostty_selection_gesture_new(null(), &mut selection_gesture),
            "ghostty_selection_gesture_new"
        );
        let selection_press_event = selection_event(
            libghostty::GhosttySelectionGestureEventType_GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_PRESS,
            "ghostty_selection_gesture_event_new(PRESS)",
        )?;
        let selection_drag_event = selection_event(
            libghostty::GhosttySelectionGestureEventType_GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_DRAG,
            "ghostty_selection_gesture_event_new(DRAG)",
        )?;
        let selection_release_event = selection_event(
            libghostty::GhosttySelectionGestureEventType_GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_RELEASE,
            "ghostty_selection_gesture_event_new(RELEASE)",
        )?;

        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_BELL,
                bell as *const c_void,
            ),
            "ghostty_terminal_set(BELL)"
        );

        let (master, child) = spawn_shell(settings)?;

        // Answer terminal queries (colors, cursor position, modes, device
        // attributes) by writing the responses back to the shell.
        // Without these, programs that probe the terminal get nothing:
        // codex falls back to colorless diffs and tmux misbehaves.
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_USERDATA,
                master.as_raw_fd() as usize as *const c_void,
            ),
            "ghostty_terminal_set(USERDATA)"
        );
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                write_pty as *const c_void,
            ),
            "ghostty_terminal_set(WRITE_PTY)"
        );
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_DEVICE_ATTRIBUTES,
                device_attributes as *const c_void,
            ),
            "ghostty_terminal_set(DEVICE_ATTRIBUTES)"
        );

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
                selection_gesture,
                selection_press_event,
                selection_drag_event,
                selection_release_event,
                pending_press: None,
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

    pub(crate) fn selection_mouse_down(
        &mut self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cell_width: Pixels,
        cell_height: Pixels,
    ) -> Result<()> {
        let origin = grid_origin(bounds, cell_width, cell_height, self.columns, self.rows);
        let Some(reference) =
            self.grid_ref_for_position(position, origin, cell_width, cell_height, false)?
        else {
            // Defer presses in the padding outside the cell grid:
            // a click there does nothing, but a following drag starts
            // selecting from the nearest cell to the pressed position.
            self.pending_press = Some(position);
            return Ok(());
        };
        self.pending_press = None;
        self.press(position, bounds, origin, cell_width, &reference)
    }

    pub(crate) fn selection_mouse_drag(
        &mut self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cell_width: Pixels,
        cell_height: Pixels,
    ) -> Result<()> {
        let origin = grid_origin(bounds, cell_width, cell_height, self.columns, self.rows);
        if let Some(pressed) = self.pending_press.take()
            && let Some(reference) =
                self.grid_ref_for_position(pressed, origin, cell_width, cell_height, true)?
        {
            self.press(pressed, bounds, origin, cell_width, &reference)?;
        }

        let Some(reference) =
            self.grid_ref_for_position(position, origin, cell_width, cell_height, true)?
        else {
            return Ok(());
        };
        self.set_selection_event_ref(self.selection_drag_event, &reference)?;
        self.set_selection_event_position(
            self.selection_drag_event,
            position,
            bounds,
            origin,
            cell_width,
        )?;
        self.set_selection_event_geometry(self.selection_drag_event, origin, bounds, cell_width)?;

        if let Some(selection) = self.gesture_event(self.selection_drag_event, "DRAG")? {
            self.install_selection(&selection)?;
        }
        Ok(())
    }

    pub(crate) fn selection_mouse_up(
        &mut self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cell_width: Pixels,
        cell_height: Pixels,
    ) -> Result<()> {
        self.pending_press = None;
        let origin = grid_origin(bounds, cell_width, cell_height, self.columns, self.rows);
        if let Some(reference) =
            self.grid_ref_for_position(position, origin, cell_width, cell_height, true)?
        {
            self.set_selection_event_ref(self.selection_release_event, &reference)?;
        } else {
            self.clear_selection_event_ref(self.selection_release_event)?;
        }

        self.gesture_event(self.selection_release_event, "RELEASE")?;
        Ok(())
    }

    /// Feed a press into the selection gesture.
    ///
    /// A single click yields no selection (clearing any previous one);
    /// double and triple clicks yield the word or line under the cursor.
    fn press(
        &mut self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        origin: Point<Pixels>,
        cell_width: Pixels,
        reference: &libghostty::GhosttyGridRef,
    ) -> Result<()> {
        self.set_selection_event_ref(self.selection_press_event, reference)?;
        self.set_selection_event_position(
            self.selection_press_event,
            position,
            bounds,
            origin,
            cell_width,
        )?;
        self.set_selection_event_time(self.selection_press_event)?;

        match self.gesture_event(self.selection_press_event, "PRESS")? {
            Some(selection) => self.install_selection(&selection),
            None => self.clear_selection(),
        }
    }

    /// Whether the running application has enabled mouse tracking,
    /// in which case mouse events are forwarded to it instead of selecting text.
    pub(crate) fn mouse_tracking(&self) -> bool {
        let mut tracking = false;
        let result = unsafe {
            libghostty::ghostty_terminal_get(
                self.terminal,
                libghostty::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING,
                (&mut tracking as *mut bool).cast(),
            )
        };
        result == libghostty::GhosttyResult_GHOSTTY_SUCCESS && tracking
    }

    /// Cancel any selection gesture in progress and clear the selection,
    /// e.g. because the application has taken over mouse handling.
    pub(crate) fn cancel_selection(&mut self) -> Result<()> {
        self.pending_press = None;
        unsafe {
            libghostty::ghostty_selection_gesture_reset(self.selection_gesture, self.terminal);
        }
        self.clear_selection()
    }

    /// Encode a mouse event and forward it to the application.
    /// The encoder produces no output for events the application's
    /// tracking mode does not care about.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mouse_report(
        &mut self,
        action: libghostty::GhosttyMouseAction,
        button: Option<libghostty::GhosttyMouseButton>,
        pressed: bool,
        position: Point<Pixels>,
        modifiers: Modifiers,
        bounds: Bounds<Pixels>,
        cell_width: Pixels,
        cell_height: Pixels,
    ) -> Result<()> {
        let origin = grid_origin(bounds, cell_width, cell_height, self.columns, self.rows);
        let mut size = libghostty_sized!(libghostty::GhosttyMouseEncoderSize);
        size.screen_width = f32::from(bounds.size.width).round().max(1.0) as u32;
        size.screen_height = f32::from(bounds.size.height).round().max(1.0) as u32;
        size.cell_width = f32::from(cell_width).ceil().max(1.0) as u32;
        size.cell_height = f32::from(cell_height).ceil().max(1.0) as u32;
        // The grid is centered, so the padding is symmetric.
        size.padding_left = f32::from(origin.x - bounds.origin.x).round().max(0.0) as u32;
        size.padding_right = size.padding_left;
        size.padding_top = f32::from(origin.y - bounds.origin.y).round().max(0.0) as u32;
        size.padding_bottom = size.padding_top;

        let track_last_cell = true;
        unsafe {
            // Honor the tracking mode and format the application requested.
            libghostty::ghostty_mouse_encoder_setopt_from_terminal(
                self.mouse_encoder,
                self.terminal,
            );
            libghostty::ghostty_mouse_encoder_setopt(
                self.mouse_encoder,
                libghostty::GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&size as *const libghostty::GhosttyMouseEncoderSize).cast(),
            );
            libghostty::ghostty_mouse_encoder_setopt(
                self.mouse_encoder,
                libghostty::GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                (&pressed as *const bool).cast(),
            );
            // Suppress redundant motion events within the same cell.
            libghostty::ghostty_mouse_encoder_setopt(
                self.mouse_encoder,
                libghostty::GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
                (&track_last_cell as *const bool).cast(),
            );

            libghostty::ghostty_mouse_event_set_action(self.mouse_event, action);
            match button {
                Some(button) => {
                    libghostty::ghostty_mouse_event_set_button(self.mouse_event, button)
                }
                None => libghostty::ghostty_mouse_event_clear_button(self.mouse_event),
            }
            libghostty::ghostty_mouse_event_set_mods(self.mouse_event, ghostty_mods(modifiers));
            libghostty::ghostty_mouse_event_set_position(
                self.mouse_event,
                libghostty::GhosttyMousePosition {
                    x: f32::from(position.x - bounds.origin.x),
                    y: f32::from(position.y - bounds.origin.y),
                },
            );
        }

        let mut buffer = [0 as c_char; 128];
        let mut written = 0;
        libghostty_check!(
            libghostty::ghostty_mouse_encoder_encode(
                self.mouse_encoder,
                self.mouse_event,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut written,
            ),
            "ghostty_mouse_encoder_encode"
        );
        if written > 0 {
            let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), written) };
            self.write(bytes)?;
        }
        Ok(())
    }

    /// Feed one event to the selection gesture
    /// and return the selection it produced, if any.
    fn gesture_event(
        &mut self,
        event: libghostty::GhosttySelectionGestureEvent,
        operation: &'static str,
    ) -> Result<Option<libghostty::GhosttySelection>> {
        let mut selection = libghostty_sized!(libghostty::GhosttySelection);
        let result = unsafe {
            libghostty::ghostty_selection_gesture_event(
                self.selection_gesture,
                self.terminal,
                event,
                &mut selection,
            )
        };

        if result == libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            Ok(Some(selection))
        } else if result == libghostty::GhosttyResult_GHOSTTY_NO_VALUE {
            Ok(None)
        } else {
            anyhow::bail!("ghostty_selection_gesture_event({operation}) failed: {result}");
        }
    }

    /// Write clipboard text to the shell,
    /// encoded according to the terminal's bracketed paste mode.
    pub(crate) fn paste(&mut self, text: &str) -> Result<()> {
        let mut bracketed = false;
        libghostty_check!(
            libghostty::ghostty_terminal_mode_get(
                self.terminal,
                BRACKETED_PASTE_MODE,
                &mut bracketed,
            ),
            "ghostty_terminal_mode_get(BRACKETED_PASTE)"
        );

        let mut data = text.as_bytes().to_vec();
        let mut buffer = vec![0 as c_char; data.len() + PASTE_WRAPPER_SIZE];
        let mut written = 0;
        let result = unsafe {
            libghostty::ghostty_paste_encode(
                data.as_mut_ptr().cast(),
                data.len(),
                bracketed,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut written,
            )
        };
        if result == libghostty::GhosttyResult_GHOSTTY_OUT_OF_SPACE {
            buffer = vec![0 as c_char; written];
            libghostty_check!(
                libghostty::ghostty_paste_encode(
                    data.as_mut_ptr().cast(),
                    data.len(),
                    bracketed,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut written,
                ),
                "ghostty_paste_encode"
            );
        } else if result != libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            anyhow::bail!("ghostty_paste_encode failed: {result}");
        }

        let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), written) };
        self.write(bytes)
    }

    pub(crate) fn selection_text(&self) -> Result<Option<String>> {
        let options = libghostty::GhosttyTerminalSelectionFormatOptions {
            size: size_of::<libghostty::GhosttyTerminalSelectionFormatOptions>(),
            emit: libghostty::GhosttyFormatterFormat_GHOSTTY_FORMATTER_FORMAT_PLAIN,
            unwrap: true,
            trim: true,
            selection: null(),
        };
        let mut ptr: *mut u8 = null_mut();
        let mut len = 0;
        let result = unsafe {
            libghostty::ghostty_terminal_selection_format_alloc(
                self.terminal,
                null(),
                options,
                &mut ptr,
                &mut len,
            )
        };

        if result == libghostty::GhosttyResult_GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        if result != libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            anyhow::bail!("ghostty_terminal_selection_format_alloc failed: {result}");
        }

        let bytes = if len == 0 {
            Vec::new()
        } else {
            unsafe { slice::from_raw_parts(ptr, len).to_vec() }
        };
        if !ptr.is_null() {
            unsafe {
                libghostty::ghostty_free(null(), ptr, len);
            }
        }
        String::from_utf8(bytes)
            .context("Error decoding terminal selection text")
            .map(Some)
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

    fn clear_selection(&mut self) -> Result<()> {
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                self.terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_SELECTION,
                null(),
            ),
            "ghostty_terminal_set(SELECTION)"
        );
        Ok(())
    }

    fn install_selection(&mut self, selection: &libghostty::GhosttySelection) -> Result<()> {
        libghostty_check!(
            libghostty::ghostty_terminal_set(
                self.terminal,
                libghostty::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_SELECTION,
                (selection as *const libghostty::GhosttySelection).cast::<c_void>(),
            ),
            "ghostty_terminal_set(SELECTION)"
        );
        Ok(())
    }

    fn grid_ref_for_position(
        &self,
        position: Point<Pixels>,
        origin: Point<Pixels>,
        cell_width: Pixels,
        cell_height: Pixels,
        clamp: bool,
    ) -> Result<Option<libghostty::GhosttyGridRef>> {
        let x = f32::from(position.x - origin.x) / f32::from(cell_width);
        let y = f32::from(position.y - origin.y) / f32::from(cell_height);
        if !clamp
            && (x < 0.0 || y < 0.0 || x >= f32::from(self.columns) || y >= f32::from(self.rows))
        {
            return Ok(None);
        }

        let max_x = f32::from(self.columns.saturating_sub(1));
        let max_y = f32::from(self.rows.saturating_sub(1));
        let coordinate = libghostty::GhosttyPointCoordinate {
            x: x.floor().clamp(0.0, max_x) as u16,
            y: y.floor().clamp(0.0, max_y) as u32,
        };
        let point = libghostty::GhosttyPoint {
            tag: libghostty::GhosttyPointTag_GHOSTTY_POINT_TAG_VIEWPORT,
            value: libghostty::GhosttyPointValue { coordinate },
        };

        let mut reference = libghostty_sized!(libghostty::GhosttyGridRef);
        let result =
            unsafe { libghostty::ghostty_terminal_grid_ref(self.terminal, point, &mut reference) };
        if result == libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            Ok(Some(reference))
        } else if result == libghostty::GhosttyResult_GHOSTTY_INVALID_VALUE {
            Ok(None)
        } else {
            anyhow::bail!("ghostty_terminal_grid_ref failed: {result}");
        }
    }

    fn set_selection_event_ref(
        &self,
        event: libghostty::GhosttySelectionGestureEvent,
        reference: &libghostty::GhosttyGridRef,
    ) -> Result<()> {
        selection_event_set(
            event,
            libghostty::GhosttySelectionGestureEventOption_GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF,
            (reference as *const libghostty::GhosttyGridRef).cast(),
            "ghostty_selection_gesture_event_set(REF)",
        )
    }

    fn clear_selection_event_ref(
        &self,
        event: libghostty::GhosttySelectionGestureEvent,
    ) -> Result<()> {
        selection_event_set(
            event,
            libghostty::GhosttySelectionGestureEventOption_GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF,
            null(),
            "ghostty_selection_gesture_event_set(REF)",
        )
    }

    fn set_selection_event_position(
        &self,
        event: libghostty::GhosttySelectionGestureEvent,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        origin: Point<Pixels>,
        cell_width: Pixels,
    ) -> Result<()> {
        // Ghostty performs its within-cell threshold calculation in the
        // integer-pixel geometry supplied below. Scale GPUI's fractional cell
        // coordinates into that same geometry so the reference and pointer
        // position always describe the same cell.
        let integer_cell_width = f32::from(cell_width).ceil().max(1.0);
        let grid_x = f32::from(position.x - origin.x) / f32::from(cell_width);
        let padding_left = f32::from(origin.x - bounds.origin.x).ceil().max(0.0);
        let position = libghostty::GhosttySurfacePosition {
            x: f64::from(padding_left + grid_x * integer_cell_width),
            y: f64::from(position.y - bounds.origin.y),
        };
        selection_event_set(
            event,
            libghostty::GhosttySelectionGestureEventOption_GHOSTTY_SELECTION_GESTURE_EVENT_OPT_POSITION,
            (&position as *const libghostty::GhosttySurfacePosition).cast(),
            "ghostty_selection_gesture_event_set(POSITION)",
        )
    }

    fn set_selection_event_geometry(
        &self,
        event: libghostty::GhosttySelectionGestureEvent,
        origin: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cell_width: Pixels,
    ) -> Result<()> {
        let geometry = libghostty::GhosttySelectionGestureGeometry {
            columns: u32::from(self.columns.max(1)),
            cell_width: f32::from(cell_width).ceil().max(1.0) as u32,
            padding_left: f32::from(origin.x - bounds.origin.x).ceil().max(0.0) as u32,
            screen_height: f32::from(bounds.size.height).ceil().max(1.0) as u32,
        };
        selection_event_set(
            event,
            libghostty::GhosttySelectionGestureEventOption_GHOSTTY_SELECTION_GESTURE_EVENT_OPT_GEOMETRY,
            (&geometry as *const libghostty::GhosttySelectionGestureGeometry).cast(),
            "ghostty_selection_gesture_event_set(GEOMETRY)",
        )
    }

    /// Timestamp a press event so the gesture can detect double and triple clicks.
    fn set_selection_event_time(
        &self,
        event: libghostty::GhosttySelectionGestureEvent,
    ) -> Result<()> {
        let time = monotonic_time_ns();
        selection_event_set(
            event,
            libghostty::GhosttySelectionGestureEventOption_GHOSTTY_SELECTION_GESTURE_EVENT_OPT_TIME_NS,
            (&time as *const u64).cast(),
            "ghostty_selection_gesture_event_set(TIME_NS)",
        )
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
            libghostty::ghostty_selection_gesture_event_free(self.selection_release_event);
            libghostty::ghostty_selection_gesture_event_free(self.selection_drag_event);
            libghostty::ghostty_selection_gesture_event_free(self.selection_press_event);
            libghostty::ghostty_selection_gesture_free(self.selection_gesture, self.terminal);
            libghostty::ghostty_terminal_free(self.terminal);
        }
    }
}

fn selection_event(
    event_type: libghostty::GhosttySelectionGestureEventType,
    operation: &'static str,
) -> Result<libghostty::GhosttySelectionGestureEvent> {
    let mut event: libghostty::GhosttySelectionGestureEvent = null_mut();
    let result =
        unsafe { libghostty::ghostty_selection_gesture_event_new(null(), &mut event, event_type) };
    if result != libghostty::GhosttyResult_GHOSTTY_SUCCESS {
        anyhow::bail!("{operation} failed: {result}");
    }
    Ok(event)
}

fn selection_event_set(
    event: libghostty::GhosttySelectionGestureEvent,
    option: libghostty::GhosttySelectionGestureEventOption,
    value: *const c_void,
    operation: &'static str,
) -> Result<()> {
    let result = unsafe { libghostty::ghostty_selection_gesture_event_set(event, option, value) };
    if result != libghostty::GhosttyResult_GHOSTTY_SUCCESS {
        anyhow::bail!("{operation} failed: {result}");
    }
    Ok(())
}

/// Monotonic timestamp in nanoseconds for multi-click detection.
fn monotonic_time_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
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

/// Write terminal query responses back to the shell through the PTY.
/// The userdata is the PTY master file descriptor.
unsafe extern "C" fn write_pty(
    _terminal: libghostty::GhosttyTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if len == 0 {
        return;
    }
    let fd = userdata as usize as i32;
    let mut remaining = unsafe { slice::from_raw_parts(data, len) };
    while !remaining.is_empty() {
        let written = unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len()) };
        if written < 0 && Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        if written <= 0 {
            return;
        }
        remaining = &remaining[written as usize..];
    }
}

/// Identify as a VT220-class color terminal for device attributes queries,
/// matching Ghostty's default response.
unsafe extern "C" fn device_attributes(
    _terminal: libghostty::GhosttyTerminal,
    _userdata: *mut c_void,
    out_attrs: *mut libghostty::GhosttyDeviceAttributes,
) -> bool {
    let Some(attrs) = (unsafe { out_attrs.as_mut() }) else {
        return false;
    };
    *attrs = unsafe { std::mem::zeroed() };
    attrs.primary.conformance_level = 62;
    attrs.primary.features[0] = 22;
    attrs.primary.num_features = 1;
    attrs.secondary.device_type = 1;
    attrs.secondary.firmware_version = 10;
    true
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
