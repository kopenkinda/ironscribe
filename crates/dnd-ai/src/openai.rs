use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::provider::{
    CompletionRequest, CompletionResponse, GeneratedImage, HttpFailureKind, ImageGenRequest,
    ImageGenerator, LlmError, LlmProvider, ProviderKind, ToolCall, ToolChoice,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};

const MAX_ERROR_BODY_BYTES: usize = 2048;
const MAX_SUCCESS_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
const MAX_GENERATED_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const IMAGE_REQUEST_TIMEOUT_SECS: u64 = 65;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];

#[derive(Clone)]
pub struct OpenAiConfig {
    pub base_url: String,
    pub api_key: SecretString,
    pub allow_private_urls: bool,
    pub timeout_secs: u64,
    pub proxy_url: Option<String>,
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("allow_private_urls", &self.allow_private_urls)
            .field("timeout_secs", &self.timeout_secs)
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// DNS resolver that rejects any private/loopback/metadata IP at connect time,
/// preventing DNS rebinding TOCTOU between preflight check and TCP connect.
struct FilteringDnsResolver;

impl Resolve for FilteringDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS returned no addresses for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if is_private_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("blocked private/loopback IP {} for host {host}", addr.ip()),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Validate a base URL against SSRF in hosted mode.
pub fn validate_base_url(url: &str, allow_private: bool) -> Result<reqwest::Url, LlmError> {
    let raw_parsed = reqwest::Url::parse(url)
        .map_err(|_| LlmError::InvalidResponse("invalid base_url syntax".into()))?;
    if !raw_parsed.username().is_empty() || raw_parsed.password().is_some() {
        return Err(LlmError::InvalidResponse(
            "base_url must not contain userinfo credentials".into(),
        ));
    }
    if raw_parsed.query().is_some() || raw_parsed.fragment().is_some() {
        return Err(LlmError::InvalidResponse(
            "base_url must not contain query parameters or fragments".into(),
        ));
    }
    let normalized = if url.ends_with('/') {
        url.to_owned()
    } else {
        format!("{url}/")
    };
    let parsed = reqwest::Url::parse(&normalized)
        .map_err(|_| LlmError::InvalidResponse("invalid base_url syntax".into()))?;

    if !allow_private {
        if parsed.scheme() != "https" {
            return Err(LlmError::InvalidResponse(format!(
                "base_url scheme '{}' is not allowed (only https in SaaS mode)",
                parsed.scheme()
            )));
        }
        let Some(host) = parsed.host_str() else {
            return Err(LlmError::InvalidResponse("base_url missing host".into()));
        };
        if is_private_host(host) {
            return Err(LlmError::InvalidResponse(format!(
                "base_url host '{host}' points to a private/loopback range"
            )));
        }
    }

    Ok(parsed)
}

fn is_private_host(host: &str) -> bool {
    let bare = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if bare == "localhost"
        || bare.ends_with(".localhost")
        || bare.ends_with(".internal")
        || std::path::Path::new(&bare)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("local"))
    {
        return true;
    }
    match bare.parse::<IpAddr>() {
        Ok(ip) => is_private_ip(ip),
        Err(_) => false,
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

const fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0
        || o[0] == 127
        || o[0] == 10
        || (o[0] == 100 && o[1] >= 64 && o[1] <= 127)
        || (o[0] == 172 && o[1] >= 16 && o[1] <= 31)
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || (o[0] == 169 && o[1] == 254)
        || o[0] >= 224
}

fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_ipv4(v4);
    }
    let seg = ip.segments();
    // Deprecated IPv4-compatible (::/96): low 32 bits are IPv4.
    if seg[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::from(((u32::from(seg[6])) << 16) | u32::from(seg[7]));
        return is_private_ipv4(v4);
    }
    // NAT64 well-known prefix (64:ff9b::/96) and local-use (64:ff9b:1::/48): low 32 bits embed IPv4.
    if seg[0] == 0x0064 && seg[1] == 0xff9b && (seg[2] == 0 || seg[2] == 1) {
        let v4 = Ipv4Addr::from(((u32::from(seg[6])) << 16) | u32::from(seg[7]));
        return is_private_ipv4(v4);
    }
    // 6to4 (2002::/16): segments 1..=2 embed IPv4.
    if seg[0] == 0x2002 {
        let v4 = Ipv4Addr::from(((u32::from(seg[1])) << 16) | u32::from(seg[2]));
        return is_private_ipv4(v4);
    }
    // Teredo (2001::/32), ULA (fc00::/7), link-local (fe80::/10), site-local (fec0::/10).
    (seg[0] == 0x2001 && seg[1] == 0x0000)
        || (seg[0] & 0xfe00) == 0xfc00
        || (seg[0] & 0xffc0) == 0xfe80
        || (seg[0] & 0xffc0) == 0xfec0
}

pub struct OpenAiCompatibleProvider {
    config: OpenAiConfig,
    base: reqwest::Url,
    client: reqwest::Client,
}

#[derive(Serialize)]
struct ChatCompletionsRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireOutgoingToolCall<'a>>,
}

#[derive(Serialize)]
struct WireOutgoingToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireOutgoingFunction<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_content: Option<&'a serde_json::Value>,
}

#[derive(Serialize)]
struct WireOutgoingFunction<'a> {
    name: &'a str,
    arguments: String,
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireFunction<'a>,
}

#[derive(Serialize)]
struct WireFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
}

#[derive(Deserialize)]
struct ChatCompletionsResponse {
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(default)]
    tool_calls: Vec<WireToolCall>,
}

#[derive(Deserialize)]
struct WireToolCall {
    #[serde(default)]
    id: Option<String>,
    function: WireToolCallFunction,
    #[serde(default)]
    extra_content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct WireToolCallFunction {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct CompletionTokensDetails {
    reasoning_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    #[serde(default)]
    cached_tokens: Option<u32>,
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: OpenAiConfig) -> Result<Self, LlmError> {
        let base = validate_base_url(&config.base_url, config.allow_private_urls)?;
        let total_timeout = config.timeout_secs.max(1);
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15.min(total_timeout)))
            .timeout(Duration::from_secs(total_timeout))
            .redirect(reqwest::redirect::Policy::none());
        if !config.allow_private_urls {
            builder = builder.dns_resolver(Arc::new(FilteringDnsResolver));
        }
        if let Some(proxy) = config
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut p = reqwest::Proxy::all(proxy)
                .map_err(|_| LlmError::InvalidResponse("invalid proxy_url configuration".into()))?;
            if config.allow_private_urls {
                p = p.no_proxy(reqwest::NoProxy::from_env());
            }
            builder = builder.proxy(p);
        } else {
            // Explicitly disable ambient environment proxies unless `proxy_url` was configured.
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(LlmError::from_reqwest)?;
        Ok(Self {
            config,
            base,
            client,
        })
    }

    fn endpoint(&self) -> Result<reqwest::Url, LlmError> {
        self.base
            .join("chat/completions")
            .map_err(|e| LlmError::InvalidResponse(format!("bad endpoint url: {e}")))
    }

    fn image_endpoint(&self) -> Result<reqwest::Url, LlmError> {
        self.base
            .join("images/generations")
            .map_err(|e| LlmError::InvalidResponse(format!("bad image endpoint url: {e}")))
    }

    #[allow(clippy::too_many_lines)]
    async fn send_with_retry(
        &self,
        body: &serde_json::Value,
    ) -> Result<ChatCompletionsResponse, LlmError> {
        const MAX_RETRIES: u32 = 3;
        const MAX_TIMEOUT_RETRIES: u32 = 1;
        let mut attempt = 0u32;
        let mut timeout_retries = 0u32;
        loop {
            let resp = match self
                .client
                .post(self.endpoint()?)
                .bearer_auth(self.config.api_key.expose_secret())
                .json(body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if err.is_timeout() {
                        timeout_retries += 1;
                        if timeout_retries > MAX_TIMEOUT_RETRIES {
                            return Err(LlmError::from_reqwest(err));
                        }
                        tokio::time::sleep(backoff_with_jitter(timeout_retries, None)).await;
                        continue;
                    }
                    let retryable = err.is_connect();
                    attempt += 1;
                    if !retryable || attempt > MAX_RETRIES {
                        return Err(LlmError::from_reqwest(err));
                    }
                    tokio::time::sleep(backoff_with_jitter(attempt, None)).await;
                    continue;
                }
            };

            let status = resp.status();
            let retry_after = parse_retry_after_header(resp.headers());
            if status == reqwest::StatusCode::PAYMENT_REQUIRED {
                let raw_text = read_error_body(resp).await;
                let text = truncate_error_body(&raw_text);
                return Err(LlmError::BillingExhausted(format!("{status}: {text}")));
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let raw_text = read_error_body(resp).await;
                let text = truncate_error_body(&raw_text);
                if is_billing_or_quota_error(status, &raw_text) {
                    return Err(LlmError::BillingExhausted(format!("{status}: {text}")));
                }
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return Err(LlmError::InvalidResponse(format!(
                        "provider returned {status} after {attempt} attempts: {text}"
                    )));
                }
                let hint = retry_after.or_else(|| parse_retry_delay_from_body(&raw_text));
                tokio::time::sleep(backoff_with_jitter(attempt, hint)).await;
                continue;
            }
            if status.is_server_error() {
                attempt += 1;
                if attempt > MAX_RETRIES {
                    let raw_text = read_error_body(resp).await;
                    let text = truncate_error_body(&raw_text);
                    return Err(LlmError::InvalidResponse(format!(
                        "provider returned {status} after {attempt} attempts: {text}"
                    )));
                }
                tokio::time::sleep(backoff_with_jitter(attempt, retry_after)).await;
                continue;
            }

            if !status.is_success() {
                let raw_text = read_error_body(resp).await;
                let text = truncate_error_body(&raw_text);
                if is_billing_or_quota_error(status, &raw_text) {
                    return Err(LlmError::BillingExhausted(format!("{status}: {text}")));
                }
                return Err(LlmError::InvalidResponse(format!(
                    "provider returned {status}: {text}"
                )));
            }

            // Deliberate trade-off: allow at most 1 retry on mid-body timeout/transport drop (shared
            // `timeout_retries` budget) so transient proxy resets recover without looping billed calls.
            let bytes = match read_capped_bytes(resp, MAX_SUCCESS_BODY_BYTES).await {
                Ok(b) => b,
                Err(ReadBodyError::TooLarge) => {
                    return Err(LlmError::response_too_large(MAX_SUCCESS_BODY_BYTES));
                }
                Err(ReadBodyError::Timeout(msg)) => {
                    timeout_retries += 1;
                    if timeout_retries > MAX_TIMEOUT_RETRIES {
                        return Err(LlmError::Http {
                            kind: HttpFailureKind::Timeout,
                            kind_label: "timeout",
                            message: msg,
                        });
                    }
                    tokio::time::sleep(backoff_with_jitter(timeout_retries, None)).await;
                    continue;
                }
                Err(ReadBodyError::Transport(msg)) => {
                    timeout_retries += 1;
                    if timeout_retries > MAX_TIMEOUT_RETRIES {
                        return Err(LlmError::Http {
                            kind: HttpFailureKind::Transport,
                            kind_label: "transport",
                            message: msg,
                        });
                    }
                    tokio::time::sleep(backoff_with_jitter(timeout_retries, None)).await;
                    continue;
                }
            };
            return serde_json::from_slice::<ChatCompletionsResponse>(&bytes).map_err(|e| {
                LlmError::InvalidResponse(format!("malformed JSON in response: {e}"))
            });
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadBodyError {
    TooLarge,
    Timeout(String),
    Transport(String),
}

async fn read_capped_bytes(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ReadBodyError> {
    if let Some(len) = resp.content_length()
        && len > limit as u64
    {
        return Err(ReadBodyError::TooLarge);
    }
    let init_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map_or(8192, |l| l.min(limit));
    let mut buf = Vec::with_capacity(init_cap);
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > limit {
                    return Err(ReadBodyError::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                let is_timeout = err.is_timeout();
                let msg = err.without_url().to_string();
                return Err(if is_timeout {
                    ReadBodyError::Timeout(msg)
                } else {
                    ReadBodyError::Transport(msg)
                });
            }
        }
    }
    Ok(buf)
}

async fn read_error_body(mut resp: reqwest::Response) -> String {
    let cap = MAX_ERROR_BODY_BYTES * 4;
    let init_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map_or(512, |l| l.min(cap));
    let mut buf = Vec::with_capacity(init_cap);
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remain = cap.saturating_sub(buf.len());
                if remain == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..chunk.len().min(remain)]);
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(
                    error = %err.without_url(),
                    "error response body truncated mid-stream"
                );
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Mask likely API keys, Bearer/Basic credentials, and Telegram bot tokens before writing
/// provider or error text to logs or admin alerts. Single `O(n)` UTF-8-safe pass.
#[must_use]
pub fn redact_secrets_in_text(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut prev_word = false;

    while i < bytes.len() {
        let rem = &input[i..];

        // Word-start-anchored API key prefixes (`sk-`, `AIza`, `gsk_`, `xai-`).
        if !prev_word
            && (rem.starts_with("sk-")
                || rem.starts_with("AIza")
                || rem.starts_with("gsk_")
                || rem.starts_with("xai-"))
        {
            let mut end = i;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_'))
            {
                end += 1;
            }
            if end - i >= 10 {
                out.push_str("[REDACTED]");
                i = end;
                prev_word = true;
                continue;
            }
        }

        // `Bearer <token>` / `Basic <token>` (safe byte-slice prefix check for UTF-8).
        if !prev_word
            && let Some(scheme_len) = [b"bearer ".as_slice(), b"basic ".as_slice()]
                .into_iter()
                .find(|p| {
                    bytes
                        .get(i..i + p.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(p))
                })
                .map(<[u8]>::len)
        {
            out.push_str(&input[i..i + scheme_len]);
            let mut end = i + scheme_len;
            while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                out.push(bytes[end] as char);
                end += 1;
            }
            let tok_start = end;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'"' | b'\'' | b',' | b';' | b')' | b'}')
            {
                end += 1;
            }
            if end > tok_start {
                out.push_str("[REDACTED]");
                i = end;
                prev_word = true;
                continue;
            }
        }

        // Telegram bot token pattern: `<6+ digits>:<30+ URL-safe token chars>`,
        // including inside `/bot<token>/method` URLs where `bot` precedes the digits.
        let after_bot_prefix = i >= 3
            && bytes[i - 3..i].eq_ignore_ascii_case(b"bot")
            && (i == 3 || !bytes[i - 4].is_ascii_alphanumeric());
        if (!prev_word || after_bot_prefix) && bytes[i].is_ascii_digit() {
            let mut d = i;
            while d < bytes.len() && bytes[d].is_ascii_digit() {
                d += 1;
            }
            if d - i >= 6 && bytes.get(d) == Some(&b':') {
                let mut t = d + 1;
                while t < bytes.len()
                    && (bytes[t].is_ascii_alphanumeric() || matches!(bytes[t], b'-' | b'_'))
                {
                    t += 1;
                }
                if t - (d + 1) >= 30 {
                    out.push_str("[REDACTED_BOT_TOKEN]");
                    i = t;
                    prev_word = true;
                    continue;
                }
            }
        }

        // Advance by one full UTF-8 scalar value.
        let ch = rem.chars().next().expect("i < bytes.len()");
        out.push(ch);
        prev_word = ch.is_alphanumeric() || ch == '_';
        i += ch.len_utf8();
    }
    out
}

fn truncate_error_body(raw: &str) -> String {
    let redacted = redact_secrets_in_text(raw);
    if redacted.len() <= MAX_ERROR_BODY_BYTES {
        return redacted;
    }
    let mut end = MAX_ERROR_BODY_BYTES;
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}... [truncated {} bytes]",
        &redacted[..end],
        redacted.len() - end
    )
}

fn parse_retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let val = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs: f64 = val.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(secs.min(30.0)))
}

fn parse_retry_delay_from_body(body: &str) -> Option<Duration> {
    // Matches Gemini JSON `"retryDelay": "12s"` or `"retryDelay": "4.5s"`.
    let key = "\"retryDelay\"";
    let start = body.find(key)? + key.len();
    let rest = body[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let end = rest.find('"')?;
    let val = rest[..end].trim().trim_end_matches('s');
    let secs: f64 = val.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(secs.min(30.0)))
}

fn backoff_with_jitter(attempt: u32, hint: Option<Duration>) -> Duration {
    let jitter_ms = rand::RngExt::random_range(&mut rand::rng(), 0_u64..250_u64);
    if let Some(d) = hint {
        return d.saturating_add(Duration::from_millis(jitter_ms));
    }
    let base_ms = 500_u64
        .saturating_mul(1_u64 << attempt.saturating_sub(1).min(5))
        .min(15_000);
    Duration::from_millis(base_ms + jitter_ms)
}

fn uses_max_completion_tokens(model: &str) -> bool {
    let bare = model.trim().rsplit('/').next().unwrap_or(model.trim());
    let m = bare.to_ascii_lowercase();
    m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") || m.starts_with("gpt-5")
}

fn encode_tool_choice(choice: Option<&ToolChoice>, has_tools: bool) -> Option<serde_json::Value> {
    if !has_tools {
        return None;
    }
    match choice? {
        ToolChoice::Auto => Some(serde_json::Value::String("auto".to_owned())),
        ToolChoice::Required => Some(serde_json::Value::String("required".to_owned())),
        ToolChoice::Function(name) => Some(serde_json::json!({
            "type": "function",
            "function": { "name": name }
        })),
    }
}

fn normalize_reasoning_effort(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
}

fn model_supports_reasoning_effort(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    !(lower.contains("image")
        || lower.contains("embedding")
        || lower.contains("whisper")
        || lower.contains("tts")
        || lower.contains("gpt-4o")
        || lower.contains("gpt-4-turbo")
        || lower.contains("gpt-3.5")
        || lower.contains("gemini-1.5")
        || lower.contains("gemini-2.0-flash-lite"))
}

fn effective_max_tokens(requested: u32, reasoning_effort: Option<&str>) -> u32 {
    match reasoning_effort.map(str::to_ascii_lowercase).as_deref() {
        Some("high" | "xhigh") => requested.max(16_384),
        Some("medium") => requested.max(12_288),
        Some("low") => requested.max(4_096),
        _ => requested,
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatibleProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        let messages: Vec<WireMessage<'_>> = request
            .messages
            .iter()
            .map(|m| WireMessage {
                role: &m.role,
                content: &m.content,
                tool_call_id: m.tool_call_id.as_deref(),
                tool_calls: m
                    .tool_calls
                    .iter()
                    .map(|tc| WireOutgoingToolCall {
                        id: &tc.id,
                        kind: "function",
                        function: WireOutgoingFunction {
                            name: &tc.name,
                            arguments: tc.arguments.to_string(),
                        },
                        extra_content: tc.extra_content.as_ref(),
                    })
                    .collect(),
            })
            .collect();

        let tools: Vec<WireTool<'_>> = request
            .tools
            .iter()
            .map(|t| WireTool {
                kind: "function",
                function: WireFunction {
                    name: &t.name,
                    description: &t.description,
                    parameters: &t.parameters,
                },
            })
            .collect();

        let tool_choice = encode_tool_choice(request.tool_choice.as_ref(), !tools.is_empty());
        let reasoning_effort = if model_supports_reasoning_effort(&request.model) {
            normalize_reasoning_effort(request.reasoning_effort.as_deref())
        } else {
            None
        };
        // Scale thinking-token headroom only on long generation stages; keep router/question budgets tight.
        let scaled_max_tokens = match request.stage {
            crate::provider::LlmStage::DmResolve
            | crate::provider::LlmStage::ScenarioPitch
            | crate::provider::LlmStage::ScenarioGraph => {
                effective_max_tokens(request.max_tokens, reasoning_effort)
            }
            _ => request.max_tokens,
        };
        let (max_tokens, max_completion_tokens) = if uses_max_completion_tokens(&request.model) {
            (None, Some(scaled_max_tokens))
        } else {
            (Some(scaled_max_tokens), None)
        };

        let body = serde_json::to_value(ChatCompletionsRequest {
            model: &request.model,
            messages,
            tools,
            tool_choice,
            max_tokens,
            max_completion_tokens,
            reasoning_effort,
        })
        .map_err(|e| LlmError::InvalidResponse(format!("failed to encode request: {e}")))?;

        let parsed = self.send_with_retry(&body).await?;
        parse_chat_completion(parsed)
    }
}

fn is_billing_or_quota_error(status: reqwest::StatusCode, body: &str) -> bool {
    if status == reqwest::StatusCode::PAYMENT_REQUIRED {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    if status == reqwest::StatusCode::FORBIDDEN {
        return lower.contains("billing")
            || lower.contains("payment")
            || lower.contains("credit")
            || lower.contains("account disabled")
            || lower.contains("insufficient_quota");
    }
    if status != reqwest::StatusCode::TOO_MANY_REQUESTS {
        return false;
    }
    // Check hard billing and daily-quota markers BEFORE transient retryDelay/RPM markers,
    // because Google Gemini attaches `RetryInfo.retryDelay` / "Please retry in Ns" to
    // both `PerDay` and `PerMinute` 429s.
    let is_hard_billing_or_daily = lower.contains("insufficient_quota")
        || lower.contains("insufficient balance")
        || lower.contains("credit balance")
        || lower.contains("billing account")
        || lower.contains("billing disabled")
        || lower.contains("payment required")
        || lower.contains("perday")
        || lower.contains("per_day")
        || lower.contains("requestsperday")
        || lower.contains("daily limit");
    if is_hard_billing_or_daily {
        return true;
    }
    // Transient per-minute RPM/TPM rate limits must be retried rather than flagged as exhausted billing.
    let is_transient_rate_limit = lower.contains("per minute")
        || lower.contains("perminute")
        || lower.contains("per_minute")
        || lower.contains("requestsperminute")
        || lower.contains("tokensperminute")
        || lower.contains("rate limit")
        || lower.contains("retrydelay")
        || lower.contains("retry in ");
    if is_transient_rate_limit {
        return false;
    }
    lower.contains("exceeded your current quota")
}

fn strip_nul_value(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            if s.contains('\0') {
                *s = s.replace('\0', "");
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                strip_nul_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                strip_nul_value(v);
            }
        }
        _ => {}
    }
}

fn extract_message_text(content: Option<serde_json::Value>) -> Option<String> {
    match content? {
        serde_json::Value::String(s) => Some(s.replace('\0', "")),
        serde_json::Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(s) = part.as_str() {
                    out.push_str(&s.replace('\0', ""));
                } else if let Some(s) = part.get("text").and_then(serde_json::Value::as_str) {
                    out.push_str(&s.replace('\0', ""));
                }
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn parse_chat_completion(parsed: ChatCompletionsResponse) -> Result<CompletionResponse, LlmError> {
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| LlmError::InvalidResponse("response has no choices".into()))?;

    let finish_reason = choice.finish_reason;
    let is_truncated = finish_reason
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case("length") || r.eq_ignore_ascii_case("max_tokens"));

    let mut seen_ids = std::collections::HashSet::new();
    let mut tool_calls = Vec::with_capacity(choice.message.tool_calls.len());
    for (idx, tc) in choice.message.tool_calls.into_iter().enumerate() {
        let mut arguments: serde_json::Value = match tc.function.arguments {
            serde_json::Value::Null => {
                if is_truncated {
                    return Err(LlmError::Truncated(format!(
                        "truncated empty arguments for tool '{}'",
                        tc.function.name
                    )));
                }
                serde_json::Value::Object(serde_json::Map::new())
            }
            serde_json::Value::Object(map) => serde_json::Value::Object(map),
            serde_json::Value::String(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    if is_truncated {
                        return Err(LlmError::Truncated(format!(
                            "truncated empty arguments for tool '{}'",
                            tc.function.name
                        )));
                    }
                    serde_json::Value::Object(serde_json::Map::new())
                } else {
                    let parsed_args: serde_json::Value =
                        serde_json::from_str(trimmed).map_err(|e| {
                            let msg = format!(
                                "malformed JSON arguments for tool '{}': {e}",
                                tc.function.name
                            );
                            if is_truncated {
                                LlmError::Truncated(msg)
                            } else {
                                LlmError::InvalidResponse(msg)
                            }
                        })?;
                    if !parsed_args.is_object() {
                        return Err(LlmError::InvalidResponse(format!(
                            "non-object JSON arguments for tool '{}'",
                            tc.function.name
                        )));
                    }
                    parsed_args
                }
            }
            _ => {
                return Err(LlmError::InvalidResponse(format!(
                    "unsupported argument type for tool '{}'",
                    tc.function.name
                )));
            }
        };
        strip_nul_value(&mut arguments);
        let base_id = tc
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("call_{idx}"), ToOwned::to_owned);
        let id = if seen_ids.insert(base_id.clone()) {
            base_id
        } else {
            let dedup = format!("{base_id}_{idx}");
            seen_ids.insert(dedup.clone());
            dedup
        };
        tool_calls.push(ToolCall {
            id,
            name: tc.function.name,
            arguments,
            extra_content: tc.extra_content,
        });
    }

    let content_text = extract_message_text(choice.message.content);
    if is_truncated
        && tool_calls.is_empty()
        && content_text.as_deref().is_none_or(|t| t.trim().is_empty())
    {
        return Err(LlmError::Truncated(
            "completion hit max_tokens with empty content and no tool calls".into(),
        ));
    }

    let usage = parsed.usage;
    let cached_tokens = usage
        .as_ref()
        .and_then(|u| {
            u.prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .or(u.cache_read_input_tokens)
                .or(u.cached_tokens)
        })
        .unwrap_or(0);
    Ok(CompletionResponse {
        text: content_text,
        tool_calls,
        finish_reason,
        input_tokens: usage.as_ref().and_then(|u| u.prompt_tokens).unwrap_or(0),
        output_tokens: usage
            .as_ref()
            .and_then(|u| u.completion_tokens)
            .unwrap_or(0),
        cached_tokens,
        reasoning_tokens: usage
            .as_ref()
            .and_then(|u| u.completion_tokens_details.as_ref())
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0),
    })
}

#[derive(Deserialize)]
struct ImageGenerationResponse {
    data: Vec<ImageGenerationItem>,
}

#[derive(Deserialize)]
struct ImageGenerationItem {
    b64_json: String,
}

fn classify_generated_image(bytes: &[u8]) -> Result<(&'static str, &'static str), LlmError> {
    if bytes.is_empty() || bytes.len() > MAX_GENERATED_IMAGE_BYTES {
        return Err(LlmError::InvalidResponse(format!(
            "generated image size {} outside 1..={MAX_GENERATED_IMAGE_BYTES}",
            bytes.len()
        )));
    }
    if bytes.starts_with(&PNG_MAGIC) {
        Ok(("image/png", "scene-cover.png"))
    } else if bytes.starts_with(&JPEG_MAGIC) {
        Ok(("image/jpeg", "scene-cover.jpg"))
    } else {
        Err(LlmError::InvalidResponse(
            "unsupported generated image format".into(),
        ))
    }
}

fn summarize_image_error_body(raw_text: &str) -> String {
    const MAX_DIAG_CHARS: usize = 160;
    fn collapse_and_cap(s: &str, cap: usize) -> String {
        let redacted = redact_secrets_in_text(s);
        let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
        collapsed.chars().take(cap).collect()
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_text)
        && let Some(err_obj) = val.get("error").and_then(serde_json::Value::as_object)
    {
        let mut parts = Vec::new();
        for key in ["code", "status", "type", "param"] {
            if let Some(v) = err_obj.get(key) {
                let text = match v {
                    serde_json::Value::String(s) => Some(s.clone()),
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    _ => None,
                };
                if let Some(t) = text
                    && !t.trim().is_empty()
                {
                    parts.push(format!("{key}={}", t.trim()));
                }
            }
        }
        if !parts.is_empty() {
            return collapse_and_cap(&parts.join(", "), MAX_DIAG_CHARS);
        }
        if let Some(msg) = err_obj.get("message").and_then(serde_json::Value::as_str) {
            return collapse_and_cap(msg, MAX_DIAG_CHARS);
        }
    }
    collapse_and_cap(raw_text, MAX_DIAG_CHARS)
}

#[async_trait]
impl ImageGenerator for OpenAiCompatibleProvider {
    async fn generate_image(&self, request: ImageGenRequest) -> Result<GeneratedImage, LlmError> {
        let url = self.image_endpoint()?;
        let mut include_size = true;
        let resp = loop {
            let mut body = serde_json::json!({
                "model": request.model,
                "prompt": request.prompt,
                "response_format": "b64_json",
                "n": 1,
            });
            if include_size {
                body["size"] = serde_json::Value::String("1536x1024".to_owned());
            }
            let resp = self
                .client
                .post(url.clone())
                .timeout(Duration::from_secs(IMAGE_REQUEST_TIMEOUT_SECS))
                .bearer_auth(self.config.api_key.expose_secret())
                .json(&body)
                .send()
                .await
                .map_err(LlmError::from_reqwest)?;
            let status = resp.status();
            if status.is_success() {
                break resp;
            }
            let raw_text = read_error_body(resp).await;
            if status == reqwest::StatusCode::BAD_REQUEST
                && include_size
                && raw_text.to_ascii_lowercase().contains("size")
            {
                include_size = false;
                continue;
            }
            let message = summarize_image_error_body(&raw_text);
            if is_billing_or_quota_error(status, &raw_text) {
                return Err(LlmError::BillingExhausted(format!("{status}: {message}")));
            }
            return Err(LlmError::ImageRejected {
                status: status.as_u16(),
                message,
            });
        };

        let raw_bytes = match read_capped_bytes(resp, MAX_IMAGE_RESPONSE_BYTES).await {
            Ok(b) => b,
            Err(ReadBodyError::TooLarge) => {
                return Err(LlmError::response_too_large(MAX_IMAGE_RESPONSE_BYTES));
            }
            Err(ReadBodyError::Timeout(msg)) => {
                return Err(LlmError::Http {
                    kind: HttpFailureKind::Timeout,
                    kind_label: "timeout",
                    message: msg,
                });
            }
            Err(ReadBodyError::Transport(msg)) => {
                return Err(LlmError::Http {
                    kind: HttpFailureKind::Transport,
                    kind_label: "transport",
                    message: msg,
                });
            }
        };
        let parsed: ImageGenerationResponse = serde_json::from_slice(&raw_bytes).map_err(|e| {
            LlmError::InvalidResponse(format!(
                "malformed image generation JSON: {:?} at line {} col {}",
                e.classify(),
                e.line(),
                e.column()
            ))
        })?;
        let first =
            parsed.data.into_iter().next().ok_or_else(|| {
                LlmError::InvalidResponse("image generation returned no data".into())
            })?;
        let decoded = STANDARD
            .decode(first.b64_json.trim())
            .map_err(|e| LlmError::InvalidResponse(format!("invalid image base64: {e}")))?;
        let (mime_type, file_name) = classify_generated_image(&decoded)?;
        Ok(GeneratedImage {
            bytes: decoded,
            mime_type,
            file_name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_http_and_private_ranges_in_saas_mode() {
        for url in [
            "http://api.example.com/v1",
            "https://127.0.0.1:8080/v1",
            "https://10.0.0.5/v1",
            "https://172.16.0.1/v1",
            "https://192.168.1.1/v1",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]:8080/v1",
            "https://[::ffff:127.0.0.1]/v1",
            "https://[fc00::1]/v1",
            "https://[fe80::1]/v1",
            "https://localhost/v1",
        ] {
            assert!(
                validate_base_url(url, false).is_err(),
                "{url} should be blocked"
            );
        }
    }

    #[test]
    fn allows_public_https_and_joins_endpoint_correctly() {
        let base = validate_base_url("https://openrouter.ai/api/v1", false).unwrap();
        assert_eq!(
            base.join("chat/completions").unwrap().as_str(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert!(validate_base_url("http://localhost:11434/v1", true).is_ok());
    }

    #[test]
    fn parses_response_with_tool_calls() {
        let json = serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_abc123",
                        "type": "function",
                        "function": {
                            "name": "propose_stakes",
                            "arguments": "{\"dc\": 15, \"formula\": \"1d20+5\"}"
                        },
                        "extra_content": {
                            "google": { "thought_signature": "sig_test_123" }
                        }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 35 }
        });

        let resp = parse_chat_completion(serde_json::from_value(json).unwrap()).unwrap();
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "propose_stakes");
        assert_eq!(resp.tool_calls[0].arguments["dc"], 15);
        assert_eq!(
            resp.tool_calls[0]
                .extra_content
                .as_ref()
                .and_then(|v| v["google"]["thought_signature"].as_str()),
            Some("sig_test_123")
        );
        assert_eq!(resp.input_tokens, 120);
        assert_eq!(resp.output_tokens, 35);
    }

    #[test]
    fn detects_billing_and_quota_errors() {
        assert!(is_billing_or_quota_error(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            ""
        ));
        assert!(is_billing_or_quota_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"You exceeded your current quota"}}"#
        ));
        assert!(is_billing_or_quota_error(
            reqwest::StatusCode::FORBIDDEN,
            "Billing account disabled"
        ));
        assert!(!is_billing_or_quota_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "Rate limit per minute exceeded, retry in 5s"
        ));
        // Gemini RPM/TPM 429 RESOURCE_EXHAUSTED must NOT be misclassified as BillingExhausted!
        assert!(!is_billing_or_quota_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded for metric GenerateContentRequestsPerMinute","details":[{"retryDelay":"12s"}]}}"#
        ));
        // Gemini PerDay 429 WITH retryDelay MUST be classified as BillingExhausted (not transient!).
        assert!(is_billing_or_quota_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your current quota. Please retry in 15s.","details":[{"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},{"retryDelay":"15s"}]}}"#
        ));
        assert!(!is_billing_or_quota_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "billing service unavailable"
        ));
        assert_eq!(
            parse_retry_delay_from_body(r#"{"retryDelay": "7.5s"}"#),
            Some(Duration::from_secs_f64(7.5))
        );
    }

    #[test]
    fn rejects_truncated_or_malformed_tool_call_json_and_blocks_cgnat_ssrf() {
        assert!(validate_base_url("https://localhost./v1", false).is_err());
        assert!(validate_base_url("https://100.64.0.1/v1", false).is_err());
        // NAT64 & 6to4 embedded private IPv4 and query/fragment URLs must be rejected.
        assert!(validate_base_url("https://[64:ff9b::10.0.0.1]/v1", false).is_err());
        assert!(validate_base_url("https://[2002:7f00:0001::1]/v1", false).is_err());
        assert!(validate_base_url("https://api.example.com/v1?foo=bar", false).is_err());
        assert!(uses_max_completion_tokens("openai/o3-mini"));
        assert!(uses_max_completion_tokens("openai/gpt-5"));

        let truncated = serde_json::json!({
            "choices": [{
                "finish_reason": "length",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "propose_stakes",
                            "arguments": "{\"dc\": 15, \"failure_cost\": \"unclosed"
                        }
                    }]
                }
            }]
        });
        assert!(matches!(
            parse_chat_completion(serde_json::from_value(truncated).unwrap()),
            Err(LlmError::Truncated(_))
        ));

        let truncated_empty = serde_json::json!({
            "choices": [{
                "finish_reason": "MAX_TOKENS",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_2",
                        "type": "function",
                        "function": {
                            "name": "propose_stakes",
                            "arguments": ""
                        }
                    }]
                }
            }]
        });
        assert!(matches!(
            parse_chat_completion(serde_json::from_value(truncated_empty).unwrap()),
            Err(LlmError::Truncated(_))
        ));
    }

    #[test]
    fn rejects_userinfo_url_redacts_secrets_and_scales_thinking_tokens() {
        let err = validate_base_url("https://user:secret@api.openai.com/v1", false).unwrap_err();
        assert!(!err.to_string().contains("secret"));

        let masked = redact_secrets_in_text(
            "Ошибка ответа: task-manager-12345, sk-proj-1234567890abcdef, AIzaSy1234567890abcdef, \
             gsk_1234567890abcdef, xai-1234567890abcdef, Bearer tok_secret_12345, \
             https://api.telegram.org/bot123456789:ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef123/getMe",
        );
        assert!(masked.contains("Ошибка ответа:"));
        assert!(masked.contains("task-manager-12345"));
        assert!(!masked.contains("sk-proj-1234567890abcdef"));
        assert!(!masked.contains("AIzaSy1234567890abcdef"));
        assert!(!masked.contains("gsk_1234567890abcdef"));
        assert!(!masked.contains("xai-1234567890abcdef"));
        assert!(!masked.contains("tok_secret_12345"));
        assert!(!masked.contains("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef123"));
        assert!(masked.contains("[REDACTED]"));
        assert!(masked.contains("[REDACTED_BOT_TOKEN]"));

        assert_eq!(normalize_reasoning_effort(Some("none")), None);
        assert_eq!(normalize_reasoning_effort(Some(" None ")), None);
        assert_eq!(normalize_reasoning_effort(Some("  ")), None);
        assert_eq!(normalize_reasoning_effort(Some("high")), Some("high"));
        assert!(!model_supports_reasoning_effort("gemini-2.5-flash-image"));
        assert!(!model_supports_reasoning_effort("gpt-4o-mini"));
        assert!(model_supports_reasoning_effort("gemini-2.5-flash"));
        assert!(model_supports_reasoning_effort("gemini-4-hydrogen"));
        assert!(model_supports_reasoning_effort("gpt-6.2-sol"));

        assert_eq!(effective_max_tokens(2048, None), 2048);
        assert_eq!(effective_max_tokens(2048, Some("low")), 4096);
        assert_eq!(effective_max_tokens(4096, Some("medium")), 12_288);
        assert_eq!(effective_max_tokens(4096, Some("high")), 16_384);
        assert_eq!(effective_max_tokens(24_000, Some("high")), 24_000);
    }

    async fn spawn_loopback_server<F, Fut>(handler: F) -> (SocketAddr, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                return;
            };
            let mut req_buf = [0u8; 1024];
            let mut total = 0usize;
            while total < req_buf.len() {
                match stream.read(&mut req_buf[total..]).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        if req_buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            handler(stream).await;
        });
        (addr, server)
    }

    #[tokio::test]
    async fn loopback_http_body_reader_classifies_limits_timeouts_and_strips_urls() {
        use tokio::io::AsyncWriteExt;

        // 1. Reads body within limit.
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello")
                .await;
            let _ = stream.shutdown().await;
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(read_capped_bytes(resp, 1024).await.unwrap(), b"hello");
        server.await.unwrap();

        // 2. Rejects Content-Length over limit early.
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 64\r\n\r\n")
                .await;
            let _ = stream.write_all(&[b'x'; 64]).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(
            read_capped_bytes(resp, 32).await.unwrap_err(),
            ReadBodyError::TooLarge
        );
        server.await.unwrap();

        // 3. Rejects streamed chunked body over limit.
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n40\r\n")
                .await;
            let _ = stream.write_all(&[b'x'; 64]).await;
            let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
            let _ = stream.shutdown().await;
        })
        .await;
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(
            read_capped_bytes(resp, 32).await.unwrap_err(),
            ReadBodyError::TooLarge
        );
        server.await.unwrap();

        // 4. Classifies mid-body timeout separately and strips URL.
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n0123456789")
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = stream.write_all(&[b'y'; 90]).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let resp = client
            .get(format!("http://{addr}/secret-path"))
            .timeout(Duration::from_millis(400))
            .send()
            .await
            .unwrap();
        match read_capped_bytes(resp, 1024).await.unwrap_err() {
            ReadBodyError::Timeout(msg) => {
                assert!(!msg.contains("127.0.0.1"), "URL leaked: {msg}");
                assert!(!msg.contains("secret-path"), "path leaked: {msg}");
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
        server.abort();

        // 5. Classifies truncated body as Transport and strips URL.
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n01234")
                .await;
            let _ = stream.shutdown().await;
        })
        .await;
        let resp = client
            .get(format!("http://{addr}/secret-path"))
            .send()
            .await
            .unwrap();
        match read_capped_bytes(resp, 1024).await.unwrap_err() {
            ReadBodyError::Transport(msg) => {
                assert!(!msg.contains("127.0.0.1"), "URL leaked: {msg}");
                assert!(!msg.contains("secret-path"), "path leaked: {msg}");
            }
            other => panic!("expected Transport, got {other:?}"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn image_generator_handles_png_size_retry_and_rejects_bad_magic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let tiny_png = STANDARD.encode([
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R',
        ]);
        let png_body = format!(r#"{{"data":[{{"b64_json":"{tiny_png}"}}]}}"#);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let png_body = png_body.clone();
            async move {
                for _ in 0..2 {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&req[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && req.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let n = hits_srv.fetch_add(1, Ordering::SeqCst);
                    let resp = if n == 0 {
                        let msg = r#"{"error":{"message":"unsupported size parameter"}}"#;
                        format!(
                            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{msg}",
                            msg.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{png_body}",
                            png_body.len()
                        )
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            }
        });
        let provider = OpenAiCompatibleProvider::new(OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "test-key".into(),
            allow_private_urls: true,
            timeout_secs: 5,
            proxy_url: None,
        })
        .unwrap();
        let img = provider
            .generate_image(ImageGenRequest {
                model: "fixture-image".into(),
                prompt: "Harbor tavern".into(),
                chat_id: None,
            })
            .await
            .unwrap();
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(img.file_name, "scene-cover.png");
        assert!(img.bytes.starts_with(&PNG_MAGIC));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.await.unwrap();

        let bad_b64 = STANDARD.encode(b"<html>not an image</html>");
        let bad_body = format!(r#"{{"data":[{{"b64_json":"{bad_b64}"}}]}}"#);
        let (addr, server) = spawn_loopback_server(move |mut stream| {
            let bad_body = bad_body.clone();
            async move {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{bad_body}",
                    bad_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        })
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "test-key".into(),
            allow_private_urls: true,
            timeout_secs: 5,
            proxy_url: None,
        })
        .unwrap();
        let err = provider
            .generate_image(ImageGenRequest {
                model: "fixture-image".into(),
                prompt: "Harbor tavern".into(),
                chat_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::InvalidResponse(_)), "{err:?}");
        server.await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn image_generator_classifies_http_errors_and_redacts_malformed_json() {
        use tokio::io::AsyncWriteExt as _;

        // 1. Non-size HTTP 400 -> ImageRejected (unbilled) with compact structured fields only.
        let body_400 = r#"{"error":{"code":"invalid_request","param":"prompt","message":"echoed SECRET_PROMPT_SENTINEL_XYZ"}}"#;
        let (addr, server) = spawn_loopback_server(move |mut stream| async move {
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body_400}",
                body_400.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "test-key".into(),
            allow_private_urls: true,
            timeout_secs: 5,
            proxy_url: None,
        })
        .unwrap();
        let err = provider
            .generate_image(ImageGenRequest {
                model: "fixture-image".into(),
                prompt: "Harbor".into(),
                chat_id: None,
            })
            .await
            .unwrap_err();
        assert!(err.is_definitely_unbilled(), "{err:?}");
        match err {
            LlmError::ImageRejected { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains("code=invalid_request"), "{message}");
                assert!(message.contains("param=prompt"), "{message}");
                assert!(!message.contains("SECRET_PROMPT_SENTINEL_XYZ"), "{message}");
            }
            other => panic!("expected ImageRejected, got {other:?}"),
        }
        server.await.unwrap();

        // 2. HTTP 502 -> ImageRejected (NOT definitely unbilled).
        let body_502 = "upstream gateway failure";
        let (addr, server) = spawn_loopback_server(move |mut stream| async move {
            let resp = format!(
                "HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body_502}",
                body_502.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "test-key".into(),
            allow_private_urls: true,
            timeout_secs: 5,
            proxy_url: None,
        })
        .unwrap();
        let err = provider
            .generate_image(ImageGenRequest {
                model: "fixture-image".into(),
                prompt: "Harbor".into(),
                chat_id: None,
            })
            .await
            .unwrap_err();
        assert!(!err.is_definitely_unbilled(), "{err:?}");
        assert!(
            matches!(err, LlmError::ImageRejected { status: 502, .. }),
            "{err:?}"
        );
        server.await.unwrap();

        // 3. Malformed JSON -> content-free serde error without body sentinel.
        let bad_json = r#"{"data":[{"b64_json":"BODY_SENTINEL_DO_NOT_LEAK"#;
        let (addr, server) = spawn_loopback_server(move |mut stream| async move {
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{bad_json}",
                bad_json.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "test-key".into(),
            allow_private_urls: true,
            timeout_secs: 5,
            proxy_url: None,
        })
        .unwrap();
        let err = provider
            .generate_image(ImageGenRequest {
                model: "fixture-image".into(),
                prompt: "Harbor".into(),
                chat_id: None,
            })
            .await
            .unwrap_err();
        assert!(!err.is_definitely_unbilled(), "{err:?}");
        let msg = err.to_string();
        assert!(!msg.contains("BODY_SENTINEL_DO_NOT_LEAK"), "{msg}");
        assert!(msg.contains("line"), "{msg}");
        server.await.unwrap();
    }
}
