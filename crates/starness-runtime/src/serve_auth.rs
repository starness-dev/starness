//! Pluggable authentication and bind-address safety helpers for `starness serve`.

use std::net::{IpAddr, SocketAddr};

use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};

/// Coarse-grained action category passed to [`ServeAuthenticator::authenticate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAction {
    Read,
    DispatchEvent,
    UploadBlob,
    DownloadBlob,
    CancelInstance,
    PurgeInstance,
    InternalTimerTick,
    Reload,
    WriteSecret,
    Mcp,
}

/// Request metadata inspected by a [`ServeAuthenticator`].
#[derive(Debug, Clone, Copy)]
pub struct AuthRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub action: AuthAction,
    pub machine_id: Option<&'a str>,
    pub instance_id: Option<&'a str>,
    pub authorization_header: Option<&'a str>,
    pub headers: &'a [(String, String)],
}

/// Authenticated caller identity returned by [`ServeAuthenticator::authenticate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthIdentity {
    pub subject: String,
}

/// Authentication or authorization failure returned by [`ServeAuthenticator::authenticate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Missing or invalid credentials (`401 Unauthorized` + `WWW-Authenticate: Bearer realm="starness"`).
    Unauthorized(String),
    /// Valid credentials that lack permission for the requested action (`403 Forbidden`).
    Forbidden(String),
}

/// Pluggable authentication/authorization hook for `starness serve`.
pub trait ServeAuthenticator: Send + Sync + std::fmt::Debug {
    fn authenticate(&self, req: &AuthRequest<'_>) -> Result<AuthIdentity, AuthError>;
}

/// Constant-time comparison of two byte slices via XOR-fold over their SHA-256 digests,
/// avoiding both timing and length leaks.
fn constant_time_token_eq(expected: &str, provided: &str) -> bool {
    let expected_digest = Sha256::digest(expected.as_bytes());
    let provided_digest = Sha256::digest(provided.as_bytes());
    let mut diff: u8 = 0;
    for (a, b) in expected_digest.iter().zip(provided_digest.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Environment variable selecting an opt-in custom HTTP header for [`BearerTokenAuthenticator`].
///
/// Reverse proxies and hosting gateways often consume or strip the standard `Authorization`
/// header for their own edge authentication. Setting `STARNESS_SERVE_AUTH_HEADER` (for example,
/// `x-starness-serve-token`) lets `starness serve` authenticate directly on a forwarded header
/// without an extra proxy bridge.
pub const SERVE_AUTH_HEADER_ENV: &str = "STARNESS_SERVE_AUTH_HEADER";

/// Default HTTP header inspected by [`BearerTokenAuthenticator`].
pub const DEFAULT_SERVE_AUTH_HEADER: &str = "authorization";

/// Built-in static bearer token authenticator backed by [`SecretString`].
///
/// Reads `Authorization: Bearer <token>` by default, or an opt-in custom header configured via
/// [`Self::with_header`] / [`Self::with_env_header`] (`STARNESS_SERVE_AUTH_HEADER`), stripping an
/// optional `Bearer ` prefix on custom headers.
pub struct BearerTokenAuthenticator {
    token: SecretString,
    header_name: String,
}

impl std::fmt::Debug for BearerTokenAuthenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerTokenAuthenticator")
            .field("token", &"[REDACTED]")
            .field("header_name", &self.header_name)
            .finish()
    }
}

impl BearerTokenAuthenticator {
    /// Creates a new bearer token authenticator storing `token` in a [`SecretString`].
    pub fn new(token: SecretString) -> Self {
        Self {
            token,
            header_name: DEFAULT_SERVE_AUTH_HEADER.to_owned(),
        }
    }

    /// Creates a new bearer token authenticator from a string slice.
    pub fn from_str_secret(token: impl Into<String>) -> Self {
        Self::new(SecretString::from(token.into()))
    }

    /// Configures the HTTP header name inspected for credentials (case-insensitive).
    /// Empty or whitespace-only values fall back to `authorization`.
    #[must_use]
    pub fn with_header(mut self, header_name: impl AsRef<str>) -> Self {
        let normalized = header_name.as_ref().trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            self.header_name = normalized;
        }
        self
    }

    /// Applies `STARNESS_SERVE_AUTH_HEADER` from the process environment when set and non-empty.
    #[must_use]
    pub fn with_env_header(self) -> Self {
        match std::env::var(SERVE_AUTH_HEADER_ENV) {
            Ok(raw) if !raw.trim().is_empty() => self.with_header(raw),
            _ => self,
        }
    }

    /// Returns the lowercased HTTP header name inspected by this authenticator.
    pub fn header_name(&self) -> &str {
        &self.header_name
    }
}

fn find_header_value<'a>(headers: &'a [(String, String)], lower_name: &str) -> Option<&'a str> {
    headers
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(lower_name))
        .map(|(_, v)| v.as_str())
}

impl ServeAuthenticator for BearerTokenAuthenticator {
    fn authenticate(&self, req: &AuthRequest<'_>) -> Result<AuthIdentity, AuthError> {
        let provided = if self.header_name == DEFAULT_SERVE_AUTH_HEADER {
            let Some(header) = req
                .authorization_header
                .or_else(|| find_header_value(req.headers, DEFAULT_SERVE_AUTH_HEADER))
            else {
                return Err(AuthError::Unauthorized(
                    "missing Authorization header".to_owned(),
                ));
            };
            let mut parts = header.trim().splitn(2, char::is_whitespace);
            let scheme = parts.next().unwrap_or("");
            let token = parts.next().map(str::trim).unwrap_or("");
            if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
                return Err(AuthError::Unauthorized(
                    "invalid Authorization scheme; expected Bearer token".to_owned(),
                ));
            }
            token
        } else {
            let Some(header) = find_header_value(req.headers, &self.header_name) else {
                return Err(AuthError::Unauthorized(format!(
                    "missing {} header",
                    self.header_name
                )));
            };
            let trimmed = header.trim();
            // Custom headers accept both raw `<token>` and `Bearer <token>`.
            let token = match trimmed.split_once(char::is_whitespace) {
                Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer") => rest.trim(),
                _ => trimmed,
            };
            if token.is_empty() {
                return Err(AuthError::Unauthorized(format!(
                    "empty {} header",
                    self.header_name
                )));
            }
            token
        };

        if !constant_time_token_eq(self.token.expose_secret(), provided) {
            return Err(AuthError::Unauthorized("invalid bearer token".to_owned()));
        }
        Ok(AuthIdentity {
            subject: "bearer".to_owned(),
        })
    }
}

/// Returns `true` when `bind_addr` targets a loopback interface (`127.0.0.1`, `[::1]`,
/// `localhost`, or any parsed `SocketAddr` / `IpAddr` where `ip.is_loopback()`).
pub fn is_loopback_bind_addr(bind_addr: &str) -> bool {
    let trimmed = bind_addr.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return sock.ip().is_loopback();
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    if let Some((host, _port)) = trimmed.rsplit_once(':') {
        let normalized = host.trim_start_matches('[').trim_end_matches(']');
        if normalized.eq_ignore_ascii_case("localhost") {
            return true;
        }
        if let Ok(ip) = normalized.parse::<IpAddr>() {
            return ip.is_loopback();
        }
        return false;
    }
    trimmed.eq_ignore_ascii_case("localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req<'a>(auth_header: Option<&'a str>) -> AuthRequest<'a> {
        AuthRequest {
            method: "GET",
            path: "/machines",
            action: AuthAction::Read,
            machine_id: None,
            instance_id: None,
            authorization_header: auth_header,
            headers: &[],
        }
    }

    #[test]
    fn bearer_authenticator_validates_and_redacts() {
        let auth = BearerTokenAuthenticator::from_str_secret("s3cr3t-token-value");
        assert!(format!("{auth:?}").contains("REDACTED"));
        assert!(!format!("{auth:?}").contains("s3cr3t-token-value"));

        assert_eq!(
            auth.authenticate(&sample_req(None)),
            Err(AuthError::Unauthorized(
                "missing Authorization header".to_owned()
            ))
        );
        assert!(matches!(
            auth.authenticate(&sample_req(Some("Basic abc"))),
            Err(AuthError::Unauthorized(_))
        ));
        assert!(matches!(
            auth.authenticate(&sample_req(Some("Bearer "))),
            Err(AuthError::Unauthorized(_))
        ));
        let wrong = auth.authenticate(&sample_req(Some("Bearer wrong")));
        assert!(matches!(wrong, Err(AuthError::Unauthorized(_))));
        assert!(!format!("{wrong:?}").contains("s3cr3t-token-value"));

        assert_eq!(
            auth.authenticate(&sample_req(Some("Bearer s3cr3t-token-value"))),
            Ok(AuthIdentity {
                subject: "bearer".to_owned()
            })
        );
        assert!(auth.authenticate(&sample_req(Some("bearer   s3cr3t-token-value"))).is_ok());
    }

    #[test]
    fn custom_header_authenticator_accepts_raw_or_bearer_and_ignores_proxy_authorization() {
        let auth = BearerTokenAuthenticator::from_str_secret("s3cr3t-token-value")
            .with_header("X-Starness-Serve-Token");
        assert_eq!(auth.header_name(), "x-starness-serve-token");

        let proxy_only = AuthRequest {
            method: "GET",
            path: "/machines",
            action: AuthAction::Read,
            machine_id: None,
            instance_id: None,
            authorization_header: Some("Bearer proxy-edge-token"),
            headers: &[("authorization".to_owned(), "Bearer proxy-edge-token".to_owned())],
        };
        assert_eq!(
            auth.authenticate(&proxy_only),
            Err(AuthError::Unauthorized(
                "missing x-starness-serve-token header".to_owned()
            ))
        );

        let raw_custom = AuthRequest {
            headers: &[
                ("authorization".to_owned(), "Bearer different-proxy-token".to_owned()),
                (
                    "x-starness-serve-token".to_owned(),
                    "s3cr3t-token-value".to_owned(),
                ),
            ],
            ..proxy_only
        };
        assert!(auth.authenticate(&raw_custom).is_ok());

        let bearer_custom = AuthRequest {
            headers: &[(
                "x-starness-serve-token".to_owned(),
                "Bearer s3cr3t-token-value".to_owned(),
            )],
            ..proxy_only
        };
        assert!(auth.authenticate(&bearer_custom).is_ok());

        let wrong_custom = AuthRequest {
            headers: &[("x-starness-serve-token".to_owned(), "wrong".to_owned())],
            ..proxy_only
        };
        assert_eq!(
            auth.authenticate(&wrong_custom),
            Err(AuthError::Unauthorized("invalid bearer token".to_owned()))
        );
    }

    #[test]
    fn loopback_bind_addr_classification() {
        assert!(is_loopback_bind_addr("127.0.0.1:8080"));
        assert!(is_loopback_bind_addr("127.0.0.2:0"));
        assert!(is_loopback_bind_addr("[::1]:8080"));
        assert!(is_loopback_bind_addr("[::1]:0"));
        assert!(is_loopback_bind_addr("localhost:8080"));
        assert!(is_loopback_bind_addr("LOCALHOST:0"));
        assert!(is_loopback_bind_addr("localhost"));

        assert!(!is_loopback_bind_addr("0.0.0.0:8080"));
        assert!(!is_loopback_bind_addr("0.0.0.0:0"));
        assert!(!is_loopback_bind_addr("[::]:8080"));
        assert!(!is_loopback_bind_addr("100.64.0.1:8080"));
        assert!(!is_loopback_bind_addr("192.168.1.10:8080"));
        assert!(!is_loopback_bind_addr("example.com:8080"));
        assert!(!is_loopback_bind_addr(""));
    }
}
