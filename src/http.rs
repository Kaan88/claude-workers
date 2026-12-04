//! The HTTP plumbing on hyper: a response body that is either whole or fed from a channel, the
//! one log line per request (written when the response body is done), and the accept loop.
//!
//! hyper (with hyper-util's tokio glue) is used directly rather than axum: the gateway has three
//! routes and needs no extractors or middleware, so axum would add tower, matchit and their
//! dependencies for nothing. hyper is the HTTP implementation either way.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{HeaderValue, CACHE_CONTROL, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::log;

/// Open connections at most on the client-facing listener.
pub const MAX_CONNECTIONS: usize = 64;

/// The open connections of a listener: in all, and from each address (an IPv6 /64 is one).
#[derive(Debug, Default)]
struct Open {
    all: usize,
    by_address: HashMap<IpAddr, usize>,
}

/// One open connection's place among a listener's; given back when dropped.
struct Place {
    open: Arc<Mutex<Open>>,
    address: IpAddr,
}

impl Place {
    /// A place for a connection from `peer`, if fewer than `all` are open and fewer than
    /// `each` from its address (an IPv6 /64, or with `exact` the whole address).
    fn take(open: &Arc<Mutex<Open>>, peer: IpAddr, (all, each): (usize, usize), exact: bool) -> Option<Place> {
        let address = if exact { crate::auth::canonical(peer) } else { crate::auth::bucket(peer) };
        let mut counts = open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = counts.by_address.get(&address).copied().unwrap_or(0);
        if counts.all >= all || mine >= each {
            return None;
        }
        counts.all += 1;
        counts.by_address.insert(address, mine + 1);
        Some(Place { open: open.clone(), address })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self.open.lock().unwrap_or_else(|e| e.into_inner());
        counts.all = counts.all.saturating_sub(1);
        match counts.by_address.get_mut(&self.address) {
            Some(mine) if *mine > 1 => *mine -= 1,
            _ => {
                counts.by_address.remove(&self.address);
            }
        }
    }
}

struct LogInfo {
    /// The key label the request was let in with.
    who: Option<String>,
    /// The request in numbers and flags (`tools=0 images=0 ...`), when it was read.
    facts: Option<String>,
    listener: &'static str,
    method: &'static str,
    route: &'static str,
    status: u16,
    start: Instant,
}

enum Kind {
    Full(Option<Bytes>),
    Stream(mpsc::Receiver<Bytes>),
}

/// A response body. Writes the request's log line when dropped.
pub struct Body {
    kind: Kind,
    sent: u64,
    log: Option<LogInfo>,
    _image: Option<Arc<crate::image_work::Lease>>,
}

impl Body {
    pub fn full(bytes: impl Into<Bytes>) -> Self {
        Body { kind: Kind::Full(Some(bytes.into())), sent: 0, log: None, _image: None }
    }

    pub fn empty() -> Self {
        Body { kind: Kind::Full(None), sent: 0, log: None, _image: None }
    }

    pub fn stream(rx: mpsc::Receiver<Bytes>) -> Self {
        Body { kind: Kind::Stream(rx), sent: 0, log: None, _image: None }
    }

    pub(crate) fn hold_image(&mut self, lease: Arc<crate::image_work::Lease>) {
        if let Kind::Full(bytes) = &mut self.kind {
            *bytes = bytes.take().map(|bytes| lease.clone().hold(bytes));
        }
        self._image = Some(lease);
    }
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let this = self.get_mut();
        let next = match &mut this.kind {
            Kind::Full(bytes) => Poll::Ready(bytes.take()),
            Kind::Stream(rx) => rx.poll_recv(cx),
        };
        match next {
            Poll::Ready(Some(bytes)) => {
                this.sent += bytes.len() as u64;
                Poll::Ready(Some(Ok(Frame::data(bytes))))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.kind, Kind::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match &self.kind {
            Kind::Full(Some(b)) => SizeHint::with_exact(b.len() as u64),
            Kind::Full(None) => SizeHint::with_exact(0),
            Kind::Stream(_) => SizeHint::default(),
        }
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        if let Some(l) = self.log.take() {
            let millis = l.start.elapsed().as_millis();
            log::request(&log::Request {
                listener: l.listener,
                method: l.method,
                route: l.route,
                status: l.status,
                millis,
                bytes: self.sent,
                who: l.who.as_deref(),
                facts: l.facts.as_deref(),
            });
        }
    }
}

/// A response with a fixed content type.
pub fn response(status: u16, content_type: Option<&'static str>, body: Body) -> Response<Body> {
    let mut r = Response::new(body);
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Some(ct) = content_type {
        r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ct));
    }
    r.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

pub fn json(status: u16, body: impl Into<Bytes>) -> Response<Body> {
    response(status, Some("application/json"), Body::full(body))
}

/// The request method as a fixed word, for the log.
pub fn method_name(method: &hyper::Method) -> &'static str {
    match *method {
        hyper::Method::GET => "GET",
        hyper::Method::POST => "POST",
        hyper::Method::PUT => "PUT",
        hyper::Method::DELETE => "DELETE",
        hyper::Method::HEAD => "HEAD",
        hyper::Method::OPTIONS => "OPTIONS",
        hyper::Method::PATCH => "PATCH",
        _ => "OTHER",
    }
}

/// Attaches the log line to a finished response.
pub fn logged(
    mut resp: Response<Body>,
    listener: &'static str,
    method: &'static str,
    route: &'static str,
    start: Instant,
    who: Option<String>,
    facts: Option<String>,
) -> Response<Body> {
    let status = resp.status().as_u16();
    resp.body_mut().log = Some(LogInfo { who, facts, listener, method, route, status, start });
    resp
}

/// How a listener treats its connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Serving {
    /// How long a connection has for a request's headers.
    pub header_timeout: Duration,
    /// Connections are counted per whole address, not per IPv6 /64 (for a listener on the LAN,
    /// where a /64 is shared by everyone).
    pub exact_address: bool,
}

impl Default for Serving {
    fn default() -> Self {
        Serving { header_timeout: Duration::from_secs(10), exact_address: false }
    }
}

/// Serves HTTP/1.1 on `listener` until `shutdown` turns true. `places`: how many connections
/// may be open at once, in all and from the address of the one that just came, asked at each
/// new connection (the tool endpoint's number follows the limits as they are changed); one over
/// either is closed at once.
pub async fn serve<F, Fut>(
    listener: TcpListener,
    shutdown: watch::Receiver<bool>,
    places: impl Fn(IpAddr) -> (usize, usize),
    handler: F,
) where
    F: Fn(SocketAddr, Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    serve_with(listener, shutdown, places, Serving::default(), handler).await
}

/// [`serve`] with the listener's own [`Serving`].
pub async fn serve_with<F, Fut>(
    listener: TcpListener,
    mut shutdown: watch::Receiver<bool>,
    places: impl Fn(IpAddr) -> (usize, usize),
    serving: Serving,
    handler: F,
) where
    F: Fn(SocketAddr, Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    let open = Arc::new(Mutex::new(Open::default()));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Some(place) = Place::take(&open, peer.ip(), places(peer.ip()), serving.exact_address) else {
                    drop(stream);
                    continue;
                };
                let handler = handler.clone();
                let service = service_fn(move |req| {
                    let handler = handler.clone();
                    async move { Ok::<_, Infallible>(handler(peer, req).await) }
                });
                let mut stop = shutdown.clone();
                tokio::spawn(async move {
                    let mut builder = http1::Builder::new();
                    builder.timer(TokioTimer::new()).header_read_timeout(serving.header_timeout);
                    let conn = builder.serve_connection(TokioIo::new(stream), service);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = stop.changed() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
                        }
                    }
                    drop(place);
                });
            }
            _ = shutdown.changed() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_cannot_take_every_place_of_a_listener() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let open = Arc::new(Mutex::new(Open::default()));
        let limits = (6, 3);
        // One address gets its share and no more, however many places are free.
        let mut held: Vec<Place> =
            (0..3).map(|_| Place::take(&open, ip("192.168.1.20"), limits, false).expect("room")).collect();
        assert!(Place::take(&open, ip("192.168.1.20"), limits, false).is_none());
        assert!(Place::take(&open, ip("::ffff:192.168.1.20"), limits, false).is_none(), "the same address inside IPv6");
        // Others still get in, an IPv6 /64 counting as one address, until all places are taken.
        held.extend((0..2).map(|_| Place::take(&open, ip("2001:db8:1:2::1"), limits, false).expect("room")));
        held.push(Place::take(&open, ip("2001:db8:1:2:ffff::9"), limits, false).expect("room"));
        assert!(Place::take(&open, ip("2001:db8:1:2::7"), limits, false).is_none(), "its /64 has its share");
        assert!(Place::take(&open, ip("10.0.0.1"), limits, false).is_none(), "and all six are taken");
        // An address that may have every place (this machine, a proxy) is held only by the total.
        assert!(Place::take(&open, ip("127.0.0.1"), (6, 6), false).is_none());
        held.truncate(3);
        assert!(Place::take(&open, ip("127.0.0.1"), (6, 6), false).is_some());
        // Places come back with their connections, and nothing is remembered of an address.
        held.clear();
        // Counted per whole address, the addresses of one /64 are apart.
        let exact: Vec<Place> = (0..3)
            .map(|n| Place::take(&open, ip(&format!("2001:db8:1:2::{n}")), (6, 1), true).expect("room"))
            .collect();
        assert!(Place::take(&open, ip("2001:db8:1:2::1"), (6, 1), true).is_none());
        assert!(Place::take(&open, ip("2001:db8:1:2::1"), (6, 1), false).is_none(), "its /64 holds three");
        drop(exact);
        let counts = open.lock().unwrap();
        assert!(counts.all == 0 && counts.by_address.is_empty(), "{counts:?}");
    }
}
