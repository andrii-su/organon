//! Minimal HTTP for change sources, through the system `curl`.
//!
//! `curl` brings TLS, proxies and HTTP/2 without adding a TLS stack to the
//! binary. Credentials go to curl on stdin (`--config -`), never on the
//! command line, where other local users could read them. `~/.curlrc` is
//! ignored (`-q`), so a user's curl defaults cannot change what is sent.

use std::io::{Read, Write};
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

/// Largest response body read: above the sync engine's default object cap
/// ([`super::engine::DEFAULT_MAX_OBJECT_BYTES`]), so that cap, which skips
/// big objects by their listed size, decides first.
pub const MAX_RESPONSE_BYTES: u64 = 128 * 1024 * 1024;

/// True for `http(s)://localhost`, `127.x.x.x` and `[::1]` URLs, where plain
/// HTTP does not cross a network.
pub fn is_loopback_url(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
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
    max_response_bytes: u64,
}

impl CurlTransport {
    /// Basic auth with `(user, password)`, or no auth.
    pub fn new(credentials: Option<(String, String)>) -> Self {
        Self {
            credentials,
            aws_sigv4: None,
            timeout: Duration::from_secs(120),
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
    }

    /// Fail responses with a body over `bytes` (default
    /// [`MAX_RESPONSE_BYTES`]).
    pub fn with_max_response_bytes(mut self, bytes: u64) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    /// Sign every request for S3 in `region` with `(access key id, secret)`.
    pub fn aws_s3(access_key_id: String, secret_access_key: String, region: &str) -> Self {
        Self {
            credentials: Some((access_key_id, secret_access_key)),
            aws_sigv4: Some(format!("aws:amz:{region}:s3")),
            timeout: Duration::from_secs(120),
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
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
        // A fresh private directory (0700, random name), so other local users
        // can neither read the headers nor plant a file or symlink there.
        let dump_dir = tempfile::Builder::new()
            .prefix("organon-http-")
            .tempdir()
            .context("creating a temporary directory for curl")?;
        let headers_file = dump_dir.path().join("headers");
        let mut config = vec![
            format!("url = {}", curl_quote(&req.url)),
            format!("request = {}", curl_quote(&req.method)),
            format!("max-time = {}", self.timeout.as_secs()),
            // Fails early when Content-Length is too big; the read below
            // enforces the cap when there is none.
            format!("max-filesize = {}", self.max_response_bytes),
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
        // `-q` must come first to skip ~/.curlrc.
        cmd.arg("-q");
        // On the command line, not in the config: curl skips unknown config
        // options silently, so a curl without SigV4 would send the keys as
        // Basic auth; an unknown argument makes it fail instead. The provider
        // string is not secret.
        if let Some(provider) = &self.aws_sigv4 {
            cmd.arg("--aws-sigv4").arg(provider);
        }
        let mut child = cmd
            .args(["--silent", "--show-error", "--config", "-", "--dump-header"])
            .arg(&headers_file)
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
        let mut body = Vec::new();
        let read = child
            .stdout
            .take()
            .expect("piped stdout")
            .take(self.max_response_bytes + 1)
            .read_to_end(&mut body);
        if read.is_ok() && body.len() as u64 > self.max_response_bytes {
            let _ = child.kill();
            let _ = child.wait();
            return Err(self.too_large(req));
        }
        let out = child.wait_with_output().context("waiting for curl")?;
        read.context("reading the curl response")?;
        if !out.status.success() {
            // 63: --max-filesize exceeded.
            if out.status.code() == Some(63) {
                return Err(self.too_large(req));
            }
            return Err(SourceError::Other(anyhow!(
                "curl {} {}: {}",
                req.method,
                req.url,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw = std::fs::read_to_string(&headers_file).context("reading headers")?;
        let (status, headers) = parse_last_header_block(&raw)
            .ok_or_else(|| SourceError::Other(anyhow!("no HTTP status from {}", req.url)))?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

impl CurlTransport {
    fn too_large(&self, req: &HttpRequest) -> SourceError {
        SourceError::Other(anyhow!(
            "{} {}: response larger than {} bytes",
            req.method,
            req.url,
            self.max_response_bytes
        ))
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
    fn loopback_urls_are_recognised() {
        for url in [
            "http://localhost:8080/dav/",
            "http://127.0.0.1/x",
            "http://127.1.2.3:9/",
            "http://[::1]:8080/",
            "http://me@LOCALHOST/",
        ] {
            assert!(is_loopback_url(url), "{url}");
        }
        for url in [
            "http://cloud.example.com/dav/",
            "http://localhost.example.com/",
            "http://10.0.0.2/",
            "http://127.0.0.1.example.com/",
            "localhost",
        ] {
            assert!(!is_loopback_url(url), "{url}");
        }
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
