//! What a web app needs from a server to run machines in a browser: the releases that were pushed to it ([`releases`]), and a network
//! ([`relay`], under `/relay`). It serves no web app: that one comes from an address of its own, so every reply here may be read by
//! other sites.
//!
//! Whoever may read the releases may not, for that alone, use the network: see [`Apps`].

pub mod relay;
pub mod releases;

pub use relay::{Config, Relay};
pub use releases::Releases;
pub use subimago_net::policy::Policy;

use axum::{
    body::Bytes,
    extract::{FromRequest, Request, State},
    http::{header, HeaderName, HeaderValue, StatusCode},
    middleware::{from_fn_with_state, map_response, Next},
    response::{IntoResponse, Response},
    Router,
};
use std::{sync::Arc, time::Duration};
use tower_http::cors::{Any, CorsLayer};

/// The time for all of a request's body, which takes up memory until then. One that trickles in gets no more. 4 MiB, the most that
/// the relay and `/blobs/get` take, need about 280 kbit/s.
const BODY_TIME: Duration = Duration::from_secs(120);

/// The body of a request, or why it is refused.
async fn body(request: Request) -> Result<Bytes, (StatusCode, String)> {
    match tokio::time::timeout(BODY_TIME, Bytes::from_request(request, &())).await {
        Ok(body) => body.map_err(|e| (e.status(), e.body_text())),
        Err(_) => Err((StatusCode::REQUEST_TIMEOUT, format!("the body of the request was not here within {} seconds", BODY_TIME.as_secs()))),
    }
}

/// The web apps whose machines may use the network, by the origin a browser says a request comes from. A program that is not a
/// browser can say anything, or nothing: against those there is the token.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Apps {
    /// Those on this computer.
    #[default]
    Local,
    Any,
    These(Vec<String>),
}

impl Apps {
    /// Add what `--app` was given: `https://app.example`, or `*`.
    pub fn allow(&mut self, app: &str) -> Result<(), String> {
        if app == "*" {
            *self = Self::Any;
            return Ok(());
        }
        let host = app.strip_prefix("https://").or_else(|| app.strip_prefix("http://")).map(|h| h.trim_end_matches('/'));
        let plain = |c: char| c.is_ascii_alphanumeric() || ".-:[]".contains(c);
        let Some(host) = host.filter(|h| !h.is_empty() && h.chars().all(plain)) else {
            return Err(format!("{app:?} is not the address of a web app, such as https://app.example"));
        };
        // As a browser writes it.
        let scheme = &app[..app.find("://").expect("it has one") + 3];
        let host = host.to_ascii_lowercase();
        let default = if scheme == "https://" { ":443" } else { ":80" };
        let origin = format!("{scheme}{}", host.strip_suffix(default).unwrap_or(&host));
        match self {
            Self::Any => {}
            Self::These(all) => all.push(origin),
            Self::Local => *self = Self::These(vec![origin]),
        }
        Ok(())
    }

    fn allows(&self, origin: &str) -> bool {
        match self {
            Self::Any => true,
            Self::These(all) => all.iter().any(|a| a == origin),
            Self::Local => {
                let Some(host) = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")) else { return false };
                let name = match host.rsplit_once(':') {
                    Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
                    _ => host,
                };
                matches!(name, "localhost" | "127.0.0.1" | "[::1]")
            }
        }
    }
}

async fn only_apps(State(apps): State<Arc<Apps>>, r: Request, next: Next) -> Response {
    // Browsers send it with every request to another site, and with every POST and DELETE.
    if let Some(origin) = r.headers().get(header::ORIGIN) {
        if !origin.to_str().is_ok_and(|o| apps.allows(o)) {
            return (StatusCode::FORBIDDEN, "this web app may not use the network of this server (see --app)").into_response();
        }
    }
    next.run(r).await
}

/// `network`: the relay and who may use it, or no network.
pub fn router(releases: Releases, network: Option<(Arc<Relay>, Apps)>) -> Router {
    let mut all = releases::router(releases);
    if let Some((relay, apps)) = network {
        all = all.nest("/relay", relay::router(relay).layer(from_fn_with_state(Arc::new(apps), only_apps)));
    }
    let cors = CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]).expose_headers([HeaderName::from_static("x-seq")]).max_age(Duration::from_secs(7200));
    all.layer(map_response(|mut r: Response| async {
        let h = r.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        // For pages that are isolated from other sites, which they have to be to run a machine.
        h.insert(HeaderName::from_static("cross-origin-resource-policy"), HeaderValue::from_static("cross-origin"));
        h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        r
    }))
    .layer(cors)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body that always has another byte to come.
    pub fn endless() -> axum::body::Body {
        axum::body::Body::from_stream(futures_util::stream::unfold((), |_| async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Some((Ok::<_, std::convert::Infallible>("["), ()))
        }))
    }

    #[test]
    fn the_network_is_for_the_apps_that_were_named() {
        let mut apps = Apps::default();
        for ok in ["http://localhost:8000", "http://127.0.0.1", "https://localhost", "http://[::1]:3000"] {
            assert!(apps.allows(ok), "{ok}");
        }
        for bad in ["null", "", "https://evil.example", "http://localhost.evil.example", "http://127.0.0.1.evil.example:80", "http://evil.example:127.0.0.1", "file://localhost"] {
            assert!(!apps.allows(bad), "{bad:?}");
        }
        for bad in ["app.example", "https://", "https://app.example/page", "ftp://app.example", "https://a b", "https://*.app.example"] {
            assert!(apps.allow(bad).is_err(), "{bad:?}");
        }
        assert_eq!(apps, Apps::Local);
        apps.allow("https://App.example:443/").unwrap();
        apps.allow("http://other.example:8080").unwrap();
        assert!(apps.allows("https://app.example") && apps.allows("http://other.example:8080"));
        assert!(!apps.allows("http://app.example") && !apps.allows("http://localhost:8000"), "only those named");
        apps.allow("*").unwrap();
        assert!(apps.allows("https://evil.example"));
    }
}
