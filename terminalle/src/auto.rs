//! Subcommands to install or remove files
//! that auto-start Terminalle on login and auto-restart it on demand if exited.

pub(crate) use platform::{auto, no_auto};

#[cfg(target_os = "macos")]
mod platform {
    use std::env::{current_exe, var};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{Context, Result, bail};

    use crate::dbus::INTERFACE_NAME;

    /// Configure auto-start and/or auto-restart by installing a launchd agent.
    pub(crate) fn auto(
        system: bool,
        force: bool,
        start_on_login: bool,
        restart_if_closed: bool,
    ) -> Result<()> {
        if system {
            bail!("`auto --system` is not yet supported on macOS");
        }
        if !(start_on_login || restart_if_closed) {
            return Ok(());
        }

        let dest = plist_path()?;
        let contents = plist(start_on_login, restart_if_closed)?;
        if let Ok(existing) = fs::read_to_string(&dest) {
            if existing == contents {
                eprintln!("LaunchAgent already installed: {}", dest.display());
                return Ok(());
            }
            if !existing.contains(INTERFACE_NAME) && !force {
                eprintln!(
                    "Unexpected file: {}\n(use `--force` to overwrite it)",
                    dest.display(),
                );
                return Ok(());
            }
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Error creating {}", parent.display()))?;
        }
        fs::write(&dest, &contents).with_context(|| format!("Error writing {}", dest.display()))?;
        eprintln!("Installed LaunchAgent: {}", dest.display());
        bootstrap(&dest)
    }

    /// Remove the launchd agent installed by [`auto`].
    pub(crate) fn no_auto(system: bool, force: bool) -> Result<()> {
        if system {
            bail!("`no-auto --system` is not yet supported on macOS");
        }

        let dest = plist_path()?;
        let Ok(existing) = fs::read_to_string(&dest) else {
            return Ok(());
        };
        if !existing.contains(INTERFACE_NAME) && !force {
            eprintln!(
                "Unexpected file: {}\n(use `--force` to delete it anyway)",
                dest.display(),
            );
            return Ok(());
        }

        bootout();
        fs::remove_file(&dest).with_context(|| format!("Error deleting {}", dest.display()))?;
        eprintln!("Deleted: {}", dest.display());
        Ok(())
    }

    /// `~/Library/LaunchAgents/<service>.plist`.
    fn plist_path() -> Result<PathBuf> {
        Ok(PathBuf::from(home()?)
            .join("Library/LaunchAgents")
            .join(format!("{INTERFACE_NAME}.plist")))
    }

    /// Render the launchd agent property list.
    fn plist(start_on_login: bool, restart_if_closed: bool) -> Result<String> {
        let exe = current_exe().context("Could not find the terminalle executable")?;
        let exe = exe.to_string_lossy();
        let shell = var("SHELL").unwrap_or_else(|_| String::from("/bin/zsh"));
        let home = home()?;
        let run_at_load = bool_tag(start_on_login);
        let keep_alive = bool_tag(restart_if_closed);
        // Launch through a login shell so the user's PATH/env is populated
        // (launchd's gui domain otherwise starts agents with a minimal env),
        // and expose SHELL so the spawned terminal uses the user's shell.
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{INTERFACE_NAME}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{shell}</string>
        <string>-lc</string>
        <string>exec '{exe}'</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict><key>SHELL</key><string>{shell}</string></dict>
    <key>WorkingDirectory</key><string>{home}</string>
    <key>RunAtLoad</key><{run_at_load}/>
    <key>KeepAlive</key><{keep_alive}/>
</dict>
</plist>
"#,
        ))
    }

    /// (Re)load the agent into the per-user GUI domain.
    fn bootstrap(dest: &Path) -> Result<()> {
        bootout();
        let status = Command::new("launchctl")
            .arg("bootstrap")
            .arg(domain())
            .arg(dest)
            .status()
            .context("Error running launchctl bootstrap")?;
        if !status.success() {
            bail!("launchctl bootstrap failed");
        }
        Ok(())
    }

    /// Unload any previously loaded agent, ignoring errors (it may not be loaded).
    fn bootout() {
        let _ = Command::new("launchctl")
            .arg("bootout")
            .arg(format!("{}/{INTERFACE_NAME}", domain()))
            .status();
    }

    fn domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn home() -> Result<String> {
        var("HOME").context("HOME is not set")
    }

    fn bool_tag(value: bool) -> &'static str {
        if value { "true" } else { "false" }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::env::{current_exe, var, var_os};
    use std::fs;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    use crate::dbus::INTERFACE_NAME;

    /// One auto-(re)start file: the content to install and where it may live.
    struct Unit {
        contents: String,
        /// Destination candidates, least-precedence last (matching Python).
        dests: Vec<PathBuf>,
    }

    /// Install the XDG autostart desktop entry and/or the D-Bus service file.
    pub(crate) fn auto(
        system: bool,
        force: bool,
        start_on_login: bool,
        restart_if_closed: bool,
    ) -> Result<()> {
        let (desktop, service) = units(system)?;
        for (enabled, unit) in [(start_on_login, desktop), (restart_if_closed, service)] {
            // Install to the least-precedence (typically system-wide) destination.
            if let (true, Some(dest)) = (enabled, unit.dests.last()) {
                install(dest, &unit.contents, force)?;
            }
        }
        Ok(())
    }

    /// Remove the files installed by [`auto`] from every candidate destination.
    pub(crate) fn no_auto(system: bool, force: bool) -> Result<()> {
        let (desktop, service) = units(system)?;
        for unit in [desktop, service] {
            for dest in &unit.dests {
                let Ok(existing) = fs::read_to_string(dest) else {
                    continue;
                };
                if existing != unit.contents && !force {
                    eprintln!(
                        "Unexpected file: {}\n(use `--force` to delete it anyway)",
                        dest.display(),
                    );
                    continue;
                }
                fs::remove_file(dest)
                    .with_context(|| format!("Error deleting {}", dest.display()))?;
                eprintln!("Deleted: {}", dest.display());
            }
        }
        Ok(())
    }

    /// Build the desktop-entry and service-file units for the given scope.
    fn units(system: bool) -> Result<(Unit, Unit)> {
        let exe = current_exe().context("Could not find the terminalle executable")?;
        let exe = exe.to_string_lossy();
        // Autostart entry launches hidden (no `--show`) on login.
        let desktop = Unit {
            contents: format!(
                "[Desktop Entry]\n\
                 Name=Terminalle\n\
                 Comment=A fancy drop-down terminal emulateur.\n\
                 Type=Application\n\
                 Terminal=false\n\
                 Exec={exe}\n",
            ),
            dests: config_dirs(system)
                .into_iter()
                .map(|dir| dir.join("autostart").join("terminalle.desktop"))
                .collect(),
        };
        // Service file auto-restarts Terminalle (with `--show`) when toggled.
        let service = Unit {
            contents: format!(
                "[D-BUS Service]\n\
                 Name={INTERFACE_NAME}\n\
                 Exec={exe} --show\n",
            ),
            dests: data_dirs(system)
                .into_iter()
                .map(|dir| {
                    dir.join("dbus-1")
                        .join("services")
                        .join(format!("{INTERFACE_NAME}.service"))
                })
                .collect(),
        };
        Ok((desktop, service))
    }

    fn install(dest: &Path, contents: &str, force: bool) -> Result<()> {
        if let Ok(existing) = fs::read_to_string(dest) {
            if existing == contents {
                eprintln!("Already installed: {}", dest.display());
                return Ok(());
            }
            if !force {
                eprintln!(
                    "Unexpected file: {}\n(use `--force` to overwrite it)",
                    dest.display(),
                );
                return Ok(());
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Error creating {}", parent.display()))?;
        }
        fs::write(dest, contents).with_context(|| format!("Error writing {}", dest.display()))?;
        eprintln!("Installed: {}", dest.display());
        Ok(())
    }

    /// `$XDG_CONFIG_HOME` (user) or `$XDG_CONFIG_DIRS` (system) base directories.
    fn config_dirs(system: bool) -> Vec<PathBuf> {
        if system {
            list("XDG_CONFIG_DIRS", "/etc/xdg")
        } else {
            vec![home_subdir("XDG_CONFIG_HOME", ".config")]
        }
    }

    /// `$XDG_DATA_HOME` (user) or `$XDG_DATA_DIRS` (system) base directories.
    fn data_dirs(system: bool) -> Vec<PathBuf> {
        if system {
            list("XDG_DATA_DIRS", "/usr/share")
        } else {
            vec![home_subdir("XDG_DATA_HOME", ".local/share")]
        }
    }

    fn list(var_name: &str, default: &str) -> Vec<PathBuf> {
        var(var_name)
            .unwrap_or_else(|_| default.to_string())
            .split(':')
            .filter(|part| !part.is_empty())
            .map(PathBuf::from)
            .collect()
    }

    fn home_subdir(var_name: &str, suffix: &str) -> PathBuf {
        var_os(var_name)
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(suffix))
    }

    fn home() -> PathBuf {
        var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"))
    }
}
