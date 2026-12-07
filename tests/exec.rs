use std::process::Command;

use anyhow::{Result, ensure};

fn run(directory: &std::path::Path, program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(directory)
        .output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        output.status.success(),
        "{program} {args:?} failed:\n{text}"
    );
    Ok(text)
}

#[test]
#[ignore = "requires Nix and bubblewrap; run oslo make test-exec"]
fn exec_runs_a_job_after_its_discovered_recipe_in_the_sandbox() -> Result<()> {
    let root = tempfile::tempdir()?;
    let system = muros::server::core::recipes::native_system();
    std::fs::write(
        root.path().join("flake.nix"),
        format!(
            r#"{{ outputs = _: {{
  packages.{system}.greeting = builtins.derivation {{ name = "greeting"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "echo discovered > $out" ]; }};
  packages.other-linux.greeting = builtins.derivation {{ name = "never"; system = "other-linux"; builder = "/bin/sh"; args = [ ]; }};
}}; }}"#
        ),
    )?;
    std::fs::write(
        root.path().join(".muros.lua"),
        format!(
            r#"local muros = require("muros")
muros.recipe {{ name = "all" }}
muros.job {{
    name = "read",
    needs = {{ "all" }},
    run = function(step)
        local value = step.capture("cat " .. step.inputs.all["packages.{system}.greeting"].out)
        assert(value == "discovered", value)
        step.sh("echo read-" .. value)
        step.emit("release", {{ tag = muros.context.tag }})
    end,
}}
muros.job {{ name = "first", run = "test -x /bin/sh && test -x /usr/bin/env && echo first-ran" }}
muros.job {{ name = "second", needs = {{ "first" }}, run = "echo second-ran" }}
"#
        ),
    )?;
    let git = |args: &[&str]| run(root.path(), "git", args);
    git(&["init", "-q"])?;
    git(&["add", "."])?;
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-qm",
        "init",
    ])?;
    let muros = env!("CARGO_BIN_EXE_muros");
    let output = run(
        root.path(),
        muros,
        &["exec", "read", "--event", "tag", "--tag", "v1.2.3"],
    )?;
    assert!(
        output.contains("[muros: discovering recipe all"),
        "{output}"
    );
    assert!(output.contains("read-discovered"), "{output}");
    assert!(
        output.contains("\"tag\":\"v1.2.3\""),
        "the emit is printed: {output}"
    );
    let output = run(root.path(), muros, &["exec", "second"])?;
    assert!(
        output.contains("first-ran") && output.contains("second-ran"),
        "{output}"
    );
    let output = run(root.path(), muros, &["exec", "second", "--only"])?;
    assert!(
        !output.contains("first-ran") && output.contains("second-ran"),
        "{output}"
    );
    Ok(())
}
