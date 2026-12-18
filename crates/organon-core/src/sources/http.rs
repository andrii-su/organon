//! Minimal HTTP for change sources, through the system `curl`.
//!
//! `curl` brings TLS, proxies and HTTP/2 without adding a TLS stack to the
//! binary. Credentials go to curl on stdin (`--config -`), never on the
//! command line, where other local users could read them.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Context};

use super::SourceError;

/// One HTTP request.
#[derive(Clone, Default)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// `Authorization` values are redacted, so a request in an error message or
/// log never shows a token.
impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let v = if k.eq_ignore_ascii_case("authorization") {
                    "<redacted>"
                } else {
                    v.as_str()
                };
                (k.as_str(), v)
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body", &self.body)
            .finish()
    }
}

/// Status, headers (names lowercased) and body.
#[derive(Debug, Clone, Default)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Map auth and throttling statuses to source errors; other statuses are
    /// left to the caller.
    pub fn check_common(&self) -> Result<(), SourceError> {
        match self.status {
            401 | 403 => Err(SourceError::Auth(format!("HTTP {}", self.status))),
            429 | 503 => Err(SourceError::RateLimited {
                retry_after: self
                    .header("retry-after")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(Duration::from_secs),
            }),
            _ => Ok(()),
        }
    }
}

/// Sends HTTP requests. Tests may substitute their own.
pub trait HttpTransport {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, SourceError>;
}

/// HTTP via the `curl` executable, with optional basic auth or AWS SigV4.
pub struct CurlTransport {
    credentials: Option<(String, String)>,
    /// curl `--aws-sigv4` provider string; the credentials are then the
    /// access key id and secret key.
    aws_sigv4: Option<String>,
    timeout: Duration,
}

impl CurlTransport {
    /// Basic auth with `(user, password)`, or no auth.
    pub fn new(credentials: Option<(String, String)>) -> Self {
        Self {
            credentials,
            aws_sigv4: None,
            timeout: Duration::from_secs(120),
        }
    }

    /// Sign every request for S3 in `region` with `(access key id, secret)`.
    pub fn aws_s3(access_key_id: String, secret_access_key: String, region: &str) -> Self {
        Self {
            credentials: Some((access_key_id, secret_access_key)),
            aws_sigv4: Some(format!("aws:amz:{region}:s3")),
            timeout: Duration::from_secs(120),
        }
    }
}

/// A unique temporary file path, removed on drop.
struct TempPath(std::path::PathBuf);

impl TempPath {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("organon-http-{}-{n}.headers", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Quote a value for a curl config file.
fn curl_quote(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("\"{escaped}\"")
}

impl HttpTransport for CurlTransport {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, SourceError> {
        let headers_file = TempPath::new();
        let mut config = vec![
            format!("url = {}", curl_quote(&req.url)),
            format!("request = {}", curl_quote(&req.method)),
            format!("max-time = {}", self.timeout.as_secs()),
        ];
        for (name, value) in &req.headers {
            config.push(format!(
                "header = {}",
                curl_quote(&format!("{name}: {value}"))
            ));
        }
        if let Some((user, password)) = &self.credentials {
            config.push(format!(
                "user = {}",
                curl_quote(&format!("{user}:{password}"))
            ));
        }
        if let Some(body) = &req.body {
            config.push(format!("data-binary = {}", curl_quote(body)));
        }
        let mut cmd = Command::new("curl");
        // On the command line, not in the config: curl skips unknown config
        // options silently, so a curl without SigV4 would send the keys as
        // Basic auth; an unknown argument makes it fail instead. The provider
        // string is not secret.
        if let Some(provider) = &self.aws_sigv4 {
            cmd.arg("--aws-sigv4").arg(provider);
        }
        let mut child = cmd
            .args(["--silent", "--show-error", "--config", "-", "--dump-header"])
            .arg(headers_file.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| SourceError::Other(anyhow!("running curl: {e}")))?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(config.join("\n").as_bytes())
            .context("writing curl config")?;
        let out = child.wait_with_output().context("waiting for curl")?;
        if !out.status.success() {
            return Err(SourceError::Other(anyhow!(
                "curl {} {}: {}",
                req.method,
                req.url,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw = std::fs::read_to_string(headers_file.path()).context("reading headers")?;
        let (status, headers) = parse_last_header_block(&raw)
            .ok_or_else(|| SourceError::Other(anyhow!("no HTTP status from {}", req.url)))?;
        Ok(HttpResponse {
            status,
            headers,
            body: out.stdout,
        })
    }
}

/// Status and headers of the final response in a header dump (after any
/// `100 Continue` or redirect blocks).
fn parse_last_header_block(raw: &str) -> Option<(u16, Vec<(String, String)>)> {
    let block = raw
        .split("\r\n\r\n")
        .flat_map(|b| b.split("\n\n"))
        .filter(|b| b.trim_start().starts_with("HTTP/"))
        .last()?;
    let mut lines = block.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Some((status, headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_header_block_wins() {
        let raw = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 207 Multi-Status\r\nETag: \"x\"\r\nRetry-After: 3\r\n\r\n";
        let (status, headers) = parse_last_header_block(raw).unwrap();
        assert_eq!(status, 207);
        assert!(headers.contains(&("retry-after".into(), "3".into())));
    }

    #[test]
    fn common_statuses_map_to_source_errors() {
        let resp = |status, retry: Option<&str>| HttpResponse {
            status,
            headers: retry
                .map(|r| vec![("retry-after".to_string(), r.to_string())])
                .unwrap_or_default(),
            body: vec![],
        };
        assert!(matches!(
            resp(401, None).check_common(),
            Err(SourceError::Auth(_))
        ));
        assert!(matches!(
            resp(429, Some("7")).check_common(),
            Err(SourceError::RateLimited { retry_after: Some(d) }) if d == Duration::from_secs(7)
        ));
        assert!(resp(207, None).check_common().is_ok());
    }

    #[test]
    fn debug_output_redacts_authorization() {
        let req = HttpRequest {
            headers: vec![("Authorization".into(), "Bearer sl.secret".into())],
            ..HttpRequest::default()
        };
        let shown = format!("{req:?}");
        assert!(
            !shown.contains("sl.secret") && shown.contains("<redacted>"),
            "{shown}"
        );
    }

    #[test]
    fn config_values_are_quoted() {
        assert_eq!(curl_quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(curl_quote("x\ny"), r#""x\ny""#);
    }
}
