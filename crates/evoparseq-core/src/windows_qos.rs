//! Mark only the nominated UDP transport, never an ICE probe or a relay's
//! virtual peer address. TURN TCP and TLS own their flow in TurnStream.
use super::{Agent, Arc, CandidateType};
use std::{net::SocketAddr, sync::OnceLock};
use webrtc_ice::{candidate::Candidate, socket_qos::Flow};

pub(crate) fn observe() {
    webrtc_ice::socket_qos::observe(|transport, status| {
        log::info!(target: crate::diagnostics::TARGET,
            "qwave route={transport} applied={} dscp={:?} l2={:?} error={:?}",
            status.applied,status.configured_dscp,status.configured_l2,status.error);
    });
}

pub(super) fn install(agent: &Agent) {
    agent.on_selected_candidate_pair_change(handler());
}

struct Selection {
    local: std::sync::Weak<dyn Candidate + Send + Sync>,
    peer: SocketAddr,
    flow: Arc<OnceLock<Flow>>,
}

fn handler() -> webrtc_ice::agent::OnSelectedCandidatePairChangeHdlrFn {
    let mut active: Option<Selection> = None;
    Box::new(move |local, remote| {
        let peer = remote.addr();
        let candidate = Arc::downgrade(local);
        if active.as_ref().is_some_and(|previous| {
            previous.local.ptr_eq(&candidate)
                && previous.peer == peer
                && previous.flow.get().is_some()
        }) {
            return Box::pin(async {});
        }
        // A registration is specific to its socket and destination. Keeping
        // a stale one cannot prioritize the new pair, even if marking fails.
        let slot = Arc::new(OnceLock::new());
        active = Some(Selection {
            local: candidate,
            peer,
            flow: slot.clone(),
        });
        let local = local.clone();
        Box::pin(async move {
            match mark(local, peer).await {
                // Flow::report already sent the Windows result to observe().
                Ok(Some(flow)) if flow.status.applied => {
                    let _ = slot.set(flow);
                }
                Ok(Some(_)) => {}
                Ok(None) => log::info!(target:crate::diagnostics::TARGET,"qwave owner=turn_stream"),
                Err(reason) => {
                    log::info!(target:crate::diagnostics::TARGET,"qwave applied=false reason={reason}")
                }
            }
        })
    })
}

async fn mark(
    local: Arc<dyn Candidate + Send + Sync>,
    peer: SocketAddr,
) -> Result<Option<Flow>, &'static str> {
    let (conn, destination, route) = if local.candidate_type() == CandidateType::Relay {
        match local.relay_protocol().as_str() {
            "tcp" | "tls" => return Ok(None),
            "udp" => {}
            _ => return Err("unknown_relay_transport"),
        }
        let (conn, server) = local
            .qos_relay()
            .ok_or("missing_relay")?
            .qos_transport()
            .await
            .ok_or("missing_server")?;
        (conn, server, "TURN/UDP")
    } else {
        (
            local.get_conn().ok_or("missing_socket")?.clone(),
            peer,
            "direct/UDP",
        )
    };
    // The pair-change task is separate from connectivity checks and media.
    tokio::task::spawn_blocking(move || {
        let socket = conn
            .as_any()
            .downcast_ref::<tokio::net::UdpSocket>()
            .ok_or("unsupported_socket")?;
        Ok(Some(Flow::udp(socket, destination, route)))
    })
    .await
    .map_err(|_| "worker_failed")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc_ice::candidate::{
        candidate_base::CandidateBaseConfig, candidate_host::CandidateHostConfig,
    };

    #[tokio::test]
    async fn nomination_preserves_unconnected_datagram_io() {
        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = socket.local_addr().unwrap();
        let make = |connected: bool| {
            CandidateHostConfig {
                base_config: CandidateBaseConfig {
                    network: "udp".into(),
                    address: addr.ip().to_string(),
                    port: addr.port(),
                    conn: if connected {
                        Some(socket.clone())
                    } else {
                        None
                    },
                    ..Default::default()
                },
                ..Default::default()
            }
            .new_candidate_host()
            .unwrap()
        };
        assert_eq!(
            mark(Arc::new(make(false)), addr).await.unwrap_err(),
            "missing_socket"
        );
        let flow = mark(Arc::new(make(true)), addr).await.unwrap().unwrap();
        assert!(flow.status.requested);
        assert!(flow.status.applied || flow.status.error.is_some());
        assert!(socket.peer_addr().is_err());
        drop(flow);
        observe();
        let mut selected = handler();
        let local: Arc<dyn Candidate + Send + Sync> = Arc::new(make(true));
        let missing: Arc<dyn Candidate + Send + Sync> = Arc::new(make(false));
        selected(&local, &missing).await;
        selected(&local, &missing).await;
        selected(&missing, &local).await;
        assert!(socket.peer_addr().is_err());
        assert_eq!(socket.send_to(b"q", addr).await.unwrap(), 1);
    }
}
