//! Loading and validating settings configurations.

use std::env::{current_dir, var, var_os};
use std::ffi::OsString;
use std::fs::read_to_string;
use std::path::{Path, PathBuf};
use std::result::Result as StdResult;

use anyhow::Result;
use gpui::Rgba;
use serde::de::Error as DeserializeError;
use serde::{Deserialize, Deserializer};

/// Default settings filename.
pub(crate) const SETTINGS_FILENAME: &str = "terminalle.yaml";

#[cfg(not(target_os = "macos"))]
/// Default font for the terminal window.
const DEFAULT_FONT: &str = "monospace 13";
#[cfg(target_os = "macos")]
/// Default font for the terminal window.
const DEFAULT_FONT: &str = "Menlo 13";
/// Default background opacity for the terminal window.
const DEFAULT_OPACITY: f32 = 0.75;
/// The set of valid lengths for the colors array setting.
const VALID_COLOR_COUNTS: [usize; 4] = [8, 16, 232, 256];
/// Default color scheme:
/// Solarized Dark with pure black background and brighter high-intensity black.
const DEFAULT_COLORS: [&str; 16] = [
    "#000000", // black
    "#dc322f", // red
    "#859900", // green
    "#b58900", // yellow
    "#268bd2", // blue
    "#d33682", // magenta
    "#2aa198", // cyan
    "#eee8d5", // white
    // High-intensity.
    "#4e4e61", // black
    "#cb4b16", // red
    "#586e75", // green
    "#657b83", // yellow
    "#839496", // blue
    "#6c71c4", // magenta
    "#93a1a1", // cyan
    "#fdf6e3", // white
];

/// Normalized settings configuration.
///
/// Deserialization returns an error if the settings are invalid.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Settings {
    /// Path to shell binary, for example `/bin/bash`.
    pub(crate) shell: String,

    /// Initial home directory, for example `/home/willie`.
    pub(crate) home: String,

    /// Font description string.
    pub(crate) font: String,

    /// Color palette.
    ///
    /// Must have length either 8, 16, 232, or 256:
    /// - first 8 are the main colors
    /// - next 8 are the bright colors
    /// - next 216 are the 6x6x6 color cube
    /// - next 24 are grayscale
    ///
    /// Each color must be a valid RGB hex string.
    #[serde(deserialize_with = "deserialize_colors")]
    pub(crate) colors: Vec<Rgba>,

    /// Window opacity between 0.0 and 1.0 or 0 and 100.
    #[serde(deserialize_with = "deserialize_opacity")]
    pub(crate) opacity: f32,

    /// Whether to automatically hide the window when it loses keyboard focus.
    pub(crate) autohide: bool,

    /// Whether to enable recommended hardwired tmux shortcuts.
    pub(crate) tmux: bool,
}

/// Either an integer or a floating-point number that can be deserialized as a setting
/// (i.e. opacity).
#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Integer(u64),
    Float(f64),
}

impl Settings {
    /// Return normalized settings loaded from a YAML file,
    /// or the defaults if the file is missing.
    pub(crate) fn load(path: Option<&Path>) -> Result<Self> {
        let path = path.map_or_else(settings_path, Path::to_path_buf);
        let Ok(contents) = read_to_string(path) else {
            return Ok(Self::default());
        };

        Self::from_yaml_str(&contents)
    }

    /// Return normalized settings loaded from a YAML string.
    fn from_yaml_str(contents: &str) -> Result<Self> {
        Ok(yaml_serde::from_str(contents)?)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shell: var("SHELL").unwrap_or_else(|_| String::from("/bin/sh")),
            home: current_dir()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| String::from(".")),
            font: String::from(DEFAULT_FONT),
            colors: DEFAULT_COLORS
                .iter()
                .map(|color| Rgba::try_from(*color).expect("default colors must be valid RGB hex"))
                .collect(),
            opacity: DEFAULT_OPACITY,
            autohide: true,
            tmux: false,
        }
    }
}

/// Deserialize the array of color strings as [`Rgba`] values.
fn deserialize_colors<'a, D>(deserializer: D) -> StdResult<Vec<Rgba>, D::Error>
where
    D: Deserializer<'a>,
{
    let colors = Vec::<String>::deserialize(deserializer)?;
    if !VALID_COLOR_COUNTS.contains(&colors.len()) {
        return Err(DeserializeError::custom(format!(
            "Length of colors array ({}) must be one of {:?}",
            colors.len(),
            VALID_COLOR_COUNTS,
        )));
    }
    colors
        .into_iter()
        .map(|color| Rgba::try_from(color.as_str()))
        .collect::<Result<Vec<_>>>()
        .map_err(DeserializeError::custom)
}

/// Deserialize the window opacity setting,
/// which may either be a floating point number between 0.0 and 1.0,
/// or any integer between 0 and 100 (percent).
fn deserialize_opacity<'a, D>(deserializer: D) -> StdResult<f32, D::Error>
where
    D: Deserializer<'a>,
{
    match Number::deserialize(deserializer)? {
        Number::Integer(value) => {
            if value <= 100 {
                Ok(value as f32 / 100.0)
            } else {
                Err(DeserializeError::custom("Opacity must be at most 100"))
            }
        }
        Number::Float(value) => {
            if value.is_finite() && (0.0..=1.0).contains(&value) {
                Ok(value as f32)
            } else {
                Err(DeserializeError::custom(
                    "Opacity must be between 0.0 and 1.0",
                ))
            }
        }
    }
}

/// Return the path to the settings file according to the host's environment.
/// This can be expressed in Bash as `${XDG_CONFIG_HOME:-${HOME}/.config}/terminalle.yaml`.
fn settings_path() -> PathBuf {
    settings_path_from_env(var_os("XDG_CONFIG_HOME"), var_os("HOME"))
}

/// Helper method (factored out for testing purposes) to calculate [`settings_path`].
fn settings_path_from_env(xdg_config_home: Option<OsString>, home: Option<OsString>) -> PathBuf {
    xdg_config_home
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(home.unwrap_or_else(|| OsString::from("~"))).join(".config")
        })
        .join(SETTINGS_FILENAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsString;

    use gpui::rgba;

    #[test]
    fn falls_back_to_defaults_for_missing_settings_file() {
        unsafe {
            std::env::set_var(
                "XDG_CONFIG_HOME",
                "/path/to/a/terminalle/settings/file/that/shorly/does/not/exist/on/any/system",
            );
        }

        let missing = Settings::load(None).unwrap();
        assert_eq!(missing, Settings::default());
    }

    #[test]
    fn load_settings_from_yaml() {
        let settings = Settings::from_yaml_str(
            r##"
shell: "python"
home: "/root"
font: "Source Code Pro 13"
colors:
  - "#123"
  - "#11223344"
  - "#808080"
  - "#ff8000"
  - "#ff7f003f"
  - "#859900"
  - "#2aa198"
  - "#fdf6e3"
opacity: 75
autohide: true
tmux: false
"##,
        )
        .unwrap();

        assert_eq!(settings.shell, String::from("python"));
        assert_eq!(settings.home, String::from("/root"));
        assert_eq!(settings.font, "Source Code Pro 13");
        assert_eq!(settings.opacity, 0.75);
        assert!(settings.autohide);
        assert!(!settings.tmux);

        assert_eq!(settings.colors[0], rgba(0x112233ff));
        assert_eq!(settings.colors[1], rgba(0x11223344));
        assert_eq!(settings.colors[2], rgba(0x808080ff));
        assert_eq!(settings.colors[3], rgba(0xff8000ff));
        assert_eq!(settings.colors[4], rgba(0xff7f003f));
        assert_eq!(settings.colors[5], rgba(0x859900ff));
        assert_eq!(settings.colors[6], rgba(0x2aa198ff));
        assert_eq!(settings.colors[7], rgba(0xfdf6e3ff));
    }

    #[test]
    fn load_settings_defaults() {
        let settings = Settings::from_yaml_str(
            r##"
tmux: true
"##,
        )
        .unwrap();

        let defaults = Settings::default();
        assert_eq!(settings.shell, defaults.shell);
        assert_eq!(settings.home, defaults.home);
        assert_eq!(settings.font, defaults.font);
        assert_eq!(settings.opacity, defaults.opacity);
        assert_eq!(settings.autohide, defaults.autohide);
        assert!(settings.tmux);

        assert_eq!(settings.colors, defaults.colors);
    }

    #[test]
    fn rejects_invalid_mapping_values() {
        assert!(Settings::from_yaml_str("surprise: true").is_err());
        assert!(Settings::from_yaml_str("[1, 2, 3]").is_err());
        assert!(Settings::from_yaml_str("colors: ['#000000']").is_err());
        assert!(Settings::from_yaml_str("opacity: 101").is_err());
        assert!(Settings::from_yaml_str("tmux: yes").is_err());
    }

    #[test]
    fn settings_path_prefers_xdg_config_home() {
        assert_eq!(
            settings_path_from_env(
                Some(OsString::from("/tmp/config")),
                Some(OsString::from("/home/willie")),
            ),
            PathBuf::from("/tmp/config/terminalle.yaml"),
        );
    }

    #[test]
    fn settings_path_falls_back_to_home_config() {
        assert_eq!(
            settings_path_from_env(None, Some(OsString::from("/home/willie"))),
            PathBuf::from("/home/willie/.config/terminalle.yaml"),
        );
    }

    #[test]
    fn settings_path_matches_python_home_default() {
        assert_eq!(
            settings_path_from_env(None, None),
            PathBuf::from("~/.config/terminalle.yaml"),
        );
    }
}
