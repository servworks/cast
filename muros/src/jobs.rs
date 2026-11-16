use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 3600;
const MAX_TIMEOUT_SECONDS: u64 = 24 * 3600;
const MAX_JOBS: usize = 256;
const MAX_PACKAGES: usize = 128;
const MAX_SCRIPT: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub name: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    pub system: String,
    pub timeout_seconds: u64,
}

pub fn parse_duration(value: &Value) -> Result<u64> {
    if let Some(seconds) = value.as_u64() {
        return Ok(seconds);
    }
    let text = value
        .as_str()
        .context("timeout must be seconds or a string like \"30m\"")?;
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .context("timeout needs a unit: s, m or h")?;
    let (number, unit) = text.split_at(split);
    let number: u64 = number.parse().context("invalid timeout number")?;
    let factor = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => anyhow::bail!("timeout unit must be s, m or h"),
    };
    number.checked_mul(factor).context("timeout overflows")
}

fn package_name(name: &str) -> bool {
    if name.contains(':') {
        return name.len() <= 1024
            && !name
                .chars()
                .any(|character| character.is_control() || character.is_whitespace());
    }
    !name.is_empty()
        && name.len() <= 128
        && name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-+".contains(&byte))
        })
}

impl JobSpec {
    pub fn from_lua(defaults: &Value, fields: &Value, default_system: &str) -> Result<Self> {
        let mut merged = serde_json::Map::new();
        for source in [defaults, fields] {
            if let Some(object) = source.as_object() {
                for (key, value) in object {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        for key in merged.keys() {
            ensure!(
                ["name", "run", "shell", "packages", "system", "timeout"].contains(&key.as_str()),
                "unknown job field {key:?}"
            );
        }
        let text = |key: &str| merged.get(key).and_then(Value::as_str).map(str::to_owned);
        let packages = match merged.get("packages") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .context("packages must be strings")
                })
                .collect::<Result<_>>()?,
            Some(Value::Object(items)) if items.is_empty() => Vec::new(),
            Some(_) => anyhow::bail!("packages must be a list of names"),
        };
        let spec = Self {
            name: text("name").context("job requires a string name")?,
            run: text("run").context("job requires run = \"shell script\"")?,
            shell: text("shell"),
            packages,
            system: text("system").unwrap_or_else(|| default_system.to_owned()),
            timeout_seconds: merged
                .get("timeout")
                .map(parse_duration)
                .transpose()?
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        };
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<()> {
        crate::repo_config::validate_recipe_name(&self.name)
            .with_context(|| format!("invalid job name {:?}", self.name))?;
        ensure!(
            !self.run.trim().is_empty() && self.run.len() <= MAX_SCRIPT,
            "job {} needs a run script of at most 64 KiB",
            self.name
        );
        if let Some(shell) = &self.shell {
            let attribute = shell.strip_prefix(".#").with_context(|| {
                format!(
                    "job {}: shell must name a devShell as \".#name\"",
                    self.name
                )
            })?;
            ensure!(
                package_name(attribute) && !attribute.contains(':'),
                "job {}: invalid shell attribute",
                self.name
            );
            ensure!(
                self.packages.is_empty(),
                "job {}: set shell or packages, not both",
                self.name
            );
        }
        ensure!(
            self.packages.len() <= MAX_PACKAGES
                && self.packages.iter().all(|name| package_name(name)),
            "job {}: packages must be at most {MAX_PACKAGES} nixpkgs names or flake references",
            self.name
        );
        crate::builder::validate_word(&self.system)?;
        ensure!(
            (1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds),
            "job {}: timeout must be between 1s and 24h",
            self.name
        );
        Ok(())
    }
}

pub fn validate_all(jobs: &[JobSpec]) -> Result<()> {
    ensure!(
        jobs.len() <= MAX_JOBS,
        "at most {MAX_JOBS} jobs are allowed"
    );
    let mut names = std::collections::HashSet::new();
    for job in jobs {
        job.validate()?;
        ensure!(names.insert(&job.name), "duplicate job name {}", job.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jobs_merge_defaults_and_reject_invalid_fields() -> Result<()> {
        let defaults = json!({"shell": ".#ci", "timeout": "30m"});
        let job = JobSpec::from_lua(
            &defaults,
            &json!({"name": "test", "run": "cargo test"}),
            "x86_64-linux",
        )?;
        assert_eq!(job.shell.as_deref(), Some(".#ci"));
        assert_eq!(job.timeout_seconds, 1800);
        assert_eq!(job.system, "x86_64-linux");
        let packaged = JobSpec::from_lua(
            &json!({}),
            &json!({"name": "hello", "run": "hello", "packages": ["hello", "python3Packages.pytest", "github:owner/tool#cli"], "timeout": 90}),
            "aarch64-linux",
        )?;
        assert_eq!(packaged.packages.len(), 3);
        assert_eq!(packaged.timeout_seconds, 90);
        for fields in [
            json!({"name": "x"}),
            json!({"name": "bad name", "run": "x"}),
            json!({"name": "x", "run": "x", "shell": "devShells.ci"}),
            json!({"name": "x", "run": "x", "shell": ".#ci", "packages": ["hello"]}),
            json!({"name": "x", "run": "x", "packages": ["rm -rf"]}),
            json!({"name": "x", "run": "x", "timeout": "2d"}),
            json!({"name": "x", "run": "x", "unknown": true}),
        ] {
            assert!(
                JobSpec::from_lua(&json!({}), &fields, "x86_64-linux").is_err(),
                "{fields}"
            );
        }
        let twice = vec![job.clone(), job];
        assert!(validate_all(&twice).is_err());
        Ok(())
    }
}
