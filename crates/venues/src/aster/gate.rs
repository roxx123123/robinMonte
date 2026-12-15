//! Shared across the nonce lanes of one host. File locks cover admission
//! and accounting only, never a network wait.
use super::*;
use serde::{Deserialize, Serialize};
use std::time::Duration;
const MS: u64 = 1_000_000;
const SEC: u64 = 1000 * MS;

#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
struct State {
    until: u64,
    strikes: u8,
    owner: u64,
    lease: u64,
    ramp_until: u64,
    next: u64,
    epoch: u64,
    banned: bool,
    #[serde(default)]
    next_inward: u64,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Admission {
    Send,
    Probe,
    Wait(Duration, &'static str),
}

impl State {
    fn limited(&mut self, now: u64, retry: Option<Duration>, ban: bool, id: u64) {
        // Many responses from a single burst count as one backoff round.
        if now >= self.until {
            self.strikes = self.strikes.saturating_add(1).min(3);
            self.epoch = now;
            let base = SEC << (self.strikes - 1);
            self.until = now.saturating_add(base + (id % 101) * MS);
        }
        self.banned |= ban;
        self.owner = 0;
        self.lease = 0;
        if let Some(wait) = retry {
            self.until = self
                .until
                .max(now.saturating_add(wait.as_nanos().min(u64::MAX as u128) as u64));
        }
    }

    fn admit(&mut self, now: u64, traffic: Traffic, id: u64) -> Admission {
        use Admission::*;
        let wait = |ns, why| Wait(Duration::from_nanos(ns), why);
        if self.banned {
            return wait(60 * SEC, "418_manual_reset");
        }
        if now < self.until {
            return wait(self.until - now, "cooldown");
        }
        if self.strikes != 0 {
            if now < self.lease {
                return wait(100 * MS, "probe_in_flight");
            }
            // Give pending cancels first access. If none exist allow a
            // reconciliation read, never a new quote, to test recovery.
            if !traffic.safety() {
                return wait(100 * MS, "await_reconciliation");
            }
            if traffic == Traffic::Cancel && now < self.until.saturating_add(50 * MS) {
                return wait(50 * MS, "urgent_first");
            }
            if !traffic.cancel() && now < self.until.saturating_add(250 * MS) {
                return wait(250 * MS, "cancel_first");
            }
            self.owner = id;
            self.lease = now + 4 * SEC;
            return Probe;
        }
        // During the first minute after a successful probe reserve bandwidth
        // for exits across all workers. Preview must not consume a slot.
        if traffic == Traffic::Inward && now >= self.ramp_until && self.ramp_until != 0
            && now < self.ramp_until.saturating_add(60 * SEC) {
            if now < self.next_inward {
                return wait(self.next_inward - now, "inward_recovery");
            }
            self.next_inward = now.saturating_add(200 * MS);
        }
        if now < self.ramp_until {
            if !traffic.safety() {
                return wait(self.ramp_until - now, "drain");
            }
            // Reserve the first paced slots for urgent orders, then drain
            // ordinary cancels before non-order reads. Never bypass pacing.
            let priority_until = match traffic {
                Traffic::Cancel => self.ramp_until.saturating_sub(850 * MS),
                Traffic::Essential(_) => self.ramp_until.saturating_sub(750 * MS),
                _ => 0,
            };
            if now < priority_until {
                return wait(priority_until - now, "cancel_priority");
            }
            if now < self.next {
                return wait(self.next - now, "pacing");
            }
            self.next = now + 50 * MS;
        }
        Send
    }
    fn success(&mut self, now: u64, id: u64) {
        if self.owner == id && id != 0 && now < self.lease && !self.banned {
            self.owner = 0;
            self.lease = 0;
            self.strikes = 0;
            self.ramp_until = now + SEC;
            self.next = now + 50 * MS;
        }
    }
}

fn update<T>(path: &Path, f: impl FnOnce(&mut State) -> io::Result<T>) -> io::Result<T> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    file.lock()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut s: State = if bytes.is_empty() {
        State::default()
    } else {
        serde_json::from_slice(&bytes)?
    };
    let before = s.clone();
    let out = f(&mut s)?;
    if before != s {
        let bytes = serde_json::to_vec(&s)?;
        file.rewind()?;
        file.write_all(&bytes)?;
        file.set_len(bytes.len() as u64)?;
    }
    Ok(out)
}

#[derive(Clone)]
pub(crate) struct Gate(pub(crate) PathBuf);
impl Gate {
    pub(crate) fn host() -> Self {
        Self(path().with_file_name("aster-recovery-v1"))
    }
    pub(crate) fn epoch(&self) -> io::Result<u64> {
        update(&self.0, |s| Ok(s.epoch))
    }
    pub(crate) fn dispatch(&self, t: Traffic, id: u64) -> io::Result<Admission> {
        self.dispatch_at(t, id, now_timestamp_ns)
    }
    fn dispatch_at(
        &self,
        t: Traffic,
        id: u64,
        clock: impl FnOnce() -> u64,
    ) -> io::Result<Admission> {
        update(&self.0, |s| {
            let now = clock();
            let mut candidate = s.clone();
            let a = candidate.admit(now, t, id);
            if matches!(a, Admission::Wait(..)) {
                return Ok(a);
            }
            if !account(&self.0.with_file_name("aster-budget-v1"), t, || now, true)? {
                return Ok(Admission::Wait(Duration::from_millis(200), "quota"));
            }
            *s = candidate;
            Ok(a)
        })
    }
    pub(crate) fn limited(&self, retry: Option<Duration>, ban: bool, id: u64) -> io::Result<()> {
        update(&self.0, |s| {
            s.limited(now_timestamp_ns(), retry, ban, id);
            Ok(())
        })
    }
    pub(crate) fn success(&self, id: u64) -> io::Result<()> {
        update(&self.0, |s| {
            s.success(now_timestamp_ns(), id);
            Ok(())
        })
    }
    pub(super) fn preview(&self, t: Traffic) -> io::Result<bool> {
        update(&self.0, |s| {
            let now = now_timestamp_ns();
            Ok(s.strikes == 0
                && now >= s.ramp_until
                && matches!(s.clone().admit(now, t, 0), Admission::Send)
                && account(&self.0.with_file_name("aster-budget-v1"), t, || now, false)?)
        })
    }
}

#[test]
fn probe_lease_stale_reply_ramp_and_ban() {
    use Admission::*;
    let mut s = State::default();
    let t = Traffic::Urgent;
    let wait = |a| matches!(a, Wait(..));
    s.limited(SEC, None, false, 101);
    s.limited(SEC, Some(Duration::from_secs(4)), false, 102);
    assert_eq!(s.strikes, 1);
    assert!(wait(s.admit(5 * SEC - 1, t, 2)));
    assert!(wait(s.admit(5 * SEC, Traffic::Essential(5), 2)));
    assert!(wait(s.admit(5 * SEC, Traffic::Cancel, 3)));
    assert_eq!(s.admit(5 * SEC, t, 2), Probe);
    assert!(wait(s.admit(5 * SEC, t, 3)));
    assert_eq!(s.admit(9 * SEC, t, 3), Probe);
    s.success(9 * SEC, 2);
    assert!(wait(s.admit(9 * SEC, t, 4)));
    s.limited(9 * SEC, None, false, 101);
    assert_eq!(s.until, 11 * SEC);
    assert_eq!(s.admit(11 * SEC, t, 5), Probe);
    s.success(11 * SEC, 5);
    assert!(wait(s.admit(11 * SEC, t, 6)));
    assert_eq!(s.admit(11 * SEC + 50 * MS, t, 7), Send);
    assert!(wait(s.admit(11 * SEC + 60 * MS, Traffic::Submit, 8)));
    assert_eq!(s.admit(12 * SEC, Traffic::Submit, 9), Send);
    s.limited(13 * SEC, None, true, 101);
    assert!(wait(s.admit(99999 * SEC, t, 10)));
}

#[cfg(test)]
#[path = "gate_stress.rs"]
mod stress;

#[test]
fn paced_cancel_priority_and_inward_recovery_are_independent() {
    use Admission::*;
    use Traffic::*;
    let mut s: State = serde_json::from_str(r#"{"until":0,"strikes":0,"owner":0,"lease":0,"ramp_until":0,"next":0,"epoch":0,"banned":false}"#).unwrap();
    s.limited(SEC, None, false, 101);
    assert_eq!(s.admit(2*SEC, Urgent, 1), Probe);
    s.success(2*SEC, 1);
    assert!(matches!(s.admit(2*SEC+50*MS, Cancel, 2), Wait(_, "cancel_priority")));
    assert_eq!(s.admit(2*SEC+50*MS, Urgent, 3), Send);
    assert_eq!(s.admit(2*SEC+150*MS, Cancel, 4), Send);
    assert_eq!(s.admit(3*SEC, Inward, 5), Send);
    assert!(matches!(s.admit(3*SEC+MS, Inward, 6), Wait(_, "inward_recovery")));
    for t in [Outward, Urgent, Cancel, Essential(5)] {
        assert_eq!(s.admit(3*SEC+MS, t, 7), Send);
    }
    assert_eq!(s.admit(3*SEC+200*MS, Inward, 8), Send);
    assert_eq!(s.admit(64*SEC, Inward, 9), Send);
    assert_eq!(s.admit(64*SEC, Inward, 10), Send);
}
