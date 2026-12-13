//! Ordered cumulative ICE snapshots. Relays can duplicate/reorder events;
//! candidates reach the documented ICE API once, in their original order.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub candidates: Vec<String>,
    pub complete: bool,
}
impl Snapshot {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.candidates.len() <= 32
                && self
                    .candidates
                    .iter()
                    .all(|c| !c.is_empty() && c.len() <= 1024)
                && self.candidates.iter().map(String::len).sum::<usize>() <= 12 * 1024,
            "invalid ICE candidate snapshot"
        );
        let unique: std::collections::BTreeSet<_> = self.candidates.iter().collect();
        ensure!(
            unique.len() == self.candidates.len(),
            "duplicate ICE candidate"
        );
        Ok(())
    }
}
pub(crate) struct Remote {
    known: Snapshot,
}
impl Remote {
    pub(crate) fn new(candidates: Vec<String>) -> Result<Self> {
        let known = Snapshot {
            candidates,
            complete: false,
        };
        known.validate()?;
        Ok(Self { known })
    }
    pub(crate) fn accept(&mut self, update: &Snapshot) -> Result<Range<usize>> {
        update.validate()?;
        let old = self.known.candidates.len();
        let new = update.candidates.len();
        if new < old {
            ensure!(
                !update.complete,
                "end-of-candidates omitted known candidates"
            );
            return Ok(new..new);
        }
        ensure!(
            update.candidates[..old] == self.known.candidates,
            "ICE candidate order changed"
        );
        ensure!(
            !self.known.complete || new == old,
            "candidate arrived after end-of-candidates"
        );
        self.known
            .candidates
            .extend_from_slice(&update.candidates[old..]);
        self.known.complete |= update.complete;
        Ok(old..new)
    }
    pub(crate) fn complete(&self) -> bool {
        self.known.complete
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshots_apply_once_in_order_and_retain_end_of_candidates() {
        let mut state = Remote::new(vec!["a".into()]).unwrap();
        let partial = Snapshot {
            candidates: vec!["a".into(), "b".into()],
            complete: false,
        };
        let final_state = Snapshot {
            candidates: vec!["a".into(), "b".into(), "c".into()],
            complete: true,
        };
        assert_eq!(state.accept(&final_state).unwrap(), 1..3);
        assert!(state.complete());
        assert_eq!(state.accept(&partial).unwrap(), 2..2);
        assert_eq!(state.accept(&final_state).unwrap(), 3..3);
        assert!(state
            .accept(&Snapshot {
                candidates: vec!["a".into(), "b".into(), "c".into(), "d".into()],
                complete: false
            })
            .is_err());
        assert!(state
            .accept(&Snapshot {
                candidates: vec![],
                complete: true
            })
            .is_err());
        let mut state = Remote::new(vec!["a".into()]).unwrap();
        assert_eq!(state.accept(&partial).unwrap(), 1..2);
        assert!(state
            .accept(&Snapshot {
                candidates: vec!["x".into(), "b".into()],
                complete: false
            })
            .is_err());
        assert!(Snapshot {
            candidates: vec!["a".into(); 2],
            complete: false
        }
        .validate()
        .is_err());
        assert!(Snapshot {
            candidates: vec!["".into()],
            complete: false
        }
        .validate()
        .is_err());
        assert!(Snapshot {
            candidates: (0..33).map(|i| i.to_string()).collect(),
            complete: false
        }
        .validate()
        .is_err());
        assert!(Snapshot {
            candidates: (0..13)
                .map(|i| format!("{i:04}{}", "x".repeat(1020)))
                .collect(),
            complete: false
        }
        .validate()
        .is_err());
        assert!(Snapshot {
            candidates: vec!["x".repeat(1025)],
            complete: false
        }
        .validate()
        .is_err());
        assert!(Remote::new(vec!["".into()]).is_err());
    }
}
