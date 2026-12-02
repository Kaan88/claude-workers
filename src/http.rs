//! The HTTP plumbing on hyper: a response body that is either whole or fed from a channel, the
//! one log line per request (written when the response body is done), and the accept loop.
//!
//! hyper (with hyper-util's tokio glue) is used directly rather than axum: the bridge has three
//! routes and needs no extractors or middleware, so axum would add tower, matchit and their
//! dependencies for nothing. hyper is the HTTP implementation either way.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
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

/// Open connections at most on the app-facing listener.
pub const MAX_CONNECTIONS: usize = 64;

/// One open connection's place among a listener's; given back when dropped.
struct Place(Arc<AtomicUsize>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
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
}

impl Body {
    pub fn full(bytes: impl Into<Bytes>) -> Self {
        Body { kind: Kind::Full(Some(bytes.into())), sent: 0, log: None }
    }

    pub fn empty() -> Self {
        Body { kind: Kind::Full(None), sent: 0, log: None }
    }

    pub fn stream(rx: mpsc::Receiver<Bytes>) -> Self {
        Body { kind: Kind::Stream(rx), sent: 0, log: None }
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

/// Serves HTTP/1.1 on `listener` until `shutdown` turns true. `places`: how many connections
/// may be open at once, asked at each new connection (the tool endpoint's number follows the
/// limits as they are changed); one over that is closed at once.
pub async fn serve<F, Fut>(
    listener: TcpListener,
    mut shutdown: watch::Receiver<bool>,
    places: impl Fn() -> usize,
    handler: F,
) where
    F: Fn(SocketAddr, Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    let open = Arc::new(AtomicUsize::new(0));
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
                // Only this loop adds to the count, so the look and the taking are one step.
                if open.load(Ordering::SeqCst) >= places() {
                    drop(stream);
                    continue;
                }
                open.fetch_add(1, Ordering::SeqCst);
                let place = Place(open.clone());
                let handler = handler.clone();
                let service = service_fn(move |req| {
                    let handler = handler.clone();
                    async move { Ok::<_, Infallible>(handler(peer, req).await) }
                });
                let mut stop = shutdown.clone();
                tokio::spawn(async move {
                    let mut builder = http1::Builder::new();
                    builder.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(10));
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
