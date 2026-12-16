use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Method},
    middleware::Next,
    response::Response,
};
use clap::ValueEnum;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use tracing::Subscriber;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use uuid::Uuid;

pub const SERVICE_NAME: &str = "self-host";
pub const LOG_FORMAT_ENV: &str = "SELF_HOST_LOG_FORMAT";

pub const TRACEPARENT_HEADER: HeaderName = HeaderName::from_static("traceparent");
pub const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    #[default]
    Json,
    Pretty,
}

impl LogFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Pretty => "pretty",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogOutput {
    Stdout,
    Stderr,
}

pub fn make_subscriber<W>(
    format: LogFormat,
    filter: EnvFilter,
    writer: W,
) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    match format {
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .json()
                .flatten_event(true)
                .with_current_span(false)
                .with_span_list(false)
                .finish(),
        ),
        LogFormat::Pretty => Box::new(
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .finish(),
        ),
    }
}

pub fn init_logging(format: LogFormat, default_level: &str, output: LogOutput) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let subscriber = match output {
        LogOutput::Stdout => make_subscriber(format, filter, io::stdout),
        LogOutput::Stderr => make_subscriber(format, filter, io::stderr),
    };
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub trace_flags: String,
}

impl TraceContext {
    pub fn from_header(raw: Option<&str>) -> Self {
        let span_id = generate_span_id();
        if let Some((trace_id, trace_flags)) = raw.and_then(parse_traceparent) {
            return Self {
                trace_id: trace_id.to_string(),
                span_id,
                trace_flags: trace_flags.to_string(),
            };
        }
        Self {
            trace_id: generate_trace_id(),
            span_id,
            trace_flags: "01".to_string(),
        }
    }

    pub fn from_headers(headers: &HeaderMap) -> Self {
        let raw = headers
            .get(&TRACEPARENT_HEADER)
            .and_then(|value| value.to_str().ok());
        Self::from_header(raw)
    }

    pub fn traceparent_header(&self) -> String {
        format!("00-{}-{}-{}", self.trace_id, self.span_id, self.trace_flags)
    }
}

pub fn parse_traceparent(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if version != "00" {
        return None;
    }
    if trace_id.len() != 32 || !is_lower_hex(trace_id) || is_all_zeros(trace_id) {
        return None;
    }
    if parent_id.len() != 16 || !is_lower_hex(parent_id) || is_all_zeros(parent_id) {
        return None;
    }
    if flags.len() != 2 || !is_lower_hex(flags) {
        return None;
    }
    Some((trace_id, flags))
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_all_zeros(s: &str) -> bool {
    s.bytes().all(|b| b == b'0')
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn generate_trace_id() -> String {
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        if bytes.iter().any(|&b| b != 0) {
            return encode_hex(&bytes);
        }
    }
}

fn generate_span_id() -> String {
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        let span = &bytes[..8];
        if span.iter().any(|&b| b != 0) {
            return encode_hex(span);
        }
    }
}

pub fn set_traceparent_header(headers: &mut HeaderMap, trace: &TraceContext) {
    if let Ok(value) = HeaderValue::from_str(&trace.traceparent_header()) {
        headers.insert(TRACEPARENT_HEADER, value);
    }
}

pub fn attach_trace_headers(headers: &mut HeaderMap, request_id: &str, trace: &TraceContext) {
    set_traceparent_header(headers, trace);
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert(REQUEST_ID_HEADER, value);
    }
}

pub struct RequestLogRecord {
    started: Instant,
    trace_id: String,
    span_id: String,
    method: String,
    status: u16,
    path: String,
    body_size: Option<u64>,
    emitted: bool,
}

impl RequestLogRecord {
    pub fn new(
        started: Instant,
        trace: &TraceContext,
        method: &Method,
        status: u16,
        path: String,
        body_size: Option<u64>,
    ) -> Self {
        Self {
            started,
            trace_id: trace.trace_id.clone(),
            span_id: trace.span_id.clone(),
            method: method.as_str().to_string(),
            status,
            path,
            body_size,
            emitted: false,
        }
    }

    pub fn record_bytes(&mut self, bytes: u64) {
        *self.body_size.get_or_insert(0) += bytes;
    }

    pub fn emit(&mut self) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let duration_ms = ((self.started.elapsed().as_secs_f64() * 1_000_000.0).round()) / 1000.0;
        let body_size = self.body_size;

        macro_rules! emit_http_event {
            ($macro:ident) => {
                if let Some(size) = body_size {
                    tracing::$macro!(
                        "service.name" = SERVICE_NAME,
                        trace_id = %self.trace_id,
                        span_id = %self.span_id,
                        "http.request.method" = %self.method,
                        "http.response.status_code" = self.status,
                        "url.path" = %self.path,
                        duration_ms = duration_ms,
                        "http.response.body.size" = size,
                        "http request completed"
                    );
                } else {
                    tracing::$macro!(
                        "service.name" = SERVICE_NAME,
                        trace_id = %self.trace_id,
                        span_id = %self.span_id,
                        "http.request.method" = %self.method,
                        "http.response.status_code" = self.status,
                        "url.path" = %self.path,
                        duration_ms = duration_ms,
                        "http request completed"
                    );
                }
            };
        }

        if self.status >= 500 {
            emit_http_event!(error);
        } else if self.status >= 400 {
            emit_http_event!(warn);
        } else {
            emit_http_event!(info);
        }
    }
}

impl Drop for RequestLogRecord {
    fn drop(&mut self) {
        self.emit();
    }
}

pub struct LoggingBody<B> {
    inner: B,
    log: RequestLogRecord,
}

impl<B> LoggingBody<B> {
    pub fn new(inner: B, log: RequestLogRecord) -> Self {
        Self { inner, log }
    }
}

impl<B> HttpBody for LoggingBody<B>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.as_mut().get_mut();
        let poll = Pin::new(&mut this.inner).poll_frame(cx);
        match &poll {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.log.record_bytes(data.len() as u64);
                }
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                this.log.emit();
            }
            Poll::Pending => {}
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

pub fn finish_response<B, F>(
    mut response: Response<B>,
    started: Instant,
    trace: &TraceContext,
    request_id: &str,
    method: &Method,
    path: String,
    wrap_streaming: F,
) -> Response<B>
where
    B: HttpBody<Data = Bytes> + Unpin,
    F: FnOnce(LoggingBody<B>) -> B,
{
    attach_trace_headers(response.headers_mut(), request_id, trace);
    let status = response.status().as_u16();
    if let Some(exact) = response.body().size_hint().exact() {
        let mut record = RequestLogRecord::new(started, trace, method, status, path, Some(exact));
        record.emit();
        response
    } else {
        let record = RequestLogRecord::new(started, trace, method, status, path, Some(0));
        response.map(|inner| wrap_streaming(LoggingBody::new(inner, record)))
    }
}

pub async fn http_request_middleware(req: Request, next: Next) -> Response<Body> {
    let started = Instant::now();
    let trace = TraceContext::from_headers(req.headers());
    let request_id = Uuid::new_v4().to_string();
    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    let response = next.run(req).await;
    finish_response(
        response,
        started,
        &trace,
        &request_id,
        &method,
        path,
        Body::new,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Router, http::StatusCode, middleware, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use tracing::instrument::WithSubscriber;

    use super::*;

    #[derive(Clone, Default)]
    struct BufferWriter {
        buf: Arc<Mutex<Vec<u8>>>,
    }

    impl BufferWriter {
        fn output(&self) -> String {
            String::from_utf8(self.buf.lock().unwrap().clone()).unwrap()
        }
    }

    struct BufferGuard(Arc<Mutex<Vec<u8>>>);

    impl io::Write for BufferGuard {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for BufferWriter {
        type Writer = BufferGuard;

        fn make_writer(&'a self) -> Self::Writer {
            BufferGuard(self.buf.clone())
        }
    }

    #[test]
    fn parse_traceparent_accepts_valid_v00() {
        let raw = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            parse_traceparent(raw),
            Some(("4bf92f3577b34da6a3ce929d0e0e4736", "01"))
        );

        let padded = "  00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00  ";
        assert_eq!(
            parse_traceparent(padded),
            Some(("4bf92f3577b34da6a3ce929d0e0e4736", "00"))
        );
    }

    #[test]
    fn parse_traceparent_rejects_invalid_headers() {
        let cases = [
            "",
            "invalid",
            // wrong version
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            // uppercase hex
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00F067AA0BA902B7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0A",
            // all-zero trace_id or parent_id
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            // wrong lengths
            "00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-1",
            // extra segments or missing segments
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            // non-hex
            "00-4bf92f3577b34da6a3ce929d0e0e473g-00f067aa0ba902b7-01",
        ];
        for raw in cases {
            assert_eq!(parse_traceparent(raw), None, "expected None for {raw:?}");
        }
    }

    #[test]
    fn trace_context_preserves_valid_trace_and_rotates_span() {
        let incoming = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
        let ctx = TraceContext::from_header(Some(incoming));
        assert_eq!(ctx.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(ctx.trace_flags, "00");
        assert_eq!(ctx.span_id.len(), 16);
        assert_ne!(ctx.span_id, "00f067aa0ba902b7");
        assert!(parse_traceparent(&ctx.traceparent_header()).is_some());
    }

    #[test]
    fn trace_context_generates_fresh_ids_when_missing_or_invalid() {
        for raw in [None, Some("not-a-traceparent")] {
            let ctx = TraceContext::from_header(raw);
            assert_eq!(ctx.trace_id.len(), 32);
            assert_eq!(ctx.span_id.len(), 16);
            assert_eq!(ctx.trace_flags, "01");
            assert!(parse_traceparent(&ctx.traceparent_header()).is_some());
        }
    }

    #[test]
    fn make_subscriber_emits_flat_json_and_compact_pretty() {
        let json_writer = BufferWriter::default();
        let json_sub =
            make_subscriber(LogFormat::Json, EnvFilter::new("info"), json_writer.clone());
        tracing::subscriber::with_default(json_sub, || {
            tracing::info!("service.name" = SERVICE_NAME, port = 3721, "daemon started");
        });
        let raw_json = json_writer.output();
        let line = raw_json.lines().next().expect("expected one JSON line");
        let parsed: serde_json::Value = serde_json::from_str(line).expect("valid JSON");
        assert_eq!(parsed["level"], "INFO");
        assert_eq!(parsed["message"], "daemon started");
        assert_eq!(parsed["service.name"], "self-host");
        assert_eq!(parsed["port"], 3721);
        assert!(parsed.get("timestamp").and_then(|v| v.as_str()).is_some());
        assert!(parsed.get("target").and_then(|v| v.as_str()).is_some());
        assert!(
            parsed.get("fields").is_none(),
            "event fields must be flat, not nested under `fields`: {parsed}"
        );
        assert!(parsed.get("span").is_none());
        assert!(parsed.get("spans").is_none());

        let pretty_writer = BufferWriter::default();
        let pretty_sub = make_subscriber(
            LogFormat::Pretty,
            EnvFilter::new("info"),
            pretty_writer.clone(),
        );
        tracing::subscriber::with_default(pretty_sub, || {
            tracing::info!("service.name" = SERVICE_NAME, port = 3721, "daemon started");
        });
        let raw_pretty = pretty_writer.output();
        let pretty_line = raw_pretty.lines().next().expect("expected one pretty line");
        assert!(
            serde_json::from_str::<serde_json::Value>(pretty_line).is_err(),
            "pretty output must not be JSON: {pretty_line}"
        );
        assert!(pretty_line.contains("INFO"));
        assert!(pretty_line.contains("daemon started"));
        assert!(pretty_line.contains("port"));
        assert!(pretty_line.contains("3721"));
    }

    #[tokio::test]
    async fn http_middleware_logs_otel_fields_redacts_query_and_echoes_headers() {
        if crate::tests::ran_in_child_process() {
            return;
        }

        let router = Router::new()
            .route("/ok", get(|| async { "hello" }))
            .route("/missing", get(|| async { StatusCode::NOT_FOUND }))
            .route("/boom", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route(
                "/stream",
                get(|| async {
                    let stream = futures_util::stream::iter([
                        Ok::<_, io::Error>(Bytes::from_static(b"chunk-1-")),
                        Ok::<_, io::Error>(Bytes::from_static(b"chunk-2")),
                    ]);
                    Body::from_stream(stream)
                }),
            )
            .layer(middleware::from_fn(http_request_middleware));

        let writer = BufferWriter::default();
        let subscriber = make_subscriber(LogFormat::Json, EnvFilter::new("info"), writer.clone());

        let incoming_trace = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let (ok_resp, missing_resp, boom_resp, stream_body_len) = async {
            let ok_resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/ok?token=super-secret-value")
                        .header("traceparent", incoming_trace)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            let missing_resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/missing")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            let boom_resp = router
                .clone()
                .oneshot(Request::builder().uri("/boom").body(Body::empty()).unwrap())
                .await
                .unwrap();

            let stream_resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/stream?secret=never-log-me")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let stream_bytes = stream_resp.into_body().collect().await.unwrap().to_bytes();

            (ok_resp, missing_resp, boom_resp, stream_bytes.len())
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(boom_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(stream_body_len, 15);

        let echoed_traceparent = ok_resp
            .headers()
            .get(&TRACEPARENT_HEADER)
            .and_then(|v| v.to_str().ok())
            .expect("traceparent response header");
        let (trace_id, flags) = parse_traceparent(echoed_traceparent).expect("valid traceparent");
        assert_eq!(trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(flags, "01");
        assert_ne!(echoed_traceparent, incoming_trace);

        let request_id = ok_resp
            .headers()
            .get(&REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .expect("x-request-id response header");
        assert!(Uuid::parse_str(request_id).is_ok());

        let raw = writer.output();
        assert!(!raw.contains("super-secret-value"));
        assert!(!raw.contains("never-log-me"));

        let events: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).expect("NDJSON line"))
            .collect();
        assert_eq!(events.len(), 4, "expected 4 completion logs: {raw}");

        assert_eq!(events[0]["level"], "INFO");
        assert_eq!(events[0]["service.name"], "self-host");
        assert_eq!(events[0]["trace_id"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(events[0]["http.request.method"], "GET");
        assert_eq!(events[0]["http.response.status_code"], 200);
        assert_eq!(events[0]["url.path"], "/ok");
        assert_eq!(events[0]["http.response.body.size"], 5);
        assert!(events[0]["duration_ms"].is_number());
        assert_eq!(events[0]["message"], "http request completed");

        assert_eq!(events[1]["level"], "WARN");
        assert_eq!(events[1]["http.response.status_code"], 404);
        assert_eq!(events[1]["url.path"], "/missing");

        assert_eq!(events[2]["level"], "ERROR");
        assert_eq!(events[2]["http.response.status_code"], 500);
        assert_eq!(events[2]["url.path"], "/boom");

        assert_eq!(events[3]["level"], "INFO");
        assert_eq!(events[3]["http.response.status_code"], 200);
        assert_eq!(events[3]["url.path"], "/stream");
        assert_eq!(events[3]["http.response.body.size"], 15);
    }
}
