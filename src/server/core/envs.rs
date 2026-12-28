use std::collections::BTreeMap;

use anyhow::{Context, Result};

use crate::server::core::jobs::JobSpec;

pub const BASE: [&str; 9] = [
    "bash",
    "coreutils",
    "findutils",
    "gnugrep",
    "gnused",
    "gnutar",
    "gzip",
    "git",
    "curl",
];

const EXCLUDED: &str = "HOME|OLDPWD|PWD|SHLVL|TEMP|TEMPDIR|TMP|TMPDIR|NIX_BUILD_TOP|NIX_BUILD_CORES|NIX_LOG_FD|NIX_ENFORCE_PURITY|SSL_CERT_FILE|NIX_SSL_CERT_FILE|out|outputs|builder|shellHook";

pub fn nix_string(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '$' => quoted.push_str("\\$"),
            '\n' => quoted.push_str("\\n"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

pub fn flake_references(jobs: &[JobSpec]) -> Vec<String> {
    let mut references: Vec<String> = jobs
        .iter()
        .flat_map(|job| job.packages.iter())
        .filter(|name| name.contains(':'))
        .map(|name| name.split('#').next().unwrap_or(name).to_owned())
        .collect();
    references.sort();
    references.dedup();
    references
}

pub fn select(
    jobs: &[JobSpec],
    default_nixpkgs: Option<&str>,
    locked: &BTreeMap<String, String>,
) -> Result<String> {
    let fallback = match default_nixpkgs {
        Some(url) => format!("builtins.getFlake {}", nix_string(url)),
        None => "throw \"no nixpkgs input or server default nixpkgs for packages\"".into(),
    };
    let script = format!(
        "source $stdenv/setup; mkdir -p $out; export -p | grep -vE '^declare -x ({EXCLUDED})=' > $out/rc.sh; ln -s \"$BASH\" $out/shell"
    );
    let mut entries = String::new();
    for job in jobs {
        let name = nix_string(&job.name);
        let system = nix_string(&job.system);
        let shell = if let Some(shell) = &job.shell {
            let attribute = shell.trim_start_matches(".#");
            format!(
                "(withBase {system} f.outputs.devShells.{system}.{})",
                nix_string(attribute)
            )
        } else if job.auto_shell {
            format!(
                "(let pkgs = nixpkgs.legacyPackages.{system}; shells = (f.outputs.devShells or {{ }}).{system} or {{ }}; in if shells ? default then withBase {system} shells.default else pkgs.mkShell {{ packages = base pkgs; }})"
            )
        } else {
            let mut packages = Vec::new();
            for package in &job.packages {
                if package.contains(':') {
                    let (reference, attribute) =
                        package.split_once('#').unwrap_or((package, "default"));
                    let url = locked
                        .get(reference)
                        .with_context(|| format!("flake reference {reference} was not locked"))?;
                    packages.push(format!(
                        "((builtins.getFlake {}).packages.{system}.{})",
                        nix_string(url),
                        nix_string(attribute)
                    ));
                } else {
                    packages.push(format!("(pick pkgs {})", nix_string(package)));
                }
            }
            format!(
                "(let pkgs = nixpkgs.legacyPackages.{system}; in pkgs.mkShell {{ packages = [ {} ] ++ base pkgs; }})",
                packages.join(" ")
            )
        };
        entries.push_str(&format!("{name} = dump {name} {shell};\n"));
    }
    Ok(format!(
        "f: let
  nixpkgs = f.inputs.nixpkgs or ({fallback});
  pick = pkgs: path: builtins.foldl' (set: name: set.${{name}}) pkgs (builtins.filter builtins.isString (builtins.split \"[.]\" path));
  base = pkgs: map (name: pkgs.${{name}}) [ {} ];
  withBase = system: shell: shell.overrideAttrs (old: {{
    nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ base nixpkgs.legacyPackages.${{system}};
  }});
  dump = name: shell: shell.overrideAttrs (_: {{
    name = \"cast-env-${{name}}\";
    outputs = [ \"out\" ];
    builder = shell.stdenv.shell;
    args = [ \"-ec\" {} ];
  }});
in {{
{entries}}}",
        BASE.iter().map(|name| nix_string(name)).collect::<Vec<_>>().join(" "),
        nix_string(&script)
    ))
}

pub fn standalone(select: &str) -> String {
    format!("({select}) {{ inputs = {{ }}; outputs = {{ }}; }}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, shell: Option<&str>, packages: &[&str]) -> JobSpec {
        JobSpec {
            name: name.into(),
            desc: None,
            run: "true".into(),
            shell: shell.map(str::to_owned),
            auto_shell: false,
            packages: packages
                .iter()
                .map(|package| (*package).to_owned())
                .collect(),
            system: "x86_64-linux".into(),
            timeout_seconds: 60,
            needs: Vec::new(),
            when: Default::default(),
            optional: false,
            inputs: Vec::new(),
            cacheable: None,
            artifacts: Vec::new(),
            secrets: Vec::new(),
            function: false,
            cache: None,
            cancel: true,
            concurrency: None,
            labels: Vec::new(),
            features: Vec::new(),
            network: true,
            resources: None,
            publish: None,
        }
    }

    #[test]
    fn expressions_quote_names_and_require_locked_references() -> Result<()> {
        let jobs = [
            job("test", Some(".#ci"), &[]),
            job(
                "tools",
                None,
                &["hello", "python3Packages.pytest", "github:owner/tool#cli"],
            ),
        ];
        assert_eq!(flake_references(&jobs), ["github:owner/tool"]);
        assert!(select(&jobs, None, &BTreeMap::new()).is_err());
        let locked = BTreeMap::from([("github:owner/tool".into(), "github:owner/tool/abc".into())]);
        let expression = select(&jobs, Some("github:NixOS/nixpkgs/def"), &locked)?;
        assert!(
            expression.contains(
                "(withBase \"x86_64-linux\" f.outputs.devShells.\"x86_64-linux\".\"ci\")"
            )
        );
        assert!(expression.contains("(pick pkgs \"python3Packages.pytest\")"));
        assert!(expression.contains("builtins.getFlake \"github:owner/tool/abc\""));
        assert!(expression.contains("builtins.getFlake \"github:NixOS/nixpkgs/def\""));
        assert_eq!(nix_string("a\"${b}\\"), "\"a\\\"\\${b}\\\\\"");
        assert!(standalone("f: f").starts_with("(f: f) {"));
        let mut auto_job = job("auto", None, &[]);
        auto_job.auto_shell = true;
        let auto_expr = select(
            &[auto_job],
            Some("github:NixOS/nixpkgs/def"),
            &BTreeMap::new(),
        )?;
        assert!(
            auto_expr.contains("if shells ? default then withBase \"x86_64-linux\" shells.default")
        );
        Ok(())
    }
}
