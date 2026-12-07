use anyhow::Result;
use muros::server::config::Config;

#[test]
fn documented_toml_examples_match_typed_configuration() -> Result<()> {
    for page in [
        include_str!("../book/src/authentication.md"),
        include_str!("../book/src/publishing.md"),
    ] {
        for block in page.split("```toml\n").skip(1) {
            let example = block.split("```").next().unwrap();
            let config: Config = toml::from_str(example)?;
            config.validate()?;
        }
    }
    let config: Config = toml::from_str(include_str!("../src/server/config-template.toml"))?;
    config.validate()?;
    let config: Config = toml::from_str(include_str!("../server.example.toml"))?;
    config.validate()?;
    Ok(())
}

#[test]
fn documented_lua_examples_and_selfhost_plan_execute() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = 'example'",
    )?;
    let context = muros::server::core::recipes::RunContext {
        branch: "main".into(),
        default_branch: "main".into(),
        commit: "a".repeat(40),
        changed_files: vec!["src/main.rs".into()],
        ..Default::default()
    };
    for page in [
        include_str!("../book/src/recipes.md"),
        include_str!("../book/src/configuration.md"),
        include_str!("../book/src/discovery.md"),
        include_str!("../book/src/cutover.md"),
        include_str!("../README.md"),
    ] {
        for block in page.split("```lua\n").skip(1) {
            let example = block.split("```").next().unwrap();
            std::fs::write(root.path().join(".muros.lua"), example)?;
            let report = muros::server::core::recipes::evaluate(
                root.path(),
                ".muros.lua",
                &context,
                &Default::default(),
            );
            let config = report.config()?;
            assert!(
                !config.recipes.unwrap().is_empty()
                    || config.jobs.is_some_and(|jobs| !jobs.is_empty())
            );
        }
    }
    std::fs::write(
        root.path().join(".muros.lua"),
        include_str!("../tests/vm/selfhost.muros.lua"),
    )?;
    let config = muros::server::core::recipes::evaluate(
        root.path(),
        ".muros.lua",
        &context,
        &Default::default(),
    )
    .config()?;
    let recipes = config.recipes.as_ref().unwrap();
    assert_eq!(recipes.len(), 1);
    assert_eq!(recipes[0].name, "ci");
    assert_eq!(recipes[0].attribute.as_deref(), Some("ci.x86_64-linux"));
    assert_eq!(recipes[0].flake_dir, std::path::Path::new("source"));
    assert_eq!(recipes[0].cache.default.as_deref(), Some("muros-ci"));
    assert!(!recipes[0].cache.pin);
    Ok(())
}

#[test]
fn documented_repository_cache_rules_execute() -> Result<()> {
    let root = tempfile::tempdir()?;
    let example = include_str!("../book/src/configuration.md")
        .split("```lua\n")
        .nth(1)
        .unwrap()
        .split("```")
        .next()
        .unwrap();
    std::fs::write(root.path().join(".muros.lua"), example)?;
    let config = muros::server::core::recipes::evaluate(
        root.path(),
        ".muros.lua",
        &Default::default(),
        &Default::default(),
    )
    .config()?;
    assert_eq!(config.cache.default.as_deref(), Some("packages"));
    let target = config.publish_target(
        "checks::checks.x86_64-linux.development",
        "x86_64-linux",
        true,
    )?;
    assert_eq!(target.cache, "development");
    assert!(
        config
            .publish_target("checks::checks.x86_64-linux.upstream", "x86_64-linux", true)?
            .pin
            .is_none()
    );
    Ok(())
}
