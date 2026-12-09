//! Native viewer audio playback: Opus decode (48 kHz stereo) -> WASAPI render.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use opus1::{Channels, OpusDecoder, SampleRate};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

use crate::audio_norm::{OPUS_FRAME_SAMPLES, TARGET_RATE};

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const MAX_QUEUED_PACKETS: usize = 6;

pub struct AudioPlayback {
    tx: Sender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl AudioPlayback {
    pub fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let (stop2, muted2, vol2) = (stop.clone(), muted.clone(), volume_bits.clone());
        let thread = std::thread::Builder::new()
            .name("fenestra-playback".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                run_playback(rx, stop2, muted2, vol2);
                unsafe {
                    CoUninitialize();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { tx, stop, muted, volume_bits, thread: Some(thread) })
    }

    pub fn push(&self, packet: Vec<u8>) {
        let _ = self.tx.send(packet);
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, v: f32) {
        self.volume_bits.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_render() -> windows::core::Result<(IAudioClient, IAudioRenderClient, u32)> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
            nChannels: 2,
            nSamplesPerSec: TARGET_RATE,
            nAvgBytesPerSec: TARGET_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // 60 ms shared buffer with automatic rate/format conversion.
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            600_000,
            0,
            &fmt,
            None,
        )?;
        let buf_frames = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        client.Start()?;
        Ok((client, render, buf_frames))
    }
}

fn run_playback(rx: Receiver<Vec<u8>>, stop: Arc<AtomicBool>, muted: Arc<AtomicBool>, volume_bits: Arc<AtomicU32>) {
    let Ok(mut dec) = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo) else { return };
    let Ok((client, render, buf_frames)) = open_render() else { return };
    let mut pcm = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];

    while !stop.load(Ordering::SeqCst) {
        let first = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(p) => p,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut queue = vec![first];
        while let Ok(p) = rx.try_recv() {
            queue.push(p);
        }
        // Keep latency bounded if packets arrived in a burst.
        let start = queue.len().saturating_sub(MAX_QUEUED_PACKETS);
        let vol = if muted.load(Ordering::Relaxed) { 0.0 } else { f32::from_bits(volume_bits.load(Ordering::Relaxed)) };

        for pkt in &queue[start..] {
            if let Ok(n) = dec.decode(pkt, OPUS_FRAME_SAMPLES, &mut pcm) {
                let pad = unsafe { client.GetCurrentPadding() }.unwrap_or(buf_frames);
                let avail = buf_frames.saturating_sub(pad) as usize;
                let frames = n.min(avail);
                if frames > 0 {
                    if let Ok(ptr) = unsafe { render.GetBuffer(frames as u32) } {
                        let dst = unsafe { std::slice::from_raw_parts_mut(ptr as *mut f32, frames * 2) };
                        for (d, &s) in dst.iter_mut().zip(&pcm[..frames * 2]) {
                            *d = s * vol;
                        }
                        let _ = unsafe { render.ReleaseBuffer(frames as u32, 0) };
                    }
                }
            }
        }
    }
    unsafe {
        let _ = client.Stop();
    }
}
