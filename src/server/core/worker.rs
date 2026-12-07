use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Native,
    Emulated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRequest {
    pub system: String,
    pub native_system: String,
    pub mode: ExecutionMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProfile {
    pub protocol: String,
    pub policy: String,
    pub package_system: String,
    pub nix_version: String,
    pub cores: u32,
    pub max_jobs: u32,
    /// Job ceilings of a v3 profile whose worker runs CI jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<JobCeilings>,
    pub profile_id: String,
}

/// What a worker allows a single CI job to request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobCeilings {
    pub cpus_max: u32,
    pub features: Vec<String>,
    pub memory_max: String,
    pub tasks_max: u32,
    pub timeout_max: u64,
}

/// Bytes in a systemd size such as `512M` or `8G`.
pub fn size_bytes(text: &str) -> Option<u64> {
    let (digits, scale) = match text.as_bytes().last()? {
        b'K' => (&text[..text.len() - 1], 1 << 10),
        b'M' => (&text[..text.len() - 1], 1 << 20),
        b'G' => (&text[..text.len() - 1], 1 << 30),
        b'T' => (&text[..text.len() - 1], 1 << 40),
        _ => (text, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(scale)
}

impl JobCeilings {
    /// Why a job with these requests cannot run under the ceilings, if it cannot.
    pub fn refuses(
        &self,
        memory: Option<&str>,
        cpus: Option<u32>,
        timeout: u64,
        features: &[String],
    ) -> Option<String> {
        if let Some(memory) = memory
            && size_bytes(memory) > size_bytes(&self.memory_max)
        {
            return Some(format!("memory {memory} exceeds {}", self.memory_max));
        }
        if let Some(cpus) = cpus
            && cpus > self.cpus_max
        {
            return Some(format!("{cpus} CPUs exceed {}", self.cpus_max));
        }
        if timeout > self.timeout_max {
            return Some(format!(
                "a {timeout}s timeout exceeds {}s",
                self.timeout_max
            ));
        }
        features
            .iter()
            .find(|feature| !self.features.contains(feature))
            .map(|feature| format!("feature {feature} is not enabled"))
    }
}

impl WorkerProfile {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                self.protocol.as_str(),
                "muros-worker-v2" | "muros-worker-v3"
            ) && self.policy == "local-only",
            "worker must provide the reviewed local-only SSH session policy"
        );
        ensure!(
            self.jobs.is_none() || self.protocol == "muros-worker-v3",
            "job ceilings need a v3 worker profile"
        );
        if let Some(jobs) = &self.jobs {
            ensure!(
                size_bytes(&jobs.memory_max).is_some() && (1..=256).contains(&jobs.cpus_max),
                "invalid worker job ceilings"
            );
        }
        crate::server::core::builder::validate_word(&self.package_system)?;
        crate::server::core::builder::validate_word(&self.nix_version)?;
        ensure!(
            (1..=1024).contains(&self.cores) && (1..=1024).contains(&self.max_jobs),
            "invalid worker session resource settings"
        );
        ensure!(
            self.profile_id.len() == 64
                && self
                    .profile_id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid worker profile identity"
        );
        ensure!(
            self.profile_id == self.identity()?,
            "worker profile content does not match its identity"
        );
        Ok(())
    }

    pub fn identity(&self) -> Result<String> {
        let mut fields = std::collections::BTreeMap::new();
        for (key, value) in serde_json::to_value(self)?.as_object().unwrap() {
            if key != "profile_id" {
                fields.insert(key.clone(), value.clone());
            }
        }
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&fields)?)
        ))
    }

    pub fn program(&self, probe: bool) -> Result<String> {
        self.validate()?;
        let mode = if probe { "probe" } else { "build" };
        Ok(format!("muros-worker-v2-{mode}-{}", self.profile_id))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInspection {
    pub profile: WorkerProfile,
    pub inventory: WorkerInventory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caches: Option<CacheReport>,
}

/// The job cache eviction pass a worker last ran; evicted counts cover that pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheReport {
    pub schema_version: u32,
    pub checked_at: i64,
    pub bytes: u64,
    pub entries: u64,
    pub limit_bytes: u64,
    pub max_age_seconds: u64,
    pub evicted_entries: u64,
    pub evicted_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInventory {
    pub schema_version: u32,
    pub kernel_os: String,
    pub kernel_machine: String,
    pub processors_total: u32,
    pub processors_available: u32,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    pub store_total_bytes: u64,
    pub store_available_bytes: u64,
}

impl WorkerInspection {
    pub fn validate(&self) -> Result<()> {
        self.profile.validate()?;
        let inventory = &self.inventory;
        ensure!(
            inventory.schema_version == 1,
            "unsupported worker inventory schema"
        );
        for value in [&inventory.kernel_os, &inventory.kernel_machine] {
            crate::server::core::builder::validate_word(value)?;
        }
        ensure!(
            inventory.processors_available > 0
                && inventory.processors_available <= inventory.processors_total,
            "invalid worker processor inventory"
        );
        ensure!(
            inventory.store_total_bytes > 0
                && inventory.store_available_bytes <= inventory.store_total_bytes,
            "invalid worker store capacity inventory"
        );
        if let Some(total) = inventory.memory_total_bytes {
            ensure!(total > 0, "invalid worker memory inventory");
            if let Some(available) = inventory.memory_available_bytes {
                ensure!(
                    available <= total,
                    "invalid worker available memory inventory"
                );
            }
        } else {
            ensure!(
                inventory.memory_available_bytes.is_none(),
                "worker memory total is missing"
            );
        }
        if let Some(caches) = &self.caches {
            ensure!(
                caches.schema_version == 1,
                "unsupported worker cache report schema"
            );
            ensure!(
                caches.checked_at >= 0 && caches.entries <= 10_000_000,
                "invalid worker cache report"
            );
        }
        Ok(())
    }
}

impl WorkerInventory {
    pub fn reported_system(&self) -> Option<String> {
        match (self.kernel_os.as_str(), self.kernel_machine.as_str()) {
            (
                "Linux",
                machine @ ("x86_64" | "aarch64" | "i686" | "armv7l" | "riscv64" | "powerpc64le"),
            ) => Some(format!("{machine}-linux")),
            ("Darwin", "arm64") => Some("aarch64-darwin".into()),
            ("Darwin", "x86_64") => Some("x86_64-darwin".into()),
            _ => None,
        }
    }
}

impl ProbeRequest {
    pub fn validate(&self) -> Result<()> {
        crate::server::core::builder::validate_word(&self.system)?;
        crate::server::core::builder::validate_word(&self.native_system)?;
        match self.mode {
            ExecutionMode::Native => ensure!(
                self.system == self.native_system,
                "native probes must target the declared native system"
            ),
            ExecutionMode::Emulated => ensure!(
                self.system != self.native_system
                    && self.system.ends_with("-linux")
                    && self.native_system.ends_with("-linux"),
                "QEMU user-mode probes require distinct Linux target and native systems"
            ),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeReport {
    pub schema_version: u32,
    pub nonce: String,
    pub system: String,
    pub bash_hosttype: String,
    pub build_cores: u32,
}

impl ProbeReport {
    pub fn validate(&self, request: &ProbeRequest, nonce: &str) -> Result<()> {
        ensure!(
            self.schema_version == 1 && self.nonce == nonce && self.system == request.system,
            "execution probe returned the wrong challenge or system"
        );
        crate::server::core::builder::validate_word(&self.bash_hosttype)?;
        ensure!(
            self.build_cores == 1,
            "worker did not honor the one-core probe setting"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_inventory_is_bounded_and_distinct_from_session_limits() -> Result<()> {
        let mut report: WorkerInspection = serde_json::from_value(serde_json::json!({
            "profile": {"protocol":"muros-worker-v2", "policy":"local-only",
                "package_system":"x86_64-linux", "nix_version":"2.31.4",
                "cores":3, "max_jobs":2, "profile_id":""},
            "inventory": {"schema_version":1, "kernel_os":"Linux", "kernel_machine":"x86_64",
                "processors_total":8, "processors_available":4,
                "memory_total_bytes":8192, "memory_available_bytes":4096,
                "store_total_bytes":65536, "store_available_bytes":32768}
        }))?;
        report.profile.profile_id = report.profile.identity()?;
        report.validate()?;
        assert_eq!(
            report.inventory.reported_system().as_deref(),
            Some("x86_64-linux")
        );
        assert_eq!(report.profile.cores, 3);
        for (key, invalid) in [
            ("schema_version", serde_json::json!(2)),
            ("kernel_os", serde_json::json!("Linux\nforged")),
            ("processors_available", serde_json::json!(0)),
            ("processors_available", serde_json::json!(9)),
            ("memory_total_bytes", serde_json::Value::Null),
            ("memory_available_bytes", serde_json::json!(8193)),
            ("store_total_bytes", serde_json::json!(0)),
            ("store_available_bytes", serde_json::json!(65537)),
        ] {
            let mut bad = serde_json::to_value(&report)?;
            bad["inventory"][key] = invalid;
            assert!(
                serde_json::from_value::<WorkerInspection>(bad)?
                    .validate()
                    .is_err(),
                "{key}"
            );
        }
        let mut cached = serde_json::to_value(&report)?;
        cached["caches"] = serde_json::json!({"schema_version": 1, "checked_at": 1, "bytes": 10,
            "entries": 2, "limit_bytes": 100, "max_age_seconds": 60,
            "evicted_entries": 1, "evicted_bytes": 5});
        let parsed: WorkerInspection = serde_json::from_value(cached.clone())?;
        parsed.validate()?;
        assert_eq!(parsed.caches.as_ref().map(|caches| caches.entries), Some(2));
        cached["caches"]["schema_version"] = serde_json::json!(2);
        let unsupported: WorkerInspection = serde_json::from_value(cached.clone())?;
        assert!(unsupported.validate().is_err());
        cached["caches"]["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<WorkerInspection>(cached).is_err());
        report.inventory.memory_total_bytes = None;
        report.inventory.memory_available_bytes = None;
        report.inventory.kernel_os = "Unknown".into();
        report.validate()?;
        assert_eq!(report.inventory.reported_system(), None);
        report.inventory.kernel_os = "Darwin".into();
        report.inventory.kernel_machine = "arm64".into();
        assert_eq!(
            report.inventory.reported_system().as_deref(),
            Some("aarch64-darwin")
        );
        let mut bad = serde_json::to_value(report)?;
        bad["inventory"]["processors_available"] = serde_json::json!(-1);
        assert!(serde_json::from_value::<WorkerInspection>(bad).is_err());
        Ok(())
    }

    #[test]
    fn worker_profiles_require_the_local_only_protocol_and_bounded_capacity() -> Result<()> {
        let mut profile = WorkerProfile {
            protocol: "muros-worker-v2".into(),
            policy: "local-only".into(),
            package_system: "x86_64-linux".into(),
            nix_version: "2.31.4".into(),
            cores: 3,
            max_jobs: 2,
            jobs: None,
            profile_id: "a".repeat(64),
        };
        profile.profile_id = profile.identity()?;
        profile.validate()?;
        let mut v3 = profile.clone();
        v3.protocol = "muros-worker-v3".into();
        v3.jobs = Some(JobCeilings {
            cpus_max: 4,
            features: vec!["kvm".into()],
            memory_max: "8G".into(),
            tasks_max: 4096,
            timeout_max: 3600,
        });
        let nix = r#"{"cores":3,"jobs":{"cpus_max":4,"features":["kvm"],"memory_max":"8G","tasks_max":4096,"timeout_max":3600},"max_jobs":2,"nix_version":"2.31.4","package_system":"x86_64-linux","policy":"local-only","protocol":"muros-worker-v3"}"#;
        assert_eq!(
            v3.identity()?,
            format!("{:x}", Sha256::digest(nix)),
            "matches builtins.toJSON"
        );
        v3.profile_id = v3.identity()?;
        v3.validate()?;
        let ceilings = v3.jobs.as_ref().unwrap();
        assert_eq!(
            ceilings.refuses(Some("4G"), Some(2), 600, &["kvm".into()]),
            None
        );
        assert!(
            ceilings
                .refuses(Some("16G"), None, 600, &[])
                .unwrap()
                .contains("memory")
        );
        assert!(
            ceilings
                .refuses(None, Some(8), 600, &[])
                .unwrap()
                .contains("CPUs")
        );
        assert!(
            ceilings
                .refuses(None, None, 7200, &[])
                .unwrap()
                .contains("timeout")
        );
        assert!(
            ceilings
                .refuses(None, None, 60, &["userns".into()])
                .unwrap()
                .contains("userns")
        );
        let mut downgraded = v3.clone();
        downgraded.protocol = "muros-worker-v2".into();
        downgraded.profile_id = downgraded.identity()?;
        assert!(downgraded.validate().is_err(), "ceilings need a v3 profile");
        assert!(
            profile
                .program(false)?
                .starts_with("muros-worker-v2-build-")
        );
        profile.cores = 4;
        assert!(profile.validate().is_err());
        profile.cores = 3;
        profile.policy = "delegate".into();
        assert!(profile.validate().is_err());
        profile.policy = "local-only".into();
        profile.cores = 0;
        assert!(profile.validate().is_err());
        profile.cores = 3;
        profile.profile_id = "not-a-profile".into();
        assert!(profile.validate().is_err());
        Ok(())
    }

    #[test]
    fn modes_are_explicit_and_reports_are_bound_to_a_challenge() -> Result<()> {
        let mut request = ProbeRequest {
            system: "aarch64-linux".into(),
            native_system: "x86_64-linux".into(),
            mode: ExecutionMode::Emulated,
        };
        request.validate()?;
        let mut report = ProbeReport {
            schema_version: 1,
            nonce: "challenge".into(),
            system: request.system.clone(),
            bash_hosttype: "aarch64".into(),
            build_cores: 1,
        };
        report.validate(&request, "challenge")?;
        assert!(report.validate(&request, "other").is_err());
        report.build_cores = 8;
        assert!(report.validate(&request, "challenge").is_err());
        request.mode = ExecutionMode::Native;
        assert!(request.validate().is_err());
        request.mode = ExecutionMode::Emulated;
        request.system = "aarch64-darwin".into();
        assert!(request.validate().is_err());
        Ok(())
    }
}
