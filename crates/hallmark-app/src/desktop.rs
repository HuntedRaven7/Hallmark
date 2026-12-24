//! Linux desktop integration and cross-platform window chrome capabilities (M7, issue #139).
//!
//! Hallmark follows GTK/gsettings and the XDG desktop portal on Linux when `System` theme mode is
//! active, and uses the credential and file-dialog stack already provided by Rune (ADR 0003) rather
//! than adding platform crates. Everything here is capability-gated: headless runs, missing D-Bus
//! sessions and unsupported platforms degrade to an explicit status message instead of failing or
//! painting controls the window manager does not offer.

use std::fmt;
use std::process::Command as ProcessCommand;
use std::sync::OnceLock;

use rune::{Chord, ChordKey, ChordMod, FileDialogOptions, FileDialogResult, Tx};

use crate::State;
use crate::command::Command;
use crate::theme::{self, Accent, ThemeColor, ThemeMode};

/// Operating system family used for window chrome and desktop integration decisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OsFamily {
    Linux,
    #[default]
    MacOS,
    Windows,
    Other,
}

impl OsFamily {
    /// Detects the current target OS at compile time.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOS
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }

    /// Human-readable name for settings and diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Linux => "Linux",
            Self::MacOS => "macOS",
            Self::Windows => "Windows",
            Self::Other => "Other",
        }
    }
}

impl fmt::Display for OsFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Result of probing the OS credential store (Secret Service on Linux, Keychain on macOS,
/// Credential Manager on Windows) behind ADR 0003's `OsCredentialStore`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KeyringStatus {
    /// Not probed yet (unit tests and headless captures).
    #[default]
    Unknown,
    /// Persistent native keyring is reachable.
    SystemKeyring,
    /// Native keyring could not be reached; forge tokens live in memory for this session.
    MemoryFallback(String),
    /// Headless or `RUNE_CREDENTIALS=memory` selected an in-memory store.
    HeadlessMemory,
}

impl KeyringStatus {
    /// Short status line for the Settings panel.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Unknown => "Keyring: not probed".to_owned(),
            Self::SystemKeyring => "Keyring: system secret service".to_owned(),
            Self::MemoryFallback(detail) => {
                format!("Keyring: unavailable ({detail}); session memory only")
            }
            Self::HeadlessMemory => "Keyring: in-memory (headless)".to_owned(),
        }
    }
}

/// Probes Rune's system credential store once per process, off the frame loop.
///
/// Headless runs and `RUNE_CREDENTIALS=memory` never touch D-Bus/Keychain/Credential Manager.
#[must_use]
pub fn probe_keyring(headless: bool) -> KeyringStatus {
    if headless
        || std::env::var("RUNE_CREDENTIALS")
            .ok()
            .is_some_and(|value| value.eq_ignore_ascii_case("memory"))
    {
        return KeyringStatus::HeadlessMemory;
    }
    static PROBE: OnceLock<KeyringStatus> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            use hallmark_forge::credentials::{
                CredentialBackend, CredentialStore, OsCredentialStore,
            };
            let store = OsCredentialStore::system();
            match store.backend() {
                CredentialBackend::SystemKeyring => KeyringStatus::SystemKeyring,
                CredentialBackend::MemoryFallback | CredentialBackend::InMemory => {
                    KeyringStatus::MemoryFallback("fallback to memory".to_owned())
                }
            }
        })
        .clone()
}

/// GTK/gsettings and XDG portal inputs observed on Linux.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxDesktop {
    /// Raw `color-scheme` value (`prefer-dark`, `default`, `prefer-light`) when available.
    pub color_scheme: Option<String>,
    /// Raw `gtk-theme` / `GTK_THEME` name when available (e.g. `Yaru-purple-dark`).
    pub gtk_theme: Option<String>,
    /// Accent resolved from the GTK theme name or XDG portal accent-color.
    pub accent: Option<Accent>,
    /// Whether the desktop requests a High Contrast theme.
    pub high_contrast: bool,
    /// Light/dark preference resolved from the desktop, `None` when unreported.
    pub dark: Option<bool>,
}

impl LinuxDesktop {
    /// Short human-readable summary for the Settings panel.
    #[must_use]
    pub fn summary(&self) -> String {
        let scheme = self.color_scheme.as_deref().unwrap_or("default");
        let theme = self.gtk_theme.as_deref().unwrap_or("unset");
        let accent = self
            .accent
            .map_or_else(|| "default".to_owned(), |a| a.name().to_owned());
        format!(
            "GTK: {theme} · {scheme} · accent {accent}{}",
            if self.high_contrast {
                " · High Contrast"
            } else {
                ""
            }
        )
    }
}

/// Maps a Yaru GTK theme name (for example `Yaru-blue-dark` or `Yaru-HighContrast`) to its
/// [`Accent`] hue, if the name carries one.
#[must_use]
pub fn accent_from_gtk_theme(theme: &str) -> Option<Accent> {
    let lower = theme.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    for token in &tokens {
        let accent = match *token {
            "orange" => Accent::UbuntuOrange,
            "bark" => Accent::Bark,
            "sage" => Accent::Sage,
            "olive" => Accent::Olive,
            "viridian" => Accent::Viridian,
            "prussian" | "prussiangreen" => Accent::PrussianGreen,
            "blue" => Accent::Blue,
            "purple" => Accent::Purple,
            "magenta" => Accent::Magenta,
            "red" => Accent::Red,
            "yellow" => Accent::Yellow,
            "brown" | "warty" | "wartybrown" => Accent::WartyBrown,
            _ => continue,
        };
        return Some(accent);
    }
    if lower.contains("orange") {
        Some(Accent::UbuntuOrange)
    } else {
        None
    }
}

/// Parses an accent name (`blue`, `prussian_green`, `ubuntu_orange`) or `#RRGGBB` sRGB value
/// into the nearest Yaru [`Accent`].
#[must_use]
pub fn parse_accent_override(value: &str) -> Option<Accent> {
    let trimmed = value.trim();
    let normalized = trimmed.to_ascii_lowercase().replace(['-', ' '], "_");
    if let Some(accent) = Accent::ALL.into_iter().find(|accent| {
        accent.name().to_ascii_lowercase().replace(' ', "_") == normalized
            || format!("{accent:?}").to_ascii_lowercase() == normalized
    }) {
        return Some(accent);
    }
    let rgb: (u8, u8, u8) = trimmed.parse::<ThemeColor>().ok()?.rgb();
    Some(nearest_yaru_accent(rgb))
}

/// Maps an sRGB triple (such as the XDG portal `accent-color`) to the closest Yaru accent hue
/// using weighted perceptual RGB distance.
#[must_use]
pub fn nearest_yaru_accent(rgb: (u8, u8, u8)) -> Accent {
    let distance = |candidate: Accent| -> i32 {
        let (r, g, b) = candidate.base_color().rgb();
        let dr = i32::from(r) - i32::from(rgb.0);
        let dg = i32::from(g) - i32::from(rgb.1);
        let db = i32::from(b) - i32::from(rgb.2);
        2 * dr * dr + 4 * dg * dg + 3 * db * db
    };
    Accent::ALL
        .into_iter()
        .min_by_key(|accent| distance(*accent))
        .unwrap_or_default()
}

/// Interprets a `gtk-theme` name for polarity, High Contrast and accent hue.
#[must_use]
pub fn parse_gtk_theme(theme: &str) -> (Option<bool>, bool, Option<Accent>) {
    let lower = theme.to_ascii_lowercase();
    let high_contrast = lower.contains("highcontrast")
        || lower.contains("high_contrast")
        || lower.contains("high contrast");
    let dark = if lower.contains("dark") {
        Some(true)
    } else if lower.contains("light") {
        Some(false)
    } else {
        None
    };
    (dark, high_contrast, accent_from_gtk_theme(&lower))
}

/// Interprets an XDG/GSettings `color-scheme` value.
#[must_use]
pub fn parse_color_scheme(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "prefer-dark" | "dark" | "1" => Some(true),
        "prefer-light" | "light" | "default" | "0" => Some(false),
        _ => None,
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Reads a GTK/gsettings key on Linux without touching the D-Bus session when none is available.
#[must_use]
pub fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    if !cfg!(target_os = "linux") || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        return None;
    }
    let output = ProcessCommand::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value = text.trim().trim_matches(['\'', '"']);
    (!value.is_empty()).then(|| value.to_owned())
}

/// Pure detection of Linux desktop preferences from environment lookups and gsettings reads.
///
/// `HALLMARK_SYSTEM_DARK`, `HALLMARK_COLOR_SCHEME`, `HALLMARK_SYSTEM_ACCENT`,
/// `HALLMARK_GTK_THEME` and `HALLMARK_SYSTEM_HIGH_CONTRAST` override the desktop so headless E2E
/// captures can exercise the same code paths on every OS.
#[must_use]
pub fn detect_linux_desktop(
    lookup: impl Fn(&str) -> Option<String>,
    gsettings: impl Fn(&str, &str) -> Option<String>,
) -> LinuxDesktop {
    let color_scheme = lookup("HALLMARK_COLOR_SCHEME")
        .or_else(|| gsettings("org.gnome.desktop.interface", "color-scheme"));
    let gtk_theme = lookup("HALLMARK_GTK_THEME")
        .or_else(|| lookup("GTK_THEME"))
        .or_else(|| gsettings("org.gnome.desktop.interface", "gtk-theme"));
    let (gtk_dark, gtk_hc, gtk_accent) = gtk_theme
        .as_deref()
        .map_or((None, false, None), parse_gtk_theme);
    let scheme_dark = color_scheme.as_deref().and_then(parse_color_scheme);
    let prefer_dark = gsettings(
        "org.gnome.desktop.interface",
        "gtk-application-prefer-dark-theme",
    )
    .and_then(|value| parse_bool(&value));
    let mut dark = scheme_dark.or(prefer_dark).or(gtk_dark);
    if let Some(env_dark) = lookup("HALLMARK_SYSTEM_DARK").and_then(|value| parse_bool(&value)) {
        dark = Some(env_dark);
    }
    let high_contrast = lookup("HALLMARK_SYSTEM_HIGH_CONTRAST")
        .and_then(|value| parse_bool(&value))
        .unwrap_or(gtk_hc);
    let accent = lookup("HALLMARK_SYSTEM_ACCENT")
        .and_then(|value| parse_accent_override(&value))
        .or(gtk_accent);
    LinuxDesktop {
        color_scheme,
        gtk_theme,
        accent,
        high_contrast,
        dark,
    }
}

/// Resolved OS theme preference `(dark, accent, high_contrast)` consumed by `ThemeState`.
#[must_use]
pub fn detect_os_theme_preference() -> (bool, Option<Accent>, bool) {
    if cfg!(target_os = "linux") {
        let mut desktop = detect_linux_desktop(|key| std::env::var(key).ok(), gsettings_get);
        let dark = theme::system_dark_from_env(|key| std::env::var(key).ok())
            .or(desktop.dark)
            .unwrap_or(false);
        if desktop.accent.is_none() && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            // Rune reads `org.freedesktop.appearance accent-color` from the XDG Settings portal.
            let hex = rune::system_accent().accent(dark).hex();
            if let Ok(color) = hex.parse::<ThemeColor>() {
                desktop.accent = Some(nearest_yaru_accent(color.rgb()));
            }
        }
        (dark, desktop.accent, desktop.high_contrast)
    } else {
        let dark = theme::detect_system_dark();
        let accent = std::env::var("HALLMARK_SYSTEM_ACCENT")
            .ok()
            .and_then(|value| parse_accent_override(&value));
        let high_contrast = std::env::var("HALLMARK_SYSTEM_HIGH_CONTRAST")
            .ok()
            .and_then(|value| parse_bool(&value))
            .unwrap_or(false);
        (dark, accent, high_contrast)
    }
}

/// Live desktop integration state stored on [`State::desktop`].
#[derive(Clone, Debug)]
pub struct DesktopState {
    /// Current OS family.
    pub os: OsFamily,
    /// Keyring availability (probed once at startup for windowed runs).
    pub keyring: KeyringStatus,
    /// Whether Rune's native/portal file chooser is available (`Tx::open_file`).
    pub file_dialogs: bool,
    /// Whether a Linux D-Bus session is present for the XDG desktop portal / Secret Service.
    pub portal: bool,
    /// Detected Linux GTK/gsettings inputs (empty on other OSes).
    pub linux: LinuxDesktop,
}

impl Default for DesktopState {
    fn default() -> Self {
        let os = OsFamily::current();
        Self {
            os,
            keyring: KeyringStatus::Unknown,
            file_dialogs: cfg!(any(
                target_os = "linux",
                target_os = "macos",
                target_os = "windows"
            )),
            portal: cfg!(target_os = "linux")
                && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some(),
            linux: if os == OsFamily::Linux {
                detect_linux_desktop(|key| std::env::var(key).ok(), gsettings_get)
            } else {
                LinuxDesktop::default()
            },
        }
    }
}

impl DesktopState {
    /// Where the window's caption controls come from on this window.
    #[must_use]
    pub fn window_controls_label(&self, native_controls: bool) -> &'static str {
        if native_controls {
            match self.os {
                OsFamily::Linux => "Rune client-side frame (desktop button layout)",
                OsFamily::MacOS => "macOS traffic lights",
                OsFamily::Windows => "Windows caption buttons",
                OsFamily::Other => "OS window controls",
            }
        } else if self.os == OsFamily::Linux {
            "In-app Ubuntu headerbar controls"
        } else {
            "Server-side decorations"
        }
    }

    /// Single-line summary for the headerbar's accessibility help.
    #[must_use]
    pub fn summary(&self, native_controls: bool) -> String {
        self.summary_lines(native_controls).join(" · ")
    }

    /// Short, non-wrapping lines for the Settings panel (each fits the main pane width).
    #[must_use]
    pub fn summary_lines(&self, native_controls: bool) -> Vec<String> {
        let mut lines = vec![
            format!(
                "Desktop: {} · Window controls: {}",
                self.os.label(),
                self.window_controls_label(native_controls)
            ),
            self.keyring.label(),
            if self.file_dialogs {
                "File chooser: native / portal".to_owned()
            } else {
                "File chooser: unavailable".to_owned()
            },
        ];
        if self.os == OsFamily::Linux {
            lines.push(self.linux.summary());
        }
        lines
    }
}

/// The three desktop-integration commands added to `shell::default_commands()`.
#[must_use]
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "desktop.open_repository",
            title: "Open repository…",
            category: "Desktop",
            chord: Chord::new(ChordKey::Char('o')).with(ChordMod::Primary),
            run: open_repository,
        },
        Command {
            id: "desktop.follow_system",
            title: "Follow system theme",
            category: "Desktop",
            chord: Chord::new(ChordKey::Char('y'))
                .with(ChordMod::Primary)
                .with(ChordMod::Alt),
            run: follow_system,
        },
        Command {
            id: "desktop.mixed_theme",
            title: "Use Yaru Mixed theme",
            category: "Desktop",
            chord: Chord::new(ChordKey::Char('v'))
                .with(ChordMod::Alt)
                .with(ChordMod::Shift),
            run: mixed_theme,
        },
    ]
}

/// Opens a repository through Rune's native / XDG desktop portal file chooser.
///
/// Capability-gated: headless captures and platforms without a path picker report an explicit
/// status message instead of requesting a dialog that cannot appear.
fn open_repository(s: &mut State, tx: &mut Tx) {
    if s.headless || !s.desktop.file_dialogs {
        s.set_status("File chooser unavailable in headless mode");
        return;
    }
    s.workspace_bar.close_menus();
    let options = FileDialogOptions {
        title: "Open repository".to_owned(),
        confirm_label: Some("Open".to_owned()),
        ..FileDialogOptions::default()
    };
    tx.open_file(
        options,
        |st: &mut State, result: FileDialogResult, _: &mut Tx| match result {
            Ok(Some(path)) => {
                let headless = st.headless;
                let waker = st.waker.clone();
                let desktop = st.desktop.clone();
                match State::open_repo(&path) {
                    Ok(mut opened) => {
                        opened.headless = headless;
                        opened.waker = waker;
                        opened.desktop = desktop;
                        opened.set_status(format!(
                            "Opened repository: {}",
                            opened.workspace_bar.repo_name
                        ));
                        *st = opened;
                    }
                    Err(err) => {
                        st.set_status(format!("Could not open {}: {err}", path.display()));
                    }
                }
            }
            Ok(None) => st.set_status("Open repository cancelled"),
            Err(err) => st.set_status(format!("File chooser unavailable: {err}")),
        },
    );
    s.set_status("Choose a repository folder");
}

fn follow_system(s: &mut State, _tx: &mut Tx) {
    if s.headless {
        s.theme.set_mode_ephemeral(ThemeMode::System);
    } else {
        s.theme.set_mode(ThemeMode::System);
    }
    s.theme.sync_desktop_preferences();
    let desktop = s.desktop.summary(true);
    s.set_status(format!("{} · {}", s.theme.status_message(), desktop));
}

fn mixed_theme(s: &mut State, _tx: &mut Tx) {
    if s.headless {
        s.theme.set_mode_ephemeral(ThemeMode::Mixed);
    } else {
        s.theme.set_mode(ThemeMode::Mixed);
    }
    s.set_status(s.theme.status_message());
}

/// Whether the titlebar has OS/Rune-drawn caption controls rather than in-app fallback buttons.
#[must_use]
pub fn has_native_controls(cx: &rune::Cx<State>) -> bool {
    let insets = cx.chrome_insets();
    insets.height > 0.0
        || insets.leading > 0.0
        || insets.trailing > 0.0
        || cx.decoration_mode() == rune::DecorationMode::Server
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell;
    use std::collections::BTreeMap;

    #[test]
    fn gtk_theme_names_map_to_accent_polarity_and_high_contrast() {
        assert_eq!(
            parse_gtk_theme("Yaru-purple-dark"),
            (Some(true), false, Some(Accent::Purple))
        );
        assert_eq!(
            parse_gtk_theme("Yaru-blue"),
            (None, false, Some(Accent::Blue))
        );
        assert_eq!(parse_gtk_theme("Yaru-HighContrast"), (None, true, None));
        assert_eq!(
            parse_gtk_theme("Yaru-HighContrast-Dark"),
            (Some(true), true, None)
        );
        assert_eq!(parse_gtk_theme("Yaru"), (None, false, None));
        assert_eq!(
            parse_gtk_theme("Yaru-prussian-green-light"),
            (Some(false), false, Some(Accent::PrussianGreen))
        );
        assert_eq!(
            parse_gtk_theme("Yaru-wartybrown"),
            (None, false, Some(Accent::WartyBrown))
        );
    }

    #[test]
    fn accent_overrides_accept_yaru_names_and_hex_colors() {
        assert_eq!(parse_accent_override("blue"), Some(Accent::Blue));
        assert_eq!(
            parse_accent_override("Prussian Green"),
            Some(Accent::PrussianGreen)
        );
        assert_eq!(
            parse_accent_override("ubuntu_orange"),
            Some(Accent::UbuntuOrange)
        );
        assert_eq!(parse_accent_override("#0073E5"), Some(Accent::Blue));
        assert_eq!(parse_accent_override("#E95420"), Some(Accent::UbuntuOrange));
        assert_eq!(parse_accent_override("not-a-color"), None);
        assert_eq!(nearest_yaru_accent((0x00, 0x73, 0xE5)), Accent::Blue);
    }

    #[test]
    fn linux_detection_respects_env_overrides_and_gsettings_fallbacks() {
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let mut settings: BTreeMap<(&'static str, &'static str), String> = BTreeMap::new();
        settings.insert(
            ("org.gnome.desktop.interface", "color-scheme"),
            "'prefer-dark'".to_owned(),
        );
        settings.insert(
            ("org.gnome.desktop.interface", "gtk-theme"),
            "'Yaru-sage-dark'".to_owned(),
        );
        let detected = detect_linux_desktop(
            |key| env.get(key).cloned(),
            |schema, key| settings.get(&(schema, key)).cloned(),
        );
        assert_eq!(detected.dark, Some(true));
        assert_eq!(detected.accent, Some(Accent::Sage));
        assert!(!detected.high_contrast);

        env.insert("HALLMARK_SYSTEM_ACCENT".into(), "purple".into());
        env.insert("HALLMARK_SYSTEM_HIGH_CONTRAST".into(), "true".into());
        env.insert("HALLMARK_SYSTEM_DARK".into(), "false".into());
        let overridden = detect_linux_desktop(
            |key| env.get(key).cloned(),
            |schema, key| settings.get(&(schema, key)).cloned(),
        );
        assert_eq!(overridden.dark, Some(false));
        assert_eq!(overridden.accent, Some(Accent::Purple));
        assert!(overridden.high_contrast);

        env.insert("HALLMARK_SYSTEM_ACCENT".into(), "#E95420".into());
        assert_eq!(
            detect_linux_desktop(
                |key| env.get(key).cloned(),
                |schema, key| settings.get(&(schema, key)).cloned(),
            )
            .accent,
            Some(Accent::UbuntuOrange)
        );
    }

    #[test]
    fn desktop_commands_are_conflict_free_and_capability_gated() {
        let registry = crate::command::CommandRegistry::new(shell::default_commands())
            .expect("built-in commands");
        for platform in [
            rune::KeyPlatform::Linux,
            rune::KeyPlatform::Mac,
            rune::KeyPlatform::Windows,
        ] {
            assert!(
                registry.conflicts(platform).is_empty(),
                "key conflict on {platform:?}: {:?}",
                registry.conflicts(platform)
            );
        }
        for id in [
            "desktop.open_repository",
            "desktop.follow_system",
            "desktop.mixed_theme",
        ] {
            assert!(registry.get(id).is_some(), "missing command {id}");
        }
        let mut state = State {
            headless: true,
            ..State::default()
        };
        state.desktop.file_dialogs = false;
        let mut rt = shell::headless_runtime(state);
        shell::execute(
            &mut rt.state,
            &mut rune::Tx::default(),
            "desktop.open_repository",
        );
        assert_eq!(rt.state.status, "File chooser unavailable in headless mode");
    }
}
