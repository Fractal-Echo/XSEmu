//! The PC's default output device in shared mode, fed the mix as 48 kHz stereo float; Windows
//! converts it to the device's own format. Event driven: the device's event says it wants frames.

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::mix::RATE;
use super::{STATS, Sink};
use std::sync::atomic::Ordering;

/// How much the device buffers, in 100 ns units: 40 ms.
const BUFFER: i64 = 400_000;

pub(super) struct Wasapi {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: HANDLE,
    /// The device buffer's size, in frames.
    size: u32,
    /// The device's period, in frames.
    period: u32,
    /// Written since it started: from then on an empty buffer means the device ran dry.
    primed: bool,
}

// SAFETY: WASAPI's interfaces are free-threaded; the sink is opened and used on `audio.mix`,
// which joins the multithreaded apartment.
unsafe impl Send for Wasapi {}

impl Wasapi {
    /// Opens the default output device on the calling thread, which joins the multithreaded
    /// apartment.
    pub(super) fn open() -> Result<Wasapi, String> {
        // SAFETY: plain COM and WASAPI calls with valid arguments; the format outlives Initialize.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(at("CoInitializeEx"))?;
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(at("MMDeviceEnumerator"))?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole).map_err(at("the default output"))?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(at("IAudioClient"))?;
            let format = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                    nChannels: 2,
                    nSamplesPerSec: RATE,
                    nAvgBytesPerSec: RATE * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
                },
                Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
                dwChannelMask: 0x3,
                SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            };
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, (&raw const format).cast(), None).map_err(at("Initialize"))?;
            let event = CreateEventW(None, false, false, None).map_err(at("CreateEventW"))?;
            client.SetEventHandle(event).map_err(at("SetEventHandle"))?;
            let render: IAudioRenderClient = client.GetService().map_err(at("IAudioRenderClient"))?;
            let size = client.GetBufferSize().map_err(at("GetBufferSize"))?;
            let mut period = 0i64;
            client.GetDevicePeriod(Some(&raw mut period), None).map_err(at("GetDevicePeriod"))?;
            let period = (u64::try_from(period).unwrap_or(0) * u64::from(RATE) / 10_000_000).clamp(1, u64::from(size)) as u32;
            Ok(Wasapi { client, render, event, size, period, primed: false })
        }
    }
}

fn at(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("{what}: {e}")
}

impl Sink for Wasapi {
    fn describe(&self) -> String {
        format!("wasapi (the default device, {} ms buffered)", u64::from(self.size) * 1000 / u64::from(RATE))
    }

    /// Starting, the buffer is filled with silence but for a period first: else the first wait
    /// finds it empty and the mixer takes the whole buffer at once from streams that hold less,
    /// an underrun at every start.
    fn play(&mut self, playing: bool) -> Result<(), String> {
        self.primed = false;
        let lead = self.size - self.period;
        // SAFETY: the client is initialized; GetBuffer gives room for `lead` frames of a stopped,
        // reset (so empty) buffer, released at once as silence.
        unsafe {
            if playing {
                if lead > 0 {
                    self.render.GetBuffer(lead).map_err(|e| e.to_string())?;
                    self.render.ReleaseBuffer(lead, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32).map_err(|e| e.to_string())?;
                }
                self.client.Start()
            } else {
                self.client.Stop().and_then(|()| self.client.Reset())
            }
        }
        .map_err(|e| e.to_string())
    }

    fn wait(&mut self) -> Result<usize, String> {
        // SAFETY: an event this sink owns.
        if unsafe { WaitForSingleObject(self.event, 200) } == WAIT_FAILED {
            return Err("waiting on the device's event failed".to_owned());
        }
        // SAFETY: the client is initialized.
        let padding = unsafe { self.client.GetCurrentPadding() }.map_err(|e| e.to_string())?;
        if self.primed && padding == 0 {
            STATS.late.fetch_add(1, Ordering::Relaxed);
        }
        Ok(self.size.saturating_sub(padding) as usize)
    }

    fn write(&mut self, frames: &[[f32; 2]]) -> Result<(), String> {
        if frames.is_empty() {
            return Ok(());
        }
        let n = frames.len() as u32;
        // SAFETY: GetBuffer gives room for `n` frames of the stream's format (8 bytes each), which
        // `wait` said there is; it is filled and released at once.
        unsafe {
            let buffer = self.render.GetBuffer(n).map_err(|e| e.to_string())?;
            std::ptr::copy_nonoverlapping(frames.as_ptr().cast::<u8>(), buffer, frames.len() * 8);
            self.render.ReleaseBuffer(n, 0).map_err(|e| e.to_string())?;
        }
        self.primed = true;
        Ok(())
    }
}

impl Drop for Wasapi {
    fn drop(&mut self) {
        // SAFETY: the client is initialized; the event is ours, closed once.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_device_takes_the_mix() {
        let mut sink = match Wasapi::open() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("SKIPPED: no output device ({e})");
                return;
            }
        };
        assert!(sink.describe().starts_with("wasapi"));
        sink.play(true).unwrap();
        let mut written = 0;
        let period = vec![[0f32; 2]; 4800];
        while written < 4800 {
            let n = sink.wait().unwrap().min(period.len());
            sink.write(&period[..n]).unwrap();
            written += n;
        }
        sink.play(false).unwrap();
    }
}
