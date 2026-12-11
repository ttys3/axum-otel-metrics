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

use axum::http::Response;
use axum::{extract::MatchedPath, http, http::Request};
use bytes::Buf;
use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
#[cfg(feature = "bound-instruments")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll::Ready;
use std::task::{ready, Context, Poll};
use std::time::Instant;

use opentelemetry::metrics::{Histogram, UpDownCounter};
use opentelemetry::{global, KeyValue, Value};
use opentelemetry_semantic_conventions::attribute::{
    HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE, SERVER_ADDRESS, URL_SCHEME,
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

/// Per-layer toggles controlling which HTTP server metrics are recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnabledMetrics {
    req_duration: bool,
    req_body_size: bool,
    res_body_size: bool,
    req_active: bool,
}

impl Default for EnabledMetrics {
    fn default() -> Self {
        Self {
            req_duration: true,
            req_body_size: true,
            res_body_size: true,
            req_active: true,
        }
    }
}

impl EnabledMetrics {
    #[inline]
    const fn any(self) -> bool {
        self.req_duration || self.req_body_size || self.res_body_size || self.req_active
    }

    #[inline]
    const fn any_histogram(self) -> bool {
        self.req_duration || self.req_body_size || self.res_body_size
    }

    #[inline]
    const fn needs_body_tracking(self) -> bool {
        self.req_duration || self.res_body_size || self.req_active
    }
}

#[cfg(feature = "bound-instruments")]
static NEXT_STATE_ID: AtomicU64 = AtomicU64::new(1);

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

    /// Which metrics are enabled for this layer.
    enabled: EnabledMetrics,

    /// Unique identifier for this `MetricState`, namespacing thread-local bound caches
    /// so multiple layers with distinct `MeterProvider`s on the same thread never collide.
    #[cfg(feature = "bound-instruments")]
    state_id: u64,

    /// Pre-built `(http.request.method, url.scheme)` label pairs for `http.server.active_requests`,
    /// indexed by `[MethodLabel as usize][SchemeLabel as usize]`.
    active_attrs: [[[KeyValue; 2]; 2]; 10],

    /// Lazily bound `http.server.active_requests` instruments indexed by
    /// `[MethodLabel as usize][SchemeLabel as usize]`.
    ///
    /// Initialized lazily on first actual request for each `(method, scheme)` pair so unused
    /// series are never pre-registered in the SDK's cumulative `ValueMap`.
    #[cfg(feature = "bound-instruments")]
    bound_active: Arc<[[OnceLock<opentelemetry::metrics::BoundUpDownCounter<i64>>; 2]; 10]>,
}

impl MetricState {
    #[inline]
    fn add_active(&self, delta: i64, method: MethodLabel, scheme: SchemeLabel) {
        #[cfg(feature = "bound-instruments")]
        {
            let bound = self.bound_active[method as usize][scheme as usize].get_or_init(|| {
                self.metric
                    .req_active
                    .bind(&self.active_attrs[method as usize][scheme as usize])
            });
            bound.add(delta);
        }
        #[cfg(not(feature = "bound-instruments"))]
        {
            self.metric
                .req_active
                .add(delta, &self.active_attrs[method as usize][scheme as usize]);
        }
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
const MAX_STATIC_ROUTES: usize = 256;
const MAX_STATIC_ROUTE_BYTES: usize = 16 * 1024;

/// Route label representation avoiding atomic refcounting for bounded static route templates.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RouteLabel {
    Empty,
    Static(&'static str),
    Shared(Arc<str>),
}

impl RouteLabel {
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Empty => "",
            Self::Static(s) => s,
            Self::Shared(s) => s.as_ref(),
        }
    }

    #[inline]
    fn into_value(self) -> Value {
        match self {
            Self::Empty => Value::from(""),
            Self::Static(s) => Value::from(s),
            Self::Shared(s) => Value::from(s),
        }
    }

    #[cfg(any(feature = "bound-instruments", test))]
    #[inline]
    fn to_value(&self) -> Value {
        match self {
            Self::Empty => Value::from(""),
            Self::Static(s) => Value::from(*s),
            Self::Shared(s) => Value::from(Arc::clone(s)),
        }
    }

    #[cfg(any(feature = "bound-instruments", test))]
    #[inline]
    fn eq_fast(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::Static(a), Self::Static(b)) => std::ptr::eq(*a, *b) || *a == *b,
            (Self::Shared(a), Self::Shared(b)) => Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref(),
            _ => self.as_str() == other.as_str(),
        }
    }
}

/// Process-wide bounded pool that interns up to [`MAX_STATIC_ROUTES`] / [`MAX_STATIC_ROUTE_BYTES`]
/// route templates as `&'static str`, eliminating atomic refcount traffic on the hot path.
///
/// Once either cap is reached, additional routes fall back to [`RouteLabel::Shared`], guaranteeing
/// strictly bounded permanent memory even for dynamically constructed routers.
struct StaticRoutePool {
    routes: Vec<&'static str>,
    total_bytes: usize,
}

impl StaticRoutePool {
    fn new() -> Self {
        Self {
            routes: Vec::new(),
            total_bytes: 0,
        }
    }

    fn intern(&mut self, s: &str) -> RouteLabel {
        if let Some(&existing) = self.routes.iter().find(|&&r| r == s) {
            return RouteLabel::Static(existing);
        }
        if self.routes.len() < MAX_STATIC_ROUTES && self.total_bytes.saturating_add(s.len()) <= MAX_STATIC_ROUTE_BYTES {
            let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
            self.routes.push(leaked);
            self.total_bytes += leaked.len();
            RouteLabel::Static(leaked)
        } else {
            RouteLabel::Shared(Arc::from(s))
        }
    }
}

static STATIC_ROUTE_POOL: OnceLock<Mutex<StaticRoutePool>> = OnceLock::new();

#[cold]
#[inline(never)]
fn intern_route_global(s: &str) -> RouteLabel {
    let pool = STATIC_ROUTE_POOL.get_or_init(|| Mutex::new(StaticRoutePool::new()));
    match pool.lock() {
        Ok(mut guard) => guard.intern(s),
        Err(poisoned) => poisoned.into_inner().intern(s),
    }
}

struct RouteCache {
    sets: [[Option<(RouteLabel, u64)>; 2]; ROUTE_CACHE_SETS],
}

impl RouteCache {
    const fn new() -> Self {
        Self {
            sets: [const { [None, None] }; ROUTE_CACHE_SETS],
        }
    }

    #[inline]
    fn intern(&mut self, s: &str) -> (RouteLabel, u64) {
        self.intern_with(s, intern_route_global)
    }

    #[inline]
    fn intern_with(&mut self, s: &str, on_miss: impl FnOnce(&str) -> RouteLabel) -> (RouteLabel, u64) {
        let hash = hash_str_u64(s);
        let idx = (hash as usize) & (ROUTE_CACHE_SETS - 1);
        let set = &mut self.sets[idx];
        if let Some((a, h)) = &set[0] {
            if *h == hash && a.as_str() == s {
                return (a.clone(), hash);
            }
        }
        if let Some((b, h)) = &set[1] {
            if *h == hash && b.as_str() == s {
                let label = b.clone();
                set.swap(0, 1);
                return (label, hash);
            }
        }
        let label = on_miss(s);
        set[1] = set[0].take();
        set[0] = Some((label.clone(), hash));
        (label, hash)
    }
}

const HOST_CACHE_SLOTS: usize = 4;
const MAX_CACHED_HOST_LEN: usize = 253;

struct HostCache {
    slots: [Option<(Arc<str>, u64)>; HOST_CACHE_SLOTS],
}

impl HostCache {
    const fn new() -> Self {
        Self {
            slots: [const { None }; HOST_CACHE_SLOTS],
        }
    }

    #[inline]
    fn intern(&mut self, s: &str) -> (Arc<str>, u64) {
        if let Some((first, h)) = &self.slots[0] {
            if first.as_ref() == s {
                return (Arc::clone(first), *h);
            }
        }
        for i in 1..HOST_CACHE_SLOTS {
            if let Some((slot, h)) = &self.slots[i] {
                if slot.as_ref() == s {
                    let arc = Arc::clone(slot);
                    let hash = *h;
                    self.slots.swap(0, i);
                    return (arc, hash);
                }
            }
        }
        let hash = hash_str_u64(s);
        let arc: Arc<str> = Arc::from(s);
        for i in (1..HOST_CACHE_SLOTS).rev() {
            self.slots[i] = self.slots[i - 1].take();
        }
        self.slots[0] = Some((Arc::clone(&arc), hash));
        (arc, hash)
    }
}

const FX_HASH_K: u64 = 0x517c_c1b7_2722_0a95;

#[inline]
fn fx_mix(h: u64, word: u64) -> u64 {
    (h.rotate_left(5) ^ word).wrapping_mul(FX_HASH_K)
}

#[inline]
fn hash_bytes_u64(bytes: &[u8]) -> u64 {
    let mut h: u64 = FX_HASH_K;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        h = fx_mix(h, u64::from_le_bytes(*chunk));
    }
    if !rem.is_empty() {
        let mut tail: u64 = 0;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        h = fx_mix(h, tail);
    }
    h = fx_mix(h, bytes.len() as u64);
    h ^ (h >> 32)
}

#[inline]
fn hash_str_u64(s: &str) -> u64 {
    hash_bytes_u64(s.as_bytes())
}

thread_local! {
    static ROUTE_CACHE: RefCell<RouteCache> = const { RefCell::new(RouteCache::new()) };
    static HOST_CACHE: RefCell<HostCache> = const { RefCell::new(HostCache::new()) };
}

#[inline]
fn intern_route(matched_path: Option<&str>) -> (RouteLabel, u64) {
    let Some(s) = matched_path else {
        return (RouteLabel::Empty, 0);
    };
    if s.is_empty() {
        return (RouteLabel::Empty, 0);
    }
    if s.len() > MAX_CACHED_ROUTE_LEN {
        return (RouteLabel::Shared(Arc::from(s)), 0);
    }
    ROUTE_CACHE.with(|cache| cache.borrow_mut().intern(s))
}

#[inline]
fn intern_host_value(v: &http::HeaderValue) -> (Option<Arc<str>>, u64) {
    let Ok(s) = v.to_str() else {
        return (None, 0);
    };
    if s == "unknown" {
        return (None, 0);
    }
    if s.len() > MAX_CACHED_HOST_LEN {
        return (Some(Arc::from(s)), 0);
    }
    let (arc, h) = HOST_CACHE.with(|cache| cache.borrow_mut().intern(s));
    (Some(arc), h)
}

#[cfg(test)]
#[inline]
fn intern_host(headers: &http::HeaderMap) -> Option<Arc<str>> {
    headers.get(http::header::HOST).and_then(|v| intern_host_value(v).0)
}

#[cfg(feature = "bound-instruments")]
mod bound_cache {
    use super::{
        fx_mix, EnabledMetrics, MethodLabel, MetricState, RouteLabel, SchemeLabel, MAX_CACHED_HOST_LEN, MAX_CACHED_ROUTE_LEN,
    };
    use opentelemetry::metrics::BoundHistogram;
    use opentelemetry::{KeyValue, Value};
    use opentelemetry_semantic_conventions::attribute::{
        HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE, SERVER_ADDRESS, URL_SCHEME,
    };
    use std::cell::RefCell;
    use std::sync::Arc;

    const BOUND_CACHE_SETS: usize = 128;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct PackedMeta(u32);

    impl PackedMeta {
        #[inline]
        const fn new(status: u16, method: MethodLabel, scheme: SchemeLabel) -> Self {
            Self((status as u32) | ((method as u32) << 16) | ((scheme as u32) << 24))
        }
    }

    struct BoundHistogramEntry {
        state_id: u64,
        meta: PackedMeta,
        series_hash: u64,
        route: RouteLabel,
        host: Option<Arc<str>>,
        req_duration: Option<BoundHistogram<f64>>,
        req_body_size: Option<BoundHistogram<u64>>,
        res_body_size: Option<BoundHistogram<u64>>,
    }

    impl BoundHistogramEntry {
        #[inline]
        fn matches(
            &self,
            state_id: u64,
            meta: PackedMeta,
            series_hash: u64,
            route: &RouteLabel,
            host: &Option<Arc<str>>,
        ) -> bool {
            if self.state_id != state_id || self.meta != meta || self.series_hash != series_hash {
                return false;
            }
            if !self.route.eq_fast(route) {
                return false;
            }
            match (&self.host, host) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref(),
                _ => false,
            }
        }

        #[inline]
        fn record(&self, latency: Option<f64>, req_body_size: u64, res_body_size: u64) {
            if let Some(h) = &self.req_body_size {
                h.record(req_body_size);
            }
            if let Some(h) = &self.res_body_size {
                h.record(res_body_size);
            }
            if let (Some(h), Some(lat)) = (&self.req_duration, latency) {
                h.record(lat);
            }
        }
    }

    struct BoundHistogramCache {
        sets: [[Option<BoundHistogramEntry>; 2]; BOUND_CACHE_SETS],
    }

    impl BoundHistogramCache {
        const fn new() -> Self {
            Self {
                sets: [const { [None, None] }; BOUND_CACHE_SETS],
            }
        }

        #[inline]
        #[allow(clippy::too_many_arguments)]
        fn record(
            &mut self,
            state: &MetricState,
            method: MethodLabel,
            scheme: SchemeLabel,
            status: u16,
            route: &RouteLabel,
            route_hash: u64,
            host: &Option<Arc<str>>,
            host_hash: u64,
            latency: Option<f64>,
            req_body_size: u64,
            res_body_size: u64,
        ) {
            let meta = PackedMeta::new(status, method, scheme);
            let series_hash = route_hash ^ host_hash.rotate_left(17);
            let bucket_hash = fx_mix(fx_mix(state.state_id, u64::from(meta.0)), series_hash);
            let idx = ((bucket_hash ^ (bucket_hash >> 32)) as usize) & (BOUND_CACHE_SETS - 1);
            let set = &mut self.sets[idx];

            if let Some(entry) = &set[0] {
                if entry.matches(state.state_id, meta, series_hash, route, host) {
                    entry.record(latency, req_body_size, res_body_size);
                    return;
                }
            }
            if let Some(entry) = &set[1] {
                if entry.matches(state.state_id, meta, series_hash, route, host) {
                    entry.record(latency, req_body_size, res_body_size);
                    set.swap(0, 1);
                    return;
                }
            }

            let entry = Self::bind_entry(state, method, scheme, status, meta, series_hash, route, host);
            entry.record(latency, req_body_size, res_body_size);
            set[1] = set[0].take();
            set[0] = Some(entry);
        }

        #[cold]
        #[inline(never)]
        #[allow(clippy::too_many_arguments)]
        fn bind_entry(
            state: &MetricState,
            method: MethodLabel,
            scheme: SchemeLabel,
            status: u16,
            meta: PackedMeta,
            series_hash: u64,
            route: &RouteLabel,
            host: &Option<Arc<str>>,
        ) -> BoundHistogramEntry {
            let host_val = match host {
                Some(h) => Value::from(Arc::clone(h)),
                None => Value::from("unknown"),
            };
            let labels = [
                KeyValue::new(HTTP_REQUEST_METHOD, method.as_str()),
                KeyValue::new(HTTP_RESPONSE_STATUS_CODE, i64::from(status)),
                KeyValue::new(HTTP_ROUTE, route.to_value()),
                KeyValue::new(SERVER_ADDRESS, host_val),
                KeyValue::new(URL_SCHEME, scheme.as_str()),
            ];

            let enabled: EnabledMetrics = state.enabled;
            let req_duration = enabled.req_duration.then(|| state.metric.req_duration.bind(&labels));
            let req_body_size = enabled.req_body_size.then(|| state.metric.req_body_size.bind(&labels));
            let res_body_size = enabled.res_body_size.then(|| state.metric.res_body_size.bind(&labels));

            BoundHistogramEntry {
                state_id: state.state_id,
                meta,
                series_hash,
                route: route.clone(),
                host: host.as_ref().map(Arc::clone),
                req_duration,
                req_body_size,
                res_body_size,
            }
        }
    }

    thread_local! {
        static BOUND_HISTOGRAM_CACHE: RefCell<BoundHistogramCache> = const { RefCell::new(BoundHistogramCache::new()) };
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_record_bound(
        state: &MetricState,
        method: MethodLabel,
        scheme: SchemeLabel,
        status: u16,
        route: &RouteLabel,
        route_hash: u64,
        host: &Option<Arc<str>>,
        host_hash: u64,
        latency: Option<f64>,
        req_body_size: u64,
        res_body_size: u64,
    ) -> bool {
        if route.as_str().len() > MAX_CACHED_ROUTE_LEN || host.as_deref().is_some_and(|h| h.len() > MAX_CACHED_HOST_LEN) {
            return false;
        }
        BOUND_HISTOGRAM_CACHE.with(|cache| {
            cache.borrow_mut().record(
                state,
                method,
                scheme,
                status,
                route,
                route_hash,
                host,
                host_hash,
                latency,
                req_body_size,
                res_body_size,
            );
        });
        true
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
    enabled: EnabledMetrics,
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

    /// Enable or disable recording `http.server.request.duration` (enabled by default).
    ///
    /// When disabled, the middleware avoids calling `Instant::now()` on every request.
    pub fn with_request_duration(mut self, enabled: bool) -> Self {
        self.enabled.req_duration = enabled;
        self
    }

    /// Enable or disable recording `http.server.request.body.size` (enabled by default).
    ///
    /// When disabled, the middleware skips inspecting the `Content-Length` header.
    pub fn with_request_body_size(mut self, enabled: bool) -> Self {
        self.enabled.req_body_size = enabled;
        self
    }

    /// Enable or disable recording `http.server.response.body.size` (enabled by default).
    ///
    /// When disabled, the middleware skips counting response body bytes per frame.
    pub fn with_response_body_size(mut self, enabled: bool) -> Self {
        self.enabled.res_body_size = enabled;
        self
    }

    /// Enable or disable recording `http.server.active_requests` (enabled by default).
    ///
    /// When disabled, the middleware skips incrementing and decrementing the active-request counter.
    pub fn with_active_requests(mut self, enabled: bool) -> Self {
        self.enabled.req_active = enabled;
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
            enabled: self.enabled,
            #[cfg(feature = "bound-instruments")]
            state_id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            active_attrs: build_active_attrs(),
            #[cfg(feature = "bound-instruments")]
            bound_active: Arc::new(std::array::from_fn(|_| [OnceLock::new(), OnceLock::new()])),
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
        if self.state.enabled.req_active {
            self.state.add_active(-1, self.method, self.scheme);
        }
    }
}

struct InFlightRequest {
    guard: ActiveRequestGuard,
    start: Option<Instant>,
    path: RouteLabel,
    #[cfg(feature = "bound-instruments")]
    route_hash: u64,
    host: Option<Arc<str>>,
    #[cfg(feature = "bound-instruments")]
    host_hash: u64,
    req_body_size: u64,
}

struct BodyMetrics {
    guard: ActiveRequestGuard,
    start: Option<Instant>,
    path: RouteLabel,
    #[cfg(feature = "bound-instruments")]
    route_hash: u64,
    host: Option<Arc<str>>,
    #[cfg(feature = "bound-instruments")]
    host_hash: u64,
    req_body_size: u64,
    res_body_size: u64,
    status: u16,
}

impl BodyMetrics {
    #[inline(never)]
    fn record(&mut self) {
        let enabled = self.guard.state.enabled;
        if !enabled.any_histogram() {
            return;
        }

        let latency = self.start.map(|s| s.elapsed().as_secs_f64());

        #[cfg(feature = "bound-instruments")]
        if bound_cache::try_record_bound(
            &self.guard.state,
            self.guard.method,
            self.guard.scheme,
            self.status,
            &self.path,
            self.route_hash,
            &self.host,
            self.host_hash,
            latency,
            self.req_body_size,
            self.res_body_size,
        ) {
            return;
        }

        let route_val = std::mem::replace(&mut self.path, RouteLabel::Empty).into_value();
        let host_val = match self.host.take() {
            Some(h) => Value::from(h),
            None => Value::from("unknown"),
        };

        // Keep keys sorted lexicographically so opentelemetry_sdk's ValueMap
        // stores a single entry per series instead of duplicating unsorted + sorted keys.
        let labels = [
            KeyValue::new(HTTP_REQUEST_METHOD, self.guard.method.as_str()),
            KeyValue::new(HTTP_RESPONSE_STATUS_CODE, i64::from(self.status)),
            KeyValue::new(HTTP_ROUTE, route_val),
            // server.address: Name of the local HTTP server that received the request.
            // Determined by using the first of the following that applies
            //
            // 1. The primary server name of the matched virtual host. MUST only include host identifier.
            // 2. Host identifier of the request target if it's sent in absolute-form.
            // 3. Host identifier of the Host header
            KeyValue::new(SERVER_ADDRESS, host_val),
            KeyValue::new(URL_SCHEME, self.guard.scheme.as_str()),
        ];

        let metric = &self.guard.state.metric;
        if enabled.req_body_size {
            metric.req_body_size.record(self.req_body_size, &labels);
        }
        if enabled.res_body_size {
            metric.res_body_size.record(self.res_body_size, &labels);
        }
        if let Some(latency) = latency {
            metric.req_duration.record(latency, &labels);
        }
    }
}

impl Drop for BodyMetrics {
    #[inline]
    fn drop(&mut self) {
        if self.guard.state.enabled.any_histogram() {
            self.record();
        }
        // `self.guard` drops right after `drop` returns, decrementing `req_active` by -1 if enabled.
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
                        if metrics.guard.state.enabled.res_body_size {
                            metrics.res_body_size = metrics.res_body_size.saturating_add(data.remaining() as u64);
                        }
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

impl<S, R, ResBody> Service<Request<R>> for HttpMetrics<S>
where
    S: Service<Request<R>, Response = Response<ResBody>>,
    ResBody: HttpBody,
{
    type Response = Response<ResponseBody<ResBody>>;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, req: Request<R>) -> Self::Future {
        let enabled = self.state.enabled;
        if !enabled.any() {
            return ResponseFuture {
                inner: self.service.call(req),
                inflight: None,
            };
        }

        let matched_path = req.extensions().get::<MatchedPath>().map(MatchedPath::as_str);
        if (self.state.skipper.skip)(matched_path.unwrap_or("")) {
            return ResponseFuture {
                inner: self.service.call(req),
                inflight: None,
            };
        }

        let need_histograms = enabled.any_histogram();
        let method = MethodLabel::from_http(req.method());
        let (path, route_hash) = if need_histograms {
            intern_route(matched_path)
        } else {
            (RouteLabel::Empty, 0)
        };

        let headers = req.headers();
        let header_count = headers.len();
        let mut known_headers = 0usize;

        let (host, host_hash) = if need_histograms && header_count > 0 {
            match headers.get(http::header::HOST) {
                Some(v) => {
                    known_headers += 1;
                    intern_host_value(v)
                }
                None => (None, 0),
            }
        } else {
            (None, 0)
        };

        let req_body_size = if enabled.req_body_size && known_headers < header_count {
            match headers.get(http::header::CONTENT_LENGTH) {
                Some(v) => {
                    known_headers += 1;
                    parse_ascii_u64(v.as_bytes()).unwrap_or(0)
                }
                None => 0,
            }
        } else {
            0
        };

        let scheme = if self.state.is_tls {
            SchemeLabel::Https
        } else if known_headers == header_count {
            SchemeLabel::Http
        } else {
            detect_scheme(false, headers)
        };

        let start = enabled.req_duration.then(Instant::now);

        let inner = self.service.call(req);

        // ref https://github.com/open-telemetry/semantic-conventions/blob/main/docs/http/http-metrics.md#metric-httpserveractive_requests
        // http.request.method and url.scheme is required
        //
        // Incremented only after the inner `call` succeeded, so a panic there cannot
        // leak a `+1`; every other exit path is balanced by `ActiveRequestGuard::drop`.
        if enabled.req_active {
            self.state.add_active(1, method, scheme);
        }

        #[cfg(not(feature = "bound-instruments"))]
        let _ = (route_hash, host_hash);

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
                #[cfg(feature = "bound-instruments")]
                route_hash,
                host,
                #[cfg(feature = "bound-instruments")]
                host_hash,
                req_body_size,
            }),
        }
    }
}

/// Fast ASCII decimal `u64` parser for HTTP `Content-Length` headers (`1*DIGIT` per RFC 9110).
/// Avoids UTF-8 validation and generic radix parsing overhead.
#[inline]
fn parse_ascii_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in bytes {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(d))?;
    }
    Some(acc)
}

#[cfg(test)]
#[inline]
fn compute_request_body_size<T>(req: &Request<T>) -> u64 {
    req.headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| parse_ascii_u64(v.as_bytes()))
        .unwrap_or(0)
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
                // Drop InFlightRequest -> ActiveRequestGuard decrements active_requests.
                let _ = this.inflight.take();
                return Ready(Err(err));
            }
        };

        let metrics = match this.inflight.take() {
            None => None,
            Some(inflight) => {
                let needs_body_tracking = inflight.guard.state.enabled.needs_body_tracking();
                let body_metrics = BodyMetrics {
                    guard: inflight.guard,
                    start: inflight.start,
                    path: inflight.path,
                    #[cfg(feature = "bound-instruments")]
                    route_hash: inflight.route_hash,
                    host: inflight.host,
                    #[cfg(feature = "bound-instruments")]
                    host_hash: inflight.host_hash,
                    req_body_size: inflight.req_body_size,
                    res_body_size: 0,
                    status: response.status().as_u16(),
                };
                if !needs_body_tracking || response.body().is_end_stream() {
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
                                assert!(get("server.address").is_some());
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

        let full_svc = layer.layer(tower::service_fn(|_req: Request<axum::body::Body>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"payload-full"))))
        }));
        let empty_svc = layer.layer(tower::service_fn(|_req: Request<axum::body::Body>| async {
            let mut res = Response::new(Empty::<Bytes>::new());
            *res.status_mut() = StatusCode::NO_CONTENT;
            Ok::<_, Infallible>(res)
        }));
        let pending_svc = layer.layer(tower::service_fn(|_req: Request<axum::body::Body>| async {
            std::future::pending::<Result<Response<Empty<Bytes>>, Infallible>>().await
        }));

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
                let mut svc = layer_c.layer(tower::service_fn(move |_req: Request<axum::body::Body>| {
                    let b = body_slot_svc.lock().unwrap().take().unwrap();
                    async move { Ok::<_, Infallible>(Response::new(b)) }
                }));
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
                let mut svc = layer_c.layer(tower::service_fn(move |_req: Request<axum::body::Body>| {
                    let b = body_slot_svc.lock().unwrap().take().unwrap();
                    async move { Ok::<_, Infallible>(Response::new(b)) }
                }));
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
                let mut svc = layer_c.layer(tower::service_fn(move |_req: Request<axum::body::Body>| {
                    let b = body_slot_svc.lock().unwrap().take().unwrap();
                    async move { Ok::<_, Infallible>(Response::new(b)) }
                }));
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

        let mut full_svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"hello world"))))
        }));
        let mut stream_svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(FourChunkBody(4)))
        }));

        // Warm up caches and OTel series lookup tables.
        for _ in 0..100 {
            let mut req = Request::builder().method("GET").uri("/test").body(()).unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = full_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }

        let t0 = Instant::now();
        for _ in 0..ITERS {
            let mut req = Request::builder().method("GET").uri("/test").body(()).unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = full_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let full_elapsed = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..ITERS {
            let mut req = Request::builder().method("GET").uri("/stream").body(()).unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = stream_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let stream_elapsed = t1.elapsed();

        let t2 = Instant::now();
        let duration_only_layer = HttpMetricsLayerBuilder::new()
            .with_request_body_size(false)
            .with_response_body_size(false)
            .with_active_requests(false)
            .with_provider(provider.clone())
            .build();
        let mut duration_only_svc = duration_only_layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"hello world"))))
        }));
        for _ in 0..100 {
            let mut req = Request::builder().method("GET").uri("/test").body(()).unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = duration_only_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let t_dur = Instant::now();
        for _ in 0..ITERS {
            let mut req = Request::builder().method("GET").uri("/test").body(()).unwrap();
            req.headers_mut()
                .insert(axum::http::header::HOST, HeaderValue::from_static("api.example.com"));
            let res = duration_only_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let duration_only_elapsed = t_dur.elapsed();
        let _ = t2;

        // Skipped path via Router (so MatchedPath="/healthz" is populated)
        let app = Router::<()>::new().route("/healthz", get(|| async { "ok" })).layer(layer);
        let mut router_svc = app;
        let t3 = Instant::now();
        for _ in 0..ITERS {
            let req = Request::builder()
                .method("GET")
                .uri("/healthz")
                .body(axum::body::Body::empty())
                .unwrap();
            let res = router_svc.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        let skip_elapsed = t3.elapsed();

        let full_ns = full_elapsed.as_nanos() as f64 / ITERS as f64;
        let stream_ns = stream_elapsed.as_nanos() as f64 / ITERS as f64;
        let duration_only_ns = duration_only_elapsed.as_nanos() as f64 / ITERS as f64;
        let skip_ns = skip_elapsed.as_nanos() as f64 / ITERS as f64;
        println!(
            "Benchmark ({ITERS} iters): full={full_ns:.1} ns/req ({:.0} req/s), duration-only={duration_only_ns:.1} ns/req ({:.0} req/s), 4-chunk-stream={stream_ns:.1} ns/req ({:.0} req/s), skipped-router={skip_ns:.1} ns/req ({:.0} req/s)",
            1e9 / full_ns,
            1e9 / duration_only_ns,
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
        use crate::{
            hash_bytes_u64, hash_str_u64, intern_route, RouteCache, RouteLabel, StaticRoutePool, MAX_CACHED_ROUTE_LEN,
            MAX_STATIC_ROUTES, MAX_STATIC_ROUTE_BYTES, ROUTE_CACHE_SETS,
        };
        use std::collections::HashSet;

        // 1. Verify hash_bytes_u64 across all tail/alignment lengths 0..=33 (including NUL byte differentiation).
        let mut seen_hashes = HashSet::new();
        for len in 0..=33usize {
            let buf: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(1)).collect();
            let h = hash_bytes_u64(&buf);
            assert_eq!(h, hash_bytes_u64(&buf), "hash must be deterministic");
            assert!(seen_hashes.insert(h), "unexpected hash collision at len={len}");
        }
        assert_ne!(hash_bytes_u64(b""), hash_bytes_u64(b"\0"));
        assert_ne!(hash_bytes_u64(b"\0"), hash_bytes_u64(b"\0\0"));

        // 2. Empty and None routes resolve to RouteLabel::Empty with hash 0.
        assert_eq!(intern_route(None), (RouteLabel::Empty, 0));
        assert_eq!(intern_route(Some("")), (RouteLabel::Empty, 0));

        // 3. Static route interning reuses identical &'static str pointer (zero atomics).
        let (s1, h1) = intern_route(Some("/static/route/{id}"));
        let (s2, h2) = intern_route(Some("/static/route/{id}"));
        assert_eq!(h1, h2);
        assert_eq!(h1, hash_str_u64("/static/route/{id}"));
        match (&s1, &s2) {
            (RouteLabel::Static(a), RouteLabel::Static(b)) => assert!(std::ptr::eq(*a, *b)),
            other => panic!("expected RouteLabel::Static reuse, got {other:?}"),
        }
        assert!(s1.eq_fast(&s2));
        assert_eq!(s1.to_value(), opentelemetry::Value::from("/static/route/{id}"));

        // 4. Test 2-way TLS cache hit, MRU promotion, and LRU eviction using Shared labels.
        let alloc_shared = |s: &str| RouteLabel::Shared(Arc::from(s));
        let mut cache = RouteCache::new();
        let (first, _) = cache.intern_with("/users/{id}", alloc_shared);
        let (second, _) = cache.intern_with("/users/{id}", alloc_shared);
        match (&first, &second) {
            (RouteLabel::Shared(a), RouteLabel::Shared(b)) => {
                assert!(Arc::ptr_eq(a, b), "repeat lookup must reuse cached Arc<str>");
            }
            _ => unreachable!(),
        }

        // Find 3 distinct routes colliding in the exact same 2-way associative set.
        let target_bucket = (hash_str_u64("/collide/0") as usize) & (ROUTE_CACHE_SETS - 1);
        let mut colliding = vec![String::from("/collide/0")];
        for i in 1..10_000usize {
            let candidate = format!("/collide/{i}");
            if ((hash_str_u64(&candidate) as usize) & (ROUTE_CACHE_SETS - 1)) == target_bucket {
                colliding.push(candidate);
                if colliding.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(colliding.len(), 3);

        let unwrap_arc = |label: RouteLabel| match label {
            RouteLabel::Shared(a) => a,
            other => panic!("expected Shared, got {other:?}"),
        };

        let r1 = unwrap_arc(cache.intern_with(&colliding[0], alloc_shared).0);
        let r2 = unwrap_arc(cache.intern_with(&colliding[1], alloc_shared).0);
        // Access r1 in way 1 -> must hit and promote r1 to way 0 (MRU).
        let r1_again = unwrap_arc(cache.intern_with(&colliding[0], alloc_shared).0);
        assert!(Arc::ptr_eq(&r1, &r1_again));

        // Inserting r3 evicts way 1 (r2), keeping r1 cached in way 1.
        let r3 = unwrap_arc(cache.intern_with(&colliding[2], alloc_shared).0);
        let r1_after_evict = unwrap_arc(cache.intern_with(&colliding[0], alloc_shared).0);
        let r3_again = unwrap_arc(cache.intern_with(&colliding[2], alloc_shared).0);
        assert!(Arc::ptr_eq(&r1, &r1_after_evict), "MRU route r1 must survive eviction");
        assert!(Arc::ptr_eq(&r3, &r3_again), "newly inserted route r3 must be cached");

        let r2_reallocated = unwrap_arc(cache.intern_with(&colliding[1], alloc_shared).0);
        assert!(!Arc::ptr_eq(&r2, &r2_reallocated), "LRU route r2 must have been evicted");

        // 5. Oversized route (> MAX_CACHED_ROUTE_LEN) bypasses TLS cache without evicting entries.
        let (hot, _) = intern_route(Some("/hot/route"));
        let oversized = format!("/{}", "a".repeat(MAX_CACHED_ROUTE_LEN + 10));
        let (oversized_label, oversized_hash) = intern_route(Some(&oversized));
        assert_eq!(oversized_hash, 0);
        assert_eq!(oversized_label.as_str(), oversized.as_str());
        assert!(matches!(oversized_label, RouteLabel::Shared(_)));
        let (hot_after, _) = intern_route(Some("/hot/route"));
        assert!(hot.eq_fast(&hot_after));

        // 6. Isolated StaticRoutePool: count cap (> MAX_STATIC_ROUTES) falls back to RouteLabel::Shared.
        let mut pool = StaticRoutePool::new();
        for i in 0..MAX_STATIC_ROUTES {
            let r = format!("/r/{i}");
            assert!(matches!(pool.intern(&r), RouteLabel::Static(_)));
        }
        // Re-interning an existing static route still returns Static(&'static str).
        assert!(matches!(pool.intern("/r/0"), RouteLabel::Static(_)));
        // The (MAX_STATIC_ROUTES + 1)-th distinct route falls back to Shared(Arc<str>).
        assert!(matches!(pool.intern("/r/overflow"), RouteLabel::Shared(_)));

        // 7. Isolated StaticRoutePool: byte cap (> MAX_STATIC_ROUTE_BYTES) falls back to RouteLabel::Shared.
        let mut byte_pool = StaticRoutePool::new();
        let chunk = format!("/{}", "x".repeat(255)); // 256 bytes each
        let fits = MAX_STATIC_ROUTE_BYTES / chunk.len();
        for i in 0..fits {
            let s = format!("/{i:04}{}", "x".repeat(chunk.len() - 5));
            assert!(matches!(byte_pool.intern(&s), RouteLabel::Static(_)));
        }
        let extra = format!("/extra{}", "y".repeat(64));
        assert!(matches!(byte_pool.intern(&extra), RouteLabel::Shared(_)));
    }

    #[test]
    fn test_unit_host_cache_mru_eviction_and_dos_bounds() {
        use crate::{hash_str_u64, intern_host, HostCache, MAX_CACHED_HOST_LEN};
        use axum::http::{header, HeaderMap, HeaderValue};

        assert!(intern_host(&HeaderMap::new()).is_none());

        let mut h_unknown = HeaderMap::new();
        h_unknown.insert(header::HOST, HeaderValue::from_static("unknown"));
        assert!(intern_host(&h_unknown).is_none());

        let mut h_invalid = HeaderMap::new();
        h_invalid.insert(header::HOST, HeaderValue::from_bytes(&[0xFF]).unwrap());
        assert!(intern_host(&h_invalid).is_none());

        let mut cache = HostCache::new();
        let (h1, hash1) = cache.intern("a.example.com");
        assert_eq!(hash1, hash_str_u64("a.example.com"));
        let (h1_hit, hash1_hit) = cache.intern("a.example.com");
        assert!(Arc::ptr_eq(&h1, &h1_hit));
        assert_eq!(hash1, hash1_hit);
        let (h2, _) = cache.intern("b.example.com");
        let (h3, _) = cache.intern("c.example.com");
        let (h4, _) = cache.intern("d.example.com");

        // Promote h1 from slot 3 to slot 0 (swapping with h4 -> slots: [h1, h3, h2, h4]).
        assert!(Arc::ptr_eq(&h1, &cache.intern("a.example.com").0));
        // Inserting h5 shifts right, evicting slot 3 (h4) while retaining h1, h3, h2, h5.
        let (h5, _) = cache.intern("e.example.com");
        assert!(Arc::ptr_eq(&h1, &cache.intern("a.example.com").0));
        assert!(Arc::ptr_eq(&h2, &cache.intern("b.example.com").0));
        assert!(Arc::ptr_eq(&h3, &cache.intern("c.example.com").0));
        assert!(Arc::ptr_eq(&h5, &cache.intern("e.example.com").0));
        assert!(!Arc::ptr_eq(&h4, &cache.intern("d.example.com").0));

        // Oversized Host (> MAX_CACHED_HOST_LEN) bypasses TLS cache without evicting valid hosts.
        let mut h_normal = HeaderMap::new();
        h_normal.insert(header::HOST, HeaderValue::from_static("stable.example.com"));
        let cached = intern_host(&h_normal).unwrap();

        let long_host = format!("{}.example.com", "x".repeat(MAX_CACHED_HOST_LEN));
        let mut h_long = HeaderMap::new();
        h_long.insert(header::HOST, HeaderValue::from_str(&long_host).unwrap());
        let long_arc = intern_host(&h_long).unwrap();
        assert_eq!(long_arc.as_ref(), long_host.as_str());
        assert!(Arc::ptr_eq(&cached, &intern_host(&h_normal).unwrap()));
    }

    #[tokio::test]
    async fn test_unit_parse_ascii_u64_and_known_header_fast_path() {
        use crate::parse_ascii_u64;
        use axum::http::{header, HeaderName, HeaderValue, Request, Response};
        use http_body_util::{BodyExt, Empty};
        use opentelemetry::Value;
        use std::convert::Infallible;
        use tower::{Layer, Service};

        // 1. Direct ASCII u64 parser edge cases
        assert_eq!(parse_ascii_u64(b""), None);
        assert_eq!(parse_ascii_u64(b"0"), Some(0));
        assert_eq!(parse_ascii_u64(b"42"), Some(42));
        assert_eq!(parse_ascii_u64(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_ascii_u64(b"18446744073709551616"), None); // u64::MAX + 1 overflow
        assert_eq!(parse_ascii_u64(b"99999999999999999999"), None); // mul overflow
        assert_eq!(parse_ascii_u64(b"+10"), None);
        assert_eq!(parse_ascii_u64(b"-1"), None);
        assert_eq!(parse_ascii_u64(b" 10"), None);
        assert_eq!(parse_ascii_u64(b"10 "), None);
        assert_eq!(parse_ascii_u64(b"12a3"), None);
        assert_eq!(parse_ascii_u64(&[0xFF]), None);

        // 2. Duplicate Host header + X-Forwarded-Proto: https must NOT be skipped by known_headers fast-path.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();
        let mut svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Empty::<axum::body::Bytes>::new()))
        }));

        let mut req_dup = Request::builder().method("POST").uri("/dup").body(()).unwrap();
        req_dup
            .headers_mut()
            .append(header::HOST, HeaderValue::from_static("dup.example.com"));
        req_dup
            .headers_mut()
            .append(header::HOST, HeaderValue::from_static("dup2.example.com"));
        req_dup.headers_mut().insert(
            HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static("https"),
        );
        req_dup
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("77"));
        let res = svc.call(req_dup).await.unwrap();
        let _ = res.into_body().collect().await.unwrap();

        let exported = collect_latest_metrics(&exporter, &provider);
        let req_sizes = u64_histogram_points(&exported, "http.server.request.body.size");
        assert_eq!(req_sizes.len(), 1);
        assert_eq!(req_sizes[0].2, 77);
        assert!(req_sizes[0]
            .0
            .iter()
            .any(|(k, v)| k == "url.scheme" && *v == Value::from("https")));

        // 3. Single Host + X-Forwarded-Proto: https with request_body_size disabled must still detect https.
        let (exporter2, provider2) = create_in_memory_provider();
        let layer2 = HttpMetricsLayerBuilder::new()
            .with_request_body_size(false)
            .with_provider(provider2.clone())
            .build();
        let mut svc2 = layer2.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Empty::<axum::body::Bytes>::new()))
        }));
        let mut req_https = Request::builder().method("GET").uri("/tls-hdr").body(()).unwrap();
        req_https
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_static("edge.example.com"));
        req_https.headers_mut().insert(
            HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static("https"),
        );
        let _ = svc2.call(req_https).await.unwrap();

        let exported2 = collect_latest_metrics(&exporter2, &provider2);
        let durs2 = f64_histogram_points(&exported2, "http.server.request.duration");
        assert_eq!(durs2.len(), 1);
        assert!(durs2[0]
            .0
            .iter()
            .any(|(k, v)| k == "url.scheme" && *v == Value::from("https")));
    }

    #[tokio::test]
    async fn test_selective_metric_builder_toggles() {
        use axum::body::Bytes;
        use axum::http::{header, HeaderValue, Request, Response};
        use http_body_util::{BodyExt, Channel, Full};
        use std::convert::Infallible;
        use tower::{Layer, Service};

        // 1. Disable body sizes -> only duration and active_requests recorded.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_request_body_size(false)
            .with_response_body_size(false)
            .with_provider(provider.clone())
            .build();
        let mut svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"hello"))))
        }));
        let mut req = Request::builder().method("POST").uri("/a").body(()).unwrap();
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("100"));
        let res = svc.call(req).await.unwrap();
        let _ = res.into_body().collect().await.unwrap();

        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(f64_histogram_points(&exported, "http.server.request.duration").len(), 1);
        assert_eq!(active_request_values(&exported).len(), 1);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        assert!(u64_histogram_points(&exported, "http.server.request.body.size").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.response.body.size").is_empty());

        // 2. Disable active_requests -> active_requests absent, all 3 histograms recorded.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_active_requests(false)
            .with_provider(provider.clone())
            .build();
        let mut svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"123456"))))
        }));
        let mut req = Request::builder().method("POST").uri("/b").body(()).unwrap();
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("12"));
        let res = svc.call(req).await.unwrap();
        let _ = res.into_body().collect().await.unwrap();

        let exported = collect_latest_metrics(&exporter, &provider);
        assert!(active_request_values(&exported).is_empty());
        assert_eq!(f64_histogram_points(&exported, "http.server.request.duration").len(), 1);
        assert_eq!(u64_histogram_points(&exported, "http.server.request.body.size")[0].2, 12);
        assert_eq!(u64_histogram_points(&exported, "http.server.response.body.size")[0].2, 6);

        // 3. Disable request_duration -> duration absent, sizes + active_requests recorded.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_request_duration(false)
            .with_provider(provider.clone())
            .build();
        let mut svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"xyz"))))
        }));
        let res = svc
            .call(Request::builder().method("GET").uri("/c").body(()).unwrap())
            .await
            .unwrap();
        let _ = res.into_body().collect().await.unwrap();

        let exported = collect_latest_metrics(&exporter, &provider);
        assert!(f64_histogram_points(&exported, "http.server.request.duration").is_empty());
        assert_eq!(active_request_values(&exported)[0].1, 0);
        assert_eq!(u64_histogram_points(&exported, "http.server.response.body.size")[0].2, 3);

        // 4. Active-only on a stream -> stays 1 mid-stream, returns to 0 after drop, 0 histograms.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_request_duration(false)
            .with_request_body_size(false)
            .with_response_body_size(false)
            .with_provider(provider.clone())
            .build();
        let (mut tx, body) = Channel::<Bytes, Infallible>::new(4);
        let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
        let body_slot_svc = Arc::clone(&body_slot);
        let mut svc = layer.layer(tower::service_fn(move |_req: Request<()>| {
            let b = body_slot_svc.lock().unwrap().take().unwrap();
            async move { Ok::<_, Infallible>(Response::new(b)) }
        }));
        let mut res = svc
            .call(Request::builder().method("GET").uri("/active-stream").body(()).unwrap())
            .await
            .unwrap();
        assert_eq!(active_request_values(&collect_latest_metrics(&exporter, &provider))[0].1, 1);
        tx.send_data(Bytes::from_static(b"chunk")).await.unwrap();
        let _ = res.body_mut().frame().await.unwrap().unwrap();
        assert_eq!(active_request_values(&collect_latest_metrics(&exporter, &provider))[0].1, 1);
        drop(res);
        drop(tx);
        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(active_request_values(&exported)[0].1, 0);
        assert!(f64_histogram_points(&exported, "http.server.request.duration").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.request.body.size").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.response.body.size").is_empty());

        // 5. req_body_size-only on a stream -> finalized immediately at response head (while stream is still open).
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_request_duration(false)
            .with_response_body_size(false)
            .with_active_requests(false)
            .with_provider(provider.clone())
            .build();
        let (_tx, body) = Channel::<Bytes, Infallible>::new(4);
        let body_slot = Arc::new(std::sync::Mutex::new(Some(body)));
        let body_slot_svc = Arc::clone(&body_slot);
        let mut svc = layer.layer(tower::service_fn(move |_req: Request<()>| {
            let b = body_slot_svc.lock().unwrap().take().unwrap();
            async move { Ok::<_, Infallible>(Response::new(b)) }
        }));
        let mut req = Request::builder().method("POST").uri("/req-only-stream").body(()).unwrap();
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("256"));
        let res = svc.call(req).await.unwrap();
        // Recorded immediately even before reading or dropping the open stream!
        let exported = collect_latest_metrics(&exporter, &provider);
        assert_eq!(u64_histogram_points(&exported, "http.server.request.body.size")[0].2, 256);
        assert!(active_request_values(&exported).is_empty());
        assert!(f64_histogram_points(&exported, "http.server.request.duration").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.response.body.size").is_empty());
        drop(res);

        // 6. All 4 disabled -> zero metrics of any kind.
        let (exporter, provider) = create_in_memory_provider();
        let layer = HttpMetricsLayerBuilder::new()
            .with_request_duration(false)
            .with_request_body_size(false)
            .with_response_body_size(false)
            .with_active_requests(false)
            .with_provider(provider.clone())
            .build();
        let mut svc = layer.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"noop"))))
        }));
        let res = svc
            .call(Request::builder().method("GET").uri("/off").body(()).unwrap())
            .await
            .unwrap();
        let _ = res.into_body().collect().await.unwrap();
        let exported = collect_latest_metrics(&exporter, &provider);
        assert!(active_request_values(&exported).is_empty());
        assert!(f64_histogram_points(&exported, "http.server.request.duration").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.request.body.size").is_empty());
        assert!(u64_histogram_points(&exported, "http.server.response.body.size").is_empty());
    }

    #[tokio::test]
    async fn test_bound_instruments_multi_provider_isolation_and_eviction() {
        use axum::body::Bytes;
        use axum::http::{header, HeaderValue, Request, Response};
        use http_body_util::{BodyExt, Full};
        use std::convert::Infallible;
        use tower::{Layer, Service};

        // 1. Two distinct SdkMeterProviders on the same thread must never collide in TLS caches.
        let (exporter1, provider1) = create_in_memory_provider();
        let (exporter2, provider2) = create_in_memory_provider();
        let layer1 = HttpMetricsLayerBuilder::new().with_provider(provider1.clone()).build();
        let layer2 = HttpMetricsLayerBuilder::new().with_provider(provider2.clone()).build();

        let mut app1 = Router::<()>::new()
            .route("/shared-route", get(|| async { "aaaa" }))
            .layer(layer1);
        let mut app2 = Router::<()>::new()
            .route("/shared-route", get(|| async { "bbbbbbbb" }))
            .layer(layer2);

        for _ in 0..3 {
            let mut req = Request::builder()
                .method("GET")
                .uri("/shared-route")
                .body(axum::body::Body::empty())
                .unwrap();
            req.headers_mut()
                .insert(header::HOST, HeaderValue::from_static("iso.example.com"));
            let res = app1.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }
        for _ in 0..5 {
            let mut req = Request::builder()
                .method("GET")
                .uri("/shared-route")
                .body(axum::body::Body::empty())
                .unwrap();
            req.headers_mut()
                .insert(header::HOST, HeaderValue::from_static("iso.example.com"));
            let res = app2.call(req).await.unwrap();
            let _ = res.into_body().collect().await.unwrap();
        }

        let m1 = collect_latest_metrics(&exporter1, &provider1);
        let m2 = collect_latest_metrics(&exporter2, &provider2);
        let s1 = u64_histogram_points(&m1, "http.server.response.body.size");
        let s2 = u64_histogram_points(&m2, "http.server.response.body.size");
        assert_eq!(s1.len(), 1);
        assert_eq!(s1[0].1, 3);
        assert_eq!(s1[0].2, 12); // 3 * 4B
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].1, 5);
        assert_eq!(s2[0].2, 40); // 5 * 8B
        assert_eq!(active_request_values(&m1)[0].1, 0);
        assert_eq!(active_request_values(&m2)[0].1, 0);

        // 2. Churn > 300 unique series through the 256-slot TLS BoundHistogramCache (2 hits each)
        //    plus an oversized Host header (> MAX_CACHED_HOST_LEN), verifying zero lost observations.
        let (exporter3, provider3) = create_in_memory_provider();
        let layer3 = HttpMetricsLayerBuilder::new().with_provider(provider3.clone()).build();
        let mut svc3 = layer3.layer(tower::service_fn(|_req: Request<()>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
        }));

        const UNIQUE_HOSTS: usize = 320;
        for _round in 0..2 {
            for i in 0..UNIQUE_HOSTS {
                let mut req = Request::builder().method("GET").uri("/churn").body(()).unwrap();
                req.headers_mut().insert(
                    header::HOST,
                    HeaderValue::from_str(&format!("h{i}.churn.example.com")).unwrap(),
                );
                let res = svc3.call(req).await.unwrap();
                let _ = res.into_body().collect().await.unwrap();
            }
        }
        // Oversized Host header (> MAX_CACHED_HOST_LEN) falls back cleanly to unbound recording.
        let oversized_host = format!("{}.example.com", "z".repeat(crate::MAX_CACHED_HOST_LEN));
        let mut req_big = Request::builder().method("GET").uri("/churn").body(()).unwrap();
        req_big
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_str(&oversized_host).unwrap());
        let res_big = svc3.call(req_big).await.unwrap();
        let _ = res_big.into_body().collect().await.unwrap();

        let m3 = collect_latest_metrics(&exporter3, &provider3);
        let dur3 = f64_histogram_points(&m3, "http.server.request.duration");
        let total_count: u64 = dur3.iter().map(|(_, c, _)| *c).sum();
        assert_eq!(total_count, (UNIQUE_HOSTS * 2 + 1) as u64);
        assert_eq!(dur3.len(), UNIQUE_HOSTS + 1);
        let size3 = u64_histogram_points(&m3, "http.server.response.body.size");
        let total_bytes: u64 = size3.iter().map(|(_, _, s)| *s).sum();
        assert_eq!(total_bytes, ((UNIQUE_HOSTS * 2 + 1) * 2) as u64);
        assert_eq!(active_request_values(&m3)[0].1, 0);
    }

    #[test]
    fn test_unit_compute_request_body_size() {
        use crate::compute_request_body_size;
        use axum::http::{header, HeaderValue, Request};

        let req_missing = Request::builder().body(()).unwrap();
        assert_eq!(compute_request_body_size(&req_missing), 0);

        for (raw, expected) in [
            ("0", 0u64),
            ("1024", 1024),
            ("5000000000", 5_000_000_000),
            ("abc", 0),
            ("-5", 0),
        ] {
            let mut req = Request::builder().body(()).unwrap();
            req.headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from_static(raw));
            assert_eq!(compute_request_body_size(&req), expected);
        }

        let mut req_non_utf8 = Request::builder().body(()).unwrap();
        req_non_utf8
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_bytes(&[0xFF]).unwrap());
        assert_eq!(compute_request_body_size(&req_non_utf8), 0);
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

        let mut svc = layer.layer(tower::service_fn(|_req: Request<()>| {
            std::future::ready(Ok::<_, Infallible>(Response::new(SizedTestBody(Some(Bytes::from_static(
                b"0123456789abcdef",
            ))))))
        }));

        let req = Request::builder()
            .method(Method::from_bytes(b"PURGE").unwrap())
            .uri("/no-matched-path")
            .body(())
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
        assert_eq!(get_attr("server.address"), Some(Value::from("unknown")));
        assert_eq!(get_attr("url.scheme"), Some(Value::from("https")));
        assert_eq!(get_attr("http.response.status_code"), Some(Value::I64(200)));

        // 2. Verify inner Service error decrements active_requests and records 0 histograms.
        let (exporter_err, provider_err) = create_in_memory_provider();
        let layer_err = HttpMetricsLayerBuilder::new().with_provider(provider_err.clone()).build();
        let mut err_svc = layer_err.layer(tower::service_fn(|_req: Request<()>| async {
            Err::<Response<axum::body::Body>, &'static str>("inner failure")
        }));

        let err = err_svc
            .call(Request::builder().method("GET").uri("/fail").body(()).unwrap())
            .await
            .unwrap_err();
        assert_eq!(err, "inner failure");

        let exported_err = collect_latest_metrics(&exporter_err, &provider_err);
        assert_eq!(active_request_values(&exported_err)[0].1, 0);
        assert!(f64_histogram_points(&exported_err, "http.server.request.duration").is_empty());
        assert!(u64_histogram_points(&exported_err, "http.server.response.body.size").is_empty());
    }
}
