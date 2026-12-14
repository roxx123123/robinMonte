//! Local reservations shared by the Aster workers using one egress IP.
//! Pool the order budget conservatively across accounts on this host too.
use crate::worker::now_timestamp_ns;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq)]
pub enum Traffic {
    Inward,
    Submit,
    Outward,
    Essential(u64),
    Cooldown(u64),
}

fn path() -> PathBuf {
    std::env::var_os("MONTE_WALLET_LOCK_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/monte-wallets"))
        .join("aster-budget-v1")
}

pub fn reserve(traffic: Traffic) -> io::Result<bool> {
    transact(&path(), traffic, now_timestamp_ns)
}

// Keep the whole oldest second: each count is an upper bound on the
// sliding window. The file lives in /run, shared even across worker restarts.
const HEADER: usize = 16;
const SLOT: usize = 24;
const LEN: usize = HEADER + SLOT * 61;

fn transact(path: &Path, traffic: Traffic, clock: impl FnOnce() -> u64) -> io::Result<bool> {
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
    let now = clock();
    let second = now / 1_000_000_000;
    let get = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
    let mut orders10 = 0;
    let mut orders60 = 0;
    let mut weight = 0;
    for i in (HEADER..LEN).step_by(SLOT) {
        let age = second.saturating_sub(get(i));
        if age <= 10 {
            orders10 += get(i + 8);
        }
        if age <= 60 {
            orders60 += get(i + 8);
            weight += get(i + 16);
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
        Traffic::Essential(cost) => (0, cost),
        _ => {
            let at = |pct: u64| {
                orders10 * 100 >= 300 * pct
                    || orders60 * 100 >= 1200 * pct
                    || weight * 100 >= 2400 * pct
            };
            let inward = traffic == Traffic::Inward;
            if now < get(0)
                || at(90)
                || (traffic != Traffic::Outward && at(80))
                || (inward && at(70) && now.saturating_sub(get(8)) < 200_000_000)
            {
                return Ok(false);
            }
            if inward {
                data[8..16].copy_from_slice(&now.to_le_bytes());
            }
            (1, 1)
        }
    };
    data[i..i + 8].copy_from_slice(&second.to_le_bytes());
    data[i + 8..i + 16].copy_from_slice(&(orders + add).to_le_bytes());
    data[i + 16..i + 24].copy_from_slice(&(used + cost).to_le_bytes());
    file.rewind()?;
    file.write_all(&data)?;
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
        let send = |t, ms: u64| transact(&p, t, || ms * 1_000_000).unwrap();
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..5)
                .map(|_| s.spawn(|| (0..60).filter(|_| send(Submit, 100000)).count()))
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|w| w.join().unwrap())
                    .sum::<usize>(),
                240
            );
        });
        assert!(!send(Inward, 100000));
        for _ in 0..30 {
            assert!(send(Outward, 100000));
        }
        assert!(!send(Outward, 110000));
        assert!(send(Essential(1), 110000));
        assert!(send(Outward, 111000));
        for j in 1..=3 {
            for _ in 0..200 {
                assert!(send(Submit, 100000 + 11000 * j));
            }
        }
        assert!(send(Inward, 133000));
        assert!(!send(Inward, 133100));
        assert!(send(Inward, 133200));
        for _ in 0..87 {
            assert!(send(Submit, 144000));
        }
        assert!(!send(Submit, 144000));
        assert!(send(Outward, 144000));
        assert!(send(Essential(2160), 210000));
        assert!(!send(Outward, 210000));
        assert!(send(Cooldown(280_000_000_000), 210000));
        assert!(!send(Submit, 275000));
        assert!(send(Submit, 280000));
        std::fs::remove_file(p).unwrap();
    }
}
