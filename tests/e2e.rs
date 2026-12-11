use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header;
use axum::response::sse::{Event, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::Router;
use axum_otel_metrics::{HttpMetricsLayerBuilder, PathSkipper};
use opentelemetry::Value;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_proto::tonic::collector::metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse};
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoAnyValue;
use opentelemetry_proto::tonic::metrics::v1::metric::Data as ProtoMetricData;
use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value as ProtoNumberValue;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider, Temporality};
use prost::Message;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

type Attrs = Vec<(String, Value)>;

fn create_in_memory_provider() -> (InMemoryMetricExporter, SdkMeterProvider) {
    let exporter = InMemoryMetricExporter::default();
    let reader = PeriodicReader::builder(exporter.clone()).build();
    let provider = SdkMeterProvider::builder().with_reader(reader).build();
    (exporter, provider)
}

fn collect_latest_metrics(exporter: &InMemoryMetricExporter, provider: &SdkMeterProvider) -> Vec<ResourceMetrics> {
    exporter.reset();
    provider.force_flush().unwrap();
    exporter.get_finished_metrics().unwrap()
}

fn active_request_values(metrics: &[ResourceMetrics]) -> Vec<(Attrs, i64)> {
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

fn u64_histogram_points(metrics: &[ResourceMetrics], name: &str) -> Vec<(Attrs, u64, u64)> {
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

fn f64_histogram_points(metrics: &[ResourceMetrics], name: &str) -> Vec<(Attrs, u64, f64)> {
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

fn has_attr(attrs: &[(String, Value)], key: &str, expected: Value) -> bool {
    attrs.iter().any(|(k, v)| k == key && *v == expected)
}

async fn read_http1_head(reader: &mut BufReader<TcpStream>) -> (u16, HashMap<String, String>) {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).await.unwrap();
    assert!(n > 0, "unexpected EOF while reading HTTP status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("missing HTTP status code")
        .parse()
        .expect("invalid HTTP status code");

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    (status, headers)
}

async fn read_next_chunk(reader: &mut BufReader<TcpStream>) -> Option<Vec<u8>> {
    let mut size_line = String::new();
    reader.read_line(&mut size_line).await.unwrap();
    let size_hex = size_line.split(';').next().unwrap().trim();
    let chunk_len = usize::from_str_radix(size_hex, 16).expect("invalid chunk size hex");
    if chunk_len == 0 {
        loop {
            let mut trailer_line = String::new();
            reader.read_line(&mut trailer_line).await.unwrap();
            if trailer_line.trim_end_matches(['\r', '\n']).is_empty() {
                break;
            }
        }
        return None;
    }

    let mut chunk = vec![0u8; chunk_len];
    reader.read_exact(&mut chunk).await.unwrap();
    let mut crlf = [0u8; 2];
    reader.read_exact(&mut crlf).await.unwrap();
    assert_eq!(&crlf, b"\r\n");
    Some(chunk)
}

async fn send_http1_request(reader: &mut BufReader<TcpStream>, raw_request: &[u8]) -> (u16, HashMap<String, String>, Vec<u8>) {
    reader.get_mut().write_all(raw_request).await.unwrap();
    reader.get_mut().flush().await.unwrap();

    let (status, headers) = read_http1_head(reader).await;
    let mut body = Vec::new();

    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        while let Some(chunk) = read_next_chunk(reader).await {
            body.extend_from_slice(&chunk);
        }
    } else if let Some(cl) = headers.get("content-length") {
        let len: usize = cl.parse().unwrap();
        body.resize(len, 0);
        reader.read_exact(&mut body).await.unwrap();
    }

    (status, headers, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_tcp_sse_chunked_nested_route_layer_and_keepalive() {
    let (exporter, provider) = create_in_memory_provider();
    // Allow-list `api.test.local`; any other Host (e.g. `stream.test.local`) omits server.address.
    let api_host: Arc<str> = Arc::from("api.test.local");
    let metrics = HttpMetricsLayerBuilder::new()
        .with_skipper(PathSkipper::new(|p| p == "/healthz"))
        .with_server_address_fn(move |h| (*h == *api_host).then(|| Arc::clone(&api_host)))
        .with_provider(provider.clone())
        .build();

    let nested = Router::new().route("/echo", post(|body: Bytes| async move { body }));

    let app = Router::new()
        .route(
            "/sse",
            get(|| async {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for i in 0..3 {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        let _ = tx.send(Ok(Event::default().data(format!("event-{i}")))).await;
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }),
        )
        .route(
            "/chunked",
            get(|| async {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
                tokio::spawn(async move {
                    for chunk in [
                        Bytes::from_static(b"part-1|"),
                        Bytes::from_static(b"part-2|"),
                        Bytes::from_static(b"part-3|"),
                        Bytes::from_static(b"part-4"),
                    ] {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let _ = tx.send(Ok(chunk)).await;
                    }
                });
                Body::from_stream(ReceiverStream::new(rx))
            }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .nest("/v1", nested)
        .layer(metrics.clone())
        .route("/route-layered", get(|| async { "layered-ok" }).route_layer(metrics));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    // Reuse a single HTTP/1.1 keep-alive TCP connection across all endpoints.
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut reader = BufReader::new(stream);

    // 1. SSE endpoint over real TCP chunked framing
    let (status, headers, sse_body) =
        send_http1_request(&mut reader, b"GET /sse HTTP/1.1\r\nHost: stream.test.local\r\n\r\n").await;
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("text/event-stream"));
    let sse_text = String::from_utf8(sse_body.clone()).unwrap();
    assert!(sse_text.contains("data: event-0"));
    assert!(sse_text.contains("data: event-1"));
    assert!(sse_text.contains("data: event-2"));

    // 2. Chunked binary stream endpoint
    let (status, headers, chunked_body) =
        send_http1_request(&mut reader, b"GET /chunked HTTP/1.1\r\nHost: stream.test.local\r\n\r\n").await;
    assert_eq!(status, 200);
    assert_eq!(headers["transfer-encoding"].to_ascii_lowercase(), "chunked");
    assert_eq!(chunked_body, b"part-1|part-2|part-3|part-4");

    // 3. Nested POST /v1/echo with X-Forwarded-Proto: https and 24-byte body
    let post_payload = b"0123456789abcdefghijklmn";
    assert_eq!(post_payload.len(), 24);
    let post_req = format!(
        "POST /v1/echo HTTP/1.1\r\nHost: api.test.local\r\nX-Forwarded-Proto: https\r\nContent-Length: {}\r\n\r\n",
        post_payload.len()
    );
    let mut post_wire = post_req.into_bytes();
    post_wire.extend_from_slice(post_payload);
    let (status, headers, echo_body) = send_http1_request(&mut reader, &post_wire).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-length"], "24");
    assert_eq!(echo_body, post_payload);

    // 3b. Chunked POST /v1/echo without Content-Length (plain http, so its own series):
    //     request.body.size must count the 18 payload bytes, not record 0.
    let chunked_post = b"POST /v1/echo HTTP/1.1\r\nHost: api.test.local\r\nTransfer-Encoding: chunked\r\n\r\n\
a\r\nchunked-up\r\n8\r\n|load-18\r\n0\r\n\r\n";
    let (status, _, echo_body) = send_http1_request(&mut reader, chunked_post).await;
    assert_eq!(status, 200);
    assert_eq!(echo_body, b"chunked-up|load-18");

    // 4. Route configured via Router::route_layer
    let (status, headers, layered_body) =
        send_http1_request(&mut reader, b"GET /route-layered HTTP/1.1\r\nHost: api.test.local\r\n\r\n").await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-length"], "10");
    assert_eq!(layered_body, b"layered-ok");

    // 5. Skipped /healthz route
    let (status, _, health_body) = send_http1_request(
        &mut reader,
        b"GET /healthz HTTP/1.1\r\nHost: api.test.local\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(health_body, b"ok");

    drop(reader);
    let _ = shutdown_tx.send(());
    server_task.await.unwrap();

    let exported = collect_latest_metrics(&exporter, &provider);

    // Every active_requests series must be back at 0.
    let active = active_request_values(&exported);
    assert!(!active.is_empty());
    for (attrs, val) in &active {
        assert_eq!(*val, 0, "active_requests must be 0 for {attrs:?}");
    }

    let dur_pts = f64_histogram_points(&exported, "http.server.request.duration");
    let res_size_pts = u64_histogram_points(&exported, "http.server.response.body.size");
    let req_size_pts = u64_histogram_points(&exported, "http.server.request.body.size");

    // Verify /healthz was completely skipped.
    assert!(!dur_pts
        .iter()
        .any(|(a, _, _)| has_attr(a, "http.route", Value::from("/healthz"))));

    // Verify /sse duration (>= 100ms) and exact decoded SSE byte size.
    let sse_dur = dur_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/sse")))
        .expect("missing /sse duration");
    assert_eq!(sse_dur.1, 1);
    assert!(sse_dur.2 >= 0.10, "expected /sse duration >= 0.10s, got {:.4}s", sse_dur.2);

    let sse_size = res_size_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/sse")))
        .expect("missing /sse response.body.size");
    assert_eq!(sse_size.1, 1);
    assert_eq!(sse_size.2, sse_body.len() as u64);
    assert!(
        !sse_size.0.iter().any(|(k, _)| k == "server.address"),
        "Host outside the allow-list must not become a server.address value"
    );

    // Verify /chunked records exact payload bytes (27B), not chunked transfer framing overhead.
    let chunked_size = res_size_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/chunked")))
        .expect("missing /chunked response.body.size");
    assert_eq!(chunked_size.1, 1);
    assert_eq!(chunked_size.2, 27);

    // Verify nested POST /v1/echo attributes and request/response body sizes.
    let echo_req_size = req_size_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/v1/echo")) && has_attr(a, "url.scheme", Value::from("https")))
        .expect("missing /v1/echo request.body.size");
    assert!(has_attr(&echo_req_size.0, "http.request.method", Value::from("POST")));
    assert!(has_attr(&echo_req_size.0, "url.scheme", Value::from("https")));
    assert!(has_attr(&echo_req_size.0, "server.address", Value::from("api.test.local")));
    assert!(has_attr(&echo_req_size.0, "http.response.status_code", Value::I64(200)));
    assert_eq!(echo_req_size.1, 1);
    assert_eq!(echo_req_size.2, 24);

    let chunked_req_size = req_size_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/v1/echo")) && has_attr(a, "url.scheme", Value::from("http")))
        .expect("missing chunked /v1/echo request.body.size");
    assert_eq!(chunked_req_size.1, 1);
    assert_eq!(chunked_req_size.2, 18, "chunked request body bytes must be counted");

    let echo_res_size = res_size_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/v1/echo")) && has_attr(a, "url.scheme", Value::from("https")))
        .expect("missing /v1/echo response.body.size");
    assert_eq!(echo_res_size.1, 1);
    assert_eq!(echo_res_size.2, 24);

    // Verify /route-layered route_layer endpoint.
    let layered_size = res_size_pts
        .iter()
        .find(|(a, _, _)| has_attr(a, "http.route", Value::from("/route-layered")))
        .expect("missing /route-layered response.body.size");
    assert_eq!(layered_size.1, 1);
    assert_eq!(layered_size.2, 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_tcp_abrupt_client_disconnect_mid_sse_stream() {
    let (exporter, provider) = create_in_memory_provider();
    let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

    let app = Router::new()
        .route(
            "/live-sse",
            get(|| async {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                tokio::spawn(async move {
                    if tx.send(Ok(Event::default().data("first-live-event"))).await.is_err() {
                        return;
                    }
                    let mut seq = 0u64;
                    loop {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        seq += 1;
                        if tx.send(Ok(Event::default().data(format!("tick-{seq}")))).await.is_err() {
                            break;
                        }
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }),
        )
        .layer(metrics);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    let stream = TcpStream::connect(addr).await.unwrap();
    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(b"GET /live-sse HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    reader.get_mut().flush().await.unwrap();

    let (status, headers) = read_http1_head(&mut reader).await;
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("text/event-stream"));

    // Read the first SSE chunk while keeping the TCP stream open.
    let first_chunk = read_next_chunk(&mut reader).await.expect("expected first SSE chunk");
    let first_chunk_str = String::from_utf8(first_chunk.clone()).unwrap();
    assert!(first_chunk_str.contains("data: first-live-event"));

    // While client is still connected to the SSE stream, active_requests MUST be 1 and duration unrecorded.
    let mid_metrics = collect_latest_metrics(&exporter, &provider);
    let mid_active = active_request_values(&mid_metrics);
    assert_eq!(mid_active.len(), 1);
    assert_eq!(
        mid_active[0].1, 1,
        "active_requests must stay 1 while TCP SSE client is connected"
    );
    assert!(
        f64_histogram_points(&mid_metrics, "http.server.request.duration").is_empty(),
        "duration must not be recorded before client disconnects or stream ends"
    );

    // Force an abortive TCP RST close so Hyper immediately observes broken pipe on the next write.
    let tcp = reader.into_inner();
    tcp.set_zero_linger().unwrap();
    drop(tcp);

    // Wait (bounded) for Hyper's connection task to drop ResponseBody after observing RST/EPIPE.
    let mut final_metrics = Vec::new();
    let mut cleaned_up = false;
    for _ in 0..150 {
        tokio::time::sleep(Duration::from_millis(15)).await;
        final_metrics = collect_latest_metrics(&exporter, &provider);
        let active = active_request_values(&final_metrics);
        if !active.is_empty() && active.iter().all(|(_, v)| *v == 0) {
            cleaned_up = true;
            break;
        }
    }
    assert!(
        cleaned_up,
        "server did not decrement active_requests to 0 after abrupt TCP client disconnect"
    );

    let dur_pts = f64_histogram_points(&final_metrics, "http.server.request.duration");
    assert_eq!(dur_pts.len(), 1);
    assert_eq!(dur_pts[0].1, 1);

    let size_pts = u64_histogram_points(&final_metrics, "http.server.response.body.size");
    assert_eq!(size_pts.len(), 1);
    assert_eq!(size_pts[0].1, 1);
    assert!(
        size_pts[0].2 >= first_chunk.len() as u64,
        "expected recorded bytes >= first chunk ({}), got {}",
        first_chunk.len(),
        size_pts[0].2
    );

    let _ = shutdown_tx.send(());
    server_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_otlp_http_exporter_protobuf_to_local_collector_with_graceful_shutdown() {
    // 1. Start a local OTLP HTTP /v1/metrics mock collector over real TCP.
    let received: Arc<Mutex<Vec<ExportMetricsServiceRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let collector_app = Router::new()
        .route(
            "/v1/metrics",
            post(
                |State(store): State<Arc<Mutex<Vec<ExportMetricsServiceRequest>>>>, body: Bytes| async move {
                    let req = ExportMetricsServiceRequest::decode(body).expect("valid OTLP protobuf payload");
                    store.lock().unwrap().push(req);
                    (
                        [(header::CONTENT_TYPE, "application/x-protobuf")],
                        ExportMetricsServiceResponse::default().encode_to_vec(),
                    )
                        .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&received));

    let collector_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let collector_addr = collector_listener.local_addr().unwrap();
    let (collector_stop_tx, collector_stop_rx) = oneshot::channel::<()>();
    let collector_task = tokio::spawn(async move {
        axum::serve(collector_listener, collector_app)
            .with_graceful_shutdown(async {
                let _ = collector_stop_rx.await;
            })
            .await
            .unwrap();
    });

    // 2. Build OTLP HTTP MetricExporter with a proxy-free blocking client (created off Tokio worker).
    let http_client = std::thread::spawn(|| reqwest::blocking::Client::builder().no_proxy().build().unwrap())
        .join()
        .unwrap();

    let exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_endpoint(format!("http://{collector_addr}/v1/metrics"))
        .with_http_client(http_client)
        .with_temporality(Temporality::default())
        .build()
        .unwrap();

    let reader = PeriodicReader::builder(exporter)
        .with_interval(Duration::from_secs(60))
        .build();
    let provider = SdkMeterProvider::builder().with_reader(reader).build();

    let metrics = HttpMetricsLayerBuilder::new().with_provider(provider.clone()).build();

    // 3. Start the instrumented Axum application server.
    let app = Router::new()
        .route("/hello", get(|| async { Html("<h1>Hello</h1>") }))
        .route(
            "/stream",
            get(|| async {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let _ = tx.send(Ok(Bytes::from_static(b"hello "))).await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let _ = tx.send(Ok(Bytes::from_static(b"stream"))).await;
                });
                Body::from_stream(ReceiverStream::new(rx))
            }),
        )
        .layer(metrics);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let (app_stop_tx, app_stop_rx) = oneshot::channel::<()>();
    let app_task = tokio::spawn(async move {
        axum::serve(app_listener, app)
            .with_graceful_shutdown(async {
                let _ = app_stop_rx.await;
            })
            .await
            .unwrap();
    });

    // 4. Send real HTTP/1.1 requests over TCP to both regular and streaming routes.
    let tcp = TcpStream::connect(app_addr).await.unwrap();
    let mut reader = BufReader::new(tcp);

    let (status, _, hello_body) =
        send_http1_request(&mut reader, b"GET /hello HTTP/1.1\r\nHost: otlp.test.local\r\n\r\n").await;
    assert_eq!(status, 200);
    assert_eq!(hello_body, b"<h1>Hello</h1>");

    let (status, _, stream_body) = send_http1_request(
        &mut reader,
        b"GET /stream HTTP/1.1\r\nHost: otlp.test.local\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(stream_body, b"hello stream");
    drop(reader);

    // 5. Graceful shutdown of app server, then flush/shutdown OTLP provider.
    let _ = app_stop_tx.send(());
    app_task.await.unwrap();

    tokio::task::spawn_blocking(move || provider.shutdown().unwrap())
        .await
        .unwrap();

    let _ = collector_stop_tx.send(());
    collector_task.await.unwrap();

    // 6. Decode and validate exported OTLP protobuf payloads received by the collector.
    let batches = received.lock().unwrap();
    assert!(
        !batches.is_empty(),
        "collector should have received at least one OTLP metrics export"
    );

    let mut seen_scope = false;
    let mut seen_metrics = HashMap::<String, bool>::new();
    let mut stream_duration_sum = None;
    let mut stream_res_size_sum = None;
    let mut hello_res_size_sum = None;
    let mut active_values = Vec::new();

    for req in batches.iter() {
        for rm in &req.resource_metrics {
            for sm in &rm.scope_metrics {
                if sm.scope.as_ref().is_some_and(|s| s.name == "axum-otel-metrics") {
                    seen_scope = true;
                }
                for m in &sm.metrics {
                    seen_metrics.insert(m.name.clone(), true);
                    match &m.data {
                        Some(ProtoMetricData::Histogram(hist)) => {
                            for dp in &hist.data_points {
                                let route = dp.attributes.iter().find_map(|kv| {
                                    if kv.key == "http.route" {
                                        match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                                            Some(ProtoAnyValue::StringValue(s)) => Some(s.as_str()),
                                            _ => None,
                                        }
                                    } else {
                                        None
                                    }
                                });
                                if m.name == "http.server.request.duration" && route == Some("/stream") {
                                    assert_eq!(dp.count, 1);
                                    stream_duration_sum = dp.sum;
                                }
                                if m.name == "http.server.response.body.size" && route == Some("/stream") {
                                    assert_eq!(dp.count, 1);
                                    stream_res_size_sum = dp.sum;
                                }
                                if m.name == "http.server.response.body.size" && route == Some("/hello") {
                                    assert_eq!(dp.count, 1);
                                    hello_res_size_sum = dp.sum;
                                }
                            }
                        }
                        Some(ProtoMetricData::Sum(sum)) if m.name == "http.server.active_requests" => {
                            for dp in &sum.data_points {
                                if let Some(ProtoNumberValue::AsInt(v)) = dp.value {
                                    active_values.push(v);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    assert!(seen_scope, "expected axum-otel-metrics instrumentation scope in OTLP export");
    for expected in [
        "http.server.request.duration",
        "http.server.request.body.size",
        "http.server.response.body.size",
        "http.server.active_requests",
    ] {
        assert!(
            seen_metrics.contains_key(expected),
            "missing metric {expected} in OTLP export"
        );
    }

    let dur = stream_duration_sum.expect("missing /stream duration in OTLP protobuf");
    assert!(dur >= 0.05, "expected OTLP exported /stream duration >= 0.05s, got {dur:.4}s");
    assert_eq!(stream_res_size_sum, Some(12.0));
    assert_eq!(hello_res_size_sum, Some(14.0));
    assert!(!active_values.is_empty());
    assert!(active_values.iter().all(|&v| v == 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_tcp_selective_metrics_and_concurrent_streams() {
    let (exporter, provider) = create_in_memory_provider();
    let metrics = HttpMetricsLayerBuilder::new()
        .with_request_body_size(false)
        .with_provider(provider.clone())
        .build();

    let app = Router::new()
        .route(
            "/stream",
            get(|| async {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    for chunk in [
                        Bytes::from_static(b"alpha-"),
                        Bytes::from_static(b"beta-"),
                        Bytes::from_static(b"gamma"),
                    ] {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let _ = tx.send(Ok(chunk)).await;
                    }
                });
                Body::from_stream(ReceiverStream::new(rx))
            }),
        )
        .route("/echo", post(|body: Bytes| async move { body }))
        .layer(metrics);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    // Launch 8 concurrent TCP clients: each runs a streamed GET and a POST with Content-Length.
    let mut clients = Vec::with_capacity(8);
    for idx in 0..8usize {
        clients.push(tokio::spawn(async move {
            let stream = TcpStream::connect(addr).await.unwrap();
            let mut reader = BufReader::new(stream);

            let get_req = format!("GET /stream HTTP/1.1\r\nHost: tenant-{}.test.local\r\n\r\n", idx % 2);
            let (status, _, body) = send_http1_request(&mut reader, get_req.as_bytes()).await;
            assert_eq!(status, 200);
            assert_eq!(body, b"alpha-beta-gamma");

            let post_req = format!(
                "POST /echo HTTP/1.1\r\nHost: tenant-{}.test.local\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello-world",
                idx % 2
            );
            let (status, _, echo_body) = send_http1_request(&mut reader, post_req.as_bytes()).await;
            assert_eq!(status, 200);
            assert_eq!(echo_body, b"hello-world");
        }));
    }

    for c in clients {
        c.await.unwrap();
    }

    let _ = shutdown_tx.send(());
    server_task.await.unwrap();

    let exported = collect_latest_metrics(&exporter, &provider);

    // Every active_requests series must return to 0 after all concurrent streams finish.
    let active = active_request_values(&exported);
    assert!(!active.is_empty());
    for (attrs, val) in &active {
        assert_eq!(*val, 0, "active_requests leaked for {attrs:?}");
    }

    // Request body size was disabled -> must emit zero data points.
    assert!(
        u64_histogram_points(&exported, "http.server.request.body.size").is_empty(),
        "http.server.request.body.size must not be recorded when disabled"
    );

    // Duration and response body size must cover all 16 requests (8 streamed + 8 echo).
    let dur_pts = f64_histogram_points(&exported, "http.server.request.duration");
    let stream_dur_count: u64 = dur_pts
        .iter()
        .filter(|(a, _, _)| has_attr(a, "http.route", Value::from("/stream")))
        .map(|(_, c, _)| *c)
        .sum();
    let stream_dur_sum: f64 = dur_pts
        .iter()
        .filter(|(a, _, _)| has_attr(a, "http.route", Value::from("/stream")))
        .map(|(_, _, s)| *s)
        .sum();
    assert_eq!(stream_dur_count, 8);
    assert!(
        stream_dur_sum >= 8.0 * 0.035,
        "expected cumulative /stream duration >= 0.28s across 8 streams, got {stream_dur_sum:.4}s"
    );

    let res_size_pts = u64_histogram_points(&exported, "http.server.response.body.size");
    let stream_bytes: u64 = res_size_pts
        .iter()
        .filter(|(a, _, _)| has_attr(a, "http.route", Value::from("/stream")))
        .map(|(_, _, s)| *s)
        .sum();
    let echo_bytes: u64 = res_size_pts
        .iter()
        .filter(|(a, _, _)| has_attr(a, "http.route", Value::from("/echo")))
        .map(|(_, _, s)| *s)
        .sum();
    assert_eq!(stream_bytes, 8 * 16); // "alpha-beta-gamma" = 16B
    assert_eq!(echo_bytes, 8 * 11); // "hello-world" = 11B
}
