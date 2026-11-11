use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

#[derive(Clone)]
pub struct CgroupRoot {
    root: PathBuf,
}

impl CgroupRoot {
    pub fn prepare() -> Result<Self> {
        let membership = std::fs::read_to_string("/proc/self/cgroup")?;
        let relative = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .context("cgroup v2 is required")?;
        ensure!(
            relative.ends_with("/murosd.service"),
            "run evaluation in the delegated murosd.service unit"
        );
        let root = Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
        ensure!(
            std::fs::read_to_string(root.join("cgroup.controllers"))?
                .split_whitespace()
                .any(|c| c == "memory"),
            "memory controller is not delegated"
        );
        let supervisor = root.join("supervisor");
        std::fs::create_dir_all(&supervisor)?;
        std::fs::write(
            supervisor.join("cgroup.procs"),
            std::process::id().to_string(),
        )?;
        Ok(Self { root })
    }

    pub fn create(&self, id: &str, limit: u64) -> Result<Cgroup> {
        ensure!(
            !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "invalid cgroup ID"
        );
        std::fs::write(self.root.join("cgroup.subtree_control"), "+memory")
            .context("enabling delegated memory controller")?;
        let path = self.root.join(format!("eval-{id}"));
        std::fs::create_dir(&path)?;
        let group = Cgroup { path };
        std::fs::write(group.path.join("memory.max"), limit.to_string())?;
        std::fs::write(group.path.join("memory.swap.max"), "0")?;
        std::fs::write(group.path.join("memory.oom.group"), "1")?;
        Ok(group)
    }
}

pub struct Cgroup {
    path: PathBuf,
}

impl Cgroup {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn oom_killed(&self) -> Result<bool> {
        let events = std::fs::read_to_string(self.path.join("memory.events"))?;
        Ok(events.lines().any(|line| {
            line.strip_prefix("oom_kill ")
                .is_some_and(|count| count != "0")
        }))
    }

    pub async fn cleanup(&self) -> Result<()> {
        let _ = std::fs::write(self.path.join("cgroup.kill"), "1");
        for _ in 0..100 {
            match std::fs::remove_dir(&self.path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
        anyhow::bail!("evaluation cgroup did not become empty")
    }
}

impl Drop for Cgroup {
    fn drop(&mut self) {
        let _ = std::fs::write(self.path.join("cgroup.kill"), "1");
        let _ = std::fs::remove_dir(&self.path);
    }
}
