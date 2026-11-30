use crate::{api::FactoApi, config};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, io::Write, path::PathBuf};

const PREFIX: &str = "pending-consumer-login-";

#[derive(Serialize, Deserialize)]
pub struct Pending {
    pairing_id: String,
    secret: String,
    authority: String,
}

impl Pending {
    fn path(&self) -> Result<PathBuf> {
        if self.pairing_id.len() != 36
            || !self.pairing_id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            bail!("Invalid pairing identifier");
        }
        Ok(config::facto_dir()?.join(format!("{PREFIX}{}.json", self.pairing_id)))
    }

    pub fn record(pairing_id: &str, secret: [u8; 32]) -> Result<Self> {
        let pending = Self {
            pairing_id: pairing_id.to_string(),
            secret: hex::encode(secret),
            authority: config::api_url(),
        };
        let path = pending.path()?;
        let mut suffix = [0; 16];
        getrandom::getrandom(&mut suffix)
            .map_err(|_| anyhow::anyhow!("Credential storage unavailable"))?;
        let tmp = path.with_file_name(format!(".pairing-{}", hex::encode(suffix)));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let encoded = serde_json::to_vec(&pending)?;
        let mut file = options.open(&tmp)?;
        let write = file.write_all(&encoded).and_then(|()| file.sync_all());
        drop(file);
        let published = write.and_then(|()| std::fs::hard_link(&tmp, &path));
        let _ = std::fs::remove_file(&tmp);
        published.context("Could not store the pending CLI authorization")?;
        Ok(pending)
    }

    pub fn clear(self) -> Result<()> {
        match std::fs::remove_file(self.path()?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn cancel_saved() -> Result<()> {
        let authority = config::api_url();
        let api = FactoApi::for_pairing()?;
        let mut matched = false;
        for file in std::fs::read_dir(config::facto_dir()?)? {
            let file = file?;
            let name = file.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with(PREFIX) || !name.ends_with(".json") || !file.file_type()?.is_file()
            {
                continue;
            }
            let pending: Self = serde_json::from_slice(&std::fs::read(file.path())?)?;
            if pending.authority != authority || pending.path()? != file.path() {
                continue;
            }
            let path = format!("/api/cli/pairings/{}", pending.pairing_id);
            let proof = serde_json::json!({"exchange_secret":pending.secret});
            super::cancel_pairing(&api, &path, &proof).await?;
            pending.clear()?;
            matched = true;
        }
        if !matched {
            bail!("No pending login for the selected API environment");
        }
        Ok(())
    }
}
