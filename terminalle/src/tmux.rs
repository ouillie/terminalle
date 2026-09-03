//! Hardwired tmux-mode keyboard shortcuts.
//!
//! Generally replaces `<Prefix> <key>` with `Ctrl+<key>`,
//! using key combinations that terminal emulators typically cannot handle.

use std::process::Command;
use std::thread;

use gpui::Keystroke;

/// tmux commands bound to `Ctrl` plus a key, mirroring the corresponding
/// default `<Prefix>` bindings.
/// tmux keybinding commands: https://github.com/tmux/tmux/blob/3.5a/key-bindings.c#L347
#[rustfmt::skip]
const COMMANDS: [(&str, &[&str]); 18] = [
    ("!", &["break-pane"]),
    ("\"", &["split-window"]),
    ("#", &["list-buffers"]),
    ("$", &["command-prompt", "-I", "#S", "rename-session -- '%%'"]),
    ("%", &["split-window", "-h"]),
    ("&", &["confirm-before", "-p", "kill-window #W? (y/n)", "kill-window"]),
    ("'", &["command-prompt", "-T", "window-target", "-pindex", "select-window -t ':%%'"]),
    ("(", &["switch-client", "-p"]),
    (")", &["switch-client", "-n"]),
    (",", &["command-prompt", "-I", "#W", "rename-window -- '%%'"]),
    (".", &["command-prompt", "-T", "target", "move-window -t '%%'"]),
    (":", &["command-prompt"]),
    (";", &["last-pane"]),
    ("=", &["choose-buffer", "-Z"]),
    ("[", &["copy-mode"]),
    ("]", &["paste-buffer", "-p"]),
    ("{", &["swap-pane", "-U"]),
    ("}", &["swap-pane", "-D"]),
];

/// Run the tmux command bound to the keystroke, if any.
/// Returns whether the keystroke was handled.
pub(crate) fn run_shortcut(keystroke: &Keystroke) -> bool {
    let modifiers = keystroke.modifiers;
    // Shift is not checked because shifted keys (e.g. `!`)
    // already consume it during keystroke parsing.
    if !modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        return false;
    }
    let Some((_, args)) = COMMANDS
        .iter()
        .find(|(key, _)| *key == keystroke.key.as_str())
    else {
        return false;
    };

    match Command::new("tmux").args(*args).spawn() {
        // Reap the child in the background to avoid leaving a zombie.
        Ok(mut child) => drop(thread::spawn(move || child.wait())),
        Err(error) => eprintln!("Error running tmux command: {error}"),
    }
    true
}
