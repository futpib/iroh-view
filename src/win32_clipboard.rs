//! Windows Win32 Clipboard worker backed by a dedicated message-only window (`HWND_MESSAGE`)
//! and `AddClipboardFormatListener` / `WM_CLIPBOARDUPDATE`.
//!
//! Preserves the exact non-UI privacy invariant: `AddClipboardFormatListener` is ONLY registered
//! when `watch_local` is true (never on the viewer under default policy). Clipboard contents are
//! never logged.

#![cfg(windows)]

use crate::{protocol::MAX_CLIPBOARD_BYTES, win32_desktop::to_wide_null};
use anyhow::{Context, Result, bail};
use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicIsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
                IsClipboardFormatAvailable, OpenClipboard, RemoveClipboardFormatListener,
                SetClipboardData,
            },
            LibraryLoader::GetModuleHandleW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            HWND_MESSAGE, MSG, PostMessageW, PostQuitMessage, RegisterClassW, WM_APP,
            WM_CLIPBOARDUPDATE, WNDCLASSW,
        },
    },
    core::PCWSTR,
};

const CF_UNICODETEXT: u32 = 13;
const WM_CLIP_WAKE: u32 = WM_APP + 1;

enum WorkerCommand {
    SetText(String),
    SetWatchLocal(bool),
    ReadOnce(mpsc::SyncSender<Result<Option<String>>>),
    Shutdown,
}

pub struct ClipboardWorker {
    cmd_tx: Option<mpsc::SyncSender<WorkerCommand>>,
    hwnd_raw: Arc<AtomicIsize>,
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ClipboardWorker {
    pub fn spawn<F>(_prefer_wayland: bool, initial_watch_local: bool, on_change: F) -> Result<Self>
    where
        F: FnMut(String) + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCommand>(32);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize>>(1);
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let hwnd_shared = hwnd_raw.clone();
        let shutdown_shared = shutdown.clone();

        let thread = thread::Builder::new()
            .name("clipboard-sync".into())
            .spawn(move || {
                run_win32_clipboard_thread(
                    initial_watch_local,
                    cmd_rx,
                    ready_tx,
                    hwnd_shared,
                    shutdown_shared,
                    on_change,
                );
            })?;

        match ready_rx.recv() {
            Ok(Ok(raw)) => {
                hwnd_raw.store(raw, Ordering::Release);
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                bail!("Win32 clipboard worker exited during initialization");
            }
        }

        Ok(Self {
            cmd_tx: Some(cmd_tx),
            hwnd_raw,
            shutdown,
            thread: Some(thread),
        })
    }

    pub fn backend_name(&self) -> &'static str {
        "Win32"
    }

    fn wake(&self) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_CLIP_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn set_text(&self, text: String) {
        if let Some(tx) = &self.cmd_tx
            && tx.try_send(WorkerCommand::SetText(text)).is_ok()
        {
            self.wake();
        }
    }

    pub fn set_watch_local(&self, enabled: bool) {
        if let Some(tx) = &self.cmd_tx
            && tx.try_send(WorkerCommand::SetWatchLocal(enabled)).is_ok()
        {
            self.wake();
        }
    }

    pub fn read_once(&self, timeout: Duration) -> Result<Option<String>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .as_ref()
            .context("clipboard worker unavailable")?
            .send(WorkerCommand::ReadOnce(tx))
            .context("clipboard worker unavailable")?;
        self.wake();
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => bail!("timed out reading local clipboard"),
        }
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(WorkerCommand::Shutdown);
        }
        self.wake();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

unsafe extern "system" fn clip_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn open_clipboard_retry(hwnd: HWND) -> Result<()> {
    for _ in 0..10 {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    bail!("OpenClipboard failed (clipboard busy)")
}

fn read_clipboard_text(hwnd: HWND) -> Result<Option<String>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(None);
        }
        open_clipboard_retry(hwnd)?;
        struct ClipGuard;
        impl Drop for ClipGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseClipboard();
                }
            }
        }
        let _guard = ClipGuard;

        let handle = match GetClipboardData(CF_UNICODETEXT) {
            Ok(h) if !h.0.is_null() => h,
            _ => return Ok(None),
        };
        let ptr = GlobalLock(windows::Win32::Foundation::HGLOBAL(handle.0)) as *const u16;
        if ptr.is_null() {
            return Ok(None);
        }
        let max_units = (MAX_CLIPBOARD_BYTES / 2) + 2;
        let mut len = 0usize;
        while len < max_units && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(handle.0));
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return Ok(None);
        }
        Ok(Some(text))
    }
}

fn write_clipboard_text(hwnd: HWND, text: &str) -> Result<()> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Ok(());
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        open_clipboard_retry(hwnd)?;
        struct ClipGuard;
        impl Drop for ClipGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseClipboard();
                }
            }
        }
        let _guard = ClipGuard;
        EmptyClipboard().context("EmptyClipboard failed")?;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len).context("GlobalAlloc failed")?;
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            bail!("GlobalLock failed");
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hmem);
        SetClipboardData(
            CF_UNICODETEXT,
            Some(windows::Win32::Foundation::HANDLE(hmem.0)),
        )
        .context("SetClipboardData failed")?;
        Ok(())
    }
}

fn run_win32_clipboard_thread<F>(
    initial_watch_local: bool,
    cmd_rx: mpsc::Receiver<WorkerCommand>,
    ready_tx: mpsc::SyncSender<Result<isize>>,
    hwnd_shared: Arc<AtomicIsize>,
    shutdown: Arc<AtomicBool>,
    mut on_change: F,
) where
    F: FnMut(String),
{
    let class_name = to_wide_null("IrohViewClipboardWatcher");
    let hwnd = unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(clip_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        match CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready_tx.send(Err(anyhow::anyhow!(
                    "CreateWindowExW(HWND_MESSAGE) failed: {e}"
                )));
                return;
            }
        }
    };

    hwnd_shared.store(hwnd.0 as isize, Ordering::Release);
    let mut watching = false;
    if initial_watch_local {
        if unsafe { AddClipboardFormatListener(hwnd) }.is_ok() {
            watching = true;
        }
    }
    let _ = ready_tx.send(Ok(hwnd.0 as isize));

    let mut ignore_next_self_update = false;
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0).0 };
        if ret <= 0 {
            break;
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if msg.message == WM_CLIPBOARDUPDATE {
            if ignore_next_self_update {
                ignore_next_self_update = false;
            } else if watching
                && let Ok(Some(text)) = read_clipboard_text(hwnd)
            {
                on_change(text);
            }
        } else if msg.message == WM_CLIP_WAKE {
            loop {
                match cmd_rx.try_recv() {
                    Ok(WorkerCommand::SetText(text)) => {
                        ignore_next_self_update = watching;
                        let _ = write_clipboard_text(hwnd, &text);
                    }
                    Ok(WorkerCommand::SetWatchLocal(enable)) => {
                        if enable && !watching {
                            if unsafe { AddClipboardFormatListener(hwnd) }.is_ok() {
                                watching = true;
                            }
                        } else if !enable && watching {
                            unsafe {
                                let _ = RemoveClipboardFormatListener(hwnd);
                            }
                            watching = false;
                        }
                    }
                    Ok(WorkerCommand::ReadOnce(reply)) => {
                        let _ = reply.send(read_clipboard_text(hwnd));
                    }
                    Ok(WorkerCommand::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                        unsafe {
                            PostQuitMessage(0);
                        }
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        } else {
            unsafe {
                DispatchMessageW(&msg);
            }
        }
    }

    hwnd_shared.store(0, Ordering::Release);
    unsafe {
        if watching {
            let _ = RemoveClipboardFormatListener(hwnd);
        }
        let _ = DestroyWindow(hwnd);
    }
}
