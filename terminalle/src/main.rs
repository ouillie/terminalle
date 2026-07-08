#![allow(clippy::macro_metavars_in_unsafe)]

mod auto;
mod dbus;
mod gui;
mod key;
mod pty;
mod settings;
mod tmux;

#[allow(dead_code)]
#[allow(non_camel_case_types)]
#[allow(non_snake_case)]
#[allow(non_upper_case_globals)]
pub(crate) mod libghostty {
    include!(concat!(env!("OUT_DIR"), "/ghostty_vt.rs"));
}

/// Helper macro to bail early of a Ghostty method returns a failed status code.
#[macro_export]
macro_rules! libghostty_check {
    ($result:expr, $operation:tt) => {{
        let result = unsafe { $result };
        if result != $crate::libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            anyhow::bail!("{} failed: {}", $operation, result);
        }
    }};
}

/// Helper macro to zero-initialize one of Ghostty's extensible structs,
/// setting its `size` field as the ABI requires.
#[macro_export]
macro_rules! libghostty_sized {
    ($type:ty) => {{
        let mut value = unsafe { std::mem::zeroed::<$type>() };
        value.size = std::mem::size_of::<$type>();
        value
    }};
}

use std::path::PathBuf;

use clap::Parser;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};
use gpui::{
    App, AppContext, Application, Bounds, ClipboardItem, Context, FocusHandle, InteractiveElement,
    IntoElement, KeyDownEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollDelta, ScrollWheelEvent, Styled,
    Window, WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowHandle, WindowKind,
    WindowOptions, canvas, div, transparent_black,
};

use auto::{auto, no_auto};
use dbus::{Command, serve};
use gui::Gui;
use key::{key, no_key};
use pty::Pty;
use settings::Settings;

/// Title for the application window.
const TITLE: &str = "Terminalle";

/// A fancy "drop-down" terminal emulateur.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Load config settings from PATH.
    #[arg(short, long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Show the window immediately on startup.
    #[arg(short, long)]
    show: bool,

    #[command(subcommand)]
    command: Option<Subcommand>,
}

/// Setup subcommands for auto-(re)start integration.
#[derive(clap::Subcommand)]
enum Subcommand {
    /// Configure auto-start and/or auto-restart.
    ///
    /// Installs a file to auto-start Terminalle (hidden) on login,
    /// and a D-Bus service file to auto-restart it when toggled while not already running.
    Auto {
        /// Apply to all users on the system rather than the current user.
        #[arg(long)]
        system: bool,

        /// Modify files even if existing contents are unexpected.
        #[arg(short, long)]
        force: bool,

        /// Do *not* install the autostart file.
        #[arg(long)]
        no_start_on_login: bool,

        /// Do *not* install the D-Bus service file.
        #[arg(long)]
        no_restart_if_closed: bool,
    },
    /// Remove the files installed by `auto`.
    NoAuto {
        /// Apply to all users on the system rather than the current user.
        #[arg(long)]
        system: bool,

        /// Delete files even if their contents are unexpected.
        #[arg(short, long)]
        force: bool,
    },
    /// Configure keyboard shortcuts.
    Key {
        /// Shortcut to toggle window visibility (can be repeated).
        #[arg(short, long, value_name = "KEYS")]
        toggle: Vec<String>,

        /// Shortcut to shut down the application (can be repeated).
        #[arg(short, long, value_name = "KEYS")]
        quit: Vec<String>,

        /// Assume the desktop environment is GNOME.
        #[arg(long)]
        gnome: bool,

        /// Assume the desktop environment is KDE.
        #[arg(long)]
        kde: bool,

        /// Assume the desktop environment is macOS.
        #[arg(long)]
        macos: bool,
    },
    /// Remove keyboard shortcuts.
    NoKey {
        /// Assume the desktop environment is GNOME.
        #[arg(long)]
        gnome: bool,

        /// Assume the desktop environment is KDE.
        #[arg(long)]
        kde: bool,

        /// Assume the desktop environment is macOS.
        #[arg(long)]
        macos: bool,
    },
}

pub(crate) struct Terminalle {
    settings: Settings,
    pty: Pty,
    gui: Gui,
    focus: FocusHandle,
    /// Bounds of the terminal canvas as of the latest paint,
    /// used to map mouse positions to cells.
    terminal_bounds: Bounds<Pixels>,
    /// Fractional scroll wheel movement not yet forwarded as whole lines.
    scroll_pending: f32,
    /// Whether the window was active the last time its activation changed,
    /// used to hide the window when it loses focus.
    was_active: bool,
}

/// Phases of the mouse selection gesture.
enum MouseAction {
    Down,
    Drag,
    Up,
}

impl Terminalle {
    fn new(
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Self> {
        let focus = cx.focus_handle();
        window.set_window_title(TITLE);
        let (pty, output) = Pty::new(&settings)?;
        let terminalle = Self {
            pty,
            gui: Gui::new(&settings)?,
            settings,
            focus,
            terminal_bounds: Bounds::default(),
            scroll_pending: 0.0,
            was_active: false,
        };

        terminalle.focus.focus(window);
        Self::spawn_output_pump(output, cx);
        if terminalle.settings.autohide {
            cx.observe_window_activation(window, Self::autohide)
                .detach();
        }

        Ok(terminalle)
    }

    /// Forward shell output into the terminal as it arrives,
    /// and quit once the shell exits (which closes the channel).
    fn spawn_output_pump(mut output: UnboundedReceiver<Vec<u8>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Some(mut bytes) = output.next().await {
                // Coalesce everything already buffered into one update.
                while let Ok(more) = output.try_recv() {
                    bytes.extend_from_slice(&more);
                }
                let updated = this.update(cx, |this, cx| {
                    this.pty.process_output(&bytes);
                    cx.notify();
                });
                if updated.is_err() {
                    return;
                }
            }
            let _ = cx.update(|cx| cx.quit());
        })
        .detach();
    }

    /// Apply commands from the D-Bus service as they arrive.
    fn spawn_command_pump(
        mut commands: UnboundedReceiver<Command>,
        window: WindowHandle<Terminalle>,
        cx: &mut App,
    ) {
        cx.spawn(async move |cx| {
            while let Some(command) = commands.next().await {
                let updated = window.update(cx, |this, window, cx| match command {
                    Command::Toggle => this.toggle(window, cx),
                    Command::Quit => cx.quit(),
                });
                if updated.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// Toggle window visibility.
    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active() {
            // On macOS, hiding the application also restores
            // the previously focused application.
            cx.hide();
        } else {
            cx.activate(true);
            window.activate_window();
            self.focus.focus(window);
        }
    }

    /// Hide the window when it loses focus.
    fn autohide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = window.is_window_active();
        if self.was_active && !active {
            cx.hide();
        }
        self.was_active = active;
    }

    /// Forward a mouse event to the application if it tracks the mouse
    /// (unless shift is held), or to the terminal selection gesture otherwise.
    fn mouse_event(
        &mut self,
        action: MouseAction,
        position: Point<Pixels>,
        modifiers: Modifiers,
        button: Option<MouseButton>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = self.terminal_bounds;
        let metrics = self.gui.metrics(window);

        if self.pty.mouse_tracking() && !modifiers.shift {
            // The application handles the mouse; drop any local selection.
            if matches!(action, MouseAction::Down)
                && let Err(error) = self.pty.cancel_selection()
            {
                eprintln!("Error clearing terminal selection: {error:#}");
            }
            let (action, pressed) = match action {
                MouseAction::Down => (
                    libghostty::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS,
                    true,
                ),
                MouseAction::Drag => (
                    libghostty::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION,
                    button.is_some(),
                ),
                MouseAction::Up => (
                    libghostty::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE,
                    false,
                ),
            };
            if let Err(error) = self.pty.mouse_report(
                action,
                ghostty_mouse_button(button),
                pressed,
                position,
                modifiers,
                bounds,
                metrics.cell_width,
                metrics.cell_height,
            ) {
                eprintln!("Error forwarding mouse event: {error:#}");
            }
            cx.notify();
            cx.stop_propagation();
            return;
        }

        let result = match action {
            MouseAction::Down => self.pty.selection_mouse_down(
                position,
                bounds,
                metrics.cell_width,
                metrics.cell_height,
            ),
            MouseAction::Drag => self.pty.selection_mouse_drag(
                position,
                bounds,
                metrics.cell_width,
                metrics.cell_height,
            ),
            MouseAction::Up => self.pty.selection_mouse_up(
                position,
                bounds,
                metrics.cell_width,
                metrics.cell_height,
            ),
        };
        if let Err(error) = result {
            eprintln!("Error updating terminal selection: {error:#}");
        }

        // Copy-on-select: publish the finished selection to the primary clipboard.
        #[cfg(not(target_os = "macos"))]
        if matches!(action, MouseAction::Up)
            && let Ok(Some(text)) = self.pty.selection_text()
            && !text.is_empty()
        {
            cx.write_to_primary(ClipboardItem::new_string(text));
        }

        cx.notify();
        cx.stop_propagation();
    }

    /// Forward scroll wheel events to applications that track the mouse.
    /// With tmux providing scrollback, there is nothing to scroll locally.
    fn scroll_wheel(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut App) {
        if !self.pty.mouse_tracking() || event.modifiers.shift {
            return;
        }

        let metrics = self.gui.metrics(window);
        let lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / f32::from(metrics.cell_height),
        };
        // Accumulate fractional trackpad deltas into whole-line steps.
        self.scroll_pending += lines;
        let steps = self.scroll_pending.trunc();
        self.scroll_pending -= steps;

        let button = if steps > 0.0 {
            libghostty::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FOUR
        } else {
            libghostty::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FIVE
        };
        for _ in 0..steps.abs() as u32 {
            for action in [
                libghostty::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS,
                libghostty::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE,
            ] {
                if let Err(error) = self.pty.mouse_report(
                    action,
                    Some(button),
                    false,
                    event.position,
                    event.modifiers,
                    self.terminal_bounds,
                    metrics.cell_width,
                    metrics.cell_height,
                ) {
                    eprintln!("Error forwarding scroll event: {error:#}");
                    return;
                }
            }
        }
        cx.stop_propagation();
    }
}

/// Map a gpui mouse button to its Ghostty equivalent.
fn ghostty_mouse_button(button: Option<MouseButton>) -> Option<libghostty::GhosttyMouseButton> {
    match button? {
        MouseButton::Left => Some(libghostty::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT),
        MouseButton::Right => Some(libghostty::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT),
        MouseButton::Middle => Some(libghostty::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE),
        _ => None,
    }
}

/// Whether the keystroke is the desktop clipboard shortcut for `key`
/// (e.g. <Meta>c on macOS or <Control><Shift>c elsewhere for "c").
fn is_clipboard_shortcut(keystroke: &Keystroke, key: &str) -> bool {
    if !keystroke.key.eq_ignore_ascii_case(key) {
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        keystroke.modifiers.platform
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.shift
            && !keystroke.modifiers.function
    }

    #[cfg(not(target_os = "macos"))]
    {
        keystroke.modifiers.control
            && keystroke.modifiers.shift
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.platform
            && !keystroke.modifiers.function
    }
}

fn main() {
    let args = Args::parse();
    if let Some(command) = args.command {
        let result = match command {
            Subcommand::Auto {
                system,
                force,
                no_start_on_login,
                no_restart_if_closed,
            } => auto(system, force, !no_start_on_login, !no_restart_if_closed),
            Subcommand::NoAuto { system, force } => no_auto(system, force),
            Subcommand::Key {
                toggle,
                quit,
                gnome,
                kde,
                macos,
            } => key(toggle, quit, gnome, kde, macos),
            Subcommand::NoKey { gnome, kde, macos } => no_key(gnome, kde, macos),
        };
        if let Err(error) = result {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }

    let settings = Settings::load(args.config.as_deref()).expect("failed to load settings");
    let (command_tx, command_rx) = unbounded();
    #[cfg(not(target_os = "macos"))]
    serve(command_tx);
    #[cfg(target_os = "macos")]
    serve(command_tx.clone());
    let show = args.show;
    // TODO: This could be used to support explicit display placement.
    let display_id = None;
    Application::new().run(move |cx| {
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Maximized(Bounds::maximized(display_id, cx))),
                    titlebar: None,
                    focus: show,
                    show,
                    // TODO: Could also be Popup or Floating?
                    kind: WindowKind::Normal,
                    is_movable: true, // TODO: Make this false.
                    is_resizable: true,
                    is_minimizable: false,
                    display_id,
                    window_background: WindowBackgroundAppearance::Transparent,
                    app_id: Some(String::from(dbus::INTERFACE_NAME)),
                    window_min_size: None,
                    window_decorations: Some(WindowDecorations::Client),
                    tabbing_identifier: None,
                },
                |window, cx| {
                    cx.new(|cx| {
                        Terminalle::new(settings, window, cx)
                            .expect("failed to initialize terminal")
                    })
                },
            )
            .unwrap();

        Terminalle::spawn_command_pump(command_rx, window, cx);
        // Register global hotkeys saved by `terminalle key --macos`.
        #[cfg(target_os = "macos")]
        key::register(command_tx);

        if show {
            cx.activate(true);
        }
    })
}

impl Render for Terminalle {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window);
                    this.mouse_event(
                        MouseAction::Down,
                        event.position,
                        event.modifiers,
                        Some(MouseButton::Left),
                        window,
                        cx,
                    );
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                // Pure (non-drag) motion only matters to applications
                // with any-event mouse tracking.
                if event.dragging() || this.pty.mouse_tracking() {
                    this.mouse_event(
                        MouseAction::Drag,
                        event.position,
                        event.modifiers,
                        event.pressed_button,
                        window,
                        cx,
                    );
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    this.mouse_event(
                        MouseAction::Up,
                        event.position,
                        event.modifiers,
                        Some(MouseButton::Left),
                        window,
                        cx,
                    );
                }),
            )
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                this.scroll_wheel(event, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if is_clipboard_shortcut(&event.keystroke, "c") {
                    match this.pty.selection_text() {
                        Ok(Some(text)) if !text.is_empty() => {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            cx.stop_propagation();
                            return;
                        }
                        // With nothing to copy, fall through
                        // so the application sees the keystroke.
                        Ok(_) => {}
                        Err(error) => eprintln!("Error copying terminal selection: {error:#}"),
                    }
                } else if is_clipboard_shortcut(&event.keystroke, "v") {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                        && !text.is_empty()
                        && let Err(error) = this.pty.paste(&text)
                    {
                        eprintln!("Error pasting from clipboard: {error:#}");
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.settings.tmux && tmux::run_shortcut(&event.keystroke) {
                    cx.stop_propagation();
                    return;
                }
                if let Err(error) = this.pty.key_down(event) {
                    eprintln!("Error handling key event: {error:#}");
                }
                cx.stop_propagation();
            }))
            .bg(transparent_black())
            .child(
                canvas(
                    |_bounds, _window, _cx| {},
                    move |bounds, _state, window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.terminal_bounds = bounds;
                            let metrics = this.gui.metrics(window);
                            if let Err(error) = this.pty.resize_to_bounds(
                                bounds,
                                metrics.cell_width,
                                metrics.cell_height,
                            ) {
                                eprintln!("Error resizing terminal: {error:#}");
                            }
                            if let Err(error) = this.gui.paint(
                                &this.pty,
                                bounds,
                                metrics,
                                this.settings.opacity,
                                window,
                                cx,
                            ) {
                                eprintln!("Error painting terminal: {error:#}");
                            }
                        });
                    },
                )
                .size_full(),
            )
    }
}
