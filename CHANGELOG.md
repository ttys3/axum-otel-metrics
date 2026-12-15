# Changelog

All notable changes to this project will be documented in this file.

## [0.15.0] - 2026-12-15

### 🚀 Features

- Add `HttpMetricsLayerBuilder::with_server_address(name)` for a fixed server name and `with_server_address_fn(f)` to map the request host onto an allow-list (115db91)
- Add per-metric toggles `with_request_duration`, `with_request_body_size`, `with_response_body_size` and `with_active_requests` (all on by default); disabled metrics skip their hot-path work entirely (c8f0cdd)
- Add the opt-in `bound-instruments` Cargo feature: records through OpenTelemetry bound instruments via a thread-local handle cache, re-bound every 60 s so series that hit the cardinality overflow recover (c8f0cdd, 22e997f)

### 🐛 Bug Fixes

- [**breaking**] Stop trusting the `Host` header for `server.address`: the host is normalized (URI authority / HTTP/2 `:authority` first, port and IPv6 brackets stripped) and only recorded when `with_server_address` or `with_server_address_fn` is configured; by default the attribute is omitted (115db91, 8ec73cd)
- [**breaking**] Count request body bytes when `Content-Length` is absent (chunked / streamed uploads used to record 0); the inner service now receives `Request<axum::body::Body>`, so `axum::middleware::from_fn` and services typed on `Request<Body>` fit under the layer again (49a3705, 825a244)
- Record `http.server.request.duration` and request body size with `error.type=_OTHER` when the inner service returns `Err`, instead of dropping the request from the metrics (30ae4a4, b5e6e32)
- Record response metrics when the response body finishes, so streamed responses (SSE, `Body::from_stream`, compression) report full duration and bytes; `http.server.active_requests` stays balanced on EOF, errors, disconnects and panics (196ef1b)
- Keep unbracketed IPv6 `Host` values intact when stripping the port (953cd36)
- Fix the `axum-metrics-demo` example exporting no HTTP metrics after the opentelemetry 0.33 bump (b9c0180)

### ⚡ Performance

- Hash routes with word-at-a-time FxHash, intern up to 256 route templates into a static pool (no `Arc` refcounting per request), parse `Content-Length` directly from ASCII and skip `X-Forwarded-*` lookups when only `Host` / `Content-Length` are present (c8f0cdd)
- With `bound-instruments`, the per-request cost with all four metrics drops from ~654 ns to ~324 ns in the in-repo benchmark (c8f0cdd, 22e997f)

### 📚 Documentation

- Add a metrics best-practices guide (`docs/metrics-best-practices.md`) and document label, `error.type` and body-size semantics (6c4c820, 99b391d)
- Document performance tuning and the `bound-instruments` feature (5c48583)
- Show graceful `SdkMeterProvider` shutdown in the README and demo example (7829c25)

### 🧪 Testing

- Add end-to-end tests over real TCP sockets: SSE and chunked streaming, abrupt client disconnect, and OTLP HTTP export to a mock collector (28b440c)

### Chore

- *(deps)* [**breaking**] Bump the opentelemetry group to 0.33; opentelemetry types are part of the public API, so downstream users must upgrade their otel stack to 0.33 as well (96b08b4)
- *(deps)* Bump dependencies to the latest compatible versions (`http-body` 1.1, tokio 1.54, axum-test 21.1) (b019d51)

## [0.14.1] - 2026-07-12

### 🐛 Bug Fixes

- *(deps)* Bump rand to 0.9.3 in axum-metrics-demo example (e1df2f2)

## [0.14.0] - 2026-07-10

### 🐛 Bug Fixes

- Prevent `http.server.active_requests` from leaking when requests are cancelled: the gauge is now decremented via a `PinnedDrop` guard on client disconnect, timeout-layer cancellation, graceful shutdown and handler panics (edab65f)
- [**breaking**] Align metric labels with the OTel HTTP semantic conventions: add the required `url.scheme` attribute to all three histograms, record `http.response.status_code` as int instead of string, normalize unknown request methods to `_OTHER`, add the `{request}` unit to `http.server.active_requests`, and drop the outdated leading `0.0` duration bucket (edab65f)
- Fix the `axum-metrics-demo` example build (mixed otel 0.31/0.32 stacks) and replace `std::thread::sleep` with `tokio::time::sleep` so handlers no longer block tokio workers (0a0d2b4)

### 🚜 Refactor

- Slim the dependency tree from 81 to 29 crates: drop unused `http`, `futures-util` and `opentelemetry_sdk` dependencies, disable default features of `axum`, `opentelemetry` and `tower` (1f97573)

### ⚡ Performance

- Cut per-request heap allocations from ~8 to 2: static `&'static str` method labels, `Arc<str>` route/host attribute values passed to `KeyValue` without re-allocation, and `MetricState` shared via `Arc` instead of cloned per request (edab65f)

### ⚙️ Miscellaneous Tasks

- Add `keywords` and `categories` to Cargo.toml for crates.io discoverability (591c2c9)

### Chore

- *(deps)* [**breaking**] Bump the opentelemetry group to 0.32; opentelemetry types are part of the public API, so downstream users must upgrade their otel stack to 0.32 as well (49477dc)
- *(deps)* Update axum-test requirement from 20.0.0 to 21.0.0 (2d33b9f)
- *(deps)* Update tokio to version 1.52 in dev-dependencies (911fda3)

## [0.13.0] - 2026-04-03

### 🐛 Bug Fixes

- Fix example for otel 0.30 (a048363)
- Update X-Forwarded-Ssl "on" check (845b0ef)
- [**breaking**] Prevent panics, fix counter leak, add with_tls, optimize allocations (0f4cc21)

### ⚙️ Miscellaneous Tasks

- Update crates (ef8650b)

### Chore

- *(deps)* Update axum-test requirement from 17.3.0 to 18.0.0 (3b40ddd)
- *(deps)* Bump tracing-subscriber in /examples/axum-metrics-demo (78fa361)
- *(deps)* Bump the opentelemetry group with 4 updates (4607465)
- *(deps)* Bump bytes in /examples/axum-metrics-demo (ab04b05)
- *(deps)* Update axum-test requirement from 18.0.2 to 19.1.1 (dd9ddc0)
- *(deps)* Upgrade all crates to latest versions (3787e7c)

## [0.12.0] - 2025-06-20

### 💼 Other

- Update example crates (6cfa617)

### 🚜 Refactor

- [**breaking**] Update to use OTLP exporter for metrics, removed Prometheus exporter support (47161f1)

### 📚 Documentation

- Update README to remove Prometheus exporter references and highlight OTLP exporter usage (aaa4a1b)
- Update README to include removal of Prometheus exporter support and link to related issue (c140d58)

### ⚙️ Miscellaneous Tasks

- Update crates (abf2684)
- Update cliff.toml to enable dependency chore messages (13cdf57)
- Adapt metric descriptions to match semantic conventions (aeda8a1)
- Release v0.12.0 (f5b179f)

### Chore

- *(deps)* Update opentelemetry-semantic-conventions requirement (b4307ee)
- *(deps)* Update opentelemetry requirement from 0.29 to 0.30 (7be8ff9)
- *(deps)* Update opentelemetry_sdk requirement from 0.29 to 0.30 (2207078)
- *(deps)* Update opentelemetry-otlp requirement from 0.29.0 to 0.30.0 (d992ebc)

## [0.11.0] - 2025-05-30

### 🚜 Refactor

- Refine Cargo.toml for lib (5583193)

### ⚙️ Miscellaneous Tasks

- Bump version to 0.11.0 (d8291d4)

### Chore

- *(deps)* Update opentelemetry-prometheus requirement (74128a5)
- *(deps)* Update opentelemetry requirement from 0.28 to 0.29 (3f36999)
- *(deps)* Update opentelemetry-semantic-conventions requirement (0b2b5c1)
- *(deps)* Update opentelemetry-otlp requirement from 0.28.0 to 0.29.0 (5a54204)
- *(deps)* Update opentelemetry_sdk requirement from 0.28 to 0.29 (a5fd8dd)
- *(deps)* Update prometheus requirement from 0.13.4 to 0.14.0 (8f4807b)
- *(deps)* Bump tokio in /examples/axum-metrics-demo (7c6c2be)

## [0.10.0] - 2025-02-13

### 🚀 Features

- *(metrics)* Add custom bucket support for http metrics layer (7412d30)

### 🚜 Refactor

- [**breaking**] Remove provider configuration from builder logic (2331569)
- *(metrics)* [**breaking**] Remove requests_total counter and related code (dd4380f)
- Derive default for HttpMetricsLayerBuilder (9195432)
- Axum prom example: update dependencies and refactor code (0d4ace0)
- *(example)* Refine response size and latency bucketing (202f098)
- *(metrics)* [**breaking**] Follow latest opentelemetry semantic conventions (31a8847)
- Add support for custom meter provider in HttpMetricsLayerBuilder, so the tests will not fail anymore (e11478d)

### 📚 Documentation

- Update CHANGELOG.md (2dba44e)
- Update changelog template formatting (3258d03)
- Update CHANGELOG.md (b7110e8)
- Update CHANGELOG.md (b5df24c)
- Enhance otlp exporter usage instructions (e3a7154)
- Update CHANGELOG.md (4d10531)
- Update CHANGELOG.md (54b4518)
- Update CHANGELOG.md (ea92905)

### 🎨 Styling

- Reformat code for better readability (cfe2044)

### 🧪 Testing

- Fix tests (dd7c141)

### ⚙️ Miscellaneous Tasks

- Fix typo (fe09ab8)
- Add default configuration for git-cliff (b04a15a)
- Add changelog command to Makefile (96518b3)
- [**breaking**] Update dependencies in Cargo.toml (92549ca)
- Update examples .gitignore to track Cargo.lock to avoid release-plz complain (fb95204)
- Add release-plz shell script (b1b702b)
- Release v0.10.0 (5b0632f)

### Chore

- *(deps)* [**breaking**] Update axum requirement from 0.7 to 0.8 (f24cc84)

## [0.9.1] - 2025-02-13

### 🚀 Features

- Add script to publish crate to crates-io (fa26db6)

### 📚 Documentation

- Update README with OTLP exporter configuration details (be69da8)
- Update README with prometheus exporter usage link (feef942)
- Update README to improve consistency and formatting (fccf062)

### ⚙️ Miscellaneous Tasks

- Bump version to 0.9.1 (c27c369)

## [0.9.0] - 2025-02-13

### 🐛 Bug Fixes

- Fix compat issue with otel rust 0.26 https://github.com/open-telemetry/opentelemetry-rust/blob/main/opentelemetry-sdk/CHANGELOG.md#v0260 (5630fb7)

### 🚜 Refactor

- Use with_boundaries API to provide custom bounds for Histogram instruments (6b6fa27)
- *(metrics)* [**breaking**] Remove Prometheus exporter and registry references (af9eded)

### 📚 Documentation

- Fix document (2573371)

### ⚙️ Miscellaneous Tasks

- Update dependencies and refactor SDK meter provider usage (51b1479)
- Bump version to 0.9.0-alpha.3 (a6b6b94)
- Update dependency versions in Cargo.toml (0508e73)
- Update dependencies and improve metrics documentation (bd20ffe)
- Update axum-otel-metrics to version 0.9.0 (1cfb4af)

### Chore

- *(deps)* Update opentelemetry-http requirement from 0.13.0 to 0.25.0 (6ee436e)
- *(deps)* Update tower requirement from 0.4.13 to 0.5.1 (7609bdc)
- *(deps)* Update opentelemetry_sdk requirement from 0.24.1 to 0.25.0 (e3be8e2)
- *(deps)* Update opentelemetry-otlp requirement from 0.17.0 to 0.25.0 (dcd4de7)
- *(deps)* Update opentelemetry-http requirement from 0.25.0 to 0.26.0 (0c2b5f6)
- *(deps)* Update opentelemetry requirement from 0.25 to 0.26 (2f4fd07)
- *(deps)* Update opentelemetry-semantic-conventions requirement (b06f2c0)
- *(deps)* Update opentelemetry_sdk requirement from 0.25.0 to 0.26.0 (f901849)
- *(deps)* Update opentelemetry-otlp requirement from 0.25.0 to 0.26.0 (9bcaf73)
- *(deps)* Update opentelemetry_sdk requirement from 0.26.0 to 0.27.1 (92039f6)
- *(deps)* Update opentelemetry-semantic-conventions requirement (f3cd9c7)
- *(deps)* Update opentelemetry-otlp requirement from 0.26.0 to 0.27.0 (9ada16c)
- *(deps)* Update opentelemetry-http requirement from 0.26.0 to 0.27.0 (a40e36d)

## [0.9.0-alpha.2] - 2024-08-03

### 💼 Other

- Update Cargo.lock (2923bb4)
- Update crates (fa3e227)

### ⚙️ Miscellaneous Tasks

- Add Cargo.lock to .gitignore (7948525)
- [**breaking**] Remove Cargo.lock from project tracking (a02bef6)
- Update to opentelemetry-prometheus 0.17 (59bc8ba)
- Bump crate version to v0.9.0-alpha.2 (1f35d7d)

### Chore

- *(deps)* Bump opentelemetry-prometheus from 0.15.0 to 0.16.0 (b98cc03)
- *(deps)* Bump opentelemetry from 0.22.0 to 0.23.0 (8878d0c)
- *(deps)* Bump opentelemetry_sdk from 0.22.1 to 0.23.0 (bad63b9)
- *(deps)* Bump prometheus from 0.13.3 to 0.13.4 (8f60d6e)
- *(deps)* Bump opentelemetry-semantic-conventions (b5161be)
- *(deps)* Update opentelemetry requirement from 0.23 to 0.24 (2b4e112)
- *(deps)* Update opentelemetry-otlp requirement from 0.16.0 to 0.17.0 (ec7b8cc)
- *(deps)* Update opentelemetry-semantic-conventions requirement (086e778)
- *(deps)* Update opentelemetry-http requirement from 0.12.0 to 0.13.0 (ea95cda)
- *(deps)* Update opentelemetry_sdk requirement from 0.23.0 to 0.24.1 (05a9e20)

## [0.9.0-alpha.1] - 2024-04-06

### 🚀 Features

- Impl otlp exporter (6c48fb3)

### ⚙️ Miscellaneous Tasks

- Bump version to 0.9.0-alpha.1 (e5b457d)

## [0.8.1] - 2024-04-06

### ⚙️ Miscellaneous Tasks

- Update crates, opentelemetry related crates from 0.21 to 0.22 (880d6a5)
- Update Cargo.lock (1f29898)
- Update example deps (7d38586)
- Update crates (0e83463)
- Bump version to 0.8.1 (9492a8c)

### Chore

- *(deps)* Bump axum from 0.7.1 to 0.7.2 (5f69bbb)
- *(deps)* Bump tokio from 1.34.0 to 1.35.0 (68ab9cc)
- *(deps)* Bump opentelemetry_sdk from 0.21.1 to 0.21.2 (7cff731)
- *(deps)* Bump axum from 0.7.2 to 0.7.3 (eb3d273)
- *(deps)* Bump futures-util from 0.3.29 to 0.3.30 (30efdbf)
- *(deps)* Bump axum from 0.7.3 to 0.7.4 (de6db16)
- *(deps)* Bump h2 from 0.4.0 to 0.4.2 (a53ab19)
- *(deps)* Bump tokio from 1.35.0 to 1.36.0 (d43c6b3)
- *(deps)* Bump h2 from 0.4.0 to 0.4.2 in /examples/axum-metrics-demo (8f58e36)
- *(deps)* Bump opentelemetry from 0.21.0 to 0.22.0 (8e0bb64)
- *(deps)* Bump mio in /examples/axum-metrics-demo (4806758)
- *(deps)* Bump mio from 0.8.10 to 0.8.11 (ec21677)
- *(deps)* Bump opentelemetry_sdk from 0.22.0 to 0.22.1 (9709ebd)
- *(deps)* Bump http from 1.0.0 to 1.1.0 (46952d9)
- *(deps)* Bump axum from 0.7.4 to 0.7.5 (533291d)
- *(deps)* Bump tokio from 1.36.0 to 1.37.0 (cede9fe)
- *(deps)* Bump pin-project-lite from 0.2.13 to 0.2.14 (55d0a98)
- *(deps)* Bump h2 from 0.4.2 to 0.4.4 in /examples/axum-metrics-demo (9ba9951)

## [0.8.0] - 2023-11-27

### 🚜 Refactor

- Upgrade to axum 0.7 (#88) (4cecbb2)

### 📚 Documentation

- Add Related Projects (15c950f)
- Otel Logs impl is now in Alpha state, and trace is Beta (13740a6)

### ⚙️ Miscellaneous Tasks

- Upgrade to opentelemetry = "0.21" (7ef1caa)
- Update serde to 1.0.193 (1939f93)
- Update examples crates (278dc3e)
- Use dtolnay/rust-toolchain@stable (b6c30f7)

### Chore

- *(deps)* Bump http from 0.2.9 to 0.2.10 (65d15fb)
- *(deps)* Bump tokio from 1.33.0 to 1.34.0 (43d09f0)
- *(deps)* Bump opentelemetry-prometheus from 0.13.0 to 0.14.0 (e3dda91)
- *(deps)* Bump opentelemetry-semantic-conventions (288f0b7)
- *(deps)* Bump opentelemetry_sdk from 0.21.0 to 0.21.1 (a59a3a6)
- *(deps)* Bump opentelemetry-prometheus from 0.14.0 to 0.14.1 (bef9101)

## [0.7.0] - 2023-10-26

### 🚀 Features

- Support http.server.response.size metric (03afca4)

### 🚜 Refactor

- Make metrics name compatible with "Semantic Conventions for HTTP Metrics" (689aa8b)
- Do not repeat the Response type in Service (02a319d)
- *(deps)* Update package versions (03934b9)

### 📚 Documentation

- This is not doc comment (e5b8403)
- Refine doc comments (2a91da5)
- Fix README.md (159d6c1)

### ⚙️ Miscellaneous Tasks

- *(example)* Generate random response (cea8b6b)
- Bump version to 0.6.0 (5694646)
- Add Makefile (f5f3ca1)
- Update crates (f327eb3)
- Bump crate version to 0.7.0 (82a0e4e)

### Chore

- *(deps)* Bump tokio from 1.31.0 to 1.32.0 (2ba5084)
- *(deps)* Bump pin-project-lite from 0.2.12 to 0.2.13 (ff00131)
- *(deps)* Bump tokio from 1.32.0 to 1.33.0 (2fa6d3a)

## [0.5.0] - 2023-07-31

### 🐛 Bug Fixes

- Fix tests, refine resource (7056a38)
- Remove Context (007ba7c)

### 💼 Other

- Update crates (9a37835)
- Update crates (f228ba9)
- Upidate to opentelemetry stable version 0.20.0 (6aff312)

### 🚜 Refactor

- Migrate to new impl (the same as go impl v1.16.0) (042687f)

### 📚 Documentation

- Add available labels (a32eaac)

### 🎨 Styling

- Format code (61c0db1)

### ⚙️ Miscellaneous Tasks

- Add unit support (796dc2b)
- Do not use request path if no route matched (0db146d)
- Refine demo, add post data api (9752a30)
- Update examples crates (6125d4f)
- [**breaking**] Bump version (2cce134)

### Chore

- *(deps)* Bump tokio from 1.28.1 to 1.28.2 (2c3cbea)
- *(deps)* Bump opentelemetry from `0a893ce` to `00641fb` (a415547)
- *(deps)* Bump tokio from 1.28.2 to 1.29.1 (8c87742)
- *(deps)* Bump pin-project-lite from 0.2.9 to 0.2.10 (bd277ab)
- *(deps)* Bump opentelemetry from `34c7332` to `ccb510f` (cadc602)
- *(deps)* Bump opentelemetry-prometheus from `ccb510f` to `fb14199` (ecbb40f)

## [0.4.0] - 2023-05-04

### ⚙️ Miscellaneous Tasks

- Update crates (45b3bd7)
- Bump version to 0.4.0 (1a83253)

### Chore

- *(deps)* Bump tokio from 1.26.0 to 1.27.0 (6143010)
- *(deps)* Bump opentelemetry from 0.18.0 to 0.19.0 (9292f94)

## [0.3.0] - 2023-03-22

### 🚜 Refactor

- Change counter and histogram metrics name be compatible with golang echo framework's (939ba06)

### ⚙️ Miscellaneous Tasks

- *(examples)* Add nested path metrics demo (b8bacaa)
- Clean up example code (ad287ad)
- Refine example, add user app metrics demo (0ce2cf8)
- *(crate)* Exclude .github (78efe13)
- Update crates (7ad58f1)
- Add TODO about buckets (3ae7b69)
- Bump to 0.3.0 (fb9dafb)

### Chore

- *(deps)* Bump axum from 0.6.0 to 0.6.1 (b802f2b)
- *(deps)* Bump tokio from 1.22.0 to 1.23.0 (438c992)
- *(deps)* Bump tokio in /examples/axum-metrics-demo (53c66dc)
- *(deps)* Bump tokio from 1.23.0 to 1.23.1 (f2890fb)
- *(deps)* Bump tokio from 1.23.1 to 1.24.1 (4bb1fcd)
- *(deps)* Bump futures-util from 0.3.25 to 0.3.27 (0185cdb)
- *(deps)* Bump tokio from 1.24.1 to 1.25.0 (e784605)
- *(deps)* Bump axum from 0.6.1 to 0.6.9 (b232659)

## [0.2.0] - 2022-11-25

### 🚀 Features

- Impl url skipper (c85b3fd)

### 💼 Other

- Update to axum latest main branch (d8546d2)

### 🚜 Refactor

- Make code compatible with axum 0.6.0-rc.5 (965ec7e)

### 🎨 Styling

- Fix tests and doc tests (c3eefa6)

### 🧪 Testing

- Fix tests, format the codes (162db83)

### ⚙️ Miscellaneous Tasks

- Use actions-rs/toolchain@v1 to setup latest stable Rust toolchain, github actions/checkout@v3 update too slow (current msrv is 1.65, but github still got 1.64) (86b085a)
- Migrate to latest axum latest (fef1b12)
- Correct test_builder_with_state_router test (b419fae)
- Use axum 0.6.0 stable version (09b50cb)
- Release 0.2.0 version since axum 0.6.0 is stable (b785e7c)
- Clean up unnecessary pin (f5f93f3)
- Remove unnecessary S bounds on routes method (7f34441)
- Move demo grafana dashboard JSON model to examples dir (c425623)

### Chore

- *(deps)* Bump prometheus from 0.13.2 to 0.13.3 (9fce58d)
- *(deps)* Bump futures-util from 0.3.24 to 0.3.25 (1bf8f19)
- *(deps)* Bump axum from 0.6.0-rc.2 to 0.6.0-rc.4 (a8a6b72)

## [0.1.5] - 2022-10-14

### 🧪 Testing

- Fix cargo test (4a03eb6)

### ⚙️ Miscellaneous Tasks

- Remove unused tokio dep (83fa134)

## [0.1.4] - 2022-10-14

### 📚 Documentation

- Refine crate docs (b9f351a)

## [0.1.3] - 2022-10-14

### 📚 Documentation

- Add code document for HttpMetricsLayerBuilder (65c223d)

### 🎨 Styling

- Cargo clippy and rename examples/prometheus -> examples/axum-metrics-demo (422091f)

### ⚙️ Miscellaneous Tasks

- Tag v0.1.3 (0051d69)

## [0.1.2] - 2022-10-14

### 📚 Documentation

- Using layer() instead of route_layer() (907721f)

### ⚙️ Miscellaneous Tasks

- Tagging v0.1.2 (ff5514e)

## [0.1.1] - 2022-10-14

### 📚 Documentation

- Update README.md (d0200e1)

### 🎨 Styling

- Cargo fmt (50b2aee)

### ⚙️ Miscellaneous Tasks

- Use standalone Cargo.toml for examples (8e1acba)
- Remove unused deps using cargo +nightly udeps (26a752b)
- Remove examples unused deps (b8cf10f)

## [0.1.0] - 2022-10-14

### 🐛 Bug Fixes

- ExporterBuilder will build a PrometheusExporter and set it as global meter_provider. we must fetch the global provider (via global::meter) after it correctly initialized, otherwise it is a noop provider. (cbf3e85)

### 🚜 Refactor

- Refine codes (7cd1e74)
- Move exporter_handler into impl block (ab29c7e)
- Add PromMetricsLayerBuilder (29452c1)

### 📚 Documentation

- Update README.md (43ef588)

### 🎨 Styling

- Format code (8c953b0)
- Format code (0c93aaf)
- Set max_width = 150 (df5d959)
- Cargo clippy (1f0c241)
- Cargo fmt (65ab2a7)

### 🧪 Testing

- Add test_prometheus_exporter (48dee8f)

### ⚙️ Miscellaneous Tasks

- Init commit (bf2bddb)
- Impl layer and service (e71a421)
- Debug prom encode (b126e06)
- Add service_name for prom metrics (011dea7)
- No need use Arc outside, both PrometheusExporter and Metric are interl Arc (89531b0)
- Update .gitignore (a3c00a7)
- Listen on all interfaces. diff path use diff delay (f6c7992)
- Add gen-workload.sh and grafana-dashboard/dashboard.json (7b9337b)
- Update comments (d69fa51)
- Use custom prometheus Registry (63c4c4c)
- Use Context::current() every time record the value (186d174)
- Refine code struct, make this a lib (c98d3c6)
- Prepare for publishing the crate (56b3083)

<!-- generated by git-cliff -->
