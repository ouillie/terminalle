#![allow(clippy::macro_metavars_in_unsafe)]

mod dbus;
mod gui;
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

use std::path::PathBuf;

use clap::Parser;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{
    App, AppContext, Application, Bounds, Context, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, Styled, Window, WindowBackgroundAppearance,
    WindowBounds, WindowDecorations, WindowHandle, WindowKind, WindowOptions, canvas, div,
    transparent_black,
};

use dbus::Command;
use gui::Gui;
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
}

pub(crate) struct Terminalle {
    settings: Settings,
    pty: Pty,
    gui: Gui,
    focus: FocusHandle,
    /// Whether the window was active the last time its activation changed,
    /// used to hide the window when it loses focus.
    was_active: bool,
}

impl Terminalle {
    fn new(settings: Settings, window: &mut Window, cx: &mut Context<Self>) -> anyhow::Result<Self> {
        let focus = cx.focus_handle();
        window.set_window_title(TITLE);
        let (pty, output) = Pty::new(&settings)?;
        let terminalle = Self {
            pty,
            gui: Gui::new(&settings)?,
            settings,
            focus,
            was_active: false,
        };

        terminalle.focus.focus(window);
        Self::spawn_output_pump(output, cx);
        if terminalle.settings.autohide {
            cx.observe_window_activation(window, Self::autohide).detach();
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
}

fn main() {
    let args = Args::parse();
    let settings = Settings::load(args.config.as_deref()).expect("failed to load settings");
    let commands = dbus::serve();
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
                    app_id: Some(String::from(dbus::SERVICE_NAME)),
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
        Terminalle::spawn_command_pump(commands, window, cx);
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
                cx.listener(|this, _event, window, _cx| {
                    this.focus.focus(window);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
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
