//! B6 (part 1): where a NAS job's repository is for stock restic on another machine — the
//! `-r` value, the environment variables and options of the destination, the files it needs
//! (only with the destination's secrets) — for the job's recovery kit
//! (`docs/backup/plan.md` "B6 (part 1) API").
//!
//! The `-r` value never carries a secret (the REST password goes in `RESTIC_REST_PASSWORD`,
//! not in the URL). Without `include_secrets` the secret variables are named with an empty
//! value and no file is given.

use rynas_api_types::backup::{Destination, KitFile, KitNote, KitVar};

use crate::JobSecrets;

/// The destination part of a recovery kit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KitLocation {
    pub repository: String,
    pub env: Vec<KitVar>,
    pub options: Vec<String>,
    pub files: Vec<KitFile>,
    pub notes: Vec<KitNote>,
}

fn var(name: &str, value: &str) -> KitVar {
    KitVar {
        name: name.into(),
        value: value.into(),
        secret: false,
    }
}

/// `host` as the authority of a URL (an IPv6 address in brackets).
fn url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// The kit's view of `dest` for job `job` (the file names start with it).
pub fn kit_location(dest: &Destination, sec: &JobSecrets, job: &str, include_secrets: bool) -> KitLocation {
    let mut k = KitLocation::default();
    let mut any_secret = false;
    // a secret variable: its value only with the destination's secrets
    let secret = |k: &mut KitLocation, name: &str, value: &str| -> bool {
        let shown = include_secrets && !value.is_empty();
        k.env.push(KitVar {
            name: name.into(),
            value: if shown { value.into() } else { String::new() },
            secret: true,
        });
        shown
    };
    match dest {
        Destination::Local { path } => {
            k.repository = path.clone();
            k.notes.push(KitNote::LocalFolder);
        }
        Destination::Rest { url, user } => {
            let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
            k.repository = format!("rest:{scheme}://{}/", rest.trim_end_matches('/'));
            if !user.is_empty() {
                k.env.push(var("RESTIC_REST_USERNAME", user));
                any_secret |= secret(&mut k, "RESTIC_REST_PASSWORD", &sec.password);
            }
        }
        Destination::Sftp { host, port, user, path } => {
            // restic's URL form: an absolute path after the port's slash (`…:22//srv/x`); the
            // worker's SFTP backend takes every folder from `/` (a relative one too)
            k.repository = format!("sftp://{user}@{}:{port}//{}", url_host(host), path.trim_start_matches('/'));
            if include_secrets && !sec.ssh_private_key.is_empty() {
                any_secret = true;
                let name = format!("{job}-sftp.key");
                k.options.push(format!("-o sftp.args=\"-i {name} -o IdentitiesOnly=yes\""));
                let mut content = sec.ssh_private_key.clone();
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                k.files.push(KitFile { name, content });
            } else {
                k.notes.push(KitNote::SftpKey);
            }
        }
        Destination::S3 {
            endpoint,
            region,
            bucket,
            prefix,
            access_key_id,
        } => {
            let region = if region.is_empty() { "us-east-1" } else { region };
            let server = if endpoint.is_empty() {
                format!("s3.{region}.amazonaws.com")
            } else {
                endpoint.trim_end_matches('/').to_string()
            };
            let prefix = prefix.trim_matches('/');
            k.repository = if prefix.is_empty() {
                format!("s3:{server}/{bucket}")
            } else {
                format!("s3:{server}/{bucket}/{prefix}")
            };
            k.env.push(var("AWS_ACCESS_KEY_ID", access_key_id));
            any_secret |= secret(&mut k, "AWS_SECRET_ACCESS_KEY", &sec.password);
            k.env.push(var("AWS_DEFAULT_REGION", region));
        }
        Destination::B2 { bucket, prefix, key_id, .. } => {
            let prefix = prefix.trim_matches('/');
            k.repository = if prefix.is_empty() {
                format!("b2:{bucket}")
            } else {
                format!("b2:{bucket}:{prefix}")
            };
            k.env.push(var("B2_ACCOUNT_ID", key_id));
            any_secret |= secret(&mut k, "B2_ACCOUNT_KEY", &sec.password);
        }
        Destination::Rclone { remote } => {
            k.repository = format!("rclone:{remote}");
            if include_secrets && !sec.rclone_config.is_empty() {
                any_secret = true;
                let name = format!("{job}-rclone.conf");
                k.env.push(var("RCLONE_CONFIG", &name));
                let mut content = sec.rclone_config.clone();
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                k.files.push(KitFile { name, content });
            } else {
                k.notes.push(KitNote::RcloneRemote);
            }
        }
    }
    if any_secret {
        k.notes.push(KitNote::SecretsIncluded);
    }
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sec() -> JobSecrets {
        JobSecrets {
            repository_password: "repo-pw".into(),
            password: "dest-secret".into(),
            rclone_config: "[gdrive]\ntype = drive\ntoken = {\"x\":1}".into(),
            ssh_private_key: "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----".into(),
            ssh_known_hosts: String::new(),
        }
    }

    fn no_secret(k: &KitLocation) {
        let all = format!("{k:?}");
        for s in ["dest-secret", "token", "OPENSSH", "repo-pw"] {
            assert!(!all.contains(s), "{s} in {all}");
        }
    }

    #[test]
    fn local_and_rest() {
        let k = kit_location(&Destination::Local { path: "/volume1/backup/docs".into() }, &sec(), "docs", true);
        assert_eq!(k.repository, "/volume1/backup/docs");
        assert_eq!(k.notes, vec![KitNote::LocalFolder]);
        assert!(k.env.is_empty());
        let rest = Destination::Rest {
            url: "https://nas2:8000/docs/".into(),
            user: "nas1".into(),
        };
        let k = kit_location(&rest, &sec(), "docs", false);
        assert_eq!(k.repository, "rest:https://nas2:8000/docs/");
        assert_eq!(k.env[0], var("RESTIC_REST_USERNAME", "nas1"));
        assert_eq!((k.env[1].name.as_str(), k.env[1].value.as_str(), k.env[1].secret), ("RESTIC_REST_PASSWORD", "", true));
        no_secret(&k);
        let k = kit_location(&rest, &sec(), "docs", true);
        assert_eq!(k.env[1].value, "dest-secret");
        assert!(!k.repository.contains("dest-secret"), "never in the URL");
        assert_eq!(k.notes, vec![KitNote::SecretsIncluded]);
        let k = kit_location(&Destination::Rest { url: "http://nas2:8000".into(), user: String::new() }, &sec(), "docs", true);
        assert_eq!((k.repository.as_str(), k.env.len(), k.notes.len()), ("rest:http://nas2:8000/", 0, 0));
    }

    #[test]
    fn sftp() {
        let d = Destination::Sftp {
            host: "nas2.lan".into(),
            port: 22,
            user: "backup".into(),
            path: "/srv/restic/docs".into(),
        };
        let k = kit_location(&d, &sec(), "docs", false);
        assert_eq!(k.repository, "sftp://backup@nas2.lan:22//srv/restic/docs");
        assert_eq!(k.notes, vec![KitNote::SftpKey]);
        no_secret(&k);
        let k = kit_location(&d, &sec(), "docs", true);
        assert_eq!(k.files[0].name, "docs-sftp.key");
        assert!(k.files[0].content.ends_with("KEY-----\n"));
        assert_eq!(k.options, vec!["-o sftp.args=\"-i docs-sftp.key -o IdentitiesOnly=yes\"".to_string()]);
        assert_eq!(k.notes, vec![KitNote::SecretsIncluded]);
        let v6 = Destination::Sftp {
            host: "fd00::5".into(),
            port: 2222,
            user: "b".into(),
            path: "repo".into(),
        };
        assert_eq!(kit_location(&v6, &sec(), "docs", false).repository, "sftp://b@[fd00::5]:2222//repo");
    }

    #[test]
    fn s3_b2_rclone() {
        let aws = Destination::S3 {
            endpoint: String::new(),
            region: "eu-west-1".into(),
            bucket: "bk".into(),
            prefix: "/nas1/".into(),
            access_key_id: "AKIA".into(),
        };
        let k = kit_location(&aws, &sec(), "docs", false);
        assert_eq!(k.repository, "s3:s3.eu-west-1.amazonaws.com/bk/nas1");
        let names: Vec<_> = k.env.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_DEFAULT_REGION"]);
        assert_eq!(k.env[2].value, "eu-west-1");
        no_secret(&k);
        let minio = Destination::S3 {
            endpoint: "https://minio.lan:9000/".into(),
            region: String::new(),
            bucket: "bk".into(),
            prefix: String::new(),
            access_key_id: "AK".into(),
        };
        let k = kit_location(&minio, &sec(), "docs", true);
        assert_eq!(k.repository, "s3:https://minio.lan:9000/bk");
        assert_eq!(k.env[1].value, "dest-secret");
        assert_eq!(k.env[2].value, "us-east-1");
        let b2 = Destination::B2 {
            bucket: "bk".into(),
            bucket_id: "id".into(),
            prefix: "nas1".into(),
            key_id: "kid".into(),
        };
        let k = kit_location(&b2, &sec(), "docs", false);
        assert_eq!(k.repository, "b2:bk:nas1");
        assert_eq!((k.env[0].name.as_str(), k.env[1].name.as_str()), ("B2_ACCOUNT_ID", "B2_ACCOUNT_KEY"));
        no_secret(&k);
        let rc = Destination::Rclone { remote: "gdrive:rynas/docs".into() };
        let k = kit_location(&rc, &sec(), "docs", false);
        assert_eq!((k.repository.as_str(), k.notes.as_slice()), ("rclone:gdrive:rynas/docs", &[KitNote::RcloneRemote][..]));
        no_secret(&k);
        let k = kit_location(&rc, &sec(), "docs", true);
        assert_eq!(k.env, vec![var("RCLONE_CONFIG", "docs-rclone.conf")]);
        assert!(k.files[0].content.contains("token"));
        assert_eq!(k.notes, vec![KitNote::SecretsIncluded]);
    }
}
