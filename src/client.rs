//! Async HTTP client for a running RustXNG instance.
//!
//! The client mirrors the machine-readable JSON API (`docs/openapi.yaml`):
//! `/search`, `/scrape` (GET and POST), `/crawl`, `/map`, `/extract`,
//! `/research` (including its `text/event-stream` mode), `/healthz` and
//! `/readyz`. Every response struct keeps unknown server fields in `extra`,
//! so a newer server never breaks an older client.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::Method;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
    USER_AGENT,
};
use serde::{Deserialize, Serialize};

/// Default cap on one decoded response body, or on one whole event stream.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// Cap on one server-sent event, including its unfinished line.
pub const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
/// Error bodies are cut here rather than rejected, to keep the HTTP status.
const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;

/// Errors a [`RustXngClient`] call can return.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The base URL is not an absolute `http(s)` URL, or it carries a query
    /// string or fragment.
    #[error("invalid base URL {0:?}")]
    InvalidBaseUrl(String),
    /// The HTTP transport failed (DNS, connect, read, ...).
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),
    /// The server answered with a non-success status; `body` is the raw
    /// response text and `retry_after` the numeric `Retry-After` seconds.
    #[error("API error {status}: {message}")]
    Api {
        status: u16,
        message: String,
        body: String,
        retry_after: Option<u64>,
    },
    /// A success body was not the expected JSON.
    #[error("failed to decode JSON response: {0}")]
    Decode(#[from] serde_json::Error),
    /// The response body exceeded the configured cap.
    #[error("response body exceeds {limit} bytes")]
    ResponseTooLarge { limit: usize },
    /// The event stream was malformed or an event exceeded [`MAX_EVENT_BYTES`].
    #[error("stream error: {0}")]
    Stream(String),
}

/// A `true`/`false` flag as the `1`/`0` spelling the API's flag params use.
fn flag(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

/// Async client for one RustXNG base URL, optionally behind a path prefix.
#[derive(Debug, Clone)]
pub struct RustXngClient {
    base_url: url::Url,
    http: reqwest::Client,
    /// Default headers sent with every request (auth, user agent, ...).
    headers: HeaderMap,
    max_response_bytes: usize,
}

/// Builder for [`RustXngClient`]; see [`RustXngClient::builder`].
#[derive(Debug)]
pub struct ClientBuilder {
    base_url: String,
    timeout: Option<Duration>,
    headers: HeaderMap,
    http: Option<reqwest::Client>,
    max_response_bytes: usize,
}

impl ClientBuilder {
    /// Sets the timeout of the internally built HTTP client. Ignored when
    /// [`ClientBuilder::http_client`] supplies a ready-made client.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Adds a default header sent with every request. Panics on an invalid
    /// name or value, like `reqwest`'s own builder — both are static input.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        let name = HeaderName::from_bytes(name.as_bytes()).expect("invalid header name");
        let value = HeaderValue::from_str(value).expect("invalid header value");
        self.headers.append(name, value);
        self
    }

    /// Sends `Authorization: Bearer <token>` with every request.
    pub fn bearer_token(mut self, token: &str) -> Self {
        let mut value =
            HeaderValue::from_str(&format!("Bearer {token}")).expect("invalid bearer token");
        // Keeps the token out of `Debug` output.
        value.set_sensitive(true);
        self.headers.insert(AUTHORIZATION, value);
        self
    }

    /// Overrides the `User-Agent` sent with every request.
    pub fn user_agent(mut self, user_agent: &str) -> Self {
        self.headers.insert(
            USER_AGENT,
            HeaderValue::from_str(user_agent).expect("invalid user agent"),
        );
        self
    }

    /// Uses a caller-configured HTTP client (pool, proxy, TLS, ...) instead
    /// of building one from `timeout`.
    ///
    /// The caller controls the redirect policy of a supplied client. The
    /// built-in client never follows redirects, whereas `reqwest` follows up
    /// to 10 by default and strips only well-known credential headers across
    /// origins: custom headers such as API keys reach the redirect target.
    /// Configure [`reqwest::redirect::Policy::none`] to avoid that.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http = Some(client);
        self
    }

    /// Caps one decoded response body, or one whole event stream. Defaults to
    /// [`DEFAULT_MAX_RESPONSE_BYTES`].
    pub fn max_response_bytes(mut self, limit: usize) -> Self {
        self.max_response_bytes = limit;
        self
    }

    /// Validates the base URL and builds the client.
    pub fn build(self) -> Result<RustXngClient, ClientError> {
        let mut base_url = url::Url::parse(&self.base_url)
            .map_err(|error| ClientError::InvalidBaseUrl(format!("{}: {error}", self.base_url)))?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(ClientError::InvalidBaseUrl(format!(
                "scheme must be http or https: {:?}",
                base_url.scheme()
            )));
        }
        // Joining an endpoint path would silently drop either of these.
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(ClientError::InvalidBaseUrl(
                "query strings and fragments are not supported".to_string(),
            ));
        }
        // `Url::join` replaces the last segment unless the base ends in `/`,
        // so a path prefix on the base URL survives joining endpoint paths.
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }
        let http = match self.http {
            Some(client) => client,
            None => {
                // A redirect would carry custom auth headers to another origin.
                let mut builder =
                    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
                if let Some(timeout) = self.timeout {
                    builder = builder.timeout(timeout);
                }
                builder.build()?
            }
        };
        Ok(RustXngClient {
            base_url,
            http,
            headers: self.headers,
            max_response_bytes: self.max_response_bytes,
        })
    }
}

impl RustXngClient {
    /// Creates a client for `base_url` (e.g. `http://127.0.0.1:29483`).
    pub fn new(base_url: impl AsRef<str>) -> Result<Self, ClientError> {
        Self::builder(base_url).build()
    }

    /// Starts a builder for finer configuration.
    pub fn builder(base_url: impl AsRef<str>) -> ClientBuilder {
        ClientBuilder {
            base_url: base_url.as_ref().to_string(),
            timeout: None,
            headers: HeaderMap::new(),
            http: None,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    /// The validated base URL every endpoint path is joined onto.
    pub fn base_url(&self) -> &url::Url {
        &self.base_url
    }

    /// Builds a request with the default headers attached.
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        // The scheme was validated in `build`, so joining a relative path
        // cannot fail.
        let url = self
            .base_url
            .join(path)
            .expect("base URL has an http(s) scheme");
        self.http.request(method, url).headers(self.headers.clone())
    }

    /// Turns a non-success response into [`ClientError::Api`], reading the
    /// `error` field of the JSON envelope when present.
    async fn api_error(mut response: reqwest::Response) -> ClientError {
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let mut bytes = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            let room = MAX_ERROR_BODY_BYTES - bytes.len();
            bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if chunk.len() >= room {
                break;
            }
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let message = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(|error| error.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| {
                if body.is_empty() {
                    format!("HTTP status {status}")
                } else {
                    body.clone()
                }
            });
        ClientError::Api {
            status,
            message,
            body,
            retry_after,
        }
    }

    /// Reads a body, giving up once it exceeds the configured cap.
    async fn read_body(&self, mut response: reqwest::Response) -> Result<Vec<u8>, ClientError> {
        let limit = self.max_response_bytes;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > limit - body.len() {
                return Err(ClientError::ResponseTooLarge { limit });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Decodes a success body as JSON.
    async fn decode<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, ClientError> {
        if !response.status().is_success() {
            return Err(Self::api_error(response).await);
        }
        Ok(serde_json::from_slice(&self.read_body(response).await?)?)
    }

    /// `GET /healthz`: whether the process answers "OK".
    pub async fn healthz(&self) -> Result<bool, ClientError> {
        let response = self.request(Method::GET, "healthz").send().await?;
        if !response.status().is_success() {
            return Err(Self::api_error(response).await);
        }
        let body = self.read_body(response).await?;
        Ok(body.trim_ascii() == b"OK")
    }

    /// `GET /readyz`: the readiness report. A 503 still carries the JSON
    /// body, so it decodes as `ready: false` instead of an error.
    pub async fn readyz(&self) -> Result<ReadyStatus, ClientError> {
        let response = self.request(Method::GET, "readyz").send().await?;
        let status = response.status();
        if status.is_success() || status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Ok(serde_json::from_slice(&self.read_body(response).await?)?);
        }
        Err(Self::api_error(response).await)
    }

    /// `GET /search?format=json` with the query's parameters.
    pub async fn search(&self, query: &SearchQuery) -> Result<SearchApiResponse, ClientError> {
        let response = self
            .request(Method::GET, "search")
            .query(&query.pairs())
            .send()
            .await?;
        self.decode(response).await
    }

    /// `GET /scrape`: one page in the requested formats.
    pub async fn scrape(&self, query: &ScrapeQuery) -> Result<ScrapeApiResult, ClientError> {
        let response = self
            .request(Method::GET, "scrape")
            .query(&query.pairs())
            .send()
            .await?;
        self.decode(response).await
    }

    /// `POST /scrape`: a bounded batch of pages in one request.
    pub async fn scrape_batch(
        &self,
        request: &ScrapeBatchRequest,
    ) -> Result<ScrapeBatchResponse, ClientError> {
        let response = self
            .request(Method::POST, "scrape")
            .json(request)
            .send()
            .await?;
        self.decode(response).await
    }

    /// `GET /crawl`: a bounded same-origin crawl from `query.url`.
    pub async fn crawl(&self, query: &CrawlQuery) -> Result<CrawlApiReport, ClientError> {
        let response = self
            .request(Method::GET, "crawl")
            .query(&query.pairs())
            .send()
            .await?;
        self.decode(response).await
    }

    /// `GET /map`: the URLs a site declares, without fetching them.
    pub async fn map(&self, query: &MapQuery) -> Result<MapApiReport, ClientError> {
        let response = self
            .request(Method::GET, "map")
            .query(&query.pairs())
            .send()
            .await?;
        self.decode(response).await
    }

    /// `GET /extract`: structured records of one page.
    pub async fn extract(&self, query: &ExtractQuery) -> Result<ExtractApiReport, ClientError> {
        let response = self
            .request(Method::GET, "extract")
            .query(&query.pairs())
            .send()
            .await?;
        self.decode(response).await
    }

    /// `GET /research` for a basic query, `POST /research` once an extended
    /// field (`depth`, `queries`, ...) is set, because the GET query string
    /// has no place for them.
    pub async fn research(&self, query: &ResearchQuery) -> Result<ResearchApiReport, ClientError> {
        let response = self.research_send(query, false).await?;
        self.decode(response).await
    }

    /// Collects every event of a research stream into a vector.
    pub async fn research_stream(
        &self,
        query: &ResearchQuery,
    ) -> Result<Vec<ResearchStreamEvent>, ClientError> {
        let mut events = Vec::new();
        self.research_stream_each(query, |event| events.push(event))
            .await?;
        Ok(events)
    }

    /// Streams research events to `on_event` as they arrive. A plain JSON
    /// answer (a server without streaming support) arrives as one `done`
    /// event carrying the report body. Events already delivered stay delivered
    /// when the stream later fails or exceeds a size cap.
    pub async fn research_stream_each(
        &self,
        query: &ResearchQuery,
        mut on_event: impl FnMut(ResearchStreamEvent),
    ) -> Result<(), ClientError> {
        let mut response = self.research_send(query, true).await?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.contains("text/event-stream") {
            let body = self.read_body(response).await?;
            on_event(ResearchStreamEvent {
                event: "done".to_string(),
                data: String::from_utf8_lossy(&body).into_owned(),
            });
            return Ok(());
        }
        let limit = self.max_response_bytes;
        let mut received = 0usize;
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        // `chunk` yields whatever the transport delivered, so a frame can
        // span any number of chunks; the parser buffers until a blank line.
        while let Some(chunk) = response.chunk().await? {
            received = received.saturating_add(chunk.len());
            if received > limit {
                return Err(ClientError::ResponseTooLarge { limit });
            }
            let parsed = parser.feed(&chunk, &mut events);
            events.drain(..).for_each(&mut on_event);
            parsed?;
        }
        parser.finish(&mut events);
        events.drain(..).for_each(&mut on_event);
        Ok(())
    }

    /// Sends a research request, asking for a stream when `stream` is set.
    async fn research_send(
        &self,
        query: &ResearchQuery,
        stream: bool,
    ) -> Result<reqwest::Response, ClientError> {
        let builder = if query.is_extended() {
            self.request(Method::POST, "research")
                .json(&ResearchPostBody { query, stream })
        } else {
            let mut pairs = vec![("q".to_string(), query.q.clone())];
            if let Some(max_queries) = query.max_queries {
                pairs.push(("max_queries".to_string(), max_queries.to_string()));
            }
            if let Some(max_sources) = query.max_sources {
                pairs.push(("max_sources".to_string(), max_sources.to_string()));
            }
            if stream {
                pairs.push(("stream".to_string(), "1".to_string()));
            }
            self.request(Method::GET, "research").query(&pairs)
        };
        let builder = if stream {
            builder.header(ACCEPT, "text/event-stream")
        } else {
            builder
        };
        let response = builder.send().await?;
        if !response.status().is_success() {
            return Err(Self::api_error(response).await);
        }
        Ok(response)
    }
}

/// Incremental `text/event-stream` parser. Events dispatch at a blank line;
/// lines end in CR, LF or CRLF, and may be split across arbitrary chunks.
#[derive(Default)]
struct SseParser {
    /// The unfinished line.
    buf: Vec<u8>,
    event: String,
    /// `None` until the current event has a `data:` line.
    data: Option<String>,
    /// The last chunk ended in CR, so a leading LF belongs to that terminator.
    skip_lf: bool,
    /// A byte order mark is only allowed on the first line.
    past_first_line: bool,
}

impl SseParser {
    /// Consumes a chunk, pushing completed events to `out`.
    fn feed(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<ResearchStreamEvent>,
    ) -> Result<(), ClientError> {
        let mut rest = chunk;
        if self.skip_lf && !rest.is_empty() {
            rest = rest.strip_prefix(b"\n").unwrap_or(rest);
            self.skip_lf = false;
        }
        while let Some(end) = rest.iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
            self.buffer(&rest[..end])?;
            let is_cr = rest[end] == b'\r';
            rest = &rest[end + 1..];
            if is_cr {
                self.skip_lf = rest.is_empty();
                rest = rest.strip_prefix(b"\n").unwrap_or(rest);
            }
            self.end_line(out);
        }
        self.buffer(rest)
    }

    /// Appends to the unfinished line, bounding the whole pending event.
    fn buffer(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        let pending = self.buf.len() + self.event.len() + self.data.as_ref().map_or(0, String::len);
        if pending + bytes.len() > MAX_EVENT_BYTES {
            return Err(ClientError::Stream(format!(
                "event exceeds {MAX_EVENT_BYTES} bytes"
            )));
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Flushes a trailing event the server did not end with a blank line.
    fn finish(&mut self, out: &mut Vec<ResearchStreamEvent>) {
        if !self.buf.is_empty() {
            self.end_line(out);
        }
        self.dispatch(out);
    }

    fn end_line(&mut self, out: &mut Vec<ResearchStreamEvent>) {
        let bytes = std::mem::take(&mut self.buf);
        let text = String::from_utf8_lossy(&bytes);
        let line = if std::mem::replace(&mut self.past_first_line, true) {
            &*text
        } else {
            text.strip_prefix('\u{feff}').unwrap_or(&text)
        };
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            },
            // Comments have an empty field name; `id` and `retry` carry no
            // payload for this client.
            _ => {}
        }
    }

    /// Ends the current event, emitting it only if it had a `data:` line.
    fn dispatch(&mut self, out: &mut Vec<ResearchStreamEvent>) {
        let event = std::mem::take(&mut self.event);
        if let Some(data) = self.data.take() {
            let event = if event.is_empty() {
                "message".to_string()
            } else {
                event
            };
            out.push(ResearchStreamEvent { event, data });
        }
    }
}

/// One server-sent event of a research stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchStreamEvent {
    /// The `event:` field, `message` when the server sent none.
    pub event: String,
    /// The `data:` payload; multiple data lines are joined with `\n`.
    pub data: String,
}

impl ResearchStreamEvent {
    /// Parses `data` as JSON, when the server sent a JSON payload.
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_str(&self.data).ok()
    }
}

/// `GET /healthz`/`/readyz` readiness report.
#[derive(Debug, Clone, Deserialize)]
pub struct ReadyStatus {
    pub ready: bool,
    #[serde(default)]
    pub engines: usize,
    #[serde(default)]
    pub local_index: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Fields a newer server adds.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Query parameters of `GET /search`; always sent with `format=json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    /// The search terms (required by the server).
    pub q: String,
    /// Comma-joined on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<String>>,
    /// Comma-joined on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pageno: Option<u32>,
    /// `day`, `week`, `month` or `year`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_range: Option<String>,
    /// 0..=2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safesearch: Option<u8>,
    /// Adds `score_breakdown` and `query_understanding` to the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explain: Option<bool>,
    /// Routing hint such as `local_first`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_evidence: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    /// Fetches and returns the page text of the top results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_raw_content: Option<bool>,
}

impl SearchQuery {
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            ("q".to_string(), self.q.clone()),
            ("format".to_string(), "json".to_string()),
        ];
        if let Some(categories) = &self.categories {
            pairs.push(("categories".to_string(), categories.join(",")));
        }
        if let Some(engines) = &self.engines {
            pairs.push(("engines".to_string(), engines.join(",")));
        }
        if let Some(language) = &self.language {
            pairs.push(("language".to_string(), language.clone()));
        }
        if let Some(pageno) = self.pageno {
            pairs.push(("pageno".to_string(), pageno.to_string()));
        }
        if let Some(time_range) = &self.time_range {
            pairs.push(("time_range".to_string(), time_range.clone()));
        }
        if let Some(safesearch) = self.safesearch {
            pairs.push(("safesearch".to_string(), safesearch.to_string()));
        }
        if let Some(explain) = self.explain {
            pairs.push(("explain".to_string(), flag(explain).to_string()));
        }
        if let Some(mode) = &self.mode {
            pairs.push(("mode".to_string(), mode.clone()));
        }
        if let Some(include_evidence) = self.include_evidence {
            pairs.push((
                "include_evidence".to_string(),
                flag(include_evidence).to_string(),
            ));
        }
        if let Some(tokenizer) = &self.tokenizer {
            pairs.push(("tokenizer".to_string(), tokenizer.clone()));
        }
        if let Some(max_tokens) = self.max_tokens {
            pairs.push(("max_tokens".to_string(), max_tokens.to_string()));
        }
        if let Some(include_raw_content) = self.include_raw_content {
            pairs.push((
                "include_raw_content".to_string(),
                flag(include_raw_content).to_string(),
            ));
        }
        pairs
    }
}

/// `GET /search?format=json` answer (upstream-compatible fields plus the
/// instance's extensions).
#[derive(Debug, Clone, Deserialize)]
pub struct SearchApiResponse {
    #[serde(default)]
    pub query: String,
    /// Only present with `full=1`.
    #[serde(default)]
    pub number_of_results: Option<u64>,
    #[serde(default)]
    pub results: Vec<SearchApiResult>,
    #[serde(default)]
    pub answers: Vec<SearchAnswer>,
    #[serde(default)]
    pub corrections: Vec<String>,
    #[serde(default)]
    pub infoboxes: Vec<serde_json::Value>,
    #[serde(default)]
    pub suggestions: Vec<String>,
    /// `[engine, error text]` pairs.
    #[serde(default)]
    pub unresponsive_engines: Vec<(String, String)>,
    #[serde(default)]
    pub suspended_engines: Vec<SuspendedEngine>,
    /// Present when the query asked for `explain=1`.
    #[serde(default)]
    pub query_understanding: Option<QueryUnderstanding>,
    /// Fields a newer server adds.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One `{"answer": "..."}` entry of a search response.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchAnswer {
    #[serde(default)]
    pub answer: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One result of a search response.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchApiResult {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub engine: String,
    #[serde(default)]
    pub engines: Vec<String>,
    #[serde(default)]
    pub positions: Vec<u32>,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub category: String,
    /// The server emits empty strings rather than null for these.
    #[serde(default)]
    pub img_src: String,
    #[serde(default)]
    pub thumbnail: String,
    #[serde(default)]
    pub author: String,
    #[serde(default, rename = "publishedDate")]
    pub published_date: Option<String>,
    #[serde(default)]
    pub priority: String,
    /// Engine metadata as one `"key: value | ..."` string.
    #[serde(default)]
    pub metadata: String,
    #[serde(default)]
    pub template: String,
    #[serde(default)]
    pub raw_content: Option<String>,
    #[serde(default)]
    pub raw_content_truncated: Option<bool>,
    #[serde(default)]
    pub raw_content_status: Option<String>,
    #[serde(default)]
    pub raw_content_error: Option<String>,
    #[serde(default)]
    pub relevance_score: Option<f64>,
    #[serde(default)]
    pub score_breakdown: Option<ScoreBreakdown>,
    #[serde(default)]
    pub merged_sources: Vec<String>,
    #[serde(default)]
    pub source_family: Option<String>,
    /// Fields a newer server adds.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Components of a result's `score`, present with `explain=1`.
#[derive(Debug, Clone, Deserialize)]
pub struct ScoreBreakdown {
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub relevance: f64,
    #[serde(default)]
    pub agreement: f64,
    #[serde(default)]
    pub text_match: f64,
    #[serde(default)]
    pub freshness: f64,
    #[serde(default)]
    pub spam_penalty: f64,
    #[serde(default)]
    pub page_factor: f64,
    #[serde(default)]
    pub authority: f64,
    #[serde(default)]
    pub language: f64,
    #[serde(default)]
    pub embedding: f64,
    #[serde(default)]
    pub site_promotion: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// An engine suspended right now, as reported with search results.
#[derive(Debug, Clone, Deserialize)]
pub struct SuspendedEngine {
    pub engine: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub seconds_remaining: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Lexical analysis of the query, present with `explain=1`.
#[derive(Debug, Clone, Deserialize)]
pub struct QueryUnderstanding {
    #[serde(default)]
    pub normalized: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub intent: String,
    #[serde(default)]
    pub intent_confidence: u8,
    #[serde(default)]
    pub freshness: Freshness,
    #[serde(default)]
    pub terms: Vec<QueryTerm>,
    #[serde(default)]
    pub entities: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// The freshness requirement: `"any"`/`"recent"`, or `{"year": N}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Freshness {
    Simple(String),
    Year { year: u16 },
}

impl Default for Freshness {
    fn default() -> Self {
        Self::Simple("any".to_string())
    }
}

/// One analyzed term of the query.
#[derive(Debug, Clone, Deserialize)]
pub struct QueryTerm {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub weight: f64,
    #[serde(default)]
    pub is_entity: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Query parameters of `GET /scrape`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScrapeQuery {
    /// Absolute http(s) URL of the page (required by the server).
    pub url: String,
    /// Comma-joined on the wire; `markdown` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formats: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_fingerprint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_modified_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_none_match: Option<String>,
}

impl ScrapeQuery {
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![("url".to_string(), self.url.clone())];
        if let Some(formats) = &self.formats {
            pairs.push(("formats".to_string(), formats.join(",")));
        }
        if let Some(max_chars) = self.max_chars {
            pairs.push(("max_chars".to_string(), max_chars.to_string()));
        }
        if let Some(include_fingerprint) = self.include_fingerprint {
            pairs.push((
                "include_fingerprint".to_string(),
                flag(include_fingerprint).to_string(),
            ));
        }
        if let Some(accept_language) = &self.accept_language {
            pairs.push(("accept_language".to_string(), accept_language.clone()));
        }
        if let Some(if_modified_since) = &self.if_modified_since {
            pairs.push(("if_modified_since".to_string(), if_modified_since.clone()));
        }
        if let Some(if_none_match) = &self.if_none_match {
            pairs.push(("if_none_match".to_string(), if_none_match.clone()));
        }
        pairs
    }
}

/// JSON body of `POST /scrape`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScrapeBatchRequest {
    /// Absolute http(s) URLs, 1..=16.
    #[serde(default)]
    pub urls: Vec<String>,
    /// `["markdown"]` when absent on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formats: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_fingerprint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_modified_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_none_match: Option<String>,
}

/// `POST /scrape` answer: one entry per requested URL, in request order.
#[derive(Debug, Clone, Deserialize)]
pub struct ScrapeBatchResponse {
    #[serde(default)]
    pub results: Vec<ScrapeApiResult>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One page of a `/scrape` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct ScrapeApiResult {
    pub url: String,
    /// `ok`, `error` or `not_modified`.
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_kind: Option<String>,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub canonical: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    /// `pdf` when the served body was a document.
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub published: Option<String>,
    #[serde(default)]
    pub modified: Option<String>,
    #[serde(default)]
    pub feeds: Option<Vec<String>>,
    #[serde(default)]
    pub robots: Option<String>,
    #[serde(default)]
    pub alternates: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub prev: Option<String>,
    /// Absent when the page was served without redirects.
    #[serde(default)]
    pub redirects: u16,
    #[serde(default)]
    pub markdown: Option<String>,
    #[serde(default)]
    pub links: Option<Vec<String>>,
    #[serde(default)]
    pub records: Option<Vec<ApiRecord>>,
    #[serde(default)]
    pub raw: Option<String>,
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// Fields a newer server adds.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Query parameters of `GET /crawl`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CrawlQuery {
    /// Seed URL; the crawl never leaves its origin.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_links: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_records: Option<bool>,
    /// Comma-joined regexes a candidate path must match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_paths: Option<Vec<String>>,
    /// Comma-joined regexes barring a candidate path; wins over includes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_sitemap: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_language: Option<String>,
}

impl CrawlQuery {
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![("url".to_string(), self.url.clone())];
        if let Some(limit) = self.limit {
            pairs.push(("limit".to_string(), limit.to_string()));
        }
        if let Some(depth) = self.depth {
            pairs.push(("depth".to_string(), depth.to_string()));
        }
        if let Some(max_chars) = self.max_chars {
            pairs.push(("max_chars".to_string(), max_chars.to_string()));
        }
        if let Some(include_links) = self.include_links {
            pairs.push(("include_links".to_string(), flag(include_links).to_string()));
        }
        if let Some(include_records) = self.include_records {
            pairs.push((
                "include_records".to_string(),
                flag(include_records).to_string(),
            ));
        }
        if let Some(include_paths) = &self.include_paths {
            pairs.push(("include_paths".to_string(), include_paths.join(",")));
        }
        if let Some(exclude_paths) = &self.exclude_paths {
            pairs.push(("exclude_paths".to_string(), exclude_paths.join(",")));
        }
        if let Some(include_sitemap) = self.include_sitemap {
            pairs.push((
                "include_sitemap".to_string(),
                flag(include_sitemap).to_string(),
            ));
        }
        if let Some(accept_language) = &self.accept_language {
            pairs.push(("accept_language".to_string(), accept_language.clone()));
        }
        pairs
    }
}

/// `GET /crawl` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct CrawlApiReport {
    #[serde(default)]
    pub seed: String,
    #[serde(default)]
    pub pages: Vec<CrawledPageApi>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One visited page of a crawl answer.
#[derive(Debug, Clone, Deserialize)]
pub struct CrawledPageApi {
    pub url: String,
    #[serde(default)]
    pub depth: usize,
    /// `ok` or `error`.
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_kind: Option<String>,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub published: Option<String>,
    #[serde(default)]
    pub modified: Option<String>,
    #[serde(default)]
    pub robots: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub prev: Option<String>,
    #[serde(default)]
    pub redirects: u16,
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default)]
    pub markdown: Option<String>,
    #[serde(default)]
    pub links: Option<Vec<String>>,
    /// `null` for a page whose text could not be read.
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub alternates: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub canonical: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub feeds: Option<Vec<String>>,
    #[serde(default)]
    pub records: Option<Vec<ApiRecord>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Query parameters of `GET /map`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MapQuery {
    /// Seed URL whose origin bounds the discovered URLs.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl MapQuery {
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![("url".to_string(), self.url.clone())];
        if let Some(limit) = self.limit {
            pairs.push(("limit".to_string(), limit.to_string()));
        }
        pairs
    }
}

/// `GET /map` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct MapApiReport {
    #[serde(default)]
    pub seed: String,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub used_sitemap: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub urls: Vec<MappedUrlApi>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One discovered URL of a map answer.
#[derive(Debug, Clone, Deserialize)]
pub struct MappedUrlApi {
    pub url: String,
    #[serde(default)]
    pub depth: u8,
    /// `robots_sitemap`, `sitemap_index` or `seed_links`.
    pub source: String,
    #[serde(default)]
    pub lastmod: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Query parameters of `GET /extract`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractQuery {
    /// Absolute http(s) URL of the page.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_language: Option<String>,
}

impl ExtractQuery {
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![("url".to_string(), self.url.clone())];
        if let Some(limit) = self.limit {
            pairs.push(("limit".to_string(), limit.to_string()));
        }
        if let Some(accept_language) = &self.accept_language {
            pairs.push(("accept_language".to_string(), accept_language.clone()));
        }
        pairs
    }
}

/// `GET /extract` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct ExtractApiReport {
    /// The final served URL (after redirects).
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub records: Vec<ApiRecord>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One structured record of `/extract`, `/scrape` or `/crawl`.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiRecord {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    /// `jsonld`, `definition-list`, `table` or `document`.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub path: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// A deep research request. The extended fields switch the call to
/// `POST /research`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResearchQuery {
    /// The question to research (required by the server). `GET` takes it as
    /// the query parameter `q`, the JSON body as `question`.
    #[serde(rename = "question", alias = "q")]
    pub q: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sources: Option<usize>,
    /// Extended fields, sent as a JSON body via `POST /research`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
}

impl ResearchQuery {
    /// Whether any extended field forces the JSON `POST` form.
    fn is_extended(&self) -> bool {
        self.depth.is_some()
            || self.queries.is_some()
            || self.max_requests.is_some()
            || self.timeout_secs.is_some()
            || self.max_tokens.is_some()
            || self.tokenizer.is_some()
    }
}

/// The `POST /research` body: the query fields plus the stream switch.
#[derive(Serialize)]
struct ResearchPostBody<'a> {
    #[serde(flatten)]
    query: &'a ResearchQuery,
    stream: bool,
}

/// A research answer.
#[derive(Debug, Clone, Deserialize)]
pub struct ResearchApiReport {
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default)]
    pub sources: Vec<ResearchSourceApi>,
    /// The cited markdown report, when an LLM is configured.
    #[serde(default)]
    pub report: Option<String>,
    #[serde(default)]
    pub llm_used: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One source gathered during research.
#[derive(Debug, Clone, Deserialize)]
pub struct ResearchSourceApi {
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    /// Which sub-query produced this source.
    #[serde(default)]
    pub query: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}
