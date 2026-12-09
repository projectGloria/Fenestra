//! Per-app and system audio capture (WASAPI loopback -> AudioNormalizer -> Opus).
//!
//! Uses `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` (Win11 / Win10 2004+)
//! for both per-app tree capture and system loopback (excluding Fenestra's
//! own PID), with automatic fallback to `IMMDeviceEnumerator` default-render
//! loopback when process-loopback activation is unavailable.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Ref, Result, GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::System::Variant::VT_BLOB;

use crate::audio_norm::{AudioNormalizer, OPUS_FRAME_SAMPLES, TARGET_RATE};
use crate::opus::OpusAudioEncoder;

const OPUS_BITRATE_BPS: u32 = 96_000;
const AUDCLNT_E_DEVICE_INVALIDATED_CODE: i32 = 0x8889_0004u32 as i32;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMode {
    /// Capture only the target PID and its child processes.
    ProcessTree(u32),
    /// Capture system audio, excluding Fenestra's own PID tree.
    SystemExcludeSelf,
}

#[derive(Clone, Debug)]
pub enum AudioEvent {
    Packet { data: Vec<u8>, pts_48k: u64 },
    Started { mode: AudioMode, fallback: bool },
    Error(String),
}

enum Msg {
    SetMode(AudioMode),
    Stop,
}

pub struct AudioPipeline {
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
    wake: isize,
    thread: Option<JoinHandle<()>>,
}

impl AudioPipeline {
    pub fn start(
        mode: AudioMode,
        sink: impl FnMut(AudioEvent) + Send + 'static,
    ) -> std::result::Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let wake_ev = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| e.message().to_string())?;
        let wake_raw = wake_ev.0 as isize;
        let thread = std::thread::Builder::new()
            .name("fenestra-audio".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                run_worker(mode, rx, stop2, HANDLE(wake_raw as *mut _), Box::new(sink));
                unsafe {
                    let _ = CloseHandle(HANDLE(wake_raw as *mut _));
                    CoUninitialize();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { tx, stop, wake: wake_raw, thread: Some(thread) })
    }

    pub fn set_mode(&self, mode: AudioMode) {
        let _ = self.tx.send(Msg::SetMode(mode));
        unsafe {
            let _ = SetEvent(HANDLE(self.wake as *mut _));
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Msg::Stop);
        unsafe {
            let _ = SetEvent(HANDLE(self.wake as *mut _));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Completion(std::sync::Mutex<Option<mpsc::Sender<()>>>);

impl IAgileObject_Impl for Completion_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(&self, _op: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(());
        }
        Ok(())
    }
}

fn activate_process_loopback(pid: u32, include_tree: bool) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if include_tree {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    let pv = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: &mut params as *mut _ as *mut u8,
                    },
                },
            }),
        },
    };
    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Completion(std::sync::Mutex::new(Some(tx))).into();
    let op = unsafe { ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&pv), &handler)? };
    std::mem::forget(pv);
    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| windows::core::Error::from(HRESULT(0x8000_000Au32 as i32)))?;
    let mut hr = HRESULT(0);
    let mut unk = None;
    unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
    hr.ok()?;
    unk.unwrap().cast()
}

struct ActiveCapture {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    event: HANDLE,
    rate: u32,
    channels: u16,
    is_float: bool,
    fallback: bool,
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

fn open_capture(mode: AudioMode) -> Result<ActiveCapture> {
    let (pid, include) = match mode {
        AudioMode::ProcessTree(pid) => (pid, true),
        AudioMode::SystemExcludeSelf => (std::process::id(), false),
    };
    if let Ok(client) = activate_process_loopback(pid, include) {
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: TARGET_RATE,
            nAvgBytesPerSec: TARGET_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                200_000,
                0,
                &fmt,
                None,
            )?;
        }
        let event = unsafe { CreateEventW(None, false, false, None)? };
        unsafe { client.SetEventHandle(event)? };
        let cap: IAudioCaptureClient = unsafe { client.GetService()? };
        unsafe { client.Start()? };
        return Ok(ActiveCapture { client, cap, event, rate: TARGET_RATE, channels: 2, is_float: false, fallback: false });
    }

    // Fallback: Win10 / default render endpoint loopback (full system output).
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let rate = (*mix).nSamplesPerSec;
        let channels = (*mix).nChannels;
        let tag = (*mix).wFormatTag;
        let is_float = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
            true
        } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
            let ext = &*(mix as *const WAVEFORMATEXTENSIBLE);
            let sub = std::ptr::read_unaligned(std::ptr::addr_of!(ext.SubFormat));
            sub == SUBTYPE_IEEE_FLOAT
        } else {
            false
        };
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 200_000, 0, mix, None)?;
        CoTaskMemFree(Some(mix as *const _));
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok(ActiveCapture { client, cap, event, rate, channels, is_float, fallback: true })
    }
}

fn run_worker(
    mut mode: AudioMode,
    rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    wake: HANDLE,
    mut sink: Box<dyn FnMut(AudioEvent) + Send>,
) {
    let mut opus = match OpusAudioEncoder::new(OPUS_BITRATE_BPS) {
        Ok(o) => o,
        Err(e) => {
            sink(AudioEvent::Error(e));
            return;
        }
    };
    let mut norm = AudioNormalizer::new(TARGET_RATE, 2);
    let mut pts_48k = 0u64;
    let mut active: Option<ActiveCapture> = None;
    let mut last_frame = Instant::now();

    while !stop.load(Ordering::SeqCst) {
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Stop => return,
                Msg::SetMode(new_mode) if new_mode != mode => {
                    mode = new_mode;
                    active = None;
                }
                Msg::SetMode(_) => {}
            }
        }

        if active.is_none() {
            match open_capture(mode) {
                Ok(c) => {
                    norm.set_format(c.rate, c.channels);
                    sink(AudioEvent::Started { mode, fallback: c.fallback });
                    active = Some(c);
                    last_frame = Instant::now();
                }
                Err(e) => {
                    sink(AudioEvent::Error(format!("audio loopback: {}", e.message())));
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }

        let cap = active.as_ref().unwrap();
        let handles = [cap.event, wake];
        let _ = unsafe { windows::Win32::System::Threading::WaitForMultipleObjects(&handles, false, 20) };
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let mut pushed_any = false;
        let mut invalidated = false;
        loop {
            let n = match unsafe { cap.cap.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) if e.code().0 == AUDCLNT_E_DEVICE_INVALIDATED_CODE => {
                    invalidated = true;
                    break;
                }
                Err(_) => break,
            };
            if n == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            if unsafe { cap.cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }.is_err() {
                break;
            }
            if frames > 0 {
                pushed_any = true;
                let chunks = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    let zeros = vec![0.0f32; frames as usize * cap.channels as usize];
                    norm.push_f32(&zeros)
                } else if cap.is_float {
                    let s = unsafe { std::slice::from_raw_parts(data as *const f32, frames as usize * cap.channels as usize) };
                    norm.push_f32(s)
                } else {
                    let s = unsafe { std::slice::from_raw_parts(data as *const i16, frames as usize * cap.channels as usize) };
                    norm.push_i16(s)
                };
                for chunk in chunks {
                    if let Ok(pkt) = opus.encode_frame(&chunk) {
                        sink(AudioEvent::Packet { data: pkt, pts_48k });
                        pts_48k += OPUS_FRAME_SAMPLES as u64;
                        last_frame = Instant::now();
                    }
                }
            }
            let _ = unsafe { cap.cap.ReleaseBuffer(frames) };
        }

        if invalidated {
            active = None;
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }

        // Keep a continuous 20 ms RTP cadence when the shared process is silent.
        if !pushed_any && last_frame.elapsed() >= Duration::from_millis(20) {
            let silence = vec![0.0f32; OPUS_FRAME_SAMPLES * cap.channels as usize];
            for chunk in norm.push_f32(&silence) {
                if let Ok(pkt) = opus.encode_frame(&chunk) {
                    sink(AudioEvent::Packet { data: pkt, pts_48k });
                    pts_48k += OPUS_FRAME_SAMPLES as u64;
                    last_frame = Instant::now();
                }
            }
        }
    }
}
