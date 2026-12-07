use anyhow::{Result, ensure};
use glob::{MatchOptions, Pattern};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Push,
    Tag,
    PushOrTag,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TriggerRules {
    pub mode: Mode,
    pub branches: Vec<String>,
    pub branches_ignore: Vec<String>,
    pub tags: Vec<String>,
    pub tags_ignore: Vec<String>,
    pub paths: Vec<String>,
    pub paths_ignore: Vec<String>,
    pub manual: bool,
}

impl Default for TriggerRules {
    fn default() -> Self {
        Self {
            mode: Mode::Push,
            branches: Vec::new(),
            branches_ignore: Vec::new(),
            tags: vec!["v*".into()],
            tags_ignore: Vec::new(),
            paths: Vec::new(),
            paths_ignore: Vec::new(),
            manual: true,
        }
    }
}

impl TriggerRules {
    pub fn validate(&self) -> Result<()> {
        for list in [
            &self.branches,
            &self.branches_ignore,
            &self.tags,
            &self.tags_ignore,
            &self.paths,
            &self.paths_ignore,
        ] {
            ensure!(
                list.len() <= 64,
                "at most 64 patterns per trigger field are allowed"
            );
            for pattern in list {
                ensure!(
                    !pattern.is_empty()
                        && pattern.len() <= 512
                        && !pattern.chars().any(char::is_control),
                    "invalid trigger pattern"
                );
                Pattern::new(pattern)?;
            }
        }
        for pattern in self.paths.iter().chain(&self.paths_ignore) {
            crate::server::core::recipes::validate_path(pattern)?;
        }
        ensure!(
            !matches!(self.mode, Mode::Tag | Mode::PushOrTag) || !self.tags.is_empty(),
            "tag triggers require at least one tag pattern"
        );
        Ok(())
    }

    pub fn branch(&self, branch: &str, default_branch: &str) -> bool {
        (if self.branches.is_empty() {
            branch == default_branch
        } else {
            matches(&self.branches, branch, false)
        }) && !matches(&self.branches_ignore, branch, false)
    }

    pub fn tag(&self, tag: &str) -> bool {
        matches(&self.tags, tag, false) && !matches(&self.tags_ignore, tag, false)
    }

    pub fn filters_paths(&self) -> bool {
        !self.paths.is_empty() || !self.paths_ignore.is_empty()
    }

    pub fn changed(&self, changes: &crate::server::core::git::Changes) -> bool {
        if !self.filters_paths() || !changes.complete {
            return true;
        }
        changes.files.iter().any(|path| {
            (self.paths.is_empty() || matches(&self.paths, path, true))
                && !matches(&self.paths_ignore, path, true)
        })
    }
}

fn matches(patterns: &[String], value: &str, path: bool) -> bool {
    patterns.iter().any(|pattern| {
        Pattern::new(pattern).is_ok_and(|pattern| {
            pattern.matches_with(
                value,
                MatchOptions {
                    case_sensitive: true,
                    require_literal_separator: path,
                    require_literal_leading_dot: false,
                },
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_excludes_and_path_filters_compose() -> Result<()> {
        let rules = TriggerRules {
            mode: Mode::Tag,
            branches: vec!["main".into(), "release/*".into()],
            branches_ignore: vec!["release/old".into()],
            tags_ignore: vec!["*-rc*".into()],
            paths: vec!["src/**".into(), "Cargo.*".into()],
            paths_ignore: vec!["src/docs/**".into()],
            ..Default::default()
        };
        rules.validate()?;
        assert!(rules.branch("release/1", "develop"));
        assert!(!rules.branch("release/old", "release/old"));
        assert!(!rules.branch("develop", "develop"));
        assert!(rules.tag("v0.6.4"));
        assert!(!rules.tag("v0.6.4-rc1"));
        let changes = |files: &[&str], complete| crate::server::core::git::Changes {
            files: files.iter().map(|file| (*file).to_owned()).collect(),
            complete,
        };
        assert!(rules.changed(&changes(&["src/main.rs"], true)));
        assert!(!rules.changed(&changes(&["src/docs/readme.md", "README.md"], true)));
        assert!(rules.changed(&changes(&["src/docs/readme.md"], false)));
        assert!(TriggerRules::default().changed(&changes(&[], true)));
        assert!(rules.filters_paths() && !TriggerRules::default().filters_paths());
        Ok(())
    }
}
