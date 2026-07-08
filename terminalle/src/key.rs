//! `key` / `no-key` subcommands plus the macOS runtime that activates the
//! resulting global toggle/quit shortcuts.
//!
//! GNOME shortcuts are managed through the `gsettings` CLI. macOS shortcuts are
//! persisted to a plist by the CLI ([`key`]) and registered in-process at app
//! startup ([`register`]) via Carbon's `RegisterEventHotKey`. KDE is
//! unimplemented, matching the Python version.

use std::collections::HashSet;
use std::env::var;

use anyhow::{Context, Result, bail};

use crate::dbus::{INTERFACE_NAME, OBJECT_PATH};

/// The shortcut mechanism to target.
enum Desktop {
    Gnome,
    Kde,
    Macos,
}

/// Create shortcuts for the given toggle/quit `bindings` (e.g. `<Super>Return`).
pub(crate) fn key(
    toggle: Vec<String>,
    quit: Vec<String>,
    gnome: bool,
    kde: bool,
    macos: bool,
) -> Result<()> {
    let actions = compile_actions(toggle, quit)?;
    match desktop(gnome, kde, macos)? {
        Desktop::Gnome => gnome_keybind(&actions),
        Desktop::Kde => bail!("kwriteconfig is not yet supported"),
        Desktop::Macos => macos_keybind(&actions),
    }
}

/// Remove the shortcuts created by [`key`].
pub(crate) fn no_key(gnome: bool, kde: bool, macos: bool) -> Result<()> {
    match desktop(gnome, kde, macos)? {
        Desktop::Gnome => gnome_no_keybind(),
        Desktop::Kde => bail!("kwriteconfig is not yet supported"),
        Desktop::Macos => macos_no_keybind(),
    }
}

/// Pair each binding with its action, rejecting a binding reused across actions.
fn compile_actions(toggle: Vec<String>, quit: Vec<String>) -> Result<Vec<(String, String)>> {
    let actions: Vec<(String, String)> = toggle
        .into_iter()
        .map(|binding| (binding, String::from("Toggle")))
        .chain(
            quit.into_iter()
                .map(|binding| (binding, String::from("Quit"))),
        )
        .collect();
    let mut seen = HashSet::new();
    if !actions.iter().all(|(binding, _)| seen.insert(binding)) {
        bail!("Cannot use the same binding for multiple actions");
    }
    Ok(actions)
}

/// Resolve the target desktop from the explicit flags, else autodetect.
fn desktop(gnome: bool, kde: bool, macos: bool) -> Result<Desktop> {
    if gnome {
        Ok(Desktop::Gnome)
    } else if kde {
        Ok(Desktop::Kde)
    } else if macos {
        Ok(Desktop::Macos)
    } else {
        autodetect()
    }
}

#[cfg(target_os = "macos")]
fn autodetect() -> Result<Desktop> {
    Ok(Desktop::Macos)
}

#[cfg(not(target_os = "macos"))]
fn autodetect() -> Result<Desktop> {
    match var("XDG_CURRENT_DESKTOP").ok().as_deref() {
        Some("GNOME" | "ubuntu:GNOME") => Ok(Desktop::Gnome),
        Some("KDE") => Ok(Desktop::Kde),
        Some(other) => bail!("Unknown desktop environment: '{other}'"),
        None => bail!("Unknown desktop environment: XDG_CURRENT_DESKTOP is unset"),
    }
}

// --- GNOME (via the `gsettings` CLI) ---

const GNOME_MEDIA_KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
const GNOME_CUSTOM_KEYBINDING: &str =
    "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
const GNOME_CUSTOM_PATH_PREFIX: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/custom";

/// Install a GNOME custom shortcut per action, skipping ones already present.
fn gnome_keybind(actions: &[(String, String)]) -> Result<()> {
    let mut paths = gsettings_list("custom-keybindings")?;
    let mut used: HashSet<u32> = paths.iter().filter_map(|path| custom_index(path)).collect();

    for (binding, action) in actions {
        let command = dbus_send_command(action);
        if paths.iter().any(|path| has_command(path, &command)) {
            eprintln!("Shortcut already exists for {action}");
            continue;
        }
        let index = (0u32..).find(|index| !used.contains(index)).unwrap();
        used.insert(index);
        let path = format!("{GNOME_CUSTOM_PATH_PREFIX}{index}/");
        let schema = schema_path(&path);
        gsettings_set(&schema, "name", &format!("{action} Terminalle"))?;
        gsettings_set(&schema, "command", &command)?;
        gsettings_set(&schema, "binding", binding)?;
        paths.push(path);
        eprintln!("Creating shortcut for {action} ({binding})");
    }
    gsettings_set_list("custom-keybindings", &paths)
}

/// Remove every GNOME custom shortcut that runs one of our D-Bus commands.
fn gnome_no_keybind() -> Result<()> {
    let commands: Vec<String> = ["Toggle", "Quit"].iter().map(dbus_send_command).collect();
    let mut remaining = Vec::new();
    for path in gsettings_list("custom-keybindings")? {
        let schema = schema_path(&path);
        if commands.contains(&gsettings_get(&schema, "command").unwrap_or_default()) {
            for key in ["name", "command", "binding"] {
                gsettings_set(&schema, key, "")?;
            }
            eprintln!("Removing shortcut: {path}");
        } else {
            remaining.push(path);
        }
    }
    gsettings_set_list("custom-keybindings", &remaining)
}

/// Command a shortcut runs to invoke `action` over the session bus.
fn dbus_send_command(action: impl AsRef<str>) -> String {
    format!(
        "dbus-send --session --type=method_call --dest={INTERFACE_NAME} \
         {OBJECT_PATH} {INTERFACE_NAME}.{}",
        action.as_ref(),
    )
}

fn schema_path(path: &str) -> String {
    format!("{GNOME_CUSTOM_KEYBINDING}:{path}")
}

/// Extract `N` from a `.../customN/` keybinding path.
fn custom_index(path: &str) -> Option<u32> {
    path.strip_prefix(GNOME_CUSTOM_PATH_PREFIX)?
        .strip_suffix('/')?
        .parse()
        .ok()
}

fn has_command(path: &str, command: &str) -> bool {
    gsettings_get(&schema_path(path), "command").is_ok_and(|value| value == command)
}

fn gsettings_get(schema: &str, key: &str) -> Result<String> {
    // gsettings prints a GVariant string wrapped in single quotes; strip them.
    let value = gsettings(&["get", schema, key])?;
    Ok(value.trim_matches('\'').to_string())
}

fn gsettings_set(schema: &str, key: &str, value: &str) -> Result<()> {
    gsettings(&["set", schema, key, &format!("'{value}'")]).map(drop)
}

fn gsettings_list(key: &str) -> Result<Vec<String>> {
    // Parse a GVariant `as` literal, e.g. `['/a/', '/b/']`, by single quotes.
    let value = gsettings(&["get", GNOME_MEDIA_KEYS, key])?;
    Ok(value
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect())
}

fn gsettings_set_list(key: &str, paths: &[String]) -> Result<()> {
    let quoted: Vec<String> = paths.iter().map(|path| format!("'{path}'")).collect();
    gsettings(&[
        "set",
        GNOME_MEDIA_KEYS,
        key,
        &format!("[{}]", quoted.join(", ")),
    ])
    .map(drop)
}

fn gsettings(args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("gsettings")
        .args(args)
        .output()
        .context("Error running gsettings")?;
    if !output.status.success() {
        bail!("gsettings {} failed", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

// --- macOS (persist + register global Carbon hotkeys) ---

#[cfg(not(target_os = "macos"))]
fn macos_keybind(_actions: &[(String, String)]) -> Result<()> {
    bail!("macOS keybindings are not supported on this platform")
}

#[cfg(not(target_os = "macos"))]
fn macos_no_keybind() -> Result<()> {
    bail!("macOS keybindings are not supported on this platform")
}

#[cfg(target_os = "macos")]
pub(crate) use macos::register;

#[cfg(target_os = "macos")]
fn macos_keybind(actions: &[(String, String)]) -> Result<()> {
    macos::save(actions)?;
    for (binding, action) in actions {
        eprintln!("Installed shortcut for {action} ({binding})");
    }
    eprintln!("Restart Terminalle for the shortcut(s) to take effect.");
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_no_keybind() -> Result<()> {
    macos::remove()?;
    eprintln!("Removed macOS shortcuts.");
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::raw::c_ulong;
    use std::path::PathBuf;
    use std::ptr::null_mut;
    use std::sync::OnceLock;

    use anyhow::{Context, Result, bail};
    use futures::channel::mpsc::UnboundedSender;

    use crate::dbus::{Command, INTERFACE_NAME};

    /// `~/Library/Preferences/<service>.hotkeys.plist`.
    fn path() -> Result<PathBuf> {
        Ok(
            PathBuf::from(super::var("HOME").context("HOME is not set")?)
                .join("Library/Preferences")
                .join(format!("{INTERFACE_NAME}.hotkeys.plist")),
        )
    }

    /// Persist `(binding, action)` pairs, merging without introducing duplicates.
    pub(super) fn save(binding_actions: &[(String, String)]) -> Result<()> {
        let mut hotkeys = load();
        for (binding, action) in binding_actions {
            let bindings = match hotkeys.iter_mut().find(|(name, _)| name == action) {
                Some((_, bindings)) => bindings,
                None => {
                    hotkeys.push((action.clone(), Vec::new()));
                    &mut hotkeys.last_mut().unwrap().1
                }
            };
            if !bindings.contains(binding) {
                bindings.push(binding.clone());
            }
        }
        let dest = path()?;
        std::fs::write(&dest, render(&hotkeys))
            .with_context(|| format!("Error writing {}", dest.display()))
    }

    /// Delete the saved hotkeys, if any.
    pub(super) fn remove() -> Result<()> {
        match std::fs::remove_file(path()?) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).context("Error deleting hotkeys")
            }
            _ => Ok(()),
        }
    }

    /// Read the saved hotkeys as `(action, bindings)` pairs, empty if unreadable.
    fn load() -> Vec<(String, Vec<String>)> {
        let Ok(contents) = path().and_then(|dest| Ok(std::fs::read_to_string(dest)?)) else {
            return Vec::new();
        };
        // Splitting on `<key>` yields one segment per dict entry, each holding an
        // action name followed by the `<string>`s of its `<array>` value.
        contents
            .split("<key>")
            .skip(1)
            .filter_map(|segment| {
                let (key, rest) = segment.split_once("</key>")?;
                let bindings = rest
                    .split("<string>")
                    .skip(1)
                    .filter_map(|s| Some(unescape(s.split_once("</string>")?.0)))
                    .collect();
                Some((unescape(key.trim()), bindings))
            })
            .collect()
    }

    /// Render `(action, bindings)` pairs as an XML plist dict of arrays.
    fn render(hotkeys: &[(String, Vec<String>)]) -> String {
        let mut body = String::new();
        for (action, bindings) in hotkeys {
            body += &format!("\t<key>{}</key>\n\t<array>\n", escape(action));
            for binding in bindings {
                body += &format!("\t\t<string>{}</string>\n", escape(binding));
            }
            body += "\t</array>\n";
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n{body}</dict>\n</plist>\n",
        )
    }

    fn escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    fn unescape(value: &str) -> String {
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    }

    /// Register a global hotkey for every saved binding, dispatching into
    /// `commands` when fired. Errors are reported but non-fatal.
    pub(crate) fn register(commands: UnboundedSender<Command>) {
        let hotkeys = load();
        if hotkeys.is_empty() {
            return;
        }
        let target = unsafe { GetApplicationEventTarget() };
        let event = EventTypeSpec {
            class: fourcc(b"keyb"),
            kind: 5,
        };
        let mut handler = null_mut();
        if unsafe { InstallEventHandler(target, on_hotkey, 1, &event, null_mut(), &mut handler) }
            != 0
        {
            eprintln!("Could not install macOS hotkey handler");
            return;
        }
        let mut actions = HashMap::new();
        for (action, bindings) in &hotkeys {
            let Some(command) = command_for(action) else {
                continue;
            };
            for binding in bindings {
                let (code, modifiers) = match parse_binding(binding) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        eprintln!("{error:#}");
                        continue;
                    }
                };
                let id = actions.len() as u32 + 1;
                let hotkey_id = EventHotKeyID {
                    signature: fourcc(b"trml"),
                    id,
                };
                let mut hotkey = null_mut();
                if unsafe {
                    RegisterEventHotKey(code, modifiers, hotkey_id, target, 0, &mut hotkey)
                } != 0
                {
                    eprintln!("Could not register macOS hotkey {binding:?}");
                    continue;
                }
                actions.insert(id, command);
            }
        }
        let _ = DISPATCH.set(Dispatch { commands, actions });
    }

    /// Routes a fired hotkey's id to a [`Command`]; set once by [`register`] so
    /// the `extern "C"` callback (which cannot capture state) can reach it.
    struct Dispatch {
        commands: UnboundedSender<Command>,
        actions: HashMap<u32, Command>,
    }

    static DISPATCH: OnceLock<Dispatch> = OnceLock::new();

    /// Carbon event callback: forward the fired hotkey's command, if known.
    unsafe extern "C" fn on_hotkey(
        _handler: *mut c_void,
        event: EventRef,
        _data: *mut c_void,
    ) -> i32 {
        let mut id = EventHotKeyID {
            signature: 0,
            id: 0,
        };
        let ok = 0
            == unsafe {
                GetEventParameter(
                    event,
                    fourcc(b"----"),
                    fourcc(b"hkid"),
                    null_mut(),
                    size_of::<EventHotKeyID>() as c_ulong,
                    null_mut(),
                    (&mut id as *mut EventHotKeyID).cast(),
                )
            };
        if ok
            && let Some(dispatch) = DISPATCH.get()
            && let Some(command) = dispatch.actions.get(&id.id)
        {
            let _ = dispatch.commands.unbounded_send(*command);
        }
        0
    }

    fn command_for(action: &str) -> Option<Command> {
        match action {
            "Toggle" => Some(Command::Toggle),
            "Quit" => Some(Command::Quit),
            _ => None,
        }
    }

    /// Parse a binding like `<Super>Return` into a Carbon `(key code, modifiers)`.
    fn parse_binding(binding: &str) -> Result<(u32, u32)> {
        let mut modifiers = 0;
        let mut rest = binding;
        while let Some(tail) = rest.strip_prefix('<') {
            let (modifier, tail) = tail
                .split_once('>')
                .with_context(|| format!("Unsupported macOS hotkey {binding:?}"))?;
            // GNOME modifier name -> Carbon mask (cmd/shift/option/control).
            modifiers |= match modifier.to_lowercase().as_str() {
                "meta" | "super" | "hyper" => 1 << 8,
                "shift" => 1 << 9,
                "alt" => 1 << 11,
                "control" | "ctrl" | "primary" => 1 << 12,
                other => bail!("Unsupported macOS hotkey modifier {other:?}"),
            };
            rest = tail;
        }
        let code = key_code(&rest.to_lowercase())
            .with_context(|| format!("Unsupported macOS hotkey key {rest:?}"))?;
        Ok((code, modifiers))
    }

    /// Map a key name (X11 keysym style) to its Carbon virtual key code.
    #[rustfmt::skip]
    fn key_code(key: &str) -> Option<u32> {
        Some(match key {
            "a" => 0x00, "s" => 0x01, "d" => 0x02, "f" => 0x03, "h" => 0x04, "g" => 0x05,
            "z" => 0x06, "x" => 0x07, "c" => 0x08, "v" => 0x09, "b" => 0x0B, "q" => 0x0C,
            "w" => 0x0D, "e" => 0x0E, "r" => 0x0F, "y" => 0x10, "t" => 0x11, "1" => 0x12,
            "2" => 0x13, "3" => 0x14, "4" => 0x15, "6" => 0x16, "5" => 0x17, "=" => 0x18,
            "9" => 0x19, "7" => 0x1A, "-" => 0x1B, "8" => 0x1C, "0" => 0x1D, "]" => 0x1E,
            "o" => 0x1F, "u" => 0x20, "[" => 0x21, "i" => 0x22, "p" => 0x23, "l" => 0x25,
            "j" => 0x26, "'" => 0x27, "k" => 0x28, ";" => 0x29, "\\" => 0x2A, "," => 0x2B,
            "/" => 0x2C, "n" => 0x2D, "m" => 0x2E, "." => 0x2F, "`" => 0x32, "return" => 0x24,
            "backspace" => 0x33, "tab" => 0x30, "escape" => 0x35, "space" => 0x31,
            "left" => 0x7B, "right" => 0x7C, "down" => 0x7D, "up" => 0x7E,
            _ => return None,
        })
    }

    /// Four-character code, as Carbon uses for event classes and parameter names.
    const fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*code)
    }

    type EventRef = *mut c_void;
    type Ref = *mut c_void;
    /// `OSStatus (*)(EventHandlerCallRef, EventRef, void *)`.
    type EventHandlerUPP = unsafe extern "C" fn(*mut c_void, EventRef, *mut c_void) -> i32;

    #[repr(C)]
    struct EventTypeSpec {
        class: u32,
        kind: u32,
    }

    #[repr(C)]
    struct EventHotKeyID {
        signature: u32,
        id: u32,
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn GetApplicationEventTarget() -> Ref;
        fn InstallEventHandler(
            target: Ref,
            handler: EventHandlerUPP,
            num_types: u32,
            types: *const EventTypeSpec,
            user_data: *mut c_void,
            out_ref: *mut Ref,
        ) -> i32;
        fn RegisterEventHotKey(
            key_code: u32,
            modifiers: u32,
            id: EventHotKeyID,
            target: Ref,
            options: u32,
            out_ref: *mut Ref,
        ) -> i32;
        fn GetEventParameter(
            event: EventRef,
            name: u32,
            desired_type: u32,
            out_actual_type: *mut u32,
            buffer_size: c_ulong,
            out_actual_size: *mut c_ulong,
            out_data: *mut c_void,
        ) -> i32;
    }
}
