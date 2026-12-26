//! Windows WASAPI audio backend (loopback desktop capture, low-latency render playback,
//! opt-in viewer microphone capture, and virtual-cable microphone output).

#![cfg(windows)]

use crate::{
    audio::{AudioEncoder, SilenceGate, select_virtual_mic_endpoint},
    protocol::MediaFrame,
};
use anyhow::{Context, Result};
use std::{collections::VecDeque, ptr, time::Duration};
use windows::Win32::{
    Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
    Foundation::RPC_E_CHANGED_MODE,
    Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
        IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eConsole, eRender,
    },
    System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    },
};

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(anyhow::anyhow!("CoInitializeEx failed: {hr:?}"))
            }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn pcm_48k_format(channels: u16) -> WAVEFORMATEX {
    let bits_per_sample = 16u16;
    let block_align = channels * (bits_per_sample / 8);
    let sample_rate = 48_000u32;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

fn default_endpoint(capture: bool) -> Result<IMMDevice> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
        let flow = if capture { eCapture } else { eRender };
        enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .context("GetDefaultAudioEndpoint failed")
    }
}

fn endpoint_id(device: &IMMDevice) -> String {
    unsafe {
        let Ok(pwstr) = device.GetId() else {
            return String::new();
        };
        let s = pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(pwstr.0.cast()));
        s
    }
}

fn endpoint_friendly_name(device: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
            return String::new();
        };
        let Ok(val) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return String::new();
        };
        val.to_string()
    }
}

fn find_virtual_mic_render_endpoint(requested: Option<&str>) -> Result<(IMMDevice, String)> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
        let collection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .context("EnumAudioEndpoints(eRender) failed")?;
        let count = collection
            .GetCount()
            .context("IMMDeviceCollection::GetCount failed")?;

        let mut devices = Vec::with_capacity(count as usize);
        let mut meta = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(dev) = collection.Item(i) {
                let id = endpoint_id(&dev);
                let name = endpoint_friendly_name(&dev);
                meta.push((id, name));
                devices.push(dev);
            }
        }
        let idx = select_virtual_mic_endpoint(&meta, requested)?;
        let friendly = meta[idx].1.clone();
        Ok((devices.swap_remove(idx), friendly))
    }
}

struct WasapiCaptureStream {
    _com: ComGuard,
    client: IAudioCaptureClient,
    audio_client: IAudioClient,
    channels: usize,
    pending: VecDeque<i16>,
}

// SAFETY: Audio streams are created and driven exclusively on their dedicated audio thread.
unsafe impl Send for WasapiCaptureStream {}

impl WasapiCaptureStream {
    fn open(loopback: bool, channels: u16) -> Result<Self> {
        let com = ComGuard::init()?;
        let device = default_endpoint(!loopback)?;
        unsafe {
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .context("IMMDevice::Activate(IAudioClient) failed")?;
            let fmt = pcm_48k_format(channels);
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            // 100 ms buffer in 100-ns units
            let buffer_duration_100ns = 1_000_000i64;
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    buffer_duration_100ns,
                    0,
                    &fmt,
                    None,
                )
                .context("IAudioClient::Initialize(capture) failed")?;
            let client: IAudioCaptureClient = audio_client
                .GetService()
                .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;
            audio_client
                .Start()
                .context("IAudioClient::Start(capture) failed")?;
            Ok(Self {
                _com: com,
                client,
                audio_client,
                channels: usize::from(channels),
                pending: VecDeque::with_capacity(4800),
            })
        }
    }

    fn read_samples(&mut self, out: &mut [i16]) -> Result<()> {
        while self.pending.len() < out.len() {
            let mut got_any = false;
            unsafe {
                loop {
                    let pkt_frames = self
                        .client
                        .GetNextPacketSize()
                        .context("GetNextPacketSize failed")?;
                    if pkt_frames == 0 {
                        break;
                    }
                    let mut data_ptr: *mut u8 = ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    self.client
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .context("IAudioCaptureClient::GetBuffer failed")?;
                    let sample_count = num_frames as usize * self.channels;
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        self.pending
                            .extend(std::iter::repeat_n(0i16, sample_count));
                    } else {
                        let slice = std::slice::from_raw_parts(data_ptr.cast::<i16>(), sample_count);
                        self.pending.extend(slice.iter().copied());
                    }
                    let _ = self.client.ReleaseBuffer(num_frames);
                    got_any = true;
                }
            }
            if self.pending.len() < out.len() {
                if !got_any {
                    // On WASAPI loopback, when no audio is playing, no packets arrive; emit 10 ms
                    // silence so SilenceGate suppresses transmission cleanly instead of stalling.
                    std::thread::sleep(Duration::from_millis(10));
                    if unsafe { self.client.GetNextPacketSize().unwrap_or(0) } == 0 {
                        let needed = out.len() - self.pending.len();
                        self.pending.extend(std::iter::repeat_n(0i16, needed));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
        for dst in out.iter_mut() {
            *dst = self.pending.pop_front().unwrap_or(0);
        }
        Ok(())
    }
}

impl Drop for WasapiCaptureStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}

struct WasapiRenderStream {
    _com: ComGuard,
    audio_client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    channels: usize,
}

unsafe impl Send for WasapiRenderStream {}

impl WasapiRenderStream {
    fn open_default(channels: u16) -> Result<Self> {
        let com = ComGuard::init()?;
        let device = default_endpoint(false)?;
        Self::open_with_com(com, device, channels)
    }

    fn open_device_with_com(com: ComGuard, device: IMMDevice, channels: u16) -> Result<Self> {
        Self::open_with_com(com, device, channels)
    }

    fn open_with_com(com: ComGuard, device: IMMDevice, channels: u16) -> Result<Self> {
        unsafe {
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .context("IMMDevice::Activate(IAudioClient) failed")?;
            let fmt = pcm_48k_format(channels);
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            // 80 ms buffer in 100-ns units
            let buffer_duration_100ns = 800_000i64;
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    buffer_duration_100ns,
                    0,
                    &fmt,
                    None,
                )
                .context("IAudioClient::Initialize(render) failed")?;
            let buffer_frames = audio_client
                .GetBufferSize()
                .context("IAudioClient::GetBufferSize failed")?;
            let render: IAudioRenderClient = audio_client
                .GetService()
                .context("IAudioClient::GetService(IAudioRenderClient) failed")?;
            audio_client
                .Start()
                .context("IAudioClient::Start(render) failed")?;
            Ok(Self {
                _com: com,
                audio_client,
                render,
                buffer_frames,
                channels: usize::from(channels),
            })
        }
    }

    fn write_samples(&mut self, samples: &[i16]) -> Result<()> {
        let total_frames = samples.len() / self.channels;
        let mut offset_frames = 0usize;
        while offset_frames < total_frames {
            unsafe {
                let padding = self
                    .audio_client
                    .GetCurrentPadding()
                    .context("GetCurrentPadding failed")?;
                let avail = self.buffer_frames.saturating_sub(padding) as usize;
                if avail == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let to_write = (total_frames - offset_frames).min(avail);
                let dst_ptr = self
                    .render
                    .GetBuffer(to_write as u32)
                    .context("IAudioRenderClient::GetBuffer failed")?;
                let dst = std::slice::from_raw_parts_mut(
                    dst_ptr.cast::<i16>(),
                    to_write * self.channels,
                );
                let src = &samples
                    [offset_frames * self.channels..(offset_frames + to_write) * self.channels];
                dst.copy_from_slice(src);
                self.render
                    .ReleaseBuffer(to_write as u32, 0)
                    .context("IAudioRenderClient::ReleaseBuffer failed")?;
                offset_frames += to_write;
            }
        }
        Ok(())
    }

    fn flush(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
            let _ = self.audio_client.Reset();
            let _ = self.audio_client.Start();
        }
    }
}

impl Drop for WasapiRenderStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}

pub struct Capture {
    stream: WasapiCaptureStream,
    encoder: AudioEncoder,
    pcm: [i16; 960],
}

impl Capture {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: WasapiCaptureStream::open(true, 2)?,
            encoder: AudioEncoder::new(opus::Channels::Stereo, SilenceGate::from_env())?,
            pcm: [0i16; 960],
        })
    }

    pub fn frame(&mut self) -> Result<Option<MediaFrame>> {
        self.stream.read_samples(&mut self.pcm)?;
        let peak = self
            .pcm
            .iter()
            .fold(0u16, |acc, &s| acc.max(s.unsigned_abs()));
        self.encoder.encode_pcm(&self.pcm, peak)
    }
}

pub struct Playback {
    stream: WasapiRenderStream,
    decoder: opus::Decoder,
    pcm: [i16; 1920],
}

impl Playback {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: WasapiRenderStream::open_default(2)?,
            decoder: opus::Decoder::new(48000, opus::Channels::Stereo)?,
            pcm: [0i16; 1920],
        })
    }

    pub fn play(&mut self, frame: &MediaFrame) -> Result<()> {
        let n = self.decoder.decode(&frame.data, &mut self.pcm, false)?;
        let sample_count = (n * 2).min(self.pcm.len());
        self.stream.write_samples(&self.pcm[..sample_count])
    }

    pub fn on_idle(&mut self) {
        self.stream.flush();
        let _ = self.decoder.reset_state();
    }
}

pub struct MicCapture {
    stream: WasapiCaptureStream,
    encoder: AudioEncoder,
    pcm: [i16; 480],
}

impl MicCapture {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: WasapiCaptureStream::open(false, 1)?,
            encoder: AudioEncoder::new(opus::Channels::Mono, SilenceGate::for_mic_from_env())?,
            pcm: [0i16; 480],
        })
    }

    pub fn frame(&mut self) -> Result<Option<MediaFrame>> {
        self.stream.read_samples(&mut self.pcm)?;
        let peak = self
            .pcm
            .iter()
            .fold(0u16, |acc, &s| acc.max(s.unsigned_abs()));
        self.encoder.encode_pcm(&self.pcm, peak)
    }
}

pub struct VirtualMic {
    stream: WasapiRenderStream,
    decoder: opus::Decoder,
    pcm: [i16; 960],
    stereo_scratch: [i16; 1920],
    source_name: String,
    description: String,
}

impl VirtualMic {
    pub fn new() -> Result<Self> {
        let requested = std::env::var("IROH_VIEW_VIRTUAL_MIC_DEVICE")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let com = ComGuard::init()?;
        let (device, friendly_name) = find_virtual_mic_render_endpoint(requested.as_deref())?;
        // Prefer mono 48 kHz; if the virtual cable driver rejects 1-channel shared mode, fall
        // back seamlessly to stereo 48 kHz and duplicate each mono sample.
        let device_retry = device.clone();
        let stream = match WasapiRenderStream::open_device_with_com(com, device, 1) {
            Ok(s) => s,
            Err(_) => {
                let com2 = ComGuard::init()?;
                WasapiRenderStream::open_device_with_com(com2, device_retry, 2).with_context(
                    || format!("failed to open WASAPI virtual mic render device '{friendly_name}'"),
                )?
            }
        };
        let decoder = opus::Decoder::new(48000, opus::Channels::Mono)?;
        Ok(Self {
            stream,
            decoder,
            pcm: [0i16; 960],
            stereo_scratch: [0i16; 1920],
            source_name: friendly_name.clone(),
            description: format!("IrohView Virtual Mic ({friendly_name})"),
        })
    }

    pub fn source_name(&self) -> &str {
        &self.source_name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn play(&mut self, frame: &MediaFrame) -> Result<()> {
        let n = self.decoder.decode(&frame.data, &mut self.pcm, false)?;
        let sample_count = n.min(self.pcm.len());
        if self.stream.channels == 2 {
            for (i, &s) in self.pcm[..sample_count].iter().enumerate() {
                self.stereo_scratch[i * 2] = s;
                self.stereo_scratch[i * 2 + 1] = s;
            }
            self.stream
                .write_samples(&self.stereo_scratch[..sample_count * 2])
        } else {
            self.stream.write_samples(&self.pcm[..sample_count])
        }
    }

    pub fn on_idle(&mut self) {
        self.stream.flush();
        let _ = self.decoder.reset_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_virtual_mic_routes_audio_to_cable_output_when_installed() {
        let Ok(mut vmic) = VirtualMic::new() else {
            eprintln!("No virtual audio cable installed; skipping live VirtualMic audio test");
            return;
        };
        assert!(
            !vmic.source_name().is_empty(),
            "VirtualMic must report matched render endpoint name"
        );
        let Ok(mut cap) = WasapiCaptureStream::open(false, 1) else {
            eprintln!("No default capture endpoint; skipping live VirtualMic loopback verification");
            return;
        };

        // Feed 300 ms of 440 Hz mono Opus frames into VirtualMic -> CABLE Input and verify
        // real non-zero signal arrives at the default capture device (CABLE Output).
        let mut enc = AudioEncoder::new(opus::Channels::Mono, SilenceGate::new(false)).unwrap();
        let mut pcm = [0i16; 480];
        let mut captured = [0i16; 480];
        let mut max_peak = 0u16;
        for frame_idx in 0..30usize {
            for (i, sample) in pcm.iter_mut().enumerate() {
                let t = ((frame_idx * 480 + i) as f64) / 48_000.0;
                *sample = ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16;
            }
            if let Some(pkt) = enc.encode_pcm(&pcm, 16_000).unwrap() {
                vmic.play(&pkt).unwrap();
            }
            if frame_idx >= 5 && cap.read_samples(&mut captured).is_ok() {
                let peak = captured
                    .iter()
                    .fold(0u16, |acc, &s| acc.max(s.unsigned_abs()));
                max_peak = max_peak.max(peak);
            }
        }
        assert!(
            max_peak > 500,
            "expected non-zero 440 Hz tone through virtual cable '{}', got peak={max_peak}",
            vmic.source_name()
        );
    }
}
