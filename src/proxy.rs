//! An embedded HTTP/HTTPS proxy, replacing Traefik (ADR-0019).
//!
//! `console.<suffix>` is served in-process from the console/API `Router`, with
//! no network hop. Every other known Hostname is reverse-proxied to a Web
//! Target resolved by a [`Publisher`]. An unknown Hostname is a `404` that
//! never falls through to the admin API or another Application; a known
//! Application with no reachable target right now is a `503`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::Context as _;
use axum::Router;
use axum::body::{Body as AxumBody, Bytes};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use crate::routes::{RouteError, is_challenge_path, matches_path};
use crate::store::{RedirectRule, RouteRule};

mod header_io;
use header_io::HeaderIo;
mod identity;
pub use identity::ProxyCidr;
mod upstream;
pub use upstream::{
    Fingerprint, Scheme, Upstream, fingerprint_of, format_fingerprint, parse_fingerprint,
    presented_certificate, probe,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;
// `UnsyncBoxBody`, not `BoxBody`: axum's own response body isn't `Sync`
// (streaming bodies generally aren't), and every branch here has to box into
// the same type.
type ProxyBody = http_body_util::combinators::UnsyncBoxBody<Bytes, BoxError>;

fn empty_body() -> ProxyBody {
    Empty::<Bytes>::new().map_err(BoxError::from).boxed_unsync()
}

fn text_body(text: impl Into<Bytes>) -> ProxyBody {
    Full::new(text.into())
        .map_err(BoxError::from)
        .boxed_unsync()
}

/// How long client connections may stay open. Without these, an idle
/// keep-alive connection or a peer that went away held its file descriptor
/// forever, and a CDN in front of the Host filled the open file limit.
#[derive(Clone, Copy, Debug)]
struct ConnectionLimits {
    /// A connection with no request in flight for this long is shut down
    /// gracefully. Above Cloudflare's 900 s origin reuse limit, so Cloudflare
    /// always closes its pooled connection first and never sends a request
    /// into one we are closing.
    idle: Duration,
    header_read: Duration,
    tls_handshake: Duration,
    h2_keep_alive_interval: Duration,
    h2_keep_alive_timeout: Duration,
    /// Pause after a failed accept, so a full descriptor table does not turn
    /// the accept loop into a busy loop that floods the log.
    accept_backoff: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(960),
            header_read: Duration::from_secs(15),
            tls_handshake: Duration::from_secs(10),
            h2_keep_alive_interval: Duration::from_secs(30),
            h2_keep_alive_timeout: Duration::from_secs(20),
            accept_backoff: Duration::from_millis(100),
        }
    }
}

/// Counts the requests in flight on one connection, from arrival until the
/// response body is done, and when the connection last went quiet.
struct Activity {
    state: Mutex<ConnectionState>,
    changed: Notify,
}

#[derive(Clone, Copy)]
enum ConnectionState {
    Idle(Instant),
    ReadingHeaders(Instant),
    Active(usize),
}

impl Activity {
    fn new(http1: bool) -> Arc<Self> {
        let state = if http1 {
            ConnectionState::ReadingHeaders(Instant::now())
        } else {
            ConnectionState::Idle(Instant::now())
        };
        Arc::new(Self {
            state: Mutex::new(state),
            changed: Notify::new(),
        })
    }

    fn received_bytes(&self) {
        let mut state = self.state.lock().unwrap();
        if matches!(*state, ConnectionState::Idle(_)) {
            *state = ConnectionState::ReadingHeaders(Instant::now());
            self.changed.notify_one();
        }
    }

    fn begin(self: &Arc<Self>) -> ActivityGuard {
        let mut state = self.state.lock().unwrap();
        *state = match *state {
            ConnectionState::Active(count) => ConnectionState::Active(count + 1),
            _ => ConnectionState::Active(1),
        };
        ActivityGuard(self.clone())
    }

    async fn timeout(&self, limits: ConnectionLimits) -> ConnectionState {
        loop {
            let state = *self.state.lock().unwrap();
            let deadline = match state {
                ConnectionState::ReadingHeaders(since) => since + limits.header_read,
                ConnectionState::Idle(since) => since + limits.idle,
                ConnectionState::Active(_) => {
                    self.changed.notified().await;
                    continue;
                }
            };
            if Instant::now() >= deadline {
                return state;
            }
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {}
                () = self.changed.notified() => {}
            }
        }
    }
}

struct ActivityGuard(Arc<Activity>);

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        if let ConnectionState::Active(count) = &mut *state {
            *count -= 1;
            if *count == 0 {
                *state = ConnectionState::Idle(Instant::now());
                self.0.changed.notify_one();
            }
        }
    }
}

/// A response body that keeps its request counted as in flight until hyper
/// has sent it and dropped it, so a long download or an event stream is not
/// mistaken for an idle connection.
struct TrackedBody {
    inner: ProxyBody,
    _guard: ActivityGuard,
}

impl hyper::body::Body for TrackedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

fn tracked(response: Response<ProxyBody>, guard: ActivityGuard) -> Response<ProxyBody> {
    response.map(|inner| {
        TrackedBody {
            inner,
            _guard: guard,
        }
        .boxed_unsync()
    })
}

/// TCP keepalive finds peers that vanished without closing, including on
/// upgraded connections the idle deadline no longer covers.
fn set_keepalive(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(15));
    if let Err(error) = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        tracing::debug!("could not set TCP keepalive: {error}");
    }
}

/// Every Hostname an Application answers on, and where it currently resolves.
///
/// `publish`/`withdraw` are the whole contract execution needs to keep the
/// route table honest: an Application's identity, its Hostnames, and a
/// reachable Web Target — never a container name or a Compose service. A
/// `target` of `None` means the Application is known but has nothing to
/// answer with right now; the caller still gets a bounded `503`, not a `404`
/// that reads as "no such Application".
pub trait Publisher: Send + Sync + 'static {
    fn publish(&self, id: &str, hostnames: &[String], target: Option<SocketAddr>);
    fn withdraw(&self, id: &str);
}

/// The route table the proxy reads on every request. Kept in memory: a
/// Hostname or alias change is a write here, never a container recreation.
#[derive(Clone, Default)]
pub struct RouteTable {
    inner: Arc<RwLock<Tables>>,
}

#[derive(Default)]
struct Tables {
    rules: HashMap<(String, String), OwnedRoute>,
    /// What each owner answers in place of itself, in the order it said.
    redirects: HashMap<String, Vec<CompiledRedirect>>,
    /// The Operator's setting, for an Application that does not choose.
    rewrite_host_default: bool,
}

#[derive(Clone)]
struct OwnedRoute {
    owner: String,
    target: Option<Upstream>,
    strip_prefix: bool,
    rewrite_host: Option<bool>,
}

#[derive(Clone)]
struct CompiledRedirect {
    pattern: regex::Regex,
    replacement: String,
    permanent: bool,
}

/// Where a request is sent instead of the Application, and with which status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    pub location: String,
    pub permanent: bool,
}

/// What the rules are matched against: the URL as the client typed it,
/// without the port the proxy happens to listen on.
pub fn request_url(host: &str, path_and_query: &str) -> String {
    format!("https://{host}{path_and_query}")
}

/// Compiles a rule, or says what is wrong with it. The size limit keeps a
/// pathological pattern from costing the proxy memory on every request.
pub fn compile_redirect(rule: &RedirectRule) -> Result<regex::Regex, RouteError> {
    if rule.pattern.is_empty() || rule.pattern.len() > 512 {
        return Err(RouteError::Invalid(
            "redirect pattern must be 1 to 512 characters".into(),
        ));
    }
    if rule.replacement.is_empty()
        || rule.replacement.len() > 2048
        || rule
            .replacement
            .bytes()
            .any(|byte| !byte.is_ascii_graphic())
    {
        return Err(RouteError::Invalid(
            "redirect replacement must be a URL or path without spaces or control characters"
                .into(),
        ));
    }
    if !(rule.replacement.starts_with("https://")
        || rule.replacement.starts_with("http://")
        || rule.replacement.starts_with('/')
        || rule.replacement.starts_with('$'))
    {
        return Err(RouteError::Invalid(
            "redirect replacement must start with https://, http://, / or a group reference".into(),
        ));
    }
    regex::RegexBuilder::new(&rule.pattern)
        .size_limit(1 << 16)
        .build()
        .map_err(|error| RouteError::Invalid(format!("redirect pattern does not compile: {error}")))
}

/// The longest matching route, copied while holding the table's read lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteMatch {
    pub path_prefix: String,
    pub target: Option<Upstream>,
    pub strip_prefix: bool,
    /// The Application gets its target's address as `Host`, not the
    /// Hostname the client asked for.
    pub rewrite_host: bool,
}

impl RouteTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_published(&self, id: &str) -> bool {
        self.inner
            .read()
            .unwrap()
            .rules
            .values()
            .any(|route| route.owner == id)
    }

    /// Compatibility lookup for an Application's root route.
    pub fn target_for(&self, host: &str) -> Option<Option<SocketAddr>> {
        self.route_for(host, "/")
            .map(|route| route.target.map(|target| target.address))
    }

    pub fn route_for(&self, host: &str, path: &str) -> Option<RouteMatch> {
        let hostname = host.to_ascii_lowercase();
        let tables = self.inner.read().unwrap();
        tables
            .rules
            .iter()
            .filter(|((host, prefix), _)| host == &hostname && matches_path(prefix, path))
            .max_by_key(|((_, prefix), _)| prefix.len())
            .map(|((_, prefix), route)| RouteMatch {
                path_prefix: prefix.clone(),
                target: route.target,
                strip_prefix: route.strip_prefix,
                rewrite_host: route.rewrite_host.unwrap_or(tables.rewrite_host_default),
            })
    }

    /// The first redirect of the route's owner that matches the request URL,
    /// with its groups expanded into the location. `None` lets the request
    /// through to the Application.
    pub fn redirect_for(&self, host: &str, path_and_query: &str) -> Option<Redirect> {
        let hostname = host.to_ascii_lowercase();
        let path = path_and_query.split('?').next().unwrap_or(path_and_query);
        let tables = self.inner.read().unwrap();
        let owner = tables
            .rules
            .iter()
            .filter(|((host, prefix), _)| host == &hostname && matches_path(prefix, path))
            .max_by_key(|((_, prefix), _)| prefix.len())
            .map(|(_, route)| route.owner.as_str())?;
        let url = request_url(&hostname, path_and_query);
        tables.redirects.get(owner)?.iter().find_map(|redirect| {
            let captures = redirect.pattern.captures(&url)?;
            let mut location = String::new();
            captures.expand(&redirect.replacement, &mut location);
            Some(Redirect {
                location,
                permanent: redirect.permanent,
            })
        })
    }

    /// Whether an Application that does not choose gets its target's
    /// address as `Host`. Applies to the next request.
    pub fn set_rewrite_host_default(&self, on: bool) {
        self.inner.write().unwrap().rewrite_host_default = on;
    }

    /// Replaces one owner's routes in one write. A conflict leaves all prior
    /// routes intact, including this owner's current routes.
    pub fn publish_rules(
        &self,
        id: &str,
        hostnames: &[String],
        target: Option<SocketAddr>,
        rules: &[RouteRule],
        rewrite_host: Option<bool>,
    ) -> Result<(), RouteError> {
        self.publish_rules_with_redirects(
            id,
            hostnames,
            target.map(Upstream::http),
            rules,
            rewrite_host,
            &[],
        )
    }

    /// `publish_rules`, with what the owner answers in place of itself.
    pub fn publish_rules_with_redirects(
        &self,
        id: &str,
        hostnames: &[String],
        target: Option<Upstream>,
        rules: &[RouteRule],
        rewrite_host: Option<bool>,
        redirects: &[RedirectRule],
    ) -> Result<(), RouteError> {
        if let Some(target) = &target
            && (target.address.port() == 0
                || !(target.address.ip().is_loopback()
                    || crate::external::is_private_lan(target.address.ip())))
        {
            return Err(RouteError::Invalid(
                "target must be a loopback or private LAN address with a nonzero port".into(),
            ));
        }
        let compiled = redirects
            .iter()
            .map(|rule| {
                Ok(CompiledRedirect {
                    pattern: compile_redirect(rule)?,
                    replacement: rule.replacement.clone(),
                    permanent: rule.permanent,
                })
            })
            .collect::<Result<Vec<_>, RouteError>>()?;
        let mut next = HashMap::new();
        for hostname in hostnames {
            next.insert(
                (hostname.to_ascii_lowercase(), "/".to_string()),
                OwnedRoute {
                    owner: id.to_string(),
                    target,
                    strip_prefix: false,
                    rewrite_host,
                },
            );
        }
        let mut explicit = std::collections::HashSet::new();
        for rule in rules {
            crate::routes::validate_rule(rule)?;
            let key = (rule.hostname.clone(), rule.path_prefix.clone());
            if !explicit.insert(key.clone()) {
                return Err(RouteError::Conflict(format!(
                    "duplicate rule for '{}' at '{}'",
                    key.0, key.1
                )));
            }
            next.insert(
                key,
                OwnedRoute {
                    owner: id.to_string(),
                    target: rule.target.map(Upstream::http).or(target),
                    strip_prefix: rule.strip_prefix,
                    rewrite_host,
                },
            );
        }
        let mut tables = self.inner.write().unwrap();
        for key in next.keys() {
            if let Some(existing) = tables.rules.get(key)
                && existing.owner != id
            {
                return Err(RouteError::Conflict(format!(
                    "'{}' at '{}' is already owned by Application '{}'",
                    key.0, key.1, existing.owner
                )));
            }
        }
        tables.rules.retain(|_, route| route.owner != id);
        tables.rules.extend(next);
        if compiled.is_empty() {
            tables.redirects.remove(id);
        } else {
            tables.redirects.insert(id.to_string(), compiled);
        }
        Ok(())
    }
}

impl Publisher for RouteTable {
    fn publish(&self, id: &str, hostnames: &[String], target: Option<SocketAddr>) {
        if let Err(error) = self.publish_rules(id, hostnames, target, &[], None) {
            tracing::error!(application_id = %id, %error, "could not publish Application routes");
        }
    }

    fn withdraw(&self, id: &str) {
        let mut tables = self.inner.write().unwrap();
        tables.rules.retain(|_, route| route.owner != id);
        tables.redirects.remove(id);
    }
}

pub struct ProxyConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub bind_ip: IpAddr,
    pub https_port: u16,
    pub http_port: u16,
    /// `console.<suffix>`, dispatched to `admin_router` with no proxy hop.
    /// `None` disables `console.<suffix>`, its legacy `admin.` alias, and the
    /// HTTP `/setup` listener (used by `--no-console` and `--tailnet-console`).
    pub console_hostname: Option<String>,
}

struct Context {
    console_hostname: Option<String>,
    legacy_console_hostname: Option<String>,
    tailnet: Option<(String, Arc<dyn crate::tailnet::NodeLookup>)>,
    trusted_proxies: Vec<ProxyCidr>,
    admin_router: Router,
    challenge_router: Router,
    table: RouteTable,
    clients: upstream::Clients,
    metrics: crate::metrics::Metrics,
}

/// Both listeners, bound but not yet serving. Bind before serving so a port
/// conflict on either one fails startup instead of half-starting — the same
/// split `dns::bind`/`dns::start` uses.
pub struct Bound {
    pub https_addr: SocketAddr,
    pub http_addr: SocketAddr,
    https_listener: TcpListener,
    http_listener: TcpListener,
    acceptor: TlsAcceptor,
    ctx: Arc<Context>,
    http_setup_router: Option<Router>,
    limits: ConnectionLimits,
}

pub async fn bind(
    config: ProxyConfig,
    admin_router: Router,
    table: RouteTable,
    metrics: crate::metrics::Metrics,
) -> anyhow::Result<Bound> {
    let tls_config = load_tls_config(&config.cert_path, &config.key_path)?;
    let acceptor = TlsAcceptor::from(Arc::new(tls_config));

    let https_listener = TcpListener::bind(SocketAddr::new(config.bind_ip, config.https_port))
        .await
        .context("bind HTTPS proxy listener")?;
    let http_listener = TcpListener::bind(SocketAddr::new(config.bind_ip, config.http_port))
        .await
        .context("bind HTTP listener")?;

    let http_setup_router = config.console_hostname.as_ref().map(|host| {
        crate::console::http_setup_router(host.clone(), config.cert_path.with_file_name("ca.pem"))
    });

    Ok(Bound {
        https_addr: https_listener.local_addr()?,
        http_addr: http_listener.local_addr()?,
        https_listener,
        http_listener,
        acceptor,
        http_setup_router,
        limits: ConnectionLimits::default(),
        ctx: Arc::new(Context {
            legacy_console_hostname: config
                .console_hostname
                .as_deref()
                .and_then(crate::routes::legacy_console_hostname),
            console_hostname: config.console_hostname,
            tailnet: None,
            trusted_proxies: vec![],
            admin_router,
            challenge_router: Router::new(),
            table,
            clients: upstream::Clients::new(),
            metrics,
        }),
    })
}

impl Bound {
    /// Replaces the initial LAN certificate with an SNI resolver. The resolver
    /// may replace individual keys while these listeners remain running.
    pub fn with_certificate_resolver(
        mut self,
        resolver: Arc<dyn rustls::server::ResolvesServerCert>,
    ) -> Self {
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        self.acceptor = TlsAcceptor::from(Arc::new(config));
        self
    }

    /// W2 installs only its HTTP-01 routes here. Both listeners dispatch the
    /// reserved challenge subtree to this router before any redirect, console
    /// route or Application rule. Until then, the empty router answers 404.
    pub fn with_challenge_router(mut self, router: Router) -> Self {
        Arc::get_mut(&mut self.ctx)
            .expect("listeners have not started")
            .challenge_router = router;
        self
    }

    pub fn with_tailnet(
        mut self,
        name: String,
        nodes: Arc<dyn crate::tailnet::NodeLookup>,
    ) -> Self {
        Arc::get_mut(&mut self.ctx)
            .expect("listeners have not started")
            .tailnet = Some((name.to_ascii_lowercase(), nodes));
        self
    }

    pub fn with_trusted_proxies(mut self, ranges: Vec<ProxyCidr>) -> Self {
        Arc::get_mut(&mut self.ctx)
            .expect("listeners have not started")
            .trusted_proxies = ranges;
        self
    }

    #[cfg(test)]
    fn with_connection_limits(mut self, limits: ConnectionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Serves both listeners forever.
    pub async fn run(self) -> anyhow::Result<()> {
        tracing::info!(https = %self.https_addr, http = %self.http_addr, "proxy listening");
        tokio::spawn(serve_http(
            self.http_listener,
            self.http_setup_router,
            self.ctx.challenge_router.clone(),
            self.limits,
        ));
        serve_https(self.https_listener, self.acceptor, self.ctx, self.limits).await
    }
}

/// Binds the HTTP and HTTPS listeners and runs both forever.
pub async fn serve(
    config: ProxyConfig,
    admin_router: Router,
    table: RouteTable,
    metrics: crate::metrics::Metrics,
) -> anyhow::Result<()> {
    bind(config, admin_router, table, metrics)
        .await?
        .run()
        .await
}

async fn serve_https(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    ctx: Arc<Context>,
    limits: ConnectionLimits,
) -> anyhow::Result<()> {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!("proxy accept failed: {error}");
                tokio::time::sleep(limits.accept_backoff).await;
                continue;
            }
        };
        set_keepalive(&stream);
        let acceptor = acceptor.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let tls_stream =
                match tokio::time::timeout(limits.tls_handshake, acceptor.accept(stream)).await {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => {
                        tracing::debug!(%peer, "TLS handshake failed: {error}");
                        return;
                    }
                    Err(_) => {
                        tracing::debug!(%peer, "TLS handshake timed out");
                        return;
                    }
                };
            let http1 = tls_stream.get_ref().1.alpn_protocol() != Some(b"h2");
            let (stream, activity) = HeaderIo::new(tls_stream, http1);
            let io = TokioIo::new(stream);
            let tracker = activity.clone();
            let service = hyper::service::service_fn(move |req| {
                let ctx = ctx.clone();
                let guard = tracker.begin();
                async move {
                    let response = handle(req, ctx, peer.ip()).await;
                    Ok::<_, Infallible>(tracked(response, guard))
                }
            });
            // HTTP/2 or HTTP/1.1, whichever the client negotiated over ALPN.
            // Upgrades stay available on the HTTP/1.1 side, which is where a
            // browser opens a WebSocket anyway.
            let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.idle);
            builder
                .http2()
                .timer(TokioTimer::new())
                .keep_alive_interval(limits.h2_keep_alive_interval)
                .keep_alive_timeout(limits.h2_keep_alive_timeout);
            let conn = builder.serve_connection_with_upgrades(io, service);
            tokio::pin!(conn);
            // Shutting down gracefully lets a response in flight finish, and
            // an upgraded connection has already left `conn` by then.
            let result = tokio::select! {
                result = conn.as_mut() => result,
                state = activity.timeout(limits) => {
                    if matches!(state, ConnectionState::ReadingHeaders(_)) {
                        return;
                    }
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            if let Err(error) = result {
                tracing::debug!(%peer, "proxy connection error: {error}");
            }
        });
    }
}

async fn serve_http(
    listener: TcpListener,
    setup_router: Option<Router>,
    challenge_router: Router,
    limits: ConnectionLimits,
) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!("HTTP listener accept failed: {error}");
                tokio::time::sleep(limits.accept_backoff).await;
                continue;
            }
        };
        set_keepalive(&stream);
        let setup_router = setup_router.clone();
        let challenge_router = challenge_router.clone();
        tokio::spawn(async move {
            let (stream, activity) = HeaderIo::new(stream, true);
            let io = TokioIo::new(stream);
            let tracker = activity.clone();
            let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                let setup_router = setup_router.clone();
                let challenge_router = challenge_router.clone();
                let guard = tracker.begin();
                async move {
                    let started = std::time::Instant::now();
                    let trace = crate::logging::TraceContext::from_headers(req.headers());
                    let request_id = uuid::Uuid::new_v4().to_string();
                    let method = req.method().clone();
                    let path = req.uri().path().to_owned();
                    let is_setup = path == "/setup"
                        || path.starts_with("/setup/")
                        || path.starts_with("/console/assets/")
                        || path
                            .strip_prefix("/console/")
                            .is_some_and(|icon| crate::console::SETUP_ICONS.contains(&icon));
                    let response = if is_challenge_path(&path) {
                        serve_router(&challenge_router, req).await
                    } else if is_setup
                        && requested_by_ip(&req)
                        && let Some(setup_router) = setup_router.as_ref()
                    {
                        if identity::setup_peer(peer.ip()) {
                            serve_router(setup_router, req).await
                        } else {
                            not_found()
                        }
                    } else {
                        redirect_to_https(&req)
                    };
                    let response = crate::logging::finish_response(
                        response,
                        started,
                        &trace,
                        &request_id,
                        &method,
                        path,
                        |body| body.boxed_unsync(),
                    );
                    Ok::<_, Infallible>(tracked(response, guard))
                }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.idle)
                .serve_connection(io, service);
            tokio::pin!(conn);
            let result = tokio::select! {
                result = conn.as_mut() => result,
                state = activity.timeout(limits) => {
                    if matches!(state, ConnectionState::ReadingHeaders(_)) {
                        return;
                    }
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            if let Err(error) = result {
                tracing::debug!(%peer, "HTTP connection error: {error}");
            }
        });
    }
}

fn requested_by_ip(req: &Request<Incoming>) -> bool {
    req.headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| host.parse::<hyper::http::uri::Authority>().ok())
        .is_some_and(|authority| {
            authority
                .host()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok()
        })
}

fn redirect_to(redirect: &Redirect) -> Response<ProxyBody> {
    let Ok(location) = HeaderValue::from_str(&redirect.location) else {
        return bad_gateway("upstream did not answer");
    };
    Response::builder()
        .status(if redirect.permanent {
            StatusCode::MOVED_PERMANENTLY
        } else {
            StatusCode::FOUND
        })
        .header(header::LOCATION, location)
        .body(empty_body())
        .unwrap()
}

fn redirect_to_https(req: &Request<Incoming>) -> Response<ProxyBody> {
    let Some(host) = host_of(req) else {
        return bad_request("missing Host header");
    };
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let location = format!("https://{host}{path}");
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location)
        .body(empty_body())
        .unwrap()
}

/// The Hostname a client asked for: `Host` header first (what browsers and
/// almost everything else sends on HTTP/1.1), the request's own authority as
/// a fallback. A port suffix, if present, is not part of the Hostname.
fn host_of(req: &Request<Incoming>) -> Option<String> {
    let raw = req
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| req.uri().host());
    raw.map(|host| host.split(':').next().unwrap_or(host).to_ascii_lowercase())
}

async fn handle(req: Request<Incoming>, ctx: Arc<Context>, peer_ip: IpAddr) -> Response<ProxyBody> {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let trace = crate::logging::TraceContext::from_headers(req.headers());
    let request_id = uuid::Uuid::new_v4().to_string();

    let Some(host) = host_of(&req) else {
        return crate::logging::finish_response(
            bad_request("missing Host header"),
            started,
            &trace,
            &request_id,
            &method,
            path,
            |body| body.boxed_unsync(),
        );
    };

    if is_challenge_path(&path) {
        let response = serve_router(&ctx.challenge_router, req).await;
        return crate::logging::finish_response(
            response,
            started,
            &trace,
            &request_id,
            &method,
            path,
            |body| body.boxed_unsync(),
        );
    }

    // The admin router applies `logging::http_request_middleware` itself so
    // console and tailnet traffic is logged once with the same correlation
    // headers as direct loopback API requests.
    if let Some((name, nodes)) = &ctx.tailnet
        && host == *name
    {
        let canonical_peer = peer_ip.to_canonical();
        if nodes.node_of(canonical_peer).await.is_none() {
            return crate::logging::finish_response(
                not_found(),
                started,
                &trace,
                &request_id,
                &method,
                path,
                |body| body.boxed_unsync(),
            );
        }
        let mut req = req;
        req.extensions_mut().insert(crate::tailnet::Arrival {
            name: name.clone(),
            peer: canonical_peer,
            nodes: nodes.clone(),
        });
        return serve_router(&ctx.admin_router, req).await;
    }

    if ctx.console_hostname.as_deref() == Some(host.as_str())
        || ctx.legacy_console_hostname.as_deref() == Some(host.as_str())
    {
        return serve_router(&ctx.admin_router, req).await;
    }

    // An Application's redirects answer before it does, whether or not it
    // can answer right now: sending a Consumer elsewhere needs no target.
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let response = if let Some(redirect) = ctx.table.redirect_for(&host, path_and_query) {
        ctx.metrics.count_proxy_request(&host, false);
        redirect_to(&redirect)
    } else {
        // Only Hostnames the Platform published are counted as Application
        // traffic: a scanner guessing names must not grow the map, and the
        // admin hop is the console, not an Application.
        match ctx.table.route_for(&host, &path) {
            None => not_found(),
            Some(RouteMatch { target: None, .. }) => {
                ctx.metrics.count_proxy_request(&host, true);
                service_unavailable()
            }
            Some(
                route @ RouteMatch {
                    target: Some(target),
                    ..
                },
            ) => {
                let response = proxy_to(&ctx, req, &host, &target, peer_ip, &route, &trace).await;
                // A `5xx` counts whichever side produced it: the Consumer asked
                // for an Application and did not get one.
                ctx.metrics
                    .count_proxy_request(&host, response.status().is_server_error());
                response
            }
        }
    };

    crate::logging::finish_response(
        response,
        started,
        &trace,
        &request_id,
        &method,
        path,
        |body| body.boxed_unsync(),
    )
}

async fn serve_router(router: &Router, req: Request<Incoming>) -> Response<ProxyBody> {
    let req = req.map(AxumBody::new);
    let response = router
        .clone()
        .oneshot(req)
        .await
        .unwrap_or_else(|never| match never {});
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, body.map_err(BoxError::from).boxed_unsync())
}

/// Header names hop-by-hop between us and one side of the connection, and
/// never meaningful to forward as-is (RFC 7230 §6.1). `Connection` and
/// `Upgrade` are kept when the request is itself an upgrade, since the
/// backend needs to see them to complete its half of the handshake.
const HOP_BY_HOP: &[&str] = &[
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
];

/// Headers a client could use to lie about who it is. They are dropped from
/// every forwarded request and replaced with what this connection actually
/// observed, so an Application never receives an identity it did not earn.
const FORWARDED_IDENTITY: &[&str] = &[
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-real-ip",
    "x-forwarded-prefix",
    "cf-connecting-ip",
    "true-client-ip",
];

async fn proxy_to(
    ctx: &Context,
    mut req: Request<Incoming>,
    host: &str,
    target: &Upstream,
    peer_ip: IpAddr,
    route: &RouteMatch,
    trace: &crate::logging::TraceContext,
) -> Response<ProxyBody> {
    let is_upgrade = req
        .headers()
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("upgrade"))
        .unwrap_or(false);

    let client_upgrade = is_upgrade.then(|| hyper::upgrade::on(&mut req));

    let (mut parts, body) = req.into_parts();
    for name in HOP_BY_HOP {
        parts.headers.remove(*name);
    }
    if !is_upgrade {
        parts.headers.remove(header::CONNECTION);
        parts.headers.remove(header::UPGRADE);
    }
    let client_ip = identity::client_ip(peer_ip, &ctx.trusted_proxies, &parts.headers);
    for name in FORWARDED_IDENTITY {
        parts.headers.remove(*name);
    }
    parts
        .headers
        .insert("x-forwarded-proto", HeaderValue::from_static("https"));
    if let Ok(value) = HeaderValue::from_str(host) {
        parts.headers.insert("x-forwarded-host", value);
    }
    let value = HeaderValue::from_str(&client_ip.to_string()).expect("IP address is ASCII");
    parts.headers.insert("x-real-ip", value.clone());
    parts.headers.insert("x-forwarded-for", value);
    crate::logging::set_traceparent_header(&mut parts.headers, trace);

    // An HTTP/2 request carries its Hostname as `:authority` and has no
    // `Host` header at all. Downgrading it to HTTP/1.1 without putting one
    // back would hand the Application the target's address as its Hostname,
    // and an Application that builds URLs from `Host` would answer with links
    // to a loopback port.
    if !parts.headers.contains_key(header::HOST)
        && let Some(authority) = parts.uri.authority()
        && let Ok(value) = HeaderValue::from_str(authority.as_str())
    {
        parts.headers.insert(header::HOST, value);
    }
    // An Application that answers only its own loopback name gets the
    // target's address instead. `X-Forwarded-Host` still names the Hostname.
    if route.rewrite_host
        && let Ok(value) = HeaderValue::from_str(&target.host_header())
    {
        parts.headers.insert(header::HOST, value);
    }

    let original_path = parts.uri.path();
    let path = if route.strip_prefix && route.path_prefix != "/" {
        let stripped = original_path
            .strip_prefix(&route.path_prefix)
            .unwrap_or(original_path);
        if stripped.is_empty() { "/" } else { stripped }
    } else {
        original_path
    };
    let path_and_query = match parts.uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    if route.strip_prefix
        && route.path_prefix != "/"
        && let Ok(prefix) = HeaderValue::from_str(&route.path_prefix)
    {
        parts.headers.insert("x-forwarded-prefix", prefix);
    }
    parts.uri = match target.uri(&path_and_query).parse::<Uri>() {
        Ok(uri) => uri,
        Err(_) => return bad_request("invalid request target"),
    };
    // Applications are reached over HTTP/1.1, as they were behind Traefik.
    parts.version = hyper::Version::HTTP_11;

    let outgoing = Request::from_parts(parts, body.map_err(BoxError::from).boxed_unsync());

    let mut backend_response = match ctx.clients.request(target, outgoing).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%target, "proxy request failed: {}", upstream::chain(&error));
            return bad_gateway(upstream::failure(&error));
        }
    };

    if backend_response.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(client_upgrade) = client_upgrade
    {
        let backend_upgrade = hyper::upgrade::on(&mut backend_response);
        tokio::spawn(async move {
            match (client_upgrade.await, backend_upgrade.await) {
                (Ok(client_io), Ok(backend_io)) => {
                    let mut client_io = TokioIo::new(client_io);
                    let mut backend_io = TokioIo::new(backend_io);
                    if let Err(error) =
                        tokio::io::copy_bidirectional(&mut client_io, &mut backend_io).await
                    {
                        tracing::debug!("upgraded connection closed: {error}");
                    }
                }
                _ => tracing::debug!("upgrade handshake did not complete on both sides"),
            }
        });
    }

    let (mut parts, body) = backend_response.into_parts();
    // What the Application said to us about this one connection is not for
    // the Consumer, and HTTP/2 forbids these headers outright. An upgrade is
    // the exception: its `Connection` and `Upgrade` are the handshake.
    if parts.status != StatusCode::SWITCHING_PROTOCOLS {
        for name in HOP_BY_HOP {
            parts.headers.remove(*name);
        }
        parts.headers.remove(header::CONNECTION);
        parts.headers.remove(header::UPGRADE);
        parts.headers.remove(header::TRANSFER_ENCODING);
    }
    Response::from_parts(parts, body.map_err(BoxError::from).boxed_unsync())
}

fn not_found() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(text_body("not found"))
        .unwrap()
}

fn service_unavailable() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .body(text_body("this Application has no reachable target"))
        .unwrap()
}

fn bad_gateway(message: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(text_body(message))
        .unwrap()
}

fn bad_request(message: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .body(text_body(message))
        .unwrap()
}

fn load_tls_config(cert_path: &Path, key_path: &Path) -> anyhow::Result<rustls::ServerConfig> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let certs = load_certs(cert_path)?;
    let key = load_key(key_path)?;
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("build TLS server config")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

fn load_certs(path: &Path) -> anyhow::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("parse certificates in {}", path.display()))
}

fn load_key(path: &Path) -> anyhow::Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .with_context(|| format!("parse private key in {}", path.display()))?
        .ok_or_else(|| anyhow::anyhow!("no private key found in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn unknown_hostname_resolves_to_nothing() {
        let table = RouteTable::new();
        assert_eq!(table.target_for("blog.home.lan"), None);
    }

    #[test]
    fn publish_makes_every_hostname_and_alias_resolve() {
        let table = RouteTable::new();
        let target = addr(8080);
        table.publish(
            "abc",
            &["blog.home.lan".into(), "writing.home.lan".into()],
            Some(target),
        );
        assert_eq!(table.target_for("blog.home.lan"), Some(Some(target)));
        assert_eq!(table.target_for("writing.home.lan"), Some(Some(target)));
        assert_eq!(table.target_for("BLOG.HOME.LAN"), Some(Some(target)));
    }

    #[test]
    fn a_target_of_none_is_a_known_but_unavailable_application() {
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], None);
        assert_eq!(table.target_for("blog.home.lan"), Some(None));
    }

    #[test]
    fn republishing_drops_a_removed_alias() {
        let table = RouteTable::new();
        let target = addr(8080);
        table.publish(
            "abc",
            &["blog.home.lan".into(), "old.home.lan".into()],
            Some(target),
        );
        table.publish("abc", &["blog.home.lan".into()], Some(target));
        assert_eq!(table.target_for("blog.home.lan"), Some(Some(target)));
        assert_eq!(table.target_for("old.home.lan"), None);
    }

    #[test]
    fn withdraw_removes_every_hostname_the_id_published() {
        let table = RouteTable::new();
        table.publish(
            "abc",
            &["blog.home.lan".into(), "writing.home.lan".into()],
            Some(addr(8080)),
        );
        table.withdraw("abc");
        assert_eq!(table.target_for("blog.home.lan"), None);
        assert_eq!(table.target_for("writing.home.lan"), None);
        // Withdrawing what is already gone is not an error.
        table.withdraw("abc");
    }

    #[test]
    fn two_applications_never_see_each_others_hostname_removed() {
        let table = RouteTable::new();
        table.publish("a", &["a.home.lan".into()], Some(addr(1)));
        table.publish("b", &["b.home.lan".into()], Some(addr(2)));
        table.withdraw("a");
        assert_eq!(table.target_for("a.home.lan"), None);
        assert_eq!(table.target_for("b.home.lan"), Some(Some(addr(2))));
    }

    fn rule(prefix: &str, port: u16) -> RouteRule {
        RouteRule {
            hostname: "blog.example.invalid".into(),
            path_prefix: prefix.into(),
            target: Some(addr(port)),
            strip_prefix: true,
        }
    }

    #[test]
    fn an_application_choice_on_the_host_header_overrides_the_default() {
        let table = RouteTable::new();
        let publish = |id: &str, choice| {
            table
                .publish_rules(
                    id,
                    &[format!("{id}.example.invalid")],
                    Some(addr(1)),
                    &[],
                    choice,
                )
                .unwrap();
        };
        publish("follows", None);
        publish("on", Some(true));
        publish("off", Some(false));
        let rewrites = |id: &str| {
            table
                .route_for(&format!("{id}.example.invalid"), "/")
                .unwrap()
                .rewrite_host
        };
        assert_eq!(
            [rewrites("follows"), rewrites("on"), rewrites("off")],
            [false, true, false]
        );
        table.set_rewrite_host_default(true);
        assert_eq!(
            [rewrites("follows"), rewrites("on"), rewrites("off")],
            [true, true, false]
        );
    }

    #[test]
    fn longest_segment_match_wins_and_an_explicit_root_replaces_its_fallback() {
        let table = RouteTable::new();
        table
            .publish_rules(
                "a",
                &["blog.example.invalid".into()],
                Some(addr(1)),
                &[rule("/app", 2), rule("/app/api", 3), rule("/", 4)],
                None,
            )
            .unwrap();
        for (path, port) in [
            ("/", 4),
            ("/apple", 4),
            ("/app", 2),
            ("/app/", 2),
            ("/app/api/v1", 3),
            ("/app/apiculture", 2),
            ("/APP", 4),
        ] {
            assert_eq!(
                table
                    .route_for("BLOG.example.invalid", path)
                    .unwrap()
                    .target,
                Some(Upstream::http(addr(port))),
                "{path}"
            );
        }
    }

    #[test]
    fn a_rule_without_a_target_follows_its_owners_web_target() {
        let table = RouteTable::new();
        let follows = RouteRule {
            target: None,
            ..rule("/app", 2)
        };
        table
            .publish_rules(
                "a",
                &["blog.example.invalid".into()],
                Some(addr(1)),
                &[follows],
                None,
            )
            .unwrap();
        let route = table.route_for("blog.example.invalid", "/app/x").unwrap();
        assert_eq!(
            (route.path_prefix.as_str(), route.target),
            ("/app", Some(Upstream::http(addr(1))))
        );
    }

    #[test]
    fn shared_hostname_rules_update_and_withdraw_only_their_owner() {
        let table = RouteTable::new();
        table.publish("root", &["blog.example.invalid".into()], Some(addr(1)));
        table
            .publish_rules(
                "paths",
                &[],
                None,
                &[rule("/app", 2), rule("/api", 3)],
                None,
            )
            .unwrap();
        table
            .publish_rules("paths", &[], None, &[rule("/app", 4)], None)
            .unwrap();
        assert_eq!(
            table
                .route_for("blog.example.invalid", "/app")
                .unwrap()
                .target,
            Some(Upstream::http(addr(4)))
        );
        assert_eq!(
            table
                .route_for("blog.example.invalid", "/api")
                .unwrap()
                .target,
            Some(Upstream::http(addr(1)))
        );
        let conflict = table.publish_rules("paths", &[], None, &[rule("/", 5)], None);
        assert!(matches!(conflict, Err(RouteError::Conflict(_))));
        assert_eq!(
            table
                .route_for("blog.example.invalid", "/app")
                .unwrap()
                .target,
            Some(Upstream::http(addr(4)))
        );
        table.withdraw("root");
        assert_eq!(table.target_for("blog.example.invalid"), None);
        assert_eq!(
            table
                .route_for("blog.example.invalid", "/app")
                .unwrap()
                .target,
            Some(Upstream::http(addr(4)))
        );
        table.withdraw("paths");
        assert_eq!(table.route_for("blog.example.invalid", "/app"), None);
    }
}

/// End to end: a real TLS listener, a real plain-HTTP backend, and requests
/// sent over real sockets. Everything Traefik used to do that this module
/// must keep doing without it.
#[cfg(test)]
mod integration {
    use super::*;
    use http_body_util::Full;
    use hyper::client::conn::http1 as client_http1;
    use rustls::pki_types::ServerName;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// A self-signed cert for `localhost`, used as its own trust root: the
    /// point of these tests is the proxy, not the CA chain `tls.rs` already
    /// covers on its own.
    fn generate_test_cert(dir: &Path) -> rustls::pki_types::CertificateDer<'static> {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        std::fs::write(dir.join("cert.pem"), certified.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), certified.key_pair.serialize_pem()).unwrap();
        certified.cert.der().clone()
    }

    fn client_config(
        trusted: rustls::pki_types::CertificateDer<'static>,
    ) -> Arc<rustls::ClientConfig> {
        client_config_for(trusted, b"http/1.1")
    }

    fn client_config_for(
        trusted: rustls::pki_types::CertificateDer<'static>,
        protocol: &[u8],
    ) -> Arc<rustls::ClientConfig> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(trusted).unwrap();
        let mut config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![protocol.to_vec()];
        Arc::new(config)
    }

    /// One request/response over a fresh TLS connection, `Host` set from
    /// `host` regardless of what `addr` actually is — the same shape a real
    /// client presents when Consumer DNS and the proxy's bind address differ.
    async fn request(
        addr: SocketAddr,
        config: Arc<rustls::ClientConfig>,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (StatusCode, hyper::HeaderMap, Vec<u8>) {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(config);
        let tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn.with_upgrades());

        let method = if body.is_empty() { "GET" } else { "POST" };
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let req = builder.body(Full::new(Bytes::from(body))).unwrap();
        let response = sender.send_request(req).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, headers, body)
    }

    async fn spawn_backend() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, hyper::service::service_fn(backend_handle))
                        .with_upgrades()
                        .await;
                });
            }
        });
        addr
    }

    /// `/reflect` answers with the request headers it saw, one per line — so
    /// a test can check what the proxy forwarded and what it rewrote.
    /// `/echo` answers with the request body it received, unchanged. `/hang`
    /// upgrades and echoes whatever bytes arrive on the raw connection
    /// afterwards, standing in for a WebSocket backend.
    async fn backend_handle(mut req: Request<Incoming>) -> Result<Response<ProxyBody>, Infallible> {
        match req.uri().path() {
            "/reflect" => {
                let mut lines = String::new();
                lines.push_str(&format!("version={:?}\n", req.version()));
                for name in [
                    "host",
                    "x-custom",
                    "x-real-ip",
                    "cf-connecting-ip",
                    "true-client-ip",
                    "forwarded",
                    "x-forwarded-for",
                    "x-forwarded-proto",
                    "x-forwarded-host",
                    "connection",
                    "traceparent",
                ] {
                    if let Some(value) = req.headers().get(name) {
                        lines.push_str(&format!("{name}={}\n", value.to_str().unwrap_or("")));
                    }
                }
                Ok(Response::new(text_body(lines)))
            }
            "/echo" => {
                let bytes = req.into_body().collect().await.unwrap().to_bytes();
                Ok(Response::new(text_body(bytes)))
            }
            "/upgrade" => {
                let upgrade = hyper::upgrade::on(&mut req);
                tokio::spawn(async move {
                    if let Ok(upgraded) = upgrade.await {
                        let mut io = TokioIo::new(upgraded);
                        let mut buf = [0u8; 5];
                        if io.read_exact(&mut buf).await.is_ok() {
                            let _ = io.write_all(&buf).await;
                        }
                    }
                });
                Ok(Response::builder()
                    .status(StatusCode::SWITCHING_PROTOCOLS)
                    .header(header::CONNECTION, "upgrade")
                    .header(header::UPGRADE, "test-protocol")
                    .body(empty_body())
                    .unwrap())
            }
            _ => Ok(not_found()),
        }
    }

    static PORT_HINT: AtomicUsize = AtomicUsize::new(0);

    async fn spawn_proxy(
        admin_router: Router,
        table: RouteTable,
    ) -> (
        SocketAddr,
        SocketAddr,
        rustls::pki_types::CertificateDer<'static>,
        crate::metrics::Metrics,
    ) {
        spawn_proxy_with_challenges(admin_router, table, Router::new()).await
    }

    async fn spawn_proxy_with_challenges(
        admin_router: Router,
        table: RouteTable,
        challenge_router: Router,
    ) -> (
        SocketAddr,
        SocketAddr,
        rustls::pki_types::CertificateDer<'static>,
        crate::metrics::Metrics,
    ) {
        spawn_proxy_with_limits(
            admin_router,
            table,
            challenge_router,
            ConnectionLimits::default(),
        )
        .await
    }

    async fn spawn_proxy_with_limits(
        admin_router: Router,
        table: RouteTable,
        challenge_router: Router,
        limits: ConnectionLimits,
    ) -> (
        SocketAddr,
        SocketAddr,
        rustls::pki_types::CertificateDer<'static>,
        crate::metrics::Metrics,
    ) {
        spawn_proxy_configured(admin_router, table, challenge_router, limits, vec![]).await
    }

    async fn spawn_proxy_configured(
        admin_router: Router,
        table: RouteTable,
        challenge_router: Router,
        limits: ConnectionLimits,
        trusted: Vec<ProxyCidr>,
    ) -> (
        SocketAddr,
        SocketAddr,
        rustls::pki_types::CertificateDer<'static>,
        crate::metrics::Metrics,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "self-host-proxy-test-{}-{}",
            std::process::id(),
            PORT_HINT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_der = generate_test_cert(&dir);
        std::fs::copy(dir.join("cert.pem"), dir.join("ca.pem")).unwrap();

        let metrics = crate::metrics::Metrics::new();
        let bound = bind(
            ProxyConfig {
                cert_path: dir.join("cert.pem"),
                key_path: dir.join("key.pem"),
                bind_ip: "127.0.0.1".parse().unwrap(),
                https_port: 0,
                http_port: 0,
                console_hostname: Some("console.home.lan".into()),
            },
            admin_router,
            table,
            metrics.clone(),
        )
        .await
        .unwrap();
        let bound = bound
            .with_challenge_router(challenge_router)
            .with_trusted_proxies(trusted)
            .with_connection_limits(limits);
        let (https_addr, http_addr) = (bound.https_addr, bound.http_addr);
        tokio::spawn(bound.run());
        (https_addr, http_addr, cert_der, metrics)
    }

    #[tokio::test]
    async fn an_unknown_hostname_is_not_found() {
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), RouteTable::new()).await;
        let (status, _, _) = request(
            https_addr,
            client_config(cert),
            "nope.home.lan",
            "/",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_is_served_in_process_with_no_backend_at_all() {
        let admin = Router::new().route("/", axum::routing::get(|| async { "admin console" }));
        let (https_addr, _, cert, _) = spawn_proxy(admin, RouteTable::new()).await;
        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "console.home.lan",
            "/",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"admin console");
    }

    #[tokio::test]
    async fn a_known_application_with_no_target_is_unavailable() {
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], None);
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;
        let (status, _, _) = request(
            https_addr,
            client_config(cert),
            "blog.home.lan",
            "/",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Only Hostnames the Platform published count, and a `5xx` — ours or
    /// the Application's — is an error against that Hostname (ADR-0020).
    #[tokio::test]
    async fn proxied_traffic_is_counted_per_hostname() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], Some(backend));
        table.publish("down", &["down.home.lan".into()], None);
        let (https_addr, _, cert, metrics) = spawn_proxy(Router::new(), table).await;

        for _ in 0..2 {
            let (status, _, _) = request(
                https_addr,
                client_config(cert.clone()),
                "blog.home.lan",
                "/reflect",
                &[],
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, _, _) = request(
            https_addr,
            client_config(cert.clone()),
            "down.home.lan",
            "/",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let (status, _, _) = request(
            https_addr,
            client_config(cert),
            "nobody.home.lan",
            "/",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let snapshot = metrics.snapshot();
        assert_eq!(
            snapshot.proxy.len(),
            2,
            "the unknown Hostname is not counted"
        );
        let blog = snapshot
            .proxy
            .iter()
            .find(|h| h.hostname == "blog.home.lan")
            .unwrap();
        assert_eq!((blog.requests, blog.errors), (2, 0));
        let down = snapshot
            .proxy
            .iter()
            .find(|h| h.hostname == "down.home.lan")
            .unwrap();
        assert_eq!((down.requests, down.errors), (1, 1));
    }

    #[tokio::test]
    async fn a_known_application_proxies_and_headers_carry_a_trustworthy_identity() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], Some(backend));
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;

        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "blog.home.lan",
            "/reflect",
            &[
                ("x-custom", "kept"),
                // A client claiming to be someone else is not believed.
                ("x-forwarded-for", "1.2.3.4"),
                ("x-real-ip", "1.2.3.4"),
                ("cf-connecting-ip", "1.2.3.4"),
                ("true-client-ip", "1.2.3.4"),
                ("forwarded", "for=1.2.3.4"),
                ("x-forwarded-proto", "http"),
            ],
            vec![],
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("x-custom=kept"), "{body}");
        assert!(body.contains("x-forwarded-proto=https"), "{body}");
        assert!(!body.contains("1.2.3.4"), "{body}");
        assert!(body.contains("x-forwarded-for=127.0.0.1"), "{body}");
        assert!(body.contains("x-real-ip=127.0.0.1"), "{body}");
        assert!(body.contains("x-forwarded-host=blog.home.lan"), "{body}");
    }

    #[tokio::test]
    async fn a_trusted_proxy_supplies_only_one_valid_client_ip() {
        let table = RouteTable::new();
        table.publish(
            "abc",
            &["blog.home.lan".into()],
            Some(spawn_backend().await),
        );
        let (https, _, cert, _) = spawn_proxy_configured(
            Router::new(),
            table,
            Router::new(),
            ConnectionLimits::default(),
            vec!["127.0.0.1/32".parse().unwrap()],
        )
        .await;
        for (values, expected) in [
            (vec!["192.0.2.5"], "192.0.2.5"),
            (vec!["2001:db8::5"], "2001:db8::5"),
            (vec![], "127.0.0.1"),
            (vec!["invalid"], "127.0.0.1"),
            (vec!["192.0.2.5, 192.0.2.6"], "127.0.0.1"),
            (vec!["192.0.2.5", "192.0.2.6"], "127.0.0.1"),
        ] {
            let mut headers = vec![
                ("true-client-ip", "1.2.3.4"),
                ("x-real-ip", "1.2.3.4"),
                ("x-forwarded-for", "1.2.3.4"),
            ];
            headers.extend(values.into_iter().map(|value| ("cf-connecting-ip", value)));
            let (status, _, body) = request(
                https,
                client_config(cert.clone()),
                "blog.home.lan",
                "/reflect",
                &headers,
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let body = String::from_utf8(body).unwrap();
            assert!(body.contains(&format!("x-real-ip={expected}\n")), "{body}");
            assert!(
                body.contains(&format!("x-forwarded-for={expected}\n")),
                "{body}"
            );
            assert!(
                !body.contains("cf-connecting-ip") && !body.contains("1.2.3.4"),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn a_rewritten_host_names_the_target_and_keeps_the_hostname_forwarded() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table
            .publish_rules(
                "abc",
                &["blog.home.lan".into()],
                Some(backend),
                &[],
                Some(true),
            )
            .unwrap();
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;

        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "blog.home.lan",
            "/reflect",
            &[],
            vec![],
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains(&format!("host={backend}\n")), "{body}");
        assert!(body.contains("x-forwarded-host=blog.home.lan"), "{body}");
    }

    #[tokio::test]
    async fn a_client_that_asks_for_http2_gets_it_and_the_application_still_sees_http1() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], Some(backend));
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;

        let tcp = TcpStream::connect(https_addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(client_config_for(cert, b"h2"));
        let tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        assert_eq!(
            tls.get_ref().1.alpn_protocol(),
            Some(&b"h2"[..]),
            "the proxy did not negotiate HTTP/2"
        );

        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(conn);

        // HTTP/2 carries the Hostname as `:authority`, with no Host header.
        let req = Request::builder()
            .uri("https://blog.home.lan/reflect")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.version(), hyper::Version::HTTP_2);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        // The Application is reached over HTTP/1.1 and told which Hostname
        // the Consumer asked for, not the loopback address behind it.
        assert!(body.contains("version=HTTP/1.1"), "{body}");
        assert!(body.contains("host=blog.home.lan"), "{body}");
        assert!(body.contains("x-forwarded-host=blog.home.lan"), "{body}");
    }

    #[tokio::test]
    async fn a_large_body_round_trips_unchanged() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], Some(backend));
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;

        let payload = vec![7u8; 4 * 1024 * 1024];
        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "blog.home.lan",
            "/echo",
            &[],
            payload.clone(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, payload);
    }

    #[tokio::test]
    async fn setup_is_public_over_http_by_ip_without_exposing_the_console() {
        let admin = Router::new().route("/apps", axum::routing::get(|| async { "private" }));
        let (https_addr, http_addr, cert, _) = spawn_proxy(admin, RouteTable::new()).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        let base = format!("http://{http_addr}");
        let response = client.get(format!("{base}/setup")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::LOCATION).is_none());
        let page = response.text().await.unwrap();
        assert!(page.contains("<div id=\"root\"></div>"));

        // Every script and stylesheet needed for setup must also load over HTTP.
        for attribute in ["src=\"", "href=\""] {
            for path in page
                .split(attribute)
                .skip(1)
                .map(|part| part.split('"').next().unwrap())
            {
                if path.starts_with("/console/") {
                    let response = client.get(format!("{base}{path}")).send().await.unwrap();
                    assert_eq!(response.status(), StatusCode::OK, "{path}");
                }
            }
        }

        let response = client
            .get(format!("{base}/setup/info"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let info: serde_json::Value = response.json().await.unwrap();
        assert_eq!(info["console_hostname"], "console.home.lan");
        assert_eq!(info["dns_suffix"], "home.lan");
        assert_eq!(info.as_object().unwrap().len(), 3);
        let ca = client
            .get(format!("{base}/setup/ca.pem"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(
            info["fingerprint"],
            crate::tls::ca_sha256_fingerprint_from_pem(&ca).unwrap()
        );

        for path in ["/", "/console", "/apps"] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY, "{path}");
            assert!(
                !response.headers()[header::LOCATION]
                    .to_str()
                    .unwrap()
                    .contains("/setup")
            );
        }
        for path in [
            "/setup/private",
            "/setup/ca-key.pem",
            "/setup/../setup/key.pem",
        ] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        let response = client.post(format!("{base}/setup")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

        // Application hostnames retain their existing HTTP redirect behavior.
        let response = client
            .get(format!("{base}/setup"))
            .header(header::HOST, "blog.home.lan")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);

        let (status, _, _) = request(
            https_addr,
            client_config(cert),
            "console.home.lan",
            "/setup",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_plain_http_request_redirects_to_https() {
        let (_, http_addr, _, _) = spawn_proxy(Router::new(), RouteTable::new()).await;
        let tcp = TcpStream::connect(http_addr).await.unwrap();
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tcp)).await.unwrap();
        tokio::spawn(conn.with_upgrades());
        let req = Request::builder()
            .uri("/blog")
            .header(header::HOST, "blog.home.lan")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "https://blog.home.lan/blog"
        );
    }

    #[tokio::test]
    async fn an_upgraded_connection_carries_raw_bytes_both_ways() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], Some(backend));
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;

        let tcp = TcpStream::connect(https_addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(client_config(cert));
        let tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn.with_upgrades());

        let req = Request::builder()
            .uri("/upgrade")
            .header(header::HOST, "blog.home.lan")
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "test-protocol")
            .body(Full::new(Bytes::new()))
            .unwrap();
        // The client learns whether an upgrade actually happened from the
        // response, not the request it sent.
        let mut response = sender.send_request(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);

        let upgraded = hyper::upgrade::on(&mut response).await.unwrap();
        let mut io = TokioIo::new(upgraded);
        io.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    fn redirect(pattern: &str, replacement: &str, permanent: bool) -> RedirectRule {
        RedirectRule {
            pattern: pattern.into(),
            replacement: replacement.into(),
            permanent,
        }
    }

    #[tokio::test]
    async fn redirects_answer_on_the_owners_hostnames_before_the_application() {
        let app = spawn_fixture(Router::new().fallback(|| async { "app target" })).await;
        let table = RouteTable::new();
        let rules = [
            redirect(
                r"^https://docs\.example\.invalid/api/?(?:index\.html)?$",
                "https://blog.example.invalid/guide/api",
                true,
            ),
            redirect(
                r"^https://docs\.example\.invalid/api/([a-z-]+)\.html(\?.*)?$",
                "https://blog.example.invalid/guide/${1}${2}",
                true,
            ),
            redirect(r"^https://docs\.example\.invalid/old$", "/new", false),
        ];
        table
            .publish_rules_with_redirects(
                "blog",
                &["blog.example.invalid".into(), "docs.example.invalid".into()],
                Some(Upstream::http(app)),
                &[],
                None,
                &rules,
            )
            .unwrap();
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table.clone()).await;

        // The first matching rule wins, groups expand, and the query rides
        // along only when the pattern captured it.
        for (path, status, location) in [
            (
                "/api",
                StatusCode::MOVED_PERMANENTLY,
                "https://blog.example.invalid/guide/api",
            ),
            (
                "/api/index.html",
                StatusCode::MOVED_PERMANENTLY,
                "https://blog.example.invalid/guide/api",
            ),
            (
                "/api/getting-started.html?v=2",
                StatusCode::MOVED_PERMANENTLY,
                "https://blog.example.invalid/guide/getting-started?v=2",
            ),
            ("/old", StatusCode::FOUND, "/new"),
        ] {
            let (got, headers, _) = request(
                https_addr,
                client_config(cert.clone()),
                "docs.example.invalid",
                path,
                &[],
                vec![],
            )
            .await;
            assert_eq!(got, status, "{path}");
            assert_eq!(headers[header::LOCATION], location, "{path}");
        }
        // Anything else reaches the Application, on either Hostname.
        for host in ["docs.example.invalid", "blog.example.invalid"] {
            let (status, _, body) = request(
                https_addr,
                client_config(cert.clone()),
                host,
                "/api/other",
                &[],
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{host}");
            assert_eq!(body, b"app target");
        }

        // A redirect needs no target: it answers while the Application is
        // down, and a hot update replaces it without a restart.
        table
            .publish_rules_with_redirects(
                "blog",
                &["docs.example.invalid".into()],
                None,
                &[],
                None,
                &[redirect(
                    "^https://docs\\.example\\.invalid/.*",
                    "https://blog.example.invalid/guide",
                    true,
                )],
            )
            .unwrap();
        let (status, headers, _) = request(
            https_addr,
            client_config(cert.clone()),
            "docs.example.invalid",
            "/api/other",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            headers[header::LOCATION],
            "https://blog.example.invalid/guide"
        );

        // A rule that does not compile leaves the published routes as they were.
        assert!(matches!(
            table.publish_rules_with_redirects(
                "blog",
                &["docs.example.invalid".into()],
                None,
                &[],
                None,
                &[redirect(
                    "^https://(",
                    "https://blog.example.invalid/",
                    true
                )],
            ),
            Err(RouteError::Invalid(_))
        ));
        assert!(
            table
                .redirect_for("docs.example.invalid", "/anything")
                .is_some()
        );
        for bad in [
            redirect("", "https://blog.example.invalid/", true),
            redirect("^x$", "", true),
            redirect("^x$", "ftp://blog.example.invalid/", true),
            redirect("^x$", "https://blog.example.invalid/a b", true),
        ] {
            assert!(compile_redirect(&bad).is_err(), "{bad:?}");
        }

        // Withdrawing the owner takes its redirects with it.
        table.withdraw("blog");
        assert_eq!(table.redirect_for("docs.example.invalid", "/api"), None);
        let (status, _, _) = request(
            https_addr,
            client_config(cert),
            "docs.example.invalid",
            "/api",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn path_rule(host: &str, prefix: &str, target: SocketAddr, strip: bool) -> RouteRule {
        RouteRule {
            hostname: host.into(),
            path_prefix: prefix.into(),
            target: Some(target),
            strip_prefix: strip,
        }
    }

    async fn spawn_fixture(router: Router) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn path_routes_preserve_queries_assets_and_prefix_aware_redirects() {
        let root = spawn_fixture(Router::new().fallback(|| async { "root target" })).await;
        let app = Router::new()
            .route("/", axum::routing::get(|| async { "app target" }))
            .route(
                "/assets/main.css",
                axum::routing::get(|| async { "body { color: blue; }" }),
            )
            .route(
                "/inspect",
                axum::routing::get(|uri: Uri, headers: hyper::HeaderMap| async move {
                    format!(
                        "{}|{}",
                        uri,
                        headers
                            .get("x-forwarded-prefix")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                    )
                }),
            )
            .route(
                "/login",
                axum::routing::get(|headers: hyper::HeaderMap| async move {
                    let prefix = headers.get("x-forwarded-prefix").unwrap().to_str().unwrap();
                    axum::response::Redirect::temporary(&format!("{prefix}/assets/main.css"))
                }),
            )
            .route(
                "/root-only",
                axum::routing::get(|| async {
                    axum::response::Redirect::temporary("/assets/main.css")
                }),
            )
            .route(
                "/preserve/inspect",
                axum::routing::get(|uri: Uri, headers: hyper::HeaderMap| async move {
                    assert!(headers.get("x-forwarded-prefix").is_none());
                    uri.to_string()
                }),
            );
        let target = spawn_fixture(app).await;
        let deepest = spawn_fixture(Router::new().fallback(|| async { "nested target" })).await;
        let table = RouteTable::new();
        table
            .publish_rules(
                "root",
                &["blog.example.invalid".into()],
                Some(root),
                &[],
                None,
            )
            .unwrap();
        table
            .publish_rules(
                "paths",
                &[],
                None,
                &[
                    path_rule("blog.example.invalid", "/app", target, true),
                    path_rule("blog.example.invalid", "/app/api", deepest, true),
                    path_rule("blog.example.invalid", "/preserve", target, false),
                ],
                None,
            )
            .unwrap();
        let (addr, _, cert, _) = spawn_proxy(Router::new(), table.clone()).await;
        for (path, expected) in [
            ("/", "root target"),
            ("/apple", "root target"),
            ("/app", "app target"),
            ("/app/inspect?x=a%2Fb&x=c", "/inspect?x=a%2Fb&x=c|/app"),
            ("/app/assets/main.css", "body { color: blue; }"),
            ("/app/api/v1", "nested target"),
            ("/preserve/inspect?x=1", "/preserve/inspect?x=1"),
        ] {
            let (status, _, body) = request(
                addr,
                client_config(cert.clone()),
                "blog.example.invalid",
                path,
                &[("x-forwarded-prefix", "/forged")],
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(String::from_utf8(body).unwrap(), expected, "{path}");
        }
        let (_, headers, _) = request(
            addr,
            client_config(cert.clone()),
            "blog.example.invalid",
            "/app/login",
            &[],
            vec![],
        )
        .await;
        assert_eq!(headers[header::LOCATION], "/app/assets/main.css");
        let (_, headers, _) = request(
            addr,
            client_config(cert.clone()),
            "blog.example.invalid",
            "/app/root-only",
            &[],
            vec![],
        )
        .await;
        assert_eq!(
            headers[header::LOCATION],
            "/assets/main.css",
            "root-only upstream redirects are deliberately unchanged"
        );
        table
            .publish_rules(
                "paths",
                &[],
                None,
                &[path_rule("blog.example.invalid", "/app", deepest, true)],
                None,
            )
            .unwrap();
        let (_, _, body) = request(
            addr,
            client_config(cert.clone()),
            "blog.example.invalid",
            "/app",
            &[],
            vec![],
        )
        .await;
        assert_eq!(
            body, b"nested target",
            "the next request sees the hot update"
        );
        table.withdraw("paths");
        let (_, _, body) = request(
            addr,
            client_config(cert),
            "blog.example.invalid",
            "/app",
            &[],
            vec![],
        )
        .await;
        assert_eq!(
            body, b"root target",
            "withdrawing path owner keeps the root owner"
        );
    }

    #[tokio::test]
    async fn response_stream_reaches_the_consumer_before_the_upstream_finishes() {
        let (send, receive) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(2);
        let receive = Arc::new(tokio::sync::Mutex::new(Some(receive)));
        let router = Router::new().route(
            "/stream",
            axum::routing::get(move || {
                let receive = receive.clone();
                async move {
                    AxumBody::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                        receive.lock().await.take().unwrap(),
                    ))
                }
            }),
        );
        let target = spawn_fixture(router).await;
        let table = RouteTable::new();
        table
            .publish_rules(
                "stream",
                &[],
                None,
                &[path_rule("blog.example.invalid", "/app", target, true)],
                None,
            )
            .unwrap();
        let (addr, _, cert, _) = spawn_proxy(Router::new(), table).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(client_config(cert))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn);
        let response = sender
            .send_request(
                Request::builder()
                    .uri("/app/stream")
                    .header(header::HOST, "blog.example.invalid")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut body = response.into_body();
        send.send(Ok(Bytes::from_static(b"first"))).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame.into_data().unwrap(), "first");
        send.send(Ok(Bytes::from_static(b"second"))).await.unwrap();
        drop(send);
        assert_eq!(body.collect().await.unwrap().to_bytes(), "second");
    }

    #[tokio::test]
    async fn request_stream_reaches_the_upstream_before_the_consumer_finishes() {
        let (observed, received) = tokio::sync::oneshot::channel();
        let observed = Arc::new(tokio::sync::Mutex::new(Some(observed)));
        let router = Router::new().route(
            "/upload",
            axum::routing::post(move |mut body: AxumBody| {
                let observed = observed.clone();
                async move {
                    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
                    observed
                        .lock()
                        .await
                        .take()
                        .unwrap()
                        .send(first.clone())
                        .unwrap();
                    let rest = body.collect().await.unwrap().to_bytes();
                    [first.as_ref(), rest.as_ref()].concat()
                }
            }),
        );
        let target = spawn_fixture(router).await;
        let table = RouteTable::new();
        table
            .publish_rules(
                "upload",
                &[],
                None,
                &[path_rule("blog.example.invalid", "/app", target, true)],
                None,
            )
            .unwrap();
        let limits = short_limits();
        let (addr, _, cert, _) =
            spawn_proxy_with_limits(Router::new(), table, Router::new(), limits).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(client_config(cert))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn);
        let (chunks, stream) =
            tokio::sync::mpsc::channel::<Result<hyper::body::Frame<Bytes>, Infallible>>(2);
        let request = Request::builder()
            .method("POST")
            .uri("/app/upload")
            .header(header::HOST, "blog.example.invalid")
            .body(http_body_util::StreamBody::new(
                tokio_stream::wrappers::ReceiverStream::new(stream),
            ))
            .unwrap();
        let response = tokio::spawn(async move { sender.send_request(request).await.unwrap() });
        chunks
            .send(Ok(hyper::body::Frame::data(Bytes::from_static(b"first"))))
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), received)
                .await
                .unwrap()
                .unwrap(),
            "first"
        );
        tokio::time::sleep(limits.header_read * 2).await;
        chunks
            .send(Ok(hyper::body::Frame::data(Bytes::from_static(b"second"))))
            .await
            .unwrap();
        drop(chunks);
        assert_eq!(
            response
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
            "firstsecond"
        );
    }

    #[tokio::test]
    async fn authenticated_websocket_handshake_and_frames_survive_prefix_stripping() {
        use axum::extract::{WebSocketUpgrade, ws::Message};
        use axum::response::IntoResponse;
        use futures_util::{SinkExt, StreamExt};
        let router = Router::new().route(
            "/socket",
            axum::routing::get(
                |headers: hyper::HeaderMap, ws: WebSocketUpgrade| async move {
                    if headers
                        .get(header::COOKIE)
                        .and_then(|value| value.to_str().ok())
                        != Some("session=synthetic")
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    assert_eq!(headers["origin"], "https://blog.example.invalid");
                    assert_eq!(headers["x-forwarded-prefix"], "/app");
                    ws.protocols(["fixture.v1"])
                        .on_upgrade(|mut socket| async move {
                            if let Some(Ok(Message::Text(text))) = socket.recv().await {
                                socket.send(Message::Text(text)).await.unwrap();
                            }
                        })
                },
            ),
        );
        let target = spawn_fixture(router).await;
        let table = RouteTable::new();
        table
            .publish_rules(
                "socket",
                &[],
                None,
                &[path_rule("blog.example.invalid", "/app", target, true)],
                None,
            )
            .unwrap();
        let (addr, _, cert, _) = spawn_proxy(Router::new(), table).await;
        for authenticated in [false, true] {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            let tcp = TcpStream::connect(addr).await.unwrap();
            let tls = tokio_rustls::TlsConnector::from(client_config(cert.clone()))
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap();
            let mut req = "wss://blog.example.invalid/app/socket?token=fixture"
                .into_client_request()
                .unwrap();
            req.headers_mut().insert(
                "origin",
                HeaderValue::from_static("https://blog.example.invalid"),
            );
            req.headers_mut().insert(
                "sec-websocket-protocol",
                HeaderValue::from_static("fixture.v1"),
            );
            if authenticated {
                req.headers_mut().insert(
                    header::COOKIE,
                    HeaderValue::from_static("session=synthetic"),
                );
            }
            let result = tokio_tungstenite::client_async(req, tls).await;
            if !authenticated {
                match result {
                    Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                        assert_eq!(response.status(), StatusCode::UNAUTHORIZED)
                    }
                    _ => panic!("missing cookie must fail authentication"),
                }
                continue;
            }
            let (mut socket, response) = result.unwrap();
            assert_eq!(response.headers()["sec-websocket-protocol"], "fixture.v1");
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    "hello".into(),
                ))
                .await
                .unwrap();
            assert_eq!(
                socket.next().await.unwrap().unwrap().into_text().unwrap(),
                "hello"
            );
        }
    }

    #[tokio::test]
    async fn certificate_challenges_run_before_http_redirects_and_all_https_routes() {
        let target = spawn_fixture(Router::new().fallback(|| async { "application" })).await;
        let table = RouteTable::new();
        table.publish(
            "a",
            &["blog.example.invalid".into(), "console.home.lan".into()],
            Some(target),
        );
        let admin = Router::new().fallback(|| async { "console" });
        let (addr, http, cert, _) = spawn_proxy(admin.clone(), table.clone()).await;
        let path = "/.well-known/acme-challenge/synthetic-token";
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = client
            .get(format!("http://{http}{path}"))
            .header(header::HOST, "blog.example.invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().get(header::LOCATION).is_none());
        for hostname in ["blog.example.invalid", "console.home.lan"] {
            let (status, _, _) = request(
                addr,
                client_config(cert.clone()),
                hostname,
                path,
                &[],
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        for encoded in [
            "/%2ewell-known/acme-challenge/token",
            "/.well-known/acme-challenge%2Ftoken",
            "/.well-known%252Facme-challenge/token",
            "/x/%2e%2e/.well-known/acme-challenge/token",
            "/.well-known/a/../acme-challenge/token",
        ] {
            let (status, _, _) = request(
                addr,
                client_config(cert.clone()),
                "blog.example.invalid",
                encoded,
                &[],
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "HTTPS {encoded}");
            let tcp = TcpStream::connect(http).await.unwrap();
            let (mut sender, conn) = client_http1::handshake(TokioIo::new(tcp)).await.unwrap();
            tokio::spawn(conn);
            let response = sender
                .send_request(
                    Request::builder()
                        .uri(encoded)
                        .header(header::HOST, "blog.example.invalid")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "HTTP {encoded}");
            assert!(response.headers().get(header::LOCATION).is_none());
        }
        let router = Router::new().route(
            path,
            axum::routing::get(|| async { "synthetic-key-authorization" }),
        );
        let (addr, http, cert, _) = spawn_proxy_with_challenges(admin, table, router).await;
        let response = client
            .get(format!("http://{http}{path}"))
            .header(header::HOST, "blog.example.invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.text().await.unwrap(),
            "synthetic-key-authorization"
        );
        let (_, _, body) = request(
            addr,
            client_config(cert.clone()),
            "console.home.lan",
            path,
            &[],
            vec![],
        )
        .await;
        assert_eq!(body, b"synthetic-key-authorization");
        let (_, _, body) = request(
            addr,
            client_config(cert),
            "console.home.lan",
            "/console",
            &[],
            vec![],
        )
        .await;
        assert_eq!(
            body, b"console",
            "management dispatch is never overridden by an Application"
        );
    }

    const IDLE: Duration = Duration::from_millis(400);

    fn short_limits() -> ConnectionLimits {
        ConnectionLimits {
            idle: IDLE,
            header_read: Duration::from_millis(100),
            tls_handshake: Duration::from_millis(300),
            // Pings every 100 ms, so the HTTP/2 client stays responsive and
            // only the idle deadline can close it.
            h2_keep_alive_interval: Duration::from_millis(100),
            h2_keep_alive_timeout: Duration::from_secs(5),
            accept_backoff: Duration::from_millis(10),
        }
    }

    /// An admin router with a response that takes `delay` to start and one
    /// that streams a chunk every `IDLE / 2` for `chunks` chunks.
    fn slow_admin(delay: Duration, chunks: usize) -> Router {
        Router::new()
            .route("/", axum::routing::get(|| async { "fast" }))
            .route(
                "/slow",
                axum::routing::get(move || async move {
                    tokio::time::sleep(delay).await;
                    "slow"
                }),
            )
            .route(
                "/stream",
                axum::routing::get(move || async move {
                    let stream = futures_util::stream::unfold(0, move |sent| async move {
                        if sent == chunks {
                            return None;
                        }
                        tokio::time::sleep(IDLE / 2).await;
                        Some((Ok::<_, Infallible>(Bytes::from("x")), sent + 1))
                    });
                    AxumBody::from_stream(stream)
                }),
            )
    }

    async fn tls_connect(
        addr: SocketAddr,
        config: Arc<rustls::ClientConfig>,
    ) -> tokio_rustls::client::TlsStream<TcpStream> {
        let tcp = TcpStream::connect(addr).await.unwrap();
        tokio_rustls::TlsConnector::from(config)
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap()
    }

    async fn get(
        sender: &mut client_http1::SendRequest<Full<Bytes>>,
        host: &str,
        path: &str,
    ) -> Vec<u8> {
        let req = Request::builder()
            .uri(path)
            .header(header::HOST, host)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    /// Whether the server closes the connection within `within`. The client
    /// connection task ends when the server closes its side.
    async fn closed_within(task: &mut tokio::task::JoinHandle<()>, within: Duration) -> bool {
        tokio::time::timeout(within, task).await.is_ok()
    }

    async fn http1_over_tls(
        addr: SocketAddr,
        cert: rustls::pki_types::CertificateDer<'static>,
    ) -> (
        client_http1::SendRequest<Full<Bytes>>,
        tokio::task::JoinHandle<()>,
    ) {
        let tls = tls_connect(addr, client_config(cert)).await;
        let (sender, conn) = client_http1::handshake(TokioIo::new(tls)).await.unwrap();
        let task = tokio::spawn(async move {
            let _ = conn.await;
        });
        (sender, task)
    }

    #[tokio::test]
    async fn incomplete_headers_time_out_before_the_idle_deadline() {
        let mut limits = ConnectionLimits::default();
        assert_eq!(limits.header_read, Duration::from_secs(15));
        assert_eq!(limits.idle, Duration::from_secs(960));
        limits.header_read = Duration::from_millis(100);
        limits.idle = Duration::from_secs(3);
        let (https, http, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE, 0),
            RouteTable::new(),
            Router::new().fallback(|| async { "fast" }),
            limits,
        )
        .await;
        async fn partial(
            mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
            reuse: bool,
        ) {
            if reuse {
                stream
                    .write_all(b"GET /.well-known/acme-challenge/test HTTP/1.1\r\nHost: console.home.lan\r\n\r\n")
                    .await
                    .unwrap();
                let mut response = Vec::new();
                while !response.ends_with(b"\r\n\r\nfast") {
                    response.push(stream.read_u8().await.unwrap());
                }
                assert!(response.starts_with(b"HTTP/1.1 200 OK"));
            }
            stream.write_all(b"GET / HTTP/1.1\r\nHost: ").await.unwrap();
            let read = tokio::time::timeout(Duration::from_millis(700), stream.read_u8())
                .await
                .expect("incomplete request stayed open");
            assert!(read.is_err());
        }
        for reuse in [false, true] {
            partial(TcpStream::connect(http).await.unwrap(), reuse).await;
            partial(tls_connect(https, client_config(cert.clone())).await, reuse).await;
        }
    }

    #[tokio::test]
    async fn http1_keep_alive_outlasts_the_header_deadline() {
        let limits = ConnectionLimits {
            idle: Duration::from_millis(600),
            ..short_limits()
        };
        let (https, _, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE, 0),
            RouteTable::new(),
            Router::new(),
            limits,
        )
        .await;
        let (mut sender, _task) = http1_over_tls(https, cert).await;
        assert_eq!(get(&mut sender, "console.home.lan", "/").await, b"fast");
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(get(&mut sender, "console.home.lan", "/").await, b"fast");
    }

    #[tokio::test]
    async fn an_idle_http_keep_alive_connection_is_closed() {
        let (_, http, _, _) = spawn_proxy_with_limits(
            Router::new(),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let tcp = TcpStream::connect(http).await.unwrap();
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tcp)).await.unwrap();
        let mut task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .uri("/")
            .header(header::HOST, "blog.home.lan")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(req).await.unwrap();
        assert!(response.status().is_redirection());
        assert!(
            !closed_within(&mut task, IDLE / 2).await,
            "closed too early"
        );
        assert!(
            closed_within(&mut task, IDLE * 3).await,
            "idle connection stayed open"
        );
    }

    #[tokio::test]
    async fn an_idle_https_http1_connection_is_closed() {
        let (https, _, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE, 0),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let (mut sender, mut task) = http1_over_tls(https, cert).await;
        assert_eq!(get(&mut sender, "console.home.lan", "/").await, b"fast");
        assert!(
            !closed_within(&mut task, IDLE / 2).await,
            "closed too early"
        );
        assert!(
            closed_within(&mut task, IDLE * 3).await,
            "idle connection stayed open"
        );
    }

    #[tokio::test]
    async fn an_idle_https_http2_connection_that_answers_pings_is_closed() {
        let (https, _, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE, 0),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let tls = tls_connect(https, client_config_for(cert, b"h2")).await;
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        let mut task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .uri("https://console.home.lan/")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(req).await.unwrap();
        assert_eq!(response.version(), hyper::Version::HTTP_2);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"fast");
        assert!(
            !closed_within(&mut task, IDLE / 2).await,
            "closed too early"
        );
        assert!(
            closed_within(&mut task, IDLE * 3).await,
            "idle connection stayed open"
        );
    }

    #[tokio::test]
    async fn a_client_that_never_finishes_the_tls_handshake_is_dropped() {
        let (https, _, _, _) = spawn_proxy_with_limits(
            Router::new(),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let mut tcp = TcpStream::connect(https).await.unwrap();
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut buf))
            .await
            .expect("silent client was not dropped");
        assert!(matches!(read, Ok(0) | Err(_)));
    }

    #[tokio::test]
    async fn a_client_that_sends_nothing_after_tls_is_dropped() {
        let (https, _, cert, _) = spawn_proxy_with_limits(
            Router::new(),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let mut tls = tls_connect(https, client_config(cert)).await;
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(IDLE * 3, tls.read(&mut buf))
            .await
            .expect("silent client was not dropped");
        assert!(matches!(read, Ok(0) | Err(_)));
    }

    #[tokio::test]
    async fn a_response_slower_than_the_idle_deadline_still_arrives() {
        let (https, _, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE * 3, 0),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let (mut sender, _task) = http1_over_tls(https, cert).await;
        assert_eq!(get(&mut sender, "console.home.lan", "/slow").await, b"slow");
    }

    #[tokio::test]
    async fn the_idle_deadline_starts_when_the_response_ends() {
        let (https, _, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE * 2, 0),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let (mut sender, mut task) = http1_over_tls(https, cert).await;
        assert_eq!(get(&mut sender, "console.home.lan", "/slow").await, b"slow");
        assert!(
            !closed_within(&mut task, IDLE / 2).await,
            "deadline counted from the request instead of the response"
        );
        assert!(
            closed_within(&mut task, IDLE * 3).await,
            "idle connection stayed open"
        );
    }

    #[tokio::test]
    async fn a_stream_longer_than_the_idle_deadline_is_received_whole() {
        // Six chunks, one every IDLE / 2: three times the deadline.
        let (https, _, cert, _) = spawn_proxy_with_limits(
            slow_admin(IDLE, 6),
            RouteTable::new(),
            Router::new(),
            short_limits(),
        )
        .await;
        let (mut sender, _task) = http1_over_tls(https, cert).await;
        assert_eq!(
            get(&mut sender, "console.home.lan", "/stream").await,
            b"xxxxxx"
        );
    }

    #[tokio::test]
    async fn an_upgraded_connection_outlives_the_idle_deadline() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("abc", &["blog.home.lan".into()], Some(backend));
        let (https, _, cert, _) =
            spawn_proxy_with_limits(Router::new(), table, Router::new(), short_limits()).await;
        let tls = tls_connect(https, client_config(cert)).await;
        let (mut sender, conn) = client_http1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn.with_upgrades());
        let req = Request::builder()
            .uri("/upgrade")
            .header(header::HOST, "blog.home.lan")
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "test-protocol")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut response = sender.send_request(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut io = TokioIo::new(hyper::upgrade::on(&mut response).await.unwrap());

        tokio::time::sleep(IDLE * 3).await;
        io.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    async fn spawn_tls_backend() -> (SocketAddr, Fingerprint) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let certified =
            rcgen::generate_simple_self_signed(vec!["unifi.local".to_string()]).unwrap();
        let der = certified.cert.der().clone();
        let fingerprint = fingerprint_of(&der);
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(tls),
                            hyper::service::service_fn(backend_handle),
                        )
                        .with_upgrades()
                        .await;
                });
            }
        });
        (addr, fingerprint)
    }

    async fn external_proxy(
        backend: SocketAddr,
        pin: Option<Fingerprint>,
    ) -> (SocketAddr, rustls::pki_types::CertificateDer<'static>) {
        let table = RouteTable::new();
        table
            .publish_rules_with_redirects(
                "router",
                &["router.home.lan".into()],
                Some(Upstream {
                    scheme: Scheme::Https,
                    address: backend,
                    pin,
                }),
                &[],
                None,
                &[],
            )
            .unwrap();
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;
        (https_addr, cert)
    }

    #[tokio::test]
    async fn a_pinned_https_upstream_with_a_self_signed_certificate_answers() {
        let (backend, fingerprint) = spawn_tls_backend().await;
        let (https_addr, cert) = external_proxy(backend, Some(fingerprint)).await;
        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "router.home.lan",
            "/reflect",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("version=HTTP/1.1"), "{body}");
        assert!(body.contains("host=router.home.lan"), "{body}");
    }

    #[tokio::test]
    async fn a_wrong_pin_answers_bad_gateway_naming_the_mismatch() {
        let (backend, _) = spawn_tls_backend().await;
        let (https_addr, cert) = external_proxy(backend, Some([7; 32])).await;
        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "router.home.lan",
            "/reflect",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "the upstream certificate does not match the pinned fingerprint"
        );
    }

    #[tokio::test]
    async fn an_unpinned_https_upstream_needs_a_trusted_chain() {
        let (backend, _) = spawn_tls_backend().await;
        let (https_addr, cert) = external_proxy(backend, None).await;
        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "router.home.lan",
            "/reflect",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "the upstream certificate is not trusted; pin its fingerprint"
        );
    }

    async fn spawn_websocket_backend() -> (SocketAddr, Fingerprint) {
        use futures_util::{SinkExt, StreamExt};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let certified =
            rcgen::generate_simple_self_signed(vec!["unifi.local".to_string()]).unwrap();
        let der = certified.cert.der().clone();
        let fingerprint = fingerprint_of(&der);
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(stream).await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if message.is_text() && ws.send(message).await.is_err() {
                    break;
                }
            }
        });
        (addr, fingerprint)
    }

    #[tokio::test]
    async fn the_presented_certificate_is_the_one_the_upstream_serves() {
        let (backend, fingerprint) = spawn_tls_backend().await;
        let certificate = presented_certificate(backend, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(fingerprint_of(certificate.as_ref()), fingerprint);
    }

    #[tokio::test]
    async fn a_probe_honours_the_pin() {
        let (backend, fingerprint) = spawn_tls_backend().await;
        let mut upstream = Upstream {
            scheme: Scheme::Https,
            address: backend,
            pin: Some(fingerprint),
        };
        assert_eq!(
            probe(&upstream, "router.home.lan", Duration::from_secs(3)).await,
            Ok(404)
        );
        upstream.pin = Some([7; 32]);
        let error = probe(&upstream, "router.home.lan", Duration::from_secs(3))
            .await
            .unwrap_err();
        assert!(error.contains("pinned fingerprint"), "{error}");
    }

    #[tokio::test]
    async fn a_websocket_echoes_through_a_pinned_tls_upstream() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let (backend, fingerprint) = spawn_websocket_backend().await;
        let (https_addr, cert) = external_proxy(backend, Some(fingerprint)).await;

        let tcp = TcpStream::connect(https_addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(client_config(cert));
        let tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let request = "wss://router.home.lan/socket"
            .into_client_request()
            .unwrap();
        let (mut ws, response) = tokio_tungstenite::client_async(request, tls).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);

        ws.send(Message::text("hello")).await.unwrap();
        let echoed = ws.next().await.unwrap().unwrap();
        assert_eq!(echoed.into_text().unwrap().as_str(), "hello");
    }

    #[tokio::test]
    async fn proxy_propagates_traceparent_and_echoes_correlation_headers() {
        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("app", &["blog.home.lan".into()], Some(backend));
        let (https_addr, _, cert, _) = spawn_proxy(Router::new(), table).await;

        let incoming = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let (status, headers, body) = request(
            https_addr,
            client_config(cert),
            "blog.home.lan",
            "/reflect",
            &[("traceparent", incoming)],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let echoed = headers
            .get(&crate::logging::TRACEPARENT_HEADER)
            .and_then(|v| v.to_str().ok())
            .expect("traceparent response header");
        let (trace_id, flags) =
            crate::logging::parse_traceparent(echoed).expect("valid echoed traceparent");
        assert_eq!(trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(flags, "01");
        assert_ne!(echoed, incoming);

        let request_id = headers
            .get(&crate::logging::REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .expect("x-request-id response header");
        assert!(uuid::Uuid::parse_str(request_id).is_ok());

        let reflected = String::from_utf8(body).unwrap();
        assert!(
            reflected.contains(&format!("traceparent={echoed}\n")),
            "upstream must receive propagated traceparent: {reflected}"
        );
    }

    async fn negotiate(
        server: Arc<rustls::ServerConfig>,
        client: rustls::ClientConfig,
    ) -> (rustls::ProtocolVersion, rustls::NamedGroup) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let acceptor = tokio_rustls::TlsAcceptor::from(server);
        let server = tokio::spawn(async move { acceptor.accept(server_io).await.unwrap() });
        let stream = tokio_rustls::TlsConnector::from(Arc::new(client))
            .connect(ServerName::try_from("localhost").unwrap(), client_io)
            .await
            .unwrap();
        server.await.unwrap();
        let (_, connection) = stream.get_ref();
        (
            connection.protocol_version().unwrap(),
            connection.negotiated_key_exchange_group().unwrap().name(),
        )
    }

    #[tokio::test]
    async fn tls_prefers_post_quantum_and_keeps_classical_and_tls12_clients() {
        let dir = std::env::temp_dir().join(format!(
            "self-host-proxy-kx-{}-{}",
            std::process::id(),
            PORT_HINT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let trusted = generate_test_cert(&dir);
        let server =
            Arc::new(load_tls_config(&dir.join("cert.pem"), &dir.join("key.pem")).unwrap());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(trusted).unwrap();
        let roots = Arc::new(roots);
        let client = |provider: rustls::crypto::CryptoProvider,
                      versions: &[&'static rustls::SupportedProtocolVersion]| {
            rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_protocol_versions(versions)
                .unwrap()
                .with_root_certificates(roots.clone())
                .with_no_client_auth()
        };
        let classical = || rustls::crypto::CryptoProvider {
            kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519],
            ..rustls::crypto::aws_lc_rs::default_provider()
        };

        let post_quantum = client(
            rustls::crypto::aws_lc_rs::default_provider(),
            &[&rustls::version::TLS13],
        );
        assert_eq!(
            negotiate(server.clone(), post_quantum).await,
            (
                rustls::ProtocolVersion::TLSv1_3,
                rustls::NamedGroup::X25519MLKEM768
            )
        );
        assert_eq!(
            negotiate(
                server.clone(),
                client(classical(), &[&rustls::version::TLS13])
            )
            .await,
            (rustls::ProtocolVersion::TLSv1_3, rustls::NamedGroup::X25519)
        );
        assert_eq!(
            negotiate(server, client(classical(), &[&rustls::version::TLS12])).await,
            (rustls::ProtocolVersion::TLSv1_2, rustls::NamedGroup::X25519)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct StaticTailnetNodes(Option<IpAddr>);

    #[async_trait::async_trait]
    impl crate::tailnet::NodeLookup for StaticTailnetNodes {
        async fn node_of(&self, peer: IpAddr) -> Option<String> {
            (self.0 == Some(peer)).then(|| "nTest".to_owned())
        }
    }

    #[tokio::test]
    async fn disabled_console_hostname_keeps_applications_and_acme_challenges_working() {
        let dir = std::env::temp_dir().join(format!(
            "self-host-proxy-no-console-{}-{}",
            std::process::id(),
            PORT_HINT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = generate_test_cert(&dir);

        let backend = spawn_backend().await;
        let table = RouteTable::new();
        table.publish("app-1", &["blog.home.lan".into()], Some(backend));
        let admin = Router::new().route("/console", axum::routing::get(|| async { "console" }));
        let challenges = Router::new().route(
            "/.well-known/acme-challenge/{token}",
            axum::routing::get(|| async { "challenge-ok" }),
        );

        let bound = bind(
            ProxyConfig {
                cert_path: dir.join("cert.pem"),
                key_path: dir.join("key.pem"),
                bind_ip: "127.0.0.1".parse().unwrap(),
                https_port: 0,
                http_port: 0,
                console_hostname: None,
            },
            admin,
            table,
            crate::metrics::Metrics::new(),
        )
        .await
        .unwrap()
        .with_challenge_router(challenges);
        let (https_addr, http_addr) = (bound.https_addr, bound.http_addr);
        tokio::spawn(bound.run());

        // Public console hostnames return 404.
        for host in ["console.home.lan", "admin.home.lan"] {
            let (status, _, _) = request(
                https_addr,
                client_config(cert.clone()),
                host,
                "/console",
                &[],
                Vec::new(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{host}");
        }

        // Published Applications keep working on HTTPS.
        let (status, _, body) = request(
            https_addr,
            client_config(cert),
            "blog.home.lan",
            "/echo",
            &[],
            b"hello".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"hello");

        // HTTP /setup is disabled, while ACME HTTP-01 challenges still answer.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        let base = format!("http://{http_addr}");
        for path in ["/setup", "/setup/info"] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY, "{path}");
        }
        let challenge = client
            .get(format!("{base}/.well-known/acme-challenge/tok123"))
            .send()
            .await
            .unwrap();
        assert_eq!(challenge.status(), StatusCode::OK);
        assert_eq!(challenge.text().await.unwrap(), "challenge-ok");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tailnet_peer_check_allows_tailnet_nodes_and_hides_console_from_other_peers() {
        let backend = spawn_backend().await;
        let admin = || Router::new().route("/console", axum::routing::get(|| async { "console" }));

        for (mode, allowed_peer, expected_tailnet_status) in [
            (
                crate::ConsoleMode::Default,
                Some("127.0.0.1".parse().unwrap()),
                StatusCode::OK,
            ),
            (crate::ConsoleMode::Default, None, StatusCode::NOT_FOUND),
            (crate::ConsoleMode::TailnetOnly, None, StatusCode::NOT_FOUND),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "self-host-proxy-tailnet-console-{}-{}",
                std::process::id(),
                PORT_HINT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cert = generate_test_cert(&dir);

            let table = RouteTable::new();
            table.publish("app-1", &["blog.home.lan".into()], Some(backend));

            let bound = bind(
                ProxyConfig {
                    cert_path: dir.join("cert.pem"),
                    key_path: dir.join("key.pem"),
                    bind_ip: "127.0.0.1".parse().unwrap(),
                    https_port: 0,
                    http_port: 0,
                    console_hostname: (mode == crate::ConsoleMode::Default)
                        .then(|| "console.home.lan".into()),
                },
                admin(),
                table,
                crate::metrics::Metrics::new(),
            )
            .await
            .unwrap()
            .with_tailnet(
                "cloud-server.tail1.ts.net".into(),
                Arc::new(StaticTailnetNodes(allowed_peer)),
            );
            let https_addr = bound.https_addr;
            tokio::spawn(bound.run());

            let (status, _, body) = request(
                https_addr,
                client_config(cert.clone()),
                "cloud-server.tail1.ts.net",
                "/console",
                &[],
                Vec::new(),
            )
            .await;
            assert_eq!(status, expected_tailnet_status);
            if expected_tailnet_status == StatusCode::OK {
                assert_eq!(body, b"console");
            }

            let (status, _, _) = request(
                https_addr,
                client_config(cert.clone()),
                "console.home.lan",
                "/console",
                &[],
                Vec::new(),
            )
            .await;
            assert_eq!(
                status,
                if mode == crate::ConsoleMode::Default {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            );

            // Published Applications remain reachable regardless of tailnet membership.
            let (status, _, body) = request(
                https_addr,
                client_config(cert),
                "blog.home.lan",
                "/echo",
                &[],
                b"hello".to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, b"hello");

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
