//! [axum](https://github.com/tokio-rs/axum) OpenTelemetry Metrics middleware
//!
//! ## Simple Usage: with otlp exporter
//!
//! Meter provider should be configured through [opentelemetry_sdk `global::set_meter_provider`](https://docs.rs/opentelemetry/latest/opentelemetry/global/index.html#global-metrics-api).
//!
//! ```
//! use axum_otel_metrics::HttpMetricsLayerBuilder;
//! use axum::{response::Html, routing::get, Router};
//! use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
//! use opentelemetry::global;
//!
//! let exporter = opentelemetry_otlp::MetricExporter::builder()
//!     .with_http()
//!     .with_temporality(Temporality::default())
//!     .build()
//!     .unwrap();
//!
//! let reader = PeriodicReader::builder(exporter)
//!     .with_interval(std::time::Duration::from_secs(30))
//!     .build();
//!
//! let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
//!     .with_reader(reader)
//!     .build();
//!
//! // Force flush and shutdown the provider when the server terminates:
//! // provider.shutdown()?;
//!
//! global::set_meter_provider(provider.clone());
//!
//! let metrics = HttpMetricsLayerBuilder::new()
//!     .build();
//!
//! let app = Router::<()>::new()
//!     .route("/", get(handler))
//!     .route("/hello", get(handler))
//!     .route("/world", get(handler))
//!     // add the metrics middleware
//!     .layer(metrics);
//!
//! async fn handler() -> Html<&'static str> {
//!     Html("<h1>Hello, World!</h1>")
//! }
//! ```

use axum::body::{Body, Bytes};
use axum::http::Response;
use axum::{extract::MatchedPath, http, http::Request};
use bytes::Buf;
use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::Poll::Ready;
use std::task::{ready, Context, Poll};
use std::time::Instant;

use opentelemetry::metrics::{Histogram, UpDownCounter};
use opentelemetry::{global, KeyValue, Value};
use opentelemetry_semantic_conventions::attribute::{
    ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE, SERVER_ADDRESS, URL_SCHEME,
};
use opentelemetry_semantic_conventions::metric::{
    HTTP_SERVER_ACTIVE_REQUESTS, HTTP_SERVER_REQUEST_BODY_SIZE, HTTP_SERVER_REQUEST_DURATION, HTTP_SERVER_RESPONSE_BODY_SIZE,
};

use tower::{Layer, Service};

use http_body::{Body as HttpBody, Frame, SizeHint};
use pin_project_lite::pin_project;

/// OpenTelemetry metric instruments used by the middleware.
#[derive(Clone)]
pub struct Metric {
    pub req_duration: Histogram<f64>,

    pub req_body_size: Histogram<u64>,

    pub res_body_size: Histogram<u64>,

    pub req_active: UpDownCounter<i64>,
}

/// Shared state holding metric instruments, path skipper, and TLS configuration.
#[derive(Clone)]
pub struct MetricState {
    /// The metric instruments.
    pub metric: Metric,

    /// PathSkipper used to skip recording metrics for certain paths.
    skipper: PathSkipper,

    /// Whether the service terminates TLS directly.
    /// Used to determine the `url.scheme` attribute when no forwarded headers are present.
    is_tls: bool,

    /// Source of the `server.address` label value.
    server_address: ServerAddressSource,

    /// Pre-built `(http.request.method, url.scheme)` label pairs for `http.server.active_requests`,
    /// indexed by `[MethodLabel as usize][SchemeLabel as usize]`.
    active_attrs: [[[KeyValue; 2]; 2]; 10],
}

impl MetricState {
    #[inline]
    fn add_active(&self, delta: i64, method: MethodLabel, scheme: SchemeLabel) {
        self.metric
            .req_active
            .add(delta, &self.active_attrs[method as usize][scheme as usize]);
    }
}

/// Tower [`Service`] wrapper that records OpenTelemetry HTTP server metrics.
#[derive(Clone)]
pub struct HttpMetrics<S> {
    pub(crate) state: Arc<MetricState>,
    service: S,
}

/// Tower [`Layer`] that wraps services with [`HttpMetrics`] for recording HTTP server metrics.
#[derive(Clone)]
pub struct HttpMetricsLayer {
    pub(crate) state: Arc<MetricState>,
}

// as https://github.com/open-telemetry/semantic-conventions/blob/main/docs/http/http-metrics.md#metric-httpserverrequestduration spec
// This metric SHOULD be specified with ExplicitBucketBoundaries of [ 0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10 ].
// the unit of the buckets is second
const HTTP_REQ_DURATION_HISTOGRAM_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

const KB: f64 = 1024.0;
const MB: f64 = 1024.0 * KB;

const HTTP_REQ_SIZE_HISTOGRAM_BUCKETS: &[f64] = &[
    1.0 * KB,   // 1 KB
    2.0 * KB,   // 2 KB
    5.0 * KB,   // 5 KB
    10.0 * KB,  // 10 KB
    100.0 * KB, // 100 KB
    500.0 * KB, // 500 KB
    1.0 * MB,   // 1 MB
    2.5 * MB,   // 2 MB
    5.0 * MB,   // 5 MB
    10.0 * MB,  // 10 MB
];

/// `error.type` for an inner service `Err`. The semconv fallback value: stable across
/// toolchains, unlike `std::any::type_name`, and the error type is not known in general
/// (e.g. tower's `BoxError`).
const ERROR_TYPE_OTHER: &str = "_OTHER";

const X_FORWARDED_PROTO: http::HeaderName = http::HeaderName::from_static("x-forwarded-proto");
const X_FORWARDED_PROTOCOL: http::HeaderName = http::HeaderName::from_static("x-forwarded-protocol");
const X_FORWARDED_SSL: http::HeaderName = http::HeaderName::from_static("x-forwarded-ssl");
const X_URL_SCHEME: http::HeaderName = http::HeaderName::from_static("x-url-scheme");

/// Compact 1-byte representation of the normalized OTel `http.request.method` label.
///
/// Per the OTel spec, methods not in the well-known set MUST be reported as `_OTHER`
/// so clients cannot inflate the `http.request.method` label cardinality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum MethodLabel {
    Get = 0,
    Post = 1,
    Put = 2,
    Delete = 3,
    Head = 4,
    Options = 5,
    Connect = 6,
    Patch = 7,
    Trace = 8,
    Other = 9,
}

impl MethodLabel {
    const ALL: [Self; 10] = [
        Self::Get,
        Self::Post,
        Self::Put,
        Self::Delete,
        Self::Head,
        Self::Options,
        Self::Connect,
        Self::Patch,
        Self::Trace,
        Self::Other,
    ];

    #[inline]
    fn from_http(method: &http::Method) -> Self {
        match *method {
            http::Method::GET => Self::Get,
            http::Method::POST => Self::Post,
            http::Method::PUT => Self::Put,
            http::Method::DELETE => Self::Delete,
            http::Method::HEAD => Self::Head,
            http::Method::OPTIONS => Self::Options,
            http::Method::CONNECT => Self::Connect,
            http::Method::PATCH => Self::Patch,
            http::Method::TRACE => Self::Trace,
            _ => Self::Other,
        }
    }

    #[inline]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Connect => "CONNECT",
            Self::Patch => "PATCH",
            Self::Trace => "TRACE",
            Self::Other => "_OTHER",
        }
    }
}

/// Compact 1-byte representation of the `url.scheme` label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum SchemeLabel {
    Http = 0,
    Https = 1,
}

impl SchemeLabel {
    #[inline]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

fn build_active_attrs() -> [[[KeyValue; 2]; 2]; 10] {
    std::array::from_fn(|m| {
        let method = MethodLabel::ALL[m].as_str();
        [
            [
                KeyValue::new(HTTP_REQUEST_METHOD, method),
                KeyValue::new(URL_SCHEME, SchemeLabel::Http.as_str()),
            ],
            [
                KeyValue::new(HTTP_REQUEST_METHOD, method),
                KeyValue::new(URL_SCHEME, SchemeLabel::Https.as_str()),
            ],
        ]
    })
}

const ROUTE_CACHE_SETS: usize = 64;
const MAX_CACHED_ROUTE_LEN: usize = 512;

struct RouteCache {
    sets: [[Option<Arc<str>>; 2]; ROUTE_CACHE_SETS],
}

impl RouteCache {
    const fn new() -> Self {
        Self {
            sets: [const { [None, None] }; ROUTE_CACHE_SETS],
        }
    }

    #[inline]
    fn intern(&mut self, s: &str) -> Arc<str> {
        let idx = hash_str(s) & (ROUTE_CACHE_SETS - 1);
        let set = &mut self.sets[idx];
        if let Some(a) = &set[0] {
            if a.as_ref() == s {
                return Arc::clone(a);
            }
        }
        if let Some(b) = &set[1] {
            if b.as_ref() == s {
                let arc = Arc::clone(b);
                set.swap(0, 1);
                return arc;
            }
        }
        let arc: Arc<str> = Arc::from(s);
        set[1] = set[0].take();
        set[0] = Some(Arc::clone(&arc));
        arc
    }
}

#[inline]
fn hash_str(s: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h ^ (h >> 32)) as usize
}

thread_local! {
    static ROUTE_CACHE: RefCell<RouteCache> = const { RefCell::new(RouteCache::new()) };
}

#[inline]
fn intern_route(matched_path: Option<&str>) -> Option<Arc<str>> {
    let s = matched_path?;
    if s.is_empty() {
        return None;
    }
    if s.len() > MAX_CACHED_ROUTE_LEN {
        return Some(Arc::from(s));
    }
    Some(ROUTE_CACHE.with(|cache| cache.borrow_mut().intern(s)))
}

/// Callback that maps a request's host identifier to the `server.address` label value.
///
/// See [`HttpMetricsLayerBuilder::with_server_address_fn`].
type ServerAddressFn = Arc<dyn Fn(&str) -> Option<Arc<str>> + Send + Sync>;

/// Where the `server.address` label value comes from.
#[derive(Clone, Default)]
enum ServerAddressSource {
    /// Attribute omitted: the client-controlled `Host` header is not trusted by default.
    #[default]
    Unknown,
    /// A configured server name, the semconv "primary server name of the matched virtual host".
    Fixed(Arc<str>),
    /// The request's host identifier passed through a user allow-list / normalizer.
    Mapped(ServerAddressFn),
}

impl ServerAddressSource {
    #[inline]
    fn resolve<B>(&self, req: &Request<B>) -> Option<Arc<str>> {
        match self {
            Self::Unknown => None,
            Self::Fixed(name) => Some(Arc::clone(name)),
            Self::Mapped(f) => request_host(req).and_then(|host| f(host)),
        }
    }
}

/// Returns the host identifier of the request without port, following the semconv order for
/// `server.address`: the request target authority (absolute-form, or the HTTP/2 `:authority`
/// pseudo-header, which hyper places in the URI), then the `Host` header.
///
/// IPv6 literals are returned without brackets (`[::1]:8080` -> `::1`).
#[inline]
fn request_host<B>(req: &Request<B>) -> Option<&str> {
    let host = match req.uri().host() {
        Some(host) => host,
        None => strip_port(req.headers().get(http::header::HOST)?.to_str().ok()?),
    };
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Strips an optional `:port` suffix from a `Host` header value, keeping IPv6 brackets.
#[inline]
fn strip_port(authority: &str) -> &str {
    if authority.starts_with('[') {
        return match authority.find(']') {
            Some(end) => &authority[..=end],
            None => authority,
        };
    }
    match authority.rsplit_once(':') {
        // A host part that still contains ':' is an unbracketed IPv6 literal, not `host:port`.
        Some((host, port)) if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

#[inline]
fn detect_scheme(is_tls: bool, headers: &http::HeaderMap) -> SchemeLabel {
    // for scheme, see github.com/labstack/echo/v4@v4.11.1/context.go
    // we can not use req.uri().scheme() since for non-absolute uri, it is always None
    if is_tls {
        return SchemeLabel::Https;
    }
    if headers.is_empty() {
        return SchemeLabel::Http;
    }
    let forwarded = headers
        .get(&X_FORWARDED_PROTO)
        .and_then(|v| v.to_str().ok())
        .or_else(|| headers.get(&X_FORWARDED_PROTOCOL).and_then(|v| v.to_str().ok()));
    match forwarded {
        Some(s) if s.eq_ignore_ascii_case("https") => SchemeLabel::Https,
        Some(_) => SchemeLabel::Http,
        None => {
            if headers.get(&X_FORWARDED_SSL).and_then(|v| v.to_str().ok()) == Some("on") {
                SchemeLabel::Https
            } else {
                match headers.get(&X_URL_SCHEME).and_then(|v| v.to_str().ok()) {
                    Some(s) if s.eq_ignore_ascii_case("https") => SchemeLabel::Https,
                    Some(_) | None => SchemeLabel::Http,
                }
            }
        }
    }
}

/// A helper that instructs the metrics layer to ignore
/// certain paths.
///
/// The [HttpMetricsLayerBuilder] uses this helper during the
/// construction of the [HttpMetricsLayer] that will be called
/// by Axum / Hyper / Tower when a request comes in.
#[derive(Clone)]
pub struct PathSkipper {
    skip: Arc<dyn Fn(&str) -> bool + 'static + Send + Sync>,
}

impl PathSkipper {
    /// Returns a [PathSkipper] that skips recording metrics
    /// for requests whose path, when passed to `fn`, returns
    /// `true`.
    ///
    /// Only static functions are accepted -- callables such
    /// as closures that capture their surrounding context will
    /// not work here.  For a variant that works, consult the
    /// [PathSkipper::new_with_fn] method.
    pub fn new(skip: fn(&str) -> bool) -> Self {
        Self { skip: Arc::new(skip) }
    }

    /// Dynamic variant of [PathSkipper::new].
    ///
    /// This variant requires the callable to be wrapped in an
    /// [Arc] but, in exchange for this requirement, the caller
    /// can use closures that capture variables from their context.
    ///
    /// The callable argument *must be thread-safe*.  You, as
    /// the implementor and user of this code, have that
    /// responsibility.
    pub fn new_with_fn(skip: Arc<dyn Fn(&str) -> bool + 'static + Send + Sync>) -> Self {
        Self { skip }
    }
}

impl Default for PathSkipper {
    /// Returns a `PathSkipper` that skips any path which
    /// starts with `/favicon.ico``.
    ///
    /// This is the default implementation used when
    /// building an HttpMetricsLayerBuilder from scratch.
    fn default() -> Self {
        Self::new(|s| s.starts_with("/favicon.ico"))
    }
}

/// Builder for constructing an [`HttpMetricsLayer`] with custom configuration.
#[derive(Clone, Default)]
pub struct HttpMetricsLayerBuilder {
    skipper: PathSkipper,
    is_tls: bool,
    server_address: ServerAddressSource,
    duration_buckets: Option<Vec<f64>>,
    size_buckets: Option<Vec<f64>>,
    provider: Option<Arc<dyn opentelemetry::metrics::MeterProvider + Send + Sync>>,
}

impl HttpMetricsLayerBuilder {
    pub fn new() -> Self {
        HttpMetricsLayerBuilder::default()
    }

    /// Set a custom [`PathSkipper`] to skip recording metrics for certain paths.
    pub fn with_skipper(mut self, skipper: PathSkipper) -> Self {
        self.skipper = skipper;
        self
    }

    /// Set custom histogram bucket boundaries for request duration (in seconds).
    pub fn with_duration_buckets(mut self, buckets: Vec<f64>) -> Self {
        self.duration_buckets = Some(buckets);
        self
    }

    /// Set custom histogram bucket boundaries for request/response body size (in bytes).
    pub fn with_size_buckets(mut self, buckets: Vec<f64>) -> Self {
        self.size_buckets = Some(buckets);
        self
    }

    /// Set whether the server terminates TLS directly (without a reverse proxy).
    /// When `true`, `url.scheme` is always `"https"`, skipping forwarded header detection.
    pub fn with_tls(mut self, is_tls: bool) -> Self {
        self.is_tls = is_tls;
        self
    }

    /// Report `name` as `server.address` for every request.
    ///
    /// This is the OTel semconv "primary server name of the matched virtual host" and the
    /// recommended setting for a service that serves a single host name.
    ///
    /// By default `server.address` is omitted (it is Opt-In in the HTTP semantic conventions):
    /// the `Host` header is chosen by the client,
    /// so recording it verbatim would let any client create an unbounded number of time series.
    pub fn with_server_address(mut self, name: impl Into<String>) -> Self {
        self.server_address = ServerAddressSource::Fixed(Arc::from(name.into()));
        self
    }

    /// Derive `server.address` from the request's host identifier through `f`.
    ///
    /// `f` receives the host without port, taken from the request target authority
    /// (absolute-form, or the HTTP/2 `:authority`) or else the `Host` header; IPv6 literals
    /// come without brackets. Return the label value to record, or `None` to omit `server.address`.
    ///
    /// The host is client-controlled, so `f` should map it onto a bounded set of values,
    /// for example an allow-list. Returning a clone of a pre-built [`Arc<str>`] avoids a
    /// per-request allocation:
    ///
    /// ```
    /// use std::sync::Arc;
    /// use axum_otel_metrics::HttpMetricsLayerBuilder;
    ///
    /// let allowed: Vec<Arc<str>> = vec![Arc::from("api.example.com"), Arc::from("www.example.com")];
    /// let metrics = HttpMetricsLayerBuilder::new()
    ///     .with_server_address_fn(move |host| {
    ///         allowed.iter().find(|a| a.eq_ignore_ascii_case(host)).cloned()
    ///     })
    ///     .build();
    /// ```
    pub fn with_server_address_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&str) -> Option<Arc<str>> + Send + Sync + 'static,
    {
        self.server_address = ServerAddressSource::Mapped(Arc::new(f));
        self
    }

    /// Set a custom [`MeterProvider`](opentelemetry::metrics::MeterProvider). Defaults to the global provider.
    pub fn with_provider<P>(mut self, provider: P) -> Self
    where
        P: opentelemetry::metrics::MeterProvider + Send + Sync + 'static,
    {
        self.provider = Some(Arc::new(provider));
        self
    }

    /// Build the [`HttpMetricsLayer`] with the configured settings.
    pub fn build(self) -> HttpMetricsLayer {
        let provider = self.provider.unwrap_or_else(|| global::meter_provider());

        let meter = provider.meter_with_scope(
            opentelemetry::InstrumentationScope::builder(env!("CARGO_PKG_NAME"))
                .with_version(env!("CARGO_PKG_VERSION"))
                .build(),
        );

        let duration_buckets = self
            .duration_buckets
            .unwrap_or_else(|| HTTP_REQ_DURATION_HISTOGRAM_BUCKETS.to_vec());

        let size_buckets = self.size_buckets.unwrap_or_else(|| HTTP_REQ_SIZE_HISTOGRAM_BUCKETS.to_vec());

        let req_duration = meter
            .f64_histogram(HTTP_SERVER_REQUEST_DURATION)
            .with_unit("s")
            .with_description("Duration of HTTP server requests.")
            .with_boundaries(duration_buckets)
            .build();

        let req_size = meter
            .u64_histogram(HTTP_SERVER_REQUEST_BODY_SIZE)
            .with_unit("By")
            .with_description("Size of HTTP server request bodies.")
            .with_boundaries(size_buckets.clone())
            .build();

        let res_size = meter
            .u64_histogram(HTTP_SERVER_RESPONSE_BODY_SIZE)
            .with_unit("By")
            .with_description("Size of HTTP server response bodies.")
            .with_boundaries(size_buckets)
            .build();

        // no u64_up_down_counter because up_down_counter maybe < 0 since it allow negative values
        let req_active = meter
            .i64_up_down_counter(HTTP_SERVER_ACTIVE_REQUESTS)
            .with_unit("{request}")
            .with_description("Number of active HTTP server requests.")
            .build();

        let meter_state = MetricState {
            metric: Metric {
                req_duration,
                req_body_size: req_size,
                res_body_size: res_size,
                req_active,
            },
            skipper: self.skipper,
            is_tls: self.is_tls,
            server_address: self.server_address,
            active_attrs: build_active_attrs(),
        };

        HttpMetricsLayer {
            state: Arc::new(meter_state),
        }
    }
}

impl<S> Layer<S> for HttpMetricsLayer {
    type Service = HttpMetrics<S>;

    fn layer(&self, service: S) -> Self::Service {
        HttpMetrics {
            state: self.state.clone(),
            service,
        }
    }
}

/// RAII token that balances the `+1` on `http.server.active_requests` with `-1` when dropped.
///
/// Moving this guard from [`InFlightRequest`] to [`BodyMetrics`] transfers ownership across the
/// response head boundary without an extra increment/decrement pair, while ensuring cancellation,
/// errors, client disconnects, or panics at any point can never leak or double-decrement.
struct ActiveRequestGuard {
    state: Arc<MetricState>,
    method: MethodLabel,
    scheme: SchemeLabel,
}

impl Drop for ActiveRequestGuard {
    #[inline]
    fn drop(&mut self) {
        self.state.add_active(-1, self.method, self.scheme);
    }
}

struct InFlightRequest {
    guard: ActiveRequestGuard,
    start: Instant,
    path: Option<Arc<str>>,
    host: Option<Arc<str>>,
    req_body_size: RequestBodySize,
}

/// How `http.server.request.body.size` is obtained for one request.
enum RequestBodySize {
    /// From `Content-Length`, or 0 for a body that is already at end of stream.
    Known(u64),
    /// No `Content-Length`: bytes the inner service read through [`RequestBody`] by the time
    /// the request is recorded (response end or error). Unread bytes are not counted.
    Counted(Arc<AtomicU64>),
}

impl RequestBodySize {
    #[inline]
    fn get(&self) -> u64 {
        match self {
            Self::Known(n) => *n,
            Self::Counted(counter) => counter.load(Ordering::Relaxed),
        }
    }
}

impl InFlightRequest {
    /// Takes the `http.route` and `server.address` label values, leaving `None` behind
    /// so a request can never be recorded twice with the interned values.
    ///
    /// `server.address` is Opt-In for HTTP server metrics, so it is `None` (attribute omitted)
    /// unless a source is configured and resolves for this request.
    #[inline]
    fn take_route_and_host(&mut self) -> (Value, Option<Value>) {
        let route_val = match self.path.take() {
            Some(p) => Value::from(p),
            None => Value::from(""),
        };
        (route_val, self.host.take().map(Value::from))
    }

    /// Records a request whose inner service returned `Err` before producing a response.
    ///
    /// Per the OTel HTTP semantic conventions, `http.response.status_code` is omitted because
    /// no response was sent, and `error.type` is `_OTHER`. Only
    /// `http.server.request.duration` and `http.server.request.body.size` are recorded:
    /// there is no response body to measure.
    #[inline(never)]
    fn record_error(mut self, error_type: &'static str) {
        let latency = self.start.elapsed().as_secs_f64();
        let (route_val, host_val) = self.take_route_and_host();

        let req_body_size = self.req_body_size.get();
        let metric = &self.guard.state.metric;
        let record = |labels: &[KeyValue]| {
            metric.req_body_size.record(req_body_size, labels);
            metric.req_duration.record(latency, labels);
        };

        // Keys sorted lexicographically, see `BodyMetrics::record`.
        let error = KeyValue::new(ERROR_TYPE, error_type);
        let method = KeyValue::new(HTTP_REQUEST_METHOD, self.guard.method.as_str());
        let route = KeyValue::new(HTTP_ROUTE, route_val);
        let scheme = KeyValue::new(URL_SCHEME, self.guard.scheme.as_str());
        match host_val {
            Some(host) => record(&[error, method, route, KeyValue::new(SERVER_ADDRESS, host), scheme]),
            None => record(&[error, method, route, scheme]),
        }
        // `self.guard` drops here, decrementing `req_active` by -1.
    }
}

struct BodyMetrics {
    req: InFlightRequest,
    res_body_size: u64,
    status: u16,
}

impl BodyMetrics {
    #[inline(never)]
    fn record(&mut self) {
        let req = &mut self.req;
        let latency = req.start.elapsed().as_secs_f64();
        let (route_val, host_val) = req.take_route_and_host();

        let req_body_size = req.req_body_size.get();
        let res_body_size = self.res_body_size;
        let metric = &req.guard.state.metric;
        let record = |labels: &[KeyValue]| {
            metric.req_body_size.record(req_body_size, labels);
            metric.res_body_size.record(res_body_size, labels);
            metric.req_duration.record(latency, labels);
        };

        // Keep keys sorted lexicographically so opentelemetry_sdk's ValueMap
        // stores a single entry per series instead of duplicating unsorted + sorted keys.
        let method = KeyValue::new(HTTP_REQUEST_METHOD, req.guard.method.as_str());
        let status = KeyValue::new(HTTP_RESPONSE_STATUS_CODE, i64::from(self.status));
        let route = KeyValue::new(HTTP_ROUTE, route_val);
        let scheme = KeyValue::new(URL_SCHEME, req.guard.scheme.as_str());
        match host_val {
            // server.address: Name of the local HTTP server that received the request.
            // Determined by using the first of the following that applies
            //
            // 1. The primary server name of the matched virtual host. MUST only include host identifier.
            // 2. Host identifier of the request target if it's sent in absolute-form.
            // 3. Host identifier of the Host header
            Some(host) => record(&[method, status, route, KeyValue::new(SERVER_ADDRESS, host), scheme]),
            None => record(&[method, status, route, scheme]),
        }
    }
}

impl Drop for BodyMetrics {
    #[inline]
    fn drop(&mut self) {
        self.record();
        // `self.req.guard` drops right after `drop` returns, decrementing `req_active` by -1.
    }
}

pin_project! {
    /// Response future for [`HttpMetrics`] Service.
    pub struct ResponseFuture<F> {
        #[pin]
        inner: F,
        inflight: Option<InFlightRequest>,
    }
}

impl<F: fmt::Debug> fmt::Debug for ResponseFuture<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseFuture")
            .field("inner", &self.inner)
            .field("tracked", &self.inflight.is_some())
            .finish()
    }
}

pin_project! {
    /// Response body wrapper for [`HttpMetrics`] that counts streamed response bytes
    /// and records HTTP server metrics once the body finishes, errors, or is dropped.
    pub struct ResponseBody<B> {
        #[pin]
        inner: B,
        metrics: Option<BodyMetrics>,
    }
}

impl<B: fmt::Debug> fmt::Debug for ResponseBody<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseBody")
            .field("inner", &self.inner)
            .field("tracked", &self.metrics.is_some())
            .finish()
    }
}

impl<B: HttpBody> HttpBody for ResponseBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    #[inline]
    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        if this.metrics.is_none() {
            return this.inner.poll_frame(cx);
        }

        let poll = ready!(this.inner.as_mut().poll_frame(cx));

        if let Some(metrics) = this.metrics.as_mut() {
            match &poll {
                Some(Ok(frame)) => {
                    let is_end = if let Some(data) = frame.data_ref() {
                        metrics.res_body_size = metrics.res_body_size.saturating_add(data.remaining() as u64);
                        this.inner.is_end_stream()
                    } else {
                        frame.is_trailers() || this.inner.is_end_stream()
                    };
                    if is_end {
                        let _ = this.metrics.take();
                    }
                }
                Some(Err(_)) | None => {
                    let _ = this.metrics.take();
                }
            }
        }

        Ready(poll)
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

pin_project! {
    /// Request body wrapper that counts the bytes the inner service reads, used only when the
    /// request carries no `Content-Length` and is not already at end of stream (e.g. chunked
    /// uploads). It is erased into [`axum::body::Body`] before reaching the inner service.
    struct RequestBody<B> {
        #[pin]
        inner: B,
        counter: Arc<AtomicU64>,
    }
}

impl<B: HttpBody> HttpBody for RequestBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    #[inline]
    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        let poll = ready!(this.inner.poll_frame(cx));
        if let Some(Ok(frame)) = &poll {
            if let Some(data) = frame.data_ref() {
                this.counter.fetch_add(data.remaining() as u64, Ordering::Relaxed);
            }
        }
        Ready(poll)
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The inner service receives a plain [`axum::body::Body`], so axum `from_fn` middleware,
/// `Route` and `service_fn(|req: Request<Body>| ..)` fit under the layer unchanged.
/// [`Body::new`] on a body that already is a `Body` is a downcast without allocation; only a
/// request that needs byte counting is wrapped (and boxed) once.
impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for HttpMetrics<S>
where
    S: Service<Request<Body>, Response = Response<ResBody>>,
    ReqBody: HttpBody<Data = Bytes> + Send + 'static,
    ReqBody::Error: Into<axum::BoxError>,
    ResBody: HttpBody,
{
    type Response = Response<ResponseBody<ResBody>>;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        let matched_path = req.extensions().get::<MatchedPath>().map(MatchedPath::as_str);
        if (self.state.skipper.skip)(matched_path.unwrap_or("")) {
            return ResponseFuture {
                inner: self.service.call(req.map(Body::new)),
                inflight: None,
            };
        }

        let scheme = detect_scheme(self.state.is_tls, req.headers());
        let method = MethodLabel::from_http(req.method());
        let path = intern_route(matched_path);
        let host = self.state.server_address.resolve(&req);
        // `Content-Length` is free to read and exact (hyper rejects bodies that disagree with it).
        // Only without it is the body wrapped with a shared counter, e.g. chunked uploads.
        let (req_body_size, req) = match content_length(&req) {
            Some(len) => (RequestBodySize::Known(len), req.map(Body::new)),
            None if req.body().is_end_stream() => (RequestBodySize::Known(0), req.map(Body::new)),
            None => {
                let counter = Arc::new(AtomicU64::new(0));
                let size = RequestBodySize::Counted(Arc::clone(&counter));
                (size, req.map(|inner| Body::new(RequestBody { inner, counter })))
            }
        };
        let start = Instant::now();

        let inner = self.service.call(req);

        // ref https://github.com/open-telemetry/semantic-conventions/blob/main/docs/http/http-metrics.md#metric-httpserveractive_requests
        // http.request.method and url.scheme is required
        //
        // Incremented only after the inner `call` succeeded, so a panic there cannot
        // leak a `+1`; every other exit path is balanced by `ActiveRequestGuard::drop`.
        self.state.add_active(1, method, scheme);

        let guard = ActiveRequestGuard {
            state: Arc::clone(&self.state),
            method,
            scheme,
        };

        ResponseFuture {
            inner,
            inflight: Some(InFlightRequest {
                guard,
                start,
                path,
                host,
                req_body_size,
            }),
        }
    }
}

#[inline]
fn content_length<T>(req: &Request<T>) -> Option<u64> {
    req.headers()
        .get(http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()
}

impl<F, B: HttpBody, E> Future for ResponseFuture<F>
where
    F: Future<Output = Result<Response<B>, E>>,
{
    type Output = Result<Response<ResponseBody<B>>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let result = ready!(this.inner.poll(cx));

        let response = match result {
            Ok(response) => response,
            Err(err) => {
                // Records duration with `error.type`; dropping the guard decrements active_requests.
                if let Some(inflight) = this.inflight.take() {
                    inflight.record_error(ERROR_TYPE_OTHER);
                }
                return Ready(Err(err));
            }
        };

        let metrics = match this.inflight.take() {
            None => None,
            Some(req) => {
                let body_metrics = BodyMetrics {
                    req,
                    res_body_size: 0,
                    status: response.status().as_u16(),
                };
                if response.body().is_end_stream() {
                    drop(body_metrics);
                    None
                } else {
                    Some(body_metrics)
                }
            }
        };

        Ready(Ok(response.map(|inner| ResponseBody { inner, metrics })))
    }
}

#[cfg(test)]
mod tests {
    use crate::HttpMetricsLayerBuilder;
    use axum::routing::get;
    use axum::Router;
    use axum_test::TestServer;
    use opentelemetry::{global, Context, KeyValue};
    use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
    use std::sync::Arc;

    fn create_test_provider() -> SdkMeterProvider {
        let exporter = opentelemetry_otlp::MetricExporter::builder()
            .with_http()
            .with_temporality(Temporality::default())
            .build()
            .unwrap();

        let reader = PeriodicReader::builder(exporter)
            .with_interval(std::time::Duration::from_secs(30))
            .build();

        SdkMeterProvider::builder().with_reader(reader).build()
    }

    #[tokio::test]
    async fn test_otlp_exporter() {
        let _cx = Context::current();

        let provider = create_test_provider();

        // init the global meter provider
        global::set_meter_provider(provider.clone());

        let meter = global::meter("my-app");

        // Use two instruments
        let counter = meter.u64_counter("a.counter").with_description("Counts things").build();
        let recorder = meter.u64_histogram("a.histogram").with_description("Records values").build();

        counter.add(100, &[KeyValue::new("key", "value")]);
        recorder.record(100, &[KeyValue::new("key", "value")]);

        // In test environment, OTLP exporter may fail to flush without real endpoint
        let _ = provider.force_flush();
        let _ = provider.shutdown();
    }

    #[tokio::test]
    async fn test_builder_with_arced_skipper() {
        let provider = create_test_provider();

        let metrics = HttpMetricsLayerBuilder::new()
            .with_skipper(crate::PathSkipper::new_with_fn(Arc::new(|s: &str| s.starts_with("/skip"))))
            .with_provider(provider.clone())
            .build();

        let app: Router = Router::new()
            .route("/skip", get(|| async { "skip this handler" }))
            .route("/record", get(|| async { "record this handler" }))
            // add the metrics middleware
            .layer(metrics);

        // Create test server
        let server = TestServer::new(app);

        // Make a test request
        let response = server.get("/skip").await;
        assert_eq!(response.status_code(), 200);

        let response = server.get("/record").await;
        assert_eq!(response.status_code(), 200);
        println!(
            "/record response: {:}",
            String::from_utf8(response.as_bytes().to_vec()).unwrap()
        );

        // In test environment, OTLP exporter may fail to flush without real endpoint
        let _ = provider.force_flush();
        let _ = provider.shutdown();
    }

    #[tokio::test]
    async fn test_custom_buckets() {
        // Custom buckets for testing
        let custom_duration_buckets = vec![0.11, 0.22, 0.33, 0.44];
        let custom_size_buckets = vec![1024.0, 4096.0, 16384.0];

        let provider = create_test_provider();

        let metrics = HttpMetricsLayerBuilder::new()
            .with_duration_buckets(custom_duration_buckets.clone())
            .with_size_buckets(custom_size_buckets.clone())
            .with_provider(provider.clone())
            .build();

        let app = Router::<()>::new().route("/test", get(|| async { "test" })).layer(metrics);

        // Create test server
        let server = TestServer::new(app);

        // Make a test request
        let response = server.get("/test").await;
        assert_eq!(response.status_code(), 200);

        // In test environment, OTLP exporter may fail to flush without real endpoint
        let _ = provider.force_flush();
        let _ = provider.shutdown();
    }

    #[tokio::test]
    async fn test_default_buckets() {
        let provider = create_test_provider();

        let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let app = Router::<()>::new().route("/test", get(|| async { "test" })).layer(metrics);

        // Create test server
        let server = TestServer::new(app);

        // Make a test request
        let response = server.get("/test").await;
        assert_eq!(response.status_code(), 200);

        // In test environment, OTLP exporter may fail to flush without real endpoint
        let _ = provider.force_flush();
        let _ = provider.shutdown();
    }

    #[tokio::test]
    async fn test_metrics_recording() {
        let provider = create_test_provider();

        let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let app = Router::<()>::new()
            .route("/test", get(|| async { "test response" }))
            .layer(metrics);

        // Create test server
        let server = TestServer::new(app);

        // Make multiple test requests to generate metrics
        for _ in 0..5 {
            let response = server.get("/test").await;
            assert_eq!(response.status_code(), 200);
        }

        // In test environment, OTLP exporter may fail to flush without real endpoint
        let _ = provider.force_flush();
        let _ = provider.shutdown();
    }

    fn create_in_memory_provider() -> (opentelemetry_sdk::metrics::InMemoryMetricExporter, SdkMeterProvider) {
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone()).build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        (exporter, provider)
    }

    #[tokio::test]
    async fn test_active_requests_not_leaked_on_cancel() {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let (exporter, provider) = create_in_memory_provider();

        let layer = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let mut svc = tower::Layer::layer(
            &layer,
            tower::service_fn(|_req: axum::http::Request<axum::body::Body>| async {
                std::future::pending::<Result<axum::http::Response<axum::body::Body>, std::convert::Infallible>>().await
            }),
        );

        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/pending")
            .body(axum::body::Body::empty())
            .unwrap();

        // Drop the in-flight future before it completes, simulating a client
        // disconnect or a timeout layer cancelling the request.
        let fut = tower::Service::call(&mut svc, req);
        drop(fut);

        provider.force_flush().unwrap();

        let metrics = exporter.get_finished_metrics().unwrap();
        let mut found = false;
        for rm in &metrics {
            for sm in rm.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == "http.server.active_requests" {
                        if let AggregatedMetrics::I64(MetricData::Sum(sum)) = m.data() {
                            for dp in sum.data_points() {
                                found = true;
                                assert_eq!(
                                    dp.value(),
                                    0,
                                    "active_requests must return to 0 when the request future is dropped"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(found, "http.server.active_requests data points not found");
    }

    #[tokio::test]
    async fn test_histogram_labels_follow_semconv() {
        use opentelemetry::Value;
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let (exporter, provider) = create_in_memory_provider();

        let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let app = Router::<()>::new().route("/test", get(|| async { "ok" })).layer(metrics);

        let server = TestServer::new(app);
        let response = server.get("/test").await;
        assert_eq!(response.status_code(), 200);

        provider.force_flush().unwrap();

        let exported = exporter.get_finished_metrics().unwrap();
        let mut found = false;
        for rm in &exported {
            for sm in rm.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == "http.server.request.duration" {
                        if let AggregatedMetrics::F64(MetricData::Histogram(hist)) = m.data() {
                            for dp in hist.data_points() {
                                found = true;
                                let attrs: Vec<_> = dp.attributes().collect();
                                let get = |key: &str| attrs.iter().find(|kv| kv.key.as_str() == key).map(|kv| kv.value.clone());
                                assert_eq!(get("http.request.method"), Some(Value::from("GET")));
                                assert_eq!(get("http.route"), Some(Value::from("/test")));
                                assert_eq!(get("url.scheme"), Some(Value::from("http")));
                                assert_eq!(get("http.response.status_code"), Some(Value::I64(200)));
                                assert_eq!(get("server.address"), None, "server.address is Opt-In and omitted by default");
                            }
                        }
                    }
                }
            }
        }
        assert!(found, "http.server.request.duration data points not found");
    }

    fn collect_latest_metrics(
        exporter: &opentelemetry_sdk::metrics::InMemoryMetricExporter,
        provider: &SdkMeterProvider,
    ) -> Vec<opentelemetry_sdk::metrics::data::ResourceMetrics> {
        exporter.reset();
        provider.force_flush().unwrap();
        exporter.get_finished_metrics().unwrap()
    }

    type Attrs = Vec<(String, opentelemetry::Value)>;

    fn active_request_values(metrics: &[opentelemetry_sdk::metrics::data::ResourceMetrics]) -> Vec<(Attrs, i64)> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let mut out = Vec::new();
        for rm in metrics {
            for sm in rm.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == "http.server.active_requests" {
                        if let AggregatedMetrics::I64(MetricData::Sum(sum)) = m.data() {
                            for dp in sum.data_points() {
                                let attrs = dp
                                    .attributes()
                                    .map(|kv| (kv.key.as_str().to_owned(), kv.value.clone()))
                                    .collect();
                                out.push((attrs, dp.value()));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn u64_histogram_points(
        metrics: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        name: &str,
    ) -> Vec<(Attrs, u64, u64)> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let mut out = Vec::new();
        for rm in metrics {
            for sm in rm.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == name {
                        if let AggregatedMetrics::U64(MetricData::Histogram(hist)) = m.data() {
                            for dp in hist.data_points() {
                                let attrs = dp
                                    .attributes()
                                    .map(|kv| (kv.key.as_str().to_owned(), kv.value.clone()))
                                    .collect();
                                out.push((attrs, dp.count(), dp.sum()));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn f64_histogram_points(
        metrics: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        name: &str,
    ) -> Vec<(Attrs, u64, f64)> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let mut out = Vec::new();
        for rm in metrics {
            for sm in rm.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == name {
                        if let AggregatedMetrics::F64(MetricData::Histogram(hist)) = m.data() {
                            for dp in hist.data_points() {
                                let attrs = dp
                                    .attributes()
                                    .map(|kv| (kv.key.as_str().to_owned(), kv.value.clone()))
                                    .collect();
                                out.push((attrs, dp.count(), dp.sum()));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    #[tokio::test]
    async fn test_streamed_response_duration_and_size() {
        use axum::body::{Body, Bytes};
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::ReceiverStream;

        let (exporter, provider) = create_in_memory_provider();
        let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let app = Router::<()>::new()
            .route(
                "/stream",
                get(|| async {
                    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _ = tx.send(Ok(Bytes::from_static(b"hello "))).await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _ = tx.send(Ok(Bytes::from_static(b"world!"))).await;
                    });
                    Body::from_stream(ReceiverStream::new(rx))
                }),
            )
            .layer(metrics);

        let server = TestServer::new(app);
        let response = server.get("/stream").await;
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.text(), "hello world!");

        let exported = collect_latest_metrics(&exporter, &provider);

        let active = active_request_values(&exported);
        assert!(!active.is_empty());
        for (_, val) in &active {
            assert_eq!(*val, 0, "active_requests must return to 0 after stream completes");
        }

        let durations = f64_histogram_points(&exported, "http.server.request.duration");
        assert_eq!(durations.len(), 1);
        assert_eq!(durations[0].1, 1);
        assert!(
            durations[0].2 >= 0.09,
            "streamed request duration should include body streaming time (>= 90ms), got {:.6}s",
            durations[0].2
        );

        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        assert_eq!(res_sizes.len(), 1);
        assert_eq!(res_sizes[0].1, 1);
        assert_eq!(
            res_sizes[0].2, 12,
            "streamed response body size should count actual yielded bytes"
        );
    }

    #[tokio::test]
    async fn test_active_requests_during_stream_and_client_disconnect() {
        use axum::body::Bytes;
        use http_body_util::{BodyExt, Channel};
        use std::convert::Infallible;

        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let (tx, body) = Channel::<Bytes, Infallible>::new(4);
        let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
        let body_slot_svc = Arc::clone(&body_slot);

        let mut svc = tower::Layer::layer(
            &layer,
            tower::service_fn(move |_req: axum::http::Request<axum::body::Body>| {
                let body = body_slot_svc.lock().unwrap().take().unwrap();
                async move { Ok::<_, Infallible>(axum::http::Response::new(body)) }
            }),
        );

        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/sse")
            .body(axum::body::Body::empty())
            .unwrap();

        let mut res = tower::Service::call(&mut svc, req).await.unwrap();

        // Response head has been returned, but the body stream is still open.
        let exported = collect_latest_metrics(&exporter, &provider);
        let active = active_request_values(&exported);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1, 1, "active_requests must stay 1 while response body is streaming");
        assert!(
            f64_histogram_points(&exported, "http.server.request.duration").is_empty(),
            "duration must not be recorded before body finishes"
        );
        assert!(
            u64_histogram_points(&exported, "http.server.response.body.size").is_empty(),
            "response body size must not be recorded before body finishes"
        );

        // Stream one chunk and keep the stream open.
        let mut tx = tx;
        tx.send_data(Bytes::from_static(b"chunk1")).await.unwrap();
        let frame = res.body_mut().frame().await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap(), Bytes::from_static(b"chunk1"));

        let exported = collect_latest_metrics(&exporter, &provider);
        let active = active_request_values(&exported);
        assert_eq!(active[0].1, 1, "active_requests must remain 1 mid-stream");
        assert!(f64_histogram_points(&exported, "http.server.request.duration").is_empty());

        // Simulate client disconnect: drop response body while sender is still open.
        drop(res);

        let exported = collect_latest_metrics(&exporter, &provider);
        let active = active_request_values(&exported);
        assert_eq!(active[0].1, 0, "active_requests must decrement to 0 on mid-stream drop");

        let durations = f64_histogram_points(&exported, "http.server.request.duration");
        assert_eq!(durations.len(), 1);
        assert_eq!(durations[0].1, 1);

        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        assert_eq!(res_sizes.len(), 1);
        assert_eq!(res_sizes[0].1, 1);
        assert_eq!(res_sizes[0].2, 6, "partial bytes sent before disconnect must be recorded");

        drop(tx);
    }

    #[tokio::test]
    async fn test_streamed_response_error_records_partial_bytes_once() {
        use axum::body::Bytes;
        use http_body_util::{BodyExt, Channel};
        use std::convert::Infallible;

        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let (mut tx, body) = Channel::<Bytes, std::io::Error>::new(4);
        let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
        let body_slot_svc = Arc::clone(&body_slot);

        let mut svc = tower::Layer::layer(
            &layer,
            tower::service_fn(move |_req: axum::http::Request<axum::body::Body>| {
                let body = body_slot_svc.lock().unwrap().take().unwrap();
                async move { Ok::<_, Infallible>(axum::http::Response::new(body)) }
            }),
        );

        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/err-stream")
            .body(axum::body::Body::empty())
            .unwrap();

        let mut res = tower::Service::call(&mut svc, req).await.unwrap();

        tx.send_data(Bytes::from_static(b"abcde")).await.unwrap();
        let frame = res.body_mut().frame().await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap(), Bytes::from_static(b"abcde"));

        tx.abort(std::io::Error::other("stream error"));
        let err = res.body_mut().frame().await.unwrap().unwrap_err();
        assert_eq!(err.to_string(), "stream error");

        // Recorded immediately on stream error, even before dropping `res`.
        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        assert_eq!(res_sizes[0].1, 1);
        assert_eq!(res_sizes[0].2, 5);
        assert_eq!(f64_histogram_points(&exported, "http.server.request.duration")[0].1, 1);

        // Dropping `res` after error must NOT double-record or double-decrement.
        drop(res);
        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        assert_eq!(res_sizes[0].1, 1);
        assert_eq!(res_sizes[0].2, 5);
        assert_eq!(f64_histogram_points(&exported, "http.server.request.duration")[0].1, 1);
    }

    #[tokio::test]
    async fn test_empty_full_head_and_trailers_responses() {
        use axum::body::Bytes;
        use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
        use http_body_util::{BodyExt, Channel};
        use std::convert::Infallible;

        // 1. Empty 204, Full body (Content-Length preserved), and HEAD request (0 body bytes sent).
        let (exporter, provider) = create_in_memory_provider();
        let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        let app = Router::<()>::new()
            .route("/empty", get(|| async { StatusCode::NO_CONTENT }))
            .route("/full", get(|| async { "hello full body" }))
            .layer(metrics);

        let server = TestServer::new(app);

        let res_empty = server.get("/empty").await;
        assert_eq!(res_empty.status_code(), 204);

        let res_full = server.get("/full").await;
        assert_eq!(res_full.status_code(), 200);
        assert_eq!(res_full.header("content-length"), "15");
        assert_eq!(res_full.text(), "hello full body");

        let res_head = server.method(Method::HEAD, "/full").await;
        assert_eq!(res_head.status_code(), 200);
        assert_eq!(res_head.header("content-length"), "15");
        assert!(res_head.as_bytes().is_empty());

        let exported = collect_latest_metrics(&exporter, &provider);
        for (_, val) in active_request_values(&exported) {
            assert_eq!(val, 0);
        }

        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        let find_size = |method: &'static str, route: &'static str| {
            res_sizes
                .iter()
                .find(|(attrs, _, _)| {
                    attrs
                        .iter()
                        .any(|(k, v)| k == "http.request.method" && *v == opentelemetry::Value::from(method))
                        && attrs
                            .iter()
                            .any(|(k, v)| k == "http.route" && *v == opentelemetry::Value::from(route))
                })
                .map(|(_, count, sum)| (*count, *sum))
        };
        assert_eq!(find_size("GET", "/empty"), Some((1, 0)));
        assert_eq!(find_size("GET", "/full"), Some((1, 15)));
        assert_eq!(find_size("HEAD", "/full"), Some((1, 0)));

        // 2. Response with HTTP trailers frame.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();
        let (mut tx, body) = Channel::<Bytes, Infallible>::new(4);
        let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
        let body_slot_svc = Arc::clone(&body_slot);

        let mut svc = tower::Layer::layer(
            &layer,
            tower::service_fn(move |_req: axum::http::Request<axum::body::Body>| {
                let body = body_slot_svc.lock().unwrap().take().unwrap();
                async move { Ok::<_, Infallible>(axum::http::Response::new(body)) }
            }),
        );

        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/grpc")
            .body(axum::body::Body::empty())
            .unwrap();
        let mut res = tower::Service::call(&mut svc, req).await.unwrap();

        tx.send_data(Bytes::from_static(b"body")).await.unwrap();
        let data_frame = res.body_mut().frame().await.unwrap().unwrap();
        assert_eq!(data_frame.into_data().unwrap(), Bytes::from_static(b"body"));
        assert_eq!(active_request_values(&collect_latest_metrics(&exporter, &provider))[0].1, 1);

        let mut trailers = HeaderMap::new();
        trailers.insert(HeaderName::from_static("x-checksum"), HeaderValue::from_static("ok"));
        tx.send_trailers(trailers).await.unwrap();
        drop(tx);

        let trailer_frame = res.body_mut().frame().await.unwrap().unwrap();
        assert!(trailer_frame.is_trailers());

        // Finalized immediately when the trailers frame was yielded.
        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        assert_eq!(res_sizes[0].1, 1);
        assert_eq!(res_sizes[0].2, 4);

        // Subsequent EOF poll + drop must not double-record.
        assert!(res.body_mut().frame().await.is_none());
        drop(res);
        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        let res_sizes = u64_histogram_points(&exported, "http.server.response.body.size");
        assert_eq!(res_sizes[0].1, 1);
        assert_eq!(res_sizes[0].2, 4);
    }

    #[tokio::test]
    async fn test_skipped_path_records_zero_metrics_even_for_streams() {
        use axum::body::{Body, Bytes};
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::ReceiverStream;

        let (exporter, provider) = create_in_memory_provider();
        let metrics = HttpMetricsLayerBuilder::new()
            .with_skipper(crate::PathSkipper::new(|p| p.starts_with("/skip")))
            .with_provider(provider.clone())
            .build();

        let app = Router::<()>::new()
            .route(
                "/skip",
                get(|| async {
                    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                    tokio::spawn(async move {
                        let _ = tx.send(Ok(Bytes::from_static(b"hello "))).await;
                        let _ = tx.send(Ok(Bytes::from_static(b"world"))).await;
                    });
                    Body::from_stream(ReceiverStream::new(rx))
                }),
            )
            .layer(metrics);

        let server = TestServer::new(app);
        let response = server.get("/skip").await;
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.text(), "hello world");

        let exported = collect_latest_metrics(&exporter, &provider);
        assert!(active_request_values(&exported).is_empty());
        assert!(f64_histogram_points(&exported, "http.server.request.duration").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.response.body.size").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.request.body.size").is_empty());
    }

    #[test]
    fn test_trait_bounds_send_sync() {
        fn assert_send<T: Send + 'static>() {}
        fn assert_sync<T: Sync + 'static>() {}

        assert_send::<crate::ResponseBody<axum::body::Body>>();
        assert_send::<crate::RequestBody<axum::body::Body>>();
        assert_sync::<crate::ResponseBody<http_body_util::Full<axum::body::Bytes>>>();
        assert_send::<crate::ResponseFuture<axum::routing::future::RouteFuture<std::convert::Infallible>>>();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_streaming_and_cancellation_soak() {
        use axum::body::Bytes;
        use axum::http::{HeaderValue, Request, Response, StatusCode};
        use http_body_util::{BodyExt, Channel, Empty, Full};
        use std::convert::Infallible;
        use tower::{Layer, Service};

        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_skipper(crate::PathSkipper::new(|p| p == "/healthz"))
            .with_provider(provider.clone())
            .build();

        let full_svc = layer.layer(tower::service_fn(
            |_req: Request<axum::body::Body>| async {
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"payload-full"))))
            },
        ));
        let empty_svc = layer.layer(tower::service_fn(
            |_req: Request<axum::body::Body>| async {
                let mut res = Response::new(Empty::<Bytes>::new());
                *res.status_mut() = StatusCode::NO_CONTENT;
                Ok::<_, Infallible>(res)
            },
        ));
        let pending_svc = layer.layer(tower::service_fn(
            |_req: Request<axum::body::Body>| async {
                std::future::pending::<Result<Response<Empty<Bytes>>, Infallible>>().await
            },
        ));

        let skip_router = Router::<()>::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/api/v1/router-test", get(|| async { "router-ok" }))
            .layer(layer.clone());

        let routes = ["/api/v1/items", "/api/v1/users/{id}", "/api/v1/stream", "/api/v1/events"];
        let hosts = ["api.example.com", "edge.example.com", "localhost:3000"];

        let mut handles = Vec::with_capacity(280);
        for i in 0..40usize {
            let route = routes[i % routes.len()];
            let host = hosts[i % hosts.len()];

            // Scenario 0: full body response (12B)
            let mut svc = full_svc.clone();
            handles.push(tokio::spawn(async move {
                let mut req = Request::builder()
                    .method("GET")
                    .uri(route)
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.headers_mut()
                    .insert(axum::http::header::HOST, HeaderValue::from_static(host));
                let res = svc.call(req).await.unwrap();
                let collected = res.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(collected.len(), 12);
            }));

            // Scenario 1: empty 204 response (0B, immediate EOS fast path)
            let mut svc = empty_svc.clone();
            handles.push(tokio::spawn(async move {
                let mut req = Request::builder()
                    .method("DELETE")
                    .uri(route)
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.headers_mut()
                    .insert(axum::http::header::HOST, HeaderValue::from_static(host));
                let res = svc.call(req).await.unwrap();
                assert_eq!(res.status(), StatusCode::NO_CONTENT);
            }));

            // Scenario 2: multi-chunk stream read to EOF (3 * 10 = 30B)
            let layer_c = layer.clone();
            handles.push(tokio::spawn(async move {
                let (mut tx, body) = Channel::<Bytes, Infallible>::new(4);
                let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
                let body_slot_svc = Arc::clone(&body_slot);
                let mut svc = layer_c.layer(tower::service_fn(
                    move |_req: Request<axum::body::Body>| {
                        let b = body_slot_svc.lock().unwrap().take().unwrap();
                        async move { Ok::<_, Infallible>(Response::new(b)) }
                    },
                ));
                let mut req = Request::builder()
                    .method("GET")
                    .uri(route)
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.headers_mut()
                    .insert(axum::http::header::HOST, HeaderValue::from_static(host));
                let res = svc.call(req).await.unwrap();
                tokio::spawn(async move {
                    for _ in 0..3 {
                        tx.send_data(Bytes::from_static(b"0123456789")).await.unwrap();
                    }
                });
                let collected = res.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(collected.len(), 30);
            }));

            // Scenario 3: client disconnect mid-stream after 1 chunk (10B)
            let layer_c = layer.clone();
            handles.push(tokio::spawn(async move {
                let (mut tx, body) = Channel::<Bytes, Infallible>::new(4);
                let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
                let body_slot_svc = Arc::clone(&body_slot);
                let mut svc = layer_c.layer(tower::service_fn(
                    move |_req: Request<axum::body::Body>| {
                        let b = body_slot_svc.lock().unwrap().take().unwrap();
                        async move { Ok::<_, Infallible>(Response::new(b)) }
                    },
                ));
                let req = Request::builder()
                    .method("GET")
                    .uri(route)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let mut res = svc.call(req).await.unwrap();
                tx.send_data(Bytes::from_static(b"abcdefghij")).await.unwrap();
                let _ = res.body_mut().frame().await.unwrap().unwrap();
                drop(res);
                drop(tx);
            }));

            // Scenario 4: pre-response future cancellation (0 histograms, active_requests -> 0)
            let mut svc = pending_svc.clone();
            handles.push(tokio::spawn(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(route)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let fut = svc.call(req);
                drop(fut);
            }));

            // Scenario 5: stream error after 1 chunk (7B)
            let layer_c = layer.clone();
            handles.push(tokio::spawn(async move {
                let (mut tx, body) = Channel::<Bytes, std::io::Error>::new(4);
                let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
                let body_slot_svc = Arc::clone(&body_slot);
                let mut svc = layer_c.layer(tower::service_fn(
                    move |_req: Request<axum::body::Body>| {
                        let b = body_slot_svc.lock().unwrap().take().unwrap();
                        async move { Ok::<_, Infallible>(Response::new(b)) }
                    },
                ));
                let req = Request::builder()
                    .method("GET")
                    .uri(route)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let mut res = svc.call(req).await.unwrap();
                tx.send_data(Bytes::from_static(b"1234567")).await.unwrap();
                let _ = res.body_mut().frame().await.unwrap().unwrap();
                tx.abort(std::io::Error::other("broken pipe"));
                assert!(res.body_mut().frame().await.unwrap().is_err());
            }));

            // Scenario 6: skipped healthcheck path via Router (0 histograms, 0 active_requests)
            // plus matched route via Router (9B, exercises ROUTE_CACHE under work-stealing)
            let mut router = skip_router.clone();
            handles.push(tokio::spawn(async move {
                let req_skip = Request::builder()
                    .method("GET")
                    .uri("/healthz")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let res = router.call(req_skip).await.unwrap();
                assert_eq!(res.into_body().collect().await.unwrap().to_bytes(), Bytes::from_static(b"ok"));

                let mut req_matched = Request::builder()
                    .method("GET")
                    .uri("/api/v1/router-test")
                    .body(axum::body::Body::empty())
                    .unwrap();
                req_matched
                    .headers_mut()
                    .insert(axum::http::header::HOST, HeaderValue::from_static(host));
                let res = router.call(req_matched).await.unwrap();
                assert_eq!(
                    res.into_body().collect().await.unwrap().to_bytes(),
                    Bytes::from_static(b"router-ok")
                );
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        let exported = collect_latest_metrics(&exporter, &provider);
        for (attrs, val) in active_request_values(&exported) {
            assert_eq!(val, 0, "active_requests leaked for {attrs:?}");
        }

        // Recorded responses: 40 * (full + empty + stream_eof + disconnect + stream_err + router_matched) = 240.
        // Skipped (/healthz: 40) and pre-response cancelled (40) record 0 histograms.
        // Expected response bytes: 40 * (12 + 0 + 30 + 10 + 7 + 9) = 2720.
        let total_dur_count: u64 = f64_histogram_points(&exported, "http.server.request.duration")
            .iter()
            .map(|(_, c, _)| *c)
            .sum();
        let res_size_pts = u64_histogram_points(&exported, "http.server.response.body.size");
        let total_size_count: u64 = res_size_pts.iter().map(|(_, c, _)| *c).sum();
        let total_size_sum: u64 = res_size_pts.iter().map(|(_, _, s)| *s).sum();

        assert_eq!(total_dur_count, 240);
        assert_eq!(total_size_count, 240);
        assert_eq!(total_size_sum, 2720);
    }

    #[tokio::test]
    async fn test_hot_path_throughput_measurement() {
        use axum::body::Bytes;
        use axum::http::{HeaderValue, Request, Response};
        use http_body_util::{BodyExt, Full};
        use std::convert::Infallible;
        use std::pin::Pin;
        use std::task::{Context as TaskContext, Poll};
        use std::time::Instant;
        use tower::{Layer, Service};

        #[cfg(debug_assertions)]
        const ITERS: usize = 2_000;
        #[cfg(not(debug_assertions))]
        const ITERS: usize = 50_000;

        struct FourChunkBody(u8);
        impl http_body::Body for FourChunkBody {
            type Data = Bytes;
            type Error = Infallible;

            fn poll_frame(
                mut self: Pin<&mut Self>,
                _cx: &mut TaskContext<'_>,
            ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
                if self.0 == 0 {
                    Poll::Ready(None)
                } else {
                    self.0 -= 1;
                    Poll::Ready(Some(Ok(http_body::Frame::data(Bytes::from_static(b"chunk-16-bytes!!")))))
                }
            }
        }

        let (_exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_skipper(crate::PathSkipper::new(|p| p == "/healthz"))
            .with_provider(provider.clone())
            .build();

        let mut full_svc = layer.layer(tower::service_fn(
            |_req: Request<axum::body::Body>| async {
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"hello world"))))
            },
        ));
        let mut stream_svc = layer.layer(tower::service_fn(
            |_req: Request<axum::body::Body>| async {
                Ok::<_, Infallible>(Response::new(FourChunkBody(4)))
            },
        ));

        // Warm up caches and OTel series lookup tables.
        for _ in 0..100 {
            let mut req = Request::builder()
                .method("GET")
                .uri("/test")
                .body(axum::body::Body::empty())
                .unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = full_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }

        let t0 = Instant::now();
        for _ in 0..ITERS {
            let mut req = Request::builder()
                .method("GET")
                .uri("/test")
                .body(axum::body::Body::empty())
                .unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = full_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let full_elapsed = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..ITERS {
            let mut req = Request::builder()
                .method("GET")
                .uri("/stream")
                .body(axum::body::Body::empty())
                .unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = stream_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let stream_elapsed = t1.elapsed();

        // Skipped path via Router (so MatchedPath="/healthz" is populated)
        let app = Router::<()>::new().route("/healthz", get(|| async { "ok" })).layer(layer);
        let mut router_svc = app;
        let t2 = Instant::now();
        for _ in 0..ITERS {
            let req = Request::builder()
                .method("GET")
                .uri("/healthz")
                .body(axum::body::Body::empty())
                .unwrap();
            let res = router_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let skip_elapsed = t2.elapsed();

        let full_ns = full_elapsed.as_nanos() as f64 / ITERS as f64;
        let stream_ns = stream_elapsed.as_nanos() as f64 / ITERS as f64;
        let skip_ns = skip_elapsed.as_nanos() as f64 / ITERS as f64;
        println!(
            "Benchmark ({ITERS} iters): full={full_ns:.1} ns/req ({:.0} req/s), 4-chunk-stream={stream_ns:.1} ns/req ({:.0} req/s), skipped-router={skip_ns:.1} ns/req ({:.0} req/s)",
            1e9 / full_ns,
            1e9 / stream_ns,
            1e9 / skip_ns
        );
    }

    #[test]
    fn test_unit_method_label_normalization() {
        use crate::{build_active_attrs, MethodLabel, SchemeLabel};
        use axum::http::Method;
        use opentelemetry::Value;

        let cases = [
            (Method::GET, MethodLabel::Get, "GET"),
            (Method::POST, MethodLabel::Post, "POST"),
            (Method::PUT, MethodLabel::Put, "PUT"),
            (Method::DELETE, MethodLabel::Delete, "DELETE"),
            (Method::HEAD, MethodLabel::Head, "HEAD"),
            (Method::OPTIONS, MethodLabel::Options, "OPTIONS"),
            (Method::CONNECT, MethodLabel::Connect, "CONNECT"),
            (Method::PATCH, MethodLabel::Patch, "PATCH"),
            (Method::TRACE, MethodLabel::Trace, "TRACE"),
        ];

        for (http_method, expected_enum, expected_str) in cases {
            let label = MethodLabel::from_http(&http_method);
            assert_eq!(label, expected_enum);
            assert_eq!(label.as_str(), expected_str);
            assert_eq!(MethodLabel::ALL[label as usize], label);
        }

        for custom in [b"PROPFIND".as_slice(), b"PURGE", b"CUSTOM", b"get"] {
            let method = Method::from_bytes(custom).unwrap();
            let label = MethodLabel::from_http(&method);
            assert_eq!(label, MethodLabel::Other);
            assert_eq!(label.as_str(), "_OTHER");
            assert_eq!(MethodLabel::ALL[label as usize], MethodLabel::Other);
        }

        let table = build_active_attrs();
        for (idx, method_label) in MethodLabel::ALL.iter().enumerate() {
            for (scheme_idx, scheme) in [SchemeLabel::Http, SchemeLabel::Https].iter().enumerate() {
                let pair = &table[idx][scheme_idx];
                assert_eq!(pair[0].key.as_str(), "http.request.method");
                assert_eq!(pair[0].value, Value::from(method_label.as_str()));
                assert_eq!(pair[1].key.as_str(), "url.scheme");
                assert_eq!(pair[1].value, Value::from(scheme.as_str()));
                assert!(pair[0].key.as_str() < pair[1].key.as_str());
            }
        }
    }

    #[test]
    fn test_unit_detect_scheme_precedence_and_edge_cases() {
        use crate::{detect_scheme, SchemeLabel};
        use axum::http::{HeaderMap, HeaderValue};

        // Direct TLS overrides any forwarded header.
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        assert_eq!(detect_scheme(true, &headers), SchemeLabel::Https);

        // Empty headers fast path.
        assert_eq!(detect_scheme(false, &HeaderMap::new()), SchemeLabel::Http);

        // X-Forwarded-Proto case-insensitivity and non-https handling.
        for val in ["https", "HTTPS", "Https"] {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-proto", HeaderValue::from_static(val));
            assert_eq!(detect_scheme(false, &h), SchemeLabel::Https);
        }
        for val in ["http", "ws", ""] {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-proto", HeaderValue::from_static(val));
            assert_eq!(detect_scheme(false, &h), SchemeLabel::Http);
        }

        // X-Forwarded-Proto takes precedence over X-Forwarded-Ssl and X-Url-Scheme.
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        h.insert("x-forwarded-ssl", HeaderValue::from_static("on"));
        h.insert("x-url-scheme", HeaderValue::from_static("https"));
        assert_eq!(detect_scheme(false, &h), SchemeLabel::Http);

        // Non-UTF8 X-Forwarded-Proto falls through to X-Forwarded-Protocol.
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", HeaderValue::from_bytes(&[0xFF]).unwrap());
        h.insert("x-forwarded-protocol", HeaderValue::from_static("HTTPS"));
        assert_eq!(detect_scheme(false, &h), SchemeLabel::Https);

        // X-Forwarded-Ssl == "on" -> https; "off" falls through to X-Url-Scheme.
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-ssl", HeaderValue::from_static("on"));
        assert_eq!(detect_scheme(false, &h), SchemeLabel::Https);

        let mut h = HeaderMap::new();
        h.insert("x-forwarded-ssl", HeaderValue::from_static("off"));
        assert_eq!(detect_scheme(false, &h), SchemeLabel::Http);

        h.insert("x-url-scheme", HeaderValue::from_static("HTTPS"));
        assert_eq!(detect_scheme(false, &h), SchemeLabel::Https);

        h.insert("x-url-scheme", HeaderValue::from_static("http"));
        assert_eq!(detect_scheme(false, &h), SchemeLabel::Http);
    }

    #[test]
    fn test_unit_route_cache_hit_promotion_eviction_and_bounds() {
        use crate::{hash_str, intern_route, RouteCache, MAX_CACHED_ROUTE_LEN, ROUTE_CACHE_SETS};

        assert!(intern_route(None).is_none());
        assert!(intern_route(Some("")).is_none());

        let mut cache = RouteCache::new();
        let first = cache.intern("/users/{id}");
        let second = cache.intern("/users/{id}");
        assert!(Arc::ptr_eq(&first, &second), "repeat lookup must reuse cached Arc<str>");

        // Find 3 distinct routes colliding in the exact same 2-way associative set.
        let target_bucket = hash_str("/collide/0") & (ROUTE_CACHE_SETS - 1);
        let mut colliding = vec![String::from("/collide/0")];
        for i in 1..10_000usize {
            let candidate = format!("/collide/{i}");
            if (hash_str(&candidate) & (ROUTE_CACHE_SETS - 1)) == target_bucket {
                colliding.push(candidate);
                if colliding.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(colliding.len(), 3);

        let r1 = cache.intern(&colliding[0]);
        let r2 = cache.intern(&colliding[1]);
        // Access r1 in way 1 -> must hit and promote r1 to way 0 (MRU).
        let r1_again = cache.intern(&colliding[0]);
        assert!(Arc::ptr_eq(&r1, &r1_again));

        // Inserting r3 evicts way 1 (r2), keeping r1 cached in way 1.
        let r3 = cache.intern(&colliding[2]);
        let r1_after_evict = cache.intern(&colliding[0]);
        let r3_again = cache.intern(&colliding[2]);
        assert!(Arc::ptr_eq(&r1, &r1_after_evict), "MRU route r1 must survive eviction");
        assert!(Arc::ptr_eq(&r3, &r3_again), "newly inserted route r3 must be cached");

        let r2_reallocated = cache.intern(&colliding[1]);
        assert!(!Arc::ptr_eq(&r2, &r2_reallocated), "LRU route r2 must have been evicted");

        // Oversized route (> MAX_CACHED_ROUTE_LEN) bypasses TLS cache without evicting entries.
        let hot = intern_route(Some("/hot/route")).unwrap();
        let oversized = format!("/{}", "a".repeat(MAX_CACHED_ROUTE_LEN + 10));
        let oversized_arc = intern_route(Some(&oversized)).unwrap();
        assert_eq!(oversized_arc.as_ref(), oversized.as_str());
        let hot_after = intern_route(Some("/hot/route")).unwrap();
        assert!(Arc::ptr_eq(&hot, &hot_after));
    }

    #[test]
    fn test_unit_request_host_normalization() {
        use crate::request_host;
        use axum::http::{header, HeaderValue, Request};

        let with_host = |uri: &str, host: Option<&'static [u8]>| {
            let mut req = Request::builder().uri(uri).body(()).unwrap();
            if let Some(h) = host {
                req.headers_mut().insert(header::HOST, HeaderValue::from_bytes(h).unwrap());
            }
            req
        };

        // Host header: port stripped, IPv6 brackets removed.
        assert_eq!(
            request_host(&with_host("/", Some(b"api.example.com"))),
            Some("api.example.com")
        );
        assert_eq!(
            request_host(&with_host("/", Some(b"api.example.com:8080"))),
            Some("api.example.com")
        );
        assert_eq!(request_host(&with_host("/", Some(b"10.1.2.80:443"))), Some("10.1.2.80"));
        assert_eq!(request_host(&with_host("/", Some(b"[::1]:8080"))), Some("::1"));
        assert_eq!(request_host(&with_host("/", Some(b"[::1]"))), Some("::1"));
        // Unbracketed IPv6 has no port to strip.
        assert_eq!(request_host(&with_host("/", Some(b"2001:db8::1"))), Some("2001:db8::1"));
        assert_eq!(request_host(&with_host("/", Some(b"::1"))), Some("::1"));
        // A non-numeric suffix is not a port.
        assert_eq!(request_host(&with_host("/", Some(b"weird:host"))), Some("weird:host"));

        // Missing, empty, or non-UTF-8 Host yields None.
        assert_eq!(request_host(&with_host("/", None)), None);
        assert_eq!(request_host(&with_host("/", Some(b""))), None);
        assert_eq!(request_host(&with_host("/", Some(b":8080"))), None);
        assert_eq!(request_host(&with_host("/", Some(&[0xFF]))), None);

        // Absolute-form / HTTP/2 :authority in the URI wins over the Host header.
        assert_eq!(
            request_host(&with_host("https://h2.example.com:8443/x", Some(b"other.example.com"))),
            Some("h2.example.com")
        );
        assert_eq!(
            request_host(&with_host("http://[2001:db8::1]:80/x", None)),
            Some("2001:db8::1")
        );
    }

    #[test]
    fn test_unit_server_address_source_modes() {
        use crate::ServerAddressSource;
        use axum::http::{header, HeaderValue, Request};

        let mut req = Request::builder().uri("/").body(()).unwrap();
        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static("Api.Example.com:8080"));

        // Default never trusts the client-controlled Host header.
        assert!(ServerAddressSource::default().resolve(&req).is_none());

        let fixed = ServerAddressSource::Fixed(Arc::from("svc.internal"));
        assert_eq!(fixed.resolve(&req).as_deref(), Some("svc.internal"));

        let allowed: Arc<str> = Arc::from("api.example.com");
        let allowed_fn = Arc::clone(&allowed);
        let mapped = ServerAddressSource::Mapped(Arc::new(move |h: &str| {
            h.eq_ignore_ascii_case(&allowed_fn).then(|| Arc::clone(&allowed_fn))
        }));
        let resolved = mapped.resolve(&req).unwrap();
        assert!(
            Arc::ptr_eq(&resolved, &allowed),
            "allow-list hit must reuse the pre-built Arc"
        );

        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static("attacker-random-1234.example"));
        assert!(mapped.resolve(&req).is_none());
    }

    #[tokio::test]
    async fn test_server_address_label_from_builder() {
        use axum::http::{header, HeaderValue};
        use opentelemetry::Value;

        async fn server_addresses(builder: HttpMetricsLayerBuilder, host: &'static str) -> Vec<Value> {
            let (exporter, provider) = create_in_memory_provider();
            let app = Router::<()>::new()
                .route("/test", get(|| async { "ok" }))
                .layer(builder.with_provider(provider.clone()).build());
            let server = TestServer::new(app);
            let response = server
                .get("/test")
                .add_header(header::HOST, HeaderValue::from_static(host))
                .await;
            assert_eq!(response.status_code(), 200);
            let exported = collect_latest_metrics(&exporter, &provider);
            f64_histogram_points(&exported, "http.server.request.duration")
                .into_iter()
                .filter_map(|(attrs, _, _)| attrs.into_iter().find(|(k, _)| k == "server.address").map(|(_, v)| v))
                .collect()
        }

        assert_eq!(
            server_addresses(HttpMetricsLayerBuilder::new(), "api.example.com:8080").await,
            Vec::<Value>::new()
        );
        assert_eq!(
            server_addresses(
                HttpMetricsLayerBuilder::new().with_server_address("svc.internal"),
                "api.example.com:8080"
            )
            .await,
            vec![Value::from("svc.internal")]
        );
        let mapped = || {
            HttpMetricsLayerBuilder::new()
                .with_server_address_fn(|h| (h == "api.example.com").then(|| Arc::from("api.example.com")))
        };
        assert_eq!(
            server_addresses(mapped(), "api.example.com:8080").await,
            vec![Value::from("api.example.com")]
        );
        assert_eq!(
            server_addresses(mapped(), "evil.example.com").await,
            Vec::<Value>::new()
        );
    }

    #[tokio::test]
    async fn test_request_body_size_counts_chunked_and_trusts_content_length() {
        use axum::body::{Body, Bytes};
        use axum::http::{header, Request};
        use http_body_util::{BodyExt, Channel};
        use tower::{Layer, Service};

        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

        // Reads the whole request body, then answers with an empty response.
        let mut svc = layer.layer(tower::service_fn(|req: Request<Body>| async move {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            Ok::<_, std::convert::Infallible>(axum::http::Response::new(Body::from(body.len().to_string())))
        }));

        // 1. Streamed body without Content-Length: the actual bytes read are counted.
        let (mut tx, chunked) = Channel::<Bytes, std::convert::Infallible>::new(4);
        let sender = tokio::spawn(async move {
            tx.send_data(Bytes::from_static(b"hello ")).await.unwrap();
            tx.send_data(Bytes::from_static(b"chunked")).await.unwrap();
        });
        let req = Request::builder().method("POST").uri("/up").body(Body::new(chunked)).unwrap();
        let res = svc.call(req).await.unwrap();
        assert_eq!(res.into_body().collect().await.unwrap().to_bytes(), "13");
        sender.await.unwrap();

        let exported = collect_latest_metrics(&exporter, &provider);
        let sizes = u64_histogram_points(&exported, "http.server.request.body.size");
        assert_eq!(sizes.len(), 1);
        assert_eq!((sizes[0].1, sizes[0].2), (1, 13), "chunked request bytes must be counted");

        // 2. Content-Length is trusted as is (cheap path, no counter), even if the handler
        //    stops reading early.
        let req = Request::builder()
            .method("POST")
            .uri("/up")
            .header(header::CONTENT_LENGTH, "5")
            .body(Body::from("12345"))
            .unwrap();
        let res = svc.call(req).await.unwrap();
        let _ = res.into_body().collect().await.unwrap();
        let exported = collect_latest_metrics(&exporter, &provider);
        let sizes = u64_histogram_points(&exported, "http.server.request.body.size");
        assert_eq!((sizes[0].1, sizes[0].2), (2, 18));

        // 3. Empty body without Content-Length records 0 without a counter.
        let req = Request::builder().method("POST").uri("/up").body(Body::empty()).unwrap();
        let res = svc.call(req).await.unwrap();
        let _ = res.into_body().collect().await.unwrap();
        let exported = collect_latest_metrics(&exporter, &provider);
        let sizes = u64_histogram_points(&exported, "http.server.request.body.size");
        assert_eq!((sizes[0].1, sizes[0].2), (3, 18));
    }

    #[test]
    fn test_unit_request_body_wrapper_delegation() {
        use crate::RequestBody;
        use axum::body::Bytes;
        use http_body::Body as HttpBody;
        use http_body_util::Full;
        use std::sync::atomic::AtomicU64;

        let body = RequestBody {
            inner: Full::new(Bytes::from_static(b"abc")),
            counter: Arc::new(AtomicU64::new(0)),
        };
        assert_eq!(body.size_hint().exact(), Some(3));
        assert!(!body.is_end_stream());
    }

    #[tokio::test]
    async fn test_inner_service_typed_on_axum_body_fits_under_layer() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::middleware::{from_fn, Next};
        use axum::response::Response;
        use tower::ServiceBuilder;

        // `from_fn` only implements `Service<Request<Body>>`; it must compile as the inner
        // service of the metrics layer.
        async fn auth(req: Request<Body>, next: Next) -> Result<Response, StatusCode> {
            if req.headers().contains_key("x-token") {
                Ok(next.run(req).await)
            } else {
                Err(StatusCode::UNAUTHORIZED)
            }
        }

        let (exporter, provider) = create_in_memory_provider();
        let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();
        let app = Router::<()>::new()
            .route("/secure", get(|| async { "ok" }))
            .layer(ServiceBuilder::new().layer(metrics).layer(from_fn(auth)));

        let server = TestServer::new(app);
        assert_eq!(server.get("/secure").await.status_code(), 401);
        assert_eq!(server.get("/secure").add_header("x-token", "t").await.status_code(), 200);

        let exported = collect_latest_metrics(&exporter, &provider);
        let durations = f64_histogram_points(&exported, "http.server.request.duration");
        assert_eq!(durations.iter().map(|(_, count, _)| count).sum::<u64>(), 2);
    }

    #[test]
    fn test_unit_content_length() {
        use crate::content_length;
        use axum::http::{header, HeaderValue, Request};

        let req_missing = Request::builder().body(()).unwrap();
        assert_eq!(content_length(&req_missing), None);

        for (raw, expected) in [
            ("0", Some(0u64)),
            ("1024", Some(1024)),
            ("5000000000", Some(5_000_000_000)),
            ("abc", None),
            ("-5", None),
        ] {
            let mut req = Request::builder().body(()).unwrap();
            req.headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from_static(raw));
            assert_eq!(content_length(&req), expected);
        }

        let mut req_non_utf8 = Request::builder().body(()).unwrap();
        req_non_utf8
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_bytes(&[0xFF]).unwrap());
        assert_eq!(content_length(&req_non_utf8), None);
    }

    #[tokio::test]
    async fn test_unit_response_body_delegation_debug_service_err_and_fallbacks() {
        use axum::body::Bytes;
        use axum::http::{Method, Request, Response};
        use http_body::{Body as HttpBody, Frame, SizeHint};
        use http_body_util::BodyExt;
        use opentelemetry::Value;
        use std::convert::Infallible;
        use std::pin::Pin;
        use std::task::{Context as TaskContext, Poll};
        use tower::{Layer, Service};

        #[derive(Debug)]
        struct SizedTestBody(Option<Bytes>);

        impl HttpBody for SizedTestBody {
            type Data = Bytes;
            type Error = Infallible;

            fn poll_frame(
                mut self: Pin<&mut Self>,
                _cx: &mut TaskContext<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                Poll::Ready(self.0.take().map(|b| Ok(Frame::data(b))))
            }

            fn is_end_stream(&self) -> bool {
                self.0.is_none()
            }

            fn size_hint(&self) -> SizeHint {
                let mut hint = SizeHint::new();
                if self.0.is_some() {
                    hint.set_lower(10);
                    hint.set_upper(42);
                } else {
                    hint.set_exact(0);
                }
                hint
            }
        }

        // 1. Verify SizeHint, is_end_stream, Debug, fallback labels, with_tls(true), and _OTHER method.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_tls(true)
            .with_provider(provider.clone())
            .build();

        let mut svc = layer.layer(tower::service_fn(|_req: Request<axum::body::Body>| {
            std::future::ready(Ok::<_, Infallible>(Response::new(SizedTestBody(Some(Bytes::from_static(
                b"0123456789abcdef",
            ))))))
        }));

        let req = Request::builder()
            .method(Method::from_bytes(b"PURGE").unwrap())
            .uri("/no-matched-path")
            .body(axum::body::Body::empty())
            .unwrap();

        let fut = svc.call(req);
        let fut_dbg = format!("{fut:?}");
        assert!(fut_dbg.contains("ResponseFuture") && fut_dbg.contains("tracked: true"));

        let mut res = fut.await.unwrap();
        assert_eq!(res.body().size_hint().lower(), 10);
        assert_eq!(res.body().size_hint().upper(), Some(42));
        assert!(!res.body().is_end_stream());
        let body_dbg_before = format!("{:?}", res.body());
        assert!(body_dbg_before.contains("ResponseBody") && body_dbg_before.contains("tracked: true"));

        let frame = res.body_mut().frame().await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap().len(), 16);
        assert!(res.body().is_end_stream());
        let body_dbg_after = format!("{:?}", res.body());
        assert!(body_dbg_after.contains("tracked: false"));

        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        let dur_pts = f64_histogram_points(&exported, "http.server.request.duration");
        assert_eq!(dur_pts.len(), 1);
        let attrs = &dur_pts[0].0;
        let get_attr = |k: &str| attrs.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        assert_eq!(get_attr("http.request.method"), Some(Value::from("_OTHER")));
        assert_eq!(get_attr("http.route"), Some(Value::from("")));
        assert_eq!(get_attr("server.address"), None);
        assert_eq!(get_attr("url.scheme"), Some(Value::from("https")));
        assert_eq!(get_attr("http.response.status_code"), Some(Value::I64(200)));

        // 2. Verify inner Service error decrements active_requests and records duration with
        //    `error.type` (no status code, no response body size).
        let (exporter_err, provider_err) = create_in_memory_provider();
        let layer_err = HttpMetricsLayerBuilder::new().with_provider(provider_err.clone()).build();
        let mut err_svc = layer_err.layer(tower::service_fn(
            |_req: Request<axum::body::Body>| async {
                Err::<Response<axum::body::Body>, &'static str>("inner failure")
            },
        ));

        let err = err_svc
            .call(
                Request::builder()
                    .method("GET")
                    .uri("/fail")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap_err();
        assert_eq!(err, "inner failure");

        let exported_err = collect_latest_metrics(&exporter_err, &provider_err);
        assert_eq!(active_request_values(&exported_err)[0].1, 0);
        let err_dur = f64_histogram_points(&exported_err, "http.server.request.duration");
        assert_eq!(err_dur.len(), 1);
        assert_eq!(err_dur[0].1, 1);
        let err_attrs = &err_dur[0].0;
        let get_err_attr = |k: &str| err_attrs.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        assert_eq!(get_err_attr("error.type"), Some(Value::from("_OTHER")));
        assert_eq!(get_err_attr("http.request.method"), Some(Value::from("GET")));
        assert_eq!(get_err_attr("http.response.status_code"), None);
        let err_req_size = u64_histogram_points(&exported_err, "http.server.request.body.size");
        assert_eq!(err_req_size.len(), 1);
        assert_eq!(err_req_size[0].1, 1);
        assert!(u64_histogram_points(&exported_err, "http.server.response.body.size").is_empty());
    }
}
