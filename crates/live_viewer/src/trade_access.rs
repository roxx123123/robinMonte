use anyhow::{Result, bail};
use std::io::ErrorKind;
use std::path::Path;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TradeAccess {
    pub(crate) account: String,
}

impl TradeAccess {
    pub(crate) fn new(account: String) -> Result<Self> {
        if account.is_empty()
            || !account
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            bail!("invalid LIVE_VIEWER_TRADE_ACCOUNT");
        }
        Ok(Self { account })
    }

    pub(crate) fn allows(lock: &Path) -> bool {
        matches!(std::fs::metadata(lock), Err(error) if error.kind() == ErrorKind::NotFound)
    }

    pub(crate) fn set_locked(lock: &Path, locked: bool) -> Result<()> {
        if locked {
            std::fs::File::create(lock)?;
        } else if let Err(error) = std::fs::remove_file(lock)
            && error.kind() != ErrorKind::NotFound
        {
            return Err(error.into());
        }
        Ok(())
    }
}
