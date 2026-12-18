//! `[[sources]]` entries in `config.toml`.
//!
//! ```toml
//! [[sources]]
//! name = "upstream"
//! kind = "git"
//! repo = "/home/me/code/project"
//! rev = "origin/main"          # default HEAD
//! fetch = "origin"             # optional: git fetch before each sync
//!
//! [[sources]]
//! name = "notes"
//! kind = "webdav"
//! url = "https://cloud.example.com/remote.php/dav/files/me/notes/"
//! user = "me"
//! password_env = "ORGANON_NOTES_PASSWORD"   # the secret stays in the environment
//! sync_interval_secs = 300                  # optional: `organon watch` syncs it
//!
//! [[sources]]
//! name = "reports"
//! kind = "s3"
//! url = "https://my-bucket.s3.eu-central-1.amazonaws.com"   # or https://minio:9000/my-bucket
//! prefix = "reports/"
//! region = "eu-central-1"
//! access_key_env = "ORGANON_S3_KEY_ID"
//! secret_key_env = "ORGANON_S3_SECRET"
//!
//! [[sources]]
//! name = "dropbox"
//! kind = "dropbox"
//! path = "/Notes"                                  # default: the whole Dropbox
//! token_file = "/run/secrets/dropbox-token"        # re-read on every request
//! # token_env = "ORGANON_DROPBOX_TOKEN"            # or a fixed token
//! ```

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::dropbox::DropboxSource;
use super::engine::{SyncOptions, DEFAULT_MAX_DELETE_PERCENT};
use super::git::GitSource;
use super::http::{is_loopback_url, CurlTransport};
use super::s3::S3Source;
use super::token::BearerToken;
use super::webdav::WebDavSource;
use super::ChangeSource;

/// One configured change source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceConfig {
    /// Letters, digits, `-` and `_`; names the mirror and state directory.
    pub name: String,
    #[serde(flatten)]
    pub kind: SourceKind,
    /// Absolute mirror directory (default `$ORGANON_HOME/sources/<name>/files`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<PathBuf>,
    /// Sync every N seconds (at least 60) while `organon watch` watches a
    /// directory containing the mirror. Unset: sync only on `organon source sync`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_interval_secs: Option<u64>,
    /// A full listing may delete at most this percent of the mirrored files
    /// (default [`DEFAULT_MAX_DELETE_PERCENT`]); larger deletes, and any
    /// listing with no objects, are held back until `organon source sync
    /// --allow-mass-delete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_delete_percent: Option<u8>,
}

/// Shortest allowed `sync_interval_secs`, to stay within provider rate limits.
pub const MIN_SYNC_INTERVAL_SECS: u64 = 60;

/// Where the files come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SourceKind {
    Git {
        repo: PathBuf,
        #[serde(default = "default_rev")]
        rev: String,
        /// Remote to fetch before each sync.
        #[serde(default)]
        fetch: Option<String>,
    },
    Webdav {
        url: String,
        #[serde(default)]
        user: Option<String>,
        /// Name of the environment variable holding the password or app token.
        #[serde(default)]
        password_env: Option<String>,
    },
    S3 {
        /// Bucket URL, virtual-hosted or path-style.
        url: String,
        /// Mirror only keys under this prefix.
        #[serde(default)]
        prefix: Option<String>,
        /// Signing region (`auto` for Cloudflare R2).
        #[serde(default = "default_region")]
        region: String,
        /// Environment variables holding the access key id and secret key.
        access_key_env: String,
        secret_key_env: String,
    },
    Dropbox {
        /// Folder to mirror (`/Notes`); empty for the whole Dropbox.
        #[serde(default)]
        path: String,
        /// Environment variable holding an access token (fixed for the
        /// process; Dropbox tokens expire after hours, so prefer a file).
        #[serde(default)]
        token_env: Option<String>,
        /// Absolute path of a file with the access token (or OAuth token
        /// JSON with `access_token`), kept fresh by something else; re-read
        /// on every request.
        #[serde(default)]
        token_file: Option<PathBuf>,
    },
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn default_rev() -> String {
    "HEAD".to_string()
}

impl SourceConfig {
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            SourceKind::Git { .. } => "git",
            SourceKind::Webdav { .. } => "webdav",
            SourceKind::S3 { .. } => "s3",
            SourceKind::Dropbox { .. } => "dropbox",
        }
    }

    /// Reject names that cannot be a directory name, and relative mirrors.
    pub fn validate(&self) -> Result<()> {
        let valid = !self.name.is_empty()
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            bail!(
                "source name {:?}: use letters, digits, '-' and '_'",
                self.name
            );
        }
        if let Some(mirror) = &self.mirror {
            if !mirror.is_absolute() {
                bail!("source {}: mirror must be an absolute path", self.name);
            }
        }
        if let SourceKind::Webdav {
            url,
            password_env: Some(_),
            ..
        } = &self.kind
        {
            let plain = url
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
            if plain && !is_loopback_url(url) {
                bail!(
                    "source {}: refusing to send the WebDAV password over plain http:// \
                     (Basic auth is readable on the network); use https://",
                    self.name
                );
            }
        }
        if let Some(secs) = self.sync_interval_secs {
            if secs < MIN_SYNC_INTERVAL_SECS {
                bail!(
                    "source {}: sync_interval_secs must be at least {MIN_SYNC_INTERVAL_SECS}",
                    self.name
                );
            }
        }
        if self.max_delete_percent.is_some_and(|p| p > 100) {
            bail!("source {}: max_delete_percent must be 0-100", self.name);
        }
        Ok(())
    }

    /// Sync options for this source; `allow_mass_delete` lifts the guard.
    pub fn sync_options(&self, allow_mass_delete: bool) -> SyncOptions {
        SyncOptions {
            max_delete_percent: self
                .max_delete_percent
                .unwrap_or(DEFAULT_MAX_DELETE_PERCENT),
            allow_mass_delete,
            ..SyncOptions::default()
        }
    }

    fn home(&self) -> PathBuf {
        crate::config::organon_home()
            .join("sources")
            .join(&self.name)
    }

    pub fn mirror_dir(&self) -> PathBuf {
        self.mirror
            .clone()
            .unwrap_or_else(|| self.home().join("files"))
    }

    pub fn state_db(&self) -> PathBuf {
        self.home().join("state.db")
    }

    /// Build the source. Secrets are read from the environment here, so a
    /// missing variable fails before any request is made.
    pub fn open(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<Box<dyn ChangeSource>> {
        self.validate()?;
        Ok(match &self.kind {
            SourceKind::Git { repo, rev, fetch } => {
                Box::new(GitSource::new(&self.name, repo, rev, fetch.as_deref()))
            }
            SourceKind::Webdav {
                url,
                user,
                password_env,
            } => {
                let credentials = match (user, password_env) {
                    (Some(user), Some(var)) => {
                        let secret = env(var).filter(|v| !v.is_empty()).with_context(|| {
                            format!(
                                "source {}: environment variable {var} is not set",
                                self.name
                            )
                        })?;
                        Some((user.clone(), secret))
                    }
                    (None, None) => None,
                    _ => bail!(
                        "source {}: set both user and password_env, or neither",
                        self.name
                    ),
                };
                Box::new(WebDavSource::new(
                    &self.name,
                    url,
                    CurlTransport::new(credentials),
                )?)
            }
            SourceKind::S3 {
                url,
                prefix,
                region,
                access_key_env,
                secret_key_env,
            } => {
                let secret = |var: &str| {
                    env(var).filter(|v| !v.is_empty()).with_context(|| {
                        format!(
                            "source {}: environment variable {var} is not set",
                            self.name
                        )
                    })
                };
                let transport =
                    CurlTransport::aws_s3(secret(access_key_env)?, secret(secret_key_env)?, region);
                Box::new(S3Source::new(
                    &self.name,
                    url,
                    prefix.as_deref(),
                    transport,
                )?)
            }
            SourceKind::Dropbox {
                path,
                token_env,
                token_file,
            } => {
                let token = match (token_env, token_file) {
                    (Some(var), None) => BearerToken::Fixed(
                        env(var).filter(|v| !v.is_empty()).with_context(|| {
                            format!(
                                "source {}: environment variable {var} is not set",
                                self.name
                            )
                        })?,
                    ),
                    (None, Some(file)) if file.is_absolute() => BearerToken::File(file.clone()),
                    (None, Some(_)) => {
                        bail!("source {}: token_file must be an absolute path", self.name)
                    }
                    _ => bail!("source {}: set one of token_env and token_file", self.name),
                };
                Box::new(DropboxSource::new(
                    &self.name,
                    path,
                    token,
                    CurlTransport::new(None),
                ))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Doc {
        sources: Vec<SourceConfig>,
    }

    const TOML: &str = r#"
[[sources]]
name = "upstream"
kind = "git"
repo = "/code/project"
fetch = "origin"

[[sources]]
name = "notes"
kind = "webdav"
url = "https://cloud.example.com/dav/notes/"
user = "me"
password_env = "NOTES_TOKEN"
mirror = "/data/notes"
sync_interval_secs = 300
max_delete_percent = 20
"#;

    #[test]
    fn webdav_passwords_need_https_off_localhost() {
        let source = |url: &str, password_env: Option<&str>| SourceConfig {
            name: "n".into(),
            kind: SourceKind::Webdav {
                url: url.into(),
                user: Some("me".into()),
                password_env: password_env.map(str::to_string),
            },
            mirror: None,
            sync_interval_secs: None,
            max_delete_percent: None,
        };
        let err = source("HTTP://cloud.example.com/dav/", Some("T"))
            .validate()
            .unwrap_err();
        assert!(err.to_string().contains("plain http://"), "{err}");
        assert!(source("https://cloud.example.com/dav/", Some("T"))
            .validate()
            .is_ok());
        assert!(source("http://127.0.0.1:8080/dav/", Some("T"))
            .validate()
            .is_ok());
        // Without a password nothing secret is sent.
        assert!(source("http://cloud.example.com/dav/", None)
            .validate()
            .is_ok());
    }

    #[test]
    fn parses_both_kinds_with_defaults() {
        let doc: Doc = toml::from_str(TOML).unwrap();
        assert_eq!(
            doc.sources[0].kind,
            SourceKind::Git {
                repo: "/code/project".into(),
                rev: "HEAD".into(),
                fetch: Some("origin".into()),
            }
        );
        assert_eq!(doc.sources[1].kind_name(), "webdav");
        assert_eq!(doc.sources[1].mirror_dir(), PathBuf::from("/data/notes"));
        assert_eq!(doc.sources[0].sync_interval_secs, None);
        assert_eq!(doc.sources[1].sync_interval_secs, Some(300));
    }

    #[test]
    fn max_delete_percent_sets_the_guard() {
        let mut doc: Doc = toml::from_str(TOML).unwrap();
        let opts = doc.sources[0].sync_options(false);
        assert_eq!(opts.max_delete_percent, DEFAULT_MAX_DELETE_PERCENT);
        assert!(!opts.allow_mass_delete);
        let opts = doc.sources[1].sync_options(true);
        assert_eq!(opts.max_delete_percent, 20);
        assert!(opts.allow_mass_delete);
        doc.sources[1].max_delete_percent = Some(101);
        assert!(doc.sources[1].validate().is_err());
    }

    #[test]
    fn rejects_sync_intervals_below_the_minimum() {
        let mut cfg: SourceConfig = toml::from_str::<Doc>(TOML).unwrap().sources[1].clone();
        assert!(cfg.validate().is_ok());
        cfg.sync_interval_secs = Some(MIN_SYNC_INTERVAL_SECS - 1);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn s3_keys_come_from_the_environment() {
        let toml = r#"
[[sources]]
name = "reports"
kind = "s3"
url = "https://minio.local:9000/reports"
access_key_env = "KEY_ID"
secret_key_env = "SECRET"
"#;
        let doc: Doc = toml::from_str(toml).unwrap();
        let s3 = &doc.sources[0];
        assert_eq!(s3.kind_name(), "s3");
        assert!(
            matches!(&s3.kind, SourceKind::S3 { region, prefix: None, .. } if region == "us-east-1")
        );
        let only_id = |k: &str| (k == "KEY_ID").then(|| "AKID".to_string());
        let err = s3.open(&only_id).err().unwrap().to_string();
        assert!(err.contains("SECRET is not set"), "{err}");
        let both = |k: &str| matches!(k, "KEY_ID" | "SECRET").then(|| "x".to_string());
        assert_eq!(s3.open(&both).unwrap().name(), "reports");
    }

    #[test]
    fn dropbox_takes_one_token_source() {
        let source = |extra: &str| -> SourceConfig {
            let toml = format!("[[sources]]\nname = \"db\"\nkind = \"dropbox\"\n{extra}");
            toml::from_str::<Doc>(&toml).unwrap().sources[0].clone()
        };
        let by_file = source("path = \"/Notes\"\ntoken_file = \"/run/token\"");
        assert_eq!(by_file.kind_name(), "dropbox");
        assert_eq!(by_file.open(&|_| None).unwrap().name(), "db");
        let by_env = source("token_env = \"DB_TOKEN\"");
        let err = by_env.open(&|_| None).err().unwrap().to_string();
        assert!(err.contains("DB_TOKEN is not set"), "{err}");
        assert!(by_env.open(&|_| Some("t".into())).is_ok());
        for bad in [
            "",
            "token_file = \"rel/token\"",
            "token_env = \"A\"\ntoken_file = \"/t\"",
        ] {
            assert!(source(bad).open(&|_| Some("t".into())).is_err(), "{bad}");
        }
    }

    #[test]
    fn secrets_come_from_the_environment_only() {
        let doc: Doc = toml::from_str(TOML).unwrap();
        let notes = &doc.sources[1];
        let err = notes.open(&|_| None).err().unwrap().to_string();
        assert!(err.contains("NOTES_TOKEN is not set"), "{err}");
        let ok = notes.open(&|k| (k == "NOTES_TOKEN").then(|| "t0ken".to_string()));
        assert_eq!(ok.unwrap().name(), "notes");
    }

    #[test]
    fn rejects_bad_names_relative_mirrors_and_half_credentials() {
        let mut cfg: SourceConfig = toml::from_str::<Doc>(TOML).unwrap().sources[1].clone();
        cfg.name = "../x".into();
        assert!(cfg.validate().is_err());
        cfg.name = "ok".into();
        cfg.mirror = Some("relative".into());
        assert!(cfg.validate().is_err());
        cfg.mirror = None;
        cfg.kind = SourceKind::Webdav {
            url: "https://x/".into(),
            user: Some("me".into()),
            password_env: None,
        };
        assert!(cfg.open(&|_| None).is_err());
    }
}
