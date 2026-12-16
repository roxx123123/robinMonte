//! Real OS processes and file locks, synthetic clock. Never use the host lock directory.
use super::*;
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

struct Worker {
    process: Child,
    stdout: BufReader<std::process::ChildStdout>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

// Re-enter the same test in children. Synchronize on each simulated clock tick.
fn worker(dir: PathBuf, lane: u64) {
    let gate = Gate(dir.join("gate"));
    let mut active = true;
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut words = line.split_whitespace();
        let now: u64 = words.next().unwrap().parse().unwrap();
        let op = words.next().unwrap();
        let mut sent = 0;
        let mut probe = 0;
        let id = now + lane;
        let mut run = |t| match gate.dispatch_at(t, id, || now).unwrap() {
            Admission::Send => sent += 1,
            Admission::Probe => {
                probe += 1;
                sent += 1;
            }
            Admission::Wait(..) => {}
        };
        match op {
            "orders" => {
                for _ in 0..60 {
                    run(Traffic::Submit)
                }
            }
            "blocked" => {
                for t in [
                    Traffic::Submit,
                    Traffic::Outward,
                    Traffic::Urgent,
                    Traffic::Essential(5),
                ] {
                    run(t)
                }
            }
            "reset" => active = true,
            "cancel" if active => run(Traffic::Urgent),
            "cancel" => {}
            "done" => return,
            _ => panic!(),
        }
        if op == "cancel" && sent != 0 && probe == 0 {
            active = false
        }
        println!("\nRESULT {sent} {probe} {id}");
        std::io::stdout().flush().unwrap();
    }
}
fn round(workers: &mut [Worker], now: u64, op: &str) -> (usize, usize, u64) {
    for w in &mut *workers {
        writeln!(w.process.stdin.as_mut().unwrap(), "{now} {op}").unwrap();
    }
    let mut sent = 0;
    let mut probes = 0;
    let mut owner = 0;
    for w in workers {
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(w.stdout.read_line(&mut line).unwrap(), 0);
            if line.starts_with("RESULT ") {
                break;
            }
        }
        let mut words = line.split_whitespace().skip(1);
        let sends = words.next().unwrap().parse::<usize>().unwrap();
        let count = words.next().unwrap().parse::<usize>().unwrap();
        sent += sends;
        probes += count;
        if count > 0 {
            owner = words.next().unwrap().parse().unwrap();
        }
    }
    (sent, probes, owner)
}
#[test]
fn ten_workers_shared_quota_and_four_throttle_windows() {
    if let Some(dir) = std::env::var_os("MONTE_TEST_ASTER_CHILD_DIR") {
        worker(
            dir.into(),
            std::env::var("MONTE_TEST_ASTER_CHILD_ID")
                .unwrap()
                .parse()
                .unwrap(),
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "aster-workers-{}-{}",
        std::process::id(),
        now_timestamp_ns()
    ));
    fs::create_dir(&dir).unwrap();
    let gate = Gate(dir.join("gate"));
    let mut workers:Vec<_>=(1..=10).map(|lane|{
        let mut process=Command::new(std::env::current_exe().unwrap())
            .args(["--nocapture","--exact","aster::budget::gate::stress::ten_workers_shared_quota_and_four_throttle_windows"])
            .env("MONTE_TEST_ASTER_CHILD_DIR",&dir).env("MONTE_TEST_ASTER_CHILD_ID",lane.to_string())
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdout=BufReader::new(process.stdout.take().unwrap());
        Worker{process,stdout}
    }).collect();
    assert_eq!(round(&mut workers, 100 * SEC, "orders").0, 120);
    // Approximate the four observed first-to-last rejection spans (ms).
    // Hold a simulated outage through each span, then accept the first retry.
    for (index, span) in [89662, 98447, 59245, 9586].into_iter().enumerate() {
        let base = (200 + index as u64 * 200) * SEC;
        round(&mut workers, base, "reset");
        let mut now = base;
        let mut attempts = 0u32;
        loop {
            update(&gate.0, |s| {
                s.limited(now, None, false, 101);
                Ok(())
            })
            .unwrap();
            let until = update(&gate.0, |s| Ok(s.until)).unwrap();
            assert_eq!(until - now, SEC << attempts.min(2));
            assert_eq!(round(&mut workers, until - 1, "blocked"), (0, 0, 0));
            now = until;
            let (sent, probes, owner) = round(&mut workers, now, "cancel");
            assert_eq!((sent, probes), (1, 1));
            assert_eq!(round(&mut workers, now + MS, "blocked"), (0, 0, 0));
            attempts += 1;
            if now >= base + span * MS {
                update(&gate.0, |s| {
                    s.success(now + 2 * MS, owner);
                    Ok(())
                })
                .unwrap();
                break;
            }
        }
        // The probe succeeded. Give all ten lanes another cancellation.
        let mut delays = Vec::new();
        for step in 1..=10 {
            let at = now + 2 * MS + 50 * MS * step;
            assert_eq!(round(&mut workers, at, "cancel"), (1, 0, 0));
            delays.push((at - base) / MS - span);
        }
        assert_eq!(round(&mut workers, now + SEC, "cancel"), (0, 0, 0));
        assert_eq!(round(&mut workers, now + 2 * SEC, "orders").0, 107);
        println!("outage_ms={span} probes={attempts} post_outage_dispatch_ms={delays:?}");
    }
    for w in &mut workers {
        writeln!(w.process.stdin.as_mut().unwrap(), "0 done").unwrap();
        assert!(w.process.wait().unwrap().success());
    }
    fs::remove_dir_all(dir).unwrap();
}
