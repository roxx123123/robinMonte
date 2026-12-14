use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;

const MAX_LAYOUT_BYTES: usize = 16 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LayoutStore {
    directory: PathBuf,
    proxy_token: String,
}

impl LayoutStore {
    pub(crate) fn new(directory: PathBuf, proxy_token: String) -> Self {
        Self {
            directory,
            proxy_token,
        }
    }

    pub(crate) fn verified_account<'a>(&self, accounts: &'a [String], tokens: &[String]) -> Option<&'a str> {
        let ([account], [token]) = (accounts, tokens) else {
            return None;
        };
        if !bool::from(self.proxy_token.as_bytes().ct_eq(token.as_bytes()))
            || account.is_empty()
            || account.len() > 120
            || account.chars().any(char::is_control)
        {
            return None;
        }
        Some(account)
    }

    pub(crate) fn account_path(&self, account: &str) -> PathBuf {
        self.directory.join(format!("{}.layout", hex::encode(account)))
    }
}

// The browser serializes its layout with URLSearchParams. Only accept encoded
// form data so the result can safely go into a relative Location header.
pub(crate) fn valid_query(query: &[u8]) -> bool {
    !query.is_empty()
        && query.len() <= MAX_LAYOUT_BYTES
        && query
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"*-._%+=&".contains(byte))
}

pub(crate) fn load(path: &Path) -> Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("failed to open saved LiveViewer layout"),
    };
    let mut query = String::new();
    file.take(MAX_LAYOUT_BYTES as u64 + 1)
        .read_to_string(&mut query)
        .context("failed to read saved LiveViewer layout")?;
    Ok(valid_query(query.as_bytes()).then_some(query))
}

pub(crate) fn save(path: &Path, query: &[u8]) -> Result<()> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).context("failed to generate temporary layout filename")?;
    let temp = path.with_file_name(format!(".{}.tmp", hex::encode(nonce)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .context("failed to create temporary LiveViewer layout")?;
    let result = (|| {
        file.write_all(query)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.context("failed to save LiveViewer layout")
}
