//! WASAPI 48 kHz stereo with PCM16 or AAC-LC. COM objects stay on their owner.
use crate::audio::{Codec, Packet, AAC_SAMPLES, RATE};
use anyhow::{ensure, Result};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use windows::Win32::{Media::Audio::*, System::Com::*};

pub const BLOCK: usize = 480; // 2.5 ms, fits the minimum negotiated packet.
pub fn valid(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= BLOCK && bytes.len().is_multiple_of(4)
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
struct Stream {
    client: IAudioClient,
    _com: Apartment,
}
impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
impl Stream {
    fn start(capture: bool) -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let com = Apartment;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: 2,
                nSamplesPerSec: 48000,
                nAvgBytesPerSec: 192000,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | if capture {
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                } else {
                    0
                };
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 300_000, 0, &fmt, None)?;
            client.Start()?;
            Ok(Self { client, _com: com })
        }
    }
}
pub struct Task {
    pub live: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Task {
    fn spawn(run: impl FnOnce(&AtomicBool, &AtomicBool) -> Result<()> + Send + 'static) -> Self {
        let live = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (a, b) = (live.clone(), stop.clone());
        let thread = thread::spawn(move || {
            if let Err(error) = run(&a, &b) {
                let code = error
                    .downcast_ref::<windows::core::Error>()
                    .map(|e| e.code().0 as u32);
                log::warn!(target:crate::diagnostics::TARGET,"audio_pipeline=unavailable hresult={code:?}");
            }
            a.store(false, Ordering::Relaxed);
        });
        Self {
            live,
            stop,
            thread: Some(thread),
        }
    }
    pub fn capture(tx: mpsc::Sender<Packet>, codec: Codec) -> Self {
        Self::spawn(move |live, stop| {
            let stream = Stream::start(true)?;
            let mut encoder = if codec == Codec::Aac {
                Some(crate::aac::Codec::open(true)?)
            } else {
                None
            };
            let mut blocks = crate::audio::CaptureBlocks::new(codec);
            unsafe {
                let input: IAudioCaptureClient = stream.client.GetService()?;
                live.store(true, Ordering::Relaxed);
                while !stop.load(Ordering::Relaxed) {
                    if input.GetNextPacketSize()? == 0 {
                        thread::sleep(Duration::from_millis(3));
                        continue;
                    }
                    let (mut data, mut frames, mut flags, mut qpc) =
                        (std::ptr::null_mut(), 0, 0, 0);
                    input.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                    if frames == 0 {
                        continue;
                    }
                    let _release = Captured {
                        input: &input,
                        frames,
                    };
                    if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                        blocks.clear();
                        continue;
                    }
                    ensure!(frames <= RATE as u32, "excessive loopback packet");
                    if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                        blocks.clear();
                        if codec == Codec::Aac {
                            encoder = Some(crate::aac::Codec::open(true)?);
                        }
                    }
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    ensure!(silent || !data.is_null(), "null loopback packet");
                    let zeros = [0u8; AAC_SAMPLES * 4];
                    let total = frames as usize * 4;
                    let mut offset = 0;
                    while offset < total {
                        let count = (AAC_SAMPLES * 4).min(total - offset);
                        let stamp = qpc + (offset as u64 / 4) * 10_000_000 / RATE;
                        let borrowed = if silent {
                            &zeros[..count]
                        } else {
                            std::slice::from_raw_parts(data.add(offset), count)
                        };
                        blocks.feed(borrowed, stamp, |bytes, timestamp| {
                            let publish = |packet: Packet| -> Result<()> {
                                packet.validate()?;
                                let _ = tx.try_send(packet);
                                Ok(())
                            };
                            if let Some(encoder) = &mut encoder {
                                for encoded in encoder.push(
                                    bytes,
                                    i64::try_from(timestamp)?,
                                    (AAC_SAMPLES as u64 * 10_000_000 / RATE) as i64,
                                )? {
                                    publish(Packet {
                                        codec,
                                        timestamp_us: u64::try_from(encoded.timestamp_100ns)? / 10,
                                        bytes: encoded.bytes,
                                    })?;
                                }
                            } else {
                                publish(Packet {
                                    codec,
                                    timestamp_us: timestamp / 10,
                                    bytes: bytes.to_vec(),
                                })?;
                            }
                            Ok(())
                        })?;
                        offset += count;
                    }
                }
            }
            Ok(())
        })
    }
    fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.finish();
    }
}
struct Captured<'a> {
    input: &'a IAudioCaptureClient,
    frames: u32,
}
impl Drop for Captured<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.input.ReleaseBuffer(self.frames);
        }
    }
}
pub struct Playback {
    tx: std::sync::mpsc::SyncSender<(Packet, Instant)>,
    pub task: Task,
    panel: Arc<crate::control::Panel>,
}
impl Playback {
    pub fn open(panel: Arc<crate::control::Panel>) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Packet, Instant)>(2);
        let clock = panel.clone();
        let task = Task::spawn(move |live, stop| {
            let stream = Stream::start(false)?;
            let render: IAudioRenderClient = unsafe { stream.client.GetService()? };
            let mut decoder = None;
            let mut previous = None;
            let mut codec = None;
            live.store(true, Ordering::Relaxed);
            while !stop.load(Ordering::Relaxed) {
                let Ok((packet, arrived)) = rx.recv_timeout(Duration::from_millis(10)) else {
                    continue;
                };
                if arrived.elapsed() > Duration::from_millis(100) {
                    continue;
                }
                packet.validate()?;
                let discontinuity = previous
                    .is_some_and(|pts: u64| packet.timestamp_us.saturating_sub(pts) > 120_000);
                if codec != Some(packet.codec) || discontinuity {
                    decoder = if packet.codec == Codec::Aac {
                        Some(crate::aac::Codec::open(false)?)
                    } else {
                        None
                    };
                    codec = Some(packet.codec);
                    clock.playout.lock().unwrap().clear();
                }
                previous = Some(packet.timestamp_us);
                if let Some(decoder) = &mut decoder {
                    for output in decoder.push(
                        &packet.bytes,
                        i64::try_from(packet.timestamp_us * 10)?,
                        (AAC_SAMPLES as u64 * 10_000_000 / RATE) as i64,
                    )? {
                        render_pcm(
                            &stream,
                            &render,
                            &output.bytes,
                            u64::try_from(output.timestamp_100ns)? / 10,
                            arrived,
                            &clock,
                            stop,
                        )?;
                    }
                } else {
                    render_pcm(
                        &stream,
                        &render,
                        &packet.bytes,
                        packet.timestamp_us,
                        arrived,
                        &clock,
                        stop,
                    )?;
                }
            }
            Ok(())
        });
        Self { tx, task, panel }
    }
    pub fn submit(&self, packet: Packet) {
        if packet.validate().is_ok() {
            let _ = self.tx.try_send((packet, Instant::now()));
        }
    }
}
impl Drop for Playback {
    fn drop(&mut self) {
        self.task.finish();
        self.panel.playout.lock().unwrap().clear();
    }
}
fn render_pcm(
    stream: &Stream,
    render: &IAudioRenderClient,
    bytes: &[u8],
    timestamp: u64,
    arrived: Instant,
    panel: &crate::control::Panel,
    stop: &AtomicBool,
) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= 16 * 1024 && bytes.len().is_multiple_of(4),
        "invalid decoded PCM"
    );
    unsafe {
        let size = stream.client.GetBufferSize()?;
        let mut offset = 0;
        while offset < bytes.len() && !stop.load(Ordering::Relaxed) {
            if arrived.elapsed() > Duration::from_millis(100) {
                break;
            }
            let padding = stream.client.GetCurrentPadding()?;
            let count = size
                .saturating_sub(padding)
                .min(((bytes.len() - offset) / 4) as u32);
            if count == 0 {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            let target = render.GetBuffer(count)?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr().add(offset), target, count as usize * 4);
            render.ReleaseBuffer(count, 0)?;
            let now = Instant::now();
            let at = now + Duration::from_nanos(u64::from(padding) * 1_000_000_000 / RATE);
            panel.playout.lock().unwrap().observe(
                timestamp + (offset as u64 / 4) * 1_000_000 / RATE,
                at,
                now,
            );
            offset += count as usize * 4;
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    #[test]
    fn bounded_interleaved_pcm() {
        for n in 0..=500 {
            assert_eq!(super::valid(&vec![0; n]), n > 0 && n <= 480 && n % 4 == 0);
        }
    }
}
