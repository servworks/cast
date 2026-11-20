use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub const COUNT: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub size: u64,
}

pub fn validate_name(name: &str) -> Result<()> {
    crate::repo_config::validate_recipe_name(name)
        .with_context(|| format!("invalid artifact name {name:?}"))?;
    ensure!(
        !name.starts_with(['.', '-']),
        "artifact names must not start with . or -"
    );
    Ok(())
}

pub fn file_name(name: &str) -> String {
    format!("{name}.tar")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain_file_names() {
        for name in ["dist", "app-1.2_x86.64", "a"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            ".hidden",
            "-x",
            "a/b",
            "a b",
            &"x".repeat(65),
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }
}
