//! Streaming [`http_client::HttpClient`] backed by WaOS4's `wasi:http@0.3.0` (`wasdk::http`).
//!
//! Response bodies are pumped incrementally from WASI's `StreamReader<u8>` through a bounded
//! `futures::channel::mpsc` channel into `AsyncBody::from_reader`, giving true zero-buffering
//! SSE streaming with backpressure and prompt cancellation when the reader is dropped.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::{Context as _, Result, anyhow, bail};
use bytes::Bytes;
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use futures::{AsyncRead, AsyncReadExt as _, SinkExt as _, Stream as _};
use http_client::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use http_client::{
    AsyncBody, FollowRedirects, HttpClient, Inner, RedirectPolicy, Request, RequestTimeout,
    Response, Url,
};
use parking_lot::Mutex;
use wasdk::http::client as wasi_client;
use wasdk::http::types::{
    ErrorCode, Fields, Method as WasiMethod, Request as WasiRequest, RequestOptions,
    Response as WasiResponse, Scheme as WasiScheme,
};

const DEFAULT_USER_AGENT: &str = "Zed/0.1.1 (WaOS)";
const DEFAULT_MAX_REDIRECTS: usize = 10;
const REQUEST_CHUNK_SIZE: usize = 64 * 1024;
const RESPONSE_CHUNK_SIZE: usize = 16 * 1024;
const RESPONSE_CHANNEL_CAPACITY: usize = 16;

/// Hop-by-hop headers forbidden by `wasi:http` plus headers managed by the transport:
/// - `host` is derived from the request authority (and changes across redirects).
/// - `accept-encoding` is stripped because WaOS's host `reqwest` client does not transparently
///   decompress response bodies, so requesting identity encoding preserves raw JSON / SSE text.
const STRIPPED_REQUEST_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "accept-encoding",
];

pub struct WaosHttpClient {
    user_agent: HeaderValue,
}

impl WaosHttpClient {
    pub fn new() -> Self {
        Self {
            user_agent: HeaderValue::from_static(DEFAULT_USER_AGENT),
        }
    }
}

impl Default for WaosHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient for WaosHttpClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(&self, req: Request<AsyncBody>) -> BoxFuture<'static, Result<Response<AsyncBody>>> {
        let default_user_agent = self.user_agent.clone();
        let (tx, rx) = oneshot::channel();
        // Drive WASI resources (`!Send`) on the guest's cooperative executor and hand the `Send`
        // `Response<AsyncBody>` back over a oneshot channel.
        wasdk::spawn(async move {
            let result = send_with_redirects(req, default_user_agent).await;
            let _ = tx.send(result);
        });
        Box::pin(async move {
            rx.await
                .map_err(|_| anyhow!("WASI HTTP task terminated before producing a response"))?
        })
    }
}

async fn send_with_redirects(
    req: Request<AsyncBody>,
    default_user_agent: HeaderValue,
) -> Result<Response<AsyncBody>> {
    wasdk::process::ensure_capability("http", "connect to AI providers and web services")
        .await
        .context("HTTP capability denied by WaOS")?;

    let (parts, body) = req.into_parts();
    let max_redirects = max_redirects_for(&parts.extensions);
    let timeout = parts.extensions.get::<RequestTimeout>().copied();

    let mut method = parts.method;
    let mut current_url = parse_url(&parts.uri)?;
    let mut headers = parts.headers;
    if !headers.contains_key(http_client::http::header::USER_AGENT) {
        headers.insert(http_client::http::header::USER_AGENT, default_user_agent);
    }

    // If redirects may be followed and the caller passed a streaming request body, buffer the
    // outgoing body once so 307/308 redirects can replay it cleanly. When redirects are disabled,
    // keep the outgoing body unbuffered and stream it directly.
    let mut outgoing_body = if max_redirects > 0 {
        match body.0 {
            Inner::Empty => OutgoingBody::Empty,
            Inner::Bytes(cursor) => {
                let bytes = cursor.into_inner();
                if bytes.is_empty() {
                    OutgoingBody::Empty
                } else {
                    OutgoingBody::Buffered(bytes)
                }
            }
            Inner::AsyncReader(mut reader) => {
                let mut buf = Vec::new();
                reader
                    .read_to_end(&mut buf)
                    .await
                    .context("failed reading outgoing HTTP request body")?;
                if buf.is_empty() {
                    OutgoingBody::Empty
                } else {
                    OutgoingBody::Buffered(Bytes::from(buf))
                }
            }
        }
    } else {
        match body.0 {
            Inner::Empty => OutgoingBody::Empty,
            Inner::Bytes(cursor) => {
                let bytes = cursor.into_inner();
                if bytes.is_empty() {
                    OutgoingBody::Empty
                } else {
                    OutgoingBody::Buffered(bytes)
                }
            }
            Inner::AsyncReader(reader) => OutgoingBody::Stream(Some(reader)),
        }
    };

    let mut redirects_followed = 0usize;
    loop {
        let wasi_resp = send_once(
            &method,
            &current_url,
            &headers,
            &mut outgoing_body,
            timeout,
        )
        .await?;

        let status_code = wasi_resp.get_status_code();
        let status = StatusCode::from_u16(status_code)
            .with_context(|| format!("invalid HTTP status code {status_code}"))?;

        let raw_headers = {
            let resp_headers = wasi_resp.get_headers();
            resp_headers.copy_all()
        };

        if redirects_followed < max_redirects && is_redirect_status(status) {
            if let Some(location) = find_location_header(&raw_headers) {
                let next_url = current_url
                    .join(&location)
                    .with_context(|| format!("invalid redirect Location {location:?}"))?;
                if !matches!(next_url.scheme(), "http" | "https") {
                    bail!(
                        "refusing to follow redirect to unsupported scheme {:?}",
                        next_url.scheme()
                    );
                }

                // Drop the redirect response before issuing the next hop.
                drop(wasi_resp);

                if !same_origin(&current_url, &next_url) {
                    headers.remove(http_client::http::header::AUTHORIZATION);
                    headers.remove(http_client::http::header::COOKIE);
                    headers.remove(http_client::http::header::PROXY_AUTHORIZATION);
                }

                let switch_to_get = status == StatusCode::SEE_OTHER
                    || ((status == StatusCode::MOVED_PERMANENTLY
                        || status == StatusCode::FOUND)
                        && method == Method::POST);
                if switch_to_get {
                    method = Method::GET;
                    outgoing_body = OutgoingBody::Empty;
                    headers.remove(http_client::http::header::CONTENT_LENGTH);
                    headers.remove(http_client::http::header::CONTENT_TYPE);
                }

                current_url = next_url;
                redirects_followed += 1;
                continue;
            }
        }

        return Ok(build_streaming_response(status, raw_headers, wasi_resp)?);
    }
}

enum OutgoingBody {
    Empty,
    Buffered(Bytes),
    Stream(Option<Pin<Box<dyn AsyncRead + Send + Sync>>>),
}

async fn send_once(
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: &mut OutgoingBody,
    timeout: Option<RequestTimeout>,
) -> Result<WasiResponse> {
    let wasi_headers = Fields::new();
    for (name, value) in headers.iter() {
        let name_str = name.as_str();
        if STRIPPED_REQUEST_HEADERS
            .iter()
            .any(|stripped| name_str.eq_ignore_ascii_case(stripped))
        {
            continue;
        }
        wasi_headers
            .append(name_str, value.as_bytes())
            .map_err(|err| anyhow!("failed setting HTTP header `{name_str}`: {err:?}"))?;
    }

    let options = timeout.map(|RequestTimeout(duration)| {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let opts = RequestOptions::new();
        let _ = opts.set_connect_timeout(Some(nanos));
        let _ = opts.set_first_byte_timeout(Some(nanos));
        let _ = opts.set_between_bytes_timeout(Some(nanos));
        opts
    });

    let (trailers_tx, trailers_rx) =
        wasdk::wit_future::new::<Result<Option<Fields>, ErrorCode>>(|| Ok(None));

    let (contents, body_pump) = match body {
        OutgoingBody::Empty => (None, BodyPump::None),
        OutgoingBody::Buffered(bytes) => {
            let (body_tx, body_rx) = wasdk::wit_stream::new::<u8>();
            (Some(body_rx), BodyPump::Bytes(body_tx, bytes.clone()))
        }
        OutgoingBody::Stream(reader_slot) => {
            if let Some(reader) = reader_slot.take() {
                let (body_tx, body_rx) = wasdk::wit_stream::new::<u8>();
                (Some(body_rx), BodyPump::Stream(body_tx, reader))
            } else {
                (None, BodyPump::None)
            }
        }
    };

    let (wasi_req, tx_done) = WasiRequest::new(wasi_headers, contents, trailers_rx, options);

    wasi_req
        .set_method(&to_wasi_method(method))
        .map_err(|()| anyhow!("invalid HTTP method {method}"))?;
    wasi_req
        .set_scheme(Some(&to_wasi_scheme(url.scheme())))
        .map_err(|()| anyhow!("invalid URI scheme {:?}", url.scheme()))?;

    let authority = url_authority(url)?;
    wasi_req
        .set_authority(Some(&authority))
        .map_err(|()| anyhow!("invalid URI authority {authority:?}"))?;

    let path_with_query = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    wasi_req
        .set_path_with_query(Some(&path_with_query))
        .map_err(|()| anyhow!("invalid URI path {path_with_query:?}"))?;

    // Pump outgoing body + trailers concurrently with `client::send` so large bodies never
    // deadlock against bounded host channels.
    wasdk::spawn(async move {
        match body_pump {
            BodyPump::None => {}
            BodyPump::Bytes(mut body_tx, bytes) => {
                for chunk in bytes.chunks(REQUEST_CHUNK_SIZE) {
                    body_tx.write_all(chunk.to_vec()).await;
                }
                drop(body_tx);
            }
            BodyPump::Stream(mut body_tx, mut reader) => {
                let mut buf = vec![0u8; REQUEST_CHUNK_SIZE];
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            body_tx.write_all(buf[..n].to_vec()).await;
                        }
                        Err(err) => {
                            log::error!("error reading outgoing HTTP request body: {err}");
                            break;
                        }
                    }
                }
                drop(body_tx);
            }
        }
        let _ = trailers_tx.write(Ok(None)).await;
    });

    let response = wasi_client::send(wasi_req)
        .await
        .map_err(|err| anyhow!("HTTP request to {url} failed: {err:?}"))?;

    // Keep `tx_done` alive until the host completes sending headers/receiving the response.
    drop(tx_done);

    Ok(response)
}

enum BodyPump {
    None,
    Bytes(wasdk::StreamWriter<u8>, Bytes),
    Stream(
        wasdk::StreamWriter<u8>,
        Pin<Box<dyn AsyncRead + Send + Sync>>,
    ),
}

fn build_streaming_response(
    status: StatusCode,
    raw_headers: Vec<(String, Vec<u8>)>,
    wasi_resp: WasiResponse,
) -> Result<Response<AsyncBody>> {
    let mut builder = Response::builder().status(status);
    for (name, value) in raw_headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(&value),
        ) {
            builder = builder.header(header_name, header_value);
        }
    }

    let (res_tx, res_rx) = wasdk::wit_future::new::<Result<(), ErrorCode>>(|| Ok(()));
    let (mut resp_body, resp_trailers_fut) = WasiResponse::consume_body(wasi_resp, res_rx);

    let (mut chunk_tx, chunk_rx) = mpsc::channel::<io::Result<Vec<u8>>>(RESPONSE_CHANNEL_CAPACITY);
    wasdk::spawn(async move {
        let mut reader_dropped = false;
        loop {
            let (stream_status, chunk) =
                resp_body.read(Vec::with_capacity(RESPONSE_CHUNK_SIZE)).await;
            if !chunk.is_empty() && chunk_tx.send(Ok(chunk)).await.is_err() {
                reader_dropped = true;
                break;
            }
            if matches!(stream_status, wasdk::StreamResult::Dropped) {
                break;
            }
        }
        drop(resp_body);
        let _ = res_tx.write(Ok(())).await;
        if !reader_dropped {
            if let Err(err) = resp_trailers_fut.await {
                let _ = chunk_tx
                    .send(Err(io::Error::other(format!(
                        "HTTP response stream error: {err:?}"
                    ))))
                    .await;
            }
        }
    });

    let body = AsyncBody::from_reader(ChannelAsyncRead::new(chunk_rx));
    builder
        .body(body)
        .context("failed to construct HTTP response")
}

/// Thread-safe `AsyncRead` adapter around a bounded `mpsc::Receiver<io::Result<Vec<u8>>>`.
struct ChannelAsyncRead {
    state: Mutex<ChannelReaderState>,
}

struct ChannelReaderState {
    rx: mpsc::Receiver<io::Result<Vec<u8>>>,
    current: Vec<u8>,
    offset: usize,
}

impl ChannelAsyncRead {
    fn new(rx: mpsc::Receiver<io::Result<Vec<u8>>>) -> Self {
        Self {
            state: Mutex::new(ChannelReaderState {
                rx,
                current: Vec::new(),
                offset: 0,
            }),
        }
    }
}

impl AsyncRead for ChannelAsyncRead {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut state = self.state.lock();
        loop {
            if state.offset < state.current.len() {
                let remaining = &state.current[state.offset..];
                let to_copy = remaining.len().min(buf.len());
                buf[..to_copy].copy_from_slice(&remaining[..to_copy]);
                state.offset += to_copy;
                if state.offset == state.current.len() {
                    state.current.clear();
                    state.offset = 0;
                }
                return Poll::Ready(Ok(to_copy));
            }

            match Pin::new(&mut state.rx).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(0)),
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Err(err)),
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    state.current = chunk;
                    state.offset = 0;
                }
            }
        }
    }
}

fn max_redirects_for(extensions: &http_client::http::Extensions) -> usize {
    if let Some(policy) = extensions.get::<RedirectPolicy>() {
        return match policy {
            RedirectPolicy::NoFollow => 0,
            RedirectPolicy::FollowLimit(limit) => *limit as usize,
            RedirectPolicy::FollowAll => DEFAULT_MAX_REDIRECTS,
        };
    }
    if let Some(FollowRedirects(follow)) = extensions.get::<FollowRedirects>() {
        return if *follow { DEFAULT_MAX_REDIRECTS } else { 0 };
    }
    0
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn find_location_header(headers: &[(String, Vec<u8>)]) -> Option<String> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .map(str::to_owned)
}

fn parse_url(uri: &Uri) -> Result<Url> {
    let raw = uri.to_string();
    Url::parse(&raw).with_context(|| format!("invalid HTTP request URL {raw:?}"))
}

fn url_authority(url: &Url) -> Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("HTTP request URL {url} has no host"))?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn to_wasi_method(method: &Method) -> WasiMethod {
    match *method {
        Method::GET => WasiMethod::Get,
        Method::HEAD => WasiMethod::Head,
        Method::POST => WasiMethod::Post,
        Method::PUT => WasiMethod::Put,
        Method::DELETE => WasiMethod::Delete,
        Method::CONNECT => WasiMethod::Connect,
        Method::OPTIONS => WasiMethod::Options,
        Method::TRACE => WasiMethod::Trace,
        Method::PATCH => WasiMethod::Patch,
        _ => WasiMethod::Other(method.as_str().to_owned()),
    }
}

fn to_wasi_scheme(scheme: &str) -> WasiScheme {
    match scheme {
        "http" => WasiScheme::Http,
        "https" => WasiScheme::Https,
        other => WasiScheme::Other(other.to_owned()),
    }
}
