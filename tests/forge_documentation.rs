use anyhow::Result;
use muros::server::forge::config::Config;

#[test]
fn documented_configuration_parses_and_validates() -> Result<()> {
    let page = include_str!("../book/src/forges.md");
    let mut blocks = 0;
    for block in page.split("```toml\n").skip(1) {
        let example = block.split("```").next().unwrap();
        let config: Config = toml::from_str(example)?;
        config.validate()?;
        blocks += 1;
    }
    assert!(blocks > 0);
    Ok(())
}
