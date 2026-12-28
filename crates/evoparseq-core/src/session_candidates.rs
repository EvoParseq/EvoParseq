//! Full Trickle ICE on authenticated EvoParseq signaling v3. Complete ordered
//! snapshots tolerate Nostr duplication/reordering without repeating ICE adds.
#[cfg(any(feature = "host-capture", test))]
use crate::signaling::{Description, Inbox};
use crate::{
    candidate_exchange::{Remote, Snapshot},
    signaling::{Body, Signal},
    transport::{Endpoint, Gathering},
};
#[cfg(any(feature = "host-capture", test))]
use anyhow::bail;
use anyhow::Result;

pub(crate) struct Driver<'a> {
    pub endpoint: &'a Endpoint,
    pub mailbox: &'a mut crate::signaling::automatic::SessionInbox,
    pub gathering: Gathering,
    pub local: Snapshot,
    pub remote: Remote,
    pub session: &'a str,
}
impl Driver<'_> {
    pub async fn run(mut self) {
        if self.exchange().await.is_err() {
            log::warn!(target:crate::diagnostics::TARGET,"candidate_exchange=degraded");
        }
        // A signaling outage after authentication cannot terminate DTLS video.
        self.mailbox.maintain().await;
        std::future::pending::<()>().await;
    }
    async fn exchange(&mut self) -> Result<()> {
        loop {
            let latest = self.gathering.snapshot();
            latest.validate()?;
            if latest != self.local {
                self.mailbox
                    .local()
                    .send(&Signal::new(
                        self.session.into(),
                        Body::Candidates {
                            snapshot: latest.clone(),
                        },
                    )?)
                    .await?;
                self.local = latest;
            }
            if self.local.complete && self.remote.complete() {
                return Ok(());
            }
            tokio::select! {
                result=self.gathering.changed(),if !self.local.complete=>result?,
                message=self.mailbox.local().receive(Some(self.session)),if !self.remote.complete()=>{
                    if let Body::Candidates{snapshot}=message?.body {
                        let added=self.remote.accept(&snapshot)?;
                        self.endpoint.add_candidates(&snapshot.candidates[added])?;
                    }
                }
            }
        }
    }
}
#[cfg(any(feature = "host-capture", test))]
pub(crate) async fn answer(
    mailbox: &mut Inbox,
    offer: &Signal,
) -> Result<(Description, Option<Snapshot>)> {
    let id = &offer.session;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut pending: Option<Snapshot> = None;
        loop {
            match mailbox.receive(Some(id)).await?.body {
                Body::Answer { description } => return Ok((description, pending)),
                Body::Unavailable => return Err(crate::transport::Unreachable.into()),
                Body::Candidates { snapshot } => {
                    if pending.as_ref().is_none_or(|old| {
                        snapshot.candidates.len() > old.candidates.len()
                            || (snapshot.candidates.len() == old.candidates.len()
                                && snapshot.complete)
                    }) {
                        pending = Some(snapshot);
                    }
                }
                // The client may have sent its one liveness query while a
                // valid offer was still in flight. It must not abort ICE setup.
                Body::Discover => mailbox.reoffer(offer),
                _ => bail!("expected authenticated answer"),
            }
        }
    })
    .await?
}
