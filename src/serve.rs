//! HTTP proxying.
//!
//! Serves the configured hostname/IP/port, forwarding requests to the
//! longest-matching upstream. Routes are loaded once at startup.

use std::collections::HashMap;
use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap},
    response::Response,
    Router,
};

use crate::config::{self, Config, Route};
use crate::error::{Error, Result};
use crate::hosts;

/// Maximum proxied request body size, in bytes.
const MAX_BODY: usize = 64 * 1024 * 1024;

/// State held by the [`proxy`] handler, loaded once at startup.
#[derive(Clone)]
struct AppState {
    routes: Vec<Route>,
    clients: HashMap<Option<String>, reqwest::Client>,
}

impl AppState {
    fn new(routes: Vec<Route>) -> Result<Self> {
        Ok(Self {
            clients: build_clients(&routes)?,
            routes,
        })
    }

    /// Returns the client for `proxy`, falling back to the default (no-proxy) client.
    fn client_for(&self, proxy: &Option<String>) -> reqwest::Client {
        self.clients
            .get(proxy)
            .or_else(|| self.clients.get(&None))
            .cloned()
            .expect("default client is always present")
    }
}

/// Starts the proxy: loads config, applies `/etc/hosts`, binds, and serves.
pub async fn run(path: &str) -> Result<()> {
    let cfg = load_or_create_config(path)?;
    hosts::apply(&cfg.hostname, &cfg.bind_ip)?;
    let origin = cfg.origin();

    let state = AppState::new(cfg.routes)?;

    let app = Router::new()
        .fallback(proxy)
        .with_state(state);

    let ip: std::net::IpAddr = cfg.bind_ip.parse().unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let addr = SocketAddr::from((ip, cfg.port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
            let cmd = if cfg!(target_os = "macos") {
                format!("sudo ifconfig lo0 alias {}", cfg.bind_ip)
            } else {
                format!("sudo ip addr add {} dev lo", cfg.bind_ip)
            };
            return Err(Error::BindUnavailable {
                ip: cfg.bind_ip.clone(),
                cmd,
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let cmd = if cfg!(target_os = "linux") {
                format!(
                    "run: sudo setcap 'cap_net_bind_service=+ep' {}",
                    std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "/path/to/apiproxy".to_string())
                )
            } else {
                "run: sudo apiproxy serve".to_string()
            };
            return Err(Error::PrivilegedPort { port: cfg.port, cmd });
        }
        Err(e) => return Err(e.into()),
    };
    println!("serving on {}", origin);
    axum::serve(listener, app).await?;
    Ok(())
}

/// Loads the config at `path`, creating it with defaults if missing.
fn load_or_create_config(path: &str) -> Result<Config> {
    if !std::path::Path::new(path).exists() {
        let default = Config::default();
        config::save(path, &default)?;
        return Ok(default);
    }
    config::load(path)
}

/// Builds a reqwest client per distinct route proxy, plus a default (no-proxy) client.
fn build_clients(routes: &[Route]) -> Result<HashMap<Option<String>, reqwest::Client>> {
    let mut clients = HashMap::new();
    clients.insert(None, build_client(None)?);
    for route in routes {
        let proxy = route.proxy.clone();
        if proxy.is_some() && !clients.contains_key(&proxy) {
            clients.insert(proxy.clone(), build_client(proxy.as_deref())?);
        }
    }
    Ok(clients)
}

/// Builds a reqwest client, optionally routing requests through `proxy`.
fn build_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if let Some(url) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(url)?);
    }
    Ok(builder.build()?)
}

/// Finds the route with the longest matching key prefix and the remainder.
fn find_route<'a>(routes: &'a [Route], path: &str) -> Option<(&'a Route, String)> {
    let mut best: Option<(&Route, String, usize)> = None;
    for route in routes {
        let key = format!("/{}", route.key.trim_start_matches('/'));
        let remainder = match path.strip_prefix(&key) {
            Some("") => String::new(),
            Some(rest) if rest.starts_with('/') => rest.to_owned(),
            _ => continue,
        };
        if best.as_ref().is_none_or(|(_, _, len)| key.len() > *len) {
            best = Some((route, remainder, key.len()));
        }
    }
    best.map(|(route, remainder, _)| (route, remainder))
}

/// Builds the upstream URL: base + remainder + query string.
fn build_target(url: &str, remainder: &str, query: Option<&str>) -> String {
    let mut target = url.trim_end_matches('/').to_owned();
    target.push_str(remainder);
    if let Some(query) = query {
        target.push('?');
        target.push_str(query);
    }
    target
}

/// Drops hop-by-hop headers that must not be forwarded to upstream.
fn strip_hop_by_hop(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if is_hop_by_hop(name.as_str())
            || name == header::HOST
            || name == header::CONTENT_LENGTH
        {
            continue;
        }
        out.insert(name.clone(), value.clone());
    }
    out
}

/// Reports whether `name` is a hop-by-hop header.
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Forwards one request to its matched upstream, streaming the response back.
async fn proxy(State(state): State<AppState>, req: Request) -> Result<Response> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);

    let (target, client) = match find_route(&state.routes, &path) {
        Some((route, remainder)) => (
            build_target(&route.url, &remainder, query.as_deref()),
            state.client_for(&route.proxy),
        ),
        None => return Err(Error::NotFound),
    };

    let headers = strip_hop_by_hop(req.headers());

    let body = axum::body::to_bytes(req.into_body(), MAX_BODY).await?;

    let resp = client
        .request(method, &target)
        .headers(headers)
        .body(body)
        .send()
        .await?;

    let status = resp.status();
    let headers = strip_hop_by_hop(resp.headers());

    let mut response = Response::new(Body::from_stream(resp.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;

    Ok(response)
}
