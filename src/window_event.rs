use crate::protocol::TouchPhase;

/// X11-compatible modifier masks expected by `crate::hotkeys` across all viewer backends
/// (X11, Wayland, and Win32).
pub const MOD_SHIFT: u32 = 1 << 0;
pub const MOD_CTRL: u32 = 1 << 2;
pub const MOD_ALT: u32 = 1 << 3;
pub const MOD_SUPER: u32 = 1 << 6;

/// Platform-independent viewer window event emitted by X11 (`GlWindow`), native Wayland
/// (`WaylandWindow`), and Windows (`Win32Window`) backends.
#[derive(Clone, Debug)]
pub enum WindowEvent {
    Close,
    Expose,
    Configure,
    Unmap,
    /// Emitted when window visibility changes (e.g. minimized, switched workspace, fully obscured,
    /// or Wayland `xdg_toplevel::suspended`).
    Visibility(bool),
    FocusIn,
    FocusOut {
        synthetic_grab: bool,
    },
    Enter,
    Leave,
    Motion {
        x: i32,
        y: i32,
    },
    Button {
        button: u32,
        down: bool,
        x: i32,
        y: i32,
        state: u32,
    },
    Key {
        keysym: u64,
        keycode: u32,
        state: u32,
        down: bool,
        time: u32,
    },
    Touch {
        id: i32,
        phase: TouchPhase,
        x: i32,
        y: i32,
        major: Option<u32>,
        minor: Option<u32>,
        orientation: Option<i32>,
        pressure: Option<u16>,
    },
}
