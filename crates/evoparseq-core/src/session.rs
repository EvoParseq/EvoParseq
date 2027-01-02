//! Authenticated EvoParseq media, controls and session diagnostics.
#[path = "session_candidates.rs"]
pub(crate) mod candidates;
#[path = "turn_standby.rs"]
mod standby;
#[cfg(test)]
#[path = "session_tests.rs"]
pub(crate) mod tests;
#[cfg(test)]
use crate::protocol::Assembly;
use crate::{
    config::Settings,
    congestion::Feedback,
    diagnostics::step,
    protocol::{Channel, Header},
    reassembly::Window,
    recovery::{Ack, AckCadence},
    route::{Attempt, Failure, Plan},
    signaling::{automatic::SessionInbox, session_id, Body, Inbox, Signal},
    transport::{Endpoint, Turn, TurnProvider, Unreachable},
};
#[cfg(any(feature = "host-capture", test))]
use crate::{
    config::Video,
    congestion::{adaptive_frame_budget, Controller},
    media::Worker,
    protocol::MAX_FRAME,
    recovery::Pacer,
};
#[cfg(any(feature = "host-capture", test))]
use anyhow::{anyhow, ensure};
use anyhow::{bail, Result};
use dtls::conn::DTLSConn;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
#[cfg(any(windows, test))]
use tokio::io::{AsyncWrite, AsyncWriteExt};
#[cfg(windows)]
use {crate::transport::EnvironmentTurn, std::path::Path};

#[cfg(windows)]
async fn mailbox(settings: &Settings) -> Result<Inbox> {
    let keys = step("identity_load", async {
        crate::identity::load_secure(&settings.identity)
    })
    .await?;
    paired_mailbox(settings, keys).await
}
async fn paired_mailbox(settings: &Settings, keys: crate::secure::Identity) -> Result<Inbox> {
    let mut inbox = step(
        "nostr_connect",
        Inbox::open_secure(
            keys,
            crate::secure::Peer::parse(&settings.peer)?,
            settings.relays.as_deref(),
            &settings.cache_path(),
        ),
    )
    .await?;
    if !settings.peers.is_empty() {
        inbox.permit_clients(&settings.peers)?;
    }
    Ok(inbox)
}
fn route_id(attempt: Attempt) -> u8 {
    match attempt {
        Attempt::Direct => 0,
        Attempt::TurnUdp => 1,
        Attempt::TurnTcp => 2,
        Attempt::TurnTls => 3,
        Attempt::Tailcat => crate::route::TAILCAT_ID,
    }
}
#[cfg(any(feature = "host-capture", test))]
fn route(value: u8) -> Result<Attempt> {
    match value {
        0 => Ok(Attempt::Direct),
        1 => Ok(Attempt::TurnUdp),
        2 => Ok(Attempt::TurnTcp),
        3 => Ok(Attempt::TurnTls),
        crate::route::TAILCAT_ID => Ok(Attempt::Tailcat),
        _ => bail!("unknown route"),
    }
}

/// Each attempt has fresh ICE credentials, ephemeral DTLS agreement and session id. No live
/// route switching and no fallback on Nostr or DTLS authentication failure.
#[cfg(windows)]
pub async fn receive(settings: &Settings, output: &Path) -> Result<()> {
    // create_new prevents overwriting an existing recording. Recording is a
    // deliberate diagnostic command, not the eventual product client GUI.
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .await?;
    let result = receive_into(settings, &mut Recording(&mut file), async {
        tokio::signal::ctrl_c().await.map_err(Into::into)
    })
    .await;
    finish_recording(&mut file, result).await
}

/// A complete encoded access unit, borrowed until submission finishes. Native
/// clients feed their existing decoder; no decoded pixels cross this boundary.
pub trait VideoSink {
    fn select_display(&mut self, index: usize) -> Result<()> {
        anyhow::ensure!(index == 0, "unexpected companion video");
        Ok(())
    }
    fn configuration_changed(&mut self) {}
    fn panel(&self) -> Option<std::sync::Arc<crate::control::Panel>> {
        None
    }
    fn frame(&mut self, bytes: &[u8]) -> impl std::future::Future<Output = Result<bool>>;
    fn frame_timed(
        &mut self,
        bytes: &[u8],
        _timestamp_us: u64,
    ) -> impl std::future::Future<Output = Result<bool>> {
        self.frame(bytes)
    }
    fn request_idr(&mut self) -> bool {
        false
    }
}
#[cfg(any(windows, test))]
struct Recording<'a, W>(&'a mut W);
#[cfg(any(windows, test))]
impl<W: AsyncWrite + Unpin> VideoSink for Recording<'_, W> {
    async fn frame(&mut self, bytes: &[u8]) -> Result<bool> {
        self.0.write_all(bytes).await?;
        Ok(true)
    }
}

/// Explicit experimental connection. It uses only EvoParseq pairing/policy and
/// never changes an existing WebRTC or LOWLAT session or its saved settings.
#[cfg(windows)]
pub async fn receive_into(
    settings: &Settings,
    sink: &mut impl VideoSink,
    stop: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    receive_into_with_turn(settings, sink, stop, &mut EnvironmentTurn).await
}
/// Prepare the allocating peer before Connect starts the host's answer deadline.
pub(crate) async fn request_offer(
    mailbox: &mut Inbox,
    id: &str,
    attempt: Attempt,
    stream: impl Into<crate::config::Stream>,
    provider: &mut impl TurnProvider,
) -> Result<(Signal, Option<Turn>)> {
    let mut stream = stream.into();
    stream.port_mapping = attempt == Attempt::Direct && provider.port_mapping();
    let turn = if matches!(attempt, Attempt::Direct | Attempt::Tailcat) {
        None
    } else {
        Some(step("turn_credentials", provider.credentials(attempt)).await?)
    };
    Ok((signal_offer(mailbox, id, attempt, stream).await?, turn))
}
async fn signal_offer(
    mailbox: &mut Inbox,
    id: &str,
    attempt: Attempt,
    stream: crate::config::Stream,
) -> Result<Signal> {
    step(
        "nostr_connect_request",
        mailbox.request(id, route_id(attempt), stream.clone()),
    )
    .await?;
    step(
        "nostr_offer_wait",
        mailbox.offer(id, route_id(attempt), stream),
    )
    .await
}
pub async fn receive_into_with_turn(
    #[cfg(target_os = "linux")] keys: crate::secure::Identity,
    settings: &Settings,
    sink: &mut impl VideoSink,
    stop: impl std::future::Future<Output = Result<()>>,
    provider: &mut impl TurnProvider,
) -> Result<()> {
    #[cfg(windows)]
    let opening = mailbox(settings);
    #[cfg(target_os = "linux")]
    let opening = paired_mailbox(settings, keys);
    receive_with_inbox(settings, sink, stop, provider, opening).await
}
pub(crate) async fn receive_with_inbox(
    settings: &Settings,
    sink: &mut impl VideoSink,
    stop: impl std::future::Future<Output = Result<()>>,
    provider: &mut impl TurnProvider,
    opening: impl std::future::Future<Output = Result<Inbox>>,
) -> Result<()> {
    let mut standby = None;
    let result = receive_attempts(settings, sink, stop, provider, &mut standby, opening).await;
    standby::discard(&mut standby).await;
    result
}
async fn receive_attempts(
    settings: &Settings,
    sink: &mut impl VideoSink,
    stop: impl std::future::Future<Output = Result<()>>,
    provider: &mut impl TurnProvider,
    standby: &mut Option<standby::Ready>,
    opening: impl std::future::Future<Output = Result<Inbox>>,
) -> Result<()> {
    if let Some(panel) = sink.panel() {
        panel.multiple_displays.store(false, Ordering::Release);
    }
    tokio::pin!(stop);
    let mut mailbox =
        tokio::select! {biased;result=&mut stop=>return result,result=opening=>result?};
    let mut plan = Plan::new(settings.mode()?, provider.available())?;
    while let Some(attempt) = plan.current() {
        let id = session_id()?;
        log::info!(target:crate::diagnostics::TARGET,"connect_request=started");
        if standby
            .as_ref()
            .is_some_and(|s| attempt != Attempt::TurnUdp || !s.fresh())
        {
            standby::discard(standby).await;
        }
        if let Some(panel) = sink.panel() {
            panel.multiple_displays.store(false, Ordering::Release);
        }
        let mut initial = settings.stream();
        initial.display = crate::control::initial_display(initial.display);
        let (offer, turn) = if standby.is_some() {
            tokio::select! {result=&mut stop=>return result, result=signal_offer(&mut mailbox,&id,attempt,initial)=>(result?,None)}
        } else {
            tokio::select! {result=&mut stop=>return result,result=request_offer(&mut mailbox,&id,attempt,initial,provider)=>result?}
        };
        let received = tokio::time::Instant::now();
        let id = offer.session.clone();
        if matches!(offer.body, Body::Unavailable) {
            log::warn!(target:crate::diagnostics::TARGET,"host_reported_route_unavailable=true");
            plan.failed(Failure::Unreachable);
            continue;
        }
        let Body::Offer { description } = offer.body else {
            bail!("host rejected the connection attempt");
        };
        if let Some(panel) = sink.panel() {
            *panel.gpus.lock().unwrap() = description.gpus.clone();
        }
        if attempt == Attempt::Tailcat {
            let mut signaling = SessionInbox::new(mailbox);
            let mut endpoint = Endpoint::for_route(Attempt::Direct, None, true, false).await?;
            let mut active = None;
            let result = tokio::select! { result=&mut stop=>result,result=async{
                endpoint.secure(signaling.local().protection())?;
                let local=endpoint.tailcat_description(String::new())?;
                let address=description.tailcat.clone().ok_or_else(||anyhow::anyhow!("expected Tailcat address"))?;
                let agreed=crate::tailcat::path::hello().negotiate(&crate::negotiation::Hello::decode(&description.hello)?,settings.video.codec as u16)?;
                let raw=crate::tailcat::dial(address).await?;
                signaling.local().send(&Signal::new(id,Body::Answer{description:local})?).await?;
                active=Some(endpoint.authenticate(raw.clone(),&description,true,Instant::now()).await?);
                plan.selected(attempt)?;
                let panel=sink.panel();
                if let Some(p)=&panel{
                    *p.tailcat.lock().unwrap()=None;
                    let directory=std::sync::Arc::new(crate::control::RelayDirectory::default());
                    *p.tailcat_directory.lock().unwrap()=Some(directory.clone());
                    if let Some(address)=description.tailcat.clone(){crate::tailcat::discover_nodes(&directory,address);}
                    p.negotiate_displays(agreed.features.contains(&crate::negotiation::FEATURE_DISPLAYS));
                    p.absolute.store(agreed.features.contains(&crate::negotiation::FEATURE_ABSOLUTE),Ordering::Relaxed);
                    *p.ice.lock().unwrap()=None;
                    *p.route.lock().unwrap()="Tailcat".into();
                }
                let link=crate::link::monitor::Monitor::new(None,&agreed.features);
                let conn=active.as_ref().unwrap();
                tokio::select!{result=crate::tailcat::path::observe(&raw,conn,panel.as_deref(),agreed.features.contains(&crate::tailcat::path::FEATURE))=>result,result=receive_monitored(conn,sink,agreed.max_datagram,settings.video.codec,link)=>result,_=maintain_tailcat(&mut signaling)=>bail!("signaling stopped")}
            }=>result};
            if let Some(connection) = active {
                let _ = connection.close().await;
            }
            endpoint.close().await;
            return result;
        }
        anyhow::ensure!(description.tailcat.is_none(), "unexpected Tailcat offer");
        let (mut endpoint, started) = if let Some(mut ready) = standby.take() {
            let snapshot = ready.gathering.snapshot();
            log::info!(target:crate::diagnostics::TARGET,"turn_prepare=reused carrier=udp relay_ready={}",!snapshot.candidates.is_empty());
            (ready.endpoint, Some(ready.gathering))
        } else {
            (
                tokio::select! { result=&mut stop=>return result,
                result=step("ice_agent_create",Endpoint::new(attempt,turn.as_ref(),false))=>result?},
                None,
            )
        };
        if let Err(e) = endpoint.secure(mailbox.protection()) {
            endpoint.close().await;
            return Err(e);
        }
        endpoint.allow_mapping(attempt == Attempt::Direct && provider.port_mapping());
        let mut active = None;
        let mut signaling = SessionInbox::new(mailbox);
        let result = tokio::select! {result=&mut stop=>result,result=async {
            let mut gathering=match started {Some(g)=>g,None=>endpoint.start_gathering()?};
            let mut local=match step("ice_initial_candidates",gathering.initial(&endpoint)).await{
                Err(error) if plan.allows(Attempt::Tailcat) && (error.is::<crate::transport::NoCandidates>()||error.is::<Unreachable>())=>{
                    // Release the host's outstanding answer wait before the next request.
                    if signaling.local().send(&Signal::new(id.clone(),Body::Unavailable)?).await.is_err(){
                        log::warn!(target:crate::diagnostics::TARGET,"ice_release_notice_failed=true");
                    }
                    return Err(Unreachable.into());
                }
                other=>other?,
            };
            gathering.ready(&endpoint,&mut local,Some((&description.candidates,received)));
            let local_candidates=local.candidates.clone();
            step("nostr_answer_publish",signaling.local().send(&Signal::new(id.clone(),Body::Answer {description:local})?)).await?;
            let remember=gathering.coordinate(&endpoint,&local_candidates,&description);
            endpoint.prepare_remote(&description)?;
            let driver=candidates::Driver {endpoint:&endpoint,mailbox:&mut signaling,gathering,
                local:crate::candidate_exchange::Snapshot{candidates:local_candidates,complete:false},
                remote:crate::candidate_exchange::Remote::new(description.candidates.clone())?,session:&id};
            let control=driver.run();tokio::pin!(control);
            active=Some(tokio::select!{result=standby::connect(endpoint.establish_prepared(&description,true),standby,provider,&plan)=>result?,_=&mut control=>bail!("candidate driver stopped")});
            // Release an unused relay alongside media reception. Never block first video on cleanup.
            if let Some(unused)=standby.take(){tokio::spawn(unused.close());}
            endpoint.require_receiver_route(attempt)?;
            let agreed=crate::negotiation::Hello::implemented().negotiate(&crate::negotiation::Hello::decode(&description.hello)?,settings.video.codec as u16)?;
            let datagram=agreed.max_datagram;
            let multi=agreed.features.contains(&crate::negotiation::FEATURE_DISPLAYS);
            if let Some(p)=sink.panel(){p.negotiate_displays(multi);p.absolute.store(agreed.features.contains(&crate::negotiation::FEATURE_ABSOLUTE),std::sync::atomic::Ordering::Relaxed);}
            plan.selected(attempt)?;
            if attempt==Attempt::Direct && endpoint.selected_route()==Some("Direct"){
                remember(&endpoint);
            }
            println!("Authenticated EvoParseq {}; route={}",settings.video.codec.label(),endpoint.selected_route().unwrap_or("Unknown"));
            let path=endpoint.report_selection(attempt);
            if let Some(p)=sink.panel(){*p.tailcat.lock().unwrap()=None;*p.tailcat_directory.lock().unwrap()=None;*p.ice.lock().unwrap()=path;*p.route.lock().unwrap()=format!("{} ({attempt:?})",endpoint.selected_route().unwrap_or("Unknown"));}

            let media_ip=endpoint.media_ip();
            #[cfg(all(target_os="linux",feature="linux-client"))]
            if let (Some(panel),Some(ip))=(sink.panel(),media_ip){let _=panel.media_ip.set(ip);}
            let link=crate::link::monitor::Monitor::new(media_ip,&agreed.features);
            #[cfg(windows)]
            let link=link.with_scan_pause(provider.pause_bgscan());
            tokio::select! { biased; result=step("video_receive",receive_monitored(active.as_ref().unwrap(),sink,datagram,settings.video.codec,link))=>result,_=&mut control=>bail!("candidate driver stopped") }
        }=>result};
        if let Some(connection) = active {
            let _ = connection.close().await;
        }
        endpoint.close().await;
        match result {
            Err(error) if error.is::<Unreachable>() => {
                plan.failed(Failure::Unreachable);
                mailbox = signaling.finish().await?;
            }
            other => return other,
        }
    }
    bail!("no permitted route established an authenticated session")
}
async fn maintain_tailcat(signaling: &mut SessionInbox) {
    signaling.maintain().await;
    std::future::pending::<()>().await;
}
/// No ICE resources or offer wait are created until the request targets this
/// process instance. Historical gift wraps remain encrypted but harmless.
#[cfg(any(feature = "host-capture", test))]
pub(crate) async fn await_request(mailbox: &mut Inbox) -> Result<Signal> {
    let instance = mailbox.instance()?.to_string();
    loop {
        let request = mailbox.receive(None).await?;
        if matches!(request.body, Body::Discover) {
            mailbox
                .send(&Signal::new(
                    request.session,
                    Body::Challenge {
                        host_instance: instance.clone(),
                    },
                )?)
                .await?;
            continue;
        }
        if request.targets_host(&instance) {
            log::info!(target:crate::diagnostics::TARGET,"connect_request=accepted");
            mailbox.lock_client(true);
            return Ok(request);
        }
        if matches!(request.body, Body::Connect { .. }) {
            log::info!(target:crate::diagnostics::TARGET,"connect_request=ignored reason=stale_host_instance");
        }
    }
}
#[cfg(feature = "host-capture")]
pub async fn serve(settings: &Settings) -> Result<()> {
    serve_until(settings, async { Ok(tokio::signal::ctrl_c().await?) }).await
}
#[cfg(feature = "host-capture")]
pub async fn serve_until(
    settings: &Settings,
    stop: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    serve_monitored(settings, stop, std::sync::Arc::default()).await
}
#[cfg(feature = "host-capture")]
pub async fn serve_monitored(
    settings: &Settings,
    stop: impl std::future::Future<Output = Result<()>>,
    status: std::sync::Arc<crate::host_status::HostStatus>,
) -> Result<()> {
    struct Reset(std::sync::Arc<crate::host_status::HostStatus>);
    impl Drop for Reset {
        fn drop(&mut self) {
            self.0.set_active(false);
            self.0
                .set_signaling(crate::host_status::Signaling::Disconnected);
        }
    }
    let _reset = Reset(status.clone());
    status.set_signaling(crate::host_status::Signaling::Connecting);
    tokio::pin!(stop);
    let mut inbox =
        tokio::select! {result=&mut stop=>return result,result=mailbox(settings)=>result?};
    inbox.observe(status.clone());
    serve_sessions(
        Video::MAXIMUM,
        inbox,
        false,
        |mut stream| {
            if !settings.permissions.display {
                stream.display = 0;
            }
            let mut worker = capture(stream);
            worker.permissions = settings.permissions;
            worker.spectator = status.spectator.clone();
            worker
        },
        stop,
        || mailbox(settings),
    )
    .await
}

#[cfg(feature = "host-capture")]
fn capture(mut stream: crate::config::Stream) -> Worker {
    let mode = stream.display;
    if crate::control::display_count(mode) > 1 {
        stream.display = 2;
    }
    let mut primary = capture_one(stream.clone());
    primary
        .meters
        .requested_group
        .store(mode, Ordering::Relaxed);
    #[cfg(feature = "devices")]
    resize_group(&mut primary, mode, stream.video, stream.video.bitrate);
    primary
}
#[cfg(all(feature = "host-capture", feature = "devices"))]
fn resize_group(worker: &mut Worker, mode: u8, video: Video, rate: u32) {
    worker.resize_group(mode, video, rate, capture_one);
}
#[cfg(feature = "host-capture")]
fn capture_one(stream: crate::config::Stream) -> Worker {
    let video = stream.video;
    let initial = crate::control::LiveVideo {
        video,
        slice_rows: stream.slice_rows,
    };
    let meters = std::sync::Arc::new(crate::media::Meters {
        slice_rows: stream.slice_rows.into(),
        encoder: stream.encoder,
        desired: stream.display.into(),
        ..Default::default()
    });
    let data = meters.clone();
    #[cfg(feature = "devices")]
    let mut worker = Worker::spawn_config(
        move || crate::devices::Desktop::open(video, data),
        Some(initial),
    );
    #[cfg(not(feature = "devices"))]
    let mut worker = Worker::spawn_config(
        move || crate::windows::Capture::target(video, None, data, false),
        Some(initial),
    );
    worker.meters = meters;
    worker
}

#[cfg(any(feature = "host-capture", test))]
pub(crate) async fn serve_sessions<F: std::future::Future<Output = Result<Inbox>>>(
    limit: Video,
    mut inbox: Inbox,
    loopback: bool,
    start: impl Fn(crate::config::Stream) -> Worker,
    stop: impl std::future::Future<Output = Result<()>>,
    reopen: impl Fn() -> F,
) -> Result<()> {
    tokio::pin!(stop);
    let reopen = &reopen;
    let reconnect = |observer: Option<std::sync::Arc<crate::host_status::HostStatus>>| async move {
        if let Some(status) = &observer {
            status.set_signaling(crate::host_status::Signaling::Unavailable);
        }
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Ok(mut next) = reopen().await {
                if let Some(status) = observer {
                    next.observe(status);
                }
                break next;
            }
        }
    };
    loop {
        inbox.lock_client(false);
        inbox.presence(crate::presence::State::Online).await;
        println!("Waiting for a paired EvoParseq client...");
        let request = tokio::select! { biased;
            result=&mut stop=>{inbox.presence(crate::presence::State::Offline).await;return result},
            result=await_request(&mut inbox)=>result
        };
        let Ok(request) = request else {
            eprintln!("Signaling unavailable. Reconnecting...");
            let observer = inbox.observer();
            inbox =
                tokio::select! {result=&mut stop=>return result, next=reconnect(observer)=>next};
            continue;
        };
        // Own both handles outside the cancellable future. Drop the driver
        // and capture worker before closing DTLS, then the ICE agent.
        inbox.presence(crate::presence::State::Busy).await;
        let mut session = HostSession::default();
        let observer = inbox.observer();
        let mut signaling = SessionInbox::new(inbox);
        let outcome = tokio::select! { biased;
            result=&mut stop=>Control::Stop(result),
            result=session.run(&mut signaling,request,limit,loopback,&start)=>Control::Session(result),
        };
        session.close().await;
        if let Control::Session(Err(error)) = &outcome {
            crate::diagnostics::observe_error(error);
        }
        inbox = match signaling.finish().await {
            Ok(restored) => restored,
            Err(error) => {
                crate::diagnostics::observe_error(&error);
                if let Control::Stop(result) = outcome {
                    return result;
                }
                inbox = tokio::select! {result=&mut stop=>return result, next=reconnect(observer)=>next};
                continue;
            }
        };
        match outcome {
            Control::Stop(result) => {
                inbox.presence(crate::presence::State::Offline).await;
                return result;
            }
            Control::Session(Err(error))
                if matches!(
                    error.downcast_ref::<dtls::Error>(),
                    Some(dtls::Error::ErrAlertFatalOrClose)
                ) =>
            {
                println!("Peer closed the DTLS session or sent a fatal alert.")
            }
            Control::Session(Err(error)) => eprintln!("Session ended ({error})."),
            Control::Session(Ok(())) => println!("Session finished."),
        }
    }
}

#[derive(Default)]
#[cfg(any(feature = "host-capture", test))]
struct HostSession {
    transport: Option<Endpoint>,
    active: Option<DTLSConn>,
}
#[cfg(any(feature = "host-capture", test))]
impl HostSession {
    async fn close(self) {
        if let Some(connection) = self.active {
            let _ = connection.close().await;
        }
        if let Some(endpoint) = self.transport {
            endpoint.close().await;
        }
    }
    async fn run(
        &mut self,
        signaling: &mut SessionInbox,
        request: Signal,
        limit: Video,
        loopback: bool,
        start: &impl Fn(crate::config::Stream) -> Worker,
    ) -> Result<()> {
        let mailbox = signaling.local();
        let Body::Connect {
            route: requested,
            stream,
            ..
        } = request.body
        else {
            bail!("expected connection request")
        };
        let attempt = route(requested)?;
        let video = stream.video;
        if video.width > limit.width
            || video.height > limit.height
            || video.fps > limit.fps
            || video.bitrate > limit.bitrate
        {
            return mailbox
                .send(&Signal::new(request.session, Body::Reject)?)
                .await;
        }
        if attempt == Attempt::Tailcat {
            ensure!(
                mailbox.protection().is_some(),
                "secure Tailcat pairing required"
            );
            let mut transport = Endpoint::for_route(Attempt::Direct, None, true, false).await?;
            transport.secure(mailbox.protection())?;
            let endpoint = &*self.transport.insert(transport);
            let (listener, address) = match crate::tailcat::HostListener::start().await {
                Ok(ready) => ready,
                Err(error) => {
                    mailbox
                        .send(&Signal::new(request.session, Body::Unavailable)?)
                        .await?;
                    return Err(error);
                }
            };
            let description = endpoint.tailcat_description(address)?;
            #[cfg(windows)]
            let description = {
                let mut description = description;
                description.gpus = crate::gpu_windows::enumerate()
                    .ok()
                    .map(|gpus| gpus.into_iter().map(|g| g.preference).collect());
                description
            };
            let offer = Signal::new(request.session, Body::Offer { description })?;
            mailbox.send(&offer).await?;
            let (remote, pending) = candidates::answer(mailbox, &offer).await?;
            ensure!(
                remote.tailcat.as_deref() == Some("") && pending.is_none(),
                "expected Tailcat answer"
            );
            let hello = crate::negotiation::Hello::decode(&remote.hello)?;
            ensure!(
                video.codec == crate::config::VideoCodec::H264 || hello.minor >= 1,
                "modern codecs require ordered chunk support"
            );
            let agreed = crate::tailcat::path::hello().negotiate(&hello, video.codec as u16)?;
            let expected = crate::control::display_count(stream.display);
            ensure!(
                expected == 1
                    || agreed
                        .features
                        .contains(&crate::negotiation::FEATURE_DISPLAYS),
                "unsupported display group"
            );
            let raw = listener.accept().await?;
            let policy = crate::tailcat::path::Policy::new(
                &raw,
                video.bitrate,
                agreed.features.contains(&crate::tailcat::path::FEATURE),
            );
            let connection = &*self.active.insert(
                endpoint
                    .authenticate(raw, &remote, false, Instant::now())
                    .await?,
            );
            let mut stream = stream;
            stream.video.bitrate = stream.video.bitrate.min(crate::tailcat::VIDEO_CAP);
            let video = stream.video;
            let worker = start(stream);
            ensure!(
                worker.extra.len() + 1 == expected,
                "host refused paired display capture"
            );
            let link = crate::link::monitor::Monitor::new(None, &agreed.features);
            log::info!(target:crate::diagnostics::TARGET,"carrier=tailcat limit_bps={}",crate::tailcat::LIMITED_BPS);
            return tokio::select! {
                result=send_monitored(connection,video,agreed.max_datagram,worker,link,Some(policy))=>result,
                _=maintain_tailcat(signaling)=>bail!("signaling stopped"),
            };
        }
        // TURN allocation belongs to the receiver alone.
        let mut transport =
            Endpoint::for_route(Attempt::Direct, None, loopback, attempt == Attempt::Direct)
                .await?;
        transport.secure(mailbox.protection())?;
        transport.allow_mapping(
            attempt == Attempt::Direct
                && stream.port_mapping
                && mailbox.observer().is_some_and(|s| s.allows_mapping()),
        );
        let endpoint = &*self.transport.insert(transport);
        let failed = ice_failure(endpoint);
        let mut gathering = endpoint.start_gathering()?;
        let mut description =
            match step("ice_initial_candidates", gathering.initial(endpoint)).await {
                Ok(description) => description,
                Err(error) if error.is::<Unreachable>() => {
                    mailbox
                        .send(&Signal::new(request.session.clone(), Body::Unavailable)?)
                        .await?;
                    return Err(error);
                }
                Err(error) => return Err(error),
            };
        #[cfg(windows)]
        {
            description.gpus = crate::gpu_windows::enumerate()
                .ok()
                .map(|gpus| gpus.into_iter().map(|g| g.preference).collect());
        }
        gathering.ready(endpoint, &mut description, None);
        let local_candidates = description.candidates.clone();
        let offer = Signal::new(request.session.clone(), Body::Offer { description })?;
        step("nostr_offer_publish", mailbox.send(&offer)).await?;
        let (description, pending) =
            step("nostr_answer_wait", candidates::answer(mailbox, &offer)).await?;
        ensure!(description.tailcat.is_none(), "unexpected Tailcat answer");
        let remember = gathering.coordinate(endpoint, &local_candidates, &description);
        endpoint.prepare_remote(&description)?;
        let mut remote = crate::candidate_exchange::Remote::new(description.candidates.clone())?;
        if let Some(snapshot) = pending {
            let added = remote.accept(&snapshot)?;
            endpoint.add_candidates(&snapshot.candidates[added])?;
        }
        let driver = candidates::Driver {
            endpoint,
            mailbox: signaling,
            gathering,
            local: crate::candidate_exchange::Snapshot {
                candidates: local_candidates,
                complete: false,
            },
            remote,
            session: &request.session,
        };
        let control = driver.run();
        tokio::pin!(control);
        let connection=&*self.active.insert(tokio::select!{result=endpoint.establish_prepared(&description,false)=>result?,_=&mut control=>bail!("candidate driver stopped")});
        let remote_hello = crate::negotiation::Hello::decode(&description.hello)?;
        ensure!(
            video.codec == crate::config::VideoCodec::H264 || remote_hello.minor >= 1,
            "modern codecs require ordered chunk support"
        );
        let agreed = crate::negotiation::Hello::implemented()
            .negotiate(&remote_hello, video.codec as u16)?;
        let datagram = agreed.max_datagram;
        let link = crate::link::monitor::Monitor::new(endpoint.media_ip(), &agreed.features);
        println!(
            "Authenticated EvoParseq {}; route={}; requested_client_carrier={attempt:?}",
            video.codec.label(),
            crate::route::host_route_evidence(endpoint.selected_route(), attempt)
        );
        if attempt == Attempt::Direct && endpoint.selected_route() == Some("Direct") {
            remember(endpoint);
        }
        let path = endpoint.report_selection(attempt);
        let expected = crate::control::display_count(stream.display);
        ensure!(
            expected == 1
                || agreed
                    .features
                    .contains(&crate::negotiation::FEATURE_DISPLAYS),
            "unsupported display group"
        );
        let mut worker = start(stream);
        ensure!(
            worker.extra.len() + 1 == expected,
            "host refused paired display capture"
        );
        worker.host_probe = path.map(|p| p.predicted);
        tokio::select! {
            biased;
            _=failed.notified()=>Err(anyhow!("ICE connection failed").context(crate::diagnostics::MediaStage("ice_failed"))),
            result=send_monitored(connection,video,datagram,worker,link,None)=>result.map_err(|e|if e.is::<crate::diagnostics::MediaStage>(){e}else{e.context(crate::diagnostics::MediaStage("media_send"))}),
            _=&mut control=>Err(anyhow!("candidate driver stopped").context(crate::diagnostics::MediaStage("candidate_driver"))),
        }
    }
}
#[cfg(any(feature = "host-capture", test))]
enum Control {
    Stop(Result<()>),
    Session(Result<()>),
}

#[cfg(any(feature = "host-capture", test))]
fn ice_failure(endpoint: &Endpoint) -> std::sync::Arc<tokio::sync::Notify> {
    let failed = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = failed.clone();
    endpoint
        .agent
        .on_connection_state_change(Box::new(move |state| {
            if state == webrtc_ice::state::ConnectionState::Failed {
                signal.notify_one();
            }
            Box::pin(async {})
        }));
    failed
}

#[cfg(any(feature = "host-capture", test))]
#[test]
fn feedback_during_recovery_does_not_consume_the_next_request() {
    let mut keys = KeyRequests::default();
    assert!(!keys.admit_video(1, None, true));
    assert!(keys.admit_video(2, None, false));
    assert!(!keys.admit_video(3, None, false));
    assert!(keys.admit_video(100_002, None, false));
    keys.sent_key = Some(42);
    let ack = crate::recovery::Ack {
        newest: Some(42),
        previous: 0,
    };
    assert!(!keys.fixed_feedback(100_003, None, false, Default::default()));
    assert!(!keys.fixed_feedback(100_004, None, true, ack));
    assert!(keys.fixed_feedback(100_005, None, false, ack));
    assert!(!keys.fixed_feedback(100_006, None, false, ack));
}
#[cfg(any(feature = "host-capture", test))]
#[derive(Default)]
struct KeyRequests {
    last: Option<u64>,
    next_chunk: Option<u8>,
    partial_at: u64,
    sent_key: Option<u32>,
    last_complete: Option<u64>,
    resumed_after: Option<u64>,
    // At most one suppressed explicit request, identified by outage and
    // ACK frontier. No stored media, extra timer or unsolicited IDR.
    scan_request: Option<(u64, u32)>,
    wifi_retry_at: Option<u64>,
    burst_guard: u64,
    coalesced: u64,
}
#[cfg(any(feature = "host-capture", test))]
impl KeyRequests {
    // Only chunk zero carries KEY. Advance only after a successful final
    // datagram and require every continuation in order before recording its ACK.
    fn sent_unit(
        &mut self,
        chunk: Option<(u8, bool, bool)>,
        key: bool,
        sequence: u32,
    ) -> Option<u8> {
        let (index, last, key) = chunk.unwrap_or((0, true, key));
        let follows = self.next_chunk.take() == Some(index);
        if !(key || follows) {
            return None;
        }
        if !last {
            self.next_chunk = Some(index + 1);
            return None;
        }
        self.sent_key = Some(sequence);
        Some(index)
    }

    fn sent_video(
        &mut self,
        bytes: &[u8],
        key: bool,
        sequence: u32,
        now: u64,
    ) -> Result<Option<u8>> {
        let last = self.sent_unit(crate::subframe::flags(bytes)?, key, sequence);
        if self.next_chunk.is_some() {
            self.partial_at = now;
        }
        if last.is_some() {
            self.completed(now, sequence);
        }
        Ok(last)
    }

    fn abandon(&mut self, repair: &mut crate::repair::Repair, outbox: &mut crate::repair::Outbox) {
        self.scan_request = None;
        self.next_chunk = None;
        self.partial_at = 0;
        repair.retire(outbox);
    }

    fn request(
        &mut self,
        now: u64,
        ack: crate::recovery::Ack,
        rtt: Option<u64>,
        recovering: bool,
        urgent: bool,
    ) -> bool {
        // Only a one-shot transition to a full AV1 recovery frame can bypass
        // an in-flight response. Normal tile feedback uses the common guard.
        if urgent {
            self.admit(now, rtt, true)
        } else {
            self.fixed_feedback(now, rtt, recovering, ack)
        }
    }
    #[cfg(test)]
    // Receiver retries after 100 ms. Allow a round trip for the first
    // response, but never block local recovery after a missed send deadline.
    fn admit_video(&mut self, now: u64, rtt: Option<u64>, recovering: bool) -> bool {
        self.fixed_feedback(now, rtt, recovering, Default::default())
    }
    // A fully transmitted random-access picture supersedes the old reference chain.
    // Time the guard from the last successful send, never a partial frame.
    fn completed(&mut self, now: u64, sequence: u32) {
        self.scan_request = None;
        // Back off only across a run of completed responses. A quiet
        // interval resets the guard and no suppressed request extends it.
        self.burst_guard = match self.last_complete {
            Some(last) if now.saturating_sub(last) < 750_000 => {
                if self.burst_guard == 0 {
                    200_000
                } else {
                    (self.burst_guard + 100_000).min(450_000)
                }
            }
            _ => 0,
        };
        self.last_complete = Some(now);
        self.sent_key = Some(sequence);
    }

    fn fixed_feedback(
        &mut self,
        now: u64,
        rtt: Option<u64>,
        recovering: bool,
        ack: crate::recovery::Ack,
    ) -> bool {
        // Never block recovery indefinitely if the encoder loses a tail.
        if recovering
            || (self.next_chunk.is_some() && now.saturating_sub(self.partial_at) < 100_000)
        {
            return false;
        }
        // Keep the first fresh rejection responsive. During a burst give
        // the decoder time to consume a complete replacement before retrying.
        let guard = self.burst_guard;
        if self.last_complete.is_some_and(|last| {
            let age = now.saturating_sub(last);
            age < guard
                || (ack.newest.is_some()
                    && age < rtt.unwrap_or(0).min(100_000)
                    && self.sent_key.is_some_and(|seq| !ack.contains(seq)))
        }) {
            return false;
        }
        // Feedback covering the last packet is actionable immediately.
        // An older request may have crossed the corrective picture.
        let fresh = self.sent_key.is_some_and(|seq| ack.contains(seq));
        self.admit(now, rtt, fresh)
    }
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    fn can_resume_scan(&self, now: u64, gap: u64, recovering: bool, report: Feedback) -> bool {
        !recovering
            && self.next_chunk.is_none()
            && report.nacks().is_empty()
            && self.burst_guard > 100_000
            && self.resumed_after != Some(gap)
            && self.last_complete.is_some_and(|sent| sent <= gap)
            && self.sent_key.is_some()
            && now.saturating_sub(gap) < 100_000
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    fn supersedes_repairs(&self, codec: crate::config::VideoCodec, short_wifi: bool) -> bool {
        // Keep the existing AV1 chain outside short Wi-Fi paths. A
        // continuation is never a new random access point.
        codec != crate::config::VideoCodec::Av1 || (short_wifi && self.next_chunk.is_none())
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    fn retry_after_burst(&mut self, now: u64, report: Feedback, recovering: bool) -> bool {
        // One explicit request after delivery advances beyond a completed IDR.
        // Never interrupt a partial response or amplify a continuing loss burst.
        if recovering
            || self.next_chunk.is_some()
            || !report.request_idr
            || !report.nacks().is_empty()
            || self.burst_guard <= 150_000
            || !self
                .last_complete
                .is_some_and(|sent| (150_000..self.burst_guard).contains(&now.saturating_sub(sent)))
            || self
                .wifi_retry_at
                .is_some_and(|last| now.saturating_sub(last) < 1_000_000)
            || !self
                .sent_key
                .zip(report.ack.newest)
                .is_some_and(|(key, newest)| crate::protocol::newer(newest, key))
        {
            return false;
        }
        self.wifi_retry_at = Some(now);
        log::info!(target:crate::diagnostics::TARGET,"video_recovery_action=wifi_progress previous_guard_us={}",self.burst_guard);
        self.admit(now, None, true)
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    fn on_report(
        &mut self,
        now: u64,
        report: Feedback,
        recovering: bool,
        controller: &Controller,
    ) -> bool {
        if !report.request_idr && self.scan_request.is_none() {
            return false;
        }
        let gap = controller.scan_interruption(now);
        if gap.is_none()
            && controller.wifi_progress(now)
            && self.retry_after_burst(now, report, recovering)
        {
            return true;
        }
        let resumed = controller.restored_delivery(now);
        let Some(gap) = gap else {
            self.scan_request = None;
            return report.request_idr
                && self.delivery_feedback(
                    now,
                    controller.rtt_us(),
                    recovering,
                    report.ack,
                    resumed,
                );
        };
        let Some(newest) = report.ack.newest else {
            return false;
        };
        let can_resume = self.can_resume_scan(now, gap, recovering, report);
        if !can_resume
            || self
                .scan_request
                .is_some_and(|(previous, _)| previous != gap)
        {
            self.scan_request = None;
        }
        if report.request_idr {
            // A reordered retry for a key sent before the outage must not
            // force another one while its replacement is travelling.
            if self
                .last_complete
                .is_some_and(|sent| sent > gap && now.saturating_sub(sent) < 100_000)
                && self.sent_key.is_some_and(|key| {
                    !report.ack.contains(key) && !crate::protocol::newer(newest, key)
                })
            {
                return false;
            }
            if self.delivery_feedback(now, controller.rtt_us(), recovering, report.ack, resumed) {
                return true;
            }
            if can_resume && self.scan_request.is_none() {
                self.scan_request = Some((gap, newest));
                log::info!(target:crate::diagnostics::TARGET,"wifi_recovery action=coalesced_request");
            }
            return false;
        }
        // Use the first ordinary, advancing ACK after distinct low-delay
        // originals confirm delivery. A NACK already has repair work to do.
        if resumed == Some(gap)
            && controller.fresh_delivery(now)
            && self
                .sent_key
                .is_some_and(|seq| crate::protocol::newer(newest, seq))
            && self
                .scan_request
                .is_some_and(|(_, prev)| crate::protocol::newer(newest, prev))
            && self.delivery_feedback(now, controller.rtt_us(), recovering, report.ack, resumed)
        {
            log::info!(target:crate::diagnostics::TARGET,"wifi_recovery action=ack_resume gap_age_us={}",now.saturating_sub(gap));
            return true;
        }
        false
    }

    // A replacement completed before the last outage can no longer be
    // assumed to be in flight once new originals have been acknowledged.
    // Consume this exception once, without changing ordinary IDR backoff.
    fn delivery_feedback(
        &mut self,
        now: u64,
        rtt: Option<u64>,
        recovering: bool,
        ack: Ack,
        resume: Option<u64>,
    ) -> bool {
        if !recovering
            && self.next_chunk.is_none()
            && self.resumed_after != resume
            && self.burst_guard > 100_000
            && self
                .last_complete
                .zip(resume)
                .is_some_and(|(sent, gap)| sent <= gap && now.saturating_sub(sent) >= 100_000)
            && self
                .sent_key
                .zip(ack.newest)
                .is_some_and(|(last, seen)| crate::protocol::newer(seen, last))
        {
            log::info!(target:crate::diagnostics::TARGET,"video_recovery_action=resume_key previous_guard_us={}",self.burst_guard);
            self.resumed_after = resume;
            return self.admit(now, rtt, true);
        }
        self.fixed_feedback(now, rtt, recovering, ack)
    }
    fn admit(&mut self, now: u64, rtt: Option<u64>, urgent: bool) -> bool {
        let gap = rtt.unwrap_or(0).saturating_add(100_000).min(250_000);
        if !urgent && self.last.is_some_and(|last| now.saturating_sub(last) < gap) {
            return false;
        }
        self.last = Some(now);
        self.scan_request = None;
        self.sent_key = None;
        true
    }
}
#[test]
fn repeated_wifi_recovery_has_a_bounded_acceleration_budget() {
    use crate::config::VideoCodec;
    let mut keys = KeyRequests::default();
    for codec in VideoCodec::ALL {
        assert!(keys.supersedes_repairs(codec, true));
        assert_eq!(
            keys.supersedes_repairs(codec, false),
            codec != VideoCodec::Av1
        );
    }
    keys.next_chunk = Some(1);
    assert!(!keys.supersedes_repairs(VideoCodec::Av1, true));
    keys.next_chunk = None;
    keys.completed(0, 0);
    let mut accelerated = 0;
    for i in 1..=18u32 {
        let sent = u64::from(i) * 500_000;
        keys.completed(sent, i * 2);
        let mut report = Feedback {
            request_idr: true,
            ..Default::default()
        };
        report.ack.observe(i * 2 + 1);
        accelerated += u32::from(keys.retry_after_burst(sent + 150_000, report, false));
        assert!(!keys.retry_after_burst(sent + 151_000, report, false));
    }
    assert_eq!(accelerated, 9);
}

#[test]
fn wifi_progress_requires_a_newer_ack_and_bounds_repeated_idrs() {
    let mut keys = KeyRequests::default();
    keys.completed(0, 1);
    keys.completed(100_000, u32::MAX);
    let mut report = Feedback {
        request_idr: true,
        ..Default::default()
    };
    report.ack.observe(u32::MAX);
    assert!(!keys.retry_after_burst(250_000, report, false));
    report.ack.observe(0);
    assert!(!keys.retry_after_burst(249_999, report, false));
    assert!(!keys.retry_after_burst(250_000, report, true));
    keys.next_chunk = Some(1);
    assert!(!keys.retry_after_burst(250_000, report, false));
    keys.next_chunk = None;
    assert!(!keys.retry_after_burst(
        250_000,
        Feedback {
            missing_count: 1,
            ..report
        },
        false
    ));
    assert!(!keys.retry_after_burst(
        250_000,
        Feedback {
            request_idr: false,
            ..report
        },
        false
    ));
    assert!(keys.retry_after_burst(250_000, report, false));
    keys.completed(270_000, 1);
    report.ack.observe(2);
    assert!(!keys.retry_after_burst(420_000, report, false));
}

#[test]
fn negotiated_scan_ack_can_replace_a_lost_key_without_overriding_an_inflight_key() {
    use crate::link::{Medium, Observation, Signal};
    for medium in [Medium::Wifi, Medium::Wired] {
        let mut controller = Controller::new(50_000_000, 0).unwrap();
        let mut keys = KeyRequests::default();
        let mut ack = Ack::default();
        let mut retry = ScanRetry::default();
        let mut admitted = false;
        // A delayed original straddles the pause. The following two fresh
        // originals return before normal IDR backoff has expired.
        for (seq, sent, received) in [
            (1, 0, 4_000),
            (2, 8_000, 124_000),
            (3, 125_000, 129_000),
            (4, 136_000, 140_000),
        ] {
            controller.sent(seq, 1000, sent).unwrap();
            ack.observe(seq);
            // The closing edge arrives after the stall and before the retry.
            let signal = (seq == 1 || seq == 3).then_some(Signal {
                medium,
                scan: medium == Medium::Wifi,
                ..Default::default()
            });
            if let Some(signal) = signal {
                retry.observe(received, signal);
            }
            if seq == 2 {
                keys.completed(1_000, 1);
                keys.completed(8_000, 2);
                retry.stall(received);
            }
            let request_idr = seq == 4 && retry.take(received, 85_000, received);
            let bytes = Feedback {
                ack,
                request_idr,
                ..Default::default()
            }
            .encode_with(signal)
            .unwrap();
            let (feedback, remote) = Feedback::decode_with(&bytes, true).unwrap();
            controller
                .feedback_on(
                    feedback,
                    received,
                    Some(seq),
                    Observation {
                        remote,
                        ..Default::default()
                    },
                )
                .unwrap();
            if seq == 4 {
                let resume = controller.restored_delivery(received);
                assert_eq!(resume, (medium == Medium::Wifi).then_some(124_000));
                assert!(!keys.delivery_feedback(received, controller.rtt_us(), true, ack, resume));
                admitted = feedback.request_idr
                    && keys.delivery_feedback(received, controller.rtt_us(), false, ack, resume);
                assert!(!keys.delivery_feedback(received, controller.rtt_us(), false, ack, resume));
            }
        }
        assert_eq!(admitted, medium == Medium::Wifi);
    }
}

#[test]
fn scan_coalesces_only_suppressed_requests_until_original_delivery_recovers() {
    use crate::link::{Medium, Observation, Signal};
    for medium in [Medium::Wifi, Medium::Wired] {
        let mut controller = Controller::new(50_000_000, 0).unwrap();
        let mut keys = KeyRequests::default();
        let mut ack = Ack::default();
        keys.completed(1_000, 1);
        keys.completed(8_000, 2);
        for (seq, sent, received) in [
            (1, 0, 4_000),
            (2, 8_000, 124_000),
            (3, 125_000, 129_000),
            (4, 136_000, 140_000),
        ] {
            controller.sent(seq, 1000, sent).unwrap();
            ack.observe(seq);
            let report = Feedback {
                ack,
                request_idr: seq == 2,
                ..Default::default()
            };
            let remote = (seq == 1).then_some(Signal {
                medium,
                scan: medium == Medium::Wifi,
                ..Default::default()
            });
            controller
                .feedback_on(
                    report,
                    received,
                    Some(seq),
                    Observation {
                        remote,
                        ..Default::default()
                    },
                )
                .unwrap();
            if seq == 4 && medium == Medium::Wifi {
                assert_eq!(keys.scan_request, Some((124_000, 2)));
                assert!(!keys.on_report(received + 1, report, false, &controller));
                let mut busy = KeyRequests {
                    scan_request: keys.scan_request,
                    ..Default::default()
                };
                assert!(!busy.on_report(received, report, true, &controller));
                assert!(busy.scan_request.is_none());
            }
            assert_eq!(
                keys.on_report(received, report, false, &controller),
                seq == 4 && medium == Medium::Wifi
            );
            assert_eq!(
                keys.scan_request.is_some(),
                medium == Medium::Wifi && (2..4).contains(&seq)
            );
        }
        assert!(!keys.on_report(
            140_001,
            Feedback {
                ack,
                ..Default::default()
            },
            false,
            &controller
        ));
        if medium == Medium::Wifi {
            // A crossed request cannot trigger a second replacement. A
            // genuine rejection covering the current key stays actionable.
            let mut first = KeyRequests::default();
            first.completed(140_001, 5);
            let request = Feedback {
                ack,
                request_idr: true,
                ..Default::default()
            };
            assert!(!first.on_report(169_000, request, false, &controller));
            ack.observe(5);
            assert!(first.on_report(170_000, Feedback { ack, ..request }, false, &controller));
        }
    }
}

#[test]
fn restored_link_only_relaxes_backoff_for_an_old_complete_key_once() {
    let mut keys = KeyRequests::default();
    let mut ack = Ack::default();
    keys.completed(100_000, 42);
    keys.completed(200_000, u32::MAX);
    let resume = Some(270_000);
    ack.observe(u32::MAX);
    assert!(!keys.delivery_feedback(310_000, Some(5000), false, ack, resume));
    ack.observe(1);
    assert!(!keys.delivery_feedback(310_000, Some(5000), true, ack, resume));
    assert!(!keys.delivery_feedback(310_000, Some(5000), false, ack, None));
    keys.next_chunk = Some(1);
    assert!(!keys.delivery_feedback(310_000, Some(5000), false, ack, resume));
    keys.next_chunk = None;
    assert!(keys.delivery_feedback(310_000, Some(5000), false, ack, resume));
    assert_eq!(keys.resumed_after, resume);
    assert!(!keys.delivery_feedback(310_001, Some(5000), false, ack, resume));
    keys.completed(312_000, 2);
    ack.observe(3);
    assert!(!keys.delivery_feedback(440_000, Some(5000), false, ack, resume));
}

#[test]
fn repeated_completed_responses_back_off_but_silence_resets_the_guard() {
    let mut keys = KeyRequests::default();
    let mut now = 1;
    keys.completed(now, 0);
    for (i, gap) in [200_000, 300_000, 400_000, 450_000, 450_000]
        .into_iter()
        .enumerate()
    {
        now += 10_000;
        keys.completed(now, i as u32 + 1);
        assert!(!keys.admit_video(now + gap - 1, None, false));
        now += gap;
        assert!(keys.admit_video(now, None, false));
    }
    keys.completed(now + 800_000, 99);
    assert!(keys.admit_video(now + 800_001, None, false));
}

#[test]
fn completed_idrs_coalesce_bursts_without_suppressing_later_recovery() {
    let mut keys = KeyRequests::default();
    let mut ack = crate::recovery::Ack::default();
    let rtt = Some(50_000);
    keys.completed(500_000, u32::MAX);
    ack.observe(u32::MAX - 1);
    assert!(!keys.fixed_feedback(510_000, rtt, false, ack));
    let mut untagged = KeyRequests::default();
    untagged.completed(500_000, 30);
    assert!(untagged.admit_video(510_000, rtt, false));
    untagged.completed(520_000, 31);
    assert!(!untagged.admit_video(680_000, rtt, false));
    ack.observe(u32::MAX);
    assert!(keys.fixed_feedback(515_000, rtt, false, ack));
    keys.completed(610_000, 0);
    ack.observe(0);
    assert!(!keys.fixed_feedback(720_000, rtt, false, ack));
    assert!(keys.fixed_feedback(810_000, rtt, false, ack));
    keys.completed(1_500_000, 1);
    ack.observe(1);
    assert!(keys.fixed_feedback(1_510_000, rtt, false, ack));
}

#[test]
fn hevc_subframe_idr_completes_only_after_the_final_slice() {
    let mut keys = KeyRequests::default();
    let data = [0, 0, 1, 38, 1, 128, 0, 0, 1, 38, 1, 64];
    let (first, last) = crate::subframe::split_completed(&data, 6, true).unwrap();
    let last = last.unwrap();
    let mut ack = crate::recovery::Ack::default();
    ack.observe(u32::MAX);
    assert_eq!(keys.sent_video(&first, true, u32::MAX, 10).unwrap(), None);
    assert_eq!((keys.last_complete, keys.sent_key), (None, None));
    assert!(!keys.fixed_feedback(11, Some(5000), false, ack));
    assert_eq!(keys.sent_video(&last, false, 0, 20).unwrap(), Some(1));
    assert_eq!((keys.last_complete, keys.sent_key), (Some(20), Some(0)));
    assert!(!keys.fixed_feedback(21, Some(5000), false, ack));
    ack.observe(0);
    assert!(keys.fixed_feedback(22, Some(5000), false, ack));
    assert_eq!(keys.sent_video(&data, true, 1, 30).unwrap(), Some(0));
    assert_eq!(keys.sent_key, Some(1));
    assert_eq!(keys.sent_video(&data, false, 2, 40).unwrap(), None);
    assert_eq!(keys.last_complete, Some(30));
    let mut missing = KeyRequests::default();
    assert_eq!(missing.sent_video(&first, true, 0, 40).unwrap(), None);
    assert!(!missing.admit_video(100_039, None, false));
    assert!(missing.admit_video(100_040, None, false));
    assert!(missing.last_complete.is_none());
    missing.abandon(&mut Default::default(), &mut Default::default());
    assert!(missing.next_chunk.is_none());
    assert_eq!(missing.partial_at, 0);
    assert_eq!(missing.sent_video(&last, false, 1, 100_041).unwrap(), None);
}

#[test]
fn missing_h264_chunk_never_retires_the_reference_chain() {
    let mut keys = KeyRequests::default();
    for index in [0, 2, 1] {
        let bytes = crate::subframe::pack(&[1], index, index != 0, index == 0).unwrap();
        assert_eq!(keys.sent_video(&bytes, index == 0, 1, 100).unwrap(), None);
    }
    assert!(keys.sent_key.is_none());
    assert!(keys.admit_video(101, None, false));
}

#[test]
fn av1_request_tracks_complete_response_not_first_tile() {
    let mut requests = KeyRequests::default();
    let mut ack = crate::recovery::Ack::default();
    assert!(requests.request(0, ack, Some(120_000), false, false));
    let _ = requests.sent_unit(Some((0, false, true)), true, u32::MAX);
    ack.observe(u32::MAX);
    assert!(!requests.request(10, ack, Some(120_000), false, false));
    let _ = requests.sent_unit(Some((1, true, false)), false, 0);
    assert!(!requests.request(11, ack, Some(120_000), false, false));
    ack.observe(0);
    assert!(requests.request(12, ack, Some(120_000), false, false));
    assert!(!requests.request(13, ack, Some(120_000), false, false));
    let _ = requests.sent_unit(None, false, 1);
    ack.observe(1);
    assert!(!requests.request(14, ack, Some(120_000), false, false));
    let _ = requests.sent_unit(None, true, 2);
    ack.observe(2);
    assert!(requests.request(15, ack, Some(120_000), false, false));
    let _ = requests.sent_unit(Some((0, false, true)), true, 3);
    let _ = requests.sent_unit(Some((2, true, false)), false, 4);
    ack.observe(4);
    assert!(!requests.request(16, ack, Some(120_000), false, false));
    assert!(!requests.request(100_015, ack, Some(120_000), false, false));
    assert!(requests.request(220_015, ack, Some(120_000), false, false));
    assert!(requests.request(220_016, ack, Some(120_000), false, true));
}
#[test]
fn repeated_key_requests_do_not_restart_recovery() {
    let mut requests = KeyRequests::default();
    assert!(requests.admit(0, Some(15_000), false));
    assert!(!requests.admit(100_000, Some(15_000), false));
    assert!(requests.admit(115_000, Some(15_000), false));
    assert!(requests.admit(116_000, None, true));
    assert!(!requests.admit(116_001, None, false));
    assert!(requests.admit(366_000, Some(u64::MAX), false));
}
#[test]
fn av1_backoff_starts_on_last_tile_and_preserves_full_frame_escape() {
    let mut keys = KeyRequests::default();
    let mut ack = crate::recovery::Ack::default();
    for (n, now) in [(0, 1), (3, 50_000)] {
        for tile in 0..3 {
            let seq = n + u32::from(tile);
            let bytes = crate::subframe::pack(&[1], tile, tile == 2, tile == 0).unwrap();
            let last = keys
                .sent_video(&bytes, tile == 0, seq, now + u64::from(tile))
                .unwrap();
            ack.observe(seq);
            if tile < 2 {
                assert_eq!(last, None);
                assert!(!keys.request(now + 10, ack, Some(5000), false, false));
            } else {
                assert_eq!(last, Some(2));
            }
        }
    }
    assert_eq!(keys.last_complete, Some(50_002));
    assert!(!keys.request(250_001, ack, Some(5000), false, false));
    assert!(keys.request(250_002, ack, Some(5000), false, false));
    assert!(!keys.request(250_003, ack, None, true, false));
    assert!(keys.request(250_004, ack, None, true, true));
}

// Keep metadata only. Never hold a tile waiting for the end of its picture.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
struct PictureBurst {
    next: Option<u8>,
    key: bool,
    start: u64,
    parts: usize,
    wire_us: u64,
    shaped: bool,
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
impl PictureBurst {
    fn begin(&mut self, now: u64, chunk: Option<(u8, bool, bool)>, key: bool) {
        let (index, last, key) = chunk.unwrap_or((0, true, key));
        if index == 0 || self.next != Some(index) {
            *self = Self {
                start: now,
                key,
                ..Default::default()
            };
        }
        self.next = if last { None } else { index.checked_add(1) };
    }
    // Only the closing unit updates the picture-wide timing sample.
    fn finish_sample(&self, queued: u64, done: u64) -> Option<(u64, u64)> {
        self.next
            .is_none()
            .then(|| (done.saturating_sub(self.start), done.saturating_sub(queued)))
    }
    fn charge(&mut self, parts: usize, wire_us: u64) {
        self.parts = self.parts.saturating_add(parts);
        self.wire_us = self.wire_us.saturating_add(wire_us);
    }
    fn gate(
        &mut self,
        parts: usize,
        threshold: Option<usize>,
        budget: u8,
        serialized: u64,
    ) -> BurstGate {
        if self.key || self.shaped || serialized > 0 {
            return BurstGate::default();
        }
        let mut gate = BurstGate::plan(self.start, self.parts, threshold, self.wire_us, budget);
        if gate.release != 0 {
            self.shaped = true;
            // Parts are numbered locally in each transport unit. Never
            // schedule a second delay for a continuation of this picture.
            gate.halfway = gate
                .halfway
                .saturating_sub(u16::try_from(self.parts - parts).unwrap_or(u16::MAX));
        }
        gate
    }
}
#[test]
fn tile_gate_charges_wire_once_without_waiting_for_a_future_tile() {
    let mut p = PictureBurst::default();
    p.begin(100, Some((0, false, false)), false);
    assert_eq!(p.finish_sample(100, 300), None);
    p.charge(20, 1700);
    assert_eq!(p.gate(20, Some(32), 2, 0).release, 0);
    p.begin(500, Some((1, false, false)), false);
    p.charge(16, 1500);
    assert_eq!(p.gate(16, Some(32), 2, 10).release, 0);
    let mut gate = p.gate(16, Some(32), 2, 0);
    assert_eq!(gate.wait_until(0, 500, 5000), Some(1700));
    assert_eq!(gate.wait_until(0, 1700, 5000), None);
    p.begin(1750, Some((2, true, false)), false);
    assert_eq!(p.finish_sample(1750, 1900), Some((1800, 150)));
    p.charge(50, 3000);
    assert_eq!(p.gate(50, Some(32), 2, 0).release, 0);
    assert_eq!((p.parts, p.wire_us, p.next), (86, 6200, None));
    p.begin(2000, Some((0, false, true)), true);
    p.charge(10, 700);
    p.begin(2500, Some((1, true, false)), false);
    p.charge(40, 4000);
    assert!(p.key);
    assert_eq!(p.gate(40, Some(32), 2, 0).release, 0);
    p.begin(3100, Some((3, true, false)), false);
    assert!(!p.key);
    assert_eq!(p.parts, 0);
    p.begin(4000, None, false);
    assert_eq!(p.finish_sample(4000, 4200), Some((200, 200)));
    p.charge(42, 3000);
    assert_eq!(p.gate(42, Some(32), 2, 0).halfway, 21);
}

// Pictures have variable size even after a target change.
// Use only compressed byte accounting and recent receiver feedback.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
struct CapturePressure {
    streak: u8,
    peak: u32,
    hints: u32,
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
impl CapturePressure {
    fn spacing(&mut self, wire_us: u64, fps: u32, clustered: bool) -> u32 {
        let period = 1_000_000 / u64::from(fps);
        if !clustered || wire_us <= period {
            self.streak = 0;
            return 0;
        }
        self.streak = self.streak.saturating_add(1);
        if self.streak < 3 {
            return 0;
        }
        let extra = (wire_us - period).min(period / 2).min(8_000) as u32;
        self.peak = self.peak.max(extra);
        self.hints = self.hints.saturating_add(1);
        extra
    }
}
#[test]
fn sender_pressure_ignores_isolated_spikes_and_clears_on_recovery() {
    let mut p = CapturePressure::default();
    for _ in 0..4 {
        assert_eq!(p.spacing(50_000, 60, false), 0);
    }
    assert_eq!(p.spacing(60_000, 60, true), 0);
    assert_eq!(p.spacing(12_000, 60, true), 0);
    for _ in 0..2 {
        assert_eq!(p.spacing(20_000, 60, true), 0);
    }
    assert_eq!(p.spacing(20_000, 60, true), 3334);
    assert_eq!(p.spacing(60_000, 60, true), 8000);
    assert_eq!(p.spacing(60_000, 120, true), 4166);
    assert_eq!(p.spacing(60_000, 60, false), 0);
    assert_eq!((p.streak, p.peak, p.hints), (0, 8000, 3));
}

// An optional burst split is counterproductive when its wake runs much
// later than the entire split interval. Keep mandatory wire pacing intact.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
struct GateTiming {
    early_resume: u64,
    early_lead: u64,
    early_backoff: u64,
    early_wakes: u64,
    early_misses: u64,
    resume: u64,
    peak: u64,
}

#[cfg(any(all(windows, feature = "host-capture"), test))]
impl GateTiming {
    // Compensate only the optional first release. Never move the final
    // release, spin, or schedule a second timer to make up for a late wake.
    fn tune_early(&self, gate: &mut BurstGate) {
        if let Some((_, due)) = &mut gate.early {
            *due = due.saturating_sub(self.early_lead);
        }
    }

    fn next_release(
        &mut self,
        gate: &mut BurstGate,
        part: u16,
        now: u64,
        expires: u64,
    ) -> Option<u64> {
        // Measure the actual wake before advancing past either split.
        self.observe(gate, now);
        gate.wait_until(part, now, expires)
    }

    fn observe(&mut self, gate: &BurstGate, now: u64) {
        let (due, waited) = match gate.early {
            Some((_, at)) => (at, gate.early_waited),
            None => (gate.release, gate.waited),
        };
        if waited && due != 0 && now >= due {
            let late = now - due;
            self.peak = self.peak.max(late);
            if gate.early.is_some() {
                self.early_wakes += 1;
                self.early_lead = (self.early_lead + late.min(1000)) / 2;
                self.early_lead = self.early_lead.min(500);
                // Waking at or beyond the second batch collapses both
                // releases. Avoid paying for a useless wake on each picture.
                if now >= gate.release {
                    self.early_misses += 1;
                    self.early_backoff = (self.early_backoff * 2).clamp(100_000, 800_000);
                    self.early_resume = now.saturating_add(self.early_backoff);
                } else {
                    self.early_backoff = 0;
                }
            }
            // An optional split saves at most 2 ms. Back off proportionally
            // when the scheduler misses even that entire interval.
            if late >= 2_000 {
                self.resume = self.resume.max(now.saturating_add(if late >= 4000 {
                    250_000
                } else {
                    100_000
                }));
            }
        }
    }

    fn threshold(&self, now: u64, limit: Option<usize>) -> Option<usize> {
        limit.filter(|_| now >= self.resume)
    }
}

#[test]
fn early_split_compensates_timer_overshoot_without_extending_the_picture() {
    let mut timing = GateTiming::default();
    for (i, backoff) in [100_000, 200_000, 400_000, 800_000, 800_000, 0, 100_000]
        .into_iter()
        .enumerate()
    {
        let start = timing.early_resume;
        let mut p = PictureBurst {
            start,
            parts: 96,
            wire_us: 12_000,
            ..Default::default()
        };
        let mut gate = p.gate(96, Some(32), 3, 0);
        gate.subdivide(&p, 96, Some(2000));
        timing.tune_early(&mut gate);
        let lead = match i {
            0 => 0,
            6 => 250,
            _ => 500,
        };
        let due = start + 1000 - lead;
        assert_eq!(
            timing.next_release(&mut gate, 16, start + 200, start + 30_000),
            Some(due)
        );
        let wake = if backoff == 0 { due } else { start + 2000 };
        assert_eq!(
            timing.next_release(&mut gate, 16, wake, start + 30_000),
            None
        );
        assert_eq!(gate.release, start + 2000);
        assert_eq!(timing.early_backoff, backoff);
        if backoff > 0 {
            assert_eq!(timing.early_resume, wake + backoff);
        }
    }
    assert_eq!((timing.early_wakes, timing.early_misses), (7, 6));
    let mut ordinary = BurstGate::plan(0, 40, Some(32), 4000, 3);
    timing.tune_early(&mut ordinary);
    assert_eq!(ordinary.wait_until(20, 200, 30_000), Some(2000));
}

#[test]
fn optional_split_cools_down_only_after_a_late_gate() {
    let mut timing = GateTiming::default();
    let mut gate = BurstGate::plan(0, 40, Some(32), 4000, 3);
    timing.observe(&gate, 9000);
    assert_eq!(timing.peak, 0);
    assert_eq!(gate.wait_until(20, 100, 30_000), Some(2000));
    timing.observe(&gate, 1000);
    timing.observe(&gate, 2100);
    assert_eq!(timing.peak, 100);
    assert_eq!(timing.threshold(2100, Some(32)), Some(32));
    timing.observe(&gate, 4000);
    assert_eq!(timing.threshold(103999, Some(32)), None);
    assert_eq!(timing.threshold(104000, Some(32)), Some(32));
    timing.observe(&gate, 6000);
    assert_eq!(timing.peak, 4000);
    let next = BurstGate {
        waited: true,
        release: 10_000,
        ..Default::default()
    };
    timing.observe(&next, 12_000);
    assert_eq!(timing.threshold(255_999, Some(32)), None);
    assert_eq!(timing.threshold(256_000, Some(40)), Some(40));
    assert_eq!(timing.threshold(256_000, None), None);
}

// Bounded release points for large, fully funded P pictures after a
// cluster of holes. Never debit the shared audio/repair bucket in advance.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
struct BurstGate {
    // Optional earlier split. Both times are absolute, so a delayed wake
    // consumes the original interval instead of starting another timer.
    early: Option<(u16, u64)>,
    early_waited: bool,
    waited: bool,
    halfway: u16,
    release: u64,
}

#[cfg(any(all(windows, feature = "host-capture"), test))]
impl BurstGate {
    fn plan(now: u64, parts: usize, threshold: Option<usize>, wire_us: u64, budget: u8) -> Self {
        if budget < 2 || threshold.is_none_or(|limit| parts < limit) || wire_us < 2000 {
            return Self::default();
        }
        Self {
            early: None,
            early_waited: false,
            waited: false,
            halfway: parts.div_ceil(2) as u16,
            release: now.saturating_add((wire_us / 2).min(2000)),
        }
    }

    // Only subdivide an already admitted split in the first transport
    // unit. Wire time includes parity and headers. Never wait for more tiles.
    fn subdivide(&mut self, picture: &PictureBurst, parts: usize, credit: Option<u64>) {
        let Some(credit) = credit else { return };
        if self.release == 0 || picture.parts != parts || picture.wire_us < credit * 3 {
            return;
        }
        let first = (parts as u64 * credit).div_ceil(picture.wire_us).max(1);
        if first < u64::from(self.halfway) {
            // Balance the tail too, otherwise the last batch is still half
            // the entire unit even on the most sensitive route.
            self.halfway = (first + (parts as u64 - first).div_ceil(2)) as u16;
            self.early = Some((first as u16, picture.start.saturating_add(1000)));
        }
    }

    fn wait_until(&mut self, part: u16, now: u64, expires: u64) -> Option<u64> {
        if let Some((first, at)) = self.early {
            if part < first {
                return None;
            }
            if now < at && self.release < expires {
                self.early_waited = true;
                return Some(at);
            }
            self.early = None;
        }
        if self.release == 0 || part < self.halfway {
            return None;
        }
        if now < self.release && self.release < expires {
            self.waited = true;
            return Some(self.release);
        }
        self.release = 0;
        None
    }
}

#[test]
fn weak_link_replay_limits_initial_burst_and_leaves_clean_path_untouched() {
    // At 60 Mbps, 90 x 1000 bytes represents 12 ms of wire demand.
    for (limit, credit, expected) in [
        (None, None, [90, 0, 0]),
        (Some(32), None, [45, 0, 45]),
        (Some(32), Some(2000), [15, 38, 37]),
        (Some(32), Some(4000), [30, 30, 30]),
    ] {
        let mut p = PictureBurst {
            parts: 90,
            wire_us: 12_000,
            ..Default::default()
        };
        let mut gate = p.gate(90, limit, 3, 0);
        gate.subdivide(&p, 90, credit);
        let mut buckets = [0; 3];
        let mut now = 0;
        for part in 0..90 {
            if let Some(at) = gate.wait_until(part, now, 30_000) {
                now = at;
                assert_eq!(gate.wait_until(part, now, 30_000), None);
            }
            buckets[(now / 1000) as usize] += 1;
        }
        assert_eq!(buckets, expected);
    }
}

#[test]
fn early_split_oversleep_is_recorded_before_advancing_and_causes_cooldown() {
    let mut p = PictureBurst {
        parts: 90,
        wire_us: 12_000,
        ..Default::default()
    };
    let mut gate = p.gate(90, Some(32), 3, 0);
    gate.subdivide(&p, 90, Some(2000));
    let mut timing = GateTiming::default();
    assert_eq!(timing.next_release(&mut gate, 15, 200, 30_000), Some(1000));
    assert_eq!(timing.next_release(&mut gate, 15, 600, 30_000), Some(1000));
    assert_eq!(timing.peak, 0);
    assert_eq!(timing.next_release(&mut gate, 15, 3500, 30_000), None);
    assert_eq!(timing.peak, 2500);
    assert!(gate.early.is_none());
    assert_eq!(timing.next_release(&mut gate, 53, 4500, 30_000), None);
    assert_eq!(timing.peak, 2500);
    assert_eq!(timing.threshold(103_499, Some(32)), None);
    assert_eq!(timing.threshold(103_500, Some(32)), Some(32));
}

#[test]
fn missed_early_release_preserves_the_original_gate() {
    for (wake, missed) in [(1100, false), (1999, false), (2000, true), (2200, true)] {
        let mut p = PictureBurst {
            parts: 90,
            wire_us: 12_000,
            ..Default::default()
        };
        let mut gate = p.gate(90, Some(32), 3, 0);
        gate.subdivide(&p, 90, Some(2000));
        let mut timing = GateTiming::default();
        assert_eq!(timing.next_release(&mut gate, 15, 500, 30_000), Some(1000));
        assert_eq!(timing.next_release(&mut gate, 15, wake, 30_000), None);
        assert_eq!(
            timing.next_release(&mut gate, 53, wake, 30_000),
            (!missed).then_some(2000)
        );
        assert_eq!(timing.early_wakes, 1);
        assert_eq!(timing.early_misses, u64::from(missed));
        assert_eq!(timing.early_resume, if missed { wake + 100_000 } else { 0 });
        assert_eq!(timing.threshold(wake, Some(32)), Some(32));
    }
}

#[test]
fn weak_link_splits_share_the_same_absolute_deadline() {
    let mut picture = PictureBurst::default();
    picture.begin(100, None, false);
    picture.charge(96, 12_000);
    let mut gate = picture.gate(96, Some(32), 3, 0);
    gate.subdivide(&picture, 96, Some(2000));
    assert_eq!(gate.wait_until(15, 100, 30_000), None);
    assert_eq!(gate.wait_until(16, 300, 30_000), Some(1100));
    assert_eq!(gate.wait_until(16, 700, 30_000), Some(1100));
    assert_eq!(gate.wait_until(16, 1100, 30_000), None);
    assert_eq!(gate.wait_until(56, 1200, 30_000), Some(2100));
    assert_eq!(gate.wait_until(56, 2100, 30_000), None);
    assert_eq!(gate.wait_until(95, 2200, 30_000), None);
    for expiry in [1000, 30_000] {
        let mut gate = BurstGate::plan(100, 96, Some(32), 12_000, 3);
        gate.subdivide(&picture, 96, Some(2000));
        let now = if expiry == 1000 { 200 } else { 5000 };
        assert_eq!(gate.wait_until(16, now, expiry), None);
        assert_eq!(gate.wait_until(56, now, expiry), None);
    }
}

#[test]
fn weak_link_cannot_add_a_gate_or_defer_continuations() {
    for (parts, wire, credit, limit, key, debt) in [
        (96, 12_000, None, Some(32), false, 0),
        (96, 12_000, Some(2000), None, false, 0),
        (96, 12_000, Some(2000), Some(32), true, 0),
        (96, 12_000, Some(2000), Some(32), false, 100),
        (48, 12_000, Some(2000), Some(32), false, 0),
        (96, 5_000, Some(2000), Some(32), false, 0),
    ] {
        let mut p = PictureBurst {
            parts: 96,
            wire_us: wire,
            key,
            ..Default::default()
        };
        let mut gate = p.gate(parts, limit, 3, debt);
        let before = (gate.halfway, gate.release);
        gate.subdivide(&p, parts, credit);
        assert_eq!(gate.early, None);
        assert_eq!((gate.halfway, gate.release), before);
    }
}

#[test]
fn burst_gate_respects_deadlines_and_time_already_spent_sending() {
    for (parts, limit, cost, ttl) in [
        (40, None, 3000, 3),
        (31, Some(32), 3000, 3),
        (40, Some(32), 1999, 3),
        (40, Some(32), 3000, 1),
    ] {
        assert_eq!(
            BurstGate::plan(10, parts, limit, cost, ttl).wait_until(30, 11, 20_000),
            None
        );
    }
    let mut gate = BurstGate::plan(100, 41, Some(32), 3000, 2);
    assert_eq!(gate.wait_until(20, 200, 20_000), None);
    assert!(!gate.waited);
    assert_eq!(gate.wait_until(21, 500, 20_000), Some(1600));
    assert!(gate.waited);
    // Feedback or a retry can wake the sender early.
    assert_eq!(gate.wait_until(21, 900, 20_000), Some(1600));
    assert_eq!(gate.wait_until(21, 1600, 20_000), None);
    assert_eq!(gate.wait_until(22, 1601, 20_000), None);
    let mut short = BurstGate::plan(0, 40, Some(32), 4000, 2);
    assert_eq!(short.wait_until(20, 200, 1500), None);
    assert!(!short.waited);
    let mut large = BurstGate::plan(0, 120, Some(48), 11000, 4);
    assert_eq!(large.wait_until(60, 10, 20_000), Some(2000));
    assert_eq!(large.wait_until(60, 2400, 20_000), None);
}

/// Recheck the monotonic deadline on every media wake, even when a busy
/// socket wakes the task before the timer driver processes its expired slot.
async fn media_wake(deadline: Instant) -> Instant {
    media_wake_with(deadline, Instant::now).await
}
async fn media_wake_with(deadline: Instant, clock: impl Fn() -> Instant) -> Instant {
    use std::future::{poll_fn, Future};
    let now = clock();
    if now >= deadline {
        return now;
    }
    let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
    tokio::pin!(sleep);
    poll_fn(|cx| {
        let now = clock();
        if now >= deadline {
            std::task::Poll::Ready(now)
        } else {
            sleep.as_mut().poll(cx).map(|_| clock())
        }
    })
    .await
}

#[cfg(test)]
async fn send_worker(
    connection: &DTLSConn,
    video: Video,
    datagram: u16,
    worker: Worker,
) -> Result<()> {
    send_monitored(
        connection,
        video,
        datagram,
        worker,
        Default::default(),
        None,
    )
    .await
}

#[cfg(any(all(windows, feature = "host-capture"), test))]
async fn send_monitored(
    connection: &DTLSConn,
    mut video: Video,
    datagram: u16,
    mut worker: Worker,
    mut link: crate::link::monitor::Monitor,
    mut route_cap: Option<crate::tailcat::path::Policy>,
) -> Result<()> {
    #[cfg(windows)]
    let _timer = MediaTimer::start();
    use crate::diagnostics::MediaStage;
    use crate::repair::{Kind, Outbox, Repair, Request, Sending};
    use anyhow::Context as _;
    ensure!(
        (576..=1100).contains(&datagram),
        "invalid negotiated datagram limit"
    );
    let start = Instant::now();
    let mut sequence = 0u32;
    let mut frame = 0u32;
    let mut packet = Vec::with_capacity(1100);
    let mut extra = Vec::with_capacity(1100);
    let mut controller = Controller::new(video.bitrate, 0)?;
    if video.evohevc {
        controller.start_fixed_qp(0);
    }
    worker.set_rate(controller.bitrate());
    let mut pacer = Pacer::new(controller.wire_budget())?;
    let mut repair = Repair::default();
    repair.frame_period_us = 1_000_000 / u64::from(video.fps.max(1));
    let mut outbox = Outbox::default();
    let mut services = crate::services::Host::default();
    #[cfg(windows)]
    let _load_guard = crate::load_windows::start(&services.load);
    let authorized = worker.permissions.input;
    let mut spectator = worker.spectator.take();
    if let Some(policy) = &mut spectator {
        worker.permissions.input = authorized && !*policy.borrow_and_update();
    }
    let (mut clip_tx, clip_rx) = crate::clipboard::queue();
    let clipboard =
        crate::clipboard::run(connection, None, clip_rx, true, worker.permissions.input);
    tokio::pin!(clipboard);
    let (audio_tx, mut audio_rx) = tokio::sync::mpsc::channel::<crate::audio::Packet>(2);
    let mut audio_seq = 0u32;
    let mut audio_frame = 0u32;
    let mut pending: Option<Sending> = None;
    let mut wake = Instant::now();
    let mut need_idr = false;
    let mut key_requests = KeyRequests::default();
    let mut generation = None;
    let mut starts = Av1Starts::default();
    let mut first_encoded = true;
    let mut encoder_window = (0u64, 0u64, 0u64, 0u64);
    // Requests can coalesce in the worker. They are not emitted picture counts.
    let (mut feedback_requests, mut budget_requests, mut capture_requests, mut send_requests) =
        (0u64, 0u64, 0u64, 0u64);
    log::info!(target:crate::diagnostics::TARGET,"encoder_start codec={:?} hdr={} ten_bit={} full_chroma={} width={} height={} fps={} cap_bps={} datagram={datagram}",video.codec,video.hdr,video.is_10bit(),video.full_chroma,video.width,video.height,video.fps,video.bitrate);
    let mut first_sent = true;
    let mut expiry_log_at = 0u64;
    let mut trimmed_bursts = 0u64;
    let mut picture = PictureBurst::default();
    let mut gate = BurstGate::default();
    let mut gate_timing = GateTiming::default();
    let mut gated_pictures = 0u64;
    let mut early_splits = 0u64;
    let mut peak_wire_us = 0u64;
    let mut peak_send_us = 0u64;
    let mut tail_peak: Option<(u64, u64, u32)> = None;
    let mut send_wake_peak_us = 0u64;
    let mut pressure = CapturePressure::default();
    let mut fec_saved_rows = 0u64;
    let mut handoff_peak_us = None;
    let mut source_peak_us = None;
    let mut feedback = [0u8; 1100];
    let capture_meters = worker.meters.clone();
    let payload_limit = usize::from(datagram) - crate::protocol::HEADER - crate::repair::OVERHEAD;
    loop {
        let now = start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        #[cfg(all(feature = "host-capture", feature = "devices"))]
        if pending.is_none() && worker.continuation.is_none() && worker.permissions.display {
            let mode = worker.meters.requested_group.load(Ordering::Acquire);
            resize_group(&mut worker, mode, video, controller.bitrate());
        }
        if let Some(policy) = &route_cap {
            let cap = policy.cap();
            if cap != video.bitrate {
                video.bitrate = cap;
                controller.set_cap(cap)?;
                worker.set_rate(controller.bitrate());
                pacer.set_bitrate(controller.wire_budget())?;
                log::info!(target:crate::diagnostics::TARGET,"tailcat_video_cap_bps={cap}");
            }
        }
        let old = controller.bitrate();
        controller.tick(now);
        if old != controller.bitrate() {
            worker.set_rate(controller.bitrate());
            pacer.set_bitrate(controller.wire_budget())?;
        }
        let tick = controller.next_tick_us();
        tokio::select! {
            _=&mut clipboard=>unreachable!(),
            restricted = crate::services::spectator_change(&mut spectator) => {
                let allowed = authorized && !restricted;
                if worker.permissions.input != allowed {
                    services.set_permission(&mut worker, allowed);
                    // Cancel the old clipboard lease and discard fragments on either transition.
                    let (tx, rx) = crate::clipboard::queue();
                    clip_tx = tx;
                    clipboard.set(crate::clipboard::run(connection, None, rx, true, allowed));
                    if let Some((seq,report))=services.report(start.elapsed().as_micros() as u64,&worker,&controller,&repair){
                        crate::services::send_status(connection,seq,&report).await.context(MediaStage("status_send"))?;
                    }
                }
            }
            _=capture_meters.cursor_changed.notified()=>{
                if let Some((seq,report))=services.report(start.elapsed().as_micros() as u64,&worker,&controller,&repair){crate::services::send_status(connection,seq,&report).await.context(MediaStage("status_send"))?;}
            }
            Some(audio)=audio_rx.recv()=>{
                let rate=crate::services::audio_wire_rate(&audio,datagram)?;
                controller.audio_rate(rate,start.elapsed().as_micros() as u64);
                worker.set_rate(controller.bitrate());
                crate::services::send_audio(connection,&audio,datagram,audio_frame,&mut audio_seq,&mut pacer,start).await.context(MediaStage("audio_send"))?;
                audio_frame=audio_frame.wrapping_add(1);
            }
            next=worker.receive(),if pending.is_none()=>{
                let encoded=match next.ok_or_else(||anyhow!("capture worker stopped")).context(MediaStage("capture_channel"))? {
                    Ok(frame)=>frame,
                    Err(error)=>{
                        if let Some(issue)=error.downcast_ref::<crate::config::EncoderIssue>().copied().or_else(||first_encoded.then(||crate::config::EncoderIssue::startup(video,false))){
                            log::warn!(target:crate::diagnostics::TARGET,"host_encoder_issue={issue:?}");
                            let _=crate::services::send_encoder_issue(connection,issue).await;
                        }
                        return Err(error);
                    }
                };
                if let Some(mut configuration)=encoded.configuration.filter(|_| encoded.output_index == 0) {
                    if let Some(policy)=&route_cap {configuration.video.bitrate=policy.cap();}
                    if configuration.video.bitrate!=video.bitrate{controller.set_cap(configuration.video.bitrate)?;worker.set_rate(controller.bitrate());pacer.set_bitrate(controller.wire_budget())?;}
                    video=configuration.video;
                    repair.frame_period_us = 1_000_000 / u64::from(video.fps.max(1));
                }
                let changed=generation!=Some(encoded.generation);
                if changed{picture=PictureBurst::default();pressure.streak=0;worker.meters.take_spacing();repair.clear();outbox.clear();key_requests=KeyRequests::default();generation=Some(encoded.generation);}
                let source_now=if encoded.timestamp_us.is_some(){crate::clock::now_100ns().ok().map(|now|now/10)}else{None};
                let age_us=source_now.zip(encoded.timestamp_us).and_then(|(now,ts)|now.checked_sub(ts));
                source_peak_us=source_peak_us.max(age_us);
                let handoff_us=encoded.ready_at.map(|ready|ready.elapsed().as_micros() as u64);
                handoff_peak_us=handoff_peak_us.max(handoff_us);
                let bytes=encoded.bytes;
                let chunk=crate::subframe::flags(&bytes).context(MediaStage("chunk_header"))?;
                let (keyframe,ends)=if let Some((_,_,key))=chunk{(key,Vec::new())}else{crate::h264::video_layout(&bytes,payload_limit,video.codec).context(MediaStage("picture_layout"))?};
                if first_encoded{log::info!(target:crate::diagnostics::TARGET,"video_output chunked={} codec={:?}",chunk.is_some(),video.codec);log::info!(target:crate::diagnostics::TARGET,"first_encoded_frame bytes={} keyframe={keyframe} slice_aligned={}",bytes.len(),!ends.is_empty());first_encoded=false;}
                if video.codec==crate::config::VideoCodec::Av1 && !worker.extra.is_empty() {
                    if changed { starts=Av1Starts::default(); }
                    let index=encoded.output_index;
                    let output=if index==0 { &worker } else if let Some(extra)=worker.extra.get(index-1) {
                        extra
                    } else {continue;};
                    if !starts.allow(index,keyframe,|| {
                        output.force.store(true,Ordering::Release);
                        log::info!(target:crate::diagnostics::TARGET,"av1_startup=awaiting_display_key display={} generation={}",index+1,encoded.generation);
                    }) {continue;}
                } else if changed && video.codec==crate::config::VideoCodec::Av1 && !keyframe {
                    key_requests.abandon(&mut repair,&mut outbox);
                    need_idr=true;
                    worker.refresh_all();
                    log::warn!(target:crate::diagnostics::TARGET,"av1_startup=awaiting_key");
                }
                if need_idr&&!keyframe{continue;}else if keyframe{need_idr=false;}
                let parts=if ends.is_empty(){bytes.len().div_ceil(payload_limit)}else{ends.len()};
                ensure!(bytes.len()<=MAX_FRAME&&parts<=crate::protocol::MAX_PARTS,"encoded frame exceeds negotiated fragment budget");
                let queued_at_us=start.elapsed().as_micros() as u64;
                if log::log_enabled!(target:crate::diagnostics::TARGET,log::Level::Info) {
                    let (since,count,size,idrs)=&mut encoder_window;
                    *count+=u64::from(chunk.is_none_or(|(_,last,_)|last));
                    *size+=bytes.len() as u64;
                    *idrs+=u64::from(keyframe);
                    let elapsed=queued_at_us.saturating_sub(*since);
                    if elapsed>=1_000_000 {
                        let sample=|n:u32|(n>0).then_some(n);
                        log::info!(target:crate::diagnostics::TARGET,"encoder_window elapsed_us={elapsed} width={} height={} requested_fps={} frames={count} idr={idrs} idr_feedback_requests={feedback_requests} idr_budget_requests={budget_requests} idr_capture_requests={capture_requests} idr_send_requests={send_requests} payload_bytes={size} payload_bps={} target_bps={} cap_bps={} capture_us={:?} encode_us={:?} fec_rows={} wire_budget_bps={} retries={} parity={} rtt_us={:?} jitter_us={:?}",video.width,video.height,video.fps,size.saturating_mul(8_000_000)/elapsed,controller.bitrate(),video.bitrate,sample(worker.meters.capture.load(Ordering::Relaxed)),sample(worker.meters.encode.load(Ordering::Relaxed)),controller.parity_rows(),controller.wire_budget(),repair.retries,repair.parity,controller.rtt_us(),controller.jitter_us());
                        let stage=if video.evohevc {"evohevc_host_window"}else{"video_host_window"};
                        let peak=|v:&std::sync::atomic::AtomicU32|sample(v.swap(0,Ordering::Relaxed));
                        let retry=std::mem::take(&mut repair.policy);
                        if [retry.nack_full_reports,retry.nack_unavailable,retry.nack_pending,retry.head_protected,retry.repeat_limited,retry.closing_limited].iter().any(|&v|v>0) {
                            log::info!(target:crate::diagnostics::TARGET,"video_repair_skips nack_full_reports={} unavailable_ids={} already_queued_ids={} head_protected_checks={} repeat_limited_checks={} closing_limited_checks={}",retry.nack_full_reports,retry.nack_unavailable,retry.nack_pending,retry.head_protected,retry.repeat_limited,retry.closing_limited);
                        }
                        log::info!(target:crate::diagnostics::TARGET,"{stage} handoff_peak_us={handoff_peak_us:?} capture_to_sender_peak_us={source_peak_us:?} acquire_peak_us={:?} prepare_peak_us={:?} encode_peak_us={:?} retry_late_checks={} retry_wait_checks={} retry_exhausted_checks={} repeats_sent={} explicit_nack_sent={} inferred_ack_sent={} explicit_followup_ack={} inferred_followup_ack={}",peak(&worker.meters.acquire_peak),peak(&worker.meters.prepare_peak),peak(&worker.meters.encode_peak),retry.late,retry.waiting,retry.exhausted,retry.repeated,retry.explicit_nack_sent,retry.inferred_ack_sent,retry.explicit_confirmed,retry.inferred_confirmed);
                        if let Some((picture_us,tail_us,unit))=tail_peak.take(){
                            log::info!(target:crate::diagnostics::TARGET,"video_picture_send final_unit={unit} picture_send_peak_us={picture_us} final_unit_send_us={tail_us}");
                        }
                        handoff_peak_us=None;source_peak_us=None;
                        encoder_window=(queued_at_us,0,0,0);
                        log::info!(target:crate::diagnostics::TARGET,"video_repair_window idr_coalesced={idr_coalesced} redundant_retries={redundant_retries} redundant_parity={redundant_parity} stale_repairs={stale_repairs} primary_priority={primary_priority} retries_total={retries_total} retry_wire_bytes={retry_wire_bytes} repeat_plans={repeat_plans} gate_late_peak_us={gate_late_peak_us} limited_plans={limited_plans} inferred_deferred={inferred_deferred} early_lead_us={early_lead_us} burst_credit_bytes={burst_credit_bytes} closing_plans={closing_plans} completion_credit_bytes={completion_credit_bytes} retired_units={retired_units} idle_bursts_trimmed={trimmed_bursts} gated_pictures={gated_pictures} early_splits={early_splits} early_wakes={early_wakes} early_misses={early_misses} unit_wire_peak_us={peak_wire_us} unit_send_peak_us={peak_send_us} send_wake_peak_us={send_wake_peak_us} capture_hints={capture_hints} spacing_peak_us={spacing_peak_us} fec_rows_saved={fec_saved_rows} late_parity={late_parity} idr_guard_us={idr_guard_us} relay_refreshes={relay_refreshes}",
                            relay_refreshes=crate::diagnostics::active_relay_refreshes(),
                            idr_coalesced=key_requests.coalesced,
                            redundant_retries=outbox.acknowledged,
                            redundant_parity=std::mem::take(&mut outbox.redundant_parity),
                            stale_repairs=outbox.stale,
                            primary_priority=outbox.yielded,
                            retries_total=repair.retries,
                            retry_wire_bytes=outbox.retry_wire,
                            repeat_plans=repair.repeat_plans,
                            gate_late_peak_us=gate_timing.peak,
                            early_wakes=gate_timing.early_wakes,
                            early_misses=gate_timing.early_misses,
                            limited_plans=outbox.limited,
                            inferred_deferred=outbox.inferred_deferred,
                            early_lead_us=gate_timing.early_lead,
                            burst_credit_bytes=std::mem::take(&mut outbox.surplus_used),
                            closing_plans=std::mem::take(&mut outbox.closing_plans),
                            completion_credit_bytes=std::mem::take(&mut outbox.completion_used),
                            retired_units=repair.retired,
                            capture_hints=pressure.hints,
                            spacing_peak_us=pressure.peak,
                            late_parity=outbox.late_parity,
                            idr_guard_us=key_requests.burst_guard);
                        pressure.peak=0;pressure.hints=0;fec_saved_rows=0;outbox.late_parity=0;trimmed_bursts=0;gated_pictures=0;early_splits=0;peak_wire_us=0;peak_send_us=0;send_wake_peak_us=0;
                        outbox.retry_wire=0;
                        outbox.limited=0;outbox.inferred_deferred=0;
                        repair.repeat_plans=0;
                        gate_timing.peak=0;gate_timing.early_wakes=0;gate_timing.early_misses=0;
                        repair.retired=0;
                        key_requests.coalesced=0;
                        outbox.acknowledged=0;
                        outbox.stale=0;
                        outbox.yielded=0;
                        (feedback_requests,budget_requests,capture_requests,send_requests)=(0,0,0,0);
                    }
                }else{encoder_window=(queued_at_us,0,0,0);(feedback_requests,budget_requests,capture_requests,send_requests)=(0,0,0,0);}
                let timestamp_us=crate::control::video_stamp(encoded.timestamp_us.unwrap_or(queued_at_us),encoded.output_index);
                let base=bytes.len()+(parts-bytes.len().div_ceil(payload_limit))*96;
                picture.begin(queued_at_us,chunk,keyframe);
                let rows=controller.unit_rows(queued_at_us,parts,picture.key,repair.frame_period_us);
                let repair_wire=crate::fec::wire_cost(parts as u16,rows,|part|{let i=usize::from(part);if ends.is_empty(){(bytes.len()-i*payload_limit).min(payload_limit)}else{ends[i]-if i==0{0}else{ends[i-1]}}});
                let old=controller.bitrate();controller.protection_cost(bytes.len()+parts*(crate::protocol::HEADER+64),repair_wire,queued_at_us);
                if old!=controller.bitrate(){worker.set_rate(controller.bitrate());}
                if chunk.is_none_or(|(index,_,_)|index==0) && pacer.shape_idle(queued_at_us,controller.rtt_us(),controller.parity_rows()) {
                    trimmed_bursts+=1;
                }
                let charged=base+repair_wire;
                let transport_budget=adaptive_frame_budget(base,payload_limit,controller.wire_budget(),u64::from(video.bitrate)*12/10,controller.rtt_us().unwrap_or(50_000))?.and_then(|_|crate::congestion::frame_budget_10ms(charged,payload_limit,controller.wire_budget(),controller.rtt_us().unwrap_or(50_000)).ok());
                let remaining=transport_budget.and_then(|ttl|crate::deadline::after_capture(ttl,encoded.timestamp_us,source_now));
                let unit_wire=bytes.len()+parts*(crate::protocol::HEADER+64)+repair_wire;
                let serialized=pacer.serialization_us(queued_at_us,unit_wire);
                let Some(budget_10ms)=remaining.filter(|ttl|serialized<u64::from(*ttl)*10_000) else{
                    if queued_at_us>=expiry_log_at{
                        log::warn!(target:crate::diagnostics::TARGET,"video_deadline stage=admission key={keyframe} age_us={age_us:?} handoff_us={handoff_us:?} bytes={} wire_bps={} serialization_us={serialized} remaining_10ms={remaining:?} transport_10ms={transport_budget:?}",bytes.len(),controller.wire_budget());
                        expiry_log_at=queued_at_us+1_000_000;
                    }
                    if picture.key && controller.key_rejected(queued_at_us,|rate|pacer.set_bitrate(rate)){
                        worker.set_rate(controller.bitrate());
                    }
                    if transport_budget.is_some() && remaining.is_none(){capture_requests+=1;}else{budget_requests+=1;}
                    key_requests.abandon(&mut repair,&mut outbox);
                    need_idr=true;worker.refresh_all();continue;};
                // Local budget rejection ends at admission, even if a later
                // socket write fails or the sender misses its pacing wake.
                if picture.key && picture.next.is_none(){
                    controller.key_admitted();
                }
                let wire_us=(unit_wire as u64 * 8_000_000).div_ceil(controller.wire_budget());
                peak_wire_us=peak_wire_us.max(wire_us);
                if rows<controller.parity_rows() && parts>1 {
                    let group=usize::from(crate::fec::GROUP);let groups=parts/group+usize::from(parts%group>=2);
                    fec_saved_rows+=groups as u64*u64::from(controller.parity_rows()-rows);
                }
                picture.charge(parts,wire_us);
                let threshold=controller.burst_threshold(queued_at_us);
                if picture.next.is_none() {
                    let extra=pressure.spacing(picture.wire_us,video.fps,!picture.key && threshold.is_some());
                    worker.meters.suggest_spacing(extra);
                }
                if picture.key && !picture.shaped && picture.parts>=32 && (rows>0 || threshold.is_some())
                    && pacer.shape_recovery(queued_at_us,unit_wire,budget_10ms,controller.repair_rtt().div_ceil(2)) {
                    trimmed_bursts+=1;
                    picture.shaped=true;
                }
                gate=picture.gate(parts,gate_timing.threshold(queued_at_us,threshold),budget_10ms,serialized);
                if gate.release != 0 && queued_at_us >= gate_timing.early_resume {
                    gate.subdivide(&picture,parts,controller.burst_credit_us(queued_at_us));
                    gate_timing.tune_early(&mut gate);
                }
                repair.begin_picture(keyframe);
                // Freeze the Q schedule for the entire unit. A scan edge
                // mid-unit must not duplicate or omit an existing parity row.
                repair.early_q=rows==2 && picture.shaped && !picture.key
                    && controller.early_parity(queued_at_us, link.wifi(queued_at_us));
                repair.striped=link.striped_fec && rows>0 && ends.is_empty() && parts>=12
                    && (!picture.key || controller.protect_wifi_key(queued_at_us,link.wifi(queued_at_us),rows))
                    && controller.stripe_budget(queued_at_us,repair.frame_period_us,payload_limit,parts as u16);
                pending=Some(Sending{queued_at_us,bytes,ends,retry_bits:Vec::new(),parity_rows:rows,header:Header{channel:Channel::Video,keyframe,sequence,frame,part:0,parts:parts as u16,timestamp_us,generation:encoded.generation,budget_10ms},offset:0});
                wake=Instant::now();frame=frame.wrapping_add(1);
            }
            woke=media_wake(wake),if pending.is_some()||!outbox.is_empty()||services.cursor_pending()=>{
                let now=woke.saturating_duration_since(start).as_micros() as u64;
                let wake_late_us=woke.saturating_duration_since(wake).as_micros() as u64;
                if pending.is_some(){send_wake_peak_us=send_wake_peak_us.max(wake_late_us);}
                if let Some((index,queued))=outbox.ready_for_picture(now,controller.repair_rtt(),&pacer,pending.as_ref(),picture.next.is_none()){
                    let queued_wire=queued.bytes().len()+64;
                    let at=pacer.schedule(now,queued_wire)?;
                    if at>now{wake=start+Duration::from_micros(at.min(queued.expires));continue;}
                    queued.update_budget(now);
                    if queued.kind==Kind::Retry{controller.retransmitted(queued.sequence);}
                    let began=Instant::now();
                    let sent=crate::deadline::host_send(connection,queued.bytes(),start+Duration::from_micros(queued.expires)).await?;
                    controller.queued(began.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,start.elapsed().as_micros() as u64);
                    if sent{match queued.kind{Kind::Parity=>{repair.parity+=1;controller.parity_sent();},Kind::Retry=>{repair.retry_sent(pending.as_mut(),queued,start.elapsed().as_micros() as u64);outbox.retry_wire+=queued_wire as u64;}}}
                    outbox.pop_at(index);wake=Instant::now();continue;
                }
                if pending.is_none() && services.cursor_pending() {
                    let offset=services.cursor_packet(datagram,&mut packet).context(MediaStage("cursor_packet"))?;
                    let at=pacer.schedule(now,packet.len()+64)?;
                    if at>now {wake=start+Duration::from_micros(at);continue;}
                    let _=crate::deadline::host_send(connection,&packet,Instant::now()+Duration::from_millis(100)).await?;
                    services.cursor_sent(offset);wake=Instant::now();continue;
                }
                let Some(sending)=pending.as_mut() else{continue;};
                let Some(ttl)=crate::deadline::budget(now,sending.expires()) else{
                    if now>=expiry_log_at{
                        log::warn!(target:crate::diagnostics::TARGET,"video_deadline stage=pacing key={} bytes={} sent_bytes={} budget_ms={} late_us={} wire_bps={}",sending.header.keyframe,sending.bytes.len(),sending.offset,u64::from(sending.header.budget_10ms)*10,now.saturating_sub(sending.expires()),controller.wire_budget());
                        expiry_log_at=now+1_000_000;
                    }
                    send_requests+=1;pending=None;key_requests.abandon(&mut repair,&mut outbox);
                    need_idr=true;worker.refresh_all();continue;
                };
                let waited=gate.waited || gate.early_waited;
                if let Some(at)=gate_timing.next_release(&mut gate,sending.header.part,now,sending.expires()) {
                    if !waited {
                        gated_pictures+=1;
                        early_splits+=u64::from(gate.early_waited);
                    }
                    wake=start+Duration::from_micros(at);
                    continue;
                }
                let end=sending.ends.get(usize::from(sending.header.part)).copied().unwrap_or_else(||(sending.offset+payload_limit).min(sending.bytes.len()));
                let at=pacer.schedule(now,crate::protocol::HEADER+(end-sending.offset)+64)?;
                if at>now{wake=start+Duration::from_micros(at.min(sending.expires()));continue;}
                sending.header.sequence=sequence;
                Header{budget_10ms:ttl,..sending.header}.encode(&sending.bytes[sending.offset..end],&mut packet)?;
                let began=Instant::now();
                // The peer can receive and ACK while the send future is still
                // completing. Timestamp before that await, never after arrival.
                let sent_at=start.elapsed().as_micros() as u64;
                let sent=crate::deadline::host_send(connection,&packet,start+Duration::from_micros(sending.expires())).await?;
                controller.queued(began.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,start.elapsed().as_micros() as u64);
                if sent{
                    let position=crate::link::Position::of(sending.header.part,sending.header.parts,picture.parts==usize::from(sending.header.parts),picture.next.is_none());
                    controller.sent_at_position(sequence,packet.len()+64,sent_at,position).context(MediaStage("send_accounting"))?;outbox.original_sent(packet.len()+64,sent_at);}else{controller.abandoned(sequence)?;}
                sequence=sequence.wrapping_add(1);
                if !sent{
                    if sent_at>=expiry_log_at{
                        log::warn!(target:crate::diagnostics::TARGET,"video_deadline stage=socket key={} bytes={} sent_bytes={} wire_bps={} write_us={} before_write_us={} wake_late_us={wake_late_us}",sending.header.keyframe,sending.bytes.len(),sending.offset,controller.wire_budget(),began.elapsed().as_micros(),sent_at.saturating_sub(sending.queued_at_us));
                        expiry_log_at=sent_at+1_000_000;
                    }
                    send_requests+=1;pending=None;key_requests.abandon(&mut repair,&mut outbox);
                    need_idr=true;worker.refresh_all();continue;}
                sending.offset=end;sending.header.part+=1;
                let sent_done=start.elapsed().as_micros() as u64;
                let spread=picture.shaped && !picture.key && sending.header.budget_10ms>=2;
                for row in 0..repair.rows(sent_done).min(sending.parity_rows){
                    if !outbox.is_full() && repair.scheduled_parity(sending,payload_limit,sent_done,row,spread,&mut extra)?{outbox.push(&extra,sending.expires(),Kind::Parity)?;}
                }
                if end==sending.bytes.len(){
                    peak_send_us=peak_send_us.max(sent_done.saturating_sub(sending.queued_at_us));
                    if let Some((total,tail))=picture.finish_sample(sending.queued_at_us,sent_done){
                        tail_peak=tail_peak.max(Some((total,tail,sending.header.frame)));
                    }
                    if first_sent{log::info!(target:crate::diagnostics::TARGET,"first_frame_sent bytes={} keyframe={}",sending.bytes.len(),sending.header.keyframe);first_sent=false;}
                    if let Some(last)=key_requests.sent_video(&sending.bytes,sending.header.keyframe,sending.header.sequence,sent_done)? {
                        repair.retain_picture(&mut outbox,sending.header.frame,last);
                    }
                    repair.finish(pending.take().unwrap());
                }
                wake=Instant::now();
            }
            _=tokio::time::sleep_until(tokio::time::Instant::from_std(start+Duration::from_micros(tick.unwrap_or(0)))),if tick.is_some()=>{}
            received=connection.read(&mut feedback,None)=>{
                let length=received.inspect_err(|e|crate::diagnostics::transport_error("host_read",e))?;let (header,payload)=Header::decode(&feedback[..length]).context(MediaStage("feedback_header"))?;
                ensure!(length<=usize::from(datagram),"oversized feedback");
                if header.channel==Channel::Clipboard{let _=clip_tx.try_send((header.sequence,payload.to_vec()));continue;}
                if header.channel==Channel::Control{services.apply(&worker,header.sequence,payload,&audio_tx).context(MediaStage("control_apply"))?;
                if let (Some(policy),Some(requested))=(&mut route_cap,services.requested_rate.take()){policy.request(requested);}
                if let Some((seq,report))=services.report(start.elapsed().as_micros() as u64,&worker,&controller,&repair){crate::services::send_status(connection,seq,&report).await.context(MediaStage("status_send"))?;}continue;}
                ensure!(header.channel==Channel::Feedback,"unexpected session feedback channel");
                if length==crate::protocol::HEADER+4 && route_cap.as_mut().is_some_and(|p|p.report(header.sequence,payload)){continue;}
                if payload==[1] || (payload==[AV1_FULL_IDR] && video.codec==crate::config::VideoCodec::Av1){
                    let urgent=payload==[AV1_FULL_IDR] && !worker.meters.av1_full.swap(true,Ordering::Release);if urgent{
                        log::warn!(target:crate::diagnostics::TARGET,"av1_recovery=full_frame_requested");
                    }
                    let now=start.elapsed().as_micros() as u64;
                    let admitted=key_requests.request(now,Default::default(),controller.rtt_us(),need_idr || pending.as_ref().is_some_and(|s|s.header.keyframe),urgent);
                    if admitted{
                        if key_requests.supersedes_repairs(video.codec,controller.short_wifi(now,link.wifi(now))) {
                            key_requests.abandon(&mut repair,&mut outbox);
                        }
                        feedback_requests+=1;worker.refresh_all();
                    }else{key_requests.coalesced+=1;}
                    continue;
                }
                let (report,remote)=Feedback::decode_with(payload,link.negotiated).context(MediaStage("feedback_decode"))?;let old=controller.bitrate();let now=start.elapsed().as_micros() as u64;
                let observation=crate::link::Observation{local:link.sample(now),remote};
                controller.feedback_on(report,now,Some(header.sequence),observation).inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"session_error=feedback_window"))?;repair.level(controller.parity_rows(),now);
                outbox.set_clustered(controller.clustered_repairs(now));
                let short_wifi=controller.short_wifi(now,link.wifi(now));
                outbox.wifi_report_at=(!report.nacks().is_empty() && short_wifi).then_some(now);
                outbox.acknowledge(report.ack);
                if short_wifi && !outbox.is_empty(){outbox.prune_parity(report.ack);}
                repair.observe_delivery(report.ack);
                let admitted=key_requests.on_report(now,report,need_idr || pending.as_ref().is_some_and(|s|s.header.keyframe),&controller);
                if !report.request_idr && !admitted {
                    if !report.nacks().is_empty(){repair.note_nacks(report.nacks(),now,pending.as_ref(),&outbox);}
                    for _ in 0..4 {
                        if outbox.is_full(){break;}
                        let request=Request{ack:report.ack,missing:report.nacks(),now,rtt:controller.repair_rtt()};
                        if !repair.plan_retry(pending.as_mut(),request,payload_limit,&mut extra,Some(&mut outbox))?{break;}

                        wake=Instant::now();
                    }
                }
                if admitted{
                    if key_requests.supersedes_repairs(video.codec,short_wifi) {
                        key_requests.abandon(&mut repair,&mut outbox);
                    }
                    feedback_requests+=1;worker.refresh_all();
                }else if report.request_idr {
                    key_requests.coalesced+=1;
                }
                if old!=controller.bitrate(){worker.set_rate(controller.bitrate());pacer.set_bitrate(controller.wire_budget())?;wake=Instant::now();}
            }
        }
    }
}
#[cfg(any(windows, test))]
async fn finish_recording<W: AsyncWrite + Unpin>(file: &mut W, result: Result<()>) -> Result<()> {
    file.flush().await?;
    result
}
#[cfg(test)]
async fn receive_video<W: AsyncWrite + Unpin>(
    connection: &DTLSConn,
    file: &mut W,
    datagram: u16,
) -> Result<()> {
    receive_frames(
        connection,
        &mut Recording(file),
        datagram,
        crate::config::VideoCodec::H264,
    )
    .await
}
// Authenticated feedback, retried at the existing IDR cadence until
// the sink accepts a keyframe or the full-picture retry budget expires.
const AV1_FULL_IDR: u8 = 2;
#[test]
fn major_split_damage_requests_full_on_first_failure() {
    let mut state = Av1Recovery::default();
    state.decoder_damage(true, true);
    assert!(state.request_full());
    assert!(state.skip(true, true));
    assert!(state.skip(false, false));
    assert!(!state.skip(false, true));
    assert!(state.accept(Ok(true), false, true).unwrap());
    assert!(!state.request_full());
    state.decoder_damage(false, true);
    assert!(!state.request_full());
    assert!(!state.skip(false, true));
}
#[test]
fn av1_damage_requests_one_split_key_before_full() {
    let mut state = Av1Recovery::default();
    state.decoder_damage(true, false);
    assert!(!state.request_full());
    assert!(state.skip(true, false));
    assert!(state.accept(Ok(true), true, true).unwrap());
    state.damaged(true);
    assert!(state.request_full());
    assert!(state.skip(true, true));
    assert!(state.accept(Ok(true), false, true).unwrap());
    state.damaged(false);
    assert!(!state.request_full());
    assert!(!state.skip(false, true));
}
#[test]
fn av1_recovery_only_handles_split_framing_errors() {
    use anyhow::Context;
    let invalid = || {
        crate::h264::av1_picture(&[0])
            .context(crate::h264::InvalidAv1)
            .map(|_| true)
    };
    let mut state = Av1Recovery::default();
    assert!(state.accept(invalid(), false, true).is_err());
    assert!(state
        .accept(Err(anyhow!("device failure")), true, false)
        .is_err());
    assert!(!state.waiting);
    assert!(!state.accept(invalid(), true, false).unwrap());
    assert!(state.waiting);
    assert!(!state.accept(Ok(false), false, true).unwrap());
    assert!(state.waiting);
    assert!(state.accept(Ok(true), false, true).unwrap());
    assert!(!state.request_full());
    let mut state = Av1Recovery::default();
    assert!(!state.accept(invalid(), true, true).unwrap());
    assert!(!state.request_full());
    assert!(!state.skip(true, true));
    assert!(state.skip(true, false));
    assert!(state.accept(Ok(true), true, true).unwrap());
    assert!(!state.waiting);
    // Even when every key picture succeeds, broken deltas must not cause
    // an endless IDR cycle.
    assert!(!state.accept(invalid(), true, false).unwrap());
    for _ in 0..3 {
        assert!(state.skip(true, true));
        assert!(state.request_full());
    }
    assert!(!state.request_full());
    assert!(!state.skip(true, true));
    assert!(state.skip(true, false));
    assert!(state.accept(Ok(true), true, true).unwrap());
    assert!(!state.waiting);
    assert!(!state.accept(invalid(), true, false).unwrap());
    assert!(state.request_full());
    let mut consecutive = Av1Recovery::default();
    assert!(!consecutive.accept(invalid(), true, true).unwrap());
    assert!(!consecutive.request_full());
    assert!(!consecutive.accept(invalid(), true, true).unwrap());
    assert!(consecutive.request_full());
}
// A generation is shared, but each encoder has its own queue. A key on one
// output cannot make a queued delta from another output safe to transmit.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
struct Av1Starts([Option<bool>; 3]);
#[cfg(any(all(windows, feature = "host-capture"), test))]
impl Av1Starts {
    fn allow(&mut self, index: usize, key: bool, request: impl FnOnce()) -> bool {
        let Some(state) = self.0.get_mut(index) else {
            return false;
        };
        if key {
            *state = Some(true);
        } else if state.is_none() {
            *state = Some(false);
            request();
        }
        *state == Some(true)
    }
}

#[test]
fn av1_each_display_needs_its_own_key_after_rapid_rebuilds() {
    let mut forced = [0; 3];
    for primary in [0, 1, 0, 2] {
        let mut starts = Av1Starts::default();
        assert!(!starts.allow(3, false, || panic!()));
        assert!(!starts.allow(usize::MAX, true, || panic!()));
        assert!(starts.allow(primary, true, || panic!()));
        for (index, count) in forced.iter_mut().enumerate() {
            if index != primary {
                assert!(!starts.allow(index, false, || *count += 1));
                assert!(!starts.allow(index, false, || panic!()));
                assert!(starts.allow(primary, false, || panic!()));
                assert!(starts.allow(index, true, || panic!()));
                // Includes all remaining subframe chunks after a key prefix.
                assert!(starts.allow(index, false, || panic!()));
            }
        }
    }
    assert_eq!(forced, [2, 3, 3]);
}

// Use the existing feedback cadence without resetting the shared reassembly
// window. Bound retries when an output disappears or stops producing frames.
#[derive(Default)]
struct DisplayRefresh([u8; 3]);
impl DisplayRefresh {
    fn pending(&self) -> bool {
        self.0 != [0; 3]
    }
    fn sent(&mut self) {
        for remaining in &mut self.0 {
            *remaining = remaining.saturating_sub(1);
        }
    }
    fn observe(&mut self, index: usize, generation: u32, result: &Result<bool>) -> bool {
        let Some(remaining) = self.0.get_mut(index) else {
            return false;
        };
        match result {
            Err(error) => {
                let Some(reason) = error.downcast_ref::<crate::h264::MissingAv1Start>() else {
                    return false;
                };
                if *remaining == 0 {
                    log::warn!(target:crate::diagnostics::TARGET,"av1_recovery=awaiting_start display={} generation={generation} key={} sequence={}",index+1,reason.key,reason.sequence);
                    *remaining = 3;
                }
                true
            }
            Ok(accepted) => {
                if *accepted && *remaining != 0 {
                    log::info!(target:crate::diagnostics::TARGET,"av1_recovery=display_ready display={} generation={generation}",index+1);
                    *remaining = 0;
                }
                false
            }
        }
    }
}
#[test]
fn missing_reference_feedback_is_independent_and_bounded() {
    let mut refresh = DisplayRefresh::default();
    let missing = Err(anyhow::Error::new(crate::h264::MissingAv1Start {
        key: false,
        sequence: false,
    })
    .context(crate::h264::InvalidAv1));
    assert!(refresh.observe(1, 7, &missing));
    assert!(refresh.observe(2, 7, &missing));
    assert!(!refresh.observe(0, 7, &Ok(true)));
    assert!(!refresh.observe(1, 7, &Ok(false)));
    refresh.sent();
    assert!(refresh.observe(2, 7, &missing));
    assert!(!refresh.observe(1, 7, &Ok(true)));
    assert_eq!(refresh.0, [0, 0, 2]);
    refresh.sent();
    assert!(refresh.pending());
    refresh.sent();
    assert!(!refresh.pending());
    assert!(!refresh.observe(
        0,
        7,
        &Err(anyhow!("invalid OBU").context(crate::h264::InvalidAv1))
    ));
    assert!(!refresh.observe(3, 7, &missing));
    assert!(!refresh.pending());
}

#[derive(Default)]
struct Av1Recovery {
    waiting: bool,
    retry_split: bool,
    split_retried: bool,
    requests: u8,
}
impl Av1Recovery {
    // At the normal 100 ms IDR cadence, allow a validated split IDR again
    // after three unanswered requests. Never discard good recovery frames indefinitely.
    fn request_full(&mut self) -> bool {
        if !self.waiting || self.retry_split || self.requests >= 3 {
            return false;
        }
        self.requests += 1;
        true
    }
    fn skip(&self, split: bool, key: bool) -> bool {
        self.waiting && (!key || (split && !self.retry_split && self.requests < 3))
    }
    fn decoder_damage(&mut self, split: bool, major: bool) {
        // A major decoder error can survive a syntactically valid split
        // key. Do not wait for another damaged picture on an idle desktop.
        self.split_retried |= split && major;
        self.damaged(split);
    }
    fn damaged(&mut self, split: bool) {
        self.waiting = true;
        self.requests = 0;
        self.retry_split = split && !self.split_retried;
        self.split_retried |= split;
        // A full-output session only needs a normal key request.
        if !split {
            self.requests = 3;
        }
    }
    fn accept(&mut self, result: Result<bool>, split: bool, key: bool) -> Result<bool> {
        match result {
            Err(e) if split && e.is::<crate::h264::InvalidAv1>() => {
                // Try one clean key picture before treating repeated invalid
                // framing as incompatible with this session.
                self.damaged(true);
                let request = if self.retry_split {
                    "split_keyframe"
                } else {
                    "full_frame"
                };
                log::warn!(target:crate::diagnostics::TARGET,"av1_recovery=invalid_split_obu request={request}");
                Ok(false)
            }
            Ok(true) if self.waiting && key => {
                // A good key alone cannot prove that split inter pictures work.
                // Keep the retry spent for this session, even after a valid IDR.
                self.waiting = false;
                self.retry_split = false;
                self.requests = 0;
                log::info!(target:crate::diagnostics::TARGET,"av1_recovery=keyframe_accepted split={split}");
                Ok(true)
            }
            other => other,
        }
    }
}
// Application-side intervals only. Neither socket wakeups nor packet
// completion timestamps establish physical packet loss.
#[derive(Default)]
struct ReceiveTiming {
    last_video: Option<(u32, u32, u64)>,
    interruptions: crate::link::Interruptions,
    scan: ScanRetry,
    handling_since: Option<u64>,
    last_finish: Option<u64>,
    outside_handler_peak: u64,
    slow_reads: u64,
    out_of_order: u64,
    stale_or_duplicate: u64,
    repaired_by_fec: u64,
    nack_reports: u64,
    full_reports: u64,
    folded_nacks: u64,
    short_reports: u64,
    last_picture: Option<(u32, u64, u64)>,
    assembly_peak: u64,
    gap_logs: u8,
    source_long: u64,
    assembly_only_long: u64,
    delayed_picture: bool,
    gap: u64,
    handling: u64,
    report_at: u64,
}

// A discarded continuation must not leave the old Join deadline armed:
// it would flush the *next* partial key even though that key is still live.
fn retire_orphan(picture: &mut crate::subframe::Join, assembly: &Window) {
    if picture.deadline().is_some() && (assembly.needs_keyframe() || assembly.assembling_key()) {
        *picture = Default::default();
        log::info!(target:crate::diagnostics::TARGET,"video_join_reset cause=lost_continuation");
    }
}

// Use a feedback packet that is already going out. A scan notification only
// arms the opportunity. An actual intra-unit read stall, new video and an
// outstanding, unanswered key request are all necessary. This hint must not
// slide the normal retry deadline or consume AV1's full-picture retry budget.
#[derive(Default)]
struct ScanRetry {
    window: crate::link::ScanWindow,
    stalled: Option<u64>,
    protect_until: u64,
}

impl ScanRetry {
    fn observe(&mut self, now: u64, signal: crate::link::Signal) {
        if signal.medium != crate::link::Medium::Wifi {
            *self = Self::default();
        } else if signal.scan {
            self.window.note(now, None);
            // A progress or completion report must not erase a measured
            // interruption. A disjoint scan cannot inherit it.
            self.stalled = self.stalled.filter(|&t| self.window.covers(t));
        }
    }

    fn stall(&mut self, now: u64) {
        self.stalled = self.window.covers(now).then_some(now);
        if self.stalled.is_some() {
            self.protect_until = now.saturating_add(250_000);
        }
    }

    fn impaired(&self, now: u64) -> bool {
        now < self.protect_until
    }

    fn take(&mut self, now: u64, last_request: u64, newest: u64) -> bool {
        let Some(stalled) = self.stalled else {
            return false;
        };
        if last_request == 0
            || !self.window.covers(now)
            || now.saturating_sub(stalled) > 250_000
            || !(32_000..80_000).contains(&now.saturating_sub(last_request))
            || newest <= last_request
            || newest.saturating_sub(stalled) < 16_000
            || now.saturating_sub(newest) > 10_000
        {
            return false;
        }
        // Spending the retry must not disarm repair of the returning key.
        self.window = Default::default();
        self.stalled = None;
        log::info!(target:crate::diagnostics::TARGET,
            "wifi_recovery action=ack_retry since_stall_us={} request_age_us={}",now-stalled,now-last_request);
        true
    }
}
// A regular ACK can wake us before the repair timer. Do not repeat the
// same or shrinking short NACK list during its measured flight, or slide the original timer.
#[derive(Default)]
struct FlightNacks {
    wifi: bool,
    last: Option<([u32; 8], usize, u64)>,
}
impl FlightNacks {
    // All codecs use the same authenticated packet feedback. Protect
    // both an incomplete first key unit and every joined continuation.
    fn eligible(
        assembly: &Window,
        picture: &crate::subframe::Join,
        request: bool,
        ack: Ack,
    ) -> bool {
        !request && ack.newest.is_some() && !assembly.assembling_key() && !picture.pending_key()
    }
    fn fold(
        &mut self,
        missing: &[u32],
        now: u64,
        due: Option<u64>,
        path: impl FnOnce() -> Option<(u64, u64)>,
    ) -> bool {
        let Some((ids, len, sent)) = self.last.take() else {
            return false;
        };
        if missing.is_empty()
            || missing.len() > len
            || due.is_none_or(|at| at <= now)
            || !missing.iter().all(|id| ids[..len].contains(id))
        {
            return false;
        }
        let flight = match path() {
            // Keep the original repeat timer for a short blocking list.
            // An intervening ordinary ACK must not keep restarting it.
            Some((rtt @ 2001..=12_000, jitter @ 0..=3000))
                if self.wifi && missing.len() <= usize::from(crate::reassembly::CLOSING_PARTS) =>
            {
                // Never truncate the in-flight window. The due timer above
                // still wins, even on a jitter spike.
                rtt + 2 * jitter
            }
            Some((rtt @ 1..=2000, jitter @ 0..=1000)) => (rtt + 2 * jitter + 500).min(3000),
            // After partial progress on a measured short link, do not
            // slide the repeat timer with each intervening ordinary ACK.
            Some((rtt @ 2001..=12_000, jitter @ 0..=2000))
                if len > missing.len() && missing.len() <= 2 =>
            {
                (rtt + 2 * jitter).min(10_000)
            }
            _ => return false,
        };
        if now.saturating_sub(sent) >= flight {
            return false;
        }
        self.last = Some((ids, len, sent));
        true
    }

    fn sent(&mut self, missing: &[u32], at: u64) {
        self.last = None;
        if (1..8).contains(&missing.len()) {
            let mut ids = [0; 8];
            ids[..missing.len()].copy_from_slice(missing);
            self.last = Some((ids, missing.len(), at));
        }
    }
}
#[test]
fn shared_feedback_protects_key_slices_and_tiles_until_joined() {
    use crate::config::VideoCodec;
    for codec in VideoCodec::ALL {
        let mut assembly = Window::new(100_000).unwrap();
        let mut picture = crate::subframe::Join::default();
        let mut ack = Ack::default();
        assert!(!FlightNacks::eligible(&assembly, &picture, false, ack));
        ack.observe(1);
        let mut header = Header {
            channel: Channel::Video,
            keyframe: true,
            frame: 1,
            sequence: 1,
            part: 0,
            parts: 2,
            generation: 0,
            timestamp_us: 42,
            budget_10ms: 4,
        };
        let first = crate::subframe::pack(&[18, 0], 0, false, true).unwrap();
        assembly.push(header, &first[..2], 0).unwrap();
        assert!(!FlightNacks::eligible(&assembly, &picture, false, ack));
        header.part = 1;
        header.sequence = 2;
        assembly.push(header, &first[2..], 100).unwrap();
        let av1 = codec == VideoCodec::Av1;
        assert!(picture
            .push_codec(assembly.ready().unwrap(), 100, av1)
            .unwrap()
            .is_none());
        assert!(!FlightNacks::eligible(&assembly, &picture, false, ack));
        let next = Header {
            keyframe: false,
            sequence: 3,
            frame: 2,
            part: 0,
            parts: 1,
            ..header
        };
        assembly
            .push(
                next,
                &crate::subframe::pack(&[34, 1, 1], 1, true, false).unwrap(),
                200,
            )
            .unwrap();
        assert!(picture
            .push_codec(assembly.ready().unwrap(), 200, av1)
            .unwrap()
            .is_some());
        assert!(!FlightNacks::eligible(&assembly, &picture, true, ack));
        assert!(FlightNacks::eligible(&assembly, &picture, false, ack));
    }
}
#[test]
fn wifi_repeated_ack_does_not_slide_the_selective_retry() {
    let mut n = FlightNacks {
        wifi: true,
        ..Default::default()
    };
    let path = || Some((7000, 1300));
    for ids in [&[9][..], &[9, 10, 11][..]] {
        n.sent(ids, 1000);
        assert!(n.fold(ids, 3500, Some(10600), path));
        assert!(n.fold(ids, 10599, Some(10600), path));
        assert!(!n.fold(ids, 10600, Some(10600), path));
    }
    n.sent(&[7], 1000);
    assert!(!n.fold(&[8], 2000, Some(10600), path));
    n.sent(&[7], 1000);
    assert!(n.fold(&[7], 12_000, Some(16_000), || Some((11_000, 2000))));
    assert!(!n.fold(&[7], 16_000, Some(16_000), || Some((11_000, 2000))));
    n.sent(&[7], 1000);
    n.wifi = false;
    assert!(!n.fold(&[7], 2000, Some(10600), path));
}
#[test]
fn draining_a_burst_keeps_the_first_repeat_deadline() {
    let mut n = FlightNacks::default();
    let path = || Some((4500, 500));
    n.sent(&[7, 8, 9], 1000);
    assert!(n.fold(&[7, 9], 2800, Some(6500), path));
    assert!(n.fold(&[9], 6499, Some(6500), path));
    assert!(!n.fold(&[9], 6500, Some(6500), path));
    n.sent(&[7, 8, 9], 1000);
    assert!(!n.fold(&[7, 10], 2800, Some(6500), path));
}
#[test]
fn partial_repair_does_not_postpone_or_repeat_pending_holes() {
    let mut n = FlightNacks::default();
    let path = || Some((800, 100));
    n.sent(&[u32::MAX, 0, 1], 1000);
    assert!(n.fold(&[1, 0], 1200, Some(5000), path));
    assert!(n.fold(&[0], 1800, Some(5000), path));
    assert!(n.fold(&[0], 1900, Some(5000), path));
    assert!(!n.fold(&[0], 2500, Some(5000), path));
    n.sent(&[u32::MAX, 0], 2000);
    assert!(!n.fold(&[1], 2100, Some(5000), path));
    n.sent(&[1, 2], 2200);
    assert!(!n.fold(&[2], 2300, Some(2300), path));
}
#[test]
fn ack_wakes_fold_only_in_flight_short_repairs() {
    let mut n = FlightNacks::default();
    let path = || Some((700, 200));
    let due = Some(5000);
    assert!(!n.fold(&[1], 1000, due, path));
    assert!(!n.fold(&[1], 1000, due, path));
    n.sent(&[1], 1000);
    assert!(n.fold(&[1], 1200, due, path));
    assert!(n.fold(&[1], 1899, due, path));
    assert!(n.fold(&[1], 1900, due, path));
    assert!(!n.fold(&[1], 2600, due, path));
    assert!(!n.fold(&[2], 2000, due, path));
    n.sent(&[2], 2000);
    assert!(!n.fold(&[2], 2100, Some(2100), path));
    n.sent(&[2], 2100);
    assert!(!n.fold(&[2], 2200, due, || None));
    n.sent(&[2], 2200);
    assert!(!n.fold(&[2], 2300, due, || Some((5000, 100))));
    n.sent(&[2], 2300);
    assert!(!n.fold(&[2, 3], 2350, due, path));
    assert!(!n.fold(&[2], 2400, due, path));
    n.sent(&[2], 2400);
    assert!(!n.fold(&[], 2500, due, path));
    n.sent(&[2, 3], 2600);
    assert!(n.fold(&[2, 3], 2700, due, path));
    assert!(!n.fold(&[2, 4], 2800, due, path));
    n.sent(&[5; 8], 2900);
    assert!(!n.fold(&[5; 8], 3000, due, path));
    assert!(!n.fold(&[2], 2501, due, path));
}
impl ReceiveTiming {
    // Only coalesce a repeated request when no new video arrived since
    // the previous one. As soon as progress resumes, reuse the normal
    // 100 ms deadline, even when it is already in the past.
    fn retry_at(&self, last: u64, newest_at: u64) -> u64 {
        if last != 0 && newest_at <= last && self.interruptions.recent(last).is_some() {
            last.saturating_add(200_000)
        } else {
            last.saturating_add(100_000)
        }
    }
    // Compare intervals within each clock domain. The sender's timestamp
    // and the local clock have independent origins.
    fn picture(&mut self, generation: u32, source: u64, now: u64) -> Option<(u64, u64)> {
        self.delayed_picture = false;
        let (g, ts, at) = self.last_picture.replace((generation, source, now))?;
        let gap = now.saturating_sub(at);
        if g != generation || gap < 25_000 {
            return None;
        }
        let interval = source.checked_sub(ts)?;
        // Count every long interval even after the detailed log budget.
        // Assembly includes encode, transport and local scheduling.
        if interval >= 25_000 {
            self.source_long += 1;
        } else {
            self.assembly_only_long += 1;
            self.delayed_picture = gap >= 50_000 && interval > 0;
        }
        if self.gap_logs >= 4 {
            return None;
        }
        self.gap_logs += 1;
        Some((interval, gap))
    }
    // Only the decrypted datagram boundary is observable here. This
    // includes DTLS, scheduler and feedback time, not just UDP transit.
    fn observe_packet(&mut self, ack: &mut Ack, sequence: u32) -> bool {
        if !ack.observe(sequence) {
            self.stale_or_duplicate += 1;
            return false;
        }
        self.out_of_order += u64::from(ack.newest != Some(sequence));
        true
    }
    fn video(&mut self, generation: u32, frame: u32, now: u64) {
        if let Some((g, f, at)) = self.last_video.replace((generation, frame, now)) {
            if g == generation && f == frame {
                self.gap = self.gap.max(now.saturating_sub(at));
                let idle = now.saturating_sub(self.last_finish.unwrap_or(at));
                if idle >= 80_000 {
                    self.scan.stall(now);
                    self.interruptions.record(now, idle);
                    let repeated = self.interruptions.recent(now).is_some();
                    log::info!(target:crate::diagnostics::TARGET,"video_read_stall idle_us={idle} repeated={repeated}");
                }
                self.outside_handler_peak = self.outside_handler_peak.max(idle);
                self.slow_reads += u64::from(idle >= 2000);
            } else if g != generation {
                self.scan = ScanRetry::default();
                self.interruptions = Default::default();
            }
        }
        self.handling_since = Some(now);
    }
    fn finish(&mut self, fec: &mut crate::reassembly::FecTiming, clock: impl FnOnce() -> u64) {
        let Some(at) = self.handling_since.take() else {
            return;
        };
        let now = clock();
        self.last_finish = Some(now);
        self.handling = self.handling.max(now.saturating_sub(at));
        if now >= self.report_at {
            if self.report_at != 0 {
                log::info!(target:crate::diagnostics::TARGET,"video_receive_window intra_unit_read_gap_peak_us={} handler_peak_us={} fec_recovered={} fec_received={} fec_striped_open={} fec_striped_fixed={} fec_before_nack={} fec_units_without_nack={} fec_past_unit={} fec_crossed_q={} fec_fixed_on_q={} fec_arrival_peak_us={} fec_recovery_peak_us={} nack_reports={} full_nack_reports={} folded_nacks={} short_multi_nacks={} unit_assembly_peak_us={} long_at_source={} long_after_source={} outside_handler_peak_us={} intra_unit_pauses_2ms={} out_of_order={} stale_or_duplicate={}",self.gap,self.handling,self.repaired_by_fec,fec.received,fec.striped_received,fec.striped_fixed,fec.fixed_before_nack,fec.units_without_nack,fec.past_unit,fec.crossed_q,fec.fixed_on_q,fec.arrival_peak_us,fec.recovery_peak_us,self.nack_reports,self.full_reports,self.folded_nacks,self.short_reports,self.assembly_peak,self.source_long,self.assembly_only_long,self.outside_handler_peak,self.slow_reads,self.out_of_order,self.stale_or_duplicate);
                self.outside_handler_peak = 0;
                self.slow_reads = 0;
                self.out_of_order = 0;
                self.stale_or_duplicate = 0;
                self.source_long = 0;
                self.assembly_only_long = 0;
                self.short_reports = 0;
                self.assembly_peak = 0;
                self.gap_logs = 0;
                self.repaired_by_fec = 0;
                *fec = Default::default();
                self.nack_reports = 0;
                self.full_reports = 0;
                self.folded_nacks = 0;
                self.gap = 0;
                self.handling = 0;
            }
            self.report_at = now.saturating_add(1_000_000);
        }
    }
}
#[test]
fn wifi_retry_needs_both_signals_and_fresh_progress_without_a_new_timer() {
    use crate::link::{Medium, Signal};
    let wifi = Signal {
        medium: Medium::Wifi,
        scan: true,
        ..Default::default()
    };
    let mut t = ReceiveTiming::default();
    t.scan.observe(1, wifi);
    t.video(3, 5, 1);
    // A long gap between pictures (an idle desktop) is not evidence.
    t.video(3, 6, 100_000);
    assert!(!t.scan.take(100_000, 60_000, 99_000));
    t.video(3, 6, 200_000);
    assert!(!t.scan.take(202_000, 160_000, 202_000));
    for (last, newest) in [
        (0, 239_000),
        (160_000, 239_000),
        (209_000, 239_000),
        (200_000, 200_000),
        (200_000, 229_999),
    ] {
        assert!(!t.scan.take(240_000, last, newest));
    }
    assert!(t.scan.take(240_000, 200_000, 239_000));
    assert!(t.scan.impaired(240_001));
    assert!(!t.scan.impaired(450_000));
    assert!(!t.scan.take(241_000, 200_000, 240_000));
    assert_eq!(t.retry_at(200_000, 239_000), 300_000);
    t.video(3, 6, 300_000);
    assert!(t.scan.stalled.is_none());
    assert!(!t.scan.take(340_000, 300_000, 339_000));
    t.scan.observe(341_000, wifi);
    assert!(!t.scan.take(341_000, 300_000, 340_000));
    t.video(4, 6, 342_000);
    assert!(!t.scan.take(345_000, 300_000, 344_000));
}

#[test]
fn discarded_subframe_does_not_expire_the_replacement_key() {
    let mut w = Window::new(100_000).unwrap();
    let mut picture = crate::subframe::Join::default();
    let mut h = Header {
        channel: Channel::Video,
        keyframe: true,
        part: 0,
        parts: 1,
        sequence: 1,
        frame: 1,
        budget_10ms: 1,
        generation: 1,
        timestamp_us: 0,
    };
    let chunk = crate::subframe::pack(b"first", 0, false, true).unwrap();
    w.push(h, &chunk, 0).unwrap();
    assert!(picture.push(w.ready().unwrap(), 0).unwrap().is_none());
    retire_orphan(&mut picture, &w);
    assert!(picture.pending_key());
    h.frame = 3;
    h.sequence = 5;
    h.parts = 2;
    h.budget_10ms = 10;
    w.push(h, b"new", 9_000).unwrap();
    retire_orphan(&mut picture, &w);
    assert!(!picture.pending_key());
    assert!(!picture.expire(10_001));
    h.sequence += 1;
    h.part = 1;
    w.push(h, b"key", 10_002).unwrap();
    assert_eq!(w.ready().unwrap().bytes, b"newkey");
    w.push(
        Header {
            frame: 4,
            sequence: 7,
            part: 0,
            parts: 1,
            ..h
        },
        &chunk,
        11_000,
    )
    .unwrap();
    assert!(picture.push(w.ready().unwrap(), 11_000).unwrap().is_none());
    w.require_keyframe();
    retire_orphan(&mut picture, &w);
    assert_eq!(picture.deadline(), None);
}

#[test]
fn reset_does_not_turn_old_acks_into_invalid_feedback() {
    let ack = Ack {
        newest: Some(0),
        previous: 1,
    };
    assert!(!Feedback::conflicting_nacks(ack, &[5, 6, u32::MAX - 1]));
    for pair in [[1, u32::MAX], [0, 2], [5, 5]] {
        assert!(Feedback::conflicting_nacks(ack, &pair));
        let report = Feedback {
            ack,
            missing: [pair[0], pair[1], 0, 0, 0, 0, 0, 0],
            missing_count: 2,
            ..Default::default()
        };
        assert!(report.encode().is_err());
        assert!(Feedback {
            ack,
            request_idr: true,
            ..Default::default()
        }
        .encode()
        .is_ok());
    }
}

#[test]
fn scan_progress_and_completion_preserve_one_pending_retry() {
    let wifi = crate::link::Signal {
        medium: crate::link::Medium::Wifi,
        scan: true,
        ..Default::default()
    };
    let mut retry = ScanRetry::default();
    retry.observe(1, wifi);
    retry.stall(460_000);
    retry.observe(470_000, wifi); // progress
    retry.observe(490_000, wifi); // completion
    assert_eq!(retry.stalled, Some(460_000));
    assert!(retry.take(501_000, 460_000, 501_000));
    retry.observe(502_000, wifi);
    assert!(!retry.take(503_000, 460_000, 503_000));

    retry.stall(990_000);
    retry.observe(1_002_000, wifi); // no overlap, old gap still under 250 ms
    assert!(retry.stalled.is_none());
    assert!(!retry.take(1_030_000, 990_000, 1_030_000));
}

#[test]
fn wifi_retry_expires_on_time_or_adapter_change() {
    use crate::link::{Medium, Signal};
    let mut s = ScanRetry::default();
    s.observe(
        1,
        Signal {
            medium: Medium::Wifi,
            scan: true,
            ..Default::default()
        },
    );
    s.stall(460_000);
    assert!(!s.take(500_001, 460_000, 500_000));
    s.observe(
        705_000,
        Signal {
            medium: Medium::Wifi,
            scan: true,
            ..Default::default()
        },
    );
    s.stall(710_000);
    assert!(!s.take(960_001, 920_000, 960_000));
    s.stall(970_000);
    s.observe(
        990_000,
        Signal {
            medium: Medium::Wired,
            ..Default::default()
        },
    );
    assert!(!s.take(1_010_000, 970_000, 1_009_000));
}

#[test]
fn repeated_read_silence_coalesces_only_duplicates_until_progress() {
    let mut t = ReceiveTiming::default();
    t.video(1, 1, 1);
    t.video(1, 1, 126_131);
    assert_eq!(t.retry_at(130_000, 126_131), 230_000);
    t.video(1, 2, 245_000);
    assert_eq!(t.retry_at(245_100, 245_000), 345_100);
    t.video(1, 2, 362_943);
    assert_eq!(t.retry_at(370_000, 362_943), 570_000);
    assert_eq!(t.retry_at(370_000, 370_001), 470_000);
    assert_eq!(t.retry_at(1_200_000, 362_943), 1_300_000);
    t.video(2, 2, 400_000);
    assert_eq!(t.retry_at(410_000, 400_000), 510_000);
}

#[test]
fn read_gaps_exclude_idle_between_frames_and_track_handler_separately() {
    let mut t = ReceiveTiming::default();
    let mut fec = crate::reassembly::FecTiming::default();
    t.finish(&mut fec, || panic!());
    assert_eq!(t.picture(1, 100, 0), None);
    assert_eq!(t.picture(1, 200, 24999), None);
    assert_eq!(t.picture(1, 300, 49999), Some((100, 25000)));
    assert_eq!(t.picture(2, 400, 80000), None);
    assert_eq!(t.picture(2, 0, 110000), None);
    for i in 1..=3 {
        assert!(t.picture(2, i, 110000 + i * 30000).is_some());
    }
    assert_eq!(t.picture(2, 4, 230000), None);
    assert_eq!(t.picture(2, 25004, 260000), None);
    assert_eq!((t.source_long, t.assembly_only_long), (1, 5));
    assert!(!t.delayed_picture);
    assert_eq!(t.picture(2, 41004, 320000), None);
    assert!(t.delayed_picture);
    assert_eq!(t.picture(2, 57004, 336000), None);
    assert!(!t.delayed_picture);
    let mut ack = Ack::default();
    for seq in [u32::MAX, 1, 0] {
        assert!(t.observe_packet(&mut ack, seq));
    }
    assert!(!t.observe_packet(&mut ack, 0));
    assert_eq!((t.out_of_order, t.stale_or_duplicate), (1, 1));
    t.video(1, 1, 1);
    t.finish(&mut fec, || 4);
    t.video(1, 1, 40);
    t.finish(&mut fec, || 50);
    t.video(1, 2, 1000);
    t.finish(&mut fec, || 1005);
    t.video(2, 2, 2000);
    t.finish(&mut fec, || 2001);
    assert_eq!((t.gap, t.handling), (39, 10));
    assert_eq!((t.outside_handler_peak, t.slow_reads), (36, 0));
    t.video(2, 2, 4001);
    assert_eq!((t.outside_handler_peak, t.slow_reads), (2000, 1));
    t.finish(&mut fec, || 4002);
    t.video(2, 3, 2000000);
    fec.received = 2;
    t.finish(&mut fec, || 2000010);
    assert_eq!(fec.received, 0);
    assert_eq!((t.gap, t.handling), (0, 0));
    assert_eq!((t.source_long, t.assembly_only_long), (0, 0));
}
// Scope timer resolution to live media. No busy waits or global policy
// changes, and no matching end call for a failed request.
#[cfg(windows)]
struct MediaTimer(bool);
#[cfg(windows)]
impl MediaTimer {
    fn start() -> Self {
        let active = unsafe { ::windows::Win32::Media::timeBeginPeriod(1) } == 0;
        log::info!(target:crate::diagnostics::TARGET,"media_timer_1ms={active}");
        Self(active)
    }
}
#[cfg(windows)]
impl Drop for MediaTimer {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                ::windows::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}
#[cfg(test)]
async fn receive_frames(
    connection: &DTLSConn,
    sink: &mut impl VideoSink,
    datagram: u16,
    codec: crate::config::VideoCodec,
) -> Result<()> {
    receive_monitored(connection, sink, datagram, codec, Default::default()).await
}
async fn receive_monitored(
    connection: &DTLSConn,
    sink: &mut impl VideoSink,
    datagram: u16,
    codec: crate::config::VideoCodec,
    mut link: crate::link::monitor::Monitor,
) -> Result<()> {
    use crate::diagnostics::MediaStage;
    use anyhow::Context as _;
    let start = Instant::now();
    #[cfg(windows)]
    let _timer = MediaTimer::start();
    let mut services = crate::services::Receiver::default();
    services.panel = sink.panel();
    let (clip_tx, clip_rx) = crate::clipboard::queue();
    let clipboard = crate::clipboard::run(connection, services.panel.clone(), clip_rx, false, true);
    tokio::pin!(clipboard);
    let controls = crate::services::controls(connection, services.panel.clone());
    tokio::pin!(controls);
    let mut assembly = Window::new(100_000)?;
    assembly.striped_fec = link.striped_fec;
    let av1 = codec == crate::config::VideoCodec::Av1;
    let mut picture = crate::subframe::Join::default();
    let mut packet = [0u8; 1100];
    let mut feedback = Vec::with_capacity(33);
    let mut sequence = 0u32;
    let mut ack = Ack::default();
    let mut newest_at = 0u64;
    let mut cadence = AckCadence::default();
    let damage_panel = services.panel.clone().filter(|_| av1);
    let mut recovery = Av1Recovery::default();
    let mut refresh = DisplayRefresh::default();
    let mut want_idr = false;
    let mut last_request = 0u64;
    let mut last_repair_check = 0u64;
    let mut flight_nacks = FlightNacks::default();
    let mut timing = ReceiveTiming::default();
    let mut first_packet = true;
    let mut first_frame = true;
    let mut generation = None;
    loop {
        timing.finish(&mut assembly.fec, || start.elapsed().as_micros() as u64);
        let repair_due = ack
            .newest
            .and_then(|_| assembly.repair_wake(last_repair_check, || services.repair_path()));
        let assembly_due = assembly.next_deadline_us();
        let request_due = ((want_idr && assembly.needs_keyframe()) || refresh.pending())
            .then(|| timing.retry_at(last_request, newest_at));
        let next = cadence
            .due()
            .into_iter()
            .chain(assembly_due)
            .chain(picture.deadline())
            .chain(repair_due)
            .chain(request_due)
            .min();
        let scan_wake = link.scan_wake();
        tokio::select! {
        biased;
        woke=media_wake(start+Duration::from_micros(next.unwrap_or(0))),if next.is_some()=>{
            let now=woke.saturating_duration_since(start).as_micros() as u64;
            let picture_due=picture.deadline();
            let expired=assembly.expire(now);
            if expired || picture.expire(now){
                let due=if expired{assembly_due}else{picture_due};
                log::info!(target:crate::diagnostics::TARGET,"video_recovery cause={} deadline_late_us={}",if expired{"reassembly_deadline"}else{"subframe_deadline"},now.saturating_sub(due.unwrap_or(now)));
                picture=Default::default();assembly.require_keyframe();want_idr=true;
            }
            let previous_check=last_repair_check;
            let (mut missing,mut missing_count)=assembly.poll_repair(now,repair_due,&mut last_repair_check);
            // After a reset a partial retransmission can expose an already ACKed
            // hole. Never send an impossible NACK or discard the ACK history.
            if missing_count!=0 && Feedback::conflicting_nacks(ack,&missing[..usize::from(missing_count)]) {
                log::warn!(target:crate::diagnostics::TARGET,"video_recovery cause=conflicting_feedback");
                assembly.require_keyframe();
                picture=Default::default();
                want_idr=true;
                missing_count=0;
                missing=[0;8];
            }
            let request=((want_idr && assembly.needs_keyframe()) || refresh.pending()) && (last_request==0 || now>=timing.retry_at(last_request,newest_at));
            let eligible=FlightNacks::eligible(&assembly,&picture,request,ack);
            flight_nacks.wifi=link.wifi(now);
            if !eligible {
                flight_nacks.last=None;
            } else if flight_nacks.fold(&missing[..usize::from(missing_count)],now,repair_due,||services.repair_path()){
                missing_count=0;
                missing=[0;8];
                last_repair_check=previous_check;
                timing.folded_nacks+=1;
            }
            // Protect all IDR chunks, including continuations without the key flag.
            if !request && missing_count==8 && !picture.pending_key(){
                assembly.observe_burst(now,services.repair_path());
            }
            if cadence.due().is_none() && !request && missing_count==0 {continue;}
            let body=if request && recovery.request_full(){vec![AV1_FULL_IDR]}else if ack.newest.is_none(){vec![1]}else{
                let signal = link.report(now);
                if let Some(reading) = signal {
                    timing.scan.observe(now, reading);
                }
                // eligible excludes both assembly.assembling_key() and picture.pending_key().
                let retry = eligible && want_idr && assembly.needs_keyframe()
                    && !recovery.waiting && missing_count == 0 && timing.scan.take(now,last_request,newest_at);
                Feedback{ack,delay_us:now.saturating_sub(newest_at).min(100_000) as u32,request_idr:request || retry,missing,missing_count}.encode_with(signal).context(MediaStage("feedback_encode"))?
            };
            Header {
                channel: Channel::Feedback,
                keyframe: false,
                sequence,
                frame: 0,
                part: 0,
                parts: 1,
                timestamp_us: 0,
                generation: 0,
                budget_10ms: 0,
            }
            .encode(&body, &mut feedback).context(MediaStage("feedback_header"))?;
            let sent=crate::deadline::send(connection,&feedback,Instant::now()+Duration::from_millis(20)).await.context(MediaStage("feedback_write"))?;
            sequence = sequence.wrapping_add(1);
            if sent && ack.newest.is_some() && !request && missing_count>0 {
                assembly.note_nack(&missing[..usize::from(missing_count)]);
                timing.nack_reports+=1;
                timing.short_reports+=u64::from((2..8).contains(&missing_count));
                timing.full_reports+=u64::from(missing_count==8);
            }
            if sent && eligible && missing_count>0 {
                flight_nacks.sent(&missing[..usize::from(missing_count)],start.elapsed().as_micros() as u64);
            }
            cadence.sent();if request {last_request=now;refresh.sent();}
        }
        _=async { if let Some(wake) = scan_wake { wake.notified().await; } },if scan_wake.is_some()=>{
            let now=start.elapsed().as_micros() as u64;
            // Never fabricate an ACK, send stale timing or wake the encoder.
            // Coalesce with any pending regular feedback on the same connection.
            if link.pending_start(now, ack.newest.map(|_|newest_at)) {
                cadence.force(now);
                log::info!(target:crate::diagnostics::TARGET,"wifi_scan feedback=expedited");
            }
        }
        _=async {if let Some(panel)=&damage_panel{panel.av1_resync.notified().await;}},if damage_panel.is_some()=>{
            picture=Default::default();
            assembly.require_keyframe();
            want_idr=true;
            cadence.force(start.elapsed().as_micros() as u64);
            log::info!(target:crate::diagnostics::TARGET,"av1_recovery=startup_queue_ready");
        }
        _=async {if let Some(panel)=&damage_panel{panel.av1_damage.notified().await;}},if damage_panel.is_some()=>{
            let split=damage_panel.as_ref().is_some_and(|p|p.split_picture.load(Ordering::Relaxed));
            let major=damage_panel.as_ref().is_some_and(|p|p.av1_major_damage.swap(false,Ordering::AcqRel));
            recovery.decoder_damage(split,major);
            picture=Default::default();
            assembly.require_keyframe();
            want_idr=true;
            cadence.force(start.elapsed().as_micros() as u64);
            log::warn!(target:crate::diagnostics::TARGET,"av1_recovery=decoder_damage split={split} major={major} retry_split={}",recovery.retry_split);
        }
        _=&mut clipboard=>unreachable!(),
        result=&mut controls=>return result.inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"session_error=controls")),
        received=connection.read(&mut packet,None)=>{
        let length = received.inspect_err(|e|crate::diagnostics::transport_error("client_read",e))?;
        if length>usize::from(datagram) {
            return Err(anyhow::anyhow!("peer exceeded negotiated datagram limit").context(MediaStage("datagram_limit")));
        }
        let (header, payload) = Header::decode(&packet[..length]).inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"session_error=media_header"))?;
        let now=start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if header.channel==Channel::Clipboard{let _=clip_tx.try_send((header.sequence,payload.to_vec()));continue;}
        if matches!(header.channel,Channel::Control|Channel::Audio|Channel::Cursor){services.receive(header,payload).inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"session_error=side_channel channel={:?}",header.channel))?;continue;}
        if !matches!(header.channel,Channel::Video|Channel::Parity) {
            return Err(anyhow::anyhow!("unexpected video channel").context(MediaStage("video_channel")));
        }
        if first_packet && header.channel==Channel::Video {
            log::info!(target:crate::diagnostics::TARGET,"first_video_datagram parts={} keyframe={} budget_ms={}",header.parts,header.keyframe,u64::from(header.budget_10ms)*10);first_packet=false;
        }
        if header.channel==Channel::Video && timing.observe_packet(&mut ack,header.sequence){
            timing.video(header.generation,header.frame,now);
            if ack.newest==Some(header.sequence){newest_at=now;}
            cadence.packet(now);
            if ack.previous&3==1 && header.part>=2 {
                if cfg!(windows) && !header.keyframe && !picture.pending_key() && !assembly.assembling_key() {
                    cadence.gap(now);
                } else {cadence.force(now);}
            }
        }
        assembly.wifi=link.wifi(now);
        assembly.scan_watch=timing.scan.window.covers(now);
        assembly.scan_stall=timing.scan.impaired(now);
        assembly.key_continuation=(assembly.scan_watch || assembly.scan_stall) && picture.pending_key();
        assembly.push_with_path(header,payload,now,|| {
            services.repair_path()
        }).inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"session_error=reassembly"))?;
        if header.keyframe || assembly.needs_keyframe() {
            retire_orphan(&mut picture,&assembly);
        }
        for sequence in assembly.take_recovered(){
            timing.repaired_by_fec+=1;
            link.recovered=link.recovered.saturating_add(1);
            if ack.observe(sequence){if ack.newest==Some(sequence){newest_at=now;}cadence.force(now);}
            if let Some(panel)=&services.panel{panel.recovered.fetch_add(1,Ordering::Relaxed);}
        }
        while let Some((complete,unit_start))=assembly.ready_timed(){
            let unit_us=now.saturating_sub(unit_start);
            timing.assembly_peak=timing.assembly_peak.max(unit_us);
            let final_unit=complete.header.frame;
            let after_encode=crate::subframe::completed_split(&complete.bytes);
            let (complete,split)=match picture.push_codec(complete,now,av1){Ok(Some(value))=>value,Ok(None)=>continue,Err(_)=>{picture=Default::default();assembly.require_keyframe();want_idr=true;cadence.force(now);break;}};
            if let Some(panel)=&services.panel{if panel.split_picture.load(Ordering::Relaxed)!=split || panel.split_after_encode.load(Ordering::Relaxed)!=after_encode {log::info!(target:crate::diagnostics::TARGET,"video_split={split} after_encode={after_encode}");}panel.split_picture.store(split,Ordering::Relaxed);panel.split_after_encode.store(after_encode,Ordering::Relaxed);}
            let mut header=complete.header;
            let (time,secondary)=crate::control::split_stamp(header.timestamp_us);
            header.timestamp_us=time;
            sink.select_display(secondary)?;
            if let Some((source_gap,arrival_gap))=timing.picture(header.generation,header.timestamp_us,now){
                let event=if av1 {"av1_picture_gap"}else{"video_picture_gap"};
                log::info!(target:crate::diagnostics::TARGET,"{event} frame={} source_interval_us={source_gap} assembled_interval_us={arrival_gap} final_unit_assembly_us={unit_us} split={split} codec={codec:?} final_unit={final_unit}",header.frame);
            }
            if timing.delayed_picture && link.wifi(now) {
                if let Some(panel)=&services.panel {
                    if let Ok(mut clock)=panel.playout.try_lock() { clock.expedite(header.timestamp_us,std::time::Instant::now()); }
                }
            }
            if generation.is_some_and(|previous|previous!=header.generation){refresh=DisplayRefresh::default();sink.configuration_changed();}
            generation=Some(header.generation);
            let accepted=if recovery.skip(split,header.keyframe){false}else{
                let result=sink.frame_timed(&complete.bytes,header.timestamp_us).await;
                if av1 && refresh.observe(secondary, header.generation, &result) {
                    cadence.force(now);
                    continue;
                }
                recovery.accept(result,split,header.keyframe).inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"session_error=video_sink"))?
            };
            if first_frame{log::info!(target:crate::diagnostics::TARGET,"first_assembled_frame bytes={} keyframe={} sink_accepted={accepted}",complete.bytes.len(),header.keyframe);first_frame=false;}
            if accepted && header.keyframe{want_idr=false;timing.scan.stalled=None;}
            if !accepted || sink.request_idr(){
                log::info!(target:crate::diagnostics::TARGET,"video_recovery cause={}",if accepted{"decoder_request"}else{"sink_rejected"});
                assembly.require_keyframe();want_idr=true;cadence.force(now);break;
            }
        }
        if assembly.scan_watch || assembly.scan_stall {assembly.key_continuation=picture.pending_key();}
        if assembly.needs_keyframe() && !want_idr {want_idr=true;cadence.force(now);}

        }
        }
    }
}
