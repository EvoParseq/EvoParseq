//! Bounded authenticated stereo PCM16 / AAC-LC playout. Decode happens on the
//! PipeWire main loop, never on the DTLS or Vulkan thread.
use anyhow::{Context, Result, ensure};
use evoparseq_core::{
    audio::{AAC_SAMPLES, Codec, Packet, RATE},
    control::Panel,
};
use pipewire as pw;
use pw::spa::{
    self,
    pod::{Object, Pod, Value, serialize::PodSerializer},
};
use std::{
    io::Cursor,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder},
    formats,
};
#[derive(Default)]
struct Decode {
    aac: Option<Box<dyn Decoder>>,
    samples: Vec<i16>,
}
impl Decode {
    fn packet(&mut self, packet: Packet) -> Result<&[i16]> {
        packet.validate()?;
        self.samples.clear();
        match packet.codec {
            Codec::Pcm => {
                self.aac = None;
                self.samples.extend(
                    packet
                        .bytes
                        .chunks_exact(2)
                        .map(|p| i16::from_le_bytes([p[0], p[1]])),
                );
            }
            Codec::Aac => {
                if self.aac.is_none() {
                    let mut params = CodecParameters::new();
                    params
                        .for_codec(CODEC_TYPE_AAC)
                        .with_sample_rate(RATE as u32)
                        .with_extra_data(Box::new([0x11, 0x90]));
                    self.aac =
                        Some(symphonia::default::get_codecs().make(&params, &Default::default())?);
                }
                let unit = formats::Packet::new_from_boxed_slice(
                    0,
                    0,
                    AAC_SAMPLES as u64,
                    packet.bytes.into_boxed_slice(),
                );
                let audio = self.aac.as_mut().unwrap().decode(&unit)?;
                ensure!(
                    audio.spec().rate == RATE as u32
                        && audio.spec().channels.count() == 2
                        && audio.frames() == AAC_SAMPLES,
                    "Unexpected AAC output format"
                );
                let mut pcm = SampleBuffer::<i16>::new(AAC_SAMPLES as u64, *audio.spec());
                pcm.copy_interleaved_ref(audio);
                self.samples.extend_from_slice(pcm.samples());
            }
        }
        Ok(&self.samples)
    }
}
type Command = Option<Packet>;
pub struct Output(pw::channel::Sender<Command>, Option<JoinHandle<()>>);
impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.0.send(None);
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}
pub fn start(panel: &Arc<Panel>) -> Result<Output> {
    let (tx, rx) = pw::channel::channel::<Command>();
    let pending = Arc::new(AtomicUsize::new(0));
    let sender = tx.clone();
    let count = pending.clone();
    let weak = Arc::downgrade(panel);
    let worker = std::thread::Builder::new()
        .name("evoparseq-pipewire".into())
        .spawn(move || {
            if play(rx, weak.clone(), pending).is_err() {
                log::warn!("PipeWire playback unavailable");
            }
            if let Some(p) = weak.upgrade() {
                p.playback.store(false, Ordering::Release);
                p.playout.lock().unwrap().clear();
            }
        })?;
    let output = Output(tx, Some(worker));
    panel
        .audio_sink
        .set(Box::new(move |packet| {
            if count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < 4).then_some(n + 1)
                })
                .is_ok()
                && sender.send(Some(packet)).is_err()
            {
                count.fetch_sub(1, Ordering::AcqRel);
            }
        }))
        .map_err(|_| anyhow::anyhow!("Audio sink already attached"))?;
    Ok(output)
}
fn enqueue(panel: &Panel, playback: &mut (Decode, rtrb::Producer<[i16; 2]>), packet: Packet) {
    let now = Instant::now();
    let timestamp = packet.timestamp_us;
    let desired = panel.state();
    if !desired.audio || desired.codec != packet.codec {
        return;
    }
    let (decoder, output) = playback;
    if let Ok(samples) = decoder.packet(packet) {
        let space = output.slots();
        if space < samples.len() / 2 {
            return;
        }
        let at = now + Duration::from_secs_f64((3072 - space) as f64 / RATE as f64);
        for pair in samples.chunks_exact(2) {
            let _ = output.push([pair[0], pair[1]]);
        }
        panel.playout.lock().unwrap().observe(timestamp, at, now);
    } else {
        *decoder = Decode::default();
    }
}
fn fill(
    panel: &Panel,
    input: &mut rtrb::Consumer<[i16; 2]>,
    bytes: &mut [u8],
    requested: usize,
) -> usize {
    let frames = (bytes.len() / 4).min(if requested == 0 { 480 } else { requested });
    let mut active = false;
    if !panel.state().audio {
        while input.pop().is_ok() {}
    }
    let gain = panel.local_audio.gain();
    for dst in bytes[..frames * 4].chunks_exact_mut(4) {
        let frame = input.pop().ok();
        active |= frame.is_some();
        let [l, r] = frame
            .unwrap_or_default()
            .map(|sample| evoparseq_core::control::LocalAudio::scale(sample, gain));
        dst[..2].copy_from_slice(&l.to_le_bytes());
        dst[2..].copy_from_slice(&r.to_le_bytes());
    }
    panel.playback.store(active, Ordering::Release);
    frames * 4
}

fn play(
    rx: pw::channel::Receiver<Command>,
    panel: Weak<Panel>,
    pending: Arc<AtomicUsize>,
) -> Result<()> {
    pw::init();
    let main = pw::main_loop::MainLoop::new(None)?;
    let context = pw::context::Context::new(&main)?;
    let core = context.connect(None)?;
    let quit = main.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |_, _, _, _| quit.quit())
        .register();
    let stream = pw::stream::Stream::new(
        &core,
        "EvoParseq",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE=>"Audio",*pw::keys::MEDIA_CATEGORY=>"Playback",*pw::keys::MEDIA_ROLE=>"Game"
        },
    )?;
    let (output, mut input) = rtrb::RingBuffer::<[i16; 2]>::new(3072);
    let playback = std::cell::RefCell::new((Decode::default(), output));
    let quit = main.clone();
    let state = panel.clone();
    let _commands = rx.attach(main.loop_(), move |command| {
        let Some(packet) = command else {
            quit.quit();
            return;
        };
        pending.fetch_sub(1, Ordering::AcqRel);
        let Some(panel) = state.upgrade() else {
            quit.quit();
            return;
        };
        enqueue(&panel, &mut playback.borrow_mut(), packet);
    });
    let _listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let Some(panel) = panel.upgrade() else { return };
            let size = data
                .data()
                .map_or(0, |bytes| fill(&panel, &mut input, bytes, requested));
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = size as u32;
        })
        .register()?;
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::S16LE);
    info.set_rate(RATE as u32);
    info.set_channels(2);
    let mut position = [0; 64];
    position[..2].copy_from_slice(&[
        spa::sys::SPA_AUDIO_CHANNEL_FL,
        spa::sys::SPA_AUDIO_CHANNEL_FR,
    ]);
    info.set_position(position);
    let (pod, _) = PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )?;
    let mut params = [Pod::from_bytes(pod.get_ref()).context("Invalid stereo format")?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    main.run();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pcm_preserves_stereo_and_rejects_bad_packets() {
        let mut decoder = Decode::default();
        let mut bytes = vec![0; evoparseq_core::audio::PCM_BLOCK];
        bytes[..4].copy_from_slice(&[1, 0, 255, 255]);
        assert_eq!(
            &decoder
                .packet(Packet {
                    codec: Codec::Pcm,
                    timestamp_us: 1,
                    bytes
                })
                .unwrap()[..2],
            &[1, -1]
        );
        for codec in [Codec::Pcm, Codec::Aac] {
            assert!(
                decoder
                    .packet(Packet {
                        codec,
                        timestamp_us: 1,
                        bytes: vec![]
                    })
                    .is_err()
            );
        }
    }
}

#[test]
fn local_volume_scales_stereo_and_consumes_muted_frames() {
    let panel = Panel::default();
    panel.change(|s| s.audio = true);
    let (mut output, mut input) = rtrb::RingBuffer::new(4);
    let mut dst = [0; 4];
    panel.local_audio.set_level(50);
    output.push([200, -200]).unwrap();
    assert_eq!(fill(&panel, &mut input, &mut dst, 1), 4);
    assert_eq!(dst, [100, 0, 156, 255]);
    panel.local_audio.mute(true);
    output.push([200, -200]).unwrap();
    fill(&panel, &mut input, &mut dst, 1);
    assert_eq!(dst, [0; 4]);
    assert_eq!(input.slots(), 0);
}
#[test]
fn stereo_queue_bounds_latency_and_silences_underrun_and_mute() {
    let panel = Panel::default();
    let (producer, mut input) = rtrb::RingBuffer::new(3072);
    let mut playback = (Decode::default(), producer);
    let packet = || Packet {
        codec: Codec::Pcm,
        timestamp_us: 1000,
        bytes: vec![1, 0, 255, 255],
    };
    panel.change(|s| {
        s.audio = false;
        s.codec = Codec::Pcm;
    });
    enqueue(&panel, &mut playback, packet());
    assert_eq!(input.slots(), 0);
    panel.change(|s| s.audio = true);
    enqueue(
        &panel,
        &mut playback,
        Packet {
            codec: Codec::Aac,
            ..packet()
        },
    );
    assert_eq!(input.slots(), 0);
    for _ in 0..3073 {
        enqueue(&panel, &mut playback, packet());
    }
    assert_eq!(input.slots(), 3072);
    let mut bytes = [0xaa; 11];
    assert_eq!(fill(&panel, &mut input, &mut bytes, 1), 4);
    assert_eq!(&bytes[..4], &[1, 0, 255, 255]);
    assert!(panel.playback.load(Ordering::Acquire));
    assert_eq!(bytes[4], 0xaa);
    panel.change(|s| s.audio = false);
    assert_eq!(fill(&panel, &mut input, &mut bytes, 0), 8);
    assert_eq!(input.slots(), 0);
    assert_eq!(&bytes[..8], &[0; 8]);
    assert_eq!(bytes[8], 0xaa);
    panel.change(|s| s.audio = true);
    fill(&panel, &mut input, &mut bytes, 2);
    assert!(!panel.playback.load(Ordering::Acquire));
    panel.change(|s| s.codec = Codec::Aac);
    enqueue(
        &panel,
        &mut playback,
        Packet {
            codec: Codec::Aac,
            bytes: vec![0xff],
            ..packet()
        },
    );
    assert_eq!(input.slots(), AAC_SAMPLES);
    assert!(playback.0.aac.is_some());
    while input.pop().is_ok() {}
    enqueue(
        &panel,
        &mut playback,
        Packet {
            codec: Codec::Aac,
            bytes: Vec::new(),
            ..packet()
        },
    );
    assert_eq!(input.slots(), 0);
    assert!(playback.0.aac.is_none());
}

#[test]
#[ignore = "Requires CI's private PipeWire server without hardware outputs"]
fn isolated_linux_pipewire_queue_and_shutdown() {
    let panel = Arc::new(Panel::default());
    panel.change(|s| {
        s.audio = true;
        s.codec = Codec::Pcm;
    });
    let worker = start(&panel).unwrap();
    let sink = panel.audio_sink.get().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        sink(Packet {
            timestamp_us: 1000,
            bytes: vec![0; evoparseq_core::audio::PCM_BLOCK],
            codec: Codec::Pcm,
        });
        std::thread::sleep(Duration::from_millis(10));
        if panel
            .playout
            .lock()
            .unwrap()
            .target(1000, Instant::now())
            .is_some()
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "PipeWire main loop never queued the test packet"
        );
    }
    drop(worker);
    assert!(!panel.playback.load(Ordering::Acquire));
    assert!(
        panel
            .playout
            .lock()
            .unwrap()
            .target(1000, Instant::now())
            .is_none()
    );
}
