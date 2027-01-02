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
struct Endpoint<'a> {
    live: &'a AtomicBool,
    since: Option<Instant>,
}
impl Endpoint<'_> {
    fn ready(&mut self) -> Instant {
        let now = Instant::now();
        self.since = Some(now);
        self.live.store(true, Ordering::Release);
        now
    }
}
fn supervise(
    live: &AtomicBool,
    stop: &AtomicBool,
    mut run: impl FnMut(&mut Endpoint<'_>, &AtomicBool, bool) -> Result<()>,
    mut pause: impl FnMut(Duration),
) {
    let mut failures = 0u32;
    while !stop.load(Ordering::Acquire) {
        let mut endpoint = Endpoint { live, since: None };
        let result = run(&mut endpoint, stop, failures != 0);
        live.store(false, Ordering::Release);
        let Err(error) = result else { break };
        let code = error
            .downcast_ref::<windows::core::Error>()
            .map(|e| e.code());
        let Some(hr) = code else {
            log::warn!(target:crate::diagnostics::TARGET,"audio_pipeline=unavailable hresult=None");
            break;
        };
        // E_NOTFOUND is returned while Windows has no default render endpoint.
        const NO_ENDPOINT: windows::core::HRESULT = windows::core::HRESULT(0x80070490u32 as i32);
        if !matches!(
            hr,
            AUDCLNT_E_DEVICE_INVALIDATED
                | AUDCLNT_E_RESOURCES_INVALIDATED
                | AUDCLNT_E_SERVICE_NOT_RUNNING
                | NO_ENDPOINT
        ) {
            log::warn!(target:crate::diagnostics::TARGET,"audio_pipeline=unavailable hresult={}",hr.0 as u32);
            break;
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if endpoint
            .since
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
        {
            failures = 0;
        }
        let delay = (50u64 << failures.min(6)).min(2000);
        failures = failures.saturating_add(1);
        if failures.is_power_of_two() {
            log::warn!(target:crate::diagnostics::TARGET,"audio_pipeline=reopening hresult={} attempt={failures} delay_ms={delay}",hr.0 as u32);
        }
        pause(Duration::from_millis(delay));
    }
}

impl Task {
    fn spawn(
        run: impl FnMut(&mut Endpoint<'_>, &AtomicBool, bool) -> Result<()> + Send + 'static,
    ) -> Self {
        let live = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (a, b) = (live.clone(), stop.clone());
        let thread = thread::spawn(move || supervise(&a, &b, run, thread::park_timeout));
        Self {
            live,
            stop,
            thread: Some(thread),
        }
    }
    pub fn capture(tx: mpsc::Sender<Packet>, codec: Codec) -> Self {
        Self::spawn(move |live, stop, reopened| {
            let stream = Stream::start(true)?;
            let mut encoder = if codec == Codec::Aac {
                Some(crate::aac::Codec::open(true)?)
            } else {
                None
            };
            let mut blocks = crate::audio::CaptureBlocks::new(codec);
            unsafe {
                let input: IAudioCaptureClient = stream.client.GetService()?;
                if reopened {
                    log::info!(target:crate::diagnostics::TARGET,"audio_pipeline=restored direction=capture");
                }
                live.ready();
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
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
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
struct ResetClock<'a>(&'a crate::control::Panel);
impl Drop for ResetClock<'_> {
    fn drop(&mut self) {
        self.0
            .playout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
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
        let task = Task::spawn(move |live, stop, reopened| {
            let _reset = ResetClock(&clock);
            let stream = Stream::start(false)?;
            let render: IAudioRenderClient = unsafe { stream.client.GetService()? };
            let mut decoder = None;
            let mut previous = None;
            let mut codec = None;
            if reopened {
                log::info!(target:crate::diagnostics::TARGET,"audio_pipeline=restored direction=render");
            }
            let opened = live.ready();
            while !stop.load(Ordering::Relaxed) {
                let Ok((packet, arrived)) = rx.recv_timeout(Duration::from_millis(10)) else {
                    continue;
                };
                if (reopened && arrived < opened) || arrived.elapsed() > Duration::from_millis(100)
                {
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
            let len = count as usize * 4;
            match panel.local_audio.gain() {
                100 => std::ptr::copy_nonoverlapping(bytes.as_ptr().add(offset), target, len),
                0 => std::ptr::write_bytes(target, 0, len),
                gain => {
                    // WASAPI owns this writable PCM16 buffer until ReleaseBuffer.
                    for (i, pair) in bytes[offset..offset + len]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .enumerate()
                    {
                        let sample = i16::from_le_bytes(*pair);
                        target
                            .cast::<i16>()
                            .add(i)
                            .write_unaligned(crate::control::LocalAudio::scale(sample, gain));
                    }
                }
            }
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
    use super::*;
    fn failure(code: windows::core::HRESULT) -> anyhow::Error {
        windows::core::Error::from_hresult(code).into()
    }
    #[test]
    fn endpoint_reopens_on_original_worker_after_transient_failures() {
        let live = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let mut delays = Vec::new();
        supervise(
            &live,
            &stop,
            |ready, _, retry| {
                assert_eq!(retry, attempts > 0);
                attempts += 1;
                match attempts {
                    1 => {
                        ready.ready();
                        Err(failure(AUDCLNT_E_DEVICE_INVALIDATED))
                    }
                    2 => Err(failure(windows::core::HRESULT(0x80070490u32 as i32))),
                    3 => Err(failure(AUDCLNT_E_RESOURCES_INVALIDATED)),
                    4..=9 => Err(failure(AUDCLNT_E_SERVICE_NOT_RUNNING)),
                    _ => {
                        ready.ready();
                        Ok(())
                    }
                }
            },
            |delay| {
                assert!(!live.load(Ordering::Acquire));
                delays.push(delay.as_millis());
            },
        );
        assert_eq!(attempts, 10);
        assert_eq!(delays, [50, 100, 200, 400, 800, 1600, 2000, 2000, 2000]);
        assert!(!live.load(Ordering::Acquire));
    }

    #[test]
    fn backoff_resets_only_after_stable_live_time() {
        let mut delays = Vec::new();
        let mut attempts = 0;
        supervise(
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            |endpoint, _, _| {
                attempts += 1;
                match attempts {
                    1 => {}
                    2 => {
                        endpoint.ready();
                    }
                    3 => {
                        endpoint.since = endpoint.ready().checked_sub(Duration::from_secs(6));
                    }
                    _ => return Ok(()),
                }
                Err(failure(AUDCLNT_E_DEVICE_INVALIDATED))
            },
            |d| delays.push(d.as_millis()),
        );
        assert_eq!(delays, [50, 100, 50]);
    }
    #[test]
    fn stop_interrupts_recovery_and_fatal_errors_do_not_loop() {
        let live = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        for error in [
            anyhow::anyhow!("codec"),
            failure(windows::Win32::Foundation::E_INVALIDARG),
        ] {
            let mut once = Some(error);
            supervise(
                &live,
                &stop,
                |_, _, _| Err(once.take().unwrap()),
                |_| panic!("unexpected retry"),
            );
            assert!(once.is_none());
        }
        let mut count = 0;
        supervise(
            &live,
            &stop,
            |_, _, _| {
                count += 1;
                Err(failure(AUDCLNT_E_DEVICE_INVALIDATED))
            },
            |_| stop.store(true, Ordering::Release),
        );
        assert_eq!(count, 1);
        let mut task = Task::spawn(|_, stop, _| {
            while !stop.load(Ordering::Acquire) {
                thread::park();
            }
            Ok(())
        });
        task.finish();
        assert!(task.thread.is_none());
    }

    #[test]
    fn invalidation_discards_previous_playout_clock() {
        let panel = crate::control::Panel::default();
        let now = Instant::now();
        panel.playout.lock().unwrap().observe(100, now, now);
        assert!(panel.playout.lock().unwrap().target(100, now).is_some());
        drop(ResetClock(&panel));
        assert!(panel.playout.lock().unwrap().target(100, now).is_none());
    }
    #[test]
    fn bounded_interleaved_pcm() {
        for n in 0..=500 {
            assert_eq!(super::valid(&vec![0; n]), n > 0 && n <= 480 && n % 4 == 0);
        }
    }
}
