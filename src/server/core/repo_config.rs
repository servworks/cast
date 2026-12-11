use std::path::{Component, PathBuf};

use anyhow::{Context, Result, ensure};
use glob::Pattern;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoConfig {
    pub flake_dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    pub discovery: Vec<DiscoveryRoot>,
    pub lock_file: PathBuf,
    #[serde(alias = "build_branches")]
    pub branches: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<crate::server::core::triggers::TriggerRules>,
    pub cache: CacheConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipes: Option<Vec<Recipe>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Vec<crate::server::core::jobs::JobSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<crate::server::core::schedule::Schedule>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<crate::server::core::schedule::Input>>,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            flake_dir: ".".into(),
            attribute: None,
            discovery: vec![DiscoveryRoot::Packages, DiscoveryRoot::Checks],
            lock_file: "flake.lock".into(),
            branches: Vec::new(),
            trigger: None,
            cache: CacheConfig::default(),
            recipes: None,
            jobs: None,
            schedules: None,
            inputs: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    pub flake_dir: PathBuf,
    pub attribute: Option<String>,
    #[serde(default = "default_discovery")]
    pub discovery: Vec<DiscoveryRoot>,
    pub lock_file: PathBuf,
    pub cache: CacheConfig,
}

impl Recipe {
    pub fn config(&self) -> RepoConfig {
        RepoConfig {
            flake_dir: self.flake_dir.clone(),
            attribute: self.attribute.clone(),
            discovery: self.discovery.clone(),
            lock_file: self.lock_file.clone(),
            cache: self.cache.clone(),
            ..Default::default()
        }
    }

    pub fn job_attr(&self, attr: &str) -> String {
        format!("{}::{attr}", self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiscoveryRoot {
    Packages,
    Checks,
    HydraJobs,
    NixosConfigurations,
    DarwinConfigurations,
    Formatter,
    DevShells,
}

fn default_discovery() -> Vec<DiscoveryRoot> {
    vec![DiscoveryRoot::Packages, DiscoveryRoot::Checks]
}

impl DiscoveryRoot {
    pub fn name(self) -> &'static str {
        match self {
            Self::Packages => "packages",
            Self::Checks => "checks",
            Self::HydraJobs => "hydraJobs",
            Self::NixosConfigurations => "nixosConfigurations",
            Self::DarwinConfigurations => "darwinConfigurations",
            Self::Formatter => "formatter",
            Self::DevShells => "devShells",
        }
    }

    fn expression(self) -> String {
        let name = self.name();
        match self {
            Self::NixosConfigurations => format!(
                "{name} = builtins.mapAttrs (_: c: c.config.system.build.toplevel) (f.outputs.{name} or {{}});"
            ),
            Self::DarwinConfigurations => {
                format!("{name} = builtins.mapAttrs (_: c: c.system) (f.outputs.{name} or {{}});")
            }
            _ => format!("{name} = f.outputs.{name} or {{}};"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub default: Option<String>,
    pub pin: bool,
    pub pin_name: String,
    pub no_pin: Vec<String>,
    pub rules: IndexMap<String, String>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            default: None,
            pin: false,
            pin_name: "{name}".into(),
            no_pin: Vec::new(),
            rules: IndexMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishTarget {
    pub cache: String,
    pub pin: Option<String>,
}

impl RepoConfig {
    pub fn snapshot(&self) -> Result<serde_json::Value> {
        let mut value = serde_json::to_value(self)?;
        value["cache"]["rules"] =
            serde_json::to_value(self.cache.rules.iter().collect::<Vec<_>>())?;
        if let Some(recipes) = &self.recipes {
            for (index, recipe) in recipes.iter().enumerate() {
                value["recipes"][index]["cache"]["rules"] =
                    serde_json::to_value(recipe.cache.rules.iter().collect::<Vec<_>>())?;
            }
        }
        Ok(value)
    }

    pub fn from_snapshot(mut value: serde_json::Value) -> Result<Self> {
        let recipes = value
            .as_object_mut()
            .and_then(|value| value.remove("recipes"));
        let rules = value
            .get_mut("cache")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|cache| cache.remove("rules"));
        let mut config: Self = serde_json::from_value(value)?;
        if let Some(rules) = rules {
            if rules.is_array() {
                for (pattern, cache) in serde_json::from_value::<Vec<(String, String)>>(rules)? {
                    ensure!(
                        config.cache.rules.insert(pattern, cache).is_none(),
                        "duplicate persisted cache rule"
                    );
                }
            } else {
                config.cache.rules = serde_json::from_value(rules)?;
                ensure!(
                    config.cache.rules.len() <= 1,
                    "legacy cache rule order is unavailable; restart the run to re-evaluate its exact commit"
                );
            }
        }
        if let Some(recipes) = recipes.filter(|value| !value.is_null()) {
            let recipes = recipes.as_array().context("recipes must be an array")?;
            let mut restored = Vec::new();
            for recipe in recipes {
                let mut recipe = recipe.clone();
                let name = recipe
                    .as_object_mut()
                    .and_then(|value| value.remove("name"))
                    .context("recipe name missing")?;
                let name = name
                    .as_str()
                    .context("recipe name must be a string")?
                    .to_owned();
                let desc = recipe
                    .as_object_mut()
                    .and_then(|value| value.remove("desc"))
                    .and_then(|value| value.as_str().map(str::to_owned));
                let settings = Self::from_snapshot(recipe)?;
                ensure!(settings.recipes.is_none(), "nested recipes are not allowed");
                restored.push(Recipe {
                    name,
                    desc,
                    flake_dir: settings.flake_dir,
                    attribute: settings.attribute,
                    discovery: settings.discovery,
                    lock_file: settings.lock_file,
                    cache: settings.cache,
                });
            }
            config.recipes = Some(restored);
        }
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(trigger) = &self.trigger {
            trigger.validate()?;
        }
        if let Some(recipes) = &self.recipes {
            ensure!(recipes.len() <= 128, "at most 128 recipes are allowed");
            let mut names = std::collections::HashSet::new();
            for recipe in recipes {
                validate_recipe_name(&recipe.name)?;
                ensure!(names.insert(&recipe.name), "duplicate recipe name");
                recipe.config().validate()?;
            }
        }
        crate::server::core::schedule::validate(
            self.schedules.as_deref().unwrap_or_default(),
            self.inputs.as_deref().unwrap_or_default(),
        )?;
        if let Some(jobs) = &self.jobs {
            let names: Vec<String> = self
                .recipes
                .iter()
                .flatten()
                .map(|recipe| recipe.name.clone())
                .collect();
            crate::server::core::jobs::validate_all(jobs, &names)?;
            let recipes: std::collections::HashSet<_> = self
                .recipes
                .iter()
                .flatten()
                .map(|recipe| &recipe.name)
                .collect();
            ensure!(
                jobs.iter().all(|job| !recipes.contains(&job.name)),
                "a job and a recipe cannot share a name"
            );
        }
        for path in [&self.flake_dir, &self.lock_file] {
            ensure!(
                !path.as_os_str().is_empty()
                    && path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
                "repo paths must remain within the worktree"
            );
        }
        if let Some(attribute) = &self.attribute {
            ensure!(
                !attribute.is_empty() && !attribute.chars().any(char::is_control),
                "invalid flake attribute"
            );
        }
        let roots: std::collections::HashSet<_> = self.discovery.iter().collect();
        ensure!(
            !roots.is_empty() && roots.len() == self.discovery.len(),
            "discovery must contain distinct, recognized build roots"
        );
        if let Some(default) = &self.cache.default {
            super::publish::validate_cache_name(default)?;
        }
        for (pattern, cache) in &self.cache.rules {
            Pattern::new(pattern)?;
            super::publish::validate_cache_name(cache)?;
        }
        for pattern in &self.cache.no_pin {
            Pattern::new(pattern)?;
        }
        for pattern in &self.branches {
            Pattern::new(pattern)?;
        }
        Ok(())
    }

    pub fn validate_source(&self) -> Result<()> {
        ensure!(
            self.trigger.is_none() || self.branches.is_empty(),
            "branches has no effect when trigger is set; list branch patterns in trigger.branches"
        );
        self.validate_pin_templates()
    }

    fn validate_pin_templates(&self) -> Result<()> {
        let render = |config: &RepoConfig, recipe: Option<&str>| -> Result<()> {
            if !config.cache.pin {
                return Ok(());
            }
            let template = &config.cache.pin_name;
            ensure!(
                recipe.is_some() || !template.contains("{recipe}"),
                "pin name {template:?} uses {{recipe}}, which is only available inside recipes"
            );
            super::publish::validate_pin_name(
                &template
                    .replace("{recipe}", recipe.unwrap_or_default())
                    .replace("{name}", "package")
                    .replace("{system}", "x86_64-linux"),
            )
            .with_context(|| format!("invalid pin name template {template:?}"))
        };
        match &self.recipes {
            Some(recipes) => recipes
                .iter()
                .try_for_each(|recipe| render(&recipe.config(), Some(&recipe.name))),
            None => render(self, None),
        }
    }

    pub fn selection(&self) -> String {
        self.attribute.clone().unwrap_or_else(|| {
            self.discovery
                .iter()
                .map(|root| root.name())
                .collect::<Vec<_>>()
                .join(", ")
        })
    }

    pub fn discovery_expression(&self) -> Option<String> {
        self.attribute.is_none().then(|| {
            format!(
                "f: {{ {} }}",
                self.discovery
                    .iter()
                    .map(|root| root.expression())
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
    }

    pub fn trigger_rules(
        &self,
        default_branch: &str,
    ) -> crate::server::core::triggers::TriggerRules {
        self.trigger
            .clone()
            .unwrap_or_else(|| crate::server::core::triggers::TriggerRules {
                branches: std::iter::once(default_branch.to_owned())
                    .chain(self.branches.clone())
                    .collect(),
                ..Default::default()
            })
    }

    pub fn publish_target(
        &self,
        attr: &str,
        system: &str,
        default_branch: bool,
    ) -> Result<PublishTarget> {
        self.publish_target_with_default(attr, system, default_branch, "packages")
    }

    pub fn publish_target_with_default(
        &self,
        attr: &str,
        system: &str,
        default_branch: bool,
        default_cache: &str,
    ) -> Result<PublishTarget> {
        self.validate()?;
        if let Some(recipes) = &self.recipes {
            let (name, attr) = attr
                .split_once("::")
                .context("recipe job has no namespace")?;
            let recipe = recipes
                .iter()
                .find(|recipe| recipe.name == name)
                .context("job recipe is absent from the persisted plan")?;
            let mut config = recipe.config();
            config.cache.pin_name = config.cache.pin_name.replace("{recipe}", name);
            return config.publish_target_with_default(attr, system, default_branch, default_cache);
        }
        super::publish::validate_cache_name(default_cache)?;
        let name = attr
            .rsplit('.')
            .next()
            .context("empty attribute")?
            .trim_matches('"');
        let mut cache = self
            .cache
            .default
            .as_deref()
            .unwrap_or(default_cache)
            .to_owned();
        for (pattern, target) in &self.cache.rules {
            if Pattern::new(pattern)?.matches(name) {
                cache.clone_from(target);
                break;
            }
        }
        let excluded = self
            .cache
            .no_pin
            .iter()
            .try_fold(false, |matched, pattern| {
                Ok::<_, anyhow::Error>(matched || Pattern::new(pattern)?.matches(name))
            })?;
        let pin = if default_branch && self.cache.pin && !excluded {
            let pin = self
                .cache
                .pin_name
                .replace("{name}", name)
                .replace("{system}", system);
            super::publish::validate_pin_name(&pin)?;
            Some(pin)
        } else {
            None
        };
        Ok(PublishTarget { cache, pin })
    }
}

pub fn validate_recipe_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !matches!(name, "." | "..")
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
        "invalid recipe name"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_templates_render_per_recipe_and_reject_recipe_outside_recipes() {
        let mut config = RepoConfig::default();
        config.cache.pin = true;
        config.cache.pin_name = "{recipe}-{name}".into();
        assert!(config.validate_pin_templates().is_err());
        config.cache.pin_name = "{name}-{system}".into();
        config.validate_pin_templates().unwrap();
        let mut cache = config.cache.clone();
        cache.pin_name = "{recipe}-{name}".into();
        let recipe = |name: &str, cache: CacheConfig| Recipe {
            name: name.into(),
            desc: None,
            flake_dir: ".".into(),
            attribute: None,
            discovery: default_discovery(),
            lock_file: "flake.lock".into(),
            cache,
        };
        config.recipes = Some(vec![recipe("static", cache.clone())]);
        config.validate_pin_templates().unwrap();
        cache.pin_name = "{recipe}/{name}".into();
        config.recipes = Some(vec![recipe("static", cache)]);
        assert!(config.validate_pin_templates().is_err());
        let mut both = RepoConfig {
            branches: vec!["release/*".into()],
            trigger: Some(Default::default()),
            ..Default::default()
        };
        assert!(both.validate_source().is_err());
        both.branches.clear();
        both.validate_source().unwrap();
    }

    #[test]
    fn explicit_cache_overrides_server_default() -> Result<()> {
        assert_eq!(
            RepoConfig::default()
                .publish_target_with_default("check", "system", true, "team+cache")?
                .cache,
            "team+cache"
        );
        let explicit: RepoConfig = toml::from_str("[cache]\ndefault = 'packages'")?;
        assert_eq!(
            explicit
                .publish_target_with_default("check", "system", true, "team+cache")?
                .cache,
            "packages"
        );
        Ok(())
    }

    #[test]
    fn cache_rules_preserve_file_order_and_pins_are_branch_scoped() -> Result<()> {
        let config: RepoConfig = toml::from_str(
            r#"
            [cache]
            pin = true
            pin_name = "{name}-{system}"
            no_pin = ["*-config"]
            [cache.rules]
            "kernel-*" = "kernels"
            "*" = "fallback"
        "#,
        )?;
        let target =
            config.publish_target("checks.x86_64-linux.kernel-test", "x86_64-linux", true)?;
        assert_eq!(target.cache, "kernels");
        assert_eq!(target.pin.as_deref(), Some("kernel-test-x86_64-linux"));
        assert_eq!(
            config
                .publish_target("kernel-test", "x86_64-linux", false)?
                .pin,
            None
        );
        assert_eq!(
            config
                .publish_target("host-config", "x86_64-linux", true)?
                .pin,
            None
        );
        assert_eq!(
            config.publish_target("checks.x86_64-linux.\"kernel-test\"", "x86_64-linux", true)?,
            target
        );
        Ok(())
    }

    #[test]
    fn persisted_cache_rules_survive_json_object_reordering() -> Result<()> {
        let config: RepoConfig =
            toml::from_str("[cache.rules]\n'kernel-*' = 'kernels'\n'*' = 'packages'")?;
        let snapshot = config.snapshot()?;
        assert_eq!(
            snapshot["cache"]["rules"],
            serde_json::json!([["kernel-*", "kernels"], ["*", "packages"]])
        );
        let restored =
            RepoConfig::from_snapshot(serde_json::from_str(&serde_json::to_string(&snapshot)?)?)?;
        assert_eq!(
            restored
                .publish_target("kernel-test", "x86_64-linux", true)?
                .cache,
            "kernels"
        );
        assert_eq!(
            restored
                .publish_target("other", "x86_64-linux", true)?
                .cache,
            "packages"
        );
        assert!(RepoConfig::from_snapshot(serde_json::to_value(&config)?).is_err());
        assert!(
            RepoConfig::from_snapshot(
                serde_json::json!({"cache":{"rules":[["*","one"],["*","two"]]}})
            )
            .is_err()
        );
        assert!(RepoConfig::from_snapshot(serde_json::to_value(RepoConfig::default())?).is_ok());
        Ok(())
    }

    #[test]
    fn rejects_escaping_paths_and_invalid_patterns() {
        for content in [
            "flake_dir = '../secret'",
            "lock_file = '/etc/passwd'",
            "[cache.rules]\n'[' = 'broken'",
        ] {
            assert!(
                toml::from_str::<RepoConfig>(content)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }
}
