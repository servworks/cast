use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Builder {
    pub name: String,
    pub address: String,
    #[serde(default = "default_user")]
    pub user: String,
    #[serde(default = "one")]
    pub jobs: u32,
    #[serde(default = "one")]
    pub speed: u32,
    #[serde(default)]
    pub features: BTreeSet<String>,
    #[serde(default)]
    pub host_key: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub systems: BTreeSet<String>,
}

fn default_user() -> String {
    "nix-ssh".into()
}
fn one() -> u32 {
    1
}

pub fn validate_word(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 100
            && value.as_bytes()[0].is_ascii_alphanumeric()
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "expected a simple name, system, feature, or username"
    );
    Ok(())
}

pub fn validate_host_key(key: &str) -> Result<()> {
    ensure!(
        !key.chars().any(char::is_control),
        "host key contains control characters"
    );
    let words: Vec<_> = key.split_whitespace().collect();
    ensure!(
        words.len() == 2,
        "host key must contain its algorithm and base64 data only"
    );
    ensure!(
        matches!(
            words[0],
            "ssh-ed25519"
                | "ssh-rsa"
                | "ecdsa-sha2-nistp256"
                | "ecdsa-sha2-nistp384"
                | "ecdsa-sha2-nistp521"
        ),
        "unsupported host key algorithm"
    );
    let bytes = STANDARD
        .decode(words[1])
        .context("invalid host key base64")?;
    ensure!(
        bytes.len() >= 4 && bytes.len() <= 16384,
        "invalid host key length"
    );
    let length = u32::from_be_bytes(bytes[..4].try_into()?) as usize;
    ensure!(
        bytes.get(4..4 + length) == Some(words[0].as_bytes()),
        "host key algorithm mismatch"
    );
    ensure!(bytes.len() > 8 + length, "host key has no key material");
    if words[0] == "ssh-ed25519" {
        ensure!(
            bytes.len() == 51 && bytes[15..19] == 32_u32.to_be_bytes(),
            "invalid ed25519 host key"
        );
    }
    Ok(())
}

impl Builder {
    pub fn validate(&self) -> Result<()> {
        validate_word(&self.name)?;
        validate_word(&self.user)?;
        ensure!(
            (1..=1024).contains(&self.jobs),
            "jobs must be between 1 and 1024"
        );
        ensure!(
            (1..=1_000_000).contains(&self.speed),
            "speed must be between 1 and 1000000"
        );
        for word in self.systems.iter().chain(self.features.iter()) {
            validate_word(word)?;
        }
        self.url()?;
        if self.enabled || !self.host_key.is_empty() {
            validate_host_key(&self.host_key)?;
        }
        Ok(())
    }

    pub fn url(&self) -> Result<Url> {
        ensure!(
            !self.address.is_empty() && self.address.len() <= 300,
            "invalid builder address"
        );
        ensure!(
            self.address
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:[]".contains(&b)),
            "invalid builder address"
        );
        ensure!(!self.address.starts_with('-'), "invalid builder address");
        validate_word(&self.user)?;
        let url = Url::parse(&format!("ssh-ng://{}@{}", self.user, self.address))?;
        ensure!(
            url.host_str().is_some() && url.port() != Some(0) && url.path().is_empty(),
            "invalid builder address"
        );
        Ok(url)
    }

    pub fn store_url(&self, key: &Path) -> Result<Url> {
        self.validate()?;
        validate_host_key(&self.host_key)?;
        let mut url = self.url()?;
        url.query_pairs_mut()
            .append_pair(
                "ssh-key",
                key.to_str().context("SSH key path is not UTF-8")?,
            )
            .append_pair(
                "base64-ssh-public-host-key",
                &STANDARD.encode(&self.host_key),
            );
        Ok(url)
    }

    pub fn machine_line(&self, key: &Path) -> Result<Option<String>> {
        self.machine_line_for(key, None)
    }

    pub fn machine_line_for(&self, key: &Path, program: Option<&str>) -> Result<Option<String>> {
        self.validate()?;
        if !self.enabled || self.systems.is_empty() {
            return Ok(None);
        }
        let key = key.to_str().context("SSH key path is not UTF-8")?;
        ensure!(
            key.starts_with('/')
                && !key.chars().any(|c| c.is_whitespace() || c.is_control())
                && !key.contains('#'),
            "SSH key path cannot be represented in a machines file"
        );
        let features = if self.features.is_empty() {
            "-".into()
        } else {
            self.features.iter().cloned().collect::<Vec<_>>().join(",")
        };
        let mut url = self.url()?;
        if let Some(program) = program {
            validate_word(program)?;
            url.query_pairs_mut().append_pair("remote-program", program);
        }
        Ok(Some(format!(
            "{} {} {} {} {} {} - {}\n",
            url,
            self.systems.iter().cloned().collect::<Vec<_>>().join(","),
            key,
            self.jobs,
            self.speed,
            features,
            STANDARD.encode(&self.host_key)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Builder {
        let mut bytes = Vec::from(11_u32.to_be_bytes());
        bytes.extend(b"ssh-ed25519");
        bytes.extend(32_u32.to_be_bytes());
        bytes.extend([0; 32]);
        Builder {
            name: "tron".into(),
            address: "[::1]:2222".into(),
            user: default_user(),
            jobs: 4,
            speed: 1,
            features: BTreeSet::from(["kvm".into()]),
            host_key: format!("ssh-ed25519 {}", STANDARD.encode(bytes)),
            enabled: true,
            systems: BTreeSet::from(["x86_64-linux".into()]),
        }
    }

    #[test]
    fn machine_lines_pin_keys_and_preserve_ipv6_ports() -> Result<()> {
        let builder = fixture();
        let line = builder
            .machine_line(Path::new("/run/credentials/key"))?
            .unwrap();
        assert!(line.starts_with(
            "ssh-ng://nix-ssh@[::1]:2222 x86_64-linux /run/credentials/key 4 1 kvm - "
        ));
        assert_eq!(line.split_whitespace().count(), 8);
        let url = builder.store_url(Path::new("/run/credentials/key"))?;
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "base64-ssh-public-host-key"
                    && value == STANDARD.encode(&builder.host_key))
        );
        Ok(())
    }

    #[test]
    fn rejects_option_injection_and_unpinned_enabled_builders() {
        for address in [
            "-oProxyCommand=evil",
            "host\nlocalhost",
            "host?ssh-key=/evil",
            "user@host",
            "host/path",
            "host:0",
        ] {
            let mut builder = fixture();
            builder.address = address.into();
            assert!(builder.validate().is_err(), "{address}");
        }
        let mut builder = fixture();
        builder.host_key.clear();
        assert!(builder.validate().is_err());
        builder.enabled = false;
        assert!(builder.validate().is_ok());
        assert!(
            fixture()
                .machine_line(Path::new("/path with spaces/key"))
                .is_err()
        );
        assert!(validate_host_key("ssh-ed25519 AAAA").is_err());
    }
}
