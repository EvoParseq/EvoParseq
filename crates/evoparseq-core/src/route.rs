//! Initial-route policy for the new host only. Does not touch client transports.
use anyhow::{ensure, Result};
/// Set only when packaging the two desktop test clients for PR #114.
pub const TAILCAT_TEST: bool = option_env!("EVOPARSEQ_TAILCAT_TEST").is_some();
pub(crate) const TAILCAT_ID: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Automatic,
    /// Explicit desktop override. Bypasses Cloudflare even with saved TURN credentials.
    DirectThenTailcat,
    TailcatOnly,
    DirectOnly,
    RelayOnly,
    TurnUdpOnly,
    TurnTcpOnly,
    TurnTlsOnly,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    Direct,
    TurnUdp,
    TurnTcp,
    TurnTls,
    Tailcat,
}
/// A remote peer-reflexive candidate can conceal the receiver's relay type.
/// Its requested carrier alone is not proof of the active route.
pub fn host_route_evidence(selected: Option<&'static str>, requested: Attempt) -> &'static str {
    match (selected, requested) {
        (Some("TURN"), _) => "TURN",
        (Some("Direct"), Attempt::Direct) => "Direct",
        _ => "Unknown",
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unreachable,
    Authentication,
    Protocol,
    Closed,
}

/// Authentication and protocol failures never trigger a route retry.
/// An established session cannot silently migrate to another route.
pub struct Plan {
    attempts: Vec<Attempt>,
    index: usize,
    established: bool,
}
impl Plan {
    pub fn new(mode: Mode, turn_available: bool) -> Result<Self> {
        if mode == Mode::TailcatOnly {
            return Ok(Self {
                attempts: vec![Attempt::Tailcat],
                index: 0,
                established: false,
            });
        }
        ensure!(
            matches!(
                mode,
                Mode::Automatic | Mode::DirectThenTailcat | Mode::DirectOnly
            ) || turn_available,
            "TURN credentials are required"
        );
        let mut attempts = Vec::with_capacity(4);
        if matches!(
            mode,
            Mode::Automatic | Mode::DirectThenTailcat | Mode::DirectOnly
        ) {
            attempts.push(Attempt::Direct);
        }
        if !matches!(mode, Mode::DirectOnly | Mode::DirectThenTailcat) && turn_available {
            match mode {
                Mode::TurnUdpOnly => attempts.push(Attempt::TurnUdp),
                Mode::TurnTcpOnly => attempts.push(Attempt::TurnTcp),
                Mode::TurnTlsOnly => attempts.push(Attempt::TurnTls),
                _ => attempts.extend([Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls]),
            }
        }
        if mode == Mode::DirectThenTailcat {
            attempts.push(Attempt::Tailcat);
        }
        Ok(Self {
            attempts,
            index: 0,
            established: false,
        })
    }
    pub fn current(&self) -> Option<Attempt> {
        self.attempts.get(self.index).copied()
    }
    pub fn allows(&self, attempt: Attempt) -> bool {
        self.attempts.contains(&attempt)
    }
    pub fn selected(&mut self, evidence: Attempt) -> Result<()> {
        ensure!(
            self.current() == Some(evidence) && !self.established,
            "route evidence does not match active attempt"
        );
        self.established = true;
        Ok(())
    }
    pub fn failed(&mut self, failure: Failure) -> Option<Attempt> {
        if self.established || failure != Failure::Unreachable {
            self.index = self.attempts.len();
        } else {
            self.index = self.index.saturating_add(1);
        }
        self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forced_tailcat_never_attempts_ice_or_turn() {
        for turn in [false, true] {
            let mut plan = Plan::new(Mode::TailcatOnly, turn).unwrap();
            assert_eq!(plan.current(), Some(Attempt::Tailcat));
            assert_eq!(plan.attempts, [Attempt::Tailcat]);
            assert_eq!(plan.failed(Failure::Unreachable), None);
        }
    }
    #[test]
    fn tailcat_is_opt_in_last_and_only_for_unreachable_routes() {
        for turn in [false, true] {
            let plain = Plan::new(Mode::Automatic, turn).unwrap();
            assert!(!plain.allows(Attempt::Tailcat));
            let mut plan = Plan::new(Mode::DirectThenTailcat, turn).unwrap();
            assert_eq!(plan.attempts, [Attempt::Direct, Attempt::Tailcat]);
            plan.failed(Failure::Unreachable);
            assert_eq!(plan.current(), Some(Attempt::Tailcat));
            assert_eq!(plan.failed(Failure::Unreachable), None);
            for why in [Failure::Authentication, Failure::Protocol, Failure::Closed] {
                assert_eq!(
                    Plan::new(Mode::DirectThenTailcat, turn)
                        .unwrap()
                        .failed(why),
                    None
                );
            }
        }
    }
    #[test]
    fn host_does_not_infer_direct_from_a_requested_relay_or_missing_pair() {
        for requested in [
            Attempt::Direct,
            Attempt::TurnUdp,
            Attempt::TurnTcp,
            Attempt::TurnTls,
        ] {
            assert_eq!(host_route_evidence(None, requested), "Unknown");
            assert_eq!(host_route_evidence(Some("TURN"), requested), "TURN");
            assert_eq!(
                host_route_evidence(Some("Direct"), requested),
                if requested == Attempt::Direct {
                    "Direct"
                } else {
                    "Unknown"
                }
            );
        }
    }
    #[test]
    fn fallback_is_explicit_bounded_and_only_for_initial_reachability() {
        for (mode, attempt) in [
            (Mode::TurnUdpOnly, Attempt::TurnUdp),
            (Mode::TurnTcpOnly, Attempt::TurnTcp),
            (Mode::TurnTlsOnly, Attempt::TurnTls),
        ] {
            assert!(Plan::new(mode, false).is_err());
            let mut plan = Plan::new(mode, true).unwrap();
            assert_eq!(plan.current(), Some(attempt));
            assert!(plan.allows(attempt));
            assert!(!plan.allows(Attempt::Direct));
            assert_eq!(plan.failed(Failure::Unreachable), None);
        }
        let mut p = Plan::new(Mode::Automatic, true).unwrap();
        assert_eq!(p.current(), Some(Attempt::Direct));
        for expected in [
            Some(Attempt::TurnUdp),
            Some(Attempt::TurnTcp),
            Some(Attempt::TurnTls),
            None,
            None,
        ] {
            assert_eq!(p.failed(Failure::Unreachable), expected);
        }
        for mode in [Mode::Automatic, Mode::DirectOnly] {
            let mut p = Plan::new(mode, false).unwrap();
            assert_eq!(p.current(), Some(Attempt::Direct));
            assert_eq!(p.failed(Failure::Unreachable), None);
        }
        let mut p = Plan::new(Mode::DirectOnly, true).unwrap();
        assert_eq!(p.failed(Failure::Unreachable), None);
        assert!(Plan::new(Mode::RelayOnly, false).is_err());
        let p = Plan::new(Mode::RelayOnly, true).unwrap();
        assert_eq!(p.current(), Some(Attempt::TurnUdp));
        for failure in [Failure::Authentication, Failure::Protocol, Failure::Closed] {
            let mut p = Plan::new(Mode::Automatic, true).unwrap();
            assert_eq!(p.failed(failure), None);
        }
        let mut p = Plan::new(Mode::Automatic, true).unwrap();
        assert!(p.selected(Attempt::TurnUdp).is_err());
        p.selected(Attempt::Direct).unwrap();
        assert!(p.selected(Attempt::Direct).is_err());
        assert_eq!(p.failed(Failure::Unreachable), None);
    }
}
