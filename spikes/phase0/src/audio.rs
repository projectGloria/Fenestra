//! WASAPI process-tree loopback probe (AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Ref, Result, HRESULT};
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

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

pub fn activate_process_loopback(pid: u32, include_tree: bool) -> Result<IAudioClient> {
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
    let op = unsafe {
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&pv), &handler)?
    };
    // `pv` only borrows `params`; it must not run PROPVARIANT's drop (which
    // would try to free the stack blob).
    std::mem::forget(pv);
    rx.recv_timeout(Duration::from_secs(5)).map_err(|_| windows::core::Error::from(HRESULT(0x8000_000Au32 as i32)))?;
    let mut hr = HRESULT(0);
    let mut unk = None;
    unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
    hr.ok()?;
    unk.unwrap().cast()
}

pub struct LoopbackResult {
    pub frames: u64,
    pub packets: u64,
    pub peak: f32,
    pub rms: f32,
    pub silent_flagged: u64,
}

/// Capture `secs` of 48 kHz stereo s16 from a process-loopback client.
pub fn capture(client: &IAudioClient, secs: f32) -> Result<LoopbackResult> {
    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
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
    let mut r = LoopbackResult { frames: 0, packets: 0, peak: 0.0, rms: 0.0, silent_flagged: 0 };
    let mut sumsq = 0f64;
    let end = Instant::now() + Duration::from_secs_f32(secs);
    while Instant::now() < end {
        if unsafe { WaitForSingleObject(event, 100) } != WAIT_OBJECT_0 {
            continue;
        }
        loop {
            let n = unsafe { cap.GetNextPacketSize()? };
            if n == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            unsafe { cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
            r.packets += 1;
            r.frames += frames as u64;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                r.silent_flagged += 1;
            } else {
                let s = unsafe { std::slice::from_raw_parts(data as *const i16, frames as usize * 2) };
                for &x in s {
                    let v = x as f32 / 32768.0;
                    r.peak = r.peak.max(v.abs());
                    sumsq += (v * v) as f64;
                }
            }
            unsafe { cap.ReleaseBuffer(frames)? };
        }
    }
    unsafe {
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    if r.frames > 0 {
        r.rms = (sumsq / (r.frames as f64 * 2.0)).sqrt() as f32;
    }
    Ok(r)
}

/// Default render endpoint mix format (what normalisation must handle).
pub fn default_mix_format() -> Result<(u32, u16, u16)> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let f = client.GetMixFormat()?;
        let out = ((*f).nSamplesPerSec, (*f).nChannels, (*f).wBitsPerSample);
        CoTaskMemFree(Some(f as *const _));
        Ok(out)
    }
}

/// Write a quiet 440 Hz stereo tone WAV for the probe's audio source.
pub fn write_test_tone(path: &std::path::Path, secs: f32) -> std::io::Result<()> {
    let rate = 48_000u32;
    let n = (rate as f32 * secs) as u32;
    let mut w = Vec::with_capacity(44 + n as usize * 4);
    let data_len = n * 4;
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..n {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.05 * 32767.0) as i16;
        w.extend_from_slice(&s.to_le_bytes());
        w.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, w)
}
