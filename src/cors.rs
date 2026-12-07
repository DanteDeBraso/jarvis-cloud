//! Cross-origin access for browser clients, such as Jarvis Web, that are served from another origin.
//!
//! It stays off unless `JARVIS_WEB_ORIGINS` lists origins. Clients authenticate with bearer
//! tokens, never cookies, so the answers never allow credentials.

use std::{net::Ipv4Addr, time::Duration};

use axum::http::{HeaderValue, Method, header};
use tower_http::cors::{AllowOrigin, CorsLayer};
use url::{Host, Url};

/// How long a browser may reuse a preflight answer instead of asking again before each call.
const PREFLIGHT_CACHE: Duration = Duration::from_secs(600);

/// Reads the comma-separated origins. `None` when there are none, which leaves CORS off.
pub(super) fn layer(config: &str) -> Result<Option<CorsLayer>, String> {
    let origins = config
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            origin(part).ok_or_else(|| {
                format!(
                    "JARVIS_WEB_ORIGINS must list HTTPS origins without a path, or plain HTTP for \
                     localhost and 127.0.0.1 only: {part}"
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if origins.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
            .max_age(PREFLIGHT_CACHE),
    ))
}

/// An HTTPS origin, or plain HTTP on the developer's own machine, written the way a browser sends
/// it in `Origin`: lowercase host, no default port and no trailing slash.
fn origin(raw: &str) -> Option<HeaderValue> {
    let url = Url::parse(raw).ok()?;
    let local = matches!(url.host(), Some(Host::Domain("localhost")))
        || url.host() == Some(Host::Ipv4(Ipv4Addr::LOCALHOST));
    let secure = url.scheme() == "https" || (url.scheme() == "http" && local);
    if !secure
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    HeaderValue::from_str(&url.origin().ascii_serialization()).ok()
}
