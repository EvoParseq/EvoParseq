//! Real one-sided TURN allocations on loopback. Synthetic TLS trust is confined
//! to a child test process, using rustls-native-certs' supported SSL_CERT_FILE.
use super::*;
use anyhow::Context;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
};
#[test]
fn one_sided_turn_carriers_run_in_an_isolated_certificate_process() {
    let directory = std::env::temp_dir().join(format!(
        "evoparseq-turn-{}",
        crate::signaling::session_id().unwrap()
    ));
    std::fs::create_dir(&directory).unwrap();
    let certificate =
        rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    std::fs::write(directory.join("cert.pem"), certificate.cert.pem()).unwrap();
    std::fs::write(directory.join("cert.der"), certificate.cert.der()).unwrap();
    std::fs::write(
        directory.join("key.der"),
        certificate.key_pair.serialize_der(),
    )
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "transport::turn_tests::isolated_turn_carrier_child",
            "--nocapture",
        ])
        .env("EVOPARSEQ_TURN_FIXTURE", &directory)
        .env("SSL_CERT_FILE", directory.join("cert.pem"))
        .env_remove("SSL_CERT_DIR")
        .output()
        .unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("authenticated_fixture_carriers=3"));
}
struct Auth;
impl turn::auth::AuthHandler for Auth {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        _: SocketAddr,
    ) -> std::result::Result<Vec<u8>, turn::Error> {
        if username == "fixture-user" && realm == "evoparseq-fixture" {
            Ok(turn::auth::generate_auth_key(
                username,
                realm,
                "fixture-password",
            ))
        } else {
            Err(turn::Error::ErrNoPermission)
        }
    }
}
trait Io: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> Io for T {}
async fn bridge(stream: Box<dyn Io>, upstream: SocketAddr) -> Result<()> {
    let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    udp.connect(upstream).await?;
    let (reader, writer) = tokio::io::split(stream);
    tokio::select! { result=forward_in(reader,udp.clone())=>result,result=forward_out(writer,udp)=>result }
}
async fn forward_in(
    mut reader: tokio::io::ReadHalf<Box<dyn Io>>,
    sender: Arc<UdpSocket>,
) -> Result<()> {
    loop {
        let mut header = [0; 4];
        reader.read_exact(&mut header).await?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let channel = header[0] >> 6 == 1;
        let size = if channel {
            4 + length
        } else {
            ensure!(header[0] >> 6 == 0, "bad fixture stream frame");
            20 + length
        };
        let padding = if channel { (4 - size % 4) % 4 } else { 0 };
        let mut frame = vec![0; size + padding];
        frame[..4].copy_from_slice(&header);
        reader.read_exact(&mut frame[4..]).await?;
        sender.send(&frame[..size]).await?;
    }
}
async fn forward_out(
    mut writer: tokio::io::WriteHalf<Box<dyn Io>>,
    udp: Arc<UdpSocket>,
) -> Result<()> {
    let mut buffer = vec![0; 65536];
    loop {
        let n = udp.recv(&mut buffer).await?;
        writer.write_all(&buffer[..n]).await?;
        if buffer[0] >> 6 == 1 {
            let padding = (4 - n % 4) % 4;
            writer.write_all(&[0; 3][..padding]).await?;
        }
        writer.flush().await?;
    }
}
async fn stream_listener(
    upstream: SocketAddr,
    certificate: Option<Arc<rustls::ServerConfig>>,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let worker = tokio::spawn(async move {
        let mut children = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                result=listener.accept()=>{
                    let Ok((tcp,_))=result else {break};let certificate=certificate.clone();
                    children.spawn(async move {
                        let stream:Box<dyn Io>=if let Some(certificate)=certificate {match tokio_rustls::TlsAcceptor::from(certificate).accept(tcp).await {Ok(stream)=>Box::new(stream),Err(_)=>return}} else {Box::new(tcp)};
                        let _=bridge(stream,upstream).await;
                    });
                },
                _=children.join_next(),if !children.is_empty()=>{},
            }
        }
    });
    Ok((address, worker))
}
async fn exercise_carrier(directory: &Path, attempt: Attempt) -> Result<()> {
    let conn = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let address = conn.local_addr()?;
    let server = turn::server::Server::new(turn::server::config::ServerConfig {
        conn_configs: vec![turn::server::config::ConnConfig {
            conn,
            relay_addr_generator: Box::new(
                turn::relay::relay_static::RelayAddressGeneratorStatic {
                    relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    address: "127.0.0.1".into(),
                    net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
                },
            ),
        }],
        realm: "evoparseq-fixture".into(),
        auth_handler: Arc::new(Auth),
        channel_bind_timeout: Duration::ZERO,
        alloc_close_notify: None,
    })
    .await?;
    let cert =
        rustls::pki_types::CertificateDer::from(tokio::fs::read(directory.join("cert.der")).await?);
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        tokio::fs::read(directory.join("key.der")).await?,
    ));
    let tls = Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)?,
    );
    let (tcp, tcp_worker) = stream_listener(address, None).await?;
    let (tls, tls_worker) = stream_listener(address, Some(tls)).await?;
    let url = match attempt {
        Attempt::TurnUdp => format!("turn:127.0.0.1:{}?transport=udp", address.port()),
        Attempt::TurnTcp => format!("turn:127.0.0.1:{}?transport=tcp", tcp.port()),
        Attempt::TurnTls => format!("turns:127.0.0.1:{}?transport=tcp", tls.port()),
        Attempt::Direct | Attempt::Tailcat => unreachable!(),
    };
    let mut url = Url::parse_url(&url)?;
    url.username = "fixture-user".into();
    url.password = "fixture-password".into();
    let mut client =
        Endpoint::configured(vec![url], vec![CandidateType::Relay], true, false).await?;
    // The automatic path can finish allocating UDP before the fallback
    // receives its own offer. No remote candidates or peer pin are set yet.
    let standby = if attempt == Attempt::TurnUdp {
        let mut g = client.start_gathering()?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while g.snapshot().candidates.is_empty() {
                g.changed().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(client.selected_route().is_none());
        Some(g)
    } else {
        None
    };
    let mut host = Endpoint::new(Attempt::Direct, None, true).await?;
    let a = crate::secure::Identity::generate();
    let b = crate::secure::Identity::generate();
    let ap = crate::secure::Peer::parse(&a.public.to_string())?;
    let bp = crate::secure::Peer::parse(&b.public.to_string())?;
    client.secure(Some(&Arc::new(crate::signaling::Protection {
        identity: a.into(),
        peer: bp,
    })))?;
    host.secure(Some(&Arc::new(crate::signaling::Protection {
        identity: b.into(),
        peer: ap,
    })))?;
    let (cd, hd) = tokio::try_join!(
        async {
            if let Some(mut g) = standby {
                return g.initial(&client).await;
            }
            client
                .description()
                .await
                .with_context(|| format!("{attempt:?} receiver candidates"))
        },
        async {
            host.description()
                .await
                .with_context(|| format!("{attempt:?} host candidates"))
        },
    )?;
    let (cc, hc) = tokio::try_join!(client.establish(&hd, true), host.establish(&cd, false))?;
    client.require_receiver_route(attempt)?;
    ensure!(
        client.selected_route() == Some("TURN"),
        "fixture did not select a relay"
    );
    ensure!(
        host.agent
            .get_selected_candidate_pair()
            .unwrap()
            .local
            .candidate_type()
            != CandidateType::Relay,
        "host unexpectedly allocated TURN"
    );
    let payload = b"\x00\x00\x00\x01\x65evoparseq-turn-fixture";
    hc.write(payload, Some(Duration::from_secs(2))).await?;
    let mut received = [0; 128];
    let n = cc.read(&mut received, Some(Duration::from_secs(2))).await?;
    ensure!(
        &received[..n] == payload,
        "TURN altered authenticated video fixture bytes"
    );
    assert!(client.require_receiver_route(Attempt::Direct).is_err());
    assert!(host.require_receiver_route(attempt).is_err());
    cc.close().await?;
    hc.close().await?;
    client.close().await;
    host.close().await;
    tcp_worker.abort();
    tls_worker.abort();
    server.close().await?;

    Ok(())
}
async fn exercise(directory: &Path) -> Result<()> {
    // Each carrier owns its server. On Windows, late ICMP port-unreachable
    // responses from a closed prior bridge can terminate that UDP server.
    for attempt in [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls] {
        exercise_carrier(directory, attempt).await?;
    }
    println!("authenticated_fixture_carriers=3");
    Ok(())
}
#[tokio::test]
async fn isolated_turn_carrier_child() -> Result<()> {
    let Some(directory) = std::env::var_os("EVOPARSEQ_TURN_FIXTURE") else {
        return Ok(());
    };
    tokio::time::timeout(Duration::from_secs(40), exercise(Path::new(&directory))).await??;
    Ok(())
}
