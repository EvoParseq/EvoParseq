//! Anonymous inherited pipes carry only a temporary capability and DTLS datagrams.
//! The child never sees EvoParseq credentials, plaintext media or input.
use super::{Datagram, MTU};
use anyhow::{ensure, Result};
use std::io::{Read, Write};

fn put(out: &mut impl Write, bytes: &[u8]) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= 4096,
        "invalid Tailcat record"
    );
    out.write_all(&(bytes.len() as u16).to_be_bytes())?;
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}
// Same wire format as the startup records, with no second payload copy.
fn put_packet(out: &mut impl Write, packet: &mut Datagram) -> Result<()> {
    ensure!((1..=MTU).contains(&packet.size), "invalid Tailcat datagram");
    packet.bytes[..2].copy_from_slice(&(packet.size as u16).to_be_bytes());
    out.write_all(&packet.bytes[..2 + packet.size])?;
    out.flush()?;
    Ok(())
}

#[cfg(any(test, windows))]
#[derive(Default)]
struct PipeTiming {
    count: u32,
    peak_us: u128,
    slow: u32,
}
impl PipeTiming {
    fn record(&mut self, elapsed: std::time::Duration) {
        self.count += 1;
        self.peak_us = self.peak_us.max(elapsed.as_micros());
        self.slow += u32::from(elapsed.as_millis() >= 10);
        if self.count == 4096 {
            log::info!(target:crate::diagnostics::TARGET,"tailcat_pipe_writes={} peak_us={} over_budget={}",self.count,self.peak_us,self.slow);
            *self = Self::default();
        }
    }
}

fn get(input: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut size = [0; 2];
    input.read_exact(&mut size)?;
    let len = usize::from(u16::from_be_bytes(size));
    ensure!(len > 0 && len <= buf.len(), "invalid Tailcat record length");
    input.read_exact(&mut buf[..len])?;
    Ok(len)
}
fn reader(mut input: impl Read, tx: tokio::sync::mpsc::Sender<Datagram>) -> Result<()> {
    while !tx.is_closed() {
        let mut packet = Datagram {
            bytes: [0; MTU + 2],
            size: 0,
        };
        packet.size = get(&mut input, &mut packet.bytes[2..])?;
        if tx.blocking_send(packet).is_err() {
            break;
        }
    }
    Ok(())
}
fn ready<R: Read>(mut input: R) -> Result<(String, R)> {
    let mut buf = [0; 4096];
    let len = get(&mut input, &mut buf)?;
    ensure!(
        buf[..len].iter().all(u8::is_ascii_graphic),
        "invalid Tailcat address"
    );
    Ok((String::from_utf8(buf[..len].to_vec())?, input))
}
#[cfg(all(windows, feature = "host-capture"))]
pub fn run() -> Result<()> {
    use std::io::IsTerminal;
    ensure!(
        !std::io::stdout().is_terminal() && !std::io::stdin().is_terminal(),
        "pipe required"
    );
    let mut input = std::io::stdin().lock();
    let mut command = [0; 4];
    input.read_exact(&mut command)?;
    ensure!(&command == b"EPT1", "bad helper handshake");
    let mut output = std::io::stdout().lock();
    let (listener, address) = super::Listener::bind(super::load()?)?;
    put(&mut output, address.as_bytes())?;
    // Only start the accept deadline after authenticated signaling completes.
    input.read_exact(&mut command)?;
    ensure!(&command == b"EPT2", "bad helper handshake");
    let flow = std::sync::Arc::new(listener.accept_one()?);
    put(&mut output, b"OK")?;
    drop(output);
    let read = flow.clone();
    std::thread::Builder::new()
        .name("tailcat-pipe".into())
        .spawn(move || {
            let mut out = std::io::stdout().lock();
            let _ = read.pump(|| true, |mut packet| put_packet(&mut out, &mut packet));
            // A dead UDP reader must close both pipes even when stdin is idle.
            std::process::exit(1)
        })?;
    let mut deadline = super::WriteDeadline::default();
    let mut buf = [0; MTU];
    loop {
        let len = get(&mut input, &mut buf)?;
        flow.send(&buf[..len], &mut deadline)?;
    }
}

#[cfg(all(windows, any(feature = "host-capture", test)))]
mod parent {
    use super::super::Socket;
    use super::*;
    use anyhow::Context;
    use std::{
        os::windows::process::CommandExt,
        process::{Child, ChildStdin, ChildStdout, Command, Stdio},
        sync::Arc,
        time::Duration,
    };
    pub(crate) struct Guard(pub Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            match self.0.try_wait() {
                Ok(Some(status)) => {
                    log::warn!(target:crate::diagnostics::TARGET,"tailcat_helper_exit={:?}",status.code())
                }
                _ => {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
    }
    pub(crate) struct Pending(Guard, ChildStdin, ChildStdout);
    impl Pending {
        #[cfg(not(test))]
        pub(crate) async fn start() -> Result<(Self, String)> {
            Self::launch(Command::new(std::env::current_exe()?).arg("--tailcat-udp-worker")).await
        }
        pub(super) async fn launch(command: &mut Command) -> Result<(Self, String)> {
            let mut child = Guard(
                command
                    .creation_flags(0x08000000)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()?,
            );
            let mut tx = child.0.stdin.take().context("missing Tailcat input")?;
            let rx = child.0.stdout.take().context("missing Tailcat output")?;
            log::info!(target:crate::diagnostics::TARGET,"tailcat_helper=starting");
            let (address, tx, rx) = tokio::time::timeout(
                Duration::from_secs(9),
                tokio::task::spawn_blocking(move || -> Result<_> {
                    tx.write_all(b"EPT1")?;
                    let (address, rx) = ready(rx)?;
                    Ok((address, tx, rx))
                }),
            )
            .await???;
            log::info!(target:crate::diagnostics::TARGET,"tailcat_helper=listening");
            Ok((Self(child, tx, rx), address))
        }
        pub(crate) async fn accept(self) -> Result<Arc<Socket>> {
            let Self(child, mut tx, mut rx) = self;
            let (mut tx, rx) = tokio::time::timeout(
                Duration::from_secs(9),
                tokio::task::spawn_blocking(move || -> Result<_> {
                    tx.write_all(b"EPT2")?;
                    let mut ack = [0; 2];
                    ensure!(
                        get(&mut rx, &mut ack)? == 2 && &ack == b"OK",
                        "Tailcat accept failed"
                    );
                    Ok((tx, rx))
                }),
            )
            .await???;
            let mut timing = PipeTiming::default();
            let socket = Socket::workers(
                true,
                None,
                move |queue| reader(rx, queue),
                move |packet| {
                    let start = std::time::Instant::now();
                    put_packet(&mut tx, packet)?;
                    timing.record(start.elapsed());
                    Ok(())
                },
            )?;
            socket.child.lock().unwrap().replace(child);
            log::info!(target:crate::diagnostics::TARGET,"tailcat_helper=accepted");
            Ok(socket)
        }
    }
}
#[cfg(all(windows, any(feature = "host-capture", test)))]
pub(crate) use parent::Guard;
#[cfg(all(windows, feature = "host-capture", not(test)))]
pub(crate) use parent::Pending;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(windows)]
    fn helper_uses_private_pipes_and_survives_peer_exit() -> Result<()> {
        use std::process::Command;
        use webrtc_util::Conn;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(async {
                let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                    .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
                let helper = r#"
$ErrorActionPreference='Stop'
$r=[IO.BinaryReader]::new([Console]::OpenStandardInput())
$w=[Console]::OpenStandardOutput()
if ([Text.Encoding]::ASCII.GetString($r.ReadBytes(4)) -ne 'EPT1'){exit 3}
$w.Write([byte[]](0,4,116,101,115,116),0,6)
$w.Flush()
if ([Text.Encoding]::ASCII.GetString($r.ReadBytes(4)) -ne 'EPT2'){exit 4}
$w.Write([byte[]](0,2,79,75),0,4)
$w.Flush()
$w.Write($r.ReadBytes(6),0,6)
$w.Flush()
"#;
                let args = ["-NoProfile", "-NonInteractive", "-Command"];
                let (pending, addr) =
                    parent::Pending::launch(Command::new(&shell).args(args).arg(helper)).await?;
                assert_eq!(addr, "test");
                let socket = pending.accept().await?;
                socket.send(b"dtls").await?;
                let mut buf = [0; MTU];
                let n =
                    tokio::time::timeout(std::time::Duration::from_secs(3), socket.recv(&mut buf))
                        .await??;
                assert_eq!(&buf[..n], b"dtls");
                assert!(tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    socket.recv(&mut buf)
                )
                .await?
                .is_err());
                socket.close().await?;
                let error = parent::Pending::launch(Command::new(&shell).args(args).arg("exit 2"))
                    .await
                    .err()
                    .expect("expected helper EOF");
                let kind = error.downcast_ref::<std::io::Error>().unwrap().kind();
                assert!(matches!(
                    kind,
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
                ));
                Ok(())
            })
    }
    #[test]
    fn pipe_timing_tracks_deadline_and_resets() {
        let mut timing = PipeTiming::default();
        for _ in 0..4094 {
            timing.record(std::time::Duration::from_micros(80));
        }
        timing.record(std::time::Duration::from_millis(10));
        assert_eq!((timing.slow, timing.peak_us), (1, 10000));
        timing.record(std::time::Duration::ZERO);
        assert_eq!((timing.count, timing.slow, timing.peak_us), (0, 0, 0));
    }
    #[test]
    fn framing_round_trip_rejects_truncation_and_invalid_secrets() -> Result<()> {
        let mut data = vec![];
        put(&mut data, b"fixture")?;
        put(&mut data, b"first")?;
        let mut packet = Datagram {
            bytes: [7; MTU + 2],
            size: MTU,
        };
        put_packet(&mut data, &mut packet)?;
        packet.size = 0;
        assert!(put_packet(&mut data, &mut packet).is_err());
        let (address, rx) = ready(data.as_slice())?;
        assert_eq!(address, "fixture");
        let (tx, mut queue) = tokio::sync::mpsc::channel(2);
        assert!(reader(rx, tx).is_err());
        let first = queue.try_recv()?;
        assert_eq!(first.payload(), b"first");
        assert_eq!(queue.try_recv()?.payload(), &[7; MTU]);
        for bad in [&[0u8, 0][..], &[0, 2, 1], &[0, 1, 32], &[255, 255]] {
            assert!(ready(bad).is_err());
        }
        assert!(put(&mut data, &[]).is_err());
        assert!(put(&mut data, &[0; 4097]).is_err());
        Ok(())
    }
}
