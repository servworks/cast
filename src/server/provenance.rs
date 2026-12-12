//! SLSA v1 build provenance generation, ML-DSA-65 DSSE signing, and OCI Referrers v1.1 publishing.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fips204::ml_dsa_65::{PrivateKey, PublicKey, SIG_LEN};
use fips204::traits::{Signer, Verifier};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const IN_TOTO_STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";
pub const SLSA_PROVENANCE_V1_TYPE: &str = "https://slsa.dev/provenance/v1";
pub const DSSE_PAYLOAD_TYPE: &str = "application/vnd.in-toto+json";
pub const OCI_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
pub const OCI_EMPTY_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.empty.v1+json";

/// Artifact subject recorded inside a build provenance statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceSubject {
    pub name: String,
    pub digest: BTreeMap<String, String>,
}

/// SLSA v1 in-toto provenance statement emitted by `cast`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceStatement {
    #[serde(rename = "_type")]
    pub statement_type: String,
    pub subject: Vec<ProvenanceSubject>,
    #[serde(rename = "predicateType")]
    pub predicate_type: String,
    pub predicate: Value,
}

/// DSSE signature entry signed with ML-DSA-65.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DsseSignature {
    pub keyid: String,
    pub alg: String,
    pub sig: String,
}

/// DSSE envelope wrapping a base64-encoded in-toto statement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DsseEnvelope {
    #[serde(rename = "payloadType")]
    pub payload_type: String,
    pub payload: String,
    pub signatures: Vec<DsseSignature>,
}

/// Builds a SLSA v1 provenance statement for a completed build.
pub fn build_provenance_statement(
    builder_id: &str,
    repo: &str,
    commit: &str,
    reference: &str,
    run_id: &str,
    subjects: Vec<ProvenanceSubject>,
) -> ProvenanceStatement {
    ProvenanceStatement {
        statement_type: IN_TOTO_STATEMENT_TYPE.into(),
        subject: subjects,
        predicate_type: SLSA_PROVENANCE_V1_TYPE.into(),
        predicate: json!({
            "buildDefinition": {
                "buildType": "https://servworks.dev/cast/build/v1",
                "externalParameters": {
                    "repository": repo,
                    "ref": reference,
                    "commit": commit,
                },
            },
            "runDetails": {
                "builder": {
                    "id": builder_id,
                },
                "metadata": {
                    "invocationId": run_id,
                },
            },
        }),
    }
}

fn dsse_pae(payload_type: &str, payload: &[u8]) -> Vec<u8> {
    let prefix = format!(
        "DSSEv1 {} {} {} ",
        payload_type.len(),
        payload_type,
        payload.len()
    );
    let mut out = Vec::with_capacity(prefix.len() + payload.len());
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(payload);
    out
}

/// Signs a `ProvenanceStatement` into a DSSE envelope using ML-DSA-65.
pub fn sign_provenance_mldsa65(
    statement: &ProvenanceStatement,
    signing_key: &PrivateKey,
) -> Result<DsseEnvelope> {
    let payload_bytes = serde_json::to_vec(statement).context("serializing provenance statement")?;
    let pae = dsse_pae(DSSE_PAYLOAD_TYPE, &payload_bytes);
    let sig = signing_key
        .try_sign(&pae, b"")
        .map_err(|_| anyhow::anyhow!("ML-DSA-65 signing failed"))?;
    let pk = signing_key.get_public_key();
    let keyid = oath::token::mldsa65_kid(&pk);
    Ok(DsseEnvelope {
        payload_type: DSSE_PAYLOAD_TYPE.into(),
        payload: STANDARD.encode(&payload_bytes),
        signatures: vec![DsseSignature {
            keyid,
            alg: "ML-DSA-65".into(),
            sig: STANDARD.encode(sig),
        }],
    })
}

/// Verifies an ML-DSA-65 DSSE provenance envelope against `public_key` and returns the statement.
pub fn verify_provenance_mldsa65(
    envelope: &DsseEnvelope,
    public_key: &PublicKey,
) -> Result<ProvenanceStatement> {
    ensure!(
        envelope.payload_type == DSSE_PAYLOAD_TYPE,
        "unexpected DSSE payloadType {:?}",
        envelope.payload_type
    );
    let payload_bytes = STANDARD
        .decode(&envelope.payload)
        .context("decoding DSSE base64 payload")?;
    let pae = dsse_pae(&envelope.payload_type, &payload_bytes);
    let verified = envelope.signatures.iter().any(|entry| {
        if entry.alg != "ML-DSA-65" {
            return false;
        }
        let Ok(sig_bytes) = STANDARD.decode(&entry.sig) else {
            return false;
        };
        let Ok(sig_arr): Result<[u8; SIG_LEN], _> = sig_bytes.as_slice().try_into() else {
            return false;
        };
        public_key.verify(&pae, &sig_arr, b"")
    });
    ensure!(verified, "no valid ML-DSA-65 signature in DSSE envelope");
    serde_json::from_slice(&payload_bytes).context("decoding provenance statement JSON")
}

/// Descriptor for an OCI manifest subject targeted by a referrer attestation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OciDescriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
}

/// Uploads a signed DSSE provenance envelope as an OCI Distribution v1.1 Referrer manifest.
pub async fn push_oci_referrer_attestation(
    client: &reqwest::Client,
    registry_base: &str,
    repository: &str,
    bearer_token: Option<&str>,
    subject: &OciDescriptor,
    envelope: &DsseEnvelope,
) -> Result<String> {
    let base = registry_base.trim_end_matches('/');
    let repo = repository.trim_matches('/');

    let empty_cfg = b"{}";
    let empty_digest = sha256_digest(empty_cfg);
    upload_oci_blob(client, base, repo, bearer_token, empty_cfg, &empty_digest).await?;

    let envelope_bytes = serde_json::to_vec(envelope).context("serializing DSSE envelope")?;
    let envelope_digest = sha256_digest(&envelope_bytes);
    upload_oci_blob(
        client,
        base,
        repo,
        bearer_token,
        &envelope_bytes,
        &envelope_digest,
    )
    .await?;

    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST_MEDIA_TYPE,
        "artifactType": DSSE_PAYLOAD_TYPE,
        "config": {
            "mediaType": OCI_EMPTY_CONFIG_MEDIA_TYPE,
            "digest": empty_digest,
            "size": empty_cfg.len(),
        },
        "layers": [{
            "mediaType": DSSE_PAYLOAD_TYPE,
            "digest": envelope_digest,
            "size": envelope_bytes.len(),
        }],
        "subject": subject,
    });
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let manifest_digest = sha256_digest(&manifest_bytes);

    let url = format!("{base}/v2/{repo}/manifests/{manifest_digest}");
    let mut req = client
        .put(&url)
        .header(reqwest::header::CONTENT_TYPE, OCI_MANIFEST_MEDIA_TYPE)
        .body(manifest_bytes);
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("pushing OCI referrer manifest to {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("OCI referrer manifest PUT failed with HTTP {status}: {body}");
    }
    Ok(manifest_digest)
}

async fn upload_oci_blob(
    client: &reqwest::Client,
    base: &str,
    repo: &str,
    bearer_token: Option<&str>,
    bytes: &[u8],
    digest: &str,
) -> Result<()> {
    let init_url = format!("{base}/v2/{repo}/blobs/uploads/");
    let mut init_req = client.post(&init_url);
    if let Some(tok) = bearer_token {
        init_req = init_req.bearer_auth(tok);
    }
    let init_resp = init_req
        .send()
        .await
        .with_context(|| format!("starting OCI blob upload at {init_url}"))?;
    let init_status = init_resp.status();
    ensure!(
        init_status.is_success(),
        "OCI blob upload initiation failed with HTTP {init_status}"
    );
    let loc = init_resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .context("OCI blob upload response missing Location header")?;
    let put_base = if loc.starts_with("http://") || loc.starts_with("https://") {
        loc.to_owned()
    } else {
        format!("{base}/{}", loc.trim_start_matches('/'))
    };
    let sep = if put_base.contains('?') { '&' } else { '?' };
    let put_url = format!("{put_base}{sep}digest={digest}");
    let mut put_req = client
        .put(&put_url)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(bytes.to_vec());
    if let Some(tok) = bearer_token {
        put_req = put_req.bearer_auth(tok);
    }
    let put_resp = put_req
        .send()
        .await
        .with_context(|| format!("completing OCI blob upload at {put_url}"))?;
    let put_status = put_resp.status();
    ensure!(
        put_status.is_success(),
        "OCI blob upload PUT failed with HTTP {put_status}"
    );
    Ok(())
}

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fips204::ml_dsa_65::KG;
    use fips204::traits::KeyGen;

    #[test]
    fn provenance_mldsa65_sign_and_verify_roundtrip() {
        let (pk, sk) = KG::try_keygen().unwrap();
        let stmt = build_provenance_statement(
            "https://cast.example.com",
            "team/app",
            "0123456789abcdef",
            "refs/heads/main",
            "run-42",
            vec![ProvenanceSubject {
                name: "app-linux-x86_64.tar.zst".into(),
                digest: BTreeMap::from([("sha256".into(), "deadbeef".into())]),
            }],
        );
        let env = sign_provenance_mldsa65(&stmt, &sk).unwrap();
        assert_eq!(env.signatures[0].alg, "ML-DSA-65");
        let verified = verify_provenance_mldsa65(&env, &pk).unwrap();
        assert_eq!(verified.subject[0].name, "app-linux-x86_64.tar.zst");

        let (other_pk, _) = KG::try_keygen().unwrap();
        assert!(verify_provenance_mldsa65(&env, &other_pk).is_err());
    }
}
