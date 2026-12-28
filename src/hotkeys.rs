//! Configurable viewer hotkey handling supporting both Moonlight/Sunshine (`Ctrl+Alt+Shift+...`)
//! and Looking Glass (single escape key, e.g. `ScrollLock` or `F12`) styles.

use anyhow::{Result, bail};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use crate::window_event::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER};

/// Hold duration before a Looking Glass escape key reveals the hotkey cheatsheet overlay.
pub const ESCAPE_HOLD_CHEATSHEET_DELAY: Duration = Duration::from_millis(250);
/// Maximum tap duration for a bare escape-key tap to toggle input forwarding.
pub const ESCAPE_TAP_MAX_DURATION: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyStyle {
    Moonlight,
    LookingGlass,
    Both,
    None,
}

impl HotkeyStyle {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "moonlight" | "sunshine" | "chord" => Ok(Self::Moonlight),
            "looking-glass" | "looking_glass" | "lookingglass" | "lg" | "escape" => {
                Ok(Self::LookingGlass)
            }
            "both" | "all" => Ok(Self::Both),
            "none" | "off" | "disabled" => Ok(Self::None),
            other => bail!(
                "invalid --hotkey-style {other:?}; expected moonlight, looking-glass, both, or none"
            ),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Moonlight => "MOONLIGHT",
            Self::LookingGlass => "LOOKING GLASS",
            Self::Both => "MOONLIGHT + LOOKING GLASS",
            Self::None => "DISABLED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChordMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl Default for ChordMods {
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: true,
            super_key: false,
        }
    }
}

impl ChordMods {
    pub fn parse(raw: &str) -> Result<Option<Self>> {
        let trimmed = raw.trim().to_ascii_lowercase();
        if matches!(trimmed.as_str(), "none" | "off" | "disabled") {
            return Ok(None);
        }
        if trimmed.is_empty() {
            return Ok(Some(Self::default()));
        }
        let mut mods = Self {
            ctrl: false,
            alt: false,
            shift: false,
            super_key: false,
        };
        for part in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match part {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" | "mod1" => mods.alt = true,
                "shift" => mods.shift = true,
                "super" | "meta" | "win" | "mod4" => mods.super_key = true,
                other => bail!(
                    "invalid modifier {other:?} in --hotkey-chord; use ctrl, alt, shift, super, or none"
                ),
            }
        }
        if !mods.ctrl && !mods.alt && !mods.shift && !mods.super_key {
            bail!("--hotkey-chord must include at least one modifier or 'none'");
        }
        Ok(Some(mods))
    }

    pub fn matches_x11_state(self, state: u32) -> bool {
        let ctrl = (state & MOD_CTRL) != 0;
        let alt = (state & MOD_ALT) != 0;
        let shift = (state & MOD_SHIFT) != 0;
        let super_key = (state & MOD_SUPER) != 0;
        ctrl == self.ctrl && alt == self.alt && shift == self.shift && super_key == self.super_key
    }

    pub fn display(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.super_key {
            parts.push("Super");
        }
        parts.join("+")
    }

    /// Ordered X11 keysyms (`Control_L`, `Alt_L`, `Shift_L`, `Super_L`) for synthesizing this chord.
    pub fn modifier_keysyms(self) -> Vec<u64> {
        let mut syms = Vec::with_capacity(4);
        if self.ctrl {
            syms.push(0xffe3); // XK_Control_L
        }
        if self.alt {
            syms.push(0xffe9); // XK_Alt_L
        }
        if self.shift {
            syms.push(0xffe1); // XK_Shift_L
        }
        if self.super_key {
            syms.push(0xffeb); // XK_Super_L
        }
        syms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscapeKey {
    pub keysym: u64,
    pub label: &'static str,
}

impl EscapeKey {
    pub const SCROLL_LOCK: Self = Self {
        keysym: 0xff14,
        label: "ScrLk",
    };

    pub fn parse(raw: &str) -> Result<Option<Self>> {
        let lower = raw.trim().to_ascii_lowercase();
        let stripped = lower.strip_prefix("key_").unwrap_or(&lower);
        let norm: String = stripped
            .chars()
            .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
            .collect();
        match norm.as_str() {
            "none" | "off" | "disabled" => Ok(None),
            "" | "scrolllock" | "scrlk" => Ok(Some(Self::SCROLL_LOCK)),
            "f1" => Ok(Some(Self { keysym: 0xffbe, label: "F1" })),
            "f2" => Ok(Some(Self { keysym: 0xffbf, label: "F2" })),
            "f3" => Ok(Some(Self { keysym: 0xffc0, label: "F3" })),
            "f4" => Ok(Some(Self { keysym: 0xffc1, label: "F4" })),
            "f5" => Ok(Some(Self { keysym: 0xffc2, label: "F5" })),
            "f6" => Ok(Some(Self { keysym: 0xffc3, label: "F6" })),
            "f7" => Ok(Some(Self { keysym: 0xffc4, label: "F7" })),
            "f8" => Ok(Some(Self { keysym: 0xffc5, label: "F8" })),
            "f9" => Ok(Some(Self { keysym: 0xffc6, label: "F9" })),
            "f10" => Ok(Some(Self { keysym: 0xffc7, label: "F10" })),
            "f11" => Ok(Some(Self { keysym: 0xffc8, label: "F11" })),
            "f12" => Ok(Some(Self { keysym: 0xffc9, label: "F12" })),
            "rightctrl" | "rctrl" | "controlr" => Ok(Some(Self {
                keysym: 0xffe4,
                label: "RCtrl",
            })),
            "rightalt" | "ralt" | "altr" | "altgr" => Ok(Some(Self {
                keysym: 0xffea,
                label: "RAlt",
            })),
            "rightshift" | "rshift" | "shiftr" => Ok(Some(Self {
                keysym: 0xffe2,
                label: "RShift",
            })),
            "pause" | "break" => Ok(Some(Self {
                keysym: 0xff13,
                label: "Pause",
            })),
            "menu" => Ok(Some(Self {
                keysym: 0xff67,
                label: "Menu",
            })),
            "insert" | "ins" => Ok(Some(Self {
                keysym: 0xff63,
                label: "Ins",
            })),
            "capslock" | "caps" => Ok(Some(Self {
                keysym: 0xffe5,
                label: "CapsLock",
            })),
            other => bail!(
                "unsupported --escape-key {other:?}; use ScrollLock, F1..F12, RightCtrl, RightAlt, Pause, Menu, Insert, CapsLock, or none"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConfig {
    pub style: HotkeyStyle,
    pub chord: Option<ChordMods>,
    pub escape_key: Option<EscapeKey>,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            style: HotkeyStyle::Moonlight,
            chord: Some(ChordMods::default()),
            escape_key: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheatsheetEntry {
    pub label: String,
    pub shortcut: String,
    pub action: Option<HotkeyAction>,
}

/// A single locally reserved keybinding that can be synthesized and sent to the remote host
/// from the viewer's Send Reserved Key submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedKeyBinding {
    pub label: String,
    pub reserved_by: String,
    pub keysyms: Vec<u64>,
}

/// Canonical list of every unshifted key intercepted when combined with `HotkeyConfig::chord`.
/// Must stay in lockstep with `map_action_keysym` (enforced by unit test).
const CHORD_RESERVED_KEYS: &[(&str, u64, &str)] = &[
    ("F1", 0xffbe, "Switch Monitor 1"),
    ("F2", 0xffbf, "Switch Monitor 2"),
    ("F3", 0xffc0, "Switch Monitor 3"),
    ("F4", 0xffc1, "Switch Monitor 4"),
    ("F5", 0xffc2, "Switch Monitor 5"),
    ("F6", 0xffc3, "Switch Monitor 6"),
    ("F7", 0xffc4, "Switch Monitor 7"),
    ("F8", 0xffc5, "Switch Monitor 8"),
    ("F9", 0xffc6, "Switch Monitor 9"),
    ("F10", 0xffc7, "Switch Monitor 10"),
    ("F11", 0xffc8, "Switch Monitor 11"),
    ("F12", 0xffc9, "Switch Monitor 12"),
    ("1", 0x31, "Switch Monitor 1"),
    ("2", 0x32, "Switch Monitor 2"),
    ("3", 0x33, "Switch Monitor 3"),
    ("4", 0x34, "Switch Monitor 4"),
    ("5", 0x35, "Switch Monitor 5"),
    ("6", 0x36, "Switch Monitor 6"),
    ("7", 0x37, "Switch Monitor 7"),
    ("8", 0x38, "Switch Monitor 8"),
    ("9", 0x39, "Switch Monitor 9"),
    ("0", 0x30, "Full Layout (All)"),
    ("A", 0x61, "Full Layout (All)"),
    ("Tab", 0xff09, "Cycle Monitor"),
    ("[", 0x5b, "Previous Monitor"),
    ("]", 0x5d, "Next Monitor"),
    ("M", 0x6d, "Display Switcher"),
    ("X", 0x78, "Fullscreen Toggle"),
    ("F", 0x66, "Fullscreen Toggle"),
    ("Z", 0x7a, "Grab Input (Sys Keys)"),
    ("G", 0x67, "Grab Input (Sys Keys)"),
    ("I", 0x69, "Pause/Resume Input"),
    ("V", 0x76, "Send Clipboard Once"),
    ("C", 0x63, "Toggle Local->Remote Clip"),
    ("U", 0x75, "Toggle Mic -> Remote"),
    ("W", 0x77, "Toggle Webcam -> Remote"),
    ("H", 0x68, "Hotkey Cheatsheet"),
    ("/", 0x2f, "Hotkey Cheatsheet"),
    ("Q", 0x71, "Quit Viewer"),
];

/// Build the ordered remote `Input::Key` press-then-reverse-release sequence for a synthetic
/// chord or bare key (e.g. `[Ctrl down, Alt down, Shift down, F5 down, F5 up, Shift up, Alt up, Ctrl up]`).
pub fn synthetic_key_sequence(source: u64, keysyms: &[u64]) -> Vec<crate::protocol::Input> {
    let mut seq = Vec::with_capacity(keysyms.len() * 2);
    for &keysym in keysyms {
        seq.push(crate::protocol::Input::Key {
            source,
            keysym,
            down: true,
        });
    }
    for &keysym in keysyms.iter().rev() {
        seq.push(crate::protocol::Input::Key {
            source,
            keysym,
            down: false,
        });
    }
    seq
}

impl HotkeyConfig {
    /// Resolve CLI arguments + environment variables (`IROH_VIEW_HOTKEY_STYLE`,
    /// `IROH_VIEW_HOTKEY_CHORD`, `IROH_VIEW_ESCAPE_KEY`). Defaults to Moonlight (`Ctrl+Alt+Shift`).
    #[cfg(test)]
    pub fn resolve(
        style_arg: Option<&str>,
        chord_arg: Option<&str>,
        escape_arg: Option<&str>,
    ) -> Result<Self> {
        Self::resolve_with_config(style_arg, chord_arg, escape_arg, None, None, None)
    }

    /// Resolve hotkeys with precedence: CLI flags > environment variables (`IROH_VIEW_HOTKEY_STYLE`,
    /// `IROH_VIEW_HOTKEY_CHORD`, `IROH_VIEW_ESCAPE_KEY`) > config file > built-in defaults (Moonlight).
    pub fn resolve_with_config(
        style_arg: Option<&str>,
        chord_arg: Option<&str>,
        escape_arg: Option<&str>,
        cfg_style: Option<&str>,
        cfg_chord: Option<&str>,
        cfg_escape: Option<&str>,
    ) -> Result<Self> {
        let env_style = std::env::var("IROH_VIEW_HOTKEY_STYLE").ok();
        let env_chord = std::env::var("IROH_VIEW_HOTKEY_CHORD").ok();
        let env_escape = std::env::var("IROH_VIEW_ESCAPE_KEY").ok();
        Self::resolve_layers(
            style_arg,
            chord_arg,
            escape_arg,
            env_style.as_deref(),
            env_chord.as_deref(),
            env_escape.as_deref(),
            cfg_style,
            cfg_chord,
            cfg_escape,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_layers(
        style_arg: Option<&str>,
        chord_arg: Option<&str>,
        escape_arg: Option<&str>,
        env_style: Option<&str>,
        env_chord: Option<&str>,
        env_escape: Option<&str>,
        cfg_style: Option<&str>,
        cfg_chord: Option<&str>,
        cfg_escape: Option<&str>,
    ) -> Result<Self> {
        fn pick<'a>(
            cli: Option<&'a str>,
            env: Option<&'a str>,
            cfg: Option<&'a str>,
        ) -> (Option<&'a str>, u8) {
            if let Some(v) = cli {
                (Some(v), 3)
            } else if let Some(v) = env {
                (Some(v), 2)
            } else if let Some(v) = cfg {
                (Some(v), 1)
            } else {
                (None, 0)
            }
        }
        let (style_raw, style_level) = pick(style_arg, env_style, cfg_style);
        let (chord_raw, chord_level) = pick(chord_arg, env_chord, cfg_chord);
        let (escape_raw, escape_level) = pick(escape_arg, env_escape, cfg_escape);

        let style = HotkeyStyle::parse(style_raw.unwrap_or("moonlight"))?;

        let chord = match style {
            HotkeyStyle::None => None,
            HotkeyStyle::LookingGlass => match chord_raw {
                Some(raw) if chord_level >= style_level => ChordMods::parse(raw)?,
                _ => None,
            },
            HotkeyStyle::Moonlight | HotkeyStyle::Both => match chord_raw {
                Some(raw) => ChordMods::parse(raw)?,
                None => Some(ChordMods::default()),
            },
        };

        let escape_key = match style {
            HotkeyStyle::None => None,
            HotkeyStyle::Moonlight => match escape_raw {
                Some(raw) if escape_level >= style_level => EscapeKey::parse(raw)?,
                _ => None,
            },
            HotkeyStyle::LookingGlass | HotkeyStyle::Both => match escape_raw {
                Some(raw) => EscapeKey::parse(raw)?,
                None => Some(EscapeKey::SCROLL_LOCK),
            },
        };

        let effective_style = match (chord.is_some(), escape_key.is_some()) {
            (true, true) => HotkeyStyle::Both,
            (true, false) => HotkeyStyle::Moonlight,
            (false, true) => HotkeyStyle::LookingGlass,
            (false, false) => HotkeyStyle::None,
        };
        Ok(Self {
            style: effective_style,
            chord,
            escape_key,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.chord.is_some() || self.escape_key.is_some()
    }

    /// Short human-readable label for the active grab/ungrab hotkey (for toast prompts).
    pub fn grab_shortcut_hint(&self) -> String {
        match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => format!("{}+Z or Tap {}", c.display(), e.label),
            (Some(c), None) => format!("{}+Z", c.display()),
            (None, Some(e)) => format!("Tap {}", e.label),
            (None, None) => "disabled".into(),
        }
    }

    /// Short human-readable label for the active display-switcher hotkey (for toast prompts).
    pub fn switcher_shortcut_hint(&self) -> String {
        match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => format!("{}+M or {}+M", c.display(), e.label),
            (Some(c), None) => format!("{}+M", c.display()),
            (None, Some(e)) => format!("{}+M", e.label),
            (None, None) => "disabled".into(),
        }
    }

    /// Short human-readable label for the active microphone toggle hotkey (for toast prompts).
    pub fn mic_shortcut_hint(&self) -> Option<String> {
        match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => Some(format!("{}+U or {}+U", c.display(), e.label)),
            (Some(c), None) => Some(format!("{}+U", c.display())),
            (None, Some(e)) => Some(format!("{}+U", e.label)),
            (None, None) => None,
        }
    }

    /// Short human-readable label for the active webcam toggle hotkey (for toast prompts).
    pub fn webcam_shortcut_hint(&self) -> Option<String> {
        match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => Some(format!("{}+W or {}+W", c.display(), e.label)),
            (Some(c), None) => Some(format!("{}+W", c.display())),
            (None, Some(e)) => Some(format!("{}+W", e.label)),
            (None, None) => None,
        }
    }

    /// Short human-readable label for the active two-way clipboard toggle hotkey (for toast prompts).
    pub fn clipboard_toggle_shortcut_hint(&self) -> Option<String> {
        match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => Some(format!("{}+C or {}+C", c.display(), e.label)),
            (Some(c), None) => Some(format!("{}+C", c.display())),
            (None, Some(e)) => Some(format!("{}+C", e.label)),
            (None, None) => None,
        }
    }

    /// Return structured `(label, shortcut, optional direct action)` entries for the searchable
    /// hotkey cheatsheet modal.
    pub fn cheatsheet_entries(&self) -> Vec<CheatsheetEntry> {
        let mut rows = Vec::new();
        let fmt = |chord_key: &str, lg_key: &str| -> String {
            match (self.chord, self.escape_key) {
                (Some(c), Some(e)) => {
                    format!("{}+{chord_key}  |  {}+{lg_key}", c.display(), e.label)
                }
                (Some(c), None) => format!("{}+{chord_key}", c.display()),
                (None, Some(e)) => format!("{}+{lg_key}", e.label),
                (None, None) => "Disabled".into(),
            }
        };
        let mut push = |label: &str, shortcut: String, action: Option<HotkeyAction>| {
            rows.push(CheatsheetEntry {
                label: label.into(),
                shortcut,
                action,
            });
        };
        push("Switch Monitor 1..N", fmt("F1-F12 / 1-9", "1-9 / F1-F12"), None);
        push(
            "Full Layout (All)",
            fmt("0 / A", "0 / A"),
            Some(HotkeyAction::SwitchLayout),
        );
        push(
            "Cycle Monitor",
            fmt("Tab / [ / ]", "Tab / [ / ]"),
            Some(HotkeyAction::CycleMonitor(1)),
        );
        push(
            "Display Switcher",
            fmt("M", "M"),
            Some(HotkeyAction::ToggleSwitcher),
        );
        push(
            "Fullscreen Toggle",
            fmt("X / F", "F / X"),
            Some(HotkeyAction::ToggleFullscreen),
        );
        let grab_bind = match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => {
                format!("{}+Z / G  |  Tap {} / {}+Z", c.display(), e.label, e.label)
            }
            (Some(c), None) => format!("{}+Z / G", c.display()),
            (None, Some(e)) => format!("Tap {} / {}+Z / G", e.label, e.label),
            (None, None) => "Disabled".into(),
        };
        push("Grab Input (Sys Keys)", grab_bind, Some(HotkeyAction::ToggleGrab));
        push(
            "Pause/Resume Input",
            fmt("I", "I"),
            Some(HotkeyAction::ToggleInput),
        );
        push(
            "Send Clipboard Once",
            fmt("V", "V"),
            Some(HotkeyAction::SendClipboardOnce),
        );
        push(
            "Toggle Local->Remote Clip",
            fmt("C", "C"),
            Some(HotkeyAction::ToggleClipboardSend),
        );
        push(
            "Toggle Mic -> Remote",
            fmt("U", "U"),
            Some(HotkeyAction::ToggleMic),
        );
        push(
            "Toggle Webcam -> Remote",
            fmt("W", "W"),
            Some(HotkeyAction::ToggleWebcam),
        );
        let help_bind = match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => {
                format!("{}+H / /  |  Hold {}", c.display(), e.label)
            }
            (Some(c), None) => format!("{}+H / /", c.display()),
            (None, Some(e)) => format!("Hold {} / {}+H", e.label, e.label),
            (None, None) => "Disabled".into(),
        };
        push(
            "Hotkey Cheatsheet",
            help_bind,
            Some(HotkeyAction::ToggleCheatsheet),
        );
        if self.is_enabled() {
            push(
                "Send Reserved Key -> Remote",
                "Submenu [Enter]".into(),
                Some(HotkeyAction::OpenSendKeys),
            );
        }
        if let Some(c) = self.chord {
            push(
                "Zoom Screen (Layout)",
                format!("{}+Click", c.display()),
                None,
            );
        }
        push("Quit Viewer", fmt("Q", "Q"), Some(HotkeyAction::Quit));
        rows
    }

    /// Return every individual keybinding reserved by this configuration so the user can send any
    /// intercepted shortcut to the remote host from the Send Reserved Key submenu.
    pub fn reserved_key_bindings(&self) -> Vec<ReservedKeyBinding> {
        let mut out = Vec::new();
        if let Some(esc) = self.escape_key {
            out.push(ReservedKeyBinding {
                label: esc.label.to_owned(),
                reserved_by: "Escape Key (Tap Grab / Hold Help)".into(),
                keysyms: vec![esc.keysym],
            });
        }
        if let Some(chord) = self.chord {
            let prefix = chord.display();
            let mod_syms = chord.modifier_keysyms();
            for &(key_label, keysym, reserved_by) in CHORD_RESERVED_KEYS {
                let mut keysyms = Vec::with_capacity(mod_syms.len() + 1);
                keysyms.extend_from_slice(&mod_syms);
                keysyms.push(keysym);
                out.push(ReservedKeyBinding {
                    label: format!("{prefix}+{key_label}"),
                    reserved_by: reserved_by.to_owned(),
                    keysyms,
                });
            }
        }
        out
    }

    /// Filter reserved keybindings by case-insensitive whitespace-separated tokens matching the
    /// shortcut label, reserved-by description, or common punctuation aliases (`slash`, `bracket`).
    pub fn filtered_reserved_key_bindings(&self, query: &str) -> Vec<ReservedKeyBinding> {
        let entries = self.reserved_key_bindings();
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return entries;
        }
        entries
            .into_iter()
            .filter(|entry| {
                let label = entry.label.to_ascii_lowercase();
                let reserved = entry.reserved_by.to_ascii_lowercase();
                let alias = if label.ends_with("+/") {
                    "slash ?"
                } else if label.ends_with("+[") || label.ends_with("+]") {
                    "bracket"
                } else {
                    ""
                };
                tokens
                    .iter()
                    .all(|tok| label.contains(tok) || reserved.contains(tok) || alias.contains(tok))
            })
            .collect()
    }

    /// Filter cheatsheet entries by case-insensitive whitespace-separated tokens matching either
    /// the action label or the shortcut text.
    pub fn filtered_cheatsheet_entries(&self, query: &str) -> Vec<CheatsheetEntry> {
        let entries = self.cheatsheet_entries();
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return entries;
        }
        entries
            .into_iter()
            .filter(|entry| {
                let label = entry.label.to_ascii_lowercase();
                let shortcut = entry.shortcut.to_ascii_lowercase();
                tokens
                    .iter()
                    .all(|tok| label.contains(tok) || shortcut.contains(tok))
            })
            .collect()
    }

    /// Compact 2-line summary shown while connecting and briefly after the first remote frame.
    pub fn compact_cheatsheet_lines(&self) -> Vec<String> {
        match (self.chord, self.escape_key) {
            (Some(c), Some(e)) => {
                let p = c.display();
                vec![
                    format!(
                        "{p} (or {}):  [1-9/F1-F12] Screen   [0] Full Layout   [M] Switcher",
                        e.label
                    ),
                    format!(
                        "[X] Fullscreen   [Z / Tap {}] Grab   [V/C] Clip   [U] Mic   [W] Cam   [H] Help",
                        e.label
                    ),
                ]
            }
            (Some(c), None) => {
                let p = c.display();
                vec![
                    format!("{p}:  [F1-F12 / 1-9] Screen   [0] Layout   [M] Switcher"),
                    "[X] Fullscreen   [Z] Grab   [V/C] Clip   [U] Mic   [W] Cam   [H] Help".into(),
                ]
            }
            (None, Some(e)) => {
                let k = e.label;
                vec![
                    format!("{k}:  [1-9 / F1-F12] Screen   [0] Layout   [M] Switcher"),
                    format!(
                        "[F] Fullscreen   [Tap {k}] Grab   [V/C] Clip   [U] Mic   [W] Cam   [Hold {k}] Help"
                    ),
                ]
            }
            (None, None) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SwitchMonitor(usize),
    SwitchLayout,
    CycleMonitor(i32),
    ToggleSwitcher,
    ToggleCheatsheet,
    OpenSendKeys,
    ToggleFullscreen,
    ToggleGrab,
    ToggleInput,
    ToggleClipboardSend,
    SendClipboardOnce,
    ToggleMic,
    ToggleWebcam,
    Quit,
}

pub struct HotkeyState {
    pub config: HotkeyConfig,
    escape_down_since: Option<Instant>,
    escape_combo_used: bool,
    swallowed_keycodes: HashSet<u32>,
}

impl HotkeyState {
    pub fn new(config: HotkeyConfig) -> Self {
        Self {
            config,
            escape_down_since: None,
            escape_combo_used: false,
            swallowed_keycodes: HashSet::new(),
        }
    }

    /// Reset transient held-key state (e.g. on `FocusOut`).
    pub fn reset(&mut self) {
        self.escape_down_since = None;
        self.escape_combo_used = false;
        self.swallowed_keycodes.clear();
    }

    /// Record a keycode whose upcoming `KeyRelease` should be swallowed (e.g. `Enter` closing a
    /// modal overlay) so it never leaks to the remote host.
    pub fn swallow_keycode(&mut self, keycode: u32) {
        if keycode != 0 {
            self.swallowed_keycodes.insert(keycode);
        }
    }

    /// True when the Looking Glass escape key has been held long enough to show the cheatsheet.
    pub fn hold_cheatsheet_active(&self) -> bool {
        self.escape_down_since.is_some_and(|t| {
            !self.escape_combo_used && t.elapsed() >= ESCAPE_HOLD_CHEATSHEET_DELAY
        })
    }

    /// Time until `hold_cheatsheet_active()` transitions from false to true, if an escape key is held.
    pub fn next_hold_deadline(&self) -> Option<Duration> {
        let since = self.escape_down_since?;
        if self.escape_combo_used {
            return None;
        }
        let elapsed = since.elapsed();
        (elapsed < ESCAPE_HOLD_CHEATSHEET_DELAY)
            .then_some(ESCAPE_HOLD_CHEATSHEET_DELAY - elapsed)
    }

    /// True if a `ButtonPress` with X11 modifier `state` triggers `Chord+Click` monitor zoom.
    pub fn is_chord_click(&self, state: u32) -> bool {
        self.config
            .chord
            .is_some_and(|chord| chord.matches_x11_state(state))
    }

    /// Process a viewer key event. Returns `(consumed, Option<HotkeyAction>)`.
    /// When `consumed` is true, the event must NOT be forwarded to the remote host.
    pub fn handle_key(
        &mut self,
        keysym: u64,
        keycode: u32,
        state: u32,
        pressed: bool,
    ) -> (bool, Option<HotkeyAction>) {
        // 1. Swallow matching KeyRelease for any hotkey we consumed on KeyPress.
        if !pressed && self.swallowed_keycodes.remove(&keycode) {
            return (true, None);
        }

        // 2. Looking Glass single escape key (tap = toggle input, hold = cheatsheet, +key = action).
        if let Some(esc) = self.config.escape_key {
            if keysym == esc.keysym {
                if pressed {
                    if self.escape_down_since.is_none() {
                        self.escape_down_since = Some(Instant::now());
                        self.escape_combo_used = false;
                    }
                    return (true, None);
                } else {
                    let action = if let Some(since) = self.escape_down_since.take() {
                        if !self.escape_combo_used && since.elapsed() <= ESCAPE_TAP_MAX_DURATION {
                            Some(HotkeyAction::ToggleGrab)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    self.escape_combo_used = false;
                    return (true, action);
                }
            }
            if pressed && self.escape_down_since.is_some() {
                if let Some(action) = map_action_keysym(keysym, (state & MOD_SHIFT) != 0) {
                    self.escape_combo_used = true;
                    self.swallowed_keycodes.insert(keycode);
                    return (true, Some(action));
                }
                // Swallow unknown keys while escape key is held so stray presses don't leak.
                self.swallowed_keycodes.insert(keycode);
                return (true, None);
            }
        }

        // 3. Moonlight/Sunshine chord (default Ctrl+Alt+Shift + key).
        if pressed
            && let Some(chord) = self.config.chord
            && chord.matches_x11_state(state)
            && let Some(action) = map_action_keysym(keysym, false)
        {
            self.swallowed_keycodes.insert(keycode);
            return (true, Some(action));
        }

        (false, None)
    }
}

/// Map an unshifted X11 keysym (level 0) to a viewer `HotkeyAction`.
pub fn map_action_keysym(keysym: u64, reverse_tab: bool) -> Option<HotkeyAction> {
    match keysym {
        // F1..F12 (Sunshine monitor switching: 0xffbe..=0xffc9)
        0xffbe..=0xffc9 => Some(HotkeyAction::SwitchMonitor((keysym - 0xffbe) as usize)),
        // Digits 1..9 (0x31..=0x39)
        0x31..=0x39 => Some(HotkeyAction::SwitchMonitor((keysym - 0x31) as usize)),
        // 0 or A/a -> Full multi-monitor layout
        0x30 | 0x41 | 0x61 => Some(HotkeyAction::SwitchLayout),
        // Tab / Iso_Left_Tab / [ / ] -> Cycle monitors
        0xff09 => Some(HotkeyAction::CycleMonitor(if reverse_tab { -1 } else { 1 })),
        0xfe20 => Some(HotkeyAction::CycleMonitor(-1)),
        0x5d | 0x7d => Some(HotkeyAction::CycleMonitor(1)),  // ] or }
        0x5b | 0x7b => Some(HotkeyAction::CycleMonitor(-1)), // [ or {
        // M/m -> Visual spatial monitor switcher
        0x4d | 0x6d => Some(HotkeyAction::ToggleSwitcher),
        // H/h or ? or / -> Hotkey cheatsheet
        0x48 | 0x68 | 0x3f | 0x2f => Some(HotkeyAction::ToggleCheatsheet),
        // X/x (Moonlight) or F/f (Looking Glass) -> Toggle fullscreen
        0x58 | 0x78 | 0x46 | 0x66 => Some(HotkeyAction::ToggleFullscreen),
        // Z/z (Moonlight) or G/g -> Toggle X11 keyboard+pointer grab (system keys -> remote)
        0x5a | 0x7a | 0x47 | 0x67 => Some(HotkeyAction::ToggleGrab),
        // I/i -> Pause/resume remote input forwarding
        0x49 | 0x69 => Some(HotkeyAction::ToggleInput),
        // C/c -> Toggle local->remote clipboard sync (opt-in per session)
        0x43 | 0x63 => Some(HotkeyAction::ToggleClipboardSend),
        // V/v -> One-shot send local clipboard text to remote
        0x56 | 0x76 => Some(HotkeyAction::SendClipboardOnce),
        // U/u -> Toggle opt-in viewer microphone -> remote virtual microphone
        0x55 | 0x75 => Some(HotkeyAction::ToggleMic),
        // W/w -> Toggle opt-in viewer webcam -> remote virtual webcam
        0x57 | 0x77 => Some(HotkeyAction::ToggleWebcam),
        // Q/q -> Quit viewer
        0x51 | 0x71 => Some(HotkeyAction::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_moonlight_chord() {
        let cfg = HotkeyConfig::resolve(None, None, None).unwrap();
        assert_eq!(cfg.style, HotkeyStyle::Moonlight);
        assert_eq!(cfg.chord, Some(ChordMods::default()));
        assert_eq!(cfg.escape_key, None);
    }

    #[test]
    fn resolves_looking_glass_and_both_and_explicit_escape_key() {
        let lg = HotkeyConfig::resolve(Some("looking-glass"), None, None).unwrap();
        assert_eq!(lg.style, HotkeyStyle::LookingGlass);
        assert_eq!(lg.chord, None);
        assert_eq!(lg.escape_key, Some(EscapeKey::SCROLL_LOCK));

        let both = HotkeyConfig::resolve(Some("both"), Some("ctrl+alt"), Some("KEY_F12")).unwrap();
        assert_eq!(both.style, HotkeyStyle::Both);
        assert_eq!(
            both.chord,
            Some(ChordMods {
                ctrl: true,
                alt: true,
                shift: false,
                super_key: false,
            })
        );
        assert_eq!(both.escape_key.unwrap().label, "F12");

        // Passing --escape-key F12 with default style enables both cleanly.
        let implicit_both = HotkeyConfig::resolve(None, None, Some("F12")).unwrap();
        assert_eq!(implicit_both.style, HotkeyStyle::Both);
        assert_eq!(implicit_both.escape_key.unwrap().label, "F12");
    }

    #[test]
    fn moonlight_chord_switches_monitors_layout_fullscreen_and_swallows_release() {
        let mut state = HotkeyState::new(HotkeyConfig::default());
        let mods = MOD_CTRL | MOD_ALT | MOD_SHIFT;

        // Ctrl+Alt+Shift+F2 -> monitor index 1
        assert_eq!(
            state.handle_key(0xffbf, 68, mods, true),
            (true, Some(HotkeyAction::SwitchMonitor(1)))
        );
        // Matching KeyRelease is swallowed even after modifiers are released.
        assert_eq!(state.handle_key(0xffbf, 68, 0, false), (true, None));

        // Ctrl+Alt+Shift+0 -> full layout
        assert_eq!(
            state.handle_key(0x30, 19, mods, true),
            (true, Some(HotkeyAction::SwitchLayout))
        );
        assert_eq!(state.handle_key(0x30, 19, 0, false), (true, None));

        // Ctrl+Alt+Shift+X -> fullscreen
        assert_eq!(
            state.handle_key(0x78, 53, mods, true),
            (true, Some(HotkeyAction::ToggleFullscreen))
        );

        // Ctrl+Alt+Shift+Z -> grab/ungrab input (Moonlight convention)
        assert_eq!(
            state.handle_key(0x7a, 52, mods, true),
            (true, Some(HotkeyAction::ToggleGrab))
        );

        // Ctrl+Alt+Shift+I -> pause/resume input forwarding
        assert_eq!(
            state.handle_key(0x69, 31, mods, true),
            (true, Some(HotkeyAction::ToggleInput))
        );

        // Ctrl+Alt+Shift+C -> toggle local->remote clipboard sync (opt-in per session)
        assert_eq!(
            state.handle_key(0x63, 54, mods, true),
            (true, Some(HotkeyAction::ToggleClipboardSend))
        );

        // Ctrl+Alt+Shift+V -> one-shot send local clipboard to remote
        assert_eq!(
            state.handle_key(0x76, 55, mods, true),
            (true, Some(HotkeyAction::SendClipboardOnce))
        );

        // Ctrl+Alt+Shift+U -> toggle opt-in viewer microphone -> remote virtual mic
        assert_eq!(
            state.handle_key(0x75, 30, mods, true),
            (true, Some(HotkeyAction::ToggleMic))
        );

        // Ctrl+Alt+Shift+W -> toggle opt-in viewer webcam -> remote virtual webcam
        assert_eq!(
            state.handle_key(0x77, 25, mods, true),
            (true, Some(HotkeyAction::ToggleWebcam))
        );

        // Plain X without chord passes through to remote host.
        assert_eq!(state.handle_key(0x78, 53, 0, true), (false, None));
    }

    #[test]
    fn looking_glass_escape_key_supports_tap_combo_and_hold() {
        let cfg = HotkeyConfig::resolve(Some("looking-glass"), None, Some("F12")).unwrap();
        assert_eq!(cfg.grab_shortcut_hint(), "Tap F12");
        let f12 = cfg.escape_key.unwrap().keysym;
        let mut state = HotkeyState::new(cfg);

        // Tap F12 -> ToggleGrab (Looking Glass capture toggle)
        assert_eq!(state.handle_key(f12, 96, 0, true), (true, None));
        assert_eq!(
            state.handle_key(f12, 96, 0, false),
            (true, Some(HotkeyAction::ToggleGrab))
        );

        // F12 + M -> ToggleSwitcher, and releasing F12 does NOT also toggle input.
        assert_eq!(state.handle_key(f12, 96, 0, true), (true, None));
        assert_eq!(
            state.handle_key(0x6d, 58, 0, true),
            (true, Some(HotkeyAction::ToggleSwitcher))
        );
        assert_eq!(state.handle_key(0x6d, 58, 0, false), (true, None));
        assert_eq!(state.handle_key(f12, 96, 0, false), (true, None));
    }

    #[test]
    fn hotkey_precedence_is_cli_over_env_over_config() {
        // Config alone applies looking-glass + F12.
        let from_cfg = HotkeyConfig::resolve_layers(
            None,
            None,
            None,
            None,
            None,
            None,
            Some("looking-glass"),
            None,
            Some("F12"),
        )
        .unwrap();
        assert_eq!(from_cfg.style, HotkeyStyle::LookingGlass);
        assert_eq!(from_cfg.escape_key.unwrap().label, "F12");

        // Env overrides config style & escape key.
        let from_env = HotkeyConfig::resolve_layers(
            None,
            None,
            None,
            Some("both"),
            Some("ctrl+alt"),
            Some("Pause"),
            Some("looking-glass"),
            Some("super+shift"),
            Some("F12"),
        )
        .unwrap();
        assert_eq!(from_env.style, HotkeyStyle::Both);
        assert_eq!(from_env.chord.unwrap().display(), "Ctrl+Alt");
        assert_eq!(from_env.escape_key.unwrap().label, "Pause");

        // CLI overrides both env and config (without needing `--escape-key none`).
        let from_cli = HotkeyConfig::resolve_layers(
            Some("moonlight"),
            Some("super+shift"),
            None,
            Some("both"),
            Some("ctrl+alt"),
            Some("Pause"),
            Some("looking-glass"),
            None,
            Some("F12"),
        )
        .unwrap();
        assert_eq!(from_cli.style, HotkeyStyle::Moonlight);
        assert_eq!(from_cli.chord.unwrap().display(), "Shift+Super");
        assert_eq!(from_cli.escape_key, None);

        // `--hotkey-style looking-glass` ignores lower-priority config chord.
        let lg_cli = HotkeyConfig::resolve_layers(
            Some("looking-glass"),
            None,
            None,
            None,
            None,
            None,
            Some("moonlight"),
            Some("ctrl+alt"),
            None,
        )
        .unwrap();
        assert_eq!(lg_cli.style, HotkeyStyle::LookingGlass);
        assert_eq!(lg_cli.chord, None);
        assert_eq!(lg_cli.escape_key, Some(EscapeKey::SCROLL_LOCK));
    }

    #[test]
    fn cheatsheet_filter_matches_labels_and_shortcuts_case_insensitively() {
        let cfg = HotkeyConfig::default();
        let all = cfg.cheatsheet_entries();
        assert_eq!(cfg.filtered_cheatsheet_entries("").len(), all.len());
        assert_eq!(cfg.filtered_cheatsheet_entries("   ").len(), all.len());

        let mic = cfg.filtered_cheatsheet_entries("MIC");
        assert_eq!(mic.len(), 1);
        assert_eq!(mic[0].action, Some(HotkeyAction::ToggleMic));

        let cam = cfg.filtered_cheatsheet_entries("webcam");
        assert_eq!(cam.len(), 1);
        assert_eq!(cam[0].action, Some(HotkeyAction::ToggleWebcam));

        // Multi-token filter across label + shortcut.
        let clip_once = cfg.filtered_cheatsheet_entries("clip v");
        assert_eq!(clip_once.len(), 1);
        assert_eq!(clip_once[0].action, Some(HotkeyAction::SendClipboardOnce));

        // Shortcut-only match.
        let by_key = cfg.filtered_cheatsheet_entries("f1-f12");
        assert_eq!(by_key.len(), 1);
        assert!(by_key[0].label.contains("Switch Monitor"));

        assert!(cfg.filtered_cheatsheet_entries("nonexistent-xyz").is_empty());
    }

    #[test]
    fn reserved_key_bindings_cover_every_intercepted_key_and_map_to_evdev() {
        let cfg = HotkeyConfig::default();
        let bindings = cfg.reserved_key_bindings();
        assert_eq!(bindings.len(), CHORD_RESERVED_KEYS.len());

        // Every listed reserved key must actually be intercepted by map_action_keysym and
        // translatable to evdev for Wayland/uinput hosts.
        for &(_, keysym, _) in CHORD_RESERVED_KEYS {
            assert!(
                map_action_keysym(keysym, false).is_some(),
                "CHORD_RESERVED_KEYS contains unreserved keysym 0x{keysym:x}"
            );
            #[cfg(unix)]
            assert!(
                crate::uinput::keysym_to_evdev(keysym).is_some(),
                "reserved keysym 0x{keysym:x} missing from uinput::keysym_to_evdev"
            );
            assert!(
                crate::win32_keymap::keysym_to_win32(keysym).is_some(),
                "reserved keysym 0x{keysym:x} missing from win32_keymap::keysym_to_win32"
            );
        }
        for sym in ChordMods::default().modifier_keysyms() {
            #[cfg(unix)]
            assert!(crate::uinput::keysym_to_evdev(sym).is_some());
            assert!(crate::win32_keymap::keysym_to_win32(sym).is_some());
        }

        // Reverse check: every canonical keysym accepted by map_action_keysym must appear in
        // CHORD_RESERVED_KEYS so new hotkeys can never be omitted from the send submenu.
        let listed: HashSet<u64> = CHORD_RESERVED_KEYS.iter().map(|&(_, sym, _)| sym).collect();
        let canonical = |sym: u64| -> u64 {
            match sym {
                0x41..=0x5a => sym + 32, // uppercase -> lowercase
                0xfe20 => 0xff09,        // ISO_Left_Tab -> Tab
                0x7b => 0x5b,            // { -> [
                0x7d => 0x5d,            // } -> ]
                0x3f => 0x2f,            // ? -> /
                other => other,
            }
        };
        for sym in (0x20u64..=0x7e)
            .chain(0xffbe..=0xffc9)
            .chain([0xff09, 0xfe20])
        {
            if map_action_keysym(sym, false).is_some() {
                let canon = canonical(sym);
                assert!(
                    listed.contains(&canon),
                    "intercepted keysym 0x{sym:x} (canonical 0x{canon:x}) missing from CHORD_RESERVED_KEYS"
                );
            }
        }

        // Both mode includes the bare Looking Glass escape key plus all chord bindings.
        let both = HotkeyConfig::resolve(Some("both"), None, Some("F12")).unwrap();
        let both_bindings = both.reserved_key_bindings();
        assert_eq!(both_bindings.len(), CHORD_RESERVED_KEYS.len() + 1);
        assert_eq!(both_bindings[0].label, "F12");
        assert_eq!(both_bindings[0].keysyms, vec![0xffc9]);

        // Filter supports key names, action words, and slash alias.
        assert_eq!(cfg.filtered_reserved_key_bindings("f5").len(), 1);
        assert_eq!(cfg.filtered_reserved_key_bindings("slash")[0].label, "Ctrl+Alt+Shift+/");
        assert_eq!(cfg.filtered_reserved_key_bindings("fullscreen").len(), 2);

        // Synthetic sequence presses modifiers+target in order, then releases in reverse order.
        let f5 = &cfg.filtered_reserved_key_bindings("f5")[0];
        let seq: Vec<(u64, u64, bool)> = synthetic_key_sequence(42, &f5.keysyms)
            .into_iter()
            .map(|ev| match ev {
                crate::protocol::Input::Key {
                    source,
                    keysym,
                    down,
                } => (source, keysym, down),
                other => panic!("unexpected input event: {other:?}"),
            })
            .collect();
        assert_eq!(
            seq,
            vec![
                (42, 0xffe3, true),
                (42, 0xffe9, true),
                (42, 0xffe1, true),
                (42, 0xffc2, true),
                (42, 0xffc2, false),
                (42, 0xffe1, false),
                (42, 0xffe9, false),
                (42, 0xffe3, false),
            ]
        );
    }

    #[test]
    fn mic_and_clipboard_shortcut_hints_adapt_to_active_hotkey_style() {
        let ml = HotkeyConfig::resolve(Some("moonlight"), None, None).unwrap();
        assert_eq!(ml.mic_shortcut_hint().as_deref(), Some("Ctrl+Alt+Shift+U"));
        assert_eq!(
            ml.webcam_shortcut_hint().as_deref(),
            Some("Ctrl+Alt+Shift+W")
        );
        assert_eq!(
            ml.clipboard_toggle_shortcut_hint().as_deref(),
            Some("Ctrl+Alt+Shift+C")
        );

        let lg = HotkeyConfig::resolve(Some("looking-glass"), None, Some("F12")).unwrap();
        assert_eq!(lg.mic_shortcut_hint().as_deref(), Some("F12+U"));
        assert_eq!(lg.webcam_shortcut_hint().as_deref(), Some("F12+W"));
        assert_eq!(lg.clipboard_toggle_shortcut_hint().as_deref(), Some("F12+C"));

        let both = HotkeyConfig::resolve(Some("both"), Some("super+alt"), Some("F12")).unwrap();
        assert_eq!(
            both.mic_shortcut_hint().as_deref(),
            Some("Alt+Super+U or F12+U")
        );
        assert_eq!(
            both.webcam_shortcut_hint().as_deref(),
            Some("Alt+Super+W or F12+W")
        );
        assert_eq!(
            both.clipboard_toggle_shortcut_hint().as_deref(),
            Some("Alt+Super+C or F12+C")
        );

        let none = HotkeyConfig::resolve(Some("none"), None, None).unwrap();
        assert_eq!(none.mic_shortcut_hint(), None);
        assert_eq!(none.webcam_shortcut_hint(), None);
        assert_eq!(none.clipboard_toggle_shortcut_hint(), None);
    }
}
