//! Prepare only the first authorized fallback. No relay candidates are sent
//! to the direct peer and no second Connect is sent until the plan advances.
use super::*;
use crate::transport::Gathering;

pub(super) struct Ready {
    pub endpoint: Endpoint,
    pub gathering: Gathering,
    expires: u64,
}
impl Ready {
    pub fn fresh(&self) -> bool {
        crate::signaling::unix_seconds().is_ok_and(|now| self.expires > now.saturating_add(60))
    }
    pub async fn close(self) {
        self.endpoint.close().await;
    }
}

pub(super) async fn discard(slot: &mut Option<Ready>) {
    if let Some(ready) = slot.take() {
        ready.close().await;
    }
}

async fn prepare(provider: &mut impl TurnProvider) -> Result<Ready> {
    // Fast LAN/VPN checks usually finish before any credential-service I/O.
    tokio::time::sleep(Duration::from_millis(120)).await;
    log::info!(target:crate::diagnostics::TARGET,"turn_prepare=started carrier=udp");
    let turn = provider.credentials(Attempt::TurnUdp).await?;
    let endpoint = Endpoint::new(Attempt::TurnUdp, Some(&turn), false).await?;
    let gathering = match endpoint.start_gathering() {
        Ok(g) => g,
        Err(e) => {
            endpoint.close().await;
            return Err(e);
        }
    };
    Ok(Ready {
        endpoint,
        gathering,
        expires: turn.expires,
    })
}

async fn alongside<T>(
    direct: impl std::future::Future<Output = Result<T>>,
    slot: &mut Option<Ready>,
    warm: impl std::future::Future<Output = Result<Ready>>,
) -> Result<T> {
    tokio::pin!(direct, warm);
    tokio::select! {
        biased;
        outcome=&mut direct=>{
            if outcome.as_ref().is_err_and(|e|e.is::<Unreachable>()){
                // The normal UDP attempt needs these credentials now. Continue
                // the same bounded request rather than issuing a duplicate.
                *slot=warm.await.ok();
            }
            outcome
        },
        result=&mut warm=>{
            match result{
                Ok(prepared)=>{
                    *slot=Some(prepared);
                    log::info!(target:crate::diagnostics::TARGET,"turn_prepare=gathering carrier=udp");
                }
                Err(_)=>log::info!(target:crate::diagnostics::TARGET,"turn_prepare=unavailable carrier=udp"),
            }
            direct.await
        }
    }
}

pub(super) async fn connect<T>(
    direct: impl std::future::Future<Output = Result<T>>,
    slot: &mut Option<Ready>,
    provider: &mut impl TurnProvider,
    plan: &Plan,
) -> Result<T> {
    if plan.current() == Some(Attempt::Direct) && plan.allows(Attempt::TurnUdp) {
        alongside(direct, slot, prepare(provider)).await
    } else {
        direct.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::Mode;
    use std::cell::Cell;
    struct Fixture(Cell<usize>);
    impl TurnProvider for Fixture {
        fn available(&self) -> bool {
            true
        }
        async fn credentials(&mut self, attempt: Attempt) -> Result<Turn> {
            assert_eq!(attempt, Attempt::TurnUdp);
            self.0.set(self.0.get() + 1);
            bail!("isolated service not available")
        }
    }
    #[tokio::test(start_paused = true)]
    async fn fast_direct_and_forced_modes_never_call_the_provider() {
        let mut provider = Fixture(Cell::new(0));
        let mut slot = None;
        for mode in [
            Mode::Automatic,
            Mode::DirectOnly,
            Mode::TurnUdpOnly,
            Mode::TurnTcpOnly,
            Mode::TurnTlsOnly,
        ] {
            let plan = Plan::new(mode, true).unwrap();
            let slow = mode != Mode::Automatic;
            let result = connect(
                async {
                    if slow {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    Ok(42)
                },
                &mut slot,
                &mut provider,
                &plan,
            )
            .await
            .unwrap();
            assert_eq!(result, 42);
            assert_eq!(provider.0.get(), 0);
        }
        let plan = Plan::new(Mode::Automatic, true).unwrap();
        let result = connect(
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(43)
            },
            &mut slot,
            &mut provider,
            &plan,
        )
        .await
        .unwrap();
        assert_eq!(result, 43);
        assert_eq!(provider.0.get(), 1);
        assert!(slot.is_none());
    }
    async fn prepared() -> Result<Ready> {
        // Isolated fixture. Never contact an external relay or use production secrets.
        let endpoint = Endpoint::new(Attempt::Direct, None, true).await?;
        let gathering = endpoint.start_gathering()?;
        Ok(Ready {
            endpoint,
            gathering,
            expires: crate::signaling::unix_seconds()? + 3600,
        })
    }
    #[tokio::test]
    async fn preparation_never_selects_the_route() {
        let mut slot = None;
        let mut plan = Plan::new(Mode::Automatic, true).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let result = alongside(
            async {
                rx.await?;
                Ok(Attempt::Direct)
            },
            &mut slot,
            async {
                let ready = prepared().await?;
                let _ = tx.send(());
                Ok(ready)
            },
        )
        .await
        .unwrap();
        assert!(slot.as_ref().unwrap().fresh());
        assert_eq!(result, Attempt::Direct);
        plan.selected(result).unwrap();
        assert_eq!(plan.failed(Failure::Unreachable), None);
        discard(&mut slot).await;
        assert!(slot.is_none());
        let error = alongside(
            async { Err::<(), _>(Unreachable.into()) },
            &mut slot,
            prepared(),
        )
        .await
        .unwrap_err();
        assert!(error.is::<Unreachable>());
        let ready = slot.as_mut().unwrap();
        ready.expires = 0;
        assert!(!ready.fresh());
        discard(&mut slot).await;
        assert!(alongside(
            async { Err::<(), _>(anyhow::anyhow!("authentication")) },
            &mut slot,
            async { panic!("authentication cannot trigger relay") }
        )
        .await
        .is_err());
    }
}
