//! The API over HTTP: a POST with a JSON request, answered with JSON.

use super::access::Sender;
use super::{Api, Denied};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, FORWARDED, HeaderMap, VIA};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::timeout;

const LARGEST_REQUEST: usize = 64 * 1024;
const MOST_CONNECTIONS: usize = 64;
/// For a client to send its request.
const PATIENCE: Duration = Duration::from_secs(10);

/// The `[http]` section of the configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    /// Required: every bot on a machine needs one of its own.
    pub port: u16,
    #[serde(default = "localhost")]
    pub address: IpAddr,
    /// Reverse proxies whose `X-Forwarded-For` says where a request is from.
    #[serde(default)]
    pub trusted_proxies: Vec<IpAddr>,
}

fn localhost() -> IpAddr {
    Ipv4Addr::LOCALHOST.into()
}

pub async fn serve(listener: std::net::TcpListener, config: Http, api: Arc<Api>) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(e) => return log::error!("HTTP server: {e}"),
    };
    let config = Arc::new(config);
    let connections = Arc::new(Semaphore::new(MOST_CONNECTIONS));
    loop {
        let Ok(slot) = connections.clone().acquire_owned().await else {
            return;
        };
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of file descriptors, say: that passes.
                log::warn!("HTTP server: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let (api, config) = (api.clone(), config.clone());
        tokio::spawn(async move {
            let service = hyper::service::service_fn(|request| {
                let (api, config) = (api.clone(), config.clone());
                async move { Ok::<_, Infallible>(answer(request, peer, &config, &api).await) }
            });
            let served = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(PATIENCE)
                .serve_connection(TokioIo::new(stream), service)
                .await;
            if let Err(e) = served {
                log::debug!("HTTP connection from {peer}: {e}");
            }
            drop(slot);
        });
    }
}

async fn answer(request: Request<Incoming>, peer: SocketAddr, config: &Http, api: &Arc<Api>) -> Response<Full<Bytes>> {
    let failed = |status, error: &str| reply(status, &json!({ "success": false, "error": error }));
    if request.method() != Method::POST {
        return failed(StatusCode::METHOD_NOT_ALLOWED, "send a POST with a JSON request");
    }
    let Some(address) = source(peer.ip(), request.headers(), &config.trusted_proxies) else {
        return failed(StatusCode::FORBIDDEN, "this came through a proxy that is not in trusted_proxies");
    };
    let header = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok());
    let sender = Sender::Web {
        address,
        claimed_owner: header("x-secondlife-owner-key").and_then(|id| id.trim().parse().ok()),
    };
    let bearer = header(AUTHORIZATION.as_str())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|token| token.trim().to_owned());
    let body = match timeout(PATIENCE, Limited::new(request.into_body(), LARGEST_REQUEST).collect()).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(_)) => return failed(StatusCode::BAD_REQUEST, "the request is too large or was cut off"),
        Err(_) => return failed(StatusCode::REQUEST_TIMEOUT, "the request took too long"),
    };
    let mut asked = match serde_json::from_slice(&body) {
        Ok(Value::Object(asked)) => asked,
        _ => return failed(StatusCode::BAD_REQUEST, "the body must be a JSON object"),
    };
    if let Some(token) = bearer {
        asked.insert("token".into(), token.into());
    }
    match api.request(asked, sender).await {
        Ok(answer) => reply(StatusCode::OK, &answer),
        Err(Denied) => failed(StatusCode::FORBIDDEN, "unknown token, or not yours to use"),
    }
}

/// Where a request really comes from. None if a proxy we do not know passed
/// it on: its own address would then stand for the whole world.
fn source(peer: IpAddr, headers: &HeaderMap, proxies: &[IpAddr]) -> Option<IpAddr> {
    let peer = peer.to_canonical();
    if !proxies.contains(&peer) {
        // Linden Lab's own proxies add Via and X-Forwarded-For too, so this
        // only matters for an address that could be in `hosts`.
        let forwarded = [VIA, FORWARDED].iter().any(|name| headers.contains_key(name)) || headers.contains_key("x-forwarded-for");
        return (!(forwarded && peer.is_loopback())).then_some(peer);
    }
    // Each proxy adds the address it saw at the end; what is before the last
    // one we trust is only what the client says.
    let mut hops = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        for hop in value.to_str().ok()?.split(',') {
            hops.push(hop.trim().parse::<IpAddr>().ok().map(|hop| hop.to_canonical()));
        }
    }
    // A program on the proxy's own machine names a trusted address only.
    let first = *hops.first()?;
    hops.into_iter()
        .rev()
        .find(|hop| hop.is_none_or(|hop| !proxies.contains(&hop)))
        .unwrap_or(first)
}

fn reply(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, hyper::header::HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_proxies_say_where_a_request_is_from() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let from = |peer: &str, forwarded: &str, proxies: &[IpAddr]| {
            let mut headers = HeaderMap::new();
            if !forwarded.is_empty() {
                headers.insert("x-forwarded-for", forwarded.parse().unwrap());
            }
            source(ip(peer), &headers, proxies)
        };
        let nginx = [ip("127.0.0.1")];
        assert_eq!(from("9.9.9.9", "", &[]), Some(ip("9.9.9.9")));
        assert_eq!(from("9.9.9.9", "127.0.0.1", &nginx), Some(ip("9.9.9.9")));
        assert_eq!(from("127.0.0.1", "127.0.0.1, 9.9.9.9", &nginx), Some(ip("9.9.9.9")));
        assert_eq!(from("::ffff:127.0.0.1", "9.9.9.9", &nginx), Some(ip("9.9.9.9")));
        assert_eq!(from("127.0.0.1", "9.9.9.9, junk", &nginx), None);
        assert_eq!(from("127.0.0.1", "127.0.0.1", &nginx), Some(ip("127.0.0.1")));
        assert_eq!(from("127.0.0.1", "", &nginx), None, "a proxy that does not say");
        assert_eq!(from("127.0.0.1", "9.9.9.9", &[]), None, "a proxy nobody told us of");
    }
}
