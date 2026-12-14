# axum-otel-metrics

[![Build status](https://github.com/ttys3/axum-otel-metrics/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/ttys3/axum-otel-metrics/actions/workflows/rust.yml)
[![Crates.io](https://img.shields.io/crates/v/axum-otel-metrics)](https://crates.io/crates/axum-otel-metrics)
[![Documentation](https://docs.rs/axum-otel-metrics/badge.svg)](https://docs.rs/axum-otel-metrics)

axum OpenTelemetry metrics middleware with OTLP exporter

follows [Semantic Conventions for HTTP Metrics](https://github.com/open-telemetry/semantic-conventions/blob/main/docs/http/http-metrics.md)

[axum](https://github.com/tokio-rs/axum) is an ergonomic and modular web framework built with Tokio, Tower, and Hyper

## Note: Prometheus exporter is removed now

> Development of the Prometheus exporter has been discontinued. See the related
> [issue](https://github.com/open-telemetry/opentelemetry-rust/issues/2451). This
> crate depends on the unmaintained `protobuf` crate and has unresolved security
> vulnerabilities. Version 0.29 will be the final release.
> 
> For Prometheus integration, we strongly recommend using the [OTLP] exporter
> instead. Prometheus [natively supports
> OTLP](https://prometheus.io/docs/guides/opentelemetry/#enable-the-otlp-receiver),
> providing a more stable and actively maintained solution.
> for more details please check https://github.com/open-telemetry/opentelemetry-rust/blob/opentelemetry-0.30.0/opentelemetry-prometheus/README.md
> and https://github.com/ttys3/axum-otel-metrics/issues/176


## Best Practices

For a detailed guide on configuration, avoiding memory leaks (cardinality limits), optimizing performance, and ensuring graceful shutdown, please refer to our [OpenTelemetry Metrics Best Practices](docs/metrics-best-practices.md) guide.

## Usage

Uses the [OTLP Exporter](https://opentelemetry.io/docs/specs/otel/metrics/sdk_exporters/otlp/) to send metrics to OpenTelemetry collector.

You can configure it via environment variables:
- `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`

`OTEL_EXPORTER_OTLP_ENDPOINT` default value:
- gRPC: `http://localhost:4317`
- HTTP: `http://localhost:4318`

`OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` default value:
- gRPC: `http://localhost:4317`
- HTTP: `http://localhost:4318/v1/metrics`

> For more details, see https://opentelemetry.io/docs/languages/sdk-configuration/otlp-exporter/#endpoint-configuration

```rust
use axum_otel_metrics::HttpMetricsLayerBuilder;
use axum::{response::Html, routing::get, Router};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use opentelemetry::global;
 
let exporter = opentelemetry_otlp::MetricExporter::builder()
    .with_http()
    .with_temporality(Temporality::default())
    .build()
    .unwrap();
 
let reader = PeriodicReader::builder(exporter)
    .with_interval(std::time::Duration::from_secs(30))
    .build();

let provider = SdkMeterProvider::builder()
    .with_reader(reader)
    .build();

// Force flush and shutdown the provider when the server terminates:
// provider.shutdown()?;

global::set_meter_provider(provider.clone());

let metrics = HttpMetricsLayerBuilder::new()
    .build();

let app = Router::new()
    .route("/", get(handler))
    .route("/hello", get(handler))
    .route("/world", get(handler))
    // add the metrics middleware
    .layer(metrics);

async fn handler() -> Html<&'static str> {
    Html("<h1>Hello, World!</h1>")
}
```

## Exported Metrics

The following metrics are exported following OpenTelemetry semantic conventions:

**http.server.active_requests** (UpDownCounter)
- The number of active HTTP requests
- Labels: `http.request.method`, `url.scheme`

**http.server.request.duration** (Histogram)
- The HTTP request latencies in seconds, measured until the response body finishes streaming
- Labels: `http.request.method`, `http.route`, `http.response.status_code`, `url.scheme`, and
  `server.address` when configured (see below)
- When the inner service returns `Err` (no response sent), `http.response.status_code` is
  omitted and `error.type` is set to `_OTHER`

**http.server.request.body.size** (Histogram)
- The HTTP request sizes in bytes: `Content-Length` when present; otherwise (e.g. chunked
  uploads) the bytes the handler read before the response finished. Bytes the handler never
  reads, such as an upload rejected early with 401, are not counted in that case
- Labels: same as `http.server.request.duration`

**http.server.response.body.size** (Histogram)
- The HTTP response sizes in bytes actually sent
- Labels: same as `http.server.request.duration`

### `server.address`

The `Host` header is chosen by the client, so recording it verbatim would let anyone create an
unbounded number of time series. By default `server.address` is therefore omitted (it is
Opt-In in the HTTP semantic conventions).
Configure it on the builder:

```rust
use std::sync::Arc;
use axum_otel_metrics::HttpMetricsLayerBuilder;

// A single server name (the semconv "primary server name of the matched virtual host"):
let metrics = HttpMetricsLayerBuilder::new()
    .with_server_address("api.example.com")
    .build();

// Or map the request host (port stripped, taken from the URI authority / HTTP/2 `:authority`,
// else the `Host` header) onto an allow-list; anything else omits `server.address`:
let allowed: Vec<Arc<str>> = vec![Arc::from("api.example.com"), Arc::from("www.example.com")];
let metrics = HttpMetricsLayerBuilder::new()
    .with_server_address_fn(move |host| allowed.iter().find(|a| a.eq_ignore_ascii_case(host)).cloned())
    .build();
```

## Performance Tuning

### Selective Metric Toggles

All four instruments are enabled by default. For latency-critical services that only need a subset (for example, `http.server.request.duration` only), disable unneeded instruments on `HttpMetricsLayerBuilder` to skip their header lookups, `Instant::now()`, frame byte counting, and SDK calls:

```rust
let metrics = HttpMetricsLayerBuilder::new()
    .with_request_body_size(false)
    .with_response_body_size(false)
    .with_active_requests(false)
    .build();
```

### Opt-in `bound-instruments` Feature (OpenTelemetry 0.33+)

Enable the `bound-instruments` feature to pre-bind `BoundUpDownCounter` and thread-local `BoundHistogram` handles per metric series, bypassing OpenTelemetry SDK attribute hashing and map lookups on hot paths.

```toml
[dependencies]
axum-otel-metrics = { version = "0.14", features = ["bound-instruments"] }
opentelemetry_sdk = { version = "0.33", features = ["rt-tokio"] }
```

The feature also turns on `experimental_metrics_bound_instruments` in `opentelemetry_sdk` (through Cargo feature unification), so you don't need to enable it yourself. Without that SDK feature, every bound handle would be a no-op and measurements would be silently dropped. Your `opentelemetry_sdk` must be the same 0.33.x release line as this crate's.

Each worker thread drops its cached histogram handles every 60 seconds and binds them again on next use. A handle bound while a stream was at its cardinality limit records into the `otel.metric.overflow=true` series until it is re-bound. While a handle is held, the SDK also can't evict its series under delta temporality. Dropping the cache limits both effects to about one or two intervals.

## OpenTelemetry Rust Status and Releases

https://opentelemetry.io/docs/languages/rust/#status-and-releases

The current status of the major functional components for OpenTelemetry Rust is as follows:

| Traces | Metrics | Logs |
|--------|---------|------|
| [Beta](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/0232-maturity-of-otel.md#beta) | [Stable](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/0232-maturity-of-otel.md#stable) | [Stable](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/0232-maturity-of-otel.md#stable) |

## OpenTelemetry Metrics Exporter

**Push Metric Exporter** https://opentelemetry.io/docs/reference/specification/metrics/sdk/#push-metric-exporter

**Pull Metric Exporter** https://opentelemetry.io/docs/reference/specification/metrics/sdk/#pull-metric-exporter

### exporters

https://opentelemetry.io/docs/reference/specification/metrics/sdk_exporters/

- In-memory https://opentelemetry.io/docs/reference/specification/metrics/sdk_exporters/in-memory/
- OTLP https://opentelemetry.io/docs/reference/specification/metrics/sdk_exporters/otlp/
- Standard output https://opentelemetry.io/docs/reference/specification/metrics/sdk_exporters/stdout/

where is prometheus exporter?


## Metrics Data Model

https://opentelemetry.io/docs/reference/specification/metrics/data-model/

## Related Projects

- https://github.com/nlopes/actix-web-prom - Actix-web middleware to expose Prometheus metrics
- https://github.com/sd2k/rocket_prometheus - Prometheus fairing and handler for Rocket
- https://github.com/Ptrskay3/axum-prometheus - axum-prometheus relies on metrics.rs and its ecosystem to collect and export metrics
