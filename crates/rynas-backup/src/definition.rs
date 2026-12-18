//! B3 job definition inside the repository, the pure part (docs/backup/b3-work-packages.md,
//! package C): build the [`JobDefinition`] of a job, its hash, and the checks of one read back.
//!
//! The definition is the file `/rynas-definition/<job>/job.json` of a version tagged
//! `rynas`, [`DEFINITION_TAG`](rynas_api_types::backup::DEFINITION_TAG),
//! `rynas-definition:<job>` and the machine tag: encrypted with the repository key as every
//! restic blob, invisible to the job's retention, lists and `latest` (no job tag), and an
//! ordinary small version for restic (`restic dump <id> /rynas-definition/<job>/job.json`).

use std::collections::BTreeMap;

use rynas_api_types::backup::{
    BackupJob, DEFINITION_FORMAT, DEFINITION_MAX_BYTES, DefinitionShare, DefinitionVolume, JobDefinition,
};
use rynas_api_types::scheduler::{NotifyPolicy, TaskTrigger};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// What [`build`] needs besides the job.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub schedule: Option<TaskTrigger>,
    pub enabled: bool,
    pub notify: Option<NotifyPolicy>,
    pub hostname: String,
    pub machine: String,
    pub rynas_version: String,
    /// The volumes the job's paths are on.
    pub volumes: Vec<DefinitionVolume>,
    /// The shares its sources name, with their paths.
    pub shares: Vec<DefinitionShare>,
    /// Only with `include_secrets`: the destination's secrets by field
    /// (never `repository_password`).
    pub secrets: Option<BTreeMap<String, String>>,
}

/// The definition of `job` (its `sealed` dropped), format
/// [`DEFINITION_FORMAT`](rynas_api_types::backup::DEFINITION_FORMAT). The context's secrets
/// are kept only when the job's [`DefinitionPolicy::include_secrets`] is on, and never the
/// repository password.
///
/// [`DefinitionPolicy::include_secrets`]: rynas_api_types::backup::DefinitionPolicy::include_secrets
pub fn build(job: &BackupJob, ctx: Context, now_ms: u64) -> JobDefinition {
    let mut job = job.clone();
    job.sealed = None;
    // this NAS' own re-attach id means nothing to another one
    job.adoption = None;
    // the destination's secrets only when the job asks for them; the repository password
    // never (it is what protects everything else in the repository)
    let secrets = ctx
        .secrets
        .filter(|_| job.definition.include_secrets)
        .map(|m| {
            m.into_iter()
                .filter(|(k, v)| k != "repository_password" && !v.is_empty())
                .collect::<BTreeMap<_, _>>()
        })
        .filter(|m| !m.is_empty());
    let mut volumes = ctx.volumes;
    volumes.sort_by(|a, b| a.path.cmp(&b.path));
    volumes.dedup_by(|a, b| a.path == b.path);
    let mut shares = ctx.shares;
    shares.sort_by(|a, b| a.name.cmp(&b.name));
    shares.dedup_by(|a, b| a.name == b.name);
    JobDefinition {
        format: DEFINITION_FORMAT,
        written_ms: now_ms,
        rynas_version: ctx.rynas_version,
        hostname: ctx.hostname,
        machine: ctx.machine,
        job,
        schedule: ctx.schedule,
        enabled: ctx.enabled,
        notify: ctx.notify,
        volumes,
        shares,
        secrets,
    }
}

/// Hex SHA-256 of the definition's JSON without `written_ms` (object keys sorted): a run
/// writes a new version only when it changed.
pub fn hash(def: &JobDefinition) -> String {
    let mut v = serde_json::to_value(def).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        m.remove("written_ms");
    }
    let mut text = String::new();
    canonical(&v, &mut text);
    let d = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for b in d.iter() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `v` as JSON with every object's keys sorted, whatever map type serde_json was built
/// with: the same definition always gives the same text.
fn canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical(&m[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// Larger than [`DEFINITION_MAX_BYTES`](rynas_api_types::backup::DEFINITION_MAX_BYTES),
    /// not JSON, or a job that does not pass `normalize_job`.
    Invalid(String),
    /// `format` newer than this rynas reads (`backup_definition_newer`).
    Newer(u32),
}

/// A definition read back from a repository: parsed, its format and job checked.
pub fn parse(bytes: &[u8]) -> Result<JobDefinition, ReadError> {
    if bytes.len() as u64 > DEFINITION_MAX_BYTES {
        return Err(ReadError::Invalid(format!(
            "the job definition is larger than {DEFINITION_MAX_BYTES} bytes"
        )));
    }
    let v: Value =
        serde_json::from_slice(bytes).map_err(|e| ReadError::Invalid(format!("the job definition is not JSON: {e}")))?;
    // the format first: a newer rynas may have changed anything else
    let format = v
        .get("format")
        .and_then(Value::as_u64)
        .ok_or_else(|| ReadError::Invalid("the job definition has no format".into()))?;
    if format > u64::from(DEFINITION_FORMAT) {
        return Err(ReadError::Newer(u32::try_from(format).unwrap_or(u32::MAX)));
    }
    if format == 0 {
        return Err(ReadError::Invalid("the job definition has format 0".into()));
    }
    let mut def: JobDefinition =
        serde_json::from_value(v).map_err(|e| ReadError::Invalid(format!("the job definition is damaged: {e}")))?;
    // the job's own checks; a definition never holds sealed secrets, which the checks ask
    // for: a placeholder stands in while they run
    def.job.sealed = Some("-".into());
    def.job = crate::normalize_job(def.job).map_err(|e| ReadError::Invalid(format!("the job in the definition: {e}")))?;
    def.job.sealed = None;
    // never written by rynas: not trusted
    if let Some(m) = def.secrets.as_mut() {
        m.remove("repository_password");
    }
    Ok(def)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::{BackupSource, DefinitionPolicy, Destination, Maintenance, Retention};

    fn job(include_secrets: bool) -> BackupJob {
        BackupJob {
            name: "docs".into(),
            description: "the documents".into(),
            sources: vec![
                BackupSource::Share { name: "docs".into() },
                BackupSource::Folder {
                    path: "/volume1/homes/anna".into(),
                },
            ],
            destination: Destination::Local {
                path: "/media/usb1/backup".into(),
            },
            retention: Retention::SMART,
            maintenance: Maintenance::default(),
            excludes: vec!["*.tmp".into()],
            use_snapshot: true,
            stop_stacks: vec![],
            bandwidth_kib: 0,
            sealed: Some("c2VhbGVk".into()),
            ssh_public_key: String::new(),
            overrides: Default::default(),
            definition: DefinitionPolicy {
                store: true,
                include_secrets,
            },
            adoption: Some("adopt-0123456789abcdef".into()),
            restore_test: Default::default(),
        }
    }

    fn ctx() -> Context {
        let secrets = [
            ("repository_password", "repo-pw"),
            ("password", "rest-pw"),
            ("rclone_config", ""),
            ("ssh_private_key", "KEY"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        Context {
            enabled: true,
            hostname: "nas".into(),
            machine: "rynas-machine:0123".into(),
            rynas_version: "0.9.84".into(),
            volumes: vec![
                DefinitionVolume {
                    path: "/volume1".into(),
                    uuid: "u1".into(),
                    label: "vol1".into(),
                },
                DefinitionVolume {
                    path: "/volume1".into(),
                    uuid: "u1".into(),
                    label: "vol1".into(),
                },
            ],
            shares: vec![DefinitionShare {
                name: "docs".into(),
                path: "/volume1/docs".into(),
            }],
            secrets: Some(secrets),
            ..Default::default()
        }
    }

    #[test]
    fn build_drops_sealed_and_keeps_secrets_only_when_asked() {
        let d = build(&job(false), ctx(), 1000);
        assert_eq!(d.format, DEFINITION_FORMAT);
        assert_eq!(d.job.sealed, None);
        assert_eq!(d.job.adoption, None, "this NAS' re-attach id is not written");
        assert_eq!(d.secrets, None);
        assert_eq!(d.volumes.len(), 1, "one entry per volume");
        let text = serde_json::to_string(&d).unwrap();
        for secret in ["repo-pw", "rest-pw", "KEY", "c2VhbGVk", "sealed", "secrets", "adopt-"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }

        let d = build(&job(true), ctx(), 1000);
        let s = d.secrets.clone().unwrap();
        assert_eq!(s.get("password").map(String::as_str), Some("rest-pw"));
        assert_eq!(s.get("ssh_private_key").map(String::as_str), Some("KEY"));
        assert!(!s.contains_key("repository_password"));
        assert!(!s.contains_key("rclone_config"), "empty fields are left out");
        let text = serde_json::to_string(&d).unwrap();
        assert!(!text.contains("repo-pw") && !text.contains("c2VhbGVk"));

        // opted in, but only the repository password: nothing
        let mut c = ctx();
        c.secrets = Some([("repository_password".to_string(), "repo-pw".to_string())].into());
        assert_eq!(build(&job(true), c, 1).secrets, None);
    }

    #[test]
    fn hash_is_stable_and_ignores_the_time() {
        let a = build(&job(false), ctx(), 1000);
        let b = build(&job(false), ctx(), 99_999);
        assert_eq!(hash(&a), hash(&b));
        assert_eq!(hash(&a).len(), 64);
        assert_eq!(hash(&a), hash(&a.clone()));
        let mut j = job(false);
        j.excludes.push("*.bak".into());
        assert_ne!(hash(&a), hash(&build(&j, ctx(), 1000)));
        let mut c = ctx();
        c.enabled = false;
        assert_ne!(hash(&a), hash(&build(&job(false), c, 1000)));
    }

    #[test]
    fn parse_reads_back_and_refuses_newer_or_damaged() {
        let d = build(&job(true), ctx(), 1000);
        let bytes = serde_json::to_vec_pretty(&d).unwrap();
        assert_eq!(parse(&bytes).unwrap(), d);

        let mut v = serde_json::to_value(&d).unwrap();
        v["format"] = DEFINITION_FORMAT.saturating_add(1).into();
        v["job"] = serde_json::json!({"anything": "a newer rynas wrote"});
        assert_eq!(
            parse(&serde_json::to_vec(&v).unwrap()),
            Err(ReadError::Newer(DEFINITION_FORMAT + 1))
        );

        for bad in [&b"not json"[..], &bytes[..bytes.len() / 2], b"{}", b"{\"format\":0}", b"[1]"] {
            assert!(matches!(parse(bad), Err(ReadError::Invalid(_))), "{}", String::from_utf8_lossy(bad));
        }
        let mut v = serde_json::to_value(&d).unwrap();
        v["job"]["name"] = "Not Valid".into();
        assert!(matches!(parse(&serde_json::to_vec(&v).unwrap()), Err(ReadError::Invalid(_))));
        let mut v = serde_json::to_value(&d).unwrap();
        v["secrets"]["repository_password"] = "planted".into();
        assert!(!parse(&serde_json::to_vec(&v).unwrap()).unwrap().secrets.unwrap().contains_key("repository_password"));

        let big = vec![b' '; DEFINITION_MAX_BYTES as usize + 1];
        assert!(matches!(parse(&big), Err(ReadError::Invalid(_))));
    }
}
