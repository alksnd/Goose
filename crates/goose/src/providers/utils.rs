use super::base::Usage;
use super::errors::GoogleErrorCode;
use crate::config::paths::Paths;
use crate::model::{ModelConfig, ThinkingEffort};
use crate::providers::errors::ProviderError;
use anyhow::{anyhow, Result};
use base64::Engine;
use fs_err::File;
use regex::Regex;
use reqwest::{Response, StatusCode};
use rmcp::model::{AnnotateAble, ImageContent, RawImageContent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fmt::Display;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum ImageFormat {
    OpenAi,
    Anthropic,
}

/// Convert an image content into an image json based on format
pub fn convert_image(image: &ImageContent, image_format: &ImageFormat) -> Value {
    match image_format {
        ImageFormat::OpenAi => json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{};base64,{}", image.mime_type, image.data)
            }
        }),
        ImageFormat::Anthropic => json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image.mime_type,
                "data": image.data,
            }
        }),
    }
}

pub fn filter_extensions_from_system_prompt(system: &str) -> String {
    let Some(extensions_start) = system.find("# Extensions") else {
        return system.to_string();
    };

    let Some(after_extensions) = system.get(extensions_start + 1..) else {
        return system.to_string();
    };

    if let Some(next_section_pos) = after_extensions.find("\n# ") {
        let Some(before) = system.get(..extensions_start) else {
            return system.to_string();
        };
        let Some(after) = system.get(extensions_start + next_section_pos + 1..) else {
            return system.to_string();
        };
        format!("{}{}", before.trim_end(), after)
    } else {
        system
            .get(..extensions_start)
            .map(|s| s.trim_end().to_string())
            .unwrap_or_else(|| system.to_string())
    }
}

fn format_server_error_message(status_code: StatusCode, payload: Option<&Value>) -> String {
    match payload {
        Some(Value::Null) | None => format!(
            "HTTP {}: No response body received from server",
            status_code.as_u16()
        ),
        Some(p) => format!("HTTP {}: {}", status_code.as_u16(), p),
    }
}

pub fn is_google_model(payload: &Value) -> bool {
    payload
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_lowercase()
        .contains("google")
}

/// Extracts `StatusCode` from response status or payload error code.
/// This function first checks the status code of the response. If the status is successful (2xx),
/// it then checks the payload for any error codes and maps them to appropriate `StatusCode`.
/// If the status is not successful (e.g., 4xx or 5xx), the original status code is returned.
fn get_google_final_status(status: StatusCode, payload: Option<&Value>) -> StatusCode {
    // If the status is successful, check for an error in the payload
    if status.is_success() {
        if let Some(payload) = payload {
            if let Some(error) = payload.get("error") {
                if let Some(code) = error.get("code").and_then(|c| c.as_u64()) {
                    if let Some(google_error) = GoogleErrorCode::from_code(code) {
                        return google_error.to_status_code();
                    }
                }
            }
        }
    }
    status
}

fn parse_google_retry_delay(payload: &Value) -> Option<Duration> {
    payload
        .get("error")
        .and_then(|error| error.get("details"))
        .and_then(|details| details.as_array())
        .and_then(|details_array| {
            details_array.iter().find_map(|detail| {
                if detail
                    .get("@type")
                    .and_then(|t| t.as_str())
                    .is_some_and(|s| s.ends_with("RetryInfo"))
                {
                    detail
                        .get("retryDelay")
                        .and_then(|delay| delay.as_str())
                        .and_then(|s| s.strip_suffix('s'))
                        .and_then(|num| num.parse::<u64>().ok())
                        .map(Duration::from_secs)
                } else {
                    None
                }
            })
        })
}

/// Handle response from Google Gemini API-compatible endpoints.
///
/// Processes HTTP responses, handling specific statuses and parsing the payload
/// for error messages. Logs the response payload for debugging purposes.
///
/// ### References
/// - Error Codes: https://ai.google.dev/gemini-api/docs/troubleshooting?lang=python
///
/// ### Arguments
/// - `response`: The HTTP response to process.
///
/// ### Returns
/// - `Ok(Value)`: Parsed JSON on success.
/// - `Err(ProviderError)`: Describes the failure reason.
pub async fn handle_response_google_compat(response: Response) -> Result<Value, ProviderError> {
    let status = response.status();
    let url = super::http_status::sanitize_url(response.url().as_str());
    let payload: Option<Value> = response.json().await.ok();
    let final_status = get_google_final_status(status, payload.as_ref());

    match final_status {
        StatusCode::OK =>  payload.ok_or_else( || ProviderError::RequestFailed("Response body is not valid JSON".to_string()) ),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Err(ProviderError::Authentication(format!("Authentication failed for {url}. Please ensure your API keys are valid and have the required permissions. \
                Status: {}. Response: {:?}", final_status, payload )))
        }
        StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => {
            let mut error_msg = "Unknown error".to_string();
            if let Some(payload) = &payload {
                if let Some(error) = payload.get("error") {
                    error_msg = error.get("message").and_then(|m| m.as_str()).unwrap_or("Unknown error").to_string();
                    let error_status = error.get("status").and_then(|s| s.as_str()).unwrap_or("Unknown status");
                    if error_status == "INVALID_ARGUMENT" && error_msg.to_lowercase().contains("exceeds") {
                        return Err(ProviderError::ContextLengthExceeded(error_msg.to_string()));
                    }
                }
            }
            tracing::debug!(
                "{}", format!("Provider request failed with status: {}. Payload: {:?}", final_status, payload)
            );
            Err(ProviderError::RequestFailed(format!("Request failed with status {} at {url}. Message: {}", final_status, error_msg)))
        }
        StatusCode::TOO_MANY_REQUESTS => {
            let retry_delay = payload.as_ref().and_then(parse_google_retry_delay);
            Err(ProviderError::RateLimitExceeded {
                details: format!("{:?}", payload),
                retry_delay,
            })
        }
        _ if final_status.is_server_error() => Err(ProviderError::ServerError(
            format!("Server error ({}) at {url}: {}", final_status, format_server_error_message(final_status, payload.as_ref())),
        )),
        _ => {
            tracing::debug!(
                "{}", format!("Provider request failed with status: {}. Payload: {:?}", final_status, payload)
            );
            Err(ProviderError::RequestFailed(format!("Request failed with status {} at {url}", final_status)))
        }
    }
}

/// True when the model should use the OpenAI Responses API.
///
/// The Responses API is backwards-compatible with all OpenAI reasoning
/// models, so every `o`-series (`o1`, `o3`, `o4`, …) and `gpt-5` variant
/// routes here. The matcher intentionally scans the full model identifier so
/// hosted aliases like `databricks-gpt-5.4`, `goose-o3-mini`, or
/// `headless-goose-o3-mini` work without provider-specific normalization.
pub fn is_openai_responses_model(model_name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r"(?i)(?:^|[-/])(?:o\d+(?:$|-)|gpt-5(?:$|[-.]))").unwrap());
    re.is_match(model_name)
}

/// Extract an explicit reasoning-effort suffix from a model name.
///
/// Returns `(base_model_name, Some(effort))` when the user appended a
/// recognised suffix like `-high` or `-xhigh`, e.g. `gpt-5.4-high` →
/// `("gpt-5.4", Some("high"))`.
///
/// When no suffix is present the effort is `None` — callers should omit
/// the `reasoning` field entirely so the API applies its own per-model
/// default. This avoids hard-coding a default that may be invalid for
/// certain models (e.g. `gpt-5-pro` only accepts `high`; older o-series
/// models reject `none` and `xhigh`).
pub fn extract_reasoning_effort(model_name: &str) -> (String, Option<String>) {
    if !is_openai_responses_model(model_name) {
        return (model_name.to_string(), None);
    }

    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)^(?P<base>.+)-(?P<effort>none|low|medium|high|xhigh)$").unwrap()
    });

    if let Some(captures) = re.captures(model_name) {
        let base = captures["base"].to_string();
        let effort = captures["effort"].to_ascii_lowercase();
        return (base, Some(effort));
    }

    (model_name.to_string(), None)
}

pub fn openai_reasoning_effort_for_thinking(
    model_name: &str,
    effort: ThinkingEffort,
) -> Option<String> {
    if effort == ThinkingEffort::Off {
        return Some("none".to_string());
    }

    let supported = openai_reasoning_efforts_for_model(model_name);
    let preferred: &[&str] = match effort {
        ThinkingEffort::Off => unreachable!(),
        ThinkingEffort::Low => &["low", "medium", "high", "xhigh"],
        ThinkingEffort::Medium => &["medium", "high", "low", "xhigh"],
        ThinkingEffort::High => &["high", "medium", "xhigh", "low"],
        ThinkingEffort::Max => &["xhigh", "high", "medium", "low"],
    };

    preferred
        .iter()
        .find(|level| supported.contains(level))
        .map(|level| (*level).to_string())
}

fn openai_reasoning_efforts_for_model(model_name: &str) -> &'static [&'static str] {
    let normalized = model_name.to_ascii_lowercase();

    if normalized.contains("gpt-5") {
        if normalized.contains("-pro") || normalized.contains("/pro") {
            &["high"]
        } else if normalized.contains("gpt-5.4")
            || normalized.contains("gpt-5-4")
            || normalized.contains("gpt-5.5")
            || normalized.contains("gpt-5-5")
        {
            &["low", "medium", "high", "xhigh"]
        } else {
            &["low", "medium", "high"]
        }
    } else {
        &["low", "medium", "high"]
    }
}

pub fn sanitize_function_name(name: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[^a-zA-Z0-9_-]").unwrap());
    re.replace_all(name, "_").to_string()
}

pub fn is_valid_function_name(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_-]+$").unwrap());
    re.is_match(name)
}

/// Extract the model name from a JSON object. Common with most providers to have this top level attribute.
pub fn get_model(data: &Value) -> String {
    if let Some(model) = data.get("model") {
        if let Some(model_str) = model.as_str() {
            model_str.to_string()
        } else {
            "Unknown".to_string()
        }
    } else {
        "Unknown".to_string()
    }
}

/// Recognise the magic bytes of common image formats from an in-memory
/// buffer. Used by both `is_image_file` (path-based, for the detection
/// hot path) and `load_image_file` (which validates from the same buffer
/// it base64-encodes, eliminating a TOCTOU between check and read).
fn is_image_bytes(buffer: &[u8]) -> bool {
    matches!(
        buffer,
        // PNG: 89 50 4E 47
        [0x89, 0x50, 0x4E, 0x47, ..]
        // JPEG: FF D8 FF
        | [0xFF, 0xD8, 0xFF, ..]
        // GIF: 47 49 46 38
        | [0x47, 0x49, 0x46, 0x38, ..]
    )
}

/// Check if a file is actually an image by sniffing its magic bytes.
fn is_image_file(path: &Path) -> bool {
    if let Ok(mut file) = std::fs::File::open(path) {
        let mut buffer = [0u8; 8];
        if file.read(&mut buffer).is_ok() {
            return is_image_bytes(&buffer);
        }
    }
    false
}

/// Real paths don't exceed PATH_MAX (1024 on macOS, 4096 on Linux). Bounding
/// the backward scan caps the worst case of a multi-megabyte prompt with
/// garbage before a `.png` at O(n) instead of O(n^2).
const MAX_PATH_LEN: usize = 4096;

/// Filesystem-probe budget across one `detect_image_path` call. Each call
/// to `is_file` / `is_image_file` is a syscall, and a malicious prompt
/// crammed with `/.../foo.png` patterns could otherwise rack up thousands
/// of them. 256 is generous for legitimate prompts and bounds the worst
/// case to roughly a millisecond of stat work.
const MAX_FS_PROBES: usize = 256;

/// Strip surrounding ASCII quotes and undo backslash-escaped spaces.
/// Returns the input as a borrow when no cleaning is needed — this matters
/// because the backward-scan loop calls this on every candidate.
pub(crate) fn clean_path(p: &str) -> Cow<'_, str> {
    let starts_quoted = matches!(p.as_bytes().first(), Some(b'"' | b'\''));
    let ends_quoted = matches!(p.as_bytes().last(), Some(b'"' | b'\''));
    let has_escape = p.contains("\\ ");
    if !starts_quoted && !ends_quoted && !has_escape {
        return Cow::Borrowed(p);
    }
    let trimmed = p.trim_matches(|c| c == '"' || c == '\'');
    if !has_escape {
        return Cow::Borrowed(trimmed);
    }
    Cow::Owned(trimmed.replace("\\ ", " "))
}

/// True when `c` cleanly separates a path from surrounding text. Conservative
/// by design for a security boundary: anything not explicitly enumerated
/// here (zero-width spaces, bidi/format controls, combining marks, emoji,
/// arbitrary symbols) is treated as filename continuation, so an attacker
/// cannot inject a non-printing character to extract a local path tail out
/// of a URL or compound filename.
fn is_path_separator(c: char) -> bool {
    if c.is_whitespace() {
        return true;
    }
    matches!(
        c,
        '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '!' | '?'
    )
}

/// If `bytes[i]` begins one of the supported image extensions (ASCII case-
/// insensitive), return the extension length. The whole-text scan in
/// `detect_image_path` is built on top of this so we touch every byte at
/// most once.
fn match_image_extension(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'.') {
        return None;
    }
    let rest = bytes.get(i + 1..)?;
    if rest.len() >= 3 && rest[..3].eq_ignore_ascii_case(b"png") {
        return Some(4);
    }
    if rest.len() >= 3 && rest[..3].eq_ignore_ascii_case(b"jpg") {
        return Some(4);
    }
    if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"jpeg") {
        return Some(5);
    }
    None
}

/// Detect if `text` contains a path to a local image file. Returns the
/// earliest matching substring of `text` (the caller may pass this to
/// `load_image_file`). Returns `None` if no path is reasonably identifiable
/// without risk of pulling a tail out of a URL or compound name.
pub fn detect_image_path(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut fs_probes = 0usize;
    while i < bytes.len() {
        let Some(ext_len) = match_image_extension(bytes, i) else {
            i += 1;
            continue;
        };
        let abs_ext_idx = i;
        let end_idx = i + ext_len;

        // Matches start at b'.', so both bounds are char boundaries; the
        // checks here are belt-and-braces against future table changes.
        if !text.is_char_boundary(abs_ext_idx) || !text.is_char_boundary(end_idx) {
            i += 1;
            continue;
        }

        // Right boundary: the extension must terminate the filename.
        let continues_filename = match text.get(end_idx..).and_then(|s| s.chars().next()) {
            None => false,
            Some(c) if is_path_separator(c) => false,
            Some('.') => match text.get(end_idx + 1..).and_then(|s| s.chars().next()) {
                None => false,
                Some(c) => !is_path_separator(c),
            },
            _ => true,
        };
        if continues_filename {
            i = end_idx;
            continue;
        }

        // Forward walk, smallest j first, so we test the longest candidate
        // first. The first valid (absolute + on-disk image + at a real left
        // boundary) candidate wins. This rules out a shorter absolute path
        // tail being chosen when the prompt actually references a longer
        // path that wraps it (e.g. `/workspace/x/tmp/photo.png` containing
        // `/tmp/photo.png`). Bounded by `MAX_PATH_LEN` so a giant prompt
        // can't push this into O(n^2).
        let scan_floor = abs_ext_idx.saturating_sub(MAX_PATH_LEN);
        for j in scan_floor..abs_ext_idx {
            let Some(candidate) = text.get(j..end_idx) else {
                continue;
            };

            // Left boundary: don't pull a tail like `/home/alice/photo.png`
            // out of a URL like `https://example.com/home/alice/photo.png`.
            if extends_path_left(text, j) {
                continue;
            }

            let cleaned = clean_path(candidate);
            let path = Path::new(cleaned.as_ref());
            if !path.is_absolute() {
                continue;
            }
            // Bound filesystem syscalls so a hostile prompt can't make
            // the function do thousands of stat()s.
            fs_probes += 1;
            if fs_probes > MAX_FS_PROBES {
                return None;
            }
            if path.is_file() && is_image_file(path) {
                return Some(candidate);
            }
        }
        i = end_idx;
    }
    None
}

/// True when the character immediately before `i` in `text` would visually
/// glue onto a path starting at `i`. Uses the conservative path-separator
/// rule, so zero-width / combining / bidi-control characters glue rather
/// than acting as a boundary — see `is_path_separator`.
fn extends_path_left(text: &str, i: usize) -> bool {
    if i == 0 {
        return false;
    }
    let Some((_, c)) = text.get(..i).and_then(|s| s.char_indices().next_back()) else {
        return false;
    };
    !is_path_separator(c)
}

/// Convert a local image file to base64-encoded ImageContent.
///
/// Opens the file *once*, sniffs the magic bytes from that handle, then
/// reads the rest of the bytes from the same handle. This is stronger than
/// "read everything then validate":
///   - **TOCTOU**: a symlink swap between `detect_image_path` and us cannot
///     substitute the file, because once we have the handle the
///     filesystem name no longer matters.
///   - **Memory**: a multi-gigabyte non-image is rejected after 8 bytes
///     instead of after the whole file is pulled into RAM.
pub fn load_image_file(path: &str) -> Result<ImageContent, ProviderError> {
    let cleaned = clean_path(path);
    let path_ref = Path::new(cleaned.as_ref());

    let mut file = std::fs::File::open(path_ref)
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to open image file: {}", e)))?;

    let mut header = [0u8; 8];
    let header_n = file
        .read(&mut header)
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to read image header: {}", e)))?;
    if !is_image_bytes(&header[..header_n]) {
        return Err(ProviderError::RequestFailed(
            "File is not a valid image".to_string(),
        ));
    }

    let mut bytes = Vec::with_capacity(header_n + 64 * 1024);
    bytes.extend_from_slice(&header[..header_n]);
    file.read_to_end(&mut bytes)
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to read image file: {}", e)))?;

    let mime_type = match path_ref.extension().and_then(|e| e.to_str()) {
        Some(ext) => match ext.to_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            _ => {
                return Err(ProviderError::RequestFailed(
                    "Unsupported image format".to_string(),
                ))
            }
        },
        None => {
            return Err(ProviderError::RequestFailed(
                "Unknown image format".to_string(),
            ))
        }
    };

    let data = base64::prelude::BASE64_STANDARD.encode(&bytes);

    Ok(RawImageContent {
        mime_type: mime_type.to_string(),
        data,
        meta: None,
    }
    .no_annotation())
}

pub fn unescape_json_values(value: &Value) -> Value {
    let mut cloned = value.clone();
    unescape_json_values_in_place(&mut cloned);
    cloned
}

fn unescape_json_values_in_place(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for v in map.values_mut() {
                unescape_json_values_in_place(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                unescape_json_values_in_place(v);
            }
        }
        Value::String(s) => {
            if s.contains('\\') {
                *s = s
                    .replace("\\\\n", "\n")
                    .replace("\\\\t", "\t")
                    .replace("\\\\r", "\r")
                    .replace("\\\\\"", "\"")
                    .replace("\\n", "\n")
                    .replace("\\t", "\t")
                    .replace("\\r", "\r")
                    .replace("\\\"", "\"");
            }
        }
        _ => {}
    }
}

pub struct RequestLog {
    writer: Option<BufWriter<File>>,
    temp_path: PathBuf,
}

pub const LOGS_TO_KEEP: usize = 10;

impl RequestLog {
    pub fn start<Payload>(model_config: &ModelConfig, payload: &Payload) -> Result<Self>
    where
        Payload: Serialize,
    {
        let logs_dir = Paths::in_state_dir("logs");
        fs_err::create_dir_all(&logs_dir)?;

        let request_id = Uuid::new_v4();
        let temp_name = format!("llm_request.{request_id}.jsonl");
        let temp_path = logs_dir.join(PathBuf::from(temp_name));

        let mut writer = BufWriter::new(
            File::options()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&temp_path)?,
        );

        let data = serde_json::json!({
            "model_config": model_config,
            "input": payload,
        });
        writeln!(writer, "{}", serde_json::to_string(&data)?)?;

        Ok(Self {
            writer: Some(writer),
            temp_path,
        })
    }

    fn write_json(&mut self, line: &serde_json::Value) -> Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| anyhow!("logger is finished"))?;
        writeln!(writer, "{}", serde_json::to_string(line)?)?;
        Ok(())
    }

    pub fn error<E>(&mut self, error: E) -> Result<()>
    where
        E: Display,
    {
        self.write_json(&serde_json::json!({
            "error": format!("{}", error),
        }))
    }

    pub fn write<Payload>(&mut self, data: &Payload, usage: Option<&Usage>) -> Result<()>
    where
        Payload: Serialize,
    {
        self.write_json(&serde_json::json!({
            "data": data,
            "usage": usage,
        }))
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(mut writer) = self.writer.take() {
            writer.flush()?;
            let logs_dir = Paths::in_state_dir("logs");
            let log_path = |i| logs_dir.join(format!("llm_request.{}.jsonl", i));

            for i in (0..LOGS_TO_KEEP - 1).rev() {
                let _ = fs_err::rename(log_path(i), log_path(i + 1));
            }

            fs_err::rename(&self.temp_path, log_path(0))?;
        }
        Ok(())
    }
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let _ = self.finish();
    }
}

/// Safely parse a JSON string that may contain doubly-encoded or malformed JSON.
/// This function first attempts to parse the input string as-is. If that fails,
/// it applies control character escaping and truncated JSON repair and tries again.
///
/// This approach preserves valid JSON like `{"key1": "value1",\n"key2": "value"}`
/// (which contains a literal \n but is perfectly valid JSON) while still fixing
/// broken JSON like `{"key1": "value1\n","key2": "value"}` (which contains an
/// unescaped newline character).
pub fn safely_parse_json(s: &str) -> Result<serde_json::Value, serde_json::Error> {
    // First, try parsing the string as-is
    match serde_json::from_str(s) {
        Ok(value) => Ok(value),
        Err(_) => {
            for candidate in [
                repair_truncated_json(s),
                json_escape_control_chars_in_string(s),
            ] {
                if let Ok(value) = serde_json::from_str(&candidate) {
                    return Ok(value);
                }
            }

            let repaired = repair_truncated_json(&json_escape_control_chars_in_string(s));
            serde_json::from_str(&repaired)
        }
    }
}

fn repair_truncated_json(s: &str) -> String {
    let mut repaired = String::with_capacity(s.len() + 8);
    let mut in_string = false;
    let mut escape_next = false;
    let mut closers = Vec::new();

    for c in s.chars() {
        repaired.push(c);

        if in_string {
            if escape_next {
                escape_next = false;
                continue;
            }

            match c {
                '\\' => escape_next = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match c {
            '"' => in_string = true,
            '{' => closers.push('}'),
            '[' => closers.push(']'),
            '}' | ']' => {
                if closers.last() == Some(&c) {
                    closers.pop();
                }
            }
            _ => {}
        }
    }

    if in_string {
        if escape_next {
            repaired.push('\\');
        }
        repaired.push('"');
    }

    while let Some(closer) = closers.pop() {
        repaired.push(closer);
    }

    repaired
}

/// Helper to escape control characters in a string that is supposed to be a JSON document.
/// This function iterates through the input string `s` and replaces any literal
/// control characters (U+0000 to U+001F) with their JSON-escaped equivalents
/// (e.g., '\n' becomes "\\n", '\u0001' becomes "\\u0001").
///
/// It does NOT escape quotes (") or backslashes (\) because it assumes `s` is a
/// full JSON document, and these characters might be structural (e.g., object delimiters,
/// existing valid escape sequences). The goal is to fix common LLM errors where
/// control characters are emitted raw into what should be JSON string values,
/// making the overall JSON structure unparsable.
///
/// If the input string `s` has other JSON syntax errors (e.g., an unescaped quote
/// *within* a string value like `{"key": "string with " quote"}`), this function
/// will not fix them. It specifically targets unescaped control characters.
pub fn json_escape_control_chars_in_string(s: &str) -> String {
    let mut r = String::with_capacity(s.len()); // Pre-allocate for efficiency
    for c in s.chars() {
        match c {
            // ASCII Control characters (U+0000 to U+001F)
            '\u{0000}'..='\u{001F}' => {
                match c {
                    '\u{0008}' => r.push_str("\\b"), // Backspace
                    '\u{000C}' => r.push_str("\\f"), // Form feed
                    '\n' => r.push_str("\\n"),       // Line feed
                    '\r' => r.push_str("\\r"),       // Carriage return
                    '\t' => r.push_str("\\t"),       // Tab
                    // Other control characters (e.g., NUL, SOH, VT, etc.)
                    // that don't have a specific short escape sequence.
                    _ => {
                        r.push_str(&format!("\\u{:04x}", c as u32));
                    }
                }
            }
            // Other characters are passed through.
            // This includes quotes (") and backslashes (\). If these are part of the
            // JSON structure (e.g. {"key": "value"}) or part of an already correctly
            // escaped sequence within a string value (e.g. "string with \\\" quote"),
            // they are preserved as is. This function does not attempt to fix
            // malformed quote or backslash usage *within* string values if the LLM
            // generates them incorrectly (e.g. {"key": "unescaped " quote in string"}).
            _ => r.push(c),
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_request_log_start_creates_logs_dir() {
        let _guard = env_lock::lock_env([("GOOSE_PATH_ROOT", None::<&str>)]);
        let temp_dir = tempfile::tempdir().unwrap();
        std::env::set_var("GOOSE_PATH_ROOT", temp_dir.path());

        let logs_dir = Paths::in_state_dir("logs");
        assert!(!logs_dir.exists(), "logs dir should not exist yet");

        let log = RequestLog::start(
            &ModelConfig::new("test").unwrap(),
            &json!({"model": "test"}),
        )
        .expect("RequestLog::start should create missing logs dir");
        drop(log);

        assert!(logs_dir.is_dir(), "logs dir should have been created");

        std::env::remove_var("GOOSE_PATH_ROOT");
    }

    #[test]
    fn test_detect_image_path() {
        // Create a temporary PNG file with valid PNG magic numbers
        let temp_dir = tempfile::tempdir().unwrap();
        let png_path = temp_dir.path().join("test.png");
        let png_data = [
            0x89, 0x50, 0x4E, 0x47, // PNG magic number
            0x0D, 0x0A, 0x1A, 0x0A, // PNG header
            0x00, 0x00, 0x00, 0x0D, // Rest of fake PNG data
        ];
        std::fs::write(&png_path, png_data).unwrap();
        let png_path_str = png_path.to_str().unwrap();

        // Create a fake PNG (wrong magic numbers)
        let fake_png_path = temp_dir.path().join("fake.png");
        std::fs::write(&fake_png_path, b"not a real png").unwrap();

        // Test with valid PNG file using absolute path
        let text = format!("Here is an image {}", png_path_str);
        assert_eq!(detect_image_path(&text), Some(png_path_str));

        // Test with non-image file that has .png extension
        let text = format!("Here is a fake image {}", fake_png_path.to_str().unwrap());
        assert_eq!(detect_image_path(&text), None);

        // Test with nonexistent file
        let text = "Here is a fake.png that doesn't exist";
        assert_eq!(detect_image_path(text), None);

        // Test with non-image file
        let text = "Here is a file.txt";
        assert_eq!(detect_image_path(text), None);

        // Test with relative path (should not match)
        let text = "Here is a relative/path/image.png";
        assert_eq!(detect_image_path(text), None);

        // Test with path containing spaces
        let space_png_path = temp_dir.path().join("test image with spaces.png");
        std::fs::write(&space_png_path, png_data).unwrap();
        let space_png_path_str = space_png_path.to_str().unwrap();
        let text_with_spaces = format!("Please look at this: {}", space_png_path_str);
        assert_eq!(
            detect_image_path(&text_with_spaces),
            Some(space_png_path_str)
        );

        // Test with quoted path containing spaces
        let text_with_quotes = format!("Please look at \"{}\" in the folder", space_png_path_str);
        let matched = detect_image_path(&text_with_quotes).unwrap();
        assert_eq!(clean_path(matched).as_ref(), space_png_path_str);

        // Unicode prefix whose lowercase form has a different byte length
        // (Turkish capital İ → "i\u{307}"). The match must still index back
        // into the original `text`, not a lowercased copy.
        let text_with_unicode = format!("İstanbul photo: {}", png_path_str);
        assert_eq!(detect_image_path(&text_with_unicode), Some(png_path_str));

        // Uppercase extension should still match
        let upper_png_path = temp_dir.path().join("upper.PNG");
        std::fs::write(&upper_png_path, png_data).unwrap();
        let upper_png_path_str = upper_png_path.to_str().unwrap();
        let text_upper = format!("see {}", upper_png_path_str);
        assert_eq!(detect_image_path(&text_upper), Some(upper_png_path_str));

        // Multiple images of different types — earliest by text position wins.
        let jpg_data = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        let earlier_jpg = temp_dir.path().join("earlier.jpg");
        std::fs::write(&earlier_jpg, jpg_data).unwrap();
        let earlier_jpg_str = earlier_jpg.to_str().unwrap();
        let text_two = format!("first {} then {}", earlier_jpg_str, png_path_str);
        assert_eq!(detect_image_path(&text_two), Some(earlier_jpg_str));

        // The extension must terminate the filename. A prompt mentioning
        // `photo.png.backup` should not attach a sibling `photo.png` that
        // happens to exist on disk.
        let sibling_png = temp_dir.path().join("sibling.png");
        std::fs::write(&sibling_png, png_data).unwrap();
        let backup_path = temp_dir.path().join("sibling.png.backup");
        std::fs::write(&backup_path, png_data).unwrap();
        let text_backup = format!("file at {}", backup_path.to_str().unwrap());
        assert_eq!(detect_image_path(&text_backup), None);

        // Trailing punctuation after the extension is fine.
        let text_trailing = format!("see {}.", png_path_str);
        assert_eq!(detect_image_path(&text_trailing), Some(png_path_str));

        // A URL that happens to contain the absolute path tail of a real
        // local file must not be treated as a reference to that file.
        let url_text = format!("https://example.com{}", png_path_str);
        assert_eq!(detect_image_path(&url_text), None);

        // Non-ASCII suffix on the filename (e.g. `foto.pngé`) must not
        // truncate to a shorter sibling `foto.png` that exists on disk.
        let text_unicode_suffix = format!("see {}é", png_path_str);
        assert_eq!(detect_image_path(&text_unicode_suffix), None);

        // A `/` after the extension means the .png is a directory
        // segment in a longer route, not a file reference. Even if the
        // truncated `…/foo.png` exists, we must not attach it.
        let text_deeper = format!("see {}/thumbnail", png_path_str);
        assert_eq!(detect_image_path(&text_deeper), None);

        // Unicode whitespace before the path (ideographic space U+3000)
        // is a valid left boundary.
        let text_ideo_prefix = format!("\u{3000}{}", png_path_str);
        assert_eq!(detect_image_path(&text_ideo_prefix), Some(png_path_str));

        // Unicode whitespace after the extension (non-breaking space U+00A0)
        // is a valid right terminator.
        let text_nbsp_suffix = format!("see {}\u{00A0}please describe", png_path_str);
        assert_eq!(detect_image_path(&text_nbsp_suffix), Some(png_path_str));

        // Zero-width / combining / bidi-control characters are NOT separators
        // even though they're "not alphanumeric". A `.png\u{200B}.backup`
        // payload mustn't be allowed to attach a sibling `.png` file.
        let text_zw_compound = format!("look {}\u{200B}.backup", png_path_str);
        assert_eq!(detect_image_path(&text_zw_compound), None);
        let text_combining = format!("look {}\u{0301}", png_path_str);
        assert_eq!(detect_image_path(&text_combining), None);
        let text_zw_url = format!("https://example.com\u{200B}{}", png_path_str);
        assert_eq!(detect_image_path(&text_zw_url), None);

        // Path at byte 0 of the prompt must still match.
        assert_eq!(detect_image_path(png_path_str), Some(png_path_str));

        // file:// URI: the leading scheme + slashes make the preceding
        // character a `/`, which now correctly glues — no extraction.
        let file_uri = format!("file://{}", png_path_str);
        assert_eq!(detect_image_path(&file_uri), None);

        // A longer path that contains a shorter `…/photo.png` as a
        // text substring must not have the short tail returned.
        // Forward iteration prefers the longest candidate; the boundary
        // check independently rejects the wrapped suffix.
        let nested_outer = temp_dir
            .path()
            .join("wrap")
            .join("inner_dir")
            .join("photo.png");
        std::fs::create_dir_all(nested_outer.parent().unwrap()).unwrap();
        std::fs::write(&nested_outer, png_data).unwrap();
        let nested_outer_str = nested_outer.to_str().unwrap();
        assert_eq!(detect_image_path(nested_outer_str), Some(nested_outer_str));

        // Filename characters not in the punctuation allow-list (@, ~, +,
        // %, etc.) must NOT terminate the extension. `.png@2x` is a
        // distinct file from `.png`, and Codex flagged this as a leak path.
        let text_at2x = format!("see {}@2x in the assets folder", png_path_str);
        assert_eq!(detect_image_path(&text_at2x), None);
        let text_tilde = format!("see {}~", png_path_str);
        assert_eq!(detect_image_path(&text_tilde), None);
        let text_plus = format!("see {}+thumb", png_path_str);
        assert_eq!(detect_image_path(&text_plus), None);

        // load_image_file with a backslash-escaped path (what macOS Finder
        // inserts when a file with spaces is dragged into a terminal).
        let escaped = space_png_path_str.replace(' ', "\\ ");
        let loaded = load_image_file(&escaped).unwrap();
        assert_eq!(loaded.mime_type, "image/png");

        // load_image_file with a quoted path.
        let quoted = format!("\"{}\"", space_png_path_str);
        let loaded_q = load_image_file(&quoted).unwrap();
        assert_eq!(loaded_q.mime_type, "image/png");

        // load_image_file when the file isn't actually an image: must fail
        // even though the extension is .png, because validation reads the
        // same bytes the function would otherwise base64-encode.
        let txt_with_png_name = temp_dir.path().join("fake.png");
        std::fs::write(&txt_with_png_name, b"this is text, not a png").unwrap();
        let bad = load_image_file(txt_with_png_name.to_str().unwrap());
        assert!(bad.is_err());

        // Performance regression guard: a huge prompt with a single trailing
        // .png must complete quickly. Without the MAX_PATH_LEN bound on the
        // backward walk this used to be O(n^2).
        let huge_prefix = " ".repeat(1_000_000);
        let huge_text = format!("{}{}", huge_prefix, png_path_str);
        let started = std::time::Instant::now();
        assert_eq!(detect_image_path(&huge_text), Some(png_path_str));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "detect_image_path is too slow on large prompts"
        );
    }

    #[test]
    fn test_load_image_file() {
        // Create a temporary PNG file with valid PNG magic numbers
        let temp_dir = tempfile::tempdir().unwrap();
        let png_path = temp_dir.path().join("test.png");
        let png_data = [
            0x89, 0x50, 0x4E, 0x47, // PNG magic number
            0x0D, 0x0A, 0x1A, 0x0A, // PNG header
            0x00, 0x00, 0x00, 0x0D, // Rest of fake PNG data
        ];
        std::fs::write(&png_path, png_data).unwrap();
        let png_path_str = png_path.to_str().unwrap();

        // Create a fake PNG (wrong magic numbers)
        let fake_png_path = temp_dir.path().join("fake.png");
        std::fs::write(&fake_png_path, b"not a real png").unwrap();
        let fake_png_path_str = fake_png_path.to_str().unwrap();

        // Test loading valid PNG file
        let result = load_image_file(png_path_str);
        assert!(result.is_ok());
        let image = result.unwrap();
        assert_eq!(image.mime_type, "image/png");

        // Test loading fake PNG file
        let result = load_image_file(fake_png_path_str);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("not a valid image"));

        // Test nonexistent file
        let result = load_image_file("nonexistent.png");
        assert!(result.is_err());

        // Create a GIF file with valid header bytes
        let gif_path = temp_dir.path().join("test.gif");
        // Minimal GIF89a header
        let gif_data = [0x47, 0x49, 0x46, 0x38, 0x39, 0x61];
        std::fs::write(&gif_path, gif_data).unwrap();
        let gif_path_str = gif_path.to_str().unwrap();

        // Test loading unsupported GIF format
        let result = load_image_file(gif_path_str);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Unsupported image format"));
    }

    #[test]
    fn test_sanitize_function_name() {
        assert_eq!(sanitize_function_name("hello-world"), "hello-world");
        assert_eq!(sanitize_function_name("hello world"), "hello_world");
        assert_eq!(sanitize_function_name("hello@world"), "hello_world");
    }

    #[test]
    fn test_is_valid_function_name() {
        assert!(is_valid_function_name("hello-world"));
        assert!(is_valid_function_name("hello_world"));
        assert!(!is_valid_function_name("hello world"));
        assert!(!is_valid_function_name("hello@world"));
    }

    #[test]
    fn unescape_json_values_with_object() {
        let value = json!({"text": "Hello\\nWorld"});
        let unescaped_value = unescape_json_values(&value);
        assert_eq!(unescaped_value, json!({"text": "Hello\nWorld"}));
    }

    #[test]
    fn unescape_json_values_with_array() {
        let value = json!(["Hello\\nWorld", "Goodbye\\tWorld"]);
        let unescaped_value = unescape_json_values(&value);
        assert_eq!(unescaped_value, json!(["Hello\nWorld", "Goodbye\tWorld"]));
    }

    #[test]
    fn unescape_json_values_with_string() {
        let value = json!("Hello\\nWorld");
        let unescaped_value = unescape_json_values(&value);
        assert_eq!(unescaped_value, json!("Hello\nWorld"));
    }

    #[test]
    fn unescape_json_values_with_mixed_content() {
        let value = json!({
            "text": "Hello\\nWorld\\\\n!",
            "array": ["Goodbye\\tWorld", "See you\\rlater"],
            "nested": {
                "inner_text": "Inner\\\"Quote\\\""
            }
        });
        let unescaped_value = unescape_json_values(&value);
        assert_eq!(
            unescaped_value,
            json!({
                "text": "Hello\nWorld\n!",
                "array": ["Goodbye\tWorld", "See you\rlater"],
                "nested": {
                    "inner_text": "Inner\"Quote\""
                }
            })
        );
    }

    #[test]
    fn unescape_json_values_with_no_escapes() {
        let value = json!({"text": "Hello World"});
        let unescaped_value = unescape_json_values(&value);
        assert_eq!(unescaped_value, json!({"text": "Hello World"}));
    }

    #[test]
    fn test_is_google_model() {
        // Define the test cases as a vector of tuples
        let test_cases = vec![
            // (input, expected_result)
            (json!({ "model": "google_gemini" }), true),
            (json!({ "model": "microsoft_bing" }), false),
            (json!({ "model": "" }), false),
            (json!({}), false),
            (json!({ "model": "Google_XYZ" }), true),
            (json!({ "model": "google_abc" }), true),
        ];

        // Iterate through each test case and assert the result
        for (payload, expected_result) in test_cases {
            assert_eq!(is_google_model(&payload), expected_result);
        }
    }

    #[test]
    fn test_get_google_final_status_success() {
        let status = StatusCode::OK;
        let payload = json!({});
        let result = get_google_final_status(status, Some(&payload));
        assert_eq!(result, StatusCode::OK);
    }

    #[test]
    fn test_get_google_final_status_with_error_code() {
        // Test error code mappings for different payload error codes
        let test_cases = vec![
            // (error code, status, expected status code)
            (200, None, StatusCode::OK),
            (429, Some(StatusCode::OK), StatusCode::TOO_MANY_REQUESTS),
            (400, Some(StatusCode::OK), StatusCode::BAD_REQUEST),
            (401, Some(StatusCode::OK), StatusCode::UNAUTHORIZED),
            (403, Some(StatusCode::OK), StatusCode::FORBIDDEN),
            (404, Some(StatusCode::OK), StatusCode::NOT_FOUND),
            (500, Some(StatusCode::OK), StatusCode::INTERNAL_SERVER_ERROR),
            (503, Some(StatusCode::OK), StatusCode::SERVICE_UNAVAILABLE),
            (999, Some(StatusCode::OK), StatusCode::INTERNAL_SERVER_ERROR),
            (500, Some(StatusCode::BAD_REQUEST), StatusCode::BAD_REQUEST),
            (
                404,
                Some(StatusCode::INTERNAL_SERVER_ERROR),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];

        for (error_code, status, expected_status) in test_cases {
            let payload = if let Some(_status) = status {
                json!({
                    "error": {
                        "code": error_code,
                        "message": "Error message"
                    }
                })
            } else {
                json!({})
            };

            let result = get_google_final_status(status.unwrap_or(StatusCode::OK), Some(&payload));
            assert_eq!(result, expected_status);
        }
    }

    #[test]
    fn test_safely_parse_json() {
        // Test valid JSON that should parse without escaping (contains proper escape sequence)
        let valid_json = r#"{"key1": "value1","key2": "value2"}"#;
        let result = safely_parse_json(valid_json).unwrap();
        assert_eq!(result["key1"], "value1");
        assert_eq!(result["key2"], "value2");

        // Test JSON with actual unescaped newlines that needs escaping
        let invalid_json = "{\"key1\": \"value1\n\",\"key2\": \"value2\"}";
        let result = safely_parse_json(invalid_json).unwrap();
        assert_eq!(result["key1"], "value1\n");
        assert_eq!(result["key2"], "value2");

        // Test already valid JSON - should parse on first try
        let good_json = r#"{"test": "value"}"#;
        let result = safely_parse_json(good_json).unwrap();
        assert_eq!(result["test"], "value");

        // Test truncated JSON with unclosed string, object, and array
        let truncated_json = r#"{"key": "unclosed_string","nested": {"items": [1, 2, 3"#;
        let result = safely_parse_json(truncated_json).unwrap();
        assert_eq!(result["key"], "unclosed_string");
        assert_eq!(result["nested"]["items"], json!([1, 2, 3]));

        // Test dangling backslash at end of a truncated string
        let dangling_escape_json = String::from(r#"{"path":"abc\"#);
        let result = safely_parse_json(&dangling_escape_json).unwrap();
        assert_eq!(result["path"], "abc\\");

        // Test empty object
        let empty_json = "{}";
        let result = safely_parse_json(empty_json).unwrap();
        assert!(result.as_object().unwrap().is_empty());

        // Test JSON with escaped newlines (valid JSON) - should parse on first try
        let escaped_json = r#"{"key": "value with\nnewline"}"#;
        let result = safely_parse_json(escaped_json).unwrap();
        assert_eq!(result["key"], "value with\nnewline");
    }

    #[test]
    fn test_json_escape_control_chars_in_string() {
        // Test basic control character escaping
        assert_eq!(
            json_escape_control_chars_in_string("Hello\nWorld"),
            "Hello\\nWorld"
        );
        assert_eq!(
            json_escape_control_chars_in_string("Hello\tWorld"),
            "Hello\\tWorld"
        );
        assert_eq!(
            json_escape_control_chars_in_string("Hello\rWorld"),
            "Hello\\rWorld"
        );

        // Test multiple control characters
        assert_eq!(
            json_escape_control_chars_in_string("Hello\n\tWorld\r"),
            "Hello\\n\\tWorld\\r"
        );

        // Test that quotes and backslashes are preserved (not escaped)
        assert_eq!(
            json_escape_control_chars_in_string("Hello \"World\""),
            "Hello \"World\""
        );
        assert_eq!(
            json_escape_control_chars_in_string("Hello\\World"),
            "Hello\\World"
        );

        // Test JSON-like string with control characters
        assert_eq!(
            json_escape_control_chars_in_string("{\"message\": \"Hello\nWorld\"}"),
            "{\"message\": \"Hello\\nWorld\"}"
        );

        // Test no changes for normal strings
        assert_eq!(
            json_escape_control_chars_in_string("Hello World"),
            "Hello World"
        );

        // Test other control characters get unicode escapes
        assert_eq!(
            json_escape_control_chars_in_string("Hello\u{0001}World"),
            "Hello\\u0001World"
        );
    }

    #[test]
    fn test_parse_google_retry_delay() {
        let payload = json!({
            "error": {
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "42s"
                    }
                ]
            }
        });
        assert_eq!(
            parse_google_retry_delay(&payload),
            Some(Duration::from_secs(42))
        );
    }

    #[test]
    fn test_is_openai_responses_model_matches_o_and_gpt5_families() {
        for model in [
            "o3",
            "o3-mini",
            "o4-mini",
            "gpt-5",
            "gpt-5-pro",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5-4",
            "gpt-5-2-pro",
            "databricks-gpt-5.4",
            "goose-gpt-5.4-high",
            "headless-goose-o3-mini",
        ] {
            assert!(is_openai_responses_model(model), "{model} should match");
        }
    }

    #[test]
    fn test_is_openai_responses_model_rejects_other_families() {
        for model in [
            "gpt-4o",
            "claude-sonnet-4",
            "databricks-claude-sonnet-4",
            "llama-3-70b",
        ] {
            assert!(
                !is_openai_responses_model(model),
                "{model} should not match"
            );
        }
    }

    #[test]
    fn test_extract_reasoning_effort_for_responses_models() {
        for (model, expected_name, expected_effort) in [
            ("o3-none", "o3", Some("none")),
            ("o3-xhigh", "o3", Some("xhigh")),
            ("gpt-5-low", "gpt-5", Some("low")),
            ("gpt-5.4", "gpt-5.4", None),
            (
                "databricks-gpt-5.4-high",
                "databricks-gpt-5.4",
                Some("high"),
            ),
            ("databricks-o3-low", "databricks-o3", Some("low")),
            ("goose-gpt-5-high", "goose-gpt-5", Some("high")),
            ("gpt-4o", "gpt-4o", None),
        ] {
            let (name, effort) = extract_reasoning_effort(model);
            assert_eq!(name, expected_name, "unexpected base model for {model}");
            assert_eq!(
                effort.as_deref(),
                expected_effort,
                "unexpected effort for {model}"
            );
        }
    }
}
