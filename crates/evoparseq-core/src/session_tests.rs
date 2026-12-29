use super::*;
use crate::media::Source;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize},
        Arc,
    },
};
#[tokio::test]
async fn media_wakes_on_idle_timer_and_on_repoll_before_timer_driver_runs() {
    let due = Instant::now() + Duration::from_millis(2);
    assert!(media_wake(due).await >= due);
    assert!(media_wake(due).await >= due);

    // Advance only the media clock. The timer driver never gets a turn.
    let now = std::cell::Cell::new(Instant::now());
    let next = now.get() + Duration::from_secs(60);
    let task = media_wake_with(next, || now.get());
    tokio::pin!(task);
    assert!(futures_util::poll!(&mut task).is_pending());
    now.set(next);
    assert_eq!(futures_util::poll!(&mut task), std::task::Poll::Ready(next));
}

#[tokio::test]
async fn cancelled_receiver_never_opens_identity_or_network() {
    let settings = Settings {
        defaults: Default::default(),
        encoder: None,
        slice_rows: 0,
        permissions: Default::default(),
        identity: "missing-isolated-identity.dpapi".into(),
        peer: "00".repeat(32),
        peers: Vec::new(),
        relays: Some(vec!["wss://one.invalid".into(), "wss://two.invalid".into()]),
        video: Video::default(),
        route: "automatic".into(),
    };
    let mut output = Vec::new();
    #[cfg(target_os = "linux")]
    receive_into_with_turn(
        crate::secure::Identity::generate(),
        &settings,
        &mut Recording(&mut output),
        async { Ok(()) },
        &mut crate::transport::EnvironmentTurn,
    )
    .await
    .unwrap();
    #[cfg(windows)]
    receive_into(&settings, &mut Recording(&mut output), async { Ok(()) })
        .await
        .unwrap();
    assert!(output.is_empty());
}
#[tokio::test]
async fn decoder_backpressure_and_recovery_use_authenticated_feedback() {
    struct Sink {
        frames: usize,
    }
    impl VideoSink for Sink {
        async fn frame(&mut self, bytes: &[u8]) -> Result<bool> {
            assert_eq!(bytes, &[0, 0, 1, 0x65]);
            self.frames += 1;
            match self.frames {
                1 => Ok(false),
                2 => Ok(true),
                _ => bail!("synthetic decoder failure"),
            }
        }
        fn request_idr(&mut self) -> bool {
            true
        }
    }
    let (a, b, ac, bc) = pair().await;
    let mut sink = Sink { frames: 0 };
    let peer = async {
        for sequence in 0..3 {
            let mut packet = Vec::new();
            Header {
                channel: Channel::Video,
                keyframe: true,
                sequence,
                frame: sequence,
                part: 0,
                parts: 1,
                timestamp_us: 0,
                generation: 0,
                budget_10ms: 0,
            }
            .encode(&[0, 0, 1, 0x65], &mut packet)
            .unwrap();
            ac.write(&packet, None).await.unwrap();
            if sequence < 2 {
                loop {
                    let mut packet = [0u8; 100];
                    let length = ac
                        .read(&mut packet, Some(Duration::from_secs(2)))
                        .await
                        .unwrap();
                    let (header, payload) = Header::decode(&packet[..length]).unwrap();
                    assert_eq!(header.channel, Channel::Feedback);
                    if Feedback::decode(payload).unwrap().request_idr {
                        break;
                    }
                }
            }
        }
    };
    let (result, ()) = tokio::join!(
        receive_frames(&bc, &mut sink, 1100, crate::config::VideoCodec::H264),
        peer
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("synthetic decoder failure"));
    assert_eq!(sink.frames, 3);
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
}
pub(crate) async fn pair() -> (Endpoint, Endpoint, DTLSConn, DTLSConn) {
    let mut a = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
    let mut b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
    let ai = crate::secure::Identity::generate();
    let bi = crate::secure::Identity::generate();
    let ap = crate::secure::Peer::parse(&ai.public.to_string()).unwrap();
    let bp = crate::secure::Peer::parse(&bi.public.to_string()).unwrap();
    a.secure(Some(&Arc::new(crate::signaling::Protection {
        identity: ai.into(),
        peer: bp,
    })))
    .unwrap();
    b.secure(Some(&Arc::new(crate::signaling::Protection {
        identity: bi.into(),
        peer: ap,
    })))
    .unwrap();
    let (ad, bd) = tokio::join!(a.description(), b.description());
    let ad = ad.unwrap();
    let bd = bd.unwrap();
    let (ac, bc) = tokio::join!(a.establish(&bd, true), b.establish(&ad, false));
    (a, b, ac.unwrap(), bc.unwrap())
}
struct Fixture {
    frames: VecDeque<Vec<u8>>,
    requested: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
}
impl Source for Fixture {
    fn poll(&mut self) -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.frames.pop_front() {
            return Ok(Some(bytes));
        }
        if self.finished.load(Ordering::Relaxed) {
            bail!("synthetic source finished");
        }
        std::thread::sleep(Duration::from_millis(2));
        Ok(None)
    }
    fn request_keyframe(&self) -> Result<()> {
        self.requested.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        assert!((100_000..=200_000_000).contains(&bitrate));
        Ok(())
    }
}
fn fixture(frames: Vec<Vec<u8>>) -> (Worker, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let requested = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let source = Fixture {
        frames: frames.into(),
        requested: requested.clone(),
        finished: finished.clone(),
    };
    (Worker::spawn(move || Ok(source)), requested, finished)
}
struct Writer {
    bytes: Vec<u8>,
    expected: usize,
    complete: Option<tokio::sync::oneshot::Sender<()>>,
}
impl AsyncWrite for Writer {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.bytes.extend_from_slice(bytes);
        if self.bytes.len() >= self.expected {
            if let Some(done) = self.complete.take() {
                let _ = done.send(());
            }
        }
        std::task::Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}
#[tokio::test]
async fn recording_flushes_on_success_and_failure_and_surfaces_final_io_errors() {
    struct Sink {
        flushed: bool,
        fail: bool,
    }
    impl AsyncWrite for Sink {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.flushed = true;
            std::task::Poll::Ready(if self.fail {
                Err(std::io::ErrorKind::StorageFull.into())
            } else {
                Ok(())
            })
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    let mut sink = Sink {
        flushed: false,
        fail: false,
    };
    finish_recording(&mut sink, Ok(())).await.unwrap();
    assert!(sink.flushed);
    sink.flushed = false;
    assert!(
        finish_recording(&mut sink, Err(anyhow!("synthetic session failure")))
            .await
            .is_err()
    );
    assert!(sink.flushed);
    sink.fail = true;
    assert_eq!(
        finish_recording(&mut sink, Ok(()))
            .await
            .unwrap_err()
            .downcast::<std::io::Error>()
            .unwrap()
            .kind(),
        std::io::ErrorKind::StorageFull
    );
}
#[tokio::test]
async fn fragmented_encoded_frames_cross_the_real_dtls_send_receive_path() {
    let (a, b, ac, bc) = pair().await;
    // Exceed the initial pacing bucket: delivery must survive real paced
    // wakeups/ACKs and assemble a complete large IDR, not only a tiny burst.
    let mut idr = vec![7u8; 256 * 1024];
    idr[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
    let delta = vec![0, 0, 1, 0x41, 9, 8, 7];
    let expected = [idr.clone(), delta.clone()].concat();
    let (worker, _, finished) = fixture(vec![idr, delta]);
    let (done, wait) = tokio::sync::oneshot::channel();
    let mut writer = Writer {
        bytes: vec![],
        expected: expected.len(),
        complete: Some(done),
    };
    let sender = async {
        let send = send_worker(&ac, Video::default(), 1100, worker);
        let stop = async {
            tokio::time::timeout(Duration::from_secs(3), wait)
                .await
                .unwrap()
                .unwrap();
            finished.store(true, Ordering::Relaxed);
        };
        let (result, ()) = tokio::join!(send, stop);
        assert!(result.is_err());
        let _ = ac.close().await;
    };
    let (_, received) = tokio::join!(sender, receive_video(&bc, &mut writer, 1100));
    assert!(received.is_err());
    assert_eq!(writer.bytes, expected);
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
}
#[tokio::test]
async fn lost_reference_frames_request_idr_and_negotiated_limits_are_enforced() {
    let (a, b, ac, bc) = pair().await;
    let mut output = Vec::new();
    let mut packet = Vec::new();
    Header {
        channel: Channel::Video,
        keyframe: false,
        sequence: 0,
        frame: 0,
        part: 0,
        parts: 1,
        timestamp_us: 0,
        generation: 0,
        budget_10ms: 0,
    }
    .encode(&[0, 0, 1, 0x41], &mut packet)
    .unwrap();
    let peer = async {
        ac.write(&packet, None).await.unwrap();
        let mut feedback = [0u8; 100];
        let length = ac
            .read(&mut feedback, Some(Duration::from_secs(2)))
            .await
            .unwrap();
        let (header, payload) = Header::decode(&feedback[..length]).unwrap();
        assert_eq!(header.channel, Channel::Feedback);
        assert!(Feedback::decode(payload).unwrap().request_idr);
        let _ = ac.close().await;
    };
    let (_, result) = tokio::join!(peer, receive_video(&bc, &mut output, 1100));
    assert!(result.is_err());
    assert!(output.is_empty());
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
    let (a, b, ac, bc) = pair().await;
    Header {
        channel: Channel::Video,
        keyframe: true,
        sequence: 0,
        frame: 0,
        part: 0,
        parts: 1,
        timestamp_us: 0,
        generation: 0,
        budget_10ms: 0,
    }
    .encode(&vec![1; 600], &mut packet)
    .unwrap();
    ac.write(&packet, None).await.unwrap();
    assert!(receive_video(&bc, &mut output, 576).await.is_err());
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
}
#[tokio::test]
async fn authenticated_feedback_reaches_source_and_invalid_feedback_stops_session() {
    let (a, b, ac, bc) = pair().await;
    let (worker, requested, _) = fixture(vec![]);
    let peer = async {
        let mut feedback = Vec::new();
        let h = Header {
            channel: Channel::Feedback,
            keyframe: false,
            sequence: 0,
            frame: 0,
            part: 0,
            parts: 1,
            timestamp_us: 0,
            generation: 0,
            budget_10ms: 0,
        };
        h.encode(&[1], &mut feedback).unwrap();
        bc.write(&feedback, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while requested.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        h.encode(&[2], &mut feedback).unwrap();
        bc.write(&feedback, None).await.unwrap();
    };
    let (result, ()) = tokio::join!(send_worker(&ac, Video::default(), 1100, worker), peer);
    assert!(result.is_err());
    assert_eq!(requested.load(Ordering::Relaxed), 1);
    #[cfg(feature = "host-capture")]
    {
        let invalid = Video {
            width: 0,
            ..Video::default()
        };
        assert!(send_worker(&ac, invalid, 1100, capture(invalid.into()))
            .await
            .is_err());
    }
    let (worker, _, _) = fixture(vec![]);
    assert!(send_worker(&ac, Video::default(), 0, worker).await.is_err());
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
    for attempt in [
        Attempt::Direct,
        Attempt::TurnUdp,
        Attempt::TurnTcp,
        Attempt::TurnTls,
    ] {
        assert_eq!(route(route_id(attempt)).unwrap(), attempt);
    }
    assert_eq!(route(4).unwrap(), Attempt::Tailcat);
    assert!(route(5).is_err());
}

#[tokio::test]
async fn authenticated_session_repairs_one_missing_part_and_reports_denied_devices() {
    use crate::{
        control::{State, Stats},
        services,
    };
    let (a, b, host, peer) = pair().await;
    let mut bytes = vec![7; 3800];
    bytes[..5].copy_from_slice(&[0, 0, 1, 0x65, 7]);
    let (worker, _, _) = fixture(vec![bytes.clone()]);
    let remote = async {
        let mut packet = [0u8; 1100];
        let mut ack = Ack::default();
        let mut assembly = Assembly::new(100_000)?;
        let mut original = None;
        for n in 0..4 {
            let len = peer.read(&mut packet, None).await?;
            let (h, p) = Header::decode(&packet[..len])?;
            assert_eq!(h.channel, Channel::Video);
            if n == 0 {
                original = Some(h);
                continue;
            }
            ack.observe(h.sequence);
            assert!(assembly.push(h, p, 1)?.is_none());
        }
        let feedback = Feedback {
            ack,
            delay_us: 0,
            request_idr: false,
            ..Default::default()
        }
        .encode()?;
        services::send(&peer, Channel::Feedback, 1, &feedback).await?;
        let n = peer.read(&mut packet, None).await?;
        let (h, p) = Header::decode(&packet[..n])?;
        let original = original.unwrap();
        assert!(h.budget_10ms <= original.budget_10ms);
        assert_eq!(
            Header {
                budget_10ms: original.budget_10ms,
                ..h
            },
            original
        );
        assert_eq!(assembly.push(h, p, 2)?.unwrap(), bytes);
        let request = State {
            display: 2,
            input: crate::control::RELATIVE,
            audio: true,
            ..Default::default()
        };
        services::send(&peer, Channel::Control, 2, &request.encode()).await?;
        let n = peer.read(&mut packet, None).await?;
        let (h, p) = Header::decode(&packet[..n])?;
        assert_eq!(h.channel, Channel::Control);
        let stats: Stats = serde_json::from_slice(p)?;
        assert_eq!(stats.permissions, [false; 3]);
        assert_eq!(stats.retries, 1);
        assert!(stats.rtt_us.is_some());
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(3),async{
        tokio::select!{r=remote=>r.unwrap(),r=send_worker(&host,Video::default(),1100,worker)=>panic!("{r:?}")}
    }).await.unwrap();
    let _ = peer.close().await;
    let _ = host.close().await;
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn recording_joins_cumulative_av1_once() {
    let (a, b, tx, rx) = pair().await;
    use tokio::io::AsyncReadExt;
    let (mut output, mut input) = tokio::io::duplex(128);
    let picture = [26, 1, 16, 34, 2, 128, 9, 34, 2, 224, 7];
    let sender = async {
        for (index, data) in [&picture[..7], &picture[..]].into_iter().enumerate() {
            let bytes = crate::subframe::pack(data, index as u8, index == 1, index == 0).unwrap();
            let mut packet = Vec::new();
            Header {
                channel: Channel::Video,
                keyframe: index == 0,
                sequence: index as u32,
                frame: index as u32,
                part: 0,
                parts: 1,
                timestamp_us: 100,
                generation: 1,
                budget_10ms: 30,
            }
            .encode(&bytes, &mut packet)
            .unwrap();
            tx.write(&packet, None).await.unwrap();
        }
        let mut actual = [0; 11];
        input.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, picture);
    };
    tokio::time::timeout(Duration::from_secs(4),async{
        let mut sink=Recording(&mut output);
        tokio::select!{
            result=receive_frames(&rx,&mut sink,1100,crate::config::VideoCodec::Av1)=>panic!("early receiver exit {result:?}"),
            ()=sender=>{}
        }
    }).await.unwrap();
    let _ = tx.close().await;
    let _ = rx.close().await;
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn encrypted_receiver_drains_interleaved_frames_and_recovers_two_erased_parts() {
    struct Sink {
        frames: Vec<(u64, Vec<u8>)>,
    }
    impl VideoSink for Sink {
        async fn frame(&mut self, _: &[u8]) -> Result<bool> {
            bail!("timestamped entry required")
        }
        async fn frame_timed(&mut self, bytes: &[u8], timestamp: u64) -> Result<bool> {
            self.frames.push((timestamp, bytes.to_vec()));
            if self.frames.len() == 3 {
                bail!("fixture complete");
            }
            Ok(true)
        }
    }
    let (a, b, tx, rx) = pair().await;
    let mut sink = Sink { frames: Vec::new() };
    let sender = async {
        let mut packet = Vec::new();
        let h = |frame: u32, part: u16| Header {
            channel: Channel::Video,
            keyframe: frame == 0,
            sequence: frame * 3 + u32::from(part),
            frame,
            part,
            parts: 3,
            timestamp_us: (u64::from(frame) + 1) * 100,
            generation: 1,
            budget_10ms: 30,
        };
        for (frame, part, data) in [
            (0, 0, &b"a"[..]),
            (1, 0, &b"x"[..]),
            (1, 1, &b"y"[..]),
            (1, 2, &b"z"[..]),
            (0, 2, &b"c"[..]),
            (0, 1, &b"b"[..]),
        ] {
            h(frame, part).encode(data, &mut packet).unwrap();
            tx.write(&packet, None).await.unwrap();
        }
        let source = [&b"l"[..], &b"o"[..], &b"p"[..]];
        for row in 0..2 {
            let payload = crate::fec::encode(3, row, 1, |i| source[i as usize]).unwrap();
            Header {
                channel: Channel::Parity,
                ..h(2, 0)
            }
            .encode(&payload, &mut packet)
            .unwrap();
            tx.write(&packet, None).await.unwrap();
        }
        h(2, 2).encode(source[2], &mut packet).unwrap();
        tx.write(&packet, None).await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            receive_frames(&rx, &mut sink, 1100, crate::config::VideoCodec::H264),
            sender
        )
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("fixture complete"));
    assert_eq!(
        sink.frames,
        vec![
            (100, b"abc".to_vec()),
            (200, b"xyz".to_vec()),
            (300, b"lop".to_vec())
        ]
    );
    let _ = tx.close().await;
    let _ = rx.close().await;
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn clipboard_round_trip_over_authenticated_datagrams() {
    use crate::clipboard::{exchange, queue, Desktop};
    #[derive(Clone, Default)]
    struct Memory(Arc<std::sync::Mutex<(u32, String)>>);
    impl Desktop for Memory {
        fn active(&self, _: usize) -> bool {
            true
        }
        fn sequence(&self) -> u32 {
            self.0.lock().unwrap().0
        }
        fn read(&self, _: usize) -> Option<String> {
            Some(self.0.lock().unwrap().1.clone())
        }
        fn write(&self, _: usize, value: &str, expected: u32) -> Option<u32> {
            let mut state = self.0.lock().unwrap();
            if state.0 != expected {
                return None;
            }
            state.0 += 1;
            state.1 = value.to_owned();
            Some(state.0)
        }
    }
    async fn route(conn: &DTLSConn, tx: tokio::sync::mpsc::Sender<crate::clipboard::Packet>) {
        let mut buf = [0; 1100];
        loop {
            let len = conn.read(&mut buf, None).await.unwrap();
            let (h, data) = Header::decode(&buf[..len]).unwrap();
            assert_eq!(h.channel, Channel::Clipboard);
            tx.send((h.sequence, data.to_vec())).await.unwrap();
        }
    }
    let (a, b, ac, bc) = pair().await;
    let left = Memory::default();
    let right = Memory::default();
    let panel = Arc::new(crate::control::Panel::default());
    panel.change(|s| s.input = 3);
    panel.clipboard_window(1);
    let (l, lr) = queue();
    let (r, rr) = queue();
    let test = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let value = "Árvíztűrő 🖥️\r\n".repeat(90);
        left.write(1, &value, 0).unwrap();
        while right.sequence() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(right.read(0).unwrap(), value);
        tokio::time::sleep(Duration::from_millis(150)).await;
        right.write(0, "return", 1).unwrap();
        while left.sequence() == 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(left.read(1).unwrap(), "return");
        assert_eq!((left.sequence(), right.sequence()), (2, 2));
    };
    tokio::select! {
    _=exchange(&ac,Some(panel),lr,false,left.clone())=>panic!(),
    _=exchange(&bc,None,rr,true,right.clone())=>panic!(),
    _=route(&ac,l)=>panic!(),
    _=route(&bc,r)=>panic!(),
    _=test=>(),
    _=tokio::time::sleep(Duration::from_secs(8))=>panic!("clipboard deadline")
    }
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
}
