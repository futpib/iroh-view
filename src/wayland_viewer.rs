pub use crate::window_event::WindowEvent;
use crate::{
    graphics::Egl,
    protocol::TouchPhase,
    window_event::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER},
};
use anyhow::{Result, bail, ensure};
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::OnceLock,
};

// ============================================================================
// Dynamic libwayland-client, libwayland-egl, and libxkbcommon bindings
// ============================================================================

const WL_MARSHAL_FLAG_DESTROY: u32 = 1 << 0;

#[repr(C)]
struct WlArray {
    size: usize,
    alloc: usize,
    data: *mut c_void,
}

const XDG_TOPLEVEL_STATE_SUSPENDED: u32 = 9;

#[repr(C)]
struct WlMessage {
    name: *const c_char,
    signature: *const c_char,
    types: *const *const WlInterface,
}

#[repr(C)]
struct WlInterface {
    name: *const c_char,
    version: c_int,
    method_count: c_int,
    methods: *const WlMessage,
    event_count: c_int,
    events: *const WlMessage,
}

unsafe impl Sync for WlMessage {}
unsafe impl Sync for WlInterface {}

#[repr(C)]
#[derive(Copy, Clone)]
union WlArg {
    i: i32,
    u: u32,
    f: i32,
    s: *const c_char,
    o: *mut c_void,
    n: u32,
    a: *mut c_void,
    h: i32,
}

#[repr(C)]
struct WlRegistryListener {
    global: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const c_char, u32)>,
    global_remove: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
}

#[repr(C)]
struct WlSurfaceListener {
    enter: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>,
    leave: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>,
    preferred_buffer_scale: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32)>,
    preferred_buffer_transform: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
}

#[repr(C)]
struct WlSeatListener {
    capabilities: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
    name: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char)>,
}

#[repr(C)]
struct WlPointerListener {
    enter: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, i32, i32)>,
    leave: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void)>,
    motion: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32, i32)>,
    button: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32, u32)>,
    axis: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, i32)>,
    frame: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    axis_source: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
    axis_stop: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32)>,
    axis_discrete: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32)>,
    axis_value120: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32)>,
    axis_relative_direction: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32)>,
    warp: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32)>,
}

#[repr(C)]
struct WlKeyboardListener {
    keymap: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32, u32)>,
    enter: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *mut c_void)>,
    leave: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void)>,
    key: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32, u32)>,
    modifiers: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, u32)>,
    repeat_info: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32)>,
}

#[repr(C)]
struct WlTouchListener {
    down: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, *mut c_void, i32, i32, i32)>,
    up: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, i32)>,
    motion: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32, i32, i32)>,
    frame: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    cancel: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    shape: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, i32)>,
    orientation: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32)>,
}

#[repr(C)]
struct XdgWmBaseListener {
    ping: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
}

#[repr(C)]
struct XdgSurfaceListener {
    configure: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
}

#[repr(C)]
struct XdgToplevelListener {
    configure: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, *mut c_void)>,
    close: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    configure_bounds: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32)>,
    wm_capabilities: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>,
}

#[repr(C)]
struct ZxdgDecorationListener {
    configure: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
}

#[repr(C)]
struct FractionalScaleListener {
    preferred_scale: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32)>,
}

#[repr(C)]
struct ShortcutsInhibitorListener {
    active: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    inactive: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
}

// ============================================================================
// Static Wayland extension wl_interface descriptors
// ============================================================================

#[repr(transparent)]
struct SyncTypes<const N: usize>([*const WlInterface; N]);
unsafe impl<const N: usize> Sync for SyncTypes<N> {}

static NULL_TYPES: SyncTypes<4> = SyncTypes([ptr::null(); 4]);

// xdg_toplevel
static XDG_TOPLEVEL_METHODS: [WlMessage; 14] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_parent".as_ptr(), signature: c"?o".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_title".as_ptr(), signature: c"s".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_app_id".as_ptr(), signature: c"s".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"show_window_menu".as_ptr(), signature: c"ouii".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"move".as_ptr(), signature: c"ou".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"resize".as_ptr(), signature: c"ouu".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_max_size".as_ptr(), signature: c"ii".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_min_size".as_ptr(), signature: c"ii".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_maximized".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"unset_maximized".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_fullscreen".as_ptr(), signature: c"?o".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"unset_fullscreen".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_minimized".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static XDG_TOPLEVEL_EVENTS: [WlMessage; 4] = [
    WlMessage { name: c"configure".as_ptr(), signature: c"iia".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"close".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"configure_bounds".as_ptr(), signature: c"4ii".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"wm_capabilities".as_ptr(), signature: c"5a".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static XDG_TOPLEVEL_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_toplevel".as_ptr(),
    version: 6,
    method_count: XDG_TOPLEVEL_METHODS.len() as c_int,
    methods: XDG_TOPLEVEL_METHODS.as_ptr(),
    event_count: XDG_TOPLEVEL_EVENTS.len() as c_int,
    events: XDG_TOPLEVEL_EVENTS.as_ptr(),
};

// xdg_surface
static XDG_SURFACE_GET_TOPLEVEL_TYPES: SyncTypes<1> = SyncTypes([&XDG_TOPLEVEL_INTERFACE]);
static XDG_SURFACE_METHODS: [WlMessage; 5] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_toplevel".as_ptr(), signature: c"n".as_ptr(), types: XDG_SURFACE_GET_TOPLEVEL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_popup".as_ptr(), signature: c"n?oo".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_window_geometry".as_ptr(), signature: c"iiii".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"ack_configure".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static XDG_SURFACE_EVENTS: [WlMessage; 1] = [
    WlMessage { name: c"configure".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static XDG_SURFACE_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_surface".as_ptr(),
    version: 6,
    method_count: XDG_SURFACE_METHODS.len() as c_int,
    methods: XDG_SURFACE_METHODS.as_ptr(),
    event_count: XDG_SURFACE_EVENTS.len() as c_int,
    events: XDG_SURFACE_EVENTS.as_ptr(),
};

// xdg_wm_base
static XDG_WM_BASE_GET_SURFACE_TYPES: SyncTypes<2> = SyncTypes([&XDG_SURFACE_INTERFACE, ptr::null()]);
static XDG_WM_BASE_METHODS: [WlMessage; 4] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"create_positioner".as_ptr(), signature: c"n".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_xdg_surface".as_ptr(), signature: c"no".as_ptr(), types: XDG_WM_BASE_GET_SURFACE_TYPES.0.as_ptr() },
    WlMessage { name: c"pong".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static XDG_WM_BASE_EVENTS: [WlMessage; 1] = [
    WlMessage { name: c"ping".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static XDG_WM_BASE_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_wm_base".as_ptr(),
    version: 6,
    method_count: XDG_WM_BASE_METHODS.len() as c_int,
    methods: XDG_WM_BASE_METHODS.as_ptr(),
    event_count: XDG_WM_BASE_EVENTS.len() as c_int,
    events: XDG_WM_BASE_EVENTS.as_ptr(),
};

// zxdg_toplevel_decoration_v1 & zxdg_decoration_manager_v1
static ZXDG_DECORATION_METHODS: [WlMessage; 3] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_mode".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"unset_mode".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static ZXDG_DECORATION_EVENTS: [WlMessage; 1] = [
    WlMessage { name: c"configure".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static ZXDG_TOPLEVEL_DECORATION_INTERFACE: WlInterface = WlInterface {
    name: c"zxdg_toplevel_decoration_v1".as_ptr(),
    version: 1,
    method_count: ZXDG_DECORATION_METHODS.len() as c_int,
    methods: ZXDG_DECORATION_METHODS.as_ptr(),
    event_count: ZXDG_DECORATION_EVENTS.len() as c_int,
    events: ZXDG_DECORATION_EVENTS.as_ptr(),
};
static ZXDG_DECORATION_MGR_TYPES: SyncTypes<2> = SyncTypes([&ZXDG_TOPLEVEL_DECORATION_INTERFACE, &XDG_TOPLEVEL_INTERFACE]);
static ZXDG_DECORATION_MGR_METHODS: [WlMessage; 2] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_toplevel_decoration".as_ptr(), signature: c"no".as_ptr(), types: ZXDG_DECORATION_MGR_TYPES.0.as_ptr() },
];
static ZXDG_DECORATION_MGR_INTERFACE: WlInterface = WlInterface {
    name: c"zxdg_decoration_manager_v1".as_ptr(),
    version: 1,
    method_count: ZXDG_DECORATION_MGR_METHODS.len() as c_int,
    methods: ZXDG_DECORATION_MGR_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

// wp_fractional_scale_v1 & wp_fractional_scale_manager_v1
static FRACTIONAL_SCALE_METHODS: [WlMessage; 1] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static FRACTIONAL_SCALE_EVENTS: [WlMessage; 1] = [
    WlMessage { name: c"preferred_scale".as_ptr(), signature: c"u".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static FRACTIONAL_SCALE_INTERFACE: WlInterface = WlInterface {
    name: c"wp_fractional_scale_v1".as_ptr(),
    version: 1,
    method_count: FRACTIONAL_SCALE_METHODS.len() as c_int,
    methods: FRACTIONAL_SCALE_METHODS.as_ptr(),
    event_count: FRACTIONAL_SCALE_EVENTS.len() as c_int,
    events: FRACTIONAL_SCALE_EVENTS.as_ptr(),
};
static FRACTIONAL_SCALE_MGR_TYPES: SyncTypes<2> = SyncTypes([&FRACTIONAL_SCALE_INTERFACE, ptr::null()]);
static FRACTIONAL_SCALE_MGR_METHODS: [WlMessage; 2] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_fractional_scale".as_ptr(), signature: c"no".as_ptr(), types: FRACTIONAL_SCALE_MGR_TYPES.0.as_ptr() },
];
static FRACTIONAL_SCALE_MGR_INTERFACE: WlInterface = WlInterface {
    name: c"wp_fractional_scale_manager_v1".as_ptr(),
    version: 1,
    method_count: FRACTIONAL_SCALE_MGR_METHODS.len() as c_int,
    methods: FRACTIONAL_SCALE_MGR_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

// wp_viewport & wp_viewporter
static VIEWPORT_METHODS: [WlMessage; 3] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_source".as_ptr(), signature: c"ffff".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_destination".as_ptr(), signature: c"ii".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static VIEWPORT_INTERFACE: WlInterface = WlInterface {
    name: c"wp_viewport".as_ptr(),
    version: 1,
    method_count: VIEWPORT_METHODS.len() as c_int,
    methods: VIEWPORT_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};
static VIEWPORTER_TYPES: SyncTypes<2> = SyncTypes([&VIEWPORT_INTERFACE, ptr::null()]);
static VIEWPORTER_METHODS: [WlMessage; 2] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_viewport".as_ptr(), signature: c"no".as_ptr(), types: VIEWPORTER_TYPES.0.as_ptr() },
];
static VIEWPORTER_INTERFACE: WlInterface = WlInterface {
    name: c"wp_viewporter".as_ptr(),
    version: 1,
    method_count: VIEWPORTER_METHODS.len() as c_int,
    methods: VIEWPORTER_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

// wp_cursor_shape_device_v1 & wp_cursor_shape_manager_v1
static CURSOR_SHAPE_DEVICE_METHODS: [WlMessage; 2] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"set_shape".as_ptr(), signature: c"uu".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static CURSOR_SHAPE_DEVICE_INTERFACE: WlInterface = WlInterface {
    name: c"wp_cursor_shape_device_v1".as_ptr(),
    version: 1,
    method_count: CURSOR_SHAPE_DEVICE_METHODS.len() as c_int,
    methods: CURSOR_SHAPE_DEVICE_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};
static CURSOR_SHAPE_MGR_TYPES: SyncTypes<2> = SyncTypes([&CURSOR_SHAPE_DEVICE_INTERFACE, ptr::null()]);
static CURSOR_SHAPE_MGR_METHODS: [WlMessage; 3] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"get_pointer".as_ptr(), signature: c"no".as_ptr(), types: CURSOR_SHAPE_MGR_TYPES.0.as_ptr() },
    WlMessage { name: c"get_tablet_tool_v2".as_ptr(), signature: c"no".as_ptr(), types: CURSOR_SHAPE_MGR_TYPES.0.as_ptr() },
];
static CURSOR_SHAPE_MGR_INTERFACE: WlInterface = WlInterface {
    name: c"wp_cursor_shape_manager_v1".as_ptr(),
    version: 1,
    method_count: CURSOR_SHAPE_MGR_METHODS.len() as c_int,
    methods: CURSOR_SHAPE_MGR_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

// zwp_keyboard_shortcuts_inhibitor_v1 & zwp_keyboard_shortcuts_inhibit_manager_v1
static SHORTCUTS_INHIBITOR_METHODS: [WlMessage; 1] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static SHORTCUTS_INHIBITOR_EVENTS: [WlMessage; 2] = [
    WlMessage { name: c"active".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"inactive".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
];
static SHORTCUTS_INHIBITOR_INTERFACE: WlInterface = WlInterface {
    name: c"zwp_keyboard_shortcuts_inhibitor_v1".as_ptr(),
    version: 1,
    method_count: SHORTCUTS_INHIBITOR_METHODS.len() as c_int,
    methods: SHORTCUTS_INHIBITOR_METHODS.as_ptr(),
    event_count: SHORTCUTS_INHIBITOR_EVENTS.len() as c_int,
    events: SHORTCUTS_INHIBITOR_EVENTS.as_ptr(),
};
static SHORTCUTS_MGR_TYPES: SyncTypes<3> = SyncTypes([&SHORTCUTS_INHIBITOR_INTERFACE, ptr::null(), ptr::null()]);
static SHORTCUTS_MGR_METHODS: [WlMessage; 2] = [
    WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: NULL_TYPES.0.as_ptr() },
    WlMessage { name: c"inhibit_shortcuts".as_ptr(), signature: c"noo".as_ptr(), types: SHORTCUTS_MGR_TYPES.0.as_ptr() },
];
static SHORTCUTS_MGR_INTERFACE: WlInterface = WlInterface {
    name: c"zwp_keyboard_shortcuts_inhibit_manager_v1".as_ptr(),
    version: 1,
    method_count: SHORTCUTS_MGR_METHODS.len() as c_int,
    methods: SHORTCUTS_MGR_METHODS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

// ============================================================================
// Dynamic library loaders
// ============================================================================

struct WlClientLib {
    _client: *mut c_void,
    _egl: *mut c_void,
    display_connect: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    display_disconnect: unsafe extern "C" fn(*mut c_void),
    display_get_fd: unsafe extern "C" fn(*mut c_void) -> c_int,
    display_roundtrip: unsafe extern "C" fn(*mut c_void) -> c_int,
    display_dispatch_pending: unsafe extern "C" fn(*mut c_void) -> c_int,
    display_prepare_read: unsafe extern "C" fn(*mut c_void) -> c_int,
    display_read_events: unsafe extern "C" fn(*mut c_void) -> c_int,
    display_cancel_read: unsafe extern "C" fn(*mut c_void),
    display_flush: unsafe extern "C" fn(*mut c_void) -> c_int,
    proxy_marshal_array_flags: unsafe extern "C" fn(
        *mut c_void,
        u32,
        *const WlInterface,
        u32,
        u32,
        *mut WlArg,
    ) -> *mut c_void,
    proxy_add_listener: unsafe extern "C" fn(*mut c_void, *const *const c_void, *mut c_void) -> c_int,
    proxy_destroy: unsafe extern "C" fn(*mut c_void),
    proxy_get_version: unsafe extern "C" fn(*mut c_void) -> u32,
    egl_window_create: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void,
    egl_window_resize: unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int),
    egl_window_destroy: unsafe extern "C" fn(*mut c_void),
    // Core interface symbols exported by libwayland-client.so.0
    registry_iface: *const WlInterface,
    compositor_iface: *const WlInterface,
    surface_iface: *const WlInterface,
    shm_iface: *const WlInterface,
    shm_pool_iface: *const WlInterface,
    buffer_iface: *const WlInterface,
    seat_iface: *const WlInterface,
    pointer_iface: *const WlInterface,
    keyboard_iface: *const WlInterface,
    touch_iface: *const WlInterface,
}

unsafe impl Send for WlClientLib {}
unsafe impl Sync for WlClientLib {}

static WL_LIB: OnceLock<Result<WlClientLib, String>> = OnceLock::new();

fn wl_lib() -> Result<&'static WlClientLib> {
    let res = WL_LIB.get_or_init(|| unsafe {
        let client = libc::dlopen(
            c"libwayland-client.so.0".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if client.is_null() {
            return Err("libwayland-client.so.0 not found".into());
        }
        let egl = libc::dlopen(
            c"libwayland-egl.so.1".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if egl.is_null() {
            libc::dlclose(client);
            return Err("libwayland-egl.so.1 not found".into());
        }
        macro_rules! sym {
            ($lib:expr, $name:literal) => {{
                let p = libc::dlsym($lib, concat!($name, "\0").as_ptr().cast());
                if p.is_null() {
                    libc::dlclose(egl);
                    libc::dlclose(client);
                    return Err(format!("missing symbol {}", $name));
                }
                std::mem::transmute(p)
            }};
        }
        Ok(WlClientLib {
            _client: client,
            _egl: egl,
            display_connect: sym!(client, "wl_display_connect"),
            display_disconnect: sym!(client, "wl_display_disconnect"),
            display_get_fd: sym!(client, "wl_display_get_fd"),
            display_roundtrip: sym!(client, "wl_display_roundtrip"),
            display_dispatch_pending: sym!(client, "wl_display_dispatch_pending"),
            display_prepare_read: sym!(client, "wl_display_prepare_read"),
            display_read_events: sym!(client, "wl_display_read_events"),
            display_cancel_read: sym!(client, "wl_display_cancel_read"),
            display_flush: sym!(client, "wl_display_flush"),
            proxy_marshal_array_flags: sym!(client, "wl_proxy_marshal_array_flags"),
            proxy_add_listener: sym!(client, "wl_proxy_add_listener"),
            proxy_destroy: sym!(client, "wl_proxy_destroy"),
            proxy_get_version: sym!(client, "wl_proxy_get_version"),
            egl_window_create: sym!(egl, "wl_egl_window_create"),
            egl_window_resize: sym!(egl, "wl_egl_window_resize"),
            egl_window_destroy: sym!(egl, "wl_egl_window_destroy"),
            registry_iface: sym!(client, "wl_registry_interface"),
            compositor_iface: sym!(client, "wl_compositor_interface"),
            surface_iface: sym!(client, "wl_surface_interface"),
            shm_iface: sym!(client, "wl_shm_interface"),
            shm_pool_iface: sym!(client, "wl_shm_pool_interface"),
            buffer_iface: sym!(client, "wl_buffer_interface"),
            seat_iface: sym!(client, "wl_seat_interface"),
            pointer_iface: sym!(client, "wl_pointer_interface"),
            keyboard_iface: sym!(client, "wl_keyboard_interface"),
            touch_iface: sym!(client, "wl_touch_interface"),
        })
    });
    match res {
        Ok(l) => Ok(l),
        Err(e) => bail!("{e}"),
    }
}

struct XkbLib {
    _lib: *mut c_void,
    context_new: unsafe extern "C" fn(u32) -> *mut c_void,
    context_unref: unsafe extern "C" fn(*mut c_void),
    keymap_new_from_string: unsafe extern "C" fn(*mut c_void, *const c_char, u32, u32) -> *mut c_void,
    keymap_unref: unsafe extern "C" fn(*mut c_void),
    keymap_key_get_syms_by_level:
        unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const u32) -> c_int,
    state_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    state_unref: unsafe extern "C" fn(*mut c_void),
    state_update_mask: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32) -> u32,
    state_key_get_one_sym: unsafe extern "C" fn(*mut c_void, u32) -> u32,
    state_mod_name_is_active: unsafe extern "C" fn(*mut c_void, *const c_char, u32) -> c_int,
    state_key_get_layout: unsafe extern "C" fn(*mut c_void, u32) -> u32,
}

unsafe impl Send for XkbLib {}
unsafe impl Sync for XkbLib {}

static XKB_LIB: OnceLock<Option<XkbLib>> = OnceLock::new();

fn xkb_lib() -> Option<&'static XkbLib> {
    XKB_LIB
        .get_or_init(|| unsafe {
            let lib = libc::dlopen(
                c"libxkbcommon.so.0".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            );
            if lib.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
                    if p.is_null() {
                        libc::dlclose(lib);
                        return None;
                    }
                    std::mem::transmute(p)
                }};
            }
            Some(XkbLib {
                _lib: lib,
                context_new: sym!("xkb_context_new"),
                context_unref: sym!("xkb_context_unref"),
                keymap_new_from_string: sym!("xkb_keymap_new_from_string"),
                keymap_unref: sym!("xkb_keymap_unref"),
                keymap_key_get_syms_by_level: sym!("xkb_keymap_key_get_syms_by_level"),
                state_new: sym!("xkb_state_new"),
                state_unref: sym!("xkb_state_unref"),
                state_update_mask: sym!("xkb_state_update_mask"),
                state_key_get_one_sym: sym!("xkb_state_key_get_one_sym"),
                state_mod_name_is_active: sym!("xkb_state_mod_name_is_active"),
                state_key_get_layout: sym!("xkb_state_key_get_layout"),
            })
        })
        .as_ref()
}

struct XkbState {
    ctx: *mut c_void,
    keymap: *mut c_void,
    state: *mut c_void,
}

impl XkbState {
    fn new() -> Option<Self> {
        let lib = xkb_lib()?;
        let ctx = unsafe { (lib.context_new)(0) };
        if ctx.is_null() {
            return None;
        }
        Some(Self {
            ctx,
            keymap: ptr::null_mut(),
            state: ptr::null_mut(),
        })
    }

    fn load_keymap(&mut self, fd: i32, size: u32) {
        let Some(lib) = xkb_lib() else { return };
        if size == 0 {
            return;
        }
        unsafe {
            let map = libc::mmap(
                ptr::null_mut(),
                size as usize,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            );
            if map == libc::MAP_FAILED {
                return;
            }
            let keymap = (lib.keymap_new_from_string)(self.ctx, map.cast(), 1, 0);
            libc::munmap(map, size as usize);
            if keymap.is_null() {
                return;
            }
            let state = (lib.state_new)(keymap);
            if state.is_null() {
                (lib.keymap_unref)(keymap);
                return;
            }
            if !self.state.is_null() {
                (lib.state_unref)(self.state);
            }
            if !self.keymap.is_null() {
                (lib.keymap_unref)(self.keymap);
            }
            self.keymap = keymap;
            self.state = state;
        }
    }

    fn update_modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        let Some(lib) = xkb_lib() else { return };
        if !self.state.is_null() {
            unsafe {
                (lib.state_update_mask)(self.state, depressed, latched, locked, 0, 0, group);
            }
        }
    }

    /// Return the unshifted level-0 X11 keysym (matching `XLookupKeysym(..., 0)`), falling back to
    /// `xkb_state_key_get_one_sym` and then a basic evdev fallback table.
    fn keysym_for_evdev(&self, evdev_key: u32) -> u64 {
        let xkb_code = evdev_key + 8;
        if let Some(lib) = xkb_lib()
            && !self.keymap.is_null()
            && !self.state.is_null()
        {
            unsafe {
                let layout = (lib.state_key_get_layout)(self.state, xkb_code);
                let mut syms: *const u32 = ptr::null();
                let n = (lib.keymap_key_get_syms_by_level)(
                    self.keymap,
                    xkb_code,
                    layout,
                    0,
                    &mut syms,
                );
                if n > 0 && !syms.is_null() {
                    let s = *syms;
                    if s != 0 {
                        return u64::from(s);
                    }
                }
                let one = (lib.state_key_get_one_sym)(self.state, xkb_code);
                if one != 0 {
                    return u64::from(one);
                }
            }
        }
        evdev_fallback_keysym(evdev_key)
    }

    fn x11_modifier_mask(&self) -> u32 {
        const XKB_STATE_MODS_EFFECTIVE: u32 = 1 << 3;
        let Some(lib) = xkb_lib() else { return 0 };
        if self.state.is_null() {
            return 0;
        }
        let mut mask = 0u32;
        unsafe {
            if (lib.state_mod_name_is_active)(self.state, c"Shift".as_ptr(), XKB_STATE_MODS_EFFECTIVE) > 0 {
                mask |= MOD_SHIFT;
            }
            if (lib.state_mod_name_is_active)(self.state, c"Control".as_ptr(), XKB_STATE_MODS_EFFECTIVE) > 0 {
                mask |= MOD_CTRL;
            }
            if (lib.state_mod_name_is_active)(self.state, c"Mod1".as_ptr(), XKB_STATE_MODS_EFFECTIVE) > 0 {
                mask |= MOD_ALT;
            }
            if (lib.state_mod_name_is_active)(self.state, c"Mod4".as_ptr(), XKB_STATE_MODS_EFFECTIVE) > 0 {
                mask |= MOD_SUPER;
            }
        }
        mask
    }
}

impl Drop for XkbState {
    fn drop(&mut self) {
        if let Some(lib) = xkb_lib() {
            unsafe {
                if !self.state.is_null() {
                    (lib.state_unref)(self.state);
                }
                if !self.keymap.is_null() {
                    (lib.keymap_unref)(self.keymap);
                }
                if !self.ctx.is_null() {
                    (lib.context_unref)(self.ctx);
                }
            }
        }
    }
}

fn evdev_fallback_keysym(evdev: u32) -> u64 {
    match evdev {
        1 => 0xff1b,  // Esc
        14 => 0xff08, // Backspace
        15 => 0xff09, // Tab
        28 => 0xff0d, // Enter
        29 => 0xffe3, // LCtrl
        42 => 0xffe1, // LShift
        54 => 0xffe2, // RShift
        56 => 0xffe9, // LAlt
        57 => 0x0020, // Space
        97 => 0xffe4, // RCtrl
        100 => 0xffea, // RAlt
        103 => 0xff52, // Up
        105 => 0xff51, // Left
        106 => 0xff53, // Right
        108 => 0xff54, // Down
        125 => 0xffeb, // LSuper
        126 => 0xffec, // RSuper
        _ => 0,
    }
}

fn linux_button_to_x11(button: u32) -> Option<u32> {
    Some(match button {
        0x110 => 1, // BTN_LEFT
        0x112 => 2, // BTN_MIDDLE
        0x111 => 3, // BTN_RIGHT
        0x113 => 8, // BTN_SIDE
        0x114 => 9, // BTN_EXTRA
        _ => return None,
    })
}

// ============================================================================
// SHM cursor buffer helper for arbitrary remote RGBA cursor shapes
// ============================================================================

struct ShmCursor {
    buffer: *mut c_void,
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
}

impl ShmCursor {
    unsafe fn create(
        lib: &WlClientLib,
        shm: *mut c_void,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
    ) -> Result<Self> {
        ensure!(!shm.is_null(), "wl_shm unavailable");
        let w = i32::from(width.max(1));
        let h = i32::from(height.max(1));
        let stride = w * 4;
        let size = (stride * h) as usize;
        let argb = crate::cursor::rgba_to_xcursor_argb(rgba);
        ensure!(argb.len() * 4 >= size, "cursor buffer too small");

        let fd = unsafe { libc::memfd_create(c"iroh-view-cursor".as_ptr(), libc::MFD_CLOEXEC) };
        ensure!(fd >= 0, "memfd_create for cursor failed");
        let res = (|| -> Result<*mut c_void> {
            ensure!(unsafe { libc::ftruncate(fd, size as libc::off_t) } == 0, "ftruncate cursor failed");
            let mapped = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            ensure!(mapped != libc::MAP_FAILED, "mmap cursor failed");
            unsafe {
                ptr::copy_nonoverlapping(argb.as_ptr().cast::<u8>(), mapped.cast::<u8>(), size);
                libc::munmap(mapped, size);
            }
            let mut pool_args = [
                WlArg { o: ptr::null_mut() },
                WlArg { h: fd },
                WlArg { i: size as i32 },
            ];
            let pool = unsafe {
                (lib.proxy_marshal_array_flags)(
                    shm,
                    0, // wl_shm::create_pool
                    lib.shm_pool_iface,
                    1,
                    0,
                    pool_args.as_mut_ptr(),
                )
            };
            ensure!(!pool.is_null(), "wl_shm::create_pool failed");
            let mut buf_args = [
                WlArg { o: ptr::null_mut() },
                WlArg { i: 0 },      // offset
                WlArg { i: w },      // width
                WlArg { i: h },      // height
                WlArg { i: stride }, // stride
                WlArg { u: 0 },      // WL_SHM_FORMAT_ARGB8888 = 0
            ];
            let buffer = unsafe {
                (lib.proxy_marshal_array_flags)(
                    pool,
                    0, // wl_shm_pool::create_buffer
                    lib.buffer_iface,
                    1,
                    0,
                    buf_args.as_mut_ptr(),
                )
            };
            // Destroy pool immediately; buffer holds a compositor ref to the backing memory.
            let mut empty: [WlArg; 0] = [];
            unsafe {
                (lib.proxy_marshal_array_flags)(
                    pool,
                    1, // wl_shm_pool::destroy
                    ptr::null(),
                    1,
                    WL_MARSHAL_FLAG_DESTROY,
                    empty.as_mut_ptr(),
                );
            }
            ensure!(!buffer.is_null(), "wl_shm_pool::create_buffer failed");
            Ok(buffer)
        })();
        unsafe { libc::close(fd) };
        Ok(Self {
            buffer: res?,
            width,
            height,
            xhot,
            yhot,
        })
    }

    unsafe fn destroy(&mut self, lib: &WlClientLib) {
        if !self.buffer.is_null() {
            let mut empty: [WlArg; 0] = [];
            unsafe {
                (lib.proxy_marshal_array_flags)(
                    self.buffer,
                    0, // wl_buffer::destroy
                    ptr::null(),
                    1,
                    WL_MARSHAL_FLAG_DESTROY,
                    empty.as_mut_ptr(),
                );
            }
            self.buffer = ptr::null_mut();
        }
    }
}

// ============================================================================
// Wayland Window state & listeners
// ============================================================================

#[derive(Clone, Debug)]
struct PendingTouch {
    id: i32,
    phase: TouchPhase,
    x: i32,
    y: i32,
    major: Option<u32>,
    minor: Option<u32>,
    orientation: Option<i32>,
}

struct WlInner {
    lib: &'static WlClientLib,
    display: *mut c_void,
    compositor: *mut c_void,
    shm: *mut c_void,
    wm_base: *mut c_void,
    decoration_mgr: *mut c_void,
    fractional_scale_mgr: *mut c_void,
    viewporter: *mut c_void,
    cursor_shape_mgr: *mut c_void,
    shortcuts_inhibit_mgr: *mut c_void,
    seat: *mut c_void,
    pointer: *mut c_void,
    keyboard: *mut c_void,
    touch: *mut c_void,
    cursor_shape_dev: *mut c_void,
    surface: *mut c_void,
    cursor_surface: *mut c_void,
    xdg_surface: *mut c_void,
    xdg_toplevel: *mut c_void,
    decoration: *mut c_void,
    fractional_scale: *mut c_void,
    viewport: *mut c_void,
    shortcuts_inhibitor: *mut c_void,
    egl_window: *mut c_void,

    configured: bool,
    suspended: bool,
    is_fullscreen: bool,
    logical_width: u32,
    logical_height: u32,
    saved_windowed_w: u32,
    saved_windowed_h: u32,
    pending_logical_w: u32,
    pending_logical_h: u32,
    pending_size_zero: bool,
    physical_width: u32,
    physical_height: u32,
    dpi_scale: f32,
    has_fractional_scale: bool,
    needs_resize: bool,

    pointer_enter_serial: u32,
    pointer_x: i32,
    pointer_y: i32,
    axis_accum_v: f64,
    axis_accum_h: f64,
    touch_positions: HashMap<i32, (i32, i32)>,
    pending_touches: Vec<PendingTouch>,
    xkb: Option<XkbState>,

    hand_active: bool,
    remote_cursor: Option<ShmCursor>,
    fallback_arrow_cursor: Option<ShmCursor>,
    remote_cursor_enabled: bool,
    overlay_blocks_remote_cursor: bool,

    events: Vec<WindowEvent>,
}

impl WlInner {
    fn logical_to_physical(&self, sx: f64, sy: f64) -> (i32, i32) {
        let lw = self.logical_width.max(1) as f64;
        let lh = self.logical_height.max(1) as f64;
        let px = ((sx / lw) * f64::from(self.physical_width.max(1))).round() as i32;
        let py = ((sy / lh) * f64::from(self.physical_height.max(1))).round() as i32;
        (
            px.clamp(0, self.physical_width.saturating_sub(1) as i32),
            py.clamp(0, self.physical_height.saturating_sub(1) as i32),
        )
    }

    fn update_physical_size(&mut self) {
        let scale = self.dpi_scale.clamp(0.5, 4.0);
        let (pw, ph) = if !self.viewport.is_null() {
            (
                ((self.logical_width as f32 * scale).round() as u32).max(1),
                ((self.logical_height as f32 * scale).round() as u32).max(1),
            )
        } else {
            let int_scale = scale.round().clamp(1.0, 4.0) as u32;
            (
                (self.logical_width * int_scale).max(1),
                (self.logical_height * int_scale).max(1),
            )
        };
        if pw != self.physical_width || ph != self.physical_height || self.needs_resize {
            self.physical_width = pw;
            self.physical_height = ph;
            self.needs_resize = false;
            unsafe {
                if !self.egl_window.is_null() {
                    (self.lib.egl_window_resize)(self.egl_window, pw as c_int, ph as c_int, 0, 0);
                }
                if !self.viewport.is_null() {
                    let mut args = [
                        WlArg { i: self.logical_width as i32 },
                        WlArg { i: self.logical_height as i32 },
                    ];
                    (self.lib.proxy_marshal_array_flags)(
                        self.viewport,
                        2, // wp_viewport::set_destination
                        ptr::null(),
                        1,
                        0,
                        args.as_mut_ptr(),
                    );
                } else if !self.surface.is_null() {
                    let ver = (self.lib.proxy_get_version)(self.surface);
                    if ver >= 3 {
                        let int_scale = scale.round().clamp(1.0, 4.0) as i32;
                        let mut args = [WlArg { i: int_scale }];
                        (self.lib.proxy_marshal_array_flags)(
                            self.surface,
                            8, // wl_surface::set_buffer_scale
                            ptr::null(),
                            ver,
                            0,
                            args.as_mut_ptr(),
                        );
                    }
                }
            }
            self.events.push(WindowEvent::Configure);
        }
    }

    fn apply_cursor(&mut self) {
        if self.pointer.is_null() || self.pointer_enter_serial == 0 {
            return;
        }
        let lib = self.lib;
        unsafe {
            if self.hand_active {
                if !self.cursor_shape_dev.is_null() {
                    let mut args = [
                        WlArg { u: self.pointer_enter_serial },
                        WlArg { u: 9 }, // wp_cursor_shape_device_v1::shape::pointer
                    ];
                    (lib.proxy_marshal_array_flags)(
                        self.cursor_shape_dev,
                        1, // set_shape
                        ptr::null(),
                        1,
                        0,
                        args.as_mut_ptr(),
                    );
                }
            } else if !self.overlay_blocks_remote_cursor
                && self.remote_cursor_enabled
                && let Some(ref cursor) = self.remote_cursor
                && !self.cursor_surface.is_null()
            {
                // Attach SHM cursor buffer to cursor_surface and commit.
                let mut attach_args = [
                    WlArg { o: cursor.buffer },
                    WlArg { i: 0 },
                    WlArg { i: 0 },
                ];
                (lib.proxy_marshal_array_flags)(
                    self.cursor_surface,
                    1, // wl_surface::attach
                    ptr::null(),
                    1,
                    0,
                    attach_args.as_mut_ptr(),
                );
                let mut dmg_args = [
                    WlArg { i: 0 },
                    WlArg { i: 0 },
                    WlArg { i: i32::from(cursor.width.max(1)) },
                    WlArg { i: i32::from(cursor.height.max(1)) },
                ];
                (lib.proxy_marshal_array_flags)(
                    self.cursor_surface,
                    2, // wl_surface::damage
                    ptr::null(),
                    1,
                    0,
                    dmg_args.as_mut_ptr(),
                );
                let mut empty: [WlArg; 0] = [];
                (lib.proxy_marshal_array_flags)(
                    self.cursor_surface,
                    6, // wl_surface::commit
                    ptr::null(),
                    1,
                    0,
                    empty.as_mut_ptr(),
                );
                let mut set_args = [
                    WlArg { u: self.pointer_enter_serial },
                    WlArg { o: self.cursor_surface },
                    WlArg { i: i32::from(cursor.xhot) },
                    WlArg { i: i32::from(cursor.yhot) },
                ];
                (lib.proxy_marshal_array_flags)(
                    self.pointer,
                    0, // wl_pointer::set_cursor
                    ptr::null(),
                    1,
                    0,
                    set_args.as_mut_ptr(),
                );
            } else if !self.cursor_shape_dev.is_null() {
                let mut args = [
                    WlArg { u: self.pointer_enter_serial },
                    WlArg { u: 1 }, // wp_cursor_shape_device_v1::shape::default
                ];
                (lib.proxy_marshal_array_flags)(
                    self.cursor_shape_dev,
                    1, // set_shape
                    ptr::null(),
                    1,
                    0,
                    args.as_mut_ptr(),
                );
            } else if !self.cursor_surface.is_null() && !self.shm.is_null() {
                // Compositor lacks wp_cursor_shape_manager_v1: render a crisp fallback arrow SHM
                // cursor so opening overlays never leaves a stale/invisible remote cursor active.
                if self.fallback_arrow_cursor.is_none() {
                    let rgba = fallback_arrow_cursor_rgba();
                    self.fallback_arrow_cursor =
                        ShmCursor::create(lib, self.shm, 16, 16, 1, 1, &rgba).ok();
                }
                if let Some(ref cursor) = self.fallback_arrow_cursor {
                    let mut attach_args = [
                        WlArg { o: cursor.buffer },
                        WlArg { i: 0 },
                        WlArg { i: 0 },
                    ];
                    (lib.proxy_marshal_array_flags)(
                        self.cursor_surface,
                        1, // wl_surface::attach
                        ptr::null(),
                        1,
                        0,
                        attach_args.as_mut_ptr(),
                    );
                    let mut dmg_args = [
                        WlArg { i: 0 },
                        WlArg { i: 0 },
                        WlArg { i: i32::from(cursor.width) },
                        WlArg { i: i32::from(cursor.height) },
                    ];
                    (lib.proxy_marshal_array_flags)(
                        self.cursor_surface,
                        2, // wl_surface::damage
                        ptr::null(),
                        1,
                        0,
                        dmg_args.as_mut_ptr(),
                    );
                    let mut empty: [WlArg; 0] = [];
                    (lib.proxy_marshal_array_flags)(
                        self.cursor_surface,
                        6, // wl_surface::commit
                        ptr::null(),
                        1,
                        0,
                        empty.as_mut_ptr(),
                    );
                    let mut set_args = [
                        WlArg { u: self.pointer_enter_serial },
                        WlArg { o: self.cursor_surface },
                        WlArg { i: i32::from(cursor.xhot) },
                        WlArg { i: i32::from(cursor.yhot) },
                    ];
                    (lib.proxy_marshal_array_flags)(
                        self.pointer,
                        0, // wl_pointer::set_cursor
                        ptr::null(),
                        1,
                        0,
                        set_args.as_mut_ptr(),
                    );
                }
            }
            (lib.display_flush)(self.display);
        }
    }
}

// --- Static listener tables & callbacks ---

unsafe extern "C" fn on_registry_global(
    data: *mut c_void,
    registry: *mut c_void,
    name: u32,
    interface: *const c_char,
    version: u32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let iface = unsafe { CStr::from_ptr(interface) }.to_str().unwrap_or("");
    let lib = st.lib;
    let bind = |iface_ptr: *const WlInterface, ver: u32| -> *mut c_void {
        let mut args = [
            WlArg { u: name },
            WlArg { s: interface },
            WlArg { u: ver },
            WlArg { o: ptr::null_mut() },
        ];
        unsafe { (lib.proxy_marshal_array_flags)(registry, 0, iface_ptr, ver, 0, args.as_mut_ptr()) }
    };
    match iface {
        "wl_compositor" if st.compositor.is_null() => {
            st.compositor = bind(lib.compositor_iface, version.min(6));
        }
        "wl_shm" if st.shm.is_null() => {
            st.shm = bind(lib.shm_iface, version.min(1));
        }
        "xdg_wm_base" if st.wm_base.is_null() => {
            let p = bind(&XDG_WM_BASE_INTERFACE, version.min(6));
            if !p.is_null() {
                unsafe {
                    (lib.proxy_add_listener)(
                        p,
                        (&XDG_WM_BASE_LISTENER as *const XdgWmBaseListener).cast(),
                        data,
                    );
                }
                st.wm_base = p;
            }
        }
        "wl_seat" if st.seat.is_null() => {
            let p = bind(lib.seat_iface, version.min(7));
            if !p.is_null() {
                unsafe {
                    (lib.proxy_add_listener)(
                        p,
                        (&WL_SEAT_LISTENER as *const WlSeatListener).cast(),
                        data,
                    );
                }
                st.seat = p;
            }
        }
        "zxdg_decoration_manager_v1" if st.decoration_mgr.is_null() => {
            st.decoration_mgr = bind(&ZXDG_DECORATION_MGR_INTERFACE, version.min(1));
        }
        "wp_fractional_scale_manager_v1" if st.fractional_scale_mgr.is_null() => {
            st.fractional_scale_mgr = bind(&FRACTIONAL_SCALE_MGR_INTERFACE, version.min(1));
        }
        "wp_viewporter" if st.viewporter.is_null() => {
            st.viewporter = bind(&VIEWPORTER_INTERFACE, version.min(1));
        }
        "wp_cursor_shape_manager_v1" if st.cursor_shape_mgr.is_null() => {
            st.cursor_shape_mgr = bind(&CURSOR_SHAPE_MGR_INTERFACE, version.min(1));
            if !st.cursor_shape_mgr.is_null()
                && !st.pointer.is_null()
                && st.cursor_shape_dev.is_null()
            {
                let mut cargs = [WlArg { o: ptr::null_mut() }, WlArg { o: st.pointer }];
                st.cursor_shape_dev = unsafe {
                    (lib.proxy_marshal_array_flags)(
                        st.cursor_shape_mgr,
                        1, // get_pointer
                        &CURSOR_SHAPE_DEVICE_INTERFACE,
                        1,
                        0,
                        cargs.as_mut_ptr(),
                    )
                };
            }
        }
        "zwp_keyboard_shortcuts_inhibit_manager_v1" if st.shortcuts_inhibit_mgr.is_null() => {
            st.shortcuts_inhibit_mgr = bind(&SHORTCUTS_MGR_INTERFACE, version.min(1));
        }
        _ => (),
    }
}

unsafe extern "C" fn on_registry_remove(_: *mut c_void, _: *mut c_void, _: u32) {}

static WL_REGISTRY_LISTENER: WlRegistryListener = WlRegistryListener {
    global: Some(on_registry_global),
    global_remove: Some(on_registry_remove),
};

unsafe extern "C" fn on_surface_enter(_: *mut c_void, _: *mut c_void, _: *mut c_void) {}
unsafe extern "C" fn on_surface_leave(_: *mut c_void, _: *mut c_void, _: *mut c_void) {}
unsafe extern "C" fn on_surface_pref_scale(data: *mut c_void, _: *mut c_void, factor: i32) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if !st.has_fractional_scale && factor > 0 {
        let next = factor as f32;
        if (next - st.dpi_scale).abs() > 0.01 {
            st.dpi_scale = next;
            st.needs_resize = true;
            if st.configured {
                st.update_physical_size();
            }
        }
    }
}
unsafe extern "C" fn on_surface_pref_transform(_: *mut c_void, _: *mut c_void, _: u32) {}

static WL_SURFACE_LISTENER: WlSurfaceListener = WlSurfaceListener {
    enter: Some(on_surface_enter),
    leave: Some(on_surface_leave),
    preferred_buffer_scale: Some(on_surface_pref_scale),
    preferred_buffer_transform: Some(on_surface_pref_transform),
};

unsafe extern "C" fn on_fractional_scale(data: *mut c_void, _: *mut c_void, scale_120: u32) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if scale_120 > 0 {
        st.has_fractional_scale = true;
        let next = (scale_120 as f32) / 120.0;
        if (next - st.dpi_scale).abs() > 0.005 {
            st.dpi_scale = next;
            st.needs_resize = true;
            if st.configured {
                st.update_physical_size();
            }
        }
    }
}

static FRACTIONAL_SCALE_LISTENER: FractionalScaleListener = FractionalScaleListener {
    preferred_scale: Some(on_fractional_scale),
};

unsafe extern "C" fn on_wm_base_ping(data: *mut c_void, wm_base: *mut c_void, serial: u32) {
    let st = unsafe { &*(data as *const WlInner) };
    let mut args = [WlArg { u: serial }];
    unsafe {
        (st.lib.proxy_marshal_array_flags)(wm_base, 3, ptr::null(), 1, 0, args.as_mut_ptr());
        (st.lib.display_flush)(st.display);
    }
}

static XDG_WM_BASE_LISTENER: XdgWmBaseListener = XdgWmBaseListener {
    ping: Some(on_wm_base_ping),
};

unsafe extern "C" fn on_xdg_surface_configure(data: *mut c_void, xdg_surface: *mut c_void, serial: u32) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let mut args = [WlArg { u: serial }];
    unsafe {
        (st.lib.proxy_marshal_array_flags)(
            xdg_surface,
            4, // ack_configure
            ptr::null(),
            1,
            0,
            args.as_mut_ptr(),
        );
    }
    if st.pending_logical_w > 0 && st.pending_logical_h > 0 {
        st.logical_width = st.pending_logical_w;
        st.logical_height = st.pending_logical_h;
        st.pending_logical_w = 0;
        st.pending_logical_h = 0;
        st.pending_size_zero = false;
        st.needs_resize = true;
    } else if st.pending_size_zero {
        st.pending_size_zero = false;
        if st.saved_windowed_w > 0
            && st.saved_windowed_h > 0
            && (st.logical_width != st.saved_windowed_w || st.logical_height != st.saved_windowed_h)
        {
            st.logical_width = st.saved_windowed_w;
            st.logical_height = st.saved_windowed_h;
            st.needs_resize = true;
        }
    }
    st.configured = true;
    st.update_physical_size();
    st.events.push(WindowEvent::Expose);
}

static XDG_SURFACE_LISTENER: XdgSurfaceListener = XdgSurfaceListener {
    configure: Some(on_xdg_surface_configure),
};

unsafe extern "C" fn on_xdg_toplevel_configure(
    data: *mut c_void,
    _: *mut c_void,
    width: i32,
    height: i32,
    states: *mut c_void,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if width > 0 && height > 0 {
        st.pending_logical_w = width as u32;
        st.pending_logical_h = height as u32;
        st.pending_size_zero = false;
    } else {
        st.pending_logical_w = 0;
        st.pending_logical_h = 0;
        st.pending_size_zero = true;
    }
    let mut suspended = false;
    if !states.is_null() {
        let arr = unsafe { &*(states as *const WlArray) };
        if !arr.data.is_null() && arr.size >= std::mem::size_of::<u32>() {
            let count = arr.size / std::mem::size_of::<u32>();
            let slice = unsafe { std::slice::from_raw_parts(arr.data as *const u32, count) };
            suspended = slice.contains(&XDG_TOPLEVEL_STATE_SUSPENDED);
        }
    }
    if st.suspended != suspended {
        st.suspended = suspended;
        st.events.push(WindowEvent::Visibility(!suspended));
    }
}

unsafe extern "C" fn on_xdg_toplevel_close(data: *mut c_void, _: *mut c_void) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    st.events.push(WindowEvent::Close);
}

unsafe extern "C" fn on_xdg_toplevel_bounds(_: *mut c_void, _: *mut c_void, _: i32, _: i32) {}
unsafe extern "C" fn on_xdg_toplevel_caps(_: *mut c_void, _: *mut c_void, _: *mut c_void) {}

static XDG_TOPLEVEL_LISTENER: XdgToplevelListener = XdgToplevelListener {
    configure: Some(on_xdg_toplevel_configure),
    close: Some(on_xdg_toplevel_close),
    configure_bounds: Some(on_xdg_toplevel_bounds),
    wm_capabilities: Some(on_xdg_toplevel_caps),
};

unsafe extern "C" fn on_decoration_configure(_: *mut c_void, _: *mut c_void, _: u32) {}
static ZXDG_DECORATION_LISTENER: ZxdgDecorationListener = ZxdgDecorationListener {
    configure: Some(on_decoration_configure),
};

unsafe extern "C" fn on_inhibitor_active(_: *mut c_void, _: *mut c_void) {}
unsafe extern "C" fn on_inhibitor_inactive(_: *mut c_void, _: *mut c_void) {}
static SHORTCUTS_INHIBITOR_LISTENER: ShortcutsInhibitorListener = ShortcutsInhibitorListener {
    active: Some(on_inhibitor_active),
    inactive: Some(on_inhibitor_inactive),
};

unsafe extern "C" fn on_seat_capabilities(data: *mut c_void, seat: *mut c_void, caps: u32) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let lib = st.lib;
    let ver = unsafe { (lib.proxy_get_version)(seat) };
    if (caps & 1) != 0 && st.pointer.is_null() {
        let mut args = [WlArg { o: ptr::null_mut() }];
        let p = unsafe {
            (lib.proxy_marshal_array_flags)(seat, 0, lib.pointer_iface, ver, 0, args.as_mut_ptr())
        };
        if !p.is_null() {
            unsafe {
                (lib.proxy_add_listener)(
                    p,
                    (&WL_POINTER_LISTENER as *const WlPointerListener).cast(),
                    data,
                );
            }
            st.pointer = p;
            if !st.cursor_shape_mgr.is_null() && st.cursor_shape_dev.is_null() {
                let mut cargs = [WlArg { o: ptr::null_mut() }, WlArg { o: p }];
                st.cursor_shape_dev = unsafe {
                    (lib.proxy_marshal_array_flags)(
                        st.cursor_shape_mgr,
                        1, // get_pointer
                        &CURSOR_SHAPE_DEVICE_INTERFACE,
                        1,
                        0,
                        cargs.as_mut_ptr(),
                    )
                };
            }
        }
    }
    if (caps & 2) != 0 && st.keyboard.is_null() {
        let mut args = [WlArg { o: ptr::null_mut() }];
        let k = unsafe {
            (lib.proxy_marshal_array_flags)(seat, 1, lib.keyboard_iface, ver, 0, args.as_mut_ptr())
        };
        if !k.is_null() {
            unsafe {
                (lib.proxy_add_listener)(
                    k,
                    (&WL_KEYBOARD_LISTENER as *const WlKeyboardListener).cast(),
                    data,
                );
            }
            st.keyboard = k;
        }
    }
    if (caps & 4) != 0 && st.touch.is_null() {
        let mut args = [WlArg { o: ptr::null_mut() }];
        let t = unsafe {
            (lib.proxy_marshal_array_flags)(seat, 2, lib.touch_iface, ver, 0, args.as_mut_ptr())
        };
        if !t.is_null() {
            unsafe {
                (lib.proxy_add_listener)(
                    t,
                    (&WL_TOUCH_LISTENER as *const WlTouchListener).cast(),
                    data,
                );
            }
            st.touch = t;
        }
    }
}

unsafe extern "C" fn on_seat_name(_: *mut c_void, _: *mut c_void, _: *const c_char) {}

static WL_SEAT_LISTENER: WlSeatListener = WlSeatListener {
    capabilities: Some(on_seat_capabilities),
    name: Some(on_seat_name),
};

unsafe extern "C" fn on_pointer_enter(
    data: *mut c_void,
    _: *mut c_void,
    serial: u32,
    surface: *mut c_void,
    sx: i32,
    sy: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if surface != st.surface {
        return;
    }
    st.pointer_enter_serial = serial;
    let (px, py) = st.logical_to_physical(f64::from(sx) / 256.0, f64::from(sy) / 256.0);
    st.pointer_x = px;
    st.pointer_y = py;
    st.apply_cursor();
    st.events.push(WindowEvent::Enter);
    st.events.push(WindowEvent::Motion { x: px, y: py });
}

unsafe extern "C" fn on_pointer_leave(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    surface: *mut c_void,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if surface != st.surface {
        return;
    }
    st.pointer_enter_serial = 0;
    st.events.push(WindowEvent::Leave);
}

unsafe extern "C" fn on_pointer_motion(
    data: *mut c_void,
    _: *mut c_void,
    _time: u32,
    sx: i32,
    sy: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let (px, py) = st.logical_to_physical(f64::from(sx) / 256.0, f64::from(sy) / 256.0);
    st.pointer_x = px;
    st.pointer_y = py;
    st.events.push(WindowEvent::Motion { x: px, y: py });
}

unsafe extern "C" fn on_pointer_button(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    _time: u32,
    button: u32,
    state: u32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if let Some(x11_btn) = linux_button_to_x11(button) {
        let mods = st.xkb.as_ref().map_or(0, XkbState::x11_modifier_mask);
        st.events.push(WindowEvent::Button {
            button: x11_btn,
            down: state != 0,
            x: st.pointer_x,
            y: st.pointer_y,
            state: mods,
        });
    }
}

unsafe extern "C" fn on_pointer_axis(
    data: *mut c_void,
    _: *mut c_void,
    _time: u32,
    axis: u32,
    value: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let delta = f64::from(value) / 256.0;
    let mods = st.xkb.as_ref().map_or(0, XkbState::x11_modifier_mask);
    let step = 15.0;
    let (accum, neg_btn, pos_btn) = if axis == 0 {
        (&mut st.axis_accum_v, 4u32, 5u32)
    } else if axis == 1 {
        (&mut st.axis_accum_h, 6u32, 7u32)
    } else {
        return;
    };
    *accum += delta;
    while *accum <= -step {
        *accum += step;
        st.events.push(WindowEvent::Button {
            button: neg_btn,
            down: true,
            x: st.pointer_x,
            y: st.pointer_y,
            state: mods,
        });
        st.events.push(WindowEvent::Button {
            button: neg_btn,
            down: false,
            x: st.pointer_x,
            y: st.pointer_y,
            state: mods,
        });
    }
    while *accum >= step {
        *accum -= step;
        st.events.push(WindowEvent::Button {
            button: pos_btn,
            down: true,
            x: st.pointer_x,
            y: st.pointer_y,
            state: mods,
        });
        st.events.push(WindowEvent::Button {
            button: pos_btn,
            down: false,
            x: st.pointer_x,
            y: st.pointer_y,
            state: mods,
        });
    }
}

unsafe extern "C" fn on_pointer_frame(_: *mut c_void, _: *mut c_void) {}
unsafe extern "C" fn on_pointer_axis_source(_: *mut c_void, _: *mut c_void, _: u32) {}
unsafe extern "C" fn on_pointer_axis_stop(data: *mut c_void, _: *mut c_void, _: u32, axis: u32) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if axis == 0 {
        st.axis_accum_v = 0.0;
    } else if axis == 1 {
        st.axis_accum_h = 0.0;
    }
}
unsafe extern "C" fn on_pointer_axis_discrete(_: *mut c_void, _: *mut c_void, _: u32, _: i32) {}
unsafe extern "C" fn on_pointer_axis_v120(_: *mut c_void, _: *mut c_void, _: u32, _: i32) {}
unsafe extern "C" fn on_pointer_axis_rel(_: *mut c_void, _: *mut c_void, _: u32, _: u32) {}
unsafe extern "C" fn on_pointer_warp(_: *mut c_void, _: *mut c_void, _: i32, _: i32) {}

static WL_POINTER_LISTENER: WlPointerListener = WlPointerListener {
    enter: Some(on_pointer_enter),
    leave: Some(on_pointer_leave),
    motion: Some(on_pointer_motion),
    button: Some(on_pointer_button),
    axis: Some(on_pointer_axis),
    frame: Some(on_pointer_frame),
    axis_source: Some(on_pointer_axis_source),
    axis_stop: Some(on_pointer_axis_stop),
    axis_discrete: Some(on_pointer_axis_discrete),
    axis_value120: Some(on_pointer_axis_v120),
    axis_relative_direction: Some(on_pointer_axis_rel),
    warp: Some(on_pointer_warp),
};

unsafe extern "C" fn on_keyboard_keymap(
    data: *mut c_void,
    _: *mut c_void,
    format: u32,
    fd: i32,
    size: u32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if format == 1
        && let Some(xkb) = &mut st.xkb
    {
        xkb.load_keymap(fd, size);
    }
    unsafe { libc::close(fd) };
}

unsafe extern "C" fn on_keyboard_enter(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    surface: *mut c_void,
    _keys: *mut c_void,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if surface == st.surface {
        st.events.push(WindowEvent::FocusIn);
    }
}

unsafe extern "C" fn on_keyboard_leave(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    surface: *mut c_void,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if surface == st.surface {
        st.events.push(WindowEvent::FocusOut {
            synthetic_grab: false,
        });
    }
}

unsafe extern "C" fn on_keyboard_key(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    time: u32,
    key: u32,
    state: u32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let (keysym, mods) = if let Some(xkb) = &st.xkb {
        (xkb.keysym_for_evdev(key), xkb.x11_modifier_mask())
    } else {
        (evdev_fallback_keysym(key), 0)
    };
    if keysym != 0 {
        st.events.push(WindowEvent::Key {
            keysym,
            keycode: key + 8,
            state: mods,
            down: state != 0,
            time,
        });
    }
}

unsafe extern "C" fn on_keyboard_modifiers(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if let Some(xkb) = &mut st.xkb {
        xkb.update_modifiers(depressed, latched, locked, group);
    }
}

unsafe extern "C" fn on_keyboard_repeat(_: *mut c_void, _: *mut c_void, _: i32, _: i32) {}

static WL_KEYBOARD_LISTENER: WlKeyboardListener = WlKeyboardListener {
    keymap: Some(on_keyboard_keymap),
    enter: Some(on_keyboard_enter),
    leave: Some(on_keyboard_leave),
    key: Some(on_keyboard_key),
    modifiers: Some(on_keyboard_modifiers),
    repeat_info: Some(on_keyboard_repeat),
};

unsafe extern "C" fn on_touch_down(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    _time: u32,
    surface: *mut c_void,
    id: i32,
    sx: i32,
    sy: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if surface != st.surface {
        return;
    }
    let (px, py) = st.logical_to_physical(f64::from(sx) / 256.0, f64::from(sy) / 256.0);
    st.touch_positions.insert(id, (px, py));
    st.pending_touches.push(PendingTouch {
        id,
        phase: TouchPhase::Down,
        x: px,
        y: py,
        major: None,
        minor: None,
        orientation: None,
    });
}

unsafe extern "C" fn on_touch_up(
    data: *mut c_void,
    _: *mut c_void,
    _serial: u32,
    _time: u32,
    id: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if let Some((px, py)) = st.touch_positions.remove(&id) {
        st.pending_touches.push(PendingTouch {
            id,
            phase: TouchPhase::Up,
            x: px,
            y: py,
            major: None,
            minor: None,
            orientation: None,
        });
    }
}

unsafe extern "C" fn on_touch_motion(
    data: *mut c_void,
    _: *mut c_void,
    _time: u32,
    id: i32,
    sx: i32,
    sy: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if !st.touch_positions.contains_key(&id) {
        return;
    }
    let (px, py) = st.logical_to_physical(f64::from(sx) / 256.0, f64::from(sy) / 256.0);
    st.touch_positions.insert(id, (px, py));
    if let Some(p) = st
        .pending_touches
        .iter_mut()
        .rev()
        .find(|p| p.id == id && p.phase == TouchPhase::Motion)
    {
        p.x = px;
        p.y = py;
    } else {
        st.pending_touches.push(PendingTouch {
            id,
            phase: TouchPhase::Motion,
            x: px,
            y: py,
            major: None,
            minor: None,
            orientation: None,
        });
    }
}

unsafe extern "C" fn on_touch_shape(
    data: *mut c_void,
    _: *mut c_void,
    id: i32,
    major_fixed: i32,
    minor_fixed: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let Some(&(px, py)) = st.touch_positions.get(&id) else {
        return;
    };
    let scale = f64::from(st.physical_width.max(1)) / f64::from(st.logical_width.max(1));
    let major = ((f64::from(major_fixed) / 256.0).max(0.0) * scale).round() as u32;
    let minor = ((f64::from(minor_fixed) / 256.0).max(0.0) * scale).round() as u32;
    if let Some(p) = st.pending_touches.iter_mut().rev().find(|p| p.id == id) {
        p.major = Some(major);
        p.minor = Some(minor);
    } else {
        st.pending_touches.push(PendingTouch {
            id,
            phase: TouchPhase::Motion,
            x: px,
            y: py,
            major: Some(major),
            minor: Some(minor),
            orientation: None,
        });
    }
}

unsafe extern "C" fn on_touch_orientation(
    data: *mut c_void,
    _: *mut c_void,
    id: i32,
    orientation_fixed: i32,
) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    let Some(&(px, py)) = st.touch_positions.get(&id) else {
        return;
    };
    // Convert Wayland degrees (wl_fixed_t) into tenths of a degree.
    let deg10 = ((f64::from(orientation_fixed) / 256.0) * 10.0).round() as i32;
    if let Some(p) = st.pending_touches.iter_mut().rev().find(|p| p.id == id) {
        p.orientation = Some(deg10);
    } else {
        st.pending_touches.push(PendingTouch {
            id,
            phase: TouchPhase::Motion,
            x: px,
            y: py,
            major: None,
            minor: None,
            orientation: Some(deg10),
        });
    }
}

unsafe extern "C" fn on_touch_frame(data: *mut c_void, _: *mut c_void) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    if st.pending_touches.is_empty() {
        return;
    }
    for p in st.pending_touches.drain(..) {
        st.events.push(WindowEvent::Touch {
            id: p.id,
            phase: p.phase,
            x: p.x,
            y: p.y,
            major: p.major,
            minor: p.minor,
            orientation: p.orientation,
            pressure: None,
        });
    }
    st.events.push(WindowEvent::Touch {
        id: 0,
        phase: TouchPhase::Frame,
        x: 0,
        y: 0,
        major: None,
        minor: None,
        orientation: None,
        pressure: None,
    });
}

unsafe extern "C" fn on_touch_cancel(data: *mut c_void, _: *mut c_void) {
    let st = unsafe { &mut *(data as *mut WlInner) };
    st.pending_touches.clear();
    if !st.touch_positions.is_empty() {
        st.touch_positions.clear();
        st.events.push(WindowEvent::Touch {
            id: 0,
            phase: TouchPhase::Cancel,
            x: 0,
            y: 0,
            major: None,
            minor: None,
            orientation: None,
            pressure: None,
        });
    }
}

static WL_TOUCH_LISTENER: WlTouchListener = WlTouchListener {
    down: Some(on_touch_down),
    up: Some(on_touch_up),
    motion: Some(on_touch_motion),
    frame: Some(on_touch_frame),
    cancel: Some(on_touch_cancel),
    shape: Some(on_touch_shape),
    orientation: Some(on_touch_orientation),
};

// ============================================================================
// Public Native Wayland OpenGL Window
// ============================================================================

pub struct WaylandWindow {
    inner: Box<WlInner>,
    pub gl: glow::Context,
    pub egl: Option<Egl>,
    grabbed: bool,
    pub width: u32,
    pub height: u32,
}

impl WaylandWindow {
    pub fn new(title: &str, app_id: &str, width: u32, height: u32) -> Result<Self> {
        let lib = wl_lib()?;
        let display = unsafe { (lib.display_connect)(ptr::null()) };
        ensure!(!display.is_null(), "wl_display_connect failed");

        let mut inner = Box::new(WlInner {
            lib,
            display,
            compositor: ptr::null_mut(),
            shm: ptr::null_mut(),
            wm_base: ptr::null_mut(),
            decoration_mgr: ptr::null_mut(),
            fractional_scale_mgr: ptr::null_mut(),
            viewporter: ptr::null_mut(),
            cursor_shape_mgr: ptr::null_mut(),
            shortcuts_inhibit_mgr: ptr::null_mut(),
            seat: ptr::null_mut(),
            pointer: ptr::null_mut(),
            keyboard: ptr::null_mut(),
            touch: ptr::null_mut(),
            cursor_shape_dev: ptr::null_mut(),
            surface: ptr::null_mut(),
            cursor_surface: ptr::null_mut(),
            xdg_surface: ptr::null_mut(),
            xdg_toplevel: ptr::null_mut(),
            decoration: ptr::null_mut(),
            fractional_scale: ptr::null_mut(),
            viewport: ptr::null_mut(),
            shortcuts_inhibitor: ptr::null_mut(),
            egl_window: ptr::null_mut(),
            configured: false,
            suspended: false,
            is_fullscreen: false,
            logical_width: width.max(64),
            logical_height: height.max(64),
            saved_windowed_w: width.max(64),
            saved_windowed_h: height.max(64),
            pending_logical_w: 0,
            pending_logical_h: 0,
            pending_size_zero: false,
            physical_width: width.max(64),
            physical_height: height.max(64),
            dpi_scale: 1.0,
            has_fractional_scale: false,
            needs_resize: false,
            pointer_enter_serial: 0,
            pointer_x: 0,
            pointer_y: 0,
            axis_accum_v: 0.0,
            axis_accum_h: 0.0,
            touch_positions: HashMap::new(),
            pending_touches: Vec::new(),
            xkb: XkbState::new(),
            hand_active: false,
            remote_cursor: None,
            fallback_arrow_cursor: None,
            remote_cursor_enabled: false,
            overlay_blocks_remote_cursor: false,
            events: Vec::new(),
        });

        let inner_ptr: *mut c_void = (&mut *inner as *mut WlInner).cast();

        let init_result: Result<(Egl, glow::Context)> = unsafe {
            let mut reg_args = [WlArg { o: ptr::null_mut() }];
            let registry = (lib.proxy_marshal_array_flags)(
                display,
                1, // wl_display::get_registry
                lib.registry_iface,
                1,
                0,
                reg_args.as_mut_ptr(),
            );
            ensure!(!registry.is_null(), "wl_display::get_registry failed");
            (lib.proxy_add_listener)(
                registry,
                (&WL_REGISTRY_LISTENER as *const WlRegistryListener).cast(),
                inner_ptr,
            );
            ensure!(
                (lib.display_roundtrip)(display) >= 0,
                "initial Wayland roundtrip failed"
            );
            (lib.proxy_destroy)(registry);

            ensure!(!inner.compositor.is_null(), "Wayland compositor missing wl_compositor");
            ensure!(!inner.wm_base.is_null(), "Wayland compositor missing xdg_wm_base");

            let comp_ver = (lib.proxy_get_version)(inner.compositor);
            let mut surf_args = [WlArg { o: ptr::null_mut() }];
            inner.surface = (lib.proxy_marshal_array_flags)(
                inner.compositor,
                0, // create_surface
                lib.surface_iface,
                comp_ver,
                0,
                surf_args.as_mut_ptr(),
            );
            ensure!(!inner.surface.is_null(), "wl_compositor::create_surface failed");
            (lib.proxy_add_listener)(
                inner.surface,
                (&WL_SURFACE_LISTENER as *const WlSurfaceListener).cast(),
                inner_ptr,
            );

            let mut csurf_args = [WlArg { o: ptr::null_mut() }];
            inner.cursor_surface = (lib.proxy_marshal_array_flags)(
                inner.compositor,
                0,
                lib.surface_iface,
                comp_ver,
                0,
                csurf_args.as_mut_ptr(),
            );

            if !inner.fractional_scale_mgr.is_null() {
                let mut fargs = [WlArg { o: ptr::null_mut() }, WlArg { o: inner.surface }];
                inner.fractional_scale = (lib.proxy_marshal_array_flags)(
                    inner.fractional_scale_mgr,
                    1, // get_fractional_scale
                    &FRACTIONAL_SCALE_INTERFACE,
                    1,
                    0,
                    fargs.as_mut_ptr(),
                );
                if !inner.fractional_scale.is_null() {
                    (lib.proxy_add_listener)(
                        inner.fractional_scale,
                        (&FRACTIONAL_SCALE_LISTENER as *const FractionalScaleListener).cast(),
                        inner_ptr,
                    );
                }
            }
            if !inner.viewporter.is_null() {
                let mut vargs = [WlArg { o: ptr::null_mut() }, WlArg { o: inner.surface }];
                inner.viewport = (lib.proxy_marshal_array_flags)(
                    inner.viewporter,
                    1, // get_viewport
                    &VIEWPORT_INTERFACE,
                    1,
                    0,
                    vargs.as_mut_ptr(),
                );
            }

            let wm_ver = (lib.proxy_get_version)(inner.wm_base);
            let mut xsurf_args = [WlArg { o: ptr::null_mut() }, WlArg { o: inner.surface }];
            inner.xdg_surface = (lib.proxy_marshal_array_flags)(
                inner.wm_base,
                2, // get_xdg_surface
                &XDG_SURFACE_INTERFACE,
                wm_ver,
                0,
                xsurf_args.as_mut_ptr(),
            );
            ensure!(!inner.xdg_surface.is_null(), "xdg_wm_base::get_xdg_surface failed");
            (lib.proxy_add_listener)(
                inner.xdg_surface,
                (&XDG_SURFACE_LISTENER as *const XdgSurfaceListener).cast(),
                inner_ptr,
            );

            let mut top_args = [WlArg { o: ptr::null_mut() }];
            inner.xdg_toplevel = (lib.proxy_marshal_array_flags)(
                inner.xdg_surface,
                1, // get_toplevel
                &XDG_TOPLEVEL_INTERFACE,
                wm_ver,
                0,
                top_args.as_mut_ptr(),
            );
            ensure!(!inner.xdg_toplevel.is_null(), "xdg_surface::get_toplevel failed");
            (lib.proxy_add_listener)(
                inner.xdg_toplevel,
                (&XDG_TOPLEVEL_LISTENER as *const XdgToplevelListener).cast(),
                inner_ptr,
            );

            let c_title = CString::new(title.replace('\0', ""))?;
            let mut t_args = [WlArg { s: c_title.as_ptr() }];
            (lib.proxy_marshal_array_flags)(
                inner.xdg_toplevel,
                2, // set_title
                ptr::null(),
                wm_ver,
                0,
                t_args.as_mut_ptr(),
            );
            let c_app = CString::new(app_id.replace('\0', ""))?;
            let mut a_args = [WlArg { s: c_app.as_ptr() }];
            (lib.proxy_marshal_array_flags)(
                inner.xdg_toplevel,
                3, // set_app_id
                ptr::null(),
                wm_ver,
                0,
                a_args.as_mut_ptr(),
            );

            if !inner.decoration_mgr.is_null() {
                let mut dargs = [WlArg { o: ptr::null_mut() }, WlArg { o: inner.xdg_toplevel }];
                inner.decoration = (lib.proxy_marshal_array_flags)(
                    inner.decoration_mgr,
                    1, // get_toplevel_decoration
                    &ZXDG_TOPLEVEL_DECORATION_INTERFACE,
                    1,
                    0,
                    dargs.as_mut_ptr(),
                );
                if !inner.decoration.is_null() {
                    (lib.proxy_add_listener)(
                        inner.decoration,
                        (&ZXDG_DECORATION_LISTENER as *const ZxdgDecorationListener).cast(),
                        inner_ptr,
                    );
                    let mut mode_args = [WlArg { u: 2 }]; // SERVER_SIDE = 2
                    (lib.proxy_marshal_array_flags)(
                        inner.decoration,
                        1, // set_mode
                        ptr::null(),
                        1,
                        0,
                        mode_args.as_mut_ptr(),
                    );
                }
            }

            // Initial empty commit to trigger xdg_surface::configure before attaching EGL buffers.
            let mut empty: [WlArg; 0] = [];
            (lib.proxy_marshal_array_flags)(
                inner.surface,
                6, // wl_surface::commit
                ptr::null(),
                comp_ver,
                0,
                empty.as_mut_ptr(),
            );
            for _ in 0..4 {
                if (lib.display_roundtrip)(display) < 0 {
                    bail!("Wayland roundtrip failed waiting for xdg_surface::configure");
                }
                if inner.configured {
                    break;
                }
            }

            inner.egl_window = (lib.egl_window_create)(
                inner.surface,
                inner.physical_width as c_int,
                inner.physical_height as c_int,
            );
            ensure!(!inner.egl_window.is_null(), "wl_egl_window_create failed");
            inner.needs_resize = true;
            inner.update_physical_size();

            Egl::new_wayland(display, inner.egl_window)
        };

        let (egl, gl) = match init_result {
            Ok(pair) => pair,
            Err(e) => {
                cleanup_wl_inner(&mut inner);
                return Err(e);
            }
        };

        let w = inner.physical_width;
        let h = inner.physical_height;
        Ok(Self {
            inner,
            gl,
            egl: Some(egl),
            grabbed: false,
            width: w,
            height: h,
        })
    }

    pub fn dpi_scale(&self) -> f32 {
        self.inner.dpi_scale.clamp(0.5, 4.0)
    }

    pub fn make_current(&self) {
        if let Some(egl) = &self.egl {
            egl.make_current().expect("activate Wayland EGL context");
        }
    }

    pub fn swap(&self) {
        if let Some(egl) = &self.egl {
            egl.swap().expect("present Wayland EGL window");
        }
        unsafe {
            (self.inner.lib.display_flush)(self.inner.display);
        }
    }

    pub fn set_pointer_hand(&mut self, hand: bool) {
        if self.inner.hand_active == hand {
            return;
        }
        self.inner.hand_active = hand;
        self.inner.apply_cursor();
    }

    pub fn set_overlay_cursor_override(&mut self, active: bool) {
        if self.inner.overlay_blocks_remote_cursor == active {
            return;
        }
        self.inner.overlay_blocks_remote_cursor = active;
        self.inner.apply_cursor();
    }

    pub fn set_remote_cursor_enabled(&mut self, enabled: bool) {
        if self.inner.remote_cursor_enabled == enabled {
            return;
        }
        self.inner.remote_cursor_enabled = enabled;
        self.inner.apply_cursor();
    }

    pub fn set_remote_cursor_rgba(
        &mut self,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
    ) -> bool {
        let Ok(cursor) = (unsafe {
            ShmCursor::create(
                self.inner.lib,
                self.inner.shm,
                width,
                height,
                xhot,
                yhot,
                rgba,
            )
        }) else {
            return false;
        };
        let old = self.inner.remote_cursor.replace(cursor);
        self.inner.apply_cursor();
        if let Some(mut old) = old {
            unsafe { old.destroy(self.inner.lib) };
        }
        true
    }

    pub fn has_native_remote_cursor(&self) -> bool {
        self.inner.remote_cursor_enabled && self.inner.remote_cursor.is_some()
    }

    pub fn is_grabbed(&self) -> bool {
        self.grabbed
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.inner.xdg_toplevel.is_null() || self.inner.is_fullscreen == fullscreen {
            return;
        }
        self.inner.is_fullscreen = fullscreen;
        if fullscreen {
            self.inner.saved_windowed_w = self.inner.logical_width;
            self.inner.saved_windowed_h = self.inner.logical_height;
        }
        unsafe {
            let ver = (self.inner.lib.proxy_get_version)(self.inner.xdg_toplevel);
            if fullscreen {
                let mut args = [WlArg { o: ptr::null_mut() }];
                (self.inner.lib.proxy_marshal_array_flags)(
                    self.inner.xdg_toplevel,
                    11, // set_fullscreen
                    ptr::null(),
                    ver,
                    0,
                    args.as_mut_ptr(),
                );
            } else {
                let mut empty: [WlArg; 0] = [];
                (self.inner.lib.proxy_marshal_array_flags)(
                    self.inner.xdg_toplevel,
                    12, // unset_fullscreen
                    ptr::null(),
                    ver,
                    0,
                    empty.as_mut_ptr(),
                );
            }
            (self.inner.lib.display_flush)(self.inner.display);
        }
    }

    pub fn set_title(&self, title: &str) {
        if self.inner.xdg_toplevel.is_null() {
            return;
        }
        if let Ok(name) = CString::new(title.replace('\0', "")) {
            unsafe {
                let ver = (self.inner.lib.proxy_get_version)(self.inner.xdg_toplevel);
                let mut args = [WlArg { s: name.as_ptr() }];
                (self.inner.lib.proxy_marshal_array_flags)(
                    self.inner.xdg_toplevel,
                    2, // set_title
                    ptr::null(),
                    ver,
                    0,
                    args.as_mut_ptr(),
                );
                (self.inner.lib.display_flush)(self.inner.display);
            }
        }
    }

    pub fn grab_input(&mut self) -> Result<()> {
        if self.grabbed {
            return Ok(());
        }
        ensure!(
            !self.inner.shortcuts_inhibit_mgr.is_null() && !self.inner.seat.is_null(),
            "Wayland compositor does not advertise zwp_keyboard_shortcuts_inhibit_manager_v1"
        );
        unsafe {
            let inner_ptr: *mut c_void = (&mut *self.inner as *mut WlInner).cast();
            let mut args = [
                WlArg { o: ptr::null_mut() },
                WlArg { o: self.inner.surface },
                WlArg { o: self.inner.seat },
            ];
            let inh = (self.inner.lib.proxy_marshal_array_flags)(
                self.inner.shortcuts_inhibit_mgr,
                1, // inhibit_shortcuts
                &SHORTCUTS_INHIBITOR_INTERFACE,
                1,
                0,
                args.as_mut_ptr(),
            );
            ensure!(!inh.is_null(), "inhibit_shortcuts failed");
            (self.inner.lib.proxy_add_listener)(
                inh,
                (&SHORTCUTS_INHIBITOR_LISTENER as *const ShortcutsInhibitorListener).cast(),
                inner_ptr,
            );
            self.inner.shortcuts_inhibitor = inh;
            (self.inner.lib.display_flush)(self.inner.display);
        }
        self.grabbed = true;
        Ok(())
    }

    pub fn ungrab_input(&mut self) {
        if !self.inner.shortcuts_inhibitor.is_null() {
            unsafe {
                let mut empty: [WlArg; 0] = [];
                (self.inner.lib.proxy_marshal_array_flags)(
                    self.inner.shortcuts_inhibitor,
                    0, // destroy
                    ptr::null(),
                    1,
                    WL_MARSHAL_FLAG_DESTROY,
                    empty.as_mut_ptr(),
                );
                (self.inner.lib.display_flush)(self.inner.display);
            }
            self.inner.shortcuts_inhibitor = ptr::null_mut();
        }
        self.grabbed = false;
    }

    pub fn connection_fd(&self) -> i32 {
        unsafe { (self.inner.lib.display_get_fd)(self.inner.display) }
    }

    pub fn events(&mut self) -> Vec<WindowEvent> {
        let lib = self.inner.lib;
        let display = self.inner.display;
        unsafe {
            (lib.display_dispatch_pending)(display);
            if (lib.display_prepare_read)(display) == 0 {
                let fd = (lib.display_get_fd)(display);
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if libc::poll(&mut pfd, 1, 0) > 0 {
                    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                        && (pfd.revents & libc::POLLIN) == 0
                    {
                        (lib.display_cancel_read)(display);
                        self.inner.events.push(WindowEvent::Close);
                    } else if (pfd.revents & libc::POLLIN) != 0 {
                        if (lib.display_read_events)(display) < 0 {
                            self.inner.events.push(WindowEvent::Close);
                        }
                    } else {
                        (lib.display_cancel_read)(display);
                    }
                } else {
                    (lib.display_cancel_read)(display);
                }
                (lib.display_dispatch_pending)(display);
            }
            (lib.display_flush)(display);
        }
        self.width = self.inner.physical_width;
        self.height = self.inner.physical_height;
        std::mem::take(&mut self.inner.events)
    }
}

fn fallback_arrow_cursor_rgba() -> Vec<u8> {
    const ROWS: [&str; 16] = [
        "XX..............",
        "XWX.............",
        "XWWX............",
        "XWWWX...........",
        "XWWWWX..........",
        "XWWWWWX.........",
        "XWWWWWWX........",
        "XWWWWWWWX.......",
        "XWWWWWWWWX......",
        "XWWWWWXXXX......",
        "XWWXWWX.........",
        "XWX.XWWX........",
        "XX..XWWX........",
        ".....XWWX.......",
        ".....XWWX.......",
        "......XX........",
    ];
    let mut out = vec![0u8; 16 * 16 * 4];
    for (y, row) in ROWS.iter().enumerate() {
        for (x, ch) in row.bytes().enumerate() {
            let off = (y * 16 + x) * 4;
            match ch {
                b'X' => out[off..off + 4].copy_from_slice(&[0x10, 0x10, 0x10, 0xff]),
                b'W' => out[off..off + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]),
                _ => {}
            }
        }
    }
    out
}

fn cleanup_wl_inner(inner: &mut WlInner) {
    let lib = inner.lib;
    unsafe {
        if let Some(mut cursor) = inner.remote_cursor.take() {
            cursor.destroy(lib);
        }
        if let Some(mut cursor) = inner.fallback_arrow_cursor.take() {
            cursor.destroy(lib);
        }
        if !inner.shortcuts_inhibitor.is_null() {
            let mut empty: [WlArg; 0] = [];
            (lib.proxy_marshal_array_flags)(
                inner.shortcuts_inhibitor,
                0,
                ptr::null(),
                1,
                WL_MARSHAL_FLAG_DESTROY,
                empty.as_mut_ptr(),
            );
            inner.shortcuts_inhibitor = ptr::null_mut();
        }
        if !inner.egl_window.is_null() {
            (lib.egl_window_destroy)(inner.egl_window);
            inner.egl_window = ptr::null_mut();
        }
        for proxy in [
            &mut inner.cursor_shape_dev,
            &mut inner.decoration,
            &mut inner.fractional_scale,
            &mut inner.viewport,
            &mut inner.xdg_toplevel,
            &mut inner.xdg_surface,
            &mut inner.cursor_surface,
            &mut inner.surface,
            &mut inner.pointer,
            &mut inner.keyboard,
            &mut inner.touch,
            &mut inner.seat,
            &mut inner.shortcuts_inhibit_mgr,
            &mut inner.cursor_shape_mgr,
            &mut inner.viewporter,
            &mut inner.fractional_scale_mgr,
            &mut inner.decoration_mgr,
            &mut inner.wm_base,
            &mut inner.shm,
            &mut inner.compositor,
        ] {
            if !proxy.is_null() {
                (lib.proxy_destroy)(*proxy);
                *proxy = ptr::null_mut();
            }
        }
        if !inner.display.is_null() {
            (lib.display_disconnect)(inner.display);
            inner.display = ptr::null_mut();
        }
    }
}

impl Drop for WaylandWindow {
    fn drop(&mut self) {
        self.ungrab_input();
        drop(self.egl.take());
        cleanup_wl_inner(&mut self.inner);
    }
}

pub fn should_use_wayland_viewer() -> bool {
    match std::env::var("IROH_VIEW_VIEWER_BACKEND").as_deref() {
        Ok("x11") => return false,
        Ok("wayland") => return true,
        _ => (),
    }
    if std::env::var("IROH_VIEW_RENDERER").as_deref() == Ok("glx") {
        return false;
    }
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_client_and_egl_libraries_load_and_button_mapping_matches_x11() {
        assert!(wl_lib().is_ok(), "libwayland-client and libwayland-egl should load");
        assert_eq!(linux_button_to_x11(0x110), Some(1));
        assert_eq!(linux_button_to_x11(0x112), Some(2));
        assert_eq!(linux_button_to_x11(0x111), Some(3));
        assert_eq!(linux_button_to_x11(0x113), Some(8));
        assert_eq!(linux_button_to_x11(0x114), Some(9));
        assert_eq!(linux_button_to_x11(0x999), None);

        let arrow = fallback_arrow_cursor_rgba();
        assert_eq!(arrow.len(), 16 * 16 * 4);
        assert!(arrow.chunks_exact(4).any(|px| px == [0xff, 0xff, 0xff, 0xff]));
        assert!(arrow.chunks_exact(4).any(|px| px == [0x10, 0x10, 0x10, 0xff]));
    }
}
