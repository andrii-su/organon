//! Bearer tokens for OAuth sources (Dropbox; Drive and OneDrive next).
//!
//! Organon does not run OAuth flows or hold refresh tokens. The access token
//! comes from an environment variable (fixed for the process), or from a
//! file that something else keeps fresh (`rclone`'s token JSON, a cron job,
//! a Kubernetes secret). The file is re-read before each request, so a
//! refreshed token is picked up without a restart.

use std::path::{Path, PathBuf};

use super::SourceError;

/// Where a source's access token comes from.
#[derive(Clone)]
pub enum BearerToken {
    /// A token read once (from an environment variable).
    Fixed(String),
    /// A file holding the token, re-read on every request.
    File(PathBuf),
}

impl std::fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(_) => write!(f, "BearerToken::Fixed(<redacted>)"),
            Self::File(path) => write!(f, "BearerToken::File({})", path.display()),
        }
    }
}

impl BearerToken {
    /// The current access token. A missing, unreadable or empty file is an
    /// auth error: retrying will not help until the file is fixed.
    pub fn get(&self) -> Result<String, SourceError> {
        match self {
            Self::Fixed(token) => Ok(token.clone()),
            Self::File(path) => read_token_file(path),
        }
    }

    /// Whether a rejected token may have been replaced since it was read.
    pub fn reloadable(&self) -> bool {
        matches!(self, Self::File(_))
    }
}

/// The token in a file: the whole text, or `access_token` of a JSON object
/// (`rclone config` stores tokens that way).
fn read_token_file(path: &Path) -> Result<String, SourceError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| SourceError::Auth(format!("reading token file {}: {e}", path.display())))?;
    parse_token(&text)
        .ok_or_else(|| SourceError::Auth(format!("no access token in {}", path.display())))
}

fn parse_token(text: &str) -> Option<String> {
    let text = text.trim();
    let token = if text.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        value.get("access_token")?.as_str()?.trim().to_string()
    } else {
        text.to_string()
    };
    (!token.is_empty() && !token.contains(char::is_whitespace)).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_files_hold_a_token_or_oauth_json_and_are_reread() {
        assert_eq!(parse_token("  sl.abc123\n").as_deref(), Some("sl.abc123"));
        let rclone =
            r#"{"access_token":"sl.xyz","token_type":"bearer","expiry":"2026-12-18T23:00:00Z"}"#;
        assert_eq!(parse_token(rclone).as_deref(), Some("sl.xyz"));
        for bad in [
            "",
            "  \n",
            "{\"token_type\":\"bearer\"}",
            "two words",
            "{not json",
        ] {
            assert_eq!(parse_token(bad), None, "{bad:?}");
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        let token = BearerToken::File(file.clone());
        assert!(
            matches!(token.get(), Err(SourceError::Auth(_))),
            "missing file"
        );
        std::fs::write(&file, "first").unwrap();
        assert_eq!(token.get().unwrap(), "first");
        std::fs::write(&file, "second").unwrap();
        assert_eq!(token.get().unwrap(), "second", "re-read on every call");
        assert!(token.reloadable() && !BearerToken::Fixed("x".into()).reloadable());
        assert!(!format!("{:?}", BearerToken::Fixed("secret".into())).contains("secret"));
    }
}
