use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 3600;

fn enabled() -> bool {
    true
}
const MAX_TIMEOUT_SECONDS: u64 = 24 * 3600;
const MAX_JOBS: usize = 256;
const MAX_PACKAGES: usize = 128;
const MAX_SCRIPT: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_shell: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    pub system: String,
    pub timeout_seconds: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    #[serde(default, skip_serializing_if = "When::is_success")]
    pub when: When,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cacheable: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub function: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<Cache>,
    #[serde(default = "enabled", skip_serializing_if = "Clone::clone")]
    pub cancel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    #[serde(default = "enabled", skip_serializing_if = "Clone::clone")]
    pub network: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish: Option<JobPublish>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobPublish {
    pub cache: String,
    #[serde(default = "default_publish_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default)]
    pub latest: bool,
    #[serde(default)]
    pub allow_nix_linked: bool,
}

fn default_publish_kind() -> String {
    "file".into()
}

impl JobPublish {
    pub fn validate(&self) -> Result<()> {
        crate::server::core::publish::validate_cache_name(&self.cache)?;
        ensure!(
            matches!(self.kind.as_str(), "file" | "release"),
            "publish.kind must be \"file\" or \"release\""
        );
        if let Some(p) = &self.path {
            ensure!(
                !p.is_empty()
                    && p.len() <= 256
                    && !p.starts_with('/')
                    && !p.ends_with('/')
                    && !p.contains(['%', '?', '#', '\\'])
                    && !p.chars().any(|c| c.is_control() || c.is_whitespace())
                    && !p
                        .split('/')
                        .any(|seg| seg.is_empty() || seg == "." || seg == ".."),
                "publish.path must be a normalized relative template"
            );
        }
        if let Some(pl) = &self.platform {
            crate::server::core::builder::validate_word(pl)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    pub key: String,
    pub paths: Vec<String>,
}

impl Cache {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.key.is_empty()
                && self.key.len() <= 128
                && !self.key.starts_with('.')
                && self
                    .key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
            "cache keys are 1 to 128 letters, digits, dots, dashes or underscores"
        );
        ensure!(
            !self.paths.is_empty() && self.paths.len() <= 16,
            "a cache needs 1 to 16 paths"
        );
        for path in &self.paths {
            let relative = path.strip_prefix("~/").unwrap_or(path);
            ensure!(
                !relative.is_empty()
                    && relative.len() <= 256
                    && !relative.starts_with('/')
                    && !relative
                        .split('/')
                        .any(|part| part.is_empty() || part == "." || part == "..")
                    && !relative
                        .chars()
                        .any(|c| c.is_control() || "*?[".contains(c)),
                "cache paths are plain relative paths, or start with ~/: {path:?}"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum When {
    #[default]
    Success,
    Failure,
    Always,
}

impl When {
    fn is_success(&self) -> bool {
        *self == Self::Success
    }

    pub fn admits(self, all_succeeded: bool) -> bool {
        match self {
            Self::Success => all_succeeded,
            Self::Failure => !all_succeeded,
            Self::Always => true,
        }
    }
}

fn strings(value: Option<&Value>, field: &str) -> Result<Vec<String>> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("{field} must be strings"))
            })
            .collect(),
        Some(Value::Object(items)) if items.is_empty() => Ok(Vec::new()),
        Some(_) => anyhow::bail!("{field} must be a list"),
    }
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

/// Checks `cast.defaults` on its own: known fields with valid values, nothing a job alone sets.
pub fn validate_defaults(defaults: &Value) -> Result<()> {
    let probe = serde_json::json!({ "name": "defaults", "run": "true" });
    JobSpec::from_lua(defaults, &probe, "x86_64-linux")
        .map(|_| ())
        .context("cast.defaults")
}

impl JobSpec {
    pub fn from_lua(defaults: &Value, fields: &Value, default_system: &str) -> Result<Self> {
        let mut merged = serde_json::Map::new();
        let own = |key: &str| fields.get(key).is_some();
        for (source, inherited) in [(defaults, true), (fields, false)] {
            if let Some(object) = source.as_object() {
                for (key, value) in object {
                    ensure!(
                        !(inherited && matches!(key.as_str(), "function" | "run" | "name")),
                        "cast.defaults cannot set {key}"
                    );
                    let replaced = match key.as_str() {
                        "shell" => own("packages"),
                        "packages" => own("shell"),
                        _ => false,
                    };
                    if !(inherited && replaced) {
                        merged.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        let function = merged
            .get("function")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for key in merged.keys() {
            ensure!(
                [
                    "name",
                    "desc",
                    "run",
                    "shell",
                    "packages",
                    "system",
                    "timeout",
                    "needs",
                    "when",
                    "optional",
                    "inputs",
                    "cacheable",
                    "artifacts",
                    "secrets",
                    "function",
                    "cache",
                    "cancel",
                    "concurrency",
                    "labels",
                    "features",
                    "network",
                    "resources",
                    "publish"
                ]
                .contains(&key.as_str()),
                "unknown job field {key:?}"
            );
        }
        for key in ["name", "desc", "shell", "system", "concurrency"]
            .into_iter()
            .chain((!function).then_some("run"))
        {
            ensure!(
                merged.get(key).is_none_or(Value::is_string),
                "job field {key} must be a string"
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
        let when = match merged.get("when") {
            None => When::Success,
            Some(value) => serde_json::from_value(value.clone())
                .context("when must be \"success\", \"failure\" or \"always\"")?,
        };
        let optional = match merged.get("optional") {
            None => false,
            Some(value) => value.as_bool().context("optional must be a boolean")?,
        };
        let spec = Self {
            needs: strings(merged.get("needs"), "needs")?,
            inputs: strings(merged.get("inputs"), "inputs")?,
            cacheable: match merged.get("cacheable") {
                None => None,
                Some(value) => Some(value.as_bool().context("cacheable must be a boolean")?),
            },
            artifacts: strings(merged.get("artifacts"), "artifacts")?,
            secrets: strings(merged.get("secrets"), "secrets")?,
            when,
            optional,
            name: text("name").context("job requires a string name")?,
            desc: text("desc"),
            run: if function {
                String::new()
            } else {
                text("run").context("job requires run = \"shell script\" or a function")?
            },
            function,
            cache: merged
                .get("cache")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .context("cache must be { key = \"...\", paths = { ... } }")?,
            cancel: match merged.get("cancel") {
                None => true,
                Some(value) => value.as_bool().context("cancel must be a boolean")?,
            },
            concurrency: text("concurrency"),
            labels: strings(merged.get("labels"), "labels")?,
            features: strings(merged.get("features"), "features")?,
            network: match merged.get("network") {
                None => true,
                Some(value) => value.as_bool().context("network must be a boolean")?,
            },
            resources: merged
                .get("resources")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .context("resources must be { memory = \"8G\", cpus = 4 }")?,
            publish: merged
                .get("publish")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .context("publish must be { cache = \"...\", kind = \"file\"|\"release\", ... }")?,
            shell: text("shell"),
            auto_shell: false,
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
        crate::server::core::repo_config::validate_recipe_name(&self.name)
            .with_context(|| format!("invalid job name {:?}", self.name))?;
        ensure!(
            if self.function {
                self.run.is_empty()
            } else {
                !self.run.trim().is_empty() && self.run.len() <= MAX_SCRIPT
            },
            "job {} needs a run script of at most 64 KiB or a run function",
            self.name
        );
        if self.auto_shell {
            ensure!(
                self.shell.is_none() && self.packages.is_empty(),
                "job {}: auto_shell cannot be combined with shell or packages",
                self.name
            );
        }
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
        crate::server::core::builder::validate_word(&self.system)?;
        if let Some(desc) = &self.desc {
            ensure!(
                !desc.is_empty() && desc.len() <= 256 && !desc.chars().any(char::is_control),
                "job {}: desc must be 1 to 256 single-line characters",
                self.name
            );
        }
        ensure!(
            self.inputs.len() <= 64,
            "job {}: at most 64 input patterns",
            self.name
        );
        for pattern in &self.inputs {
            crate::server::core::step::validate_pattern(pattern)?;
        }
        ensure!(
            self.artifacts.len() <= 32,
            "job {}: at most 32 artifact patterns",
            self.name
        );
        ensure!(
            self.secrets.len() <= 32
                && self.secrets.iter().all(|name| {
                    !name.is_empty()
                        && name.len() <= 64
                        && name.as_bytes()[0].is_ascii_uppercase()
                        && name.bytes().all(|byte| {
                            byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                        })
                }),
            "job {}: secrets are at most 32 uppercase names",
            self.name
        );
        ensure!(
            self.labels.len() <= 16
                && self
                    .labels
                    .iter()
                    .all(|label| crate::server::core::builder::validate_word(label).is_ok()),
            "job {}: labels are at most 16 worker labels",
            self.name
        );
        ensure!(
            self.features
                .iter()
                .all(|feature| FEATURES.contains(&feature.as_str())),
            "job {}: features are {FEATURES:?}",
            self.name
        );
        if let Some(resources) = &self.resources {
            resources
                .validate()
                .with_context(|| format!("job {}: invalid resources", self.name))?;
        }
        if let Some(publish) = &self.publish {
            publish
                .validate()
                .with_context(|| format!("job {}: invalid publish", self.name))?;
        }
        if let Some(group) = &self.concurrency {
            crate::server::core::repo_config::validate_recipe_name(group)
                .with_context(|| format!("job {}: invalid concurrency group", self.name))?;
        }
        if let Some(cache) = &self.cache {
            cache
                .validate()
                .with_context(|| format!("job {}: invalid cache", self.name))?;
        }
        for pattern in &self.artifacts {
            crate::server::core::step::validate_pattern(pattern)?;
        }
        ensure!(
            (1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds),
            "job {}: timeout must be between 1s and 24h",
            self.name
        );
        Ok(())
    }
}

impl JobSpec {
    pub fn digest(&self) -> Result<String> {
        use sha2::Digest;
        Ok(hex::encode(sha2::Sha256::digest(serde_json::to_vec(self)?)))
    }

    pub fn is_action_cacheable(&self) -> bool {
        if self.network
            || !self.secrets.is_empty()
            || self.cache.is_some()
            || self.inputs.is_empty()
            || self.publish.is_some()
        {
            return false;
        }
        self.cacheable.unwrap_or(true)
    }
}

pub const FEATURES: [&str; 2] = ["kvm", "userns"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
}

impl Resources {
    pub fn validate(&self) -> Result<()> {
        if let Some(memory) = &self.memory {
            let (number, unit) = memory.split_at(memory.len().saturating_sub(1));
            ensure!(
                !number.is_empty()
                    && number.len() <= 6
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                    && matches!(unit, "K" | "M" | "G"),
                "resources.memory is a size like \"512M\" or \"8G\""
            );
        }
        if let Some(cpus) = self.cpus {
            ensure!((1..=256).contains(&cpus), "resources.cpus is 1 to 256");
        }
        Ok(())
    }
}

impl JobSpec {
    pub fn worker_flags(&self) -> String {
        let mut flags: Vec<String> = Vec::new();
        if !self.network {
            flags.push("nonet".into());
        }
        flags.extend(self.features.iter().cloned());
        if let Some(resources) = &self.resources {
            if let Some(memory) = &resources.memory {
                flags.push(format!("memory={memory}"));
            }
            if let Some(cpus) = resources.cpus {
                flags.push(format!("cpus={cpus}"));
            }
        }
        if flags.is_empty() {
            "-".into()
        } else {
            flags.join(",")
        }
    }

    pub fn worker_labels(&self) -> Vec<String> {
        let mut labels = self.labels.clone();
        labels.extend(self.features.iter().cloned());
        labels.sort();
        labels.dedup();
        labels
    }
}

pub fn validate_all(jobs: &[JobSpec], recipes: &[String]) -> Result<()> {
    ensure!(
        jobs.len() <= MAX_JOBS,
        "at most {MAX_JOBS} jobs are allowed"
    );
    let mut names = std::collections::HashSet::new();
    for job in jobs {
        job.validate()?;
        ensure!(
            names.insert(job.name.as_str()),
            "duplicate job name {}",
            job.name
        );
    }
    for job in jobs {
        for need in &job.needs {
            ensure!(
                names.contains(need.as_str()) || recipes.contains(need),
                "job {} needs {need}, which is neither a job nor a recipe",
                job.name
            );
        }
    }
    let graph: std::collections::HashMap<&str, &[String]> = jobs
        .iter()
        .map(|job| (job.name.as_str(), job.needs.as_slice()))
        .collect();
    fn visit<'a>(
        name: &'a str,
        graph: &std::collections::HashMap<&'a str, &'a [String]>,
        visiting: &mut Vec<&'a str>,
        done: &mut std::collections::HashSet<&'a str>,
    ) -> Result<()> {
        if done.contains(name) {
            return Ok(());
        }
        ensure!(
            !visiting.contains(&name),
            "jobs form a cycle: {} -> {name}",
            visiting.join(" -> ")
        );
        visiting.push(name);
        for need in graph.get(name).copied().unwrap_or_default() {
            if graph.contains_key(need.as_str()) {
                visit(need, graph, visiting, done)?;
            }
        }
        visiting.pop();
        done.insert(name);
        Ok(())
    }
    let mut done = std::collections::HashSet::new();
    for job in jobs {
        visit(&job.name, &graph, &mut Vec::new(), &mut done)?;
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
        assert!(validate_all(&twice, &[]).is_err());

        for bad_path in [
            "",
            "/abs/path",
            "trailing/",
            "a//b",
            "a/./b",
            "a/../b",
            "a%2fb",
            "a?q=1",
            "a#frag",
            "a\\b",
            "a b",
            "a\nb",
        ] {
            let pub_cfg = JobPublish {
                cache: "releases".into(),
                kind: "file".into(),
                path: Some(bad_path.into()),
                platform: None,
                latest: false,
                allow_nix_linked: false,
            };
            assert!(pub_cfg.validate().is_err(), "{bad_path:?}");
        }
        let good_pub = JobPublish {
            cache: "releases".into(),
            kind: "file".into(),
            path: Some("ci/{repo}/{tag}/{file}".into()),
            platform: Some("x86_64-linux".into()),
            latest: true,
            allow_nix_linked: false,
        };
        good_pub.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod graph_tests {
    use super::*;
    use serde_json::json;

    fn job(name: &str, extra: Value) -> JobSpec {
        let mut fields = json!({"name": name, "run": "true"});
        fields
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        JobSpec::from_lua(&json!({}), &fields, "x86_64-linux").unwrap()
    }

    #[test]
    fn needs_reference_known_names_without_cycles() {
        let build = job("build", json!({}));
        let test = job(
            "test",
            json!({"needs": ["build", "static"], "when": "always", "optional": true}),
        );
        assert_eq!(test.when, When::Always);
        assert!(test.optional);
        validate_all(&[build.clone(), test.clone()], &["static".into()]).unwrap();
        assert!(validate_all(&[build.clone(), test.clone()], &[]).is_err());
        let first = job("first", json!({"needs": ["second"]}));
        let second = job("second", json!({"needs": ["first"]}));
        assert!(validate_all(&[first, second], &[]).is_err());
        assert!(
            JobSpec::from_lua(
                &json!({}),
                &json!({"name": "x", "run": "true", "when": "sometimes"}),
                "x86_64-linux"
            )
            .is_err()
        );
        assert!(
            When::Failure.admits(false) && !When::Failure.admits(true) && When::Always.admits(true)
        );
    }
}
