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

/// Built-in static bearer token authenticator backed by [`SecretString`].
pub struct BearerTokenAuthenticator {
    token: SecretString,
}

impl std::fmt::Debug for BearerTokenAuthenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerTokenAuthenticator")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl BearerTokenAuthenticator {
    /// Creates a new bearer token authenticator storing `token` in a [`SecretString`].
    pub fn new(token: SecretString) -> Self {
        Self { token }
    }

    /// Creates a new bearer token authenticator from a string slice.
    pub fn from_str_secret(token: impl Into<String>) -> Self {
        Self::new(SecretString::from(token.into()))
    }
}

impl ServeAuthenticator for BearerTokenAuthenticator {
    fn authenticate(&self, req: &AuthRequest<'_>) -> Result<AuthIdentity, AuthError> {
        let Some(header) = req.authorization_header else {
            return Err(AuthError::Unauthorized(
                "missing Authorization header".to_owned(),
            ));
        };
        let mut parts = header.trim().splitn(2, char::is_whitespace);
        let scheme = parts.next().unwrap_or("");
        let provided = parts.next().map(str::trim).unwrap_or("");
        if !scheme.eq_ignore_ascii_case("bearer") || provided.is_empty() {
            return Err(AuthError::Unauthorized(
                "invalid Authorization scheme; expected Bearer token".to_owned(),
            ));
        }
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
