use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use crate::server::core::process;

const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
/// Fetch tries, waiting 5, 10, 20 and 40 seconds between them.
const FETCH_ATTEMPTS: u32 = 5;

/// Whether a failed fetch is the forge or network being briefly away, worth a retry.
fn transient(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    [
        "returned error: 50",
        "could not resolve host",
        "connection refused",
        "connection reset",
        "connection timed out",
        "failed to connect",
        "operation timed out",
        "the remote end hung up unexpectedly",
        "early eof",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

const CHANGED_BYTES: usize = 512 * 1024;
const CHANGED_FILES: usize = 20_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changes {
    pub files: Vec<String>,
    pub complete: bool,
}

impl Changes {
    fn parse(bytes: &[u8], complete: bool) -> Self {
        let text = String::from_utf8_lossy(bytes);
        let mut segments: Vec<_> = text.split('\0').collect();
        if !complete {
            segments.pop();
        }
        let mut files: Vec<String> = segments
            .into_iter()
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        let complete = complete && files.len() <= CHANGED_FILES;
        files.truncate(CHANGED_FILES);
        files.sort();
        files.dedup();
        Self { files, complete }
    }
}

/// Parses a Git remote for validation; fetches must retain its original spelling.
pub fn remote_url(value: &str) -> Result<url::Url> {
    if value.contains("://") {
        return Ok(url::Url::parse(value)?);
    }
    let (authority, path) = value.split_once(':').context("expected a Git URL")?;
    let (user, host) = authority
        .split_once('@')
        .context("SCP-style URLs require user@host:path")?;
    crate::server::core::builder::validate_word(user)?;
    ensure!(
        !host.is_empty()
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            && !host.starts_with('-')
            && !path.is_empty()
            && !path.starts_with('-')
            && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
        "invalid SCP-style Git URL"
    );
    Ok(url::Url::parse(&format!("ssh://{authority}/{path}"))?)
}

#[derive(Clone)]
pub struct Git {
    pub credential_file: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for Git {
    fn default() -> Self {
        Self {
            credential_file: None,
            timeout: Duration::from_secs(300),
        }
    }
}

impl Git {
    pub fn command(&self) -> Command {
        let mut command = Command::new("git");
        command.env_clear();
        for name in ["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR", "NIX_SSL_CERT_FILE"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                "GIT_SSH_COMMAND",
                "ssh -oBatchMode=yes -oStrictHostKeyChecking=yes",
            )
            .arg("-c")
            .arg("core.hooksPath=/dev/null")
            .arg("-c")
            .arg("protocol.ext.allow=never");
        command
    }

    async fn run(&self, command: &mut Command) -> Result<String> {
        if let Some(path) = &self.credential_file {
            let header = tokio::fs::read_to_string(path)
                .await
                .context("reading repo fetch credential")?;
            let header = header.trim();
            ensure!(
                header.starts_with("Authorization: ") && !header.contains(['\r', '\n']),
                "fetch credential must contain one Authorization header"
            );
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env("GIT_CONFIG_VALUE_0", header);
        }
        let result = process::output(command, self.timeout, OUTPUT_LIMIT).await?;
        ensure!(
            result.status.success(),
            "git exited with {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).context("git returned non-UTF-8 output")
    }

    pub async fn branches(&self, url: &str) -> Result<BTreeMap<String, String>> {
        let output = self
            .run(self.command().args(["ls-remote", "--heads", "--", url]))
            .await?;
        parse_heads(&output)
    }

    pub async fn fetch_reference(
        &self,
        url: &str,
        name: &str,
        directory: &Path,
        local: &str,
    ) -> Result<()> {
        validate_reference(name)?;
        validate_reference(local)?;
        self.run(self.command().arg("-C").arg(directory).args([
            "fetch",
            "--quiet",
            "--force",
            "--no-tags",
            "--",
            url,
            &format!("+{name}:{local}"),
        ]))
        .await?;
        Ok(())
    }

    pub async fn reference(&self, url: &str, name: &str) -> Result<Option<String>> {
        validate_reference(name)?;
        let output = self
            .run(self.command().args(["ls-remote", "--", url, name]))
            .await?;
        for line in output.lines() {
            if let Some((object, reference)) = line.split_once('\t')
                && reference == name
            {
                validate_object_id(object)?;
                return Ok(Some(object.to_owned()));
            }
        }
        Ok(None)
    }

    pub async fn references(&self, url: &str) -> Result<References> {
        let output = self
            .run(
                self.command()
                    .args(["ls-remote", "--heads", "--tags", "--", url]),
            )
            .await?;
        parse_references(&output)
    }

    pub async fn mirror(&self, url: &str, directory: &Path) -> Result<()> {
        if !directory.exists() {
            self.run(
                self.command()
                    .args(["init", "--quiet", "--bare"])
                    .arg(directory),
            )
            .await?;
        }
        self.run(self.command().arg("-C").arg(directory).args([
            "fetch",
            "--quiet",
            "--force",
            "--prune",
            "--no-tags",
            "--",
            url,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ]))
        .await?;
        Ok(())
    }

    pub async fn merged_tags(
        &self,
        directory: &Path,
        head: &str,
    ) -> Result<BTreeMap<String, (String, i64)>> {
        validate_object_id(head)?;
        let output = self
            .run(self.command().arg("-C").arg(directory).args([
                "for-each-ref",
                &format!("--merged={head}"),
                "--format=%(refname:strip=2)%00%(objectname)%00%(*objectname)%00%(committerdate:unix)%00%(*committerdate:unix)",
                "refs/tags/",
            ]))
            .await?;
        let mut tags = BTreeMap::new();
        for line in output.lines() {
            let fields: Vec<_> = line.split('\0').collect();
            let [name, object, peeled, time, peeled_time] = fields[..] else {
                continue;
            };
            let (commit, time) = if peeled.is_empty() {
                (object, time)
            } else {
                (peeled, peeled_time)
            };
            let (Ok(()), Ok(time)) = (validate_object_id(commit), time.parse()) else {
                continue;
            };
            tags.insert(name.to_owned(), (commit.to_owned(), time));
        }
        Ok(tags)
    }

    pub async fn changes(
        &self,
        directory: &Path,
        before: Option<&str>,
        commit: &str,
    ) -> Result<Changes> {
        validate_object_id(commit)?;
        let before = match before {
            Some(before) => Some(before.to_owned()),
            None => self.first_parent(directory, commit).await?,
        };
        self.paths(directory, before.as_deref(), commit).await
    }

    async fn first_parent(&self, directory: &Path, commit: &str) -> Result<Option<String>> {
        let parents = self
            .run(self.command().arg("-C").arg(directory).args([
                "show",
                "--format=%P",
                "--no-patch",
                &format!("{commit}^{{commit}}"),
                "--",
            ]))
            .await?;
        let parent = parents.split_whitespace().next().map(str::to_owned);
        if let Some(parent) = &parent {
            validate_object_id(parent)?;
        }
        Ok(parent)
    }

    async fn paths(&self, directory: &Path, before: Option<&str>, commit: &str) -> Result<Changes> {
        let mut command = self.command();
        command.arg("-C").arg(directory);
        if let Some(before) = before {
            validate_object_id(before)?;
            command.args([
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                before,
                commit,
                "--",
            ]);
        } else {
            command.args(["ls-tree", "-r", "--name-only", "-z", commit]);
        }
        let (output, complete) = process::prefix(&mut command, self.timeout, CHANGED_BYTES).await?;
        ensure!(
            !complete || output.status.success(),
            "git exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(Changes::parse(&output.stdout, complete))
    }

    pub async fn checkout(&self, url: &str, commit: &str, directory: &Path) -> Result<String> {
        validate_object_id(commit)?;
        ensure!(!directory.exists(), "checkout directory already exists");
        let result = async {
            tokio::fs::create_dir_all(directory).await?;
            self.run(self.command().arg("init").arg("--quiet").arg(directory))
                .await?;
            // A forge restarting (a 502, a refused connection) fails one fetch, not the run.
            let mut wait = Duration::from_secs(5);
            for attempt in 1.. {
                let fetched = self
                    .run(self.command().arg("-C").arg(directory).args([
                        "fetch",
                        "--quiet",
                        "--depth=2",
                        "--no-tags",
                        "--",
                        url,
                        commit,
                    ]))
                    .await;
                match fetched {
                    Ok(_) => break,
                    Err(error) if attempt >= FETCH_ATTEMPTS || !transient(&error) => {
                        return Err(error);
                    }
                    Err(_) => {
                        tokio::time::sleep(wait).await;
                        wait *= 2;
                    }
                }
            }
            self.run(self.command().arg("-C").arg(directory).args([
                "checkout",
                "--quiet",
                "--detach",
                "FETCH_HEAD",
            ]))
            .await?;
            let actual = self
                .run(
                    self.command()
                        .arg("-C")
                        .arg(directory)
                        .args(["rev-parse", "HEAD"]),
                )
                .await?;
            ensure!(
                actual.trim() == commit,
                "fetched commit differs from requested commit"
            );
            let tree = self
                .run(
                    self.command()
                        .arg("-C")
                        .arg(directory)
                        .args(["rev-parse", "HEAD^{tree}"]),
                )
                .await?;
            validate_object_id(tree.trim())?;
            Ok(tree.trim().to_owned())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_dir_all(directory).await;
        }
        result
    }

    pub async fn changed_files(&self, directory: &Path) -> Result<Changes> {
        let head = self.head(directory).await?;
        let parent = self.first_parent(directory, &head).await?;
        self.paths(directory, parent.as_deref(), &head).await
    }

    pub async fn head(&self, directory: &Path) -> Result<String> {
        let head = self
            .run(
                self.command()
                    .arg("-C")
                    .arg(directory)
                    .args(["rev-parse", "HEAD"]),
            )
            .await?;
        validate_object_id(head.trim())?;
        Ok(head.trim().into())
    }
}

pub fn validate_object_id(value: &str) -> Result<()> {
    ensure!(
        matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid git object ID"
    );
    Ok(())
}

pub fn validate_reference(name: &str) -> Result<()> {
    ensure!(
        name.starts_with("refs/")
            && name.len() <= 512
            && !name
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            && !name.contains("@{")
            && !name.ends_with(".lock")
            && !name
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c)),
        "invalid git reference {name:?}"
    );
    Ok(())
}

pub fn parse_heads(output: &str) -> Result<BTreeMap<String, String>> {
    let mut branches = BTreeMap::new();
    for line in output.lines() {
        let (commit, reference) = line.split_once('\t').context("malformed ls-remote line")?;
        let branch = reference
            .strip_prefix("refs/heads/")
            .context("unexpected git reference")?;
        validate_object_id(commit)?;
        ensure!(!branch.is_empty(), "empty git branch");
        branches.insert(branch.into(), commit.into());
    }
    Ok(branches)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct References {
    pub branches: BTreeMap<String, String>,
    pub tags: BTreeMap<String, String>,
}

pub fn parse_references(output: &str) -> Result<References> {
    let mut refs = References::default();
    let mut peeled = BTreeMap::new();
    ensure!(
        output.lines().count() <= 20_000,
        "repository has too many references"
    );
    for line in output.lines() {
        let (commit, reference) = line.split_once('\t').context("malformed Git reference")?;
        validate_object_id(commit)?;
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            ensure!(
                !branch.is_empty() && branch.len() <= 512,
                "invalid branch reference"
            );
            refs.branches.insert(branch.into(), commit.into());
        } else if let Some(tag) = reference.strip_prefix("refs/tags/") {
            let (tag, target) = if let Some(tag) = tag.strip_suffix("^{}") {
                (tag, &mut peeled)
            } else {
                (tag, &mut refs.tags)
            };
            ensure!(!tag.is_empty() && tag.len() <= 512, "invalid tag reference");
            target.insert(tag.into(), commit.into());
        } else {
            anyhow::bail!("unexpected Git reference");
        }
    }
    refs.tags.extend(peeled);
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_forge_outages_are_retried() {
        let outage = anyhow::anyhow!(
            "fatal: unable to access 'https://git.example.org/a/b/': The requested URL returned error: 502"
        );
        let missing = anyhow::anyhow!("fatal: remote error: upload-pack: not our ref ffff");
        assert!(transient(&outage));
        assert!(!transient(&missing));
    }

    #[test]
    fn scp_remote_validation_preserves_the_fetch_spelling() -> Result<()> {
        let remote = "git@example.org:relative/repo.git";
        let input = crate::server::core::api::AddRepo {
            url: remote.into(),
            owner: "team".into(),
            name: "repo".into(),
            default_branch: "main".into(),
            poll_interval: 60,
            credentials_ref: None,
            private: false,
            forge: None,
            description: None,
            default_priority: None,
            build_timeout_secs: None,
            eval_timeout_secs: None,
            max_concurrent_jobs: None,
            retention_run_age_secs: None,
            retention_runs_per_repo: None,
        };
        input.validate()?;
        assert_eq!(input.url, remote);
        assert_eq!(remote_url(remote)?.host_str(), Some("example.org"));
        for remote in [
            "ext::command",
            "git@-option:repo",
            "git@host:-option",
            "git@host:bad\npath",
            "/local/path",
        ] {
            assert!(remote_url(remote).is_err(), "{remote}");
        }
        Ok(())
    }

    #[test]
    fn parses_refs_without_treating_branch_as_path() -> Result<()> {
        let hash = "a".repeat(40);
        let refs = parse_heads(&format!("{hash}\trefs/heads/feature/a\n"))?;
        assert_eq!(refs["feature/a"], hash);
        assert!(parse_heads("garbage\trefs/heads/main").is_err());
        assert!(validate_object_id("--upload-pack=bad").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn checks_out_exact_commit_and_computes_tree() -> Result<()> {
        let root = tempfile::tempdir()?;
        let origin = root.path().join("origin");
        let git = Git::default();
        git.run(
            git.command()
                .args(["init", "--quiet", "--initial-branch=main"])
                .arg(&origin),
        )
        .await?;
        tokio::fs::write(origin.join("flake.nix"), "{ outputs = _: {}; }").await?;
        git.run(
            git.command()
                .arg("-C")
                .arg(&origin)
                .args(["add", "flake.nix"]),
        )
        .await?;
        git.run(git.command().arg("-C").arg(&origin).args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--quiet",
            "-m",
            "test:fixture",
        ]))
        .await?;
        let url = url::Url::from_directory_path(&origin).unwrap().to_string();
        let refs = git.branches(&url).await?;
        let checkout = root.path().join("checkout");
        let tree = git.checkout(&url, &refs["main"], &checkout).await?;
        validate_object_id(&tree)?;
        assert_eq!(
            tokio::fs::read(origin.join("flake.nix")).await?,
            tokio::fs::read(checkout.join("flake.nix")).await?
        );
        assert_eq!(git.changed_files(&checkout).await?.files, ["flake.nix"]);
        tokio::fs::remove_file(origin.join("flake.nix")).await?;
        tokio::fs::write(origin.join("second.txt"), "next revision").await?;
        git.run(git.command().arg("-C").arg(&origin).args(["add", "-A"]))
            .await?;
        git.run(git.command().arg("-C").arg(&origin).args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "test:changed files",
        ]))
        .await?;
        let revision = git.head(&origin).await?;
        let next = root.path().join("next");
        git.checkout(&url, &revision, &next).await?;
        assert_eq!(
            git.changed_files(&next).await?.files,
            ["flake.nix", "second.txt"]
        );
        assert!(
            git.checkout(&url, &"f".repeat(40), &root.path().join("bad"))
                .await
                .is_err()
        );
        assert!(!root.path().join("bad").exists());
        Ok(())
    }
}
