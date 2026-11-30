//! AI provider clients for automated song-level enrichment:
//! - Google Gemini (Live `generateContent` + Inline Batch `batchGenerateContent`)
//! - Anthropic Claude (Messages API with ephemeral prompt caching)
//! - OpenAI-compatible (`/chat/completions`: OpenAI, OpenRouter, Ollama, LM Studio)

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::Agent;

use crate::ai_enrich::{ENERGIES, FAMILIARITIES, PendingStore, TEMPOS, Taxonomy, VOCALS};
use crate::config::{AiPrefs, AiProviderKind};

const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";

fn ai_agent() -> Agent {
    Agent::config_builder()
        .user_agent(crate::http::USER_AGENT)
        .timeout_global(Some(Duration::from_secs(180)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// Builds a strict Gemini `responseSchema` with `enum` constraints dynamically
/// derived from `tax` so Gemini's structured decoder cannot emit out-of-taxonomy
/// genres, subgenres, moods, occasions, or fixed attributes.
pub fn gemini_taxonomy_schema(tax: &Taxonomy) -> Value {
    let broads: Vec<&str> = tax.broad_names();
    let subs: Vec<&str> = tax
        .broad_genres
        .iter()
        .flat_map(|b| b.subgenres.iter().map(String::as_str))
        .collect();
    let moods: Vec<&str> = tax.moods.iter().map(String::as_str).collect();
    let occasions: Vec<&str> = tax.occasions.iter().map(String::as_str).collect();
    let conf = ["high", "medium", "low"];

    json!({
        "type": "OBJECT",
        "required": ["albums"],
        "properties": {
            "albums": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "required": ["id", "broad_genre", "subgenres", "christmas", "confidence", "note", "songs"],
                    "properties": {
                        "id": { "type": "STRING" },
                        "broad_genre": { "type": "STRING", "enum": broads },
                        "subgenres": {
                            "type": "ARRAY",
                            "items": { "type": "STRING", "enum": subs }
                        },
                        "christmas": { "type": "BOOLEAN" },
                        "confidence": { "type": "STRING", "enum": conf },
                        "note": { "type": "STRING" },
                        "songs": {
                            "type": "ARRAY",
                            "items": {
                                "type": "OBJECT",
                                "required": ["id", "moods", "energy", "tempo", "vocal", "familiarity", "occasions", "confidence", "note"],
                                "properties": {
                                    "id": { "type": "STRING" },
                                    "broad_genre": { "type": "STRING", "enum": broads, "nullable": true },
                                    "subgenres": {
                                        "type": "ARRAY",
                                        "items": { "type": "STRING", "enum": subs }
                                    },
                                    "christmas": { "type": "BOOLEAN", "nullable": true },
                                    "moods": {
                                        "type": "ARRAY",
                                        "items": { "type": "STRING", "enum": moods }
                                    },
                                    "energy": { "type": "STRING", "enum": ENERGIES },
                                    "tempo": { "type": "STRING", "enum": TEMPOS },
                                    "vocal": { "type": "STRING", "enum": VOCALS },
                                    "familiarity": { "type": "STRING", "enum": FAMILIARITIES },
                                    "occasions": {
                                        "type": "ARRAY",
                                        "items": { "type": "STRING", "enum": occasions }
                                    },
                                    "song_year": { "type": "INTEGER", "nullable": true },
                                    "confidence": { "type": "STRING", "enum": conf },
                                    "note": { "type": "STRING" }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Sends one `(system_prompt, user_prompt)` classification request to the
/// configured provider and returns the model's JSON text reply.
pub fn generate_json(ai: &AiPrefs, system: &str, user: &str) -> Result<String> {
    generate_json_with_schema(ai, system, user, None)
}

/// Sends one `(system_prompt, user_prompt)` request with an optional Gemini
/// `responseSchema` (ignored by providers that don't use Gemini's schema format).
pub fn generate_json_with_schema(
    ai: &AiPrefs,
    system: &str,
    user: &str,
    gemini_schema: Option<&Value>,
) -> Result<String> {
    if !ai.enabled() {
        bail!("no AI API provider is configured (set one in Settings → AI Enrichment)");
    }
    let agent = ai_agent();
    let mut attempt = 0u32;
    loop {
        let res = match ai.provider {
            AiProviderKind::Gemini => gemini_generate(&agent, ai, system, user, gemini_schema),
            AiProviderKind::Anthropic => anthropic_generate(&agent, ai, system, user),
            AiProviderKind::OpenAiCompat => openai_generate(&agent, ai, system, user),
        };
        match res {
            Ok(text) => return Ok(text),
            Err(ProviderError::Retryable { status, retry_after, message }) if attempt < 4 => {
                attempt += 1;
                let wait = retry_after.unwrap_or_else(|| (4u64 << (attempt - 1)).min(60));
                eprintln!("AI API HTTP {status} (attempt {attempt}/4, waiting {wait}s): {message}");
                std::thread::sleep(Duration::from_secs(wait));
            }
            Err(ProviderError::Retryable { message, .. } | ProviderError::Fatal(message)) => {
                bail!("{message}");
            }
        }
    }
}

/// Lightweight connectivity & credential check for Settings → Test connection.
pub fn test_connection(ai: &AiPrefs) -> Result<String> {
    let reply = generate_json(
        ai,
        "You are a connectivity test. Reply with ONLY valid JSON: {\"ok\": true}.",
        "Return {\"ok\": true}.",
    )?;
    let v: Value = serde_json::from_str(reply.trim())
        .or_else(|_| {
            // Handle models that wrap JSON in ```json fences.
            let a = reply.find('{').unwrap_or(0);
            let b = reply.rfind('}').map(|i| i + 1).unwrap_or(reply.len());
            serde_json::from_str(&reply[a..b])
        })
        .with_context(|| format!("connected, but got unexpected reply: {}", truncate(&reply, 120)))?;
    if v["ok"].as_bool() == Some(true) {
        Ok(format!("Connected to {} ({})", ai.provider.label(), ai.effective_model()))
    } else {
        Ok(format!("Connected to {} ({})", ai.provider.label(), ai.effective_model()))
    }
}

enum ProviderError {
    Retryable {
        status: u16,
        retry_after: Option<u64>,
        message: String,
    },
    Fatal(String),
}

fn check_http_status(status: u16, retry_after: Option<u64>, body: &str, provider: &str) -> std::result::Result<(), ProviderError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let detail = extract_api_error(body).unwrap_or_else(|| truncate(body, 240));
    let message = format!("{provider} API error (HTTP {status}): {detail}");
    if matches!(status, 429 | 500 | 502 | 503 | 504 | 529) {
        Err(ProviderError::Retryable { status, retry_after, message })
    } else {
        Err(ProviderError::Fatal(message))
    }
}

fn retry_after_secs(resp: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s <= 120)
}

fn extract_api_error(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v["error"]["message"]
        .as_str()
        .or_else(|| v["message"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn truncate(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max).collect();
        format!("{head}…")
    }
}

fn gemini_request_body(system: &str, user: &str, schema: Option<&Value>) -> Value {
    let mut gen_cfg = json!({
        "responseMimeType": "application/json",
        "temperature": 0.2
    });
    if let Some(s) = schema {
        gen_cfg["responseSchema"] = s.clone();
    }
    json!({
        "systemInstruction": {
            "parts": [{ "text": system }]
        },
        "contents": [{
            "role": "user",
            "parts": [{ "text": user }]
        }],
        "generationConfig": gen_cfg
    })
}

fn extract_gemini_text(v: &Value) -> Result<String> {
    let parts = v["candidates"][0]["content"]["parts"]
        .as_array()
        .ok_or_else(|| {
            let reason = v["candidates"][0]["finishReason"].as_str().unwrap_or("unknown");
            anyhow!("Gemini returned no content parts (finishReason: {reason})")
        })?;
    let mut out = String::new();
    for p in parts {
        if p["thought"].as_bool() == Some(true) {
            continue;
        }
        if let Some(t) = p["text"].as_str() {
            out.push_str(t);
        }
    }
    if out.trim().is_empty() {
        bail!("Gemini returned an empty response");
    }
    Ok(out)
}

fn gemini_generate(
    agent: &Agent,
    ai: &AiPrefs,
    system: &str,
    user: &str,
    schema: Option<&Value>,
) -> std::result::Result<String, ProviderError> {
    let model = ai.effective_model().trim_start_matches("models/");
    let url = format!("{GEMINI_BASE}/models/{model}:generateContent");
    let body = gemini_request_body(system, user, schema);
    let mut resp = agent
        .post(&url)
        .header("x-goog-api-key", ai.api_key.trim())
        .send_json(&body)
        .map_err(|e| ProviderError::Retryable { status: 0, retry_after: Some(4), message: format!("Gemini request failed: {e}") })?;
    let status = resp.status().as_u16();
    let retry = retry_after_secs(&resp);
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    check_http_status(status, retry, &text, "Gemini")?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| ProviderError::Fatal(format!("invalid Gemini JSON envelope: {e}")))?;
    extract_gemini_text(&v).map_err(|e| ProviderError::Fatal(format!("{e:#}")))
}

fn anthropic_generate(agent: &Agent, ai: &AiPrefs, system: &str, user: &str) -> std::result::Result<String, ProviderError> {
    let body = json!({
        "model": ai.effective_model(),
        "max_tokens": 8192,
        "temperature": 0.2,
        "system": [{
            "type": "text",
            "text": system,
            "cache_control": { "type": "ephemeral" }
        }],
        "messages": [{
            "role": "user",
            "content": user
        }]
    });
    let mut resp = agent
        .post(ANTHROPIC_URL)
        .header("x-api-key", ai.api_key.trim())
        .header("anthropic-version", "2023-06-01")
        .send_json(&body)
        .map_err(|e| ProviderError::Retryable { status: 0, retry_after: Some(4), message: format!("Anthropic request failed: {e}") })?;
    let status = resp.status().as_u16();
    let retry = retry_after_secs(&resp);
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    check_http_status(status, retry, &text, "Anthropic")?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| ProviderError::Fatal(format!("invalid Anthropic JSON envelope: {e}")))?;
    let mut out = String::new();
    if let Some(arr) = v["content"].as_array() {
        for block in arr {
            if block["type"].as_str() == Some("text") {
                if let Some(t) = block["text"].as_str() {
                    out.push_str(t);
                }
            }
        }
    }
    if out.trim().is_empty() {
        return Err(ProviderError::Fatal("Anthropic returned an empty response".into()));
    }
    Ok(out)
}

fn openai_generate(agent: &Agent, ai: &AiPrefs, system: &str, user: &str) -> std::result::Result<String, ProviderError> {
    let url = format!("{}/chat/completions", ai.effective_base_url());
    let body = json!({
        "model": ai.effective_model(),
        "temperature": 0.2,
        "response_format": { "type": "json_object" },
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ]
    });
    let mut req = agent.post(&url);
    if !ai.api_key.trim().is_empty() {
        req = req.header("Authorization", &format!("Bearer {}", ai.api_key.trim()));
    }
    let mut resp = req
        .send_json(&body)
        .map_err(|e| ProviderError::Retryable { status: 0, retry_after: Some(4), message: format!("OpenAI-compatible request failed: {e}") })?;
    let status = resp.status().as_u16();
    let retry = retry_after_secs(&resp);
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    check_http_status(status, retry, &text, "OpenAI-compatible")?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| ProviderError::Fatal(format!("invalid OpenAI JSON envelope: {e}")))?;
    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ProviderError::Fatal("OpenAI-compatible response contained no message content".into()))?;
    if content.trim().is_empty() {
        return Err(ProviderError::Fatal("OpenAI-compatible response was empty".into()));
    }
    Ok(content)
}

// ---------------------------------------------------------------- Gemini Batch API (50% off, inline)

/// Persisted state for an in-flight Gemini Batch API job (`<config>/ai-enrich/batch.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BatchJobRecord {
    pub name: String,
    pub model: String,
    pub created: String,
    pub chunk_count: usize,
    pub album_count: usize,
    pub song_count: usize,
    #[serde(default)]
    pub album_ids: Vec<String>,
    #[serde(default)]
    pub state: String,
}

impl BatchJobRecord {
    pub fn file(config_dir: &Path) -> PathBuf {
        PendingStore::dir(config_dir).join("batch.json")
    }

    pub fn load(config_dir: &Path) -> Option<Self> {
        std::fs::read(Self::file(config_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        let f = Self::file(config_dir);
        std::fs::create_dir_all(f.parent().unwrap())?;
        let tmp = f.with_extension("json.part");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &f)?;
        Ok(())
    }

    pub fn clear(config_dir: &Path) {
        let _ = std::fs::remove_file(Self::file(config_dir));
    }
}

#[derive(Debug, Clone)]
pub struct BatchPollResult {
    pub name: String,
    pub state: String,
    pub done: bool,
    pub succeeded: bool,
    pub total_requests: Option<u64>,
    pub completed_requests: Option<u64>,
    pub failed_requests: Option<u64>,
    /// Text responses for each chunk when `done && succeeded`.
    pub responses: Vec<Result<String, String>>,
    pub error: Option<String>,
}

/// Submits an inline Gemini Batch API job containing one `generateContent`
/// request per album chunk (50% discount; requires a paid Gemini API key).
pub fn gemini_submit_batch(
    ai: &AiPrefs,
    system: &str,
    user_chunks: &[String],
    album_ids: Vec<String>,
    song_count: usize,
    schema: Option<&Value>,
) -> Result<BatchJobRecord> {
    if ai.provider != AiProviderKind::Gemini {
        bail!("Batch API mode is currently supported for Google Gemini only");
    }
    if ai.api_key.trim().is_empty() {
        bail!("set a Gemini API key in Settings → AI Enrichment first");
    }
    if user_chunks.is_empty() {
        bail!("nothing to submit in batch");
    }
    let model = ai.effective_model().trim_start_matches("models/");
    let url = format!("{GEMINI_BASE}/models/{model}:batchGenerateContent");
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();

    let requests: Vec<Value> = user_chunks
        .iter()
        .enumerate()
        .map(|(i, user)| {
            json!({
                "request": gemini_request_body(system, user, schema),
                "metadata": { "key": format!("chunk-{i}") }
            })
        })
        .collect();
    let payload = json!({
        "batch": {
            "display_name": format!("localbeat-enrich-{stamp}"),
            "input_config": {
                "requests": {
                    "requests": requests
                }
            }
        }
    });

    // Guard against Gemini's 20 MB inline payload cap.
    let approx_bytes = serde_json::to_vec(&payload)?.len();
    if approx_bytes > 18 * 1024 * 1024 {
        bail!(
            "batch payload is {:.1} MB (over Gemini's 20 MB inline limit); use --limit to split into smaller batch jobs",
            approx_bytes as f64 / (1024.0 * 1024.0)
        );
    }

    let agent = ai_agent();
    let mut resp = agent
        .post(&url)
        .header("x-goog-api-key", ai.api_key.trim())
        .send_json(&payload)
        .context("submitting Gemini batch job")?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        let detail = extract_api_error(&text).unwrap_or_else(|| truncate(&text, 300));
        bail!("Gemini Batch submit failed (HTTP {status}): {detail}");
    }
    let v: Value = serde_json::from_str(&text).context("parsing Gemini batch response")?;
    let name = v["name"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Gemini batch response missing job `name`: {}", truncate(&text, 200)))?;
    let state = v["metadata"]["state"]
        .as_str()
        .unwrap_or("JOB_STATE_PENDING")
        .to_string();
    Ok(BatchJobRecord {
        name,
        model: model.to_string(),
        created: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        chunk_count: user_chunks.len(),
        album_count: album_ids.len(),
        song_count,
        album_ids,
        state,
    })
}

/// Polls a Gemini Batch API job and extracts inline chunk responses once finished.
pub fn gemini_poll_batch(ai: &AiPrefs, job_name: &str) -> Result<BatchPollResult> {
    if ai.provider != AiProviderKind::Gemini {
        bail!("Batch API polling requires Google Gemini");
    }
    if ai.api_key.trim().is_empty() {
        bail!("set a Gemini API key in Settings → AI Enrichment first");
    }
    let clean_name = job_name.trim_start_matches('/');
    let url = format!("{GEMINI_BASE}/{clean_name}");
    let agent = ai_agent();
    let mut resp = agent
        .get(&url)
        .header("x-goog-api-key", ai.api_key.trim())
        .call()
        .context("polling Gemini batch job")?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        let detail = extract_api_error(&text).unwrap_or_else(|| truncate(&text, 300));
        bail!("Gemini Batch status failed (HTTP {status}): {detail}");
    }
    let v: Value = serde_json::from_str(&text).context("parsing Gemini batch status JSON")?;
    Ok(parse_gemini_batch_status(&v, clean_name))
}

fn parse_gemini_batch_status(v: &Value, fallback_name: &str) -> BatchPollResult {
    let name = v["name"].as_str().unwrap_or(fallback_name).to_string();
    let state = v["metadata"]["state"]
        .as_str()
        .or_else(|| v["state"].as_str())
        .unwrap_or(if v["done"].as_bool() == Some(true) { "JOB_STATE_SUCCEEDED" } else { "JOB_STATE_RUNNING" })
        .to_string();
    let done = v["done"].as_bool().unwrap_or_else(|| {
        matches!(
            state.as_str(),
            "JOB_STATE_SUCCEEDED" | "JOB_STATE_FAILED" | "JOB_STATE_CANCELLED" | "JOB_STATE_EXPIRED" | "BATCH_STATE_SUCCEEDED" | "BATCH_STATE_FAILED" | "BATCH_STATE_CANCELLED"
        )
    });
    let succeeded = matches!(state.as_str(), "JOB_STATE_SUCCEEDED" | "BATCH_STATE_SUCCEEDED")
        || (done && v["error"].is_null() && !state.contains("FAILED") && !state.contains("CANCELLED") && !state.contains("EXPIRED"));

    let stats = &v["metadata"]["batchStats"];
    let num = |k: &str| {
        stats[k]
            .as_u64()
            .or_else(|| stats[k].as_str().and_then(|s| s.parse::<u64>().ok()))
    };
    let total_requests = num("requestCount");
    let completed_requests = num("successfulRequestCount");
    let failed_requests = num("failedRequestCount");
    let error = v["error"]["message"].as_str().map(str::to_string);

    let mut responses = Vec::new();
    let arr = v["response"]["inlinedResponses"]["inlinedResponses"]
        .as_array()
        .or_else(|| v["response"]["inlinedResponses"].as_array())
        .or_else(|| v["dest"]["inlinedResponses"]["inlinedResponses"].as_array())
        .or_else(|| v["dest"]["inlinedResponses"].as_array());
    if let Some(items) = arr {
        for item in items {
            if !item["error"].is_null() {
                let msg = item["error"]["message"]
                    .as_str()
                    .unwrap_or("batch item failed")
                    .to_string();
                responses.push(Err(msg));
            } else {
                let inner = if item.get("response").is_some() { &item["response"] } else { item };
                match extract_gemini_text(inner) {
                    Ok(t) => responses.push(Ok(t)),
                    Err(e) => responses.push(Err(format!("{e:#}"))),
                }
            }
        }
    }

    BatchPollResult {
        name,
        state,
        done,
        succeeded,
        total_requests,
        completed_requests,
        failed_requests,
        responses,
        error,
    }
}

// ---------------------------------------------------------------- cost estimator

#[derive(Debug, Clone, Copy)]
pub struct CostEstimate {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_usd: Option<f64>,
}

/// Rough token and cost estimate for `albums` / `songs` using the configured model.
pub fn estimate_cost(ai: &AiPrefs, albums: usize, songs: usize, chunks: usize, batch: bool) -> CostEstimate {
    // ~750 tokens static system prompt per chunk + ~25/album + ~20/song input; ~55 tokens/song output.
    let input_tokens = (chunks as u64) * 750 + (albums as u64) * 25 + (songs as u64) * 20;
    let output_tokens = (songs as u64) * 55;
    let m = ai.effective_model().to_ascii_lowercase();
    // Standard paid rates ($ per 1M input, $ per 1M output).
    let rates: Option<(f64, f64)> = if m.contains("gemini-2.5-flash-lite") {
        Some((0.10, 0.40))
    } else if m.contains("gemini-3.1-flash-lite") {
        Some((0.25, 1.50))
    } else if m.contains("gemini-3.5-flash-lite") || m.contains("gemini-2.5-flash") {
        Some((0.30, 2.50))
    } else if m.contains("gemini-3.5-flash") || m.contains("gemini-3.8-flash") || m.contains("gemini-3.6-flash") {
        Some((0.75, 3.75))
    } else if m.contains("haiku-5") {
        Some((0.10, 0.50))
    } else if m.contains("haiku") {
        Some((1.00, 5.00))
    } else if m.contains("sonnet-5") {
        Some((2.00, 10.00))
    } else if m.contains("sonnet") {
        Some((3.00, 15.00))
    } else if m.contains("gpt-4o-mini") {
        Some((0.15, 0.60))
    } else if m.contains("gpt-5-mini") {
        Some((0.25, 2.00))
    } else {
        None
    };
    let mult = if batch { 0.5 } else { 1.0 };
    let estimated_usd = rates.map(|(in_r, out_r)| {
        ((input_tokens as f64 / 1_000_000.0) * in_r + (output_tokens as f64 / 1_000_000.0) * out_r) * mult
    });
    CostEstimate { input_tokens, output_tokens, estimated_usd }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_gemini_text_skipping_thought_parts() {
        let v = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "thinking..." },
                        { "text": "{\"albums\": []}" }
                    ]
                }
            }]
        });
        assert_eq!(extract_gemini_text(&v).unwrap(), "{\"albums\": []}");
    }

    #[test]
    fn parses_gemini_batch_poll_succeeded_and_errors() {
        let v = json!({
            "name": "batches/xyz",
            "done": true,
            "metadata": {
                "state": "JOB_STATE_SUCCEEDED",
                "batchStats": {
                    "requestCount": "2",
                    "successfulRequestCount": "1",
                    "failedRequestCount": "1"
                }
            },
            "response": {
                "inlinedResponses": {
                    "inlinedResponses": [
                        {
                            "response": {
                                "candidates": [{ "content": { "parts": [{ "text": "{\"albums\":[]}" }] } }]
                            }
                        },
                        {
                            "error": { "message": "rate limit" }
                        }
                    ]
                }
            }
        });
        let p = parse_gemini_batch_status(&v, "batches/xyz");
        assert!(p.done && p.succeeded);
        assert_eq!(p.total_requests, Some(2));
        assert_eq!(p.completed_requests, Some(1));
        assert_eq!(p.failed_requests, Some(1));
        assert_eq!(p.responses.len(), 2);
        assert_eq!(p.responses[0].as_deref(), Ok("{\"albums\":[]}"));
        assert_eq!(p.responses[1].as_deref().map_err(String::as_str), Err("rate limit"));
    }

    #[test]
    fn cost_estimate_reflects_batch_discount() {
        let ai = AiPrefs {
            provider: AiProviderKind::Gemini,
            model: "gemini-2.5-flash-lite".into(),
            ..Default::default()
        };
        let live = estimate_cost(&ai, 450, 5000, 150, false);
        let batch = estimate_cost(&ai, 450, 5000, 150, true);
        let l = live.estimated_usd.unwrap();
        let b = batch.estimated_usd.unwrap();
        assert!((b - l * 0.5).abs() < 1e-9);
        assert!(b > 0.05 && b < 0.25, "expected pennies for 5000 songs on 2.5 flash-lite batch, got {b}");
    }

    #[test]
    fn gemini_schema_constrains_taxonomy_enums() {
        let tax = Taxonomy::default_v2();
        let schema = gemini_taxonomy_schema(&tax);
        let album_props = &schema["properties"]["albums"]["items"]["properties"];
        let broad_enum = album_props["broad_genre"]["enum"].as_array().unwrap();
        assert!(broad_enum.iter().any(|v| v == "Alternative & Indie"));
        let sub_enum = album_props["subgenres"]["items"]["enum"].as_array().unwrap();
        assert!(sub_enum.iter().any(|v| v == "Jangle Pop"));
        assert!(!sub_enum.iter().any(|v| v == "Acoustic"), "Acoustic is a Mood, not a Subgenre");
        let song_props = &album_props["songs"]["items"]["properties"];
        let occ_enum = song_props["occasions"]["items"]["enum"].as_array().unwrap();
        assert!(occ_enum.iter().any(|v| v == "Children's Gathering"));
    }
}
