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
    let system = cast::server::core::recipes::native_system();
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
        root.path().join(".cast.lua"),
        format!(
            r#"local cast = require("cast")
cast.recipe {{ name = "all" }}
cast.job {{
    name = "read",
    needs = {{ "all" }},
    run = function(step)
        local value = step.capture("cat " .. step.inputs.all["packages.{system}.greeting"].out)
        assert(value == "discovered", value)
        step.sh("echo read-" .. value)
        step.emit("release", {{ tag = cast.context.tag }})
    end,
}}
cast.job {{ name = "first", run = "test -x /bin/sh && test -x /usr/bin/env && echo first-ran" }}
cast.job {{ name = "second", needs = {{ "first" }}, run = "echo second-ran" }}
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
    let cast = env!("CARGO_BIN_EXE_cast");
    let output = run(
        root.path(),
        cast,
        &["run", "exec", "read", "--event", "tag", "--tag", "v1.2.3"],
    )?;
    assert!(output.contains("[cast: discovering recipe all"), "{output}");
    assert!(output.contains("read-discovered"), "{output}");
    assert!(
        output.contains("\"tag\":\"v1.2.3\""),
        "the emit is printed: {output}"
    );
    let output = run(root.path(), cast, &["run", "exec", "second"])?;
    assert!(
        output.contains("first-ran") && output.contains("second-ran"),
        "{output}"
    );
    let output = run(root.path(), cast, &["run", "exec", "second", "--only"])?;
    assert!(
        !output.contains("first-ran") && output.contains("second-ran"),
        "{output}"
    );
    Ok(())
}

#[test]
#[ignore = "requires Nix and bubblewrap; run oslo make test-exec"]
fn exec_runs_inline_command_without_cast_lua_or_flake() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("input.txt"), "inline-payload\n")?;
    let cast = env!("CARGO_BIN_EXE_cast");
    let output = run(
        root.path(),
        cast,
        &[
            "exec",
            "--artifact",
            "out/result.txt",
            "--extract",
            ".",
            "--sh",
            "mkdir -p out && cat input.txt > out/result.txt && echo inline-ok",
        ],
    )?;
    assert!(output.contains("inline-ok"), "{output}");
    assert_eq!(
        std::fs::read_to_string(root.path().join("out/result.txt"))?,
        "inline-payload\n"
    );

    let argv_output = run(
        root.path(),
        cast,
        &["exec", "--", "echo", "hello world", "it's ok"],
    )?;
    assert!(argv_output.contains("hello world it's ok"), "{argv_output}");
    Ok(())
}
