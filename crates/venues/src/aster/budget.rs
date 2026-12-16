//! Local reservations shared by the Aster workers using one egress IP.
//! Pool the order budget conservatively across accounts on this host too.
use crate::worker::now_timestamp_ns;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[path = "gate.rs"]
mod gate;
#[path = "risk.rs"]
mod risk;
pub(crate) use gate::{Admission, Gate};
pub use risk::remember;
pub(super) use risk::urgent;
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Traffic {
    Urgent,
    Cancel,
    Inward,
    Submit,
    Outward,
    Essential(u64),
    Cooldown(u64),
}

impl Traffic {
    fn safety(self) -> bool {
        self.cancel() || matches!(self, Self::Essential(_))
    }
    fn cancel(self) -> bool {
        matches!(self, Self::Urgent | Self::Cancel)
    }
}
pub fn preview(t: Traffic) -> io::Result<bool> {
    Gate::host().preview(t)
}

fn path() -> PathBuf {
    std::env::var_os("MONTE_WALLET_LOCK_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/monte-wallets"))
        .join("aster-budget-v1")
}

pub fn reserve(traffic: Traffic) -> io::Result<bool> {
    account(&path(), traffic, now_timestamp_ns, true)
}

// Keep the whole oldest second: each count is an upper bound on the
// sliding window. The file lives in /run, shared even across worker restarts.
const HEADER: usize = 16;
const SLOT: usize = 24;
const LEN: usize = HEADER + SLOT * 61;
// Append class counts without changing the existing v1 prefix.
const EXT: usize = 61 * 8;

fn account(
    path: &Path,
    traffic: Traffic,
    clock: impl FnOnce() -> u64,
    commit: bool,
) -> io::Result<bool> {
    evaluate(path, traffic, clock, commit, &mut false)
}

fn evaluate(
    path: &Path,
    traffic: Traffic,
    clock: impl FnOnce() -> u64,
    commit: bool,
    scarce: &mut bool,
) -> io::Result<bool> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.lock()?;
    let mut data = [0u8; LEN];
    if file.metadata()?.len() != 0 {
        file.read_exact(&mut data)?;
    }
    let mut cancels = [0u8; EXT];
    if file.metadata()?.len() > LEN as u64 {
        file.read_exact(&mut cancels)?;
    }
    let now = clock();
    let second = now / 1_000_000_000;
    let get = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
    let mut orders10 = 0;
    let mut orders60 = 0;
    let mut burst_weight = 0;
    let cancel_count = |i: usize| u64::from_le_bytes(cancels[i * 8..i * 8 + 8].try_into().unwrap());
    let mut deletes = 0;
    let mut weight = 0;
    for i in (HEADER..LEN).step_by(SLOT) {
        let age = second.saturating_sub(get(i));
        if age <= 10 {
            orders10 += get(i + 8);
            burst_weight += get(i + 16);
        }
        if age <= 60 {
            orders60 += get(i + 8);
            weight += get(i + 16);
            deletes += cancel_count((i - HEADER) / SLOT);
        }
    }
    let i = HEADER + (second % 61) as usize * SLOT;
    let (orders, used) = if get(i) == second {
        (get(i + 8), get(i + 16))
    } else {
        (0, 0)
    };
    let (add, cost) = match traffic {
        Traffic::Cooldown(until) => {
            let deadline = until.max(get(0));
            data[..8].copy_from_slice(&deadline.to_le_bytes());
            (0, 0)
        }
        Traffic::Cancel | Traffic::Urgent => {
            // Keep 60 for reads even if the order budget is exhausted.
            if weight >= 2400 || deletes + orders60 >= 2340 {
                return Ok(false);
            }
            (0, 1)
        }
        Traffic::Essential(cost) => {
            if weight.saturating_add(cost) > 2400
                || weight.saturating_sub(deletes).saturating_add(cost) > 2220
            {
                return Ok(false);
            }
            (0, cost)
        }
        _ => {
            // Sliding host pressure includes DELETEs and reads. Exchange
            // minute counters alone can reset halfway through a burst.
            let (short, long) = match traffic {
                Traffic::Inward => (100, 600),
                Traffic::Submit => (120, 700),
                _ => (150, 780),
            };
            if burst_weight >= short || weight >= long {
                return Ok(false);
            }
            let at = |pct: u64| {
                orders10 * 100 >= 300 * pct
                    || orders60 * 100 >= 1200 * pct
                    || weight * 100 >= 2400 * pct
            };
            // Reserve room for a burst of cancellations before quote traffic
            // reaches its hard cap. A DELETE consumes weight but is not a PUT.
            let inward = traffic == Traffic::Inward;
            let conserve = weight >= 480 || burst_weight >= 80;
            *scarce = inward && conserve;
            if now < get(0)
                || at(90)
                || (traffic != Traffic::Outward && at(80))
                || (inward && conserve && now.saturating_sub(get(8)) < 200_000_000)
            {
                return Ok(false);
            }
            if inward {
                data[8..16].copy_from_slice(&now.to_le_bytes());
            }
            (1, 1)
        }
    };
    let idx = (second % 61) as usize;
    let old = if u64::from_le_bytes(data[i..i + 8].try_into().unwrap()) == second {
        cancel_count(idx)
    } else {
        0
    };
    cancels[8 * idx..8 * idx + 8]
        .copy_from_slice(&(old + u64::from(traffic.cancel())).to_le_bytes());
    data[i..i + 8].copy_from_slice(&second.to_le_bytes());
    data[i + 8..i + 16].copy_from_slice(&(orders + add).to_le_bytes());
    data[i + 16..i + 24].copy_from_slice(&(used + cost).to_le_bytes());
    if !commit {
        return Ok(true);
    }
    file.rewind()?;
    file.write_all(&data)?;
    file.write_all(&cancels)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Traffic::*;

    #[test]
    fn shared_windows_reserve_room_for_risk_and_cancels() {
        let p = std::env::temp_dir().join(format!(
            "budget-{}-{}",
            std::process::id(),
            now_timestamp_ns()
        ));
        let send = |t, ms: u64| account(&p, t, || ms * 1_000_000, true).unwrap();
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..5)
                .map(|_| s.spawn(|| (0..60).filter(|_| send(Submit, 100000)).count()))
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|w| w.join().unwrap())
                    .sum::<usize>(),
                120
            );
        });
        assert!(!send(Inward, 100000));
        for _ in 0..30 {
            assert!(send(Outward, 100000));
        }
        assert!(!send(Outward, 110000));
        assert!(send(Essential(1), 110000));
        assert!(send(Outward, 111000));
        for j in 1..=4 {
            for _ in 0..110 {
                assert!(send(Submit, 100000 + 11000 * j));
            }
        }
        // Cancel and read weight count even without adding an order.
        for _ in 0..8 { assert!(send(Cancel, 155000)); }
        assert!(!send(Inward, 155000));
        for _ in 0..100 { assert!(send(Submit, 155000)); }
        assert!(!send(Submit, 155000));
        assert!(send(Outward, 155000));
        assert!(send(Urgent, 155000));
        assert!(send(Essential(2160), 220000));
        assert!(!send(Outward, 220000));
        assert!(send(Cooldown(281_000_000_000), 220000));
        assert!(!send(Submit, 275000));
        assert!(send(Submit, 281000));
        std::fs::remove_file(p).unwrap();
    }
}

#[test]
fn independent_reserves_and_no_double_charge() {
    let p = std::env::temp_dir().join(format!(
        "reserves-{}-{}",
        std::process::id(),
        now_timestamp_ns()
    ));
    let send = |t, commit| account(&p, t, || 100_000_000_000, commit).unwrap();
    for _ in 0..120 {
        assert!(send(Traffic::Submit, false));
        assert!(send(Traffic::Submit, true));
    }
    assert!(!send(Traffic::Submit, false));
    assert!(send(Traffic::Essential(2100), true));
    assert!(!send(Traffic::Essential(1), true));
    for _ in 0..180 {
        assert!(send(Traffic::Urgent, true));
    }
    assert!(!send(Traffic::Cancel, true));
    std::fs::remove_file(&p).unwrap();
    for _ in 0..2340 {
        assert!(send(Traffic::Cancel, true));
    }
    assert!(!send(Traffic::Urgent, true));
    assert!(send(Traffic::Essential(60), true));
    assert!(!send(Traffic::Essential(1), true));
    std::fs::remove_file(p).unwrap();
}

#[test]
fn combined_pressure_only_paces_inward() {
    use Traffic::*;
    let p = std::env::temp_dir().join(format!("combined-{}-{}", std::process::id(), now_timestamp_ns()));
    let send = |t, ms: u64| account(&p, t, || ms * 1_000_000, true).unwrap();
    for _ in 0..80 {assert!(send(Cancel,100000));}
    assert!(send(Inward,100000));
    assert!(!send(Inward,100001));
    for t in [Outward, Urgent, Cancel, Essential(1)] {assert!(send(t,100001));}
    assert!(send(Inward,100200));
    std::fs::remove_file(p).unwrap();
}
