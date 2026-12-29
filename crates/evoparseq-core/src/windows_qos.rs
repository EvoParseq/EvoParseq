//! Mark only the nominated UDP transport, never an ICE probe or a relay's
//! virtual peer address. TURN TCP and TLS own their flow in TurnStream.
use super::{Agent, Arc, CandidateType};
use std::{net::SocketAddr, sync::OnceLock};
use webrtc_ice::{candidate::Candidate, socket_qos::Flow};

pub(super) fn install(agent: &Agent) {
    let mut active = Arc::new(OnceLock::new());
    agent.on_selected_candidate_pair_change(Box::new(move |local, remote| {
        // A new selection retires the previous marking. A slow system call
        // from an old selection can never overwrite the new one.
        let slot = Arc::new(OnceLock::new());
        let old = std::mem::replace(&mut active, slot.clone());
        let local = local.clone();
        let peer = remote.addr();
        Box::pin(async move {
            let _ = slot.set(mark(local, peer).await);
            drop(old);
        })
    }));
}

async fn mark(local: Arc<dyn Candidate + Send + Sync>, peer: SocketAddr) -> Option<Flow> {
    let (conn, destination, route) = if local.candidate_type() == CandidateType::Relay {
        if local.relay_protocol() != "udp" {
            return None;
        }
        let (conn, server) = local.qos_relay()?.qos_transport().await?;
        (conn, server, "TURN/UDP")
    } else {
        (local.get_conn()?.clone(), peer, "direct/UDP")
    };
    // The pair-change task is separate from connectivity checks and media.
    tokio::task::spawn_blocking(move || {
        let socket = conn.as_any().downcast_ref::<tokio::net::UdpSocket>()?;
        Some(Flow::udp(socket, destination, route))
    })
    .await
    .ok()
    .flatten()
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
        assert!(mark(Arc::new(make(false)), addr).await.is_none());
        let flow = mark(Arc::new(make(true)), addr).await.unwrap();
        assert!(flow.status.requested);
        assert!(socket.peer_addr().is_err());
        drop(flow);
        assert_eq!(socket.send_to(b"q", addr).await.unwrap(), 1);
    }
}
