//! Coalesce simultaneous periodic reads from workers sharing an Aster account.
//! Only normalized account data is stored, never keys or signed requests.
use super::{Rest, RestError};
use crate::worker::now_timestamp_ns;
use serde::{Serialize, de::DeserializeOwned};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;

fn snapshot_file(rest: &Rest, name: &str) -> Option<File> {
    if rest.signer.lane.is_none()
        || rest.base.as_str().trim_end_matches('/') != crate::aster::REST_URL
    {
        return None;
    }
    let dir = std::env::var_os("MONTE_WALLET_LOCK_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/monte-wallets"));
    let path = dir.join(format!(
        "aster-{}-{}-{name}.json",
        rest.signer.user, rest.signer.signer
    ));
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()
}

pub(super) async fn periodic<T: Serialize + DeserializeOwned>(
    rest: &Rest,
    name: &str,
    since: u64,
) -> Result<Option<T>, RestError> {
    let Some(file) = snapshot_file(rest, name) else {
        return Ok(None);
    };
    coalesce(file, since, || async {
        rest.get_checked(&format!("/fapi/v3/{name}"), &[]).await
    })
    .await
    .map(Some)
}

async fn coalesce<T: Serialize + DeserializeOwned>(
    mut file: File,
    since: u64,
    fetch: impl AsyncFnOnce() -> Result<T, RestError>,
) -> Result<T, RestError> {
    // The cutoff is fixed before waiting for another worker's in-flight read.
    let cutoff = since.max(now_timestamp_ns().saturating_sub(500_000_000));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            _ => return fetch().await,
        }
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return fetch().await;
    }
    // A throttle deadline is shared even when a fill invalidates the snapshot.
    if let Ok(until) = serde_json::from_slice::<u64>(&bytes)
        && let Some(left) = until.checked_sub(now_timestamp_ns())
    {
        return Err(RestError::Cooldown(Duration::from_nanos(left)));
    }
    if let Ok((started, data)) = serde_json::from_slice::<(u64, T)>(&bytes)
        && (cutoff..=now_timestamp_ns()).contains(&started)
    {
        return Ok(data);
    }
    let started = now_timestamp_ns();
    let result = fetch().await;
    let encoded = match &result {
        Ok(data) => serde_json::to_vec(&(started, data)),
        Err(error) => {
            let Some(delay) = error.throttle() else {
                return result;
            };
            let until =
                now_timestamp_ns().saturating_add(delay.as_nanos().try_into().unwrap_or(u64::MAX));
            serde_json::to_vec(&until)
        }
    };
    if let Ok(bytes) = encoded
        && file.rewind().is_ok()
        && file.set_len(0).is_ok()
    {
        let _ = file.write_all(&bytes);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn simultaneous_workers_share_one_read_but_a_fill_invalidates_it() {
        let path = std::env::temp_dir().join(format!(
            "monte-{}-{}",
            std::process::id(),
            now_timestamp_ns()
        ));
        let first = File::create_new(&path).unwrap();
        let open = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let files = [first, open(), open(), open(), open()];
        let next = open();
        let failed = open();
        std::fs::remove_file(&path).unwrap();
        let count = Cell::new(0);
        let fetch = async || {
            count.set(count.get() + 1);
            tokio::time::sleep(Duration::from_millis(15)).await;
            Ok(count.get())
        };
        let reads = files.into_iter().map(|file| coalesce(file, 0, &fetch));
        let results = futures_util::future::join_all(reads).await;
        assert!(results.iter().all(|result| *result == Ok(1)));
        assert_eq!(count.get(), 1);
        let after_fill = now_timestamp_ns();
        assert_eq!(coalesce(next, after_fill, &fetch).await, Ok(2));
        assert_eq!(
            coalesce::<i32>(failed, now_timestamp_ns(), async || Err(
                RestError::Uncertain("offline".into())
            ))
            .await,
            Err(RestError::Uncertain("offline".into()))
        );
    }

    #[tokio::test]
    async fn throttle_is_shared_even_after_a_fill_and_expires() {
        let path = std::env::temp_dir().join(format!(
            "monte-{}-{}",
            std::process::id(),
            now_timestamp_ns()
        ));
        let first = File::create_new(&path).unwrap();
        let mut peer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let next = File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let throttle = RestError::Rejected {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            code: None,
            message: None,
            retry_after: Some(Duration::from_secs(30)),
        };
        let error = coalesce::<i32>(first, 0, async || Err(throttle))
            .await
            .unwrap_err();
        assert_eq!(error.throttle(), Some(Duration::from_secs(30)));
        let error = coalesce::<i32>(peer.try_clone().unwrap(), now_timestamp_ns(), async || {
            panic!("a second worker retried during the cooldown")
        })
        .await
        .unwrap_err();
        assert!(matches!(error, RestError::Cooldown(left) if left > Duration::from_secs(20)));
        peer.rewind().unwrap();
        peer.set_len(0).unwrap();
        peer.write_all(b"1").unwrap();
        assert_eq!(coalesce(next, 0, async || Ok(7)).await, Ok(7));
    }

    #[tokio::test]
    async fn stale_or_partial_data_cannot_replace_a_fresh_read() {
        for bytes in [b"[1,7]".as_slice(), b"[", b"[18446744073709551615,9]"] {
            let path = std::env::temp_dir().join(format!(
                "monte-{}-{}",
                std::process::id(),
                now_timestamp_ns()
            ));
            let mut file = File::create_new(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            file.write_all(bytes).unwrap();
            file.rewind().unwrap();
            assert_eq!(coalesce(file, 0, async || Ok(42)).await, Ok(42));
        }
    }
}
