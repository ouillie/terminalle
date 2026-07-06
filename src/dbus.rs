//! D-Bus service for controlling the terminal window.
//!
//! External processes toggle window visibility or shut down the server
//! by calling methods on the session bus, e.g.:
//!
//! ```bash
//! dbus-send --session --type=method_call --dest=party.will.Terminalle \
//!     /party/will/Terminalle party.will.Terminalle.Toggle
//! ```

use std::thread;

use anyhow::{Context, Result};
use futures::channel::mpsc::UnboundedSender;
use zbus::blocking::connection::Builder;

/// Well-known D-Bus name owned by the service.
/// Must match the interface name in the [`zbus::interface`] attribute below.
pub(crate) const INTERFACE_NAME: &str = "party.will.Terminalle";
/// Object path hosting the D-Bus interface.
pub(crate) const OBJECT_PATH: &str = "/party/will/Terminalle";

/// A window-control request received over D-Bus.
#[derive(Clone, Copy)]
pub(crate) enum Command {
    /// Toggle window visibility.
    Toggle,
    /// Shut down the application.
    Quit,
}

/// The D-Bus interface, forwarding method calls to the GUI as [`Command`]s.
struct Service {
    commands: UnboundedSender<Command>,
}

#[zbus::interface(name = "party.will.Terminalle")]
impl Service {
    fn toggle(&self) {
        let _ = self.commands.unbounded_send(Command::Toggle);
    }

    fn quit(&self) {
        let _ = self.commands.unbounded_send(Command::Quit);
    }
}

/// Start the D-Bus service on a background thread,
/// forwarding the commands it receives over the bus into `commands`.
///
/// If the service cannot be started
/// (e.g. another instance already owns the name),
/// a [`Command::Quit`] is sent so the application shuts down.
pub(crate) fn serve(commands: UnboundedSender<Command>) {
    thread::spawn(move || {
        let quit = commands.clone();
        if let Err(error) = serve_forever(commands) {
            eprintln!("Error serving D-Bus ({INTERFACE_NAME}): {error:#}");
            let _ = quit.unbounded_send(Command::Quit);
        }
    });
}

/// Serve the D-Bus interface until the process exits.
fn serve_forever(commands: UnboundedSender<Command>) -> Result<()> {
    let _connection = Builder::session()
        .context("Error connecting to the session bus")?
        // Fail if the name is already taken (e.g. another instance is running)
        // rather than stealing it, which the default flags would do.
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .name(INTERFACE_NAME)
        .context("Error requesting the service name")?
        .serve_at(OBJECT_PATH, Service { commands })
        .context("Error registering the service object")?
        .build()
        .context("Error starting the D-Bus connection")?;

    // The connection handles method calls in the background; keep it alive.
    loop {
        thread::park();
    }
}
