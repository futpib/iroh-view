//! Shared host-side multi-viewer coordination hubs:
//! - [`EncodeKey`] + [`bitrate_bucket_kbps`]: groups viewers with compatible capture/encode
//!   parameters onto a single live hardware/software capture+encode track, while allowing
//!   divergent links or codecs to split cleanly and re-converge automatically.
//! - [`SingleFlightMap`]: race-free refcounted sharing of active tracks across concurrent
//!   viewers connecting, disconnecting, or switching displays/windows live.
//! - [`InputArbiter`]: per-viewer held key/button tracking so one viewer's `ReleaseAll`,
//!   source switch, or disconnect never drops keys or drags held by another viewer.
//! - [`SharedAudioHub`]: single host audio loopback capture + Opus encode fanned out to all
//!   audio-subscribed viewers with independent per-viewer sequence numbers.
//! - [`SharedClipboardHub`]: single host clipboard watcher + host-wide echo filter that keeps
//!   the host and all connected viewers synchronized without feedback loops.
//! - [`SharedMicHub`]: exclusive host virtual-microphone ownership with clean release on mute
//!   or disconnect and explicit owner reporting when busy.
//! - [`SharedWebcamHub`]: exclusive host virtual-webcam ownership with clean release on stop
//!   or disconnect and explicit owner reporting when busy.

use crate::{
    audio,
    clipboard::{ClipboardWorker, HostClipboardFilter},
    codec::EncodeQuality,
    protocol::{ClipboardText, Input, MediaChannel, MediaFrame, ServerMessage},
};
use anyhow::Result;
use iroh::EndpointId;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::sync::mpsc;

/// Unique per-connection identifier within a running host process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewerId(pub u64);

/// Frame or control item delivered from shared host hubs to an individual viewer connection.
pub enum HubOutput {
    Control(ServerMessage),
    Frame(MediaFrame, Instant, Instant),
}

/// Bitrate quantization ladder (kbps) used to group compatible viewers onto one shared encoder
/// without letting a slow viewer drag down a fast viewer.
const BITRATE_BUCKETS_KBPS: &[u32] = &[
    500, 1_000, 1_500, 2_000, 3_000, 4_000, 6_000, 8_000, 10_000, 12_000, 16_000, 20_000, 24_000,
    32_000, 40_000, 48_000, 64_000, 80_000, 100_000,
];

/// Map a requested bitrate to a coarse sharing bucket.
///
/// Constant-QP encoders ignore bitrate, so they collapse to bucket `0`.
pub fn bitrate_bucket_kbps(bitrate_kbps: u32, qp: Option<u8>) -> u32 {
    if qp.is_some() {
        return 0;
    }
    if bitrate_kbps == 0 {
        return BITRATE_BUCKETS_KBPS[0];
    }
    let mut best = BITRATE_BUCKETS_KBPS[0];
    let mut best_dist = bitrate_kbps.abs_diff(best);
    for &b in &BITRATE_BUCKETS_KBPS[1..] {
        let dist = bitrate_kbps.abs_diff(b);
        if dist <= best_dist {
            best = b;
            best_dist = dist;
        }
    }
    if bitrate_kbps > *BITRATE_BUCKETS_KBPS.last().unwrap() {
        // Above 100 Mbps, quantize to 20 Mbps steps.
        return bitrate_kbps.div_ceil(20_000) * 20_000;
    }
    best
}

/// Key identifying a shareable capture + encode pipeline across concurrent viewers.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EncodeKey {
    pub source_id: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bucket_kbps: u32,
    pub encoder_choice: String,
    pub capture_choice: String,
    pub qp: Option<u8>,
    pub bit10: bool,
    pub hdr: bool,
    pub yuv444: bool,
    pub intra_refresh: bool,
    pub quality: EncodeQuality,
    pub mirror_guard: bool,
    pub cursor_metadata: bool,
    pub is_locked: bool,
}

impl EncodeKey {
    /// Returns true if only the bitrate bucket differs between `self` and `other`.
    pub fn differs_only_in_bitrate(&self, other: &Self) -> bool {
        self.source_id == other.source_id
            && self.width == other.width
            && self.height == other.height
            && self.fps == other.fps
            && self.encoder_choice == other.encoder_choice
            && self.capture_choice == other.capture_choice
            && self.qp == other.qp
            && self.bit10 == other.bit10
            && self.hdr == other.hdr
            && self.yuv444 == other.yuv444
            && self.intra_refresh == other.intra_refresh
            && self.quality == other.quality
            && self.mirror_guard == other.mirror_guard
            && self.cursor_metadata == other.cursor_metadata
            && self.is_locked == other.is_locked
            && self.bitrate_bucket_kbps != other.bitrate_bucket_kbps
    }
}

/// Slot state for race-free single-flight creation of shared tracks.
enum Slot<V, E> {
    Starting(Arc<(Mutex<Option<std::result::Result<Arc<V>, E>>>, Condvar)>),
    Ready(Arc<V>),
}

/// Thread-safe map ensuring at most one producer is constructed per key even when multiple
/// viewers connect or switch onto the same source simultaneously.
///
/// The internal mutex is NEVER held while `init` runs.
pub struct SingleFlightMap<K, V, E> {
    inner: Mutex<HashMap<K, Slot<V, E>>>,
}

impl<K, V, E> Default for SingleFlightMap<K, V, E> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone, V, E: Clone> SingleFlightMap<K, V, E> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the existing live value for `key`, wait for an in-flight initializer if another
    /// viewer is creating it right now, or run `init` to create and publish it.
    ///
    /// `is_alive` lets callers reject a value that just entered teardown so a fresh one is
    /// created cleanly instead of attaching to a dying producer.
    pub fn get_or_try_init<F, A>(
        &self,
        key: K,
        is_alive: A,
        init: F,
    ) -> std::result::Result<(Arc<V>, bool), E>
    where
        F: FnOnce() -> std::result::Result<Arc<V>, E>,
        A: Fn(&V) -> bool,
    {
        loop {
            let waiter = {
                let mut map = self.inner.lock().unwrap();
                match map.get(&key) {
                    Some(Slot::Ready(v)) if is_alive(v) => return Ok((v.clone(), false)),
                    Some(Slot::Ready(_)) => {
                        map.remove(&key);
                        let cell = Arc::new((Mutex::new(None), Condvar::new()));
                        map.insert(key.clone(), Slot::Starting(cell.clone()));
                        Err(cell)
                    }
                    Some(Slot::Starting(cell)) => Ok(cell.clone()),
                    None => {
                        let cell = Arc::new((Mutex::new(None), Condvar::new()));
                        map.insert(key.clone(), Slot::Starting(cell.clone()));
                        Err(cell)
                    }
                }
            };

            match waiter {
                Ok(cell) => {
                    let (lock, cvar) = &*cell;
                    let mut guard = lock.lock().unwrap();
                    while guard.is_none() {
                        guard = cvar.wait(guard).unwrap();
                    }
                    match guard.as_ref().unwrap() {
                        Ok(v) if is_alive(v) => return Ok((v.clone(), false)),
                        Ok(_) => continue,
                        Err(e) => return Err(e.clone()),
                    }
                }
                Err(cell) => {
                    struct CleanupGuard<'a, K: Eq + Hash, V, E> {
                        map: &'a Mutex<HashMap<K, Slot<V, E>>>,
                        key: K,
                        cell: Arc<(Mutex<Option<std::result::Result<Arc<V>, E>>>, Condvar)>,
                        done: bool,
                    }
                    impl<K: Eq + Hash, V, E> Drop for CleanupGuard<'_, K, V, E> {
                        fn drop(&mut self) {
                            if !self.done {
                                let mut map = self.map.lock().unwrap();
                                if matches!(map.get(&self.key), Some(Slot::Starting(c)) if Arc::ptr_eq(c, &self.cell))
                                {
                                    map.remove(&self.key);
                                }
                            }
                        }
                    }

                    let mut cleanup = CleanupGuard {
                        map: &self.inner,
                        key: key.clone(),
                        cell: cell.clone(),
                        done: false,
                    };
                    let res = init();
                    {
                        let mut map = self.inner.lock().unwrap();
                        match &res {
                            Ok(v) => {
                                map.insert(key.clone(), Slot::Ready(v.clone()));
                            }
                            Err(_) => {
                                if matches!(map.get(&key), Some(Slot::Starting(c)) if Arc::ptr_eq(c, &cell))
                                {
                                    map.remove(&key);
                                }
                            }
                        }
                    }
                    cleanup.done = true;
                    {
                        let (lock, cvar) = &*cell;
                        let mut guard = lock.lock().unwrap();
                        *guard = Some(res.clone());
                        cvar.notify_all();
                    }
                    return res.map(|v| (v, true));
                }
            }
        }
    }

    /// Remove `key` only if it currently points to `expected` (`Arc::ptr_eq`).
    pub fn remove_if_same(&self, key: &K, expected: &Arc<V>) -> bool {
        let mut map = self.inner.lock().unwrap();
        if matches!(map.get(key), Some(Slot::Ready(v)) if Arc::ptr_eq(v, expected)) {
            map.remove(key);
            true
        } else {
            false
        }
    }

    /// Move a live entry from `old_key` to `new_key` if `old_key` still points to `expected`
    /// and `new_key` is currently vacant. Returns `true` if re-keyed in place.
    pub fn rekey_if_vacant(&self, old_key: &K, new_key: K, expected: &Arc<V>) -> bool {
        let mut map = self.inner.lock().unwrap();
        if map.contains_key(&new_key) {
            return false;
        }
        if matches!(map.get(old_key), Some(Slot::Ready(v)) if Arc::ptr_eq(v, expected)) {
            map.remove(old_key);
            map.insert(new_key, Slot::Ready(expected.clone()));
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }
}

#[derive(Default)]
struct ViewerHeldInput {
    /// Held keysym -> last source id that pressed it.
    keys: HashMap<u64, u64>,
    /// Held mouse button -> last source id that pressed it.
    buttons: HashMap<u32, u64>,
}

/// Arbitrates keyboard & mouse button holds across concurrent viewers so one viewer's
/// `ReleaseAll`, window switch, or disconnect never drops keys or drags held by another viewer.
#[derive(Default)]
pub struct InputArbiter {
    viewers: Mutex<HashMap<ViewerId, ViewerHeldInput>>,
}

impl InputArbiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, viewer: ViewerId) {
        self.viewers.lock().unwrap().entry(viewer).or_default();
    }

    /// Filter a single viewer's input event into the OS-level input events to inject.
    pub fn filter(&self, viewer: ViewerId, event: Input) -> Vec<Input> {
        let mut viewers = self.viewers.lock().unwrap();
        viewers.entry(viewer).or_default();
        match event {
            Input::Key {
                source,
                keysym,
                down: true,
            } => {
                viewers.get_mut(&viewer).unwrap().keys.insert(keysym, source);
                vec![Input::Key {
                    source,
                    keysym,
                    down: true,
                }]
            }
            Input::Key {
                source,
                keysym,
                down: false,
            } => {
                viewers.get_mut(&viewer).unwrap().keys.remove(&keysym);
                let still_held = viewers
                    .iter()
                    .any(|(&other, state)| other != viewer && state.keys.contains_key(&keysym));
                if still_held {
                    Vec::new()
                } else {
                    vec![Input::Key {
                        source,
                        keysym,
                        down: false,
                    }]
                }
            }
            Input::Button {
                source,
                button,
                down: true,
            } => {
                viewers
                    .get_mut(&viewer)
                    .unwrap()
                    .buttons
                    .insert(button, source);
                vec![Input::Button {
                    source,
                    button,
                    down: true,
                }]
            }
            Input::Button {
                source,
                button,
                down: false,
            } => {
                viewers.get_mut(&viewer).unwrap().buttons.remove(&button);
                let still_held = viewers
                    .iter()
                    .any(|(&other, state)| other != viewer && state.buttons.contains_key(&button));
                if still_held {
                    Vec::new()
                } else {
                    vec![Input::Button {
                        source,
                        button,
                        down: false,
                    }]
                }
            }
            Input::ReleaseAll => {
                let held = viewers.get_mut(&viewer).map(std::mem::take).unwrap_or_default();
                let mut out = release_exclusive(&held, viewer, &viewers);
                if viewers.len() <= 1 {
                    out.push(Input::ReleaseAll);
                }
                out
            }
            other => vec![other],
        }
    }

    /// Unregister a disconnecting viewer and return release events for any keys/buttons it
    /// exclusively held (plus `ReleaseAll` when the final viewer disconnects).
    pub fn unregister(&self, viewer: ViewerId) -> Vec<Input> {
        let mut viewers = self.viewers.lock().unwrap();
        let held = viewers.remove(&viewer).unwrap_or_default();
        let mut out = release_exclusive(&held, viewer, &viewers);
        if viewers.is_empty() {
            out.push(Input::ReleaseAll);
        }
        out
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.viewers.lock().unwrap().len()
    }
}

fn release_exclusive(
    held: &ViewerHeldInput,
    viewer: ViewerId,
    others: &HashMap<ViewerId, ViewerHeldInput>,
) -> Vec<Input> {
    let mut out = Vec::with_capacity(held.keys.len() + held.buttons.len());
    for (&button, &source) in &held.buttons {
        let held_elsewhere = others
            .iter()
            .any(|(&id, st)| id != viewer && st.buttons.contains_key(&button));
        if !held_elsewhere {
            out.push(Input::Button {
                source,
                button,
                down: false,
            });
        }
    }
    for (&keysym, &source) in &held.keys {
        let held_elsewhere = others
            .iter()
            .any(|(&id, st)| id != viewer && st.keys.contains_key(&keysym));
        if !held_elsewhere {
            out.push(Input::Key {
                source,
                keysym,
                down: false,
            });
        }
    }
    out
}

struct AudioSubscriber {
    viewer: ViewerId,
    tx: mpsc::Sender<HubOutput>,
    seq: Arc<AtomicU64>,
}

struct AudioHubState {
    subscribers: Vec<AudioSubscriber>,
    stop: Option<Arc<AtomicBool>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// Shares a single host audio loopback capture + Opus encoder across all audio-enabled viewers.
pub struct SharedAudioHub {
    state: Arc<Mutex<AudioHubState>>,
}

impl Default for SharedAudioHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedAudioHub {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(AudioHubState {
                subscribers: Vec::new(),
                stop: None,
                worker: None,
            })),
        }
    }

    pub fn subscribe(&self, viewer: ViewerId, tx: mpsc::Sender<HubOutput>) -> AudioLease {
        let mut st = self.state.lock().unwrap();
        st.subscribers.push(AudioSubscriber {
            viewer,
            tx,
            seq: Arc::new(AtomicU64::new(0)),
        });
        if st.worker.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let state_w = self.state.clone();
            match std::thread::Builder::new()
                .name("audio-capture-hub".into())
                .spawn(move || {
                    let result: Result<()> = (|| {
                        let mut audio = audio::Capture::new()?;
                        while !stop_w.load(Ordering::Relaxed) {
                            let captured = Instant::now();
                            if let Some(frame) = audio.frame()? {
                                let enqueued = Instant::now();
                                let mut guard = state_w.lock().unwrap();
                                guard.subscribers.retain(|sub| {
                                    if sub.tx.is_closed() {
                                        return false;
                                    }
                                    let seq = sub.seq.fetch_add(1, Ordering::Relaxed) + 1;
                                    let mut cloned = frame.clone();
                                    cloned.channel = MediaChannel::Audio;
                                    cloned.sequence = seq;
                                    let _ = sub.tx.try_send(HubOutput::Frame(
                                        cloned, captured, enqueued,
                                    ));
                                    true
                                });
                                if guard.subscribers.is_empty() {
                                    break;
                                }
                            }
                        }
                        Ok(())
                    })();
                    if let Err(e) = result {
                        eprintln!(
                            "Host audio capture unavailable ({e:#}); continuing with video only"
                        );
                    }
                    let mut guard = state_w.lock().unwrap();
                    if guard
                        .stop
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, &stop_w))
                    {
                        guard.stop = None;
                        guard.worker = None;
                    }
                }) {
                Ok(handle) => {
                    st.stop = Some(stop);
                    st.worker = Some(handle);
                }
                Err(e) => {
                    eprintln!("Host audio capture thread spawn failed ({e:#})");
                }
            }
        }
        AudioLease {
            viewer,
            state: self.state.clone(),
        }
    }
}

pub struct AudioLease {
    viewer: ViewerId,
    state: Arc<Mutex<AudioHubState>>,
}

impl Drop for AudioLease {
    fn drop(&mut self) {
        let handle = {
            let mut st = self.state.lock().unwrap();
            st.subscribers.retain(|s| s.viewer != self.viewer);
            if st.subscribers.is_empty() {
                if let Some(stop) = st.stop.take() {
                    stop.store(true, Ordering::Release);
                }
                st.worker.take()
            } else {
                None
            }
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

struct ClipboardHubState {
    subscribers: Vec<(ViewerId, mpsc::Sender<HubOutput>)>,
    worker: Option<ClipboardWorker>,
    backend_name: Option<String>,
}

/// Shares one host clipboard watcher + echo filter across all clipboard-enabled viewers.
pub struct SharedClipboardHub {
    state: Arc<Mutex<ClipboardHubState>>,
    filter: Arc<Mutex<HostClipboardFilter>>,
}

impl Default for SharedClipboardHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedClipboardHub {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ClipboardHubState {
                subscribers: Vec::new(),
                worker: None,
                backend_name: None,
            })),
            filter: Arc::new(Mutex::new(HostClipboardFilter::default())),
        }
    }

    pub fn subscribe(
        &self,
        viewer: ViewerId,
        tx: mpsc::Sender<HubOutput>,
    ) -> Result<(ClipboardLease, String)> {
        let mut st = self.state.lock().unwrap();
        if st.worker.is_none() {
            let state_w = self.state.clone();
            let filter_w = self.filter.clone();
            #[cfg(unix)]
            let prefer_wayland = crate::desktop::is_wayland_host();
            #[cfg(windows)]
            let prefer_wayland = false;
            let worker = ClipboardWorker::spawn(prefer_wayland, true, move |text| {
                let filtered = filter_w.lock().unwrap().accept_local_change(text);
                if let Some(clip) = filtered {
                    let mut guard = state_w.lock().unwrap();
                    guard.subscribers.retain(|(_, sub_tx)| {
                        if sub_tx.is_closed() {
                            return false;
                        }
                        let _ = sub_tx.try_send(HubOutput::Control(ServerMessage::Clipboard {
                            text: clip.clone(),
                        }));
                        true
                    });
                }
            })?;
            let backend = worker.backend_name().to_owned();
            st.backend_name = Some(backend);
            st.worker = Some(worker);
        }
        let backend = st.backend_name.clone().unwrap_or_default();
        st.subscribers.push((viewer, tx));
        Ok((
            ClipboardLease {
                viewer,
                state: self.state.clone(),
            },
            backend,
        ))
    }

    /// Apply a clipboard update sent by `sender_viewer`: updates the host clipboard (recording it
    /// in the shared echo filter so the watcher does not bounce it back) and fans it out to all
    /// *other* connected clipboard subscribers.
    pub fn write_from_viewer(&self, sender_viewer: ViewerId, text: ClipboardText) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(worker) = &st.worker else {
            return false;
        };
        self.filter.lock().unwrap().record_remote_write(&text);
        worker.set_text(text.clone().into_inner());
        st.subscribers.retain(|(id, sub_tx)| {
            if sub_tx.is_closed() {
                return false;
            }
            if *id != sender_viewer {
                let _ = sub_tx.try_send(HubOutput::Control(ServerMessage::Clipboard {
                    text: text.clone(),
                }));
            }
            true
        });
        true
    }
}

pub struct ClipboardLease {
    viewer: ViewerId,
    state: Arc<Mutex<ClipboardHubState>>,
}

impl Drop for ClipboardLease {
    fn drop(&mut self) {
        let worker_to_drop = {
            let mut st = self.state.lock().unwrap();
            st.subscribers.retain(|(id, _)| *id != self.viewer);
            if st.subscribers.is_empty() {
                st.backend_name = None;
                st.worker.take()
            } else {
                None
            }
        };
        // Drop the worker AFTER releasing `self.state` so any in-flight `on_change` callback
        // locking `self.state` cannot AB-BA deadlock with `ClipboardWorker::drop`'s thread join.
        drop(worker_to_drop);
    }
}

#[derive(Clone, Debug)]
struct MicOwner {
    viewer: ViewerId,
    client: EndpointId,
}

/// Arbitrates exclusive ownership of the host's virtual microphone across concurrent viewers.
#[derive(Default)]
pub struct SharedMicHub {
    owner: Arc<Mutex<Option<MicOwner>>>,
}

impl SharedMicHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempt to claim exclusive host virtual-microphone ownership for `viewer`.
    /// Returns `Err(other_client)` if another viewer already holds the mic.
    pub fn try_claim(
        &self,
        viewer: ViewerId,
        client: EndpointId,
    ) -> std::result::Result<MicClaim, EndpointId> {
        let mut guard = self.owner.lock().unwrap();
        if let Some(existing) = guard.as_ref()
            && existing.viewer != viewer
        {
            return Err(existing.client);
        }
        *guard = Some(MicOwner { viewer, client });
        Ok(MicClaim {
            viewer,
            owner: self.owner.clone(),
        })
    }
}

/// RAII claim releasing virtual-microphone ownership automatically on mute, error, or disconnect.
#[derive(Debug)]
pub struct MicClaim {
    viewer: ViewerId,
    owner: Arc<Mutex<Option<MicOwner>>>,
}

impl Drop for MicClaim {
    fn drop(&mut self) {
        let mut guard = self.owner.lock().unwrap();
        if guard.as_ref().is_some_and(|o| o.viewer == self.viewer) {
            *guard = None;
        }
    }
}

/// Arbitrates exclusive ownership of the host's virtual webcam across concurrent viewers.
#[derive(Default)]
pub struct SharedWebcamHub {
    owner: Arc<Mutex<Option<MicOwner>>>,
}

impl SharedWebcamHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempt to claim exclusive host virtual-webcam ownership for `viewer`.
    /// Returns `Err(other_client)` if another viewer already holds the virtual webcam.
    pub fn try_claim(
        &self,
        viewer: ViewerId,
        client: EndpointId,
    ) -> std::result::Result<WebcamClaim, EndpointId> {
        let mut guard = self.owner.lock().unwrap();
        if let Some(existing) = guard.as_ref()
            && existing.viewer != viewer
        {
            return Err(existing.client);
        }
        *guard = Some(MicOwner { viewer, client });
        Ok(WebcamClaim {
            viewer,
            owner: self.owner.clone(),
        })
    }
}

/// RAII claim releasing virtual-webcam ownership automatically on stop, error, or disconnect.
#[derive(Debug)]
pub struct WebcamClaim {
    viewer: ViewerId,
    owner: Arc<Mutex<Option<MicOwner>>>,
}

impl Drop for WebcamClaim {
    fn drop(&mut self) {
        let mut guard = self.owner.lock().unwrap();
        if guard.as_ref().is_some_and(|o| o.viewer == self.viewer) {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn bitrate_buckets_group_nearby_rates_and_collapse_constant_qp() {
        assert_eq!(bitrate_bucket_kbps(25_000, Some(22)), 0);
        assert_eq!(bitrate_bucket_kbps(4_000, Some(22)), 0);
        assert_eq!(bitrate_bucket_kbps(15_500, None), 16_000);
        assert_eq!(bitrate_bucket_kbps(16_500, None), 16_000);
        assert_ne!(
            bitrate_bucket_kbps(16_000, None),
            bitrate_bucket_kbps(4_000, None)
        );
        assert_eq!(bitrate_bucket_kbps(125_000, None), 140_000);
    }

    #[test]
    fn input_arbiter_isolates_held_keys_and_buttons_across_viewers() {
        let arbiter = InputArbiter::new();
        let a = ViewerId(1);
        let b = ViewerId(2);
        arbiter.register(a);
        arbiter.register(b);

        // Both hold Shift (0xffe1); A also holds 'a' (0x61) and left mouse button (1).
        assert_eq!(
            arbiter.filter(a, Input::Key { source: 10, keysym: 0xffe1, down: true }).len(),
            1
        );
        assert_eq!(
            arbiter.filter(a, Input::Key { source: 10, keysym: 0x61, down: true }).len(),
            1
        );
        assert_eq!(
            arbiter.filter(a, Input::Button { source: 10, button: 1, down: true }).len(),
            1
        );
        assert_eq!(
            arbiter.filter(b, Input::Key { source: 20, keysym: 0xffe1, down: true }).len(),
            1
        );
        assert_eq!(
            arbiter.filter(b, Input::Key { source: 20, keysym: 0x62, down: true }).len(),
            1
        );

        // B releasing Shift must NOT release Shift globally because A still holds it.
        assert!(
            arbiter
                .filter(b, Input::Key { source: 20, keysym: 0xffe1, down: false })
                .is_empty()
        );

        // B calling ReleaseAll releases ONLY 'b' (0x62), never A's Shift/'a'/Button1 or global ReleaseAll.
        let released_b = arbiter.filter(b, Input::ReleaseAll);
        assert_eq!(released_b.len(), 1);
        assert!(matches!(
            released_b[0],
            Input::Key { source: 20, keysym: 0x62, down: false }
        ));

        // B disconnecting does not disturb A's held keys/buttons.
        let on_b_leave = arbiter.unregister(b);
        assert!(on_b_leave.is_empty());

        // Now A disconnecting releases Shift, 'a', Button 1, AND emits final ReleaseAll.
        let on_a_leave = arbiter.unregister(a);
        assert!(on_a_leave.iter().any(|e| matches!(e, Input::Key { keysym: 0xffe1, down: false, .. })));
        assert!(on_a_leave.iter().any(|e| matches!(e, Input::Key { keysym: 0x61, down: false, .. })));
        assert!(on_a_leave.iter().any(|e| matches!(e, Input::Button { button: 1, down: false, .. })));
        assert!(on_a_leave.iter().any(|e| matches!(e, Input::ReleaseAll)));
    }

    #[test]
    fn single_flight_map_deduplicates_concurrent_initializations_and_rekeys_cleanly() {
        let map: Arc<SingleFlightMap<u64, AtomicUsize, String>> = Arc::new(SingleFlightMap::new());
        let init_count = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(6));

        let mut threads = Vec::new();
        for _ in 0..6 {
            let map = map.clone();
            let init_count = init_count.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                map.get_or_try_init(
                    42,
                    |_| true,
                    || {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        let n = init_count.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(Arc::new(AtomicUsize::new(n)))
                    },
                )
                .unwrap()
            }));
        }

        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(init_count.load(Ordering::SeqCst), 1);
        let first = &results[0].0;
        for (val, _) in &results {
            assert!(Arc::ptr_eq(first, val));
        }
        assert_eq!(results.iter().filter(|(_, created)| *created).count(), 1);

        // Re-keying to a vacant key moves the entry atomically.
        assert!(map.rekey_if_vacant(&42, 99, first));
        assert_eq!(map.len(), 1);
        let (found, created) = map
            .get_or_try_init(99, |_| true, || panic!("should reuse"))
            .unwrap();
        assert!(!created);
        assert!(Arc::ptr_eq(first, &found));

        // Removing tears down cleanly.
        assert!(map.remove_if_same(&99, first));
        assert_eq!(map.len(), 0);
    }

    #[test]
    fn mic_hub_enforces_exclusive_ownership_and_releases_on_drop() {
        let hub = SharedMicHub::new();
        let id_a = iroh::SecretKey::from_bytes(&[1u8; 32]).public();
        let id_b = iroh::SecretKey::from_bytes(&[2u8; 32]).public();

        let claim_a = hub.try_claim(ViewerId(1), id_a).expect("viewer A claims mic");
        // Viewer B is cleanly rejected with viewer A's EndpointId.
        assert_eq!(hub.try_claim(ViewerId(2), id_b).unwrap_err(), id_a);
        // Dropping claim A releases immediately for viewer B.
        drop(claim_a);
        let _claim_b = hub.try_claim(ViewerId(2), id_b).expect("viewer B claims mic");
    }

    #[test]
    fn input_arbiter_randomized_multi_viewer_invariants() {
        use std::collections::HashSet;

        let arbiter = InputArbiter::new();
        let mut viewer_keys: [HashSet<u64>; 4] = Default::default();
        let mut viewer_btns: [HashSet<u32>; 4] = Default::default();
        let mut connected = [false; 4];
        let mut os_keys: HashSet<u64> = HashSet::new();
        let mut os_btns: HashSet<u32> = HashSet::new();
        let keys_pool = [0xffe1u64, 0xffe3, 0x61, 0x62, 0x63];
        let btns_pool = [1u32, 2, 3];

        let mut rng: u64 = 0x5eed_cafe_1234_5678;
        let mut next = || -> usize {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (rng >> 33) as usize
        };

        let apply_os = |events: Vec<Input>, os_k: &mut HashSet<u64>, os_b: &mut HashSet<u32>| {
            for ev in events {
                match ev {
                    Input::Key { keysym, down: true, .. } => {
                        os_k.insert(keysym);
                    }
                    Input::Key { keysym, down: false, .. } => {
                        os_k.remove(&keysym);
                    }
                    Input::Button { button, down: true, .. } => {
                        os_b.insert(button);
                    }
                    Input::Button { button, down: false, .. } => {
                        os_b.remove(&button);
                    }
                    Input::ReleaseAll => {
                        os_k.clear();
                        os_b.clear();
                    }
                    _ => {}
                }
            }
        };

        for step in 0..500 {
            let v = next() % 4;
            let vid = ViewerId(v as u64 + 1);
            let op = next() % 10;
            if !connected[v] {
                connected[v] = true;
                arbiter.register(vid);
            } else {
                match op {
                    0..=2 => {
                        let k = keys_pool[next() % keys_pool.len()];
                        let down = next() % 2 == 0;
                        if down {
                            viewer_keys[v].insert(k);
                        } else {
                            viewer_keys[v].remove(&k);
                        }
                        let evs = arbiter.filter(vid, Input::Key { source: 1, keysym: k, down });
                        apply_os(evs, &mut os_keys, &mut os_btns);
                    }
                    3..=5 => {
                        let b = btns_pool[next() % btns_pool.len()];
                        let down = next() % 2 == 0;
                        if down {
                            viewer_btns[v].insert(b);
                        } else {
                            viewer_btns[v].remove(&b);
                        }
                        let evs = arbiter.filter(vid, Input::Button { source: 1, button: b, down });
                        apply_os(evs, &mut os_keys, &mut os_btns);
                    }
                    6..=7 => {
                        viewer_keys[v].clear();
                        viewer_btns[v].clear();
                        let evs = arbiter.filter(vid, Input::ReleaseAll);
                        apply_os(evs, &mut os_keys, &mut os_btns);
                    }
                    _ => {
                        connected[v] = false;
                        viewer_keys[v].clear();
                        viewer_btns[v].clear();
                        let evs = arbiter.unregister(vid);
                        apply_os(evs, &mut os_keys, &mut os_btns);
                    }
                }
            }

            let expected_count = connected.iter().filter(|&&c| c).count();
            assert_eq!(arbiter.active_count(), expected_count, "step {step}");
            let expected_keys: HashSet<u64> = viewer_keys.iter().flatten().copied().collect();
            let expected_btns: HashSet<u32> = viewer_btns.iter().flatten().copied().collect();
            assert_eq!(os_keys, expected_keys, "step {step}: OS held keys diverged");
            assert_eq!(os_btns, expected_btns, "step {step}: OS held buttons diverged");
        }
    }

    #[test]
    fn encode_key_divergence_reconvergence_and_dying_track_rejection() {
        let base = EncodeKey {
            source_id: 1,
            width: 3840,
            height: 2160,
            fps: 60,
            bitrate_bucket_kbps: bitrate_bucket_kbps(16_000, None),
            encoder_choice: "auto".into(),
            capture_choice: "auto".into(),
            qp: None,
            bit10: false,
            hdr: false,
            yuv444: false,
            intra_refresh: false,
            quality: EncodeQuality::High,
            mirror_guard: false,
            cursor_metadata: true,
            is_locked: false,
        };
        let mut slow = base.clone();
        slow.bitrate_bucket_kbps = bitrate_bucket_kbps(4_000, None);
        assert!(base.differs_only_in_bitrate(&slow));

        struct DummyTrack {
            alive: AtomicBool,
            id: usize,
        }

        let map: SingleFlightMap<EncodeKey, DummyTrack, String> = SingleFlightMap::new();
        let (t1, c1) = map
            .get_or_try_init(
                base.clone(),
                |t| t.alive.load(Ordering::Acquire),
                || Ok(Arc::new(DummyTrack { alive: AtomicBool::new(true), id: 1 })),
            )
            .unwrap();
        assert!(c1);

        // Second viewer with matching key shares t1.
        let (t1_shared, c2) = map
            .get_or_try_init(
                base.clone(),
                |t| t.alive.load(Ordering::Acquire),
                || panic!("must reuse t1"),
            )
            .unwrap();
        assert!(!c2);
        assert!(Arc::ptr_eq(&t1, &t1_shared));

        // Viewer 2 diverges to slow bitrate -> gets its own track without affecting Viewer 1.
        let (t2, c3) = map
            .get_or_try_init(
                slow.clone(),
                |t| t.alive.load(Ordering::Acquire),
                || Ok(Arc::new(DummyTrack { alive: AtomicBool::new(true), id: 2 })),
            )
            .unwrap();
        assert!(c3);
        assert_eq!(map.len(), 2);

        // When Viewer 2 tries to rekey back to `base`, rekey_if_vacant returns false because `t1`
        // is already live there -> Viewer 2 drops `t2` and re-converges onto `t1`.
        assert!(!map.rekey_if_vacant(&slow, base.clone(), &t2));
        assert!(map.remove_if_same(&slow, &t2));
        let (t1_again, c4) = map
            .get_or_try_init(
                base.clone(),
                |t| t.alive.load(Ordering::Acquire),
                || panic!("must re-converge onto t1"),
            )
            .unwrap();
        assert!(!c4);
        assert!(Arc::ptr_eq(&t1, &t1_again));

        // Dying track (`alive == false`) is rejected and replaced with a fresh producer.
        t1.alive.store(false, Ordering::Release);
        let (t3, c5) = map
            .get_or_try_init(
                base,
                |t| t.alive.load(Ordering::Acquire),
                || Ok(Arc::new(DummyTrack { alive: AtomicBool::new(true), id: 3 })),
            )
            .unwrap();
        assert!(c5);
        assert_eq!(t3.id, 3);
        assert!(!Arc::ptr_eq(&t1, &t3));
    }

    #[test]
    fn shared_webcam_hub_enforces_exclusive_ownership_and_releases_on_drop() {
        let hub = SharedWebcamHub::new();
        let a_id = ViewerId(10);
        let b_id = ViewerId(20);
        let a_ep = iroh::SecretKey::from_bytes(&[1u8; 32]).public();
        let b_ep = iroh::SecretKey::from_bytes(&[2u8; 32]).public();

        let claim_a = hub.try_claim(a_id, a_ep).expect("first viewer claims webcam");
        assert_eq!(
            hub.try_claim(b_id, b_ep).unwrap_err(),
            a_ep,
            "second viewer must be rejected with current owner's EndpointId"
        );
        // Same viewer re-claiming succeeds cleanly.
        let _claim_a2 = hub.try_claim(a_id, a_ep).unwrap();
        drop(claim_a);
        drop(_claim_a2);

        // Once released, second viewer claims cleanly.
        let claim_b = hub.try_claim(b_id, b_ep).expect("webcam should be free after drop");
        assert_eq!(hub.try_claim(a_id, a_ep).unwrap_err(), b_ep);
        drop(claim_b);
    }
}
