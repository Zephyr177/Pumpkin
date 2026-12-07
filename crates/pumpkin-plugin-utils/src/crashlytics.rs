//! Crashlytics reporting, automatic panic hook capture, and offline crash queue management.

use crate::{
    http::{HttpClient, HttpError},
    models::{
        CrashBacktraceFrame, CrashReportPayload, CrashReportResponse, DEFAULT_MARKETPLACE_URL,
        DEFAULT_TELEMETRY_URL, PumpkinMetadata, RuntimeEnvironment,
    },
};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, Once, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tracing::{debug, warn};

/// Minimum cooldown in seconds between transmitting reports for the same plugin installation.
pub const CRASH_REPORT_COOLDOWN_SECS: u64 = 30;

/// Filename used to persist the plugin's Crashlytics Ed25519 identity key inside its data folder.
pub const CRASHLYTICS_IDENTITY_KEY_FILE: &str = "crashlytics_identity.key";

/// Filename used to persist an unsent crash report if the network is unreachable or the guest aborts.
pub const PENDING_CRASH_FILE: &str = "pending_crash.json";

/// Maximum serialized size accepted for a queued crash report.
pub const MAX_PENDING_CRASH_BYTES: usize = 1_048_576;

/// Errors that can occur when building or transmitting a Crashlytics report.
#[derive(Debug, Error)]
pub enum CrashlyticsError {
    /// `pumpkin_plugin_utils::init(context)` has not been called yet.
    #[error(
        "Plugin-utils has not been initialized (call pumpkin_plugin_utils::init(context) first)"
    )]
    NotInitialized,
    /// The plugin metadata is missing the marketplace Ed25519 signature proof.
    #[error("Plugin metadata is missing the marketplace Ed25519 signature proof")]
    MissingSignatureProof,
    /// HTTP communication error with the marketplace crash ingestion endpoint.
    #[error("Failed to transmit crash report: {0}")]
    Http(#[from] HttpError),
    /// JSON serialization or deserialization error.
    #[error("Failed to serialize or parse crash report JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Local storage I/O error.
    #[error("I/O error accessing crashlytics storage: {0}")]
    Io(#[from] std::io::Error),
    /// A queued crash report exceeds the maximum accepted file size.
    #[error("Pending crash report exceeds the {MAX_PENDING_CRASH_BYTES}-byte size limit")]
    PendingCrashTooLarge,
    /// A serialized crash payload exceeds the maximum accepted size.
    #[error("Crash report payload exceeds the {MAX_PENDING_CRASH_BYTES}-byte size limit")]
    PayloadTooLarge,
    /// A crash endpoint URL exceeds the maximum supported size.
    #[error("Crash endpoint URL exceeds the {MAX_METADATA_URL_LEN}-character size limit")]
    EndpointTooLarge,
}

const MAX_PENDING_FINGERPRINTS: usize = 4_096;

const MAX_METADATA_FIELD_LEN: usize = 512;
const MAX_METADATA_URL_LEN: usize = 2_048;
const MAX_ENVIRONMENT_FIELD_LEN: usize = 256;

fn bounded_owned(input: &str, max_len: usize) -> String {
    bounded_prefix(input, max_len).to_owned()
}

fn bounded_optional(input: &Option<String>, max_len: usize) -> Option<String> {
    input.as_deref().map(|value| bounded_owned(value, max_len))
}

fn bounded_metadata(metadata: &PumpkinMetadata) -> PumpkinMetadata {
    PumpkinMetadata {
        marketplace_url: bounded_owned(&metadata.marketplace_url, MAX_METADATA_URL_LEN),
        plugin_id: metadata.plugin_id,
        plugin_name: bounded_owned(&metadata.plugin_name, MAX_METADATA_FIELD_LEN),
        version: bounded_owned(&metadata.version, MAX_METADATA_FIELD_LEN),
        dev_id: metadata.dev_id,
        dev_name: bounded_owned(&metadata.dev_name, MAX_METADATA_FIELD_LEN),
        is_paid: metadata.is_paid,
        user_id: metadata.user_id,
        license_key: bounded_optional(&metadata.license_key, MAX_METADATA_FIELD_LEN),
        issued_at: metadata.issued_at.split_once('#').map_or_else(
            || bounded_owned(&metadata.issued_at, MAX_METADATA_FIELD_LEN),
            |(issued, signature)| {
                format!(
                    "{}#{}",
                    bounded_prefix(issued, MAX_METADATA_FIELD_LEN),
                    bounded_prefix(signature, MAX_METADATA_FIELD_LEN),
                )
            },
        ),
        wasm_signature_hex: bounded_optional(&metadata.wasm_signature_hex, MAX_METADATA_FIELD_LEN),
    }
}

fn bounded_environment(env: &RuntimeEnvironment) -> RuntimeEnvironment {
    RuntimeEnvironment {
        server_type: bounded_owned(&env.server_type, MAX_ENVIRONMENT_FIELD_LEN),
        server_version: bounded_owned(&env.server_version, MAX_ENVIRONMENT_FIELD_LEN),
        minecraft_version: bounded_optional(&env.minecraft_version, MAX_ENVIRONMENT_FIELD_LEN),
        os: bounded_optional(&env.os, MAX_ENVIRONMENT_FIELD_LEN),
        arch: bounded_optional(&env.arch, MAX_ENVIRONMENT_FIELD_LEN),
    }
}

fn read_pending_crash(path: &Path) -> Result<Vec<u8>, CrashlyticsError> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((MAX_PENDING_CRASH_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PENDING_CRASH_BYTES {
        return Err(CrashlyticsError::PendingCrashTooLarge);
    }
    Ok(bytes)
}

fn read_signing_key(path: &Path) -> Option<[u8; 32]> {
    let mut bytes = Vec::with_capacity(33);
    std::fs::File::open(path)
        .ok()?
        .take(33)
        .read_to_end(&mut bytes)
        .ok()?;
    bytes.try_into().ok()
}

struct BoundedPayloadWriter {
    bytes: Vec<u8>,
    oversized: bool,
}

impl std::io::Write for BoundedPayloadWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_PENDING_CRASH_BYTES.saturating_sub(self.bytes.len()) {
            self.oversized = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "crash payload exceeds the configured size limit",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialize_crash_payload(payload: &CrashReportPayload) -> Result<Vec<u8>, CrashlyticsError> {
    let mut writer = BoundedPayloadWriter {
        bytes: Vec::new(),
        oversized: false,
    };
    let result = serde_json::to_writer(&mut writer, payload);
    if writer.oversized {
        return Err(CrashlyticsError::PayloadTooLarge);
    }
    result?;
    Ok(writer.bytes)
}

#[derive(Default)]
struct CrashThrottleState {
    last_sent_timestamp: u64,
    pending_counts: HashMap<String, PendingCrashCount>,
}

#[derive(Clone, Copy)]
struct PendingCrashCount {
    count: u32,
    last_seen_timestamp: u64,
}

impl CrashThrottleState {
    fn expire_pending_counts(&mut self, now: u64) {
        self.pending_counts.retain(|_, pending| {
            now.saturating_sub(pending.last_seen_timestamp) < CRASH_REPORT_COOLDOWN_SECS
        });
    }

    fn increment_pending_count(&mut self, fingerprint: String, now: u64) {
        if let Some(pending) = self.pending_counts.get_mut(&fingerprint) {
            pending.count = pending.count.saturating_add(1).min(25);
            pending.last_seen_timestamp = now;
            return;
        }

        if self.pending_counts.len() == MAX_PENDING_FINGERPRINTS
            && let Some(oldest_fingerprint) = self
                .pending_counts
                .iter()
                .min_by_key(|(_, pending)| pending.last_seen_timestamp)
                .map(|(fingerprint, _)| fingerprint.clone())
        {
            self.pending_counts.remove(&oldest_fingerprint);
        }

        self.pending_counts.insert(
            fingerprint,
            PendingCrashCount {
                count: 1,
                last_seen_timestamp: now,
            },
        );
    }
}

static THROTTLE_STATE: OnceLock<Mutex<CrashThrottleState>> = OnceLock::new();
static ACTIVE_ENTRY_HOOK: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static PANIC_HOOK_ONCE: Once = Once::new();

fn throttle_state() -> &'static Mutex<CrashThrottleState> {
    THROTTLE_STATE.get_or_init(|| Mutex::new(CrashThrottleState::default()))
}

fn active_entry_hook_slot() -> &'static Mutex<Option<String>> {
    ACTIVE_ENTRY_HOOK.get_or_init(|| Mutex::new(None))
}

/// Sanitizes and bounds a hook before it is retained.
fn bounded_crash_context(hook: &str) -> Option<String> {
    let hook = scrub_crash_pii(hook, MAX_CRASH_CONTEXT_LEN);
    let hook = hook.trim();
    (!hook.is_empty()).then(|| hook.to_owned())
}

/// Sets the active execution context hook attached to subsequent crash reports.
pub fn set_crash_context(entry_hook: Option<&str>) {
    if let Ok(mut guard) = active_entry_hook_slot().lock() {
        *guard = entry_hook.and_then(bounded_crash_context);
    }
}

/// Returns the currently active execution context hook, if set.
#[must_use]
pub fn get_crash_context() -> Option<String> {
    active_entry_hook_slot()
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// Executes a closure `f` with `entry_hook` set as the active Crashlytics execution context,
/// restoring the previous context when `f` completes.
pub fn with_crash_context<F, R>(entry_hook: &str, f: F) -> R
where
    F: FnOnce() -> R,
{
    let prev = get_crash_context();
    set_crash_context(Some(entry_hook));
    let result = f();
    set_crash_context(prev.as_deref());
    result
}

fn looks_like_ipv4(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
}

const MAX_CRASH_CONTEXT_LEN: usize = 128;

fn bounded_prefix(input: &str, max_len: usize) -> &str {
    input
        .char_indices()
        .nth(max_len)
        .map_or(input, |(byte_index, _)| &input[..byte_index])
}

fn marketplace_url_exceeds_limit(marketplace_url: &str) -> bool {
    marketplace_url.chars().nth(MAX_METADATA_URL_LEN).is_some()
}

const MAX_CRASH_TRAP_CODE_LEN: usize = 128;

fn bounded_trap_code(trap_code: &str) -> String {
    trap_code.chars().take(MAX_CRASH_TRAP_CODE_LEN).collect()
}

const MAX_CRASH_LOCATION_LEN: usize = 160;
const MAX_CRASH_LOCATION_FILE_LEN: usize = 96;

fn bounded_crash_location(file: &str, line: u32, column: u32) -> String {
    format!(
        "{}:{line}:{column}",
        bounded_prefix(file, MAX_CRASH_LOCATION_FILE_LEN)
    )
}

const MAX_CRASH_BACKTRACE_FRAMES: usize = 64;
const MAX_CRASH_BACKTRACE_NAME_LEN: usize = 256;

fn truncate_string_chars(value: &mut String, max_len: usize) {
    if let Some((byte_index, _)) = value.char_indices().nth(max_len) {
        value.truncate(byte_index);
    }
    if value.capacity() > max_len.saturating_mul(4) {
        value.shrink_to_fit();
    }
}

fn bound_backtrace(
    mut backtrace: Option<Vec<CrashBacktraceFrame>>,
) -> Option<Vec<CrashBacktraceFrame>> {
    if let Some(frames) = &mut backtrace {
        frames.truncate(MAX_CRASH_BACKTRACE_FRAMES);
        frames.shrink_to(MAX_CRASH_BACKTRACE_FRAMES);
        for frame in frames {
            if let Some(name) = &mut frame.func_name {
                truncate_string_chars(name, MAX_CRASH_BACKTRACE_NAME_LEN);
            }
            if let Some(name) = &mut frame.module_name {
                truncate_string_chars(name, MAX_CRASH_BACKTRACE_NAME_LEN);
            }
        }
    }
    backtrace
}

/// Scrubs sensitive tokens, license keys, IPv4 addresses, and email addresses from crash messages
/// before they leave the plugin sandbox.
#[must_use]
pub fn scrub_crash_pii(input: &str, max_len: usize) -> String {
    let mut input_prefix: String = input.chars().take(max_len).collect();
    if input.chars().nth(max_len).is_some() {
        if let Some(last_whitespace) = input_prefix.rfind(char::is_whitespace) {
            input_prefix.truncate(last_whitespace);
        } else {
            input_prefix.clear();
        }
    }
    let clean_chars: String = input_prefix
        .chars()
        .filter(|c| (!c.is_control() || *c == ' ') && *c != '<' && *c != '>')
        .collect();

    let mut out_words = Vec::new();
    for word in clean_chars.split_whitespace() {
        let stripped = word.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\''
            )
        });
        let upper = stripped.to_ascii_uppercase();

        if upper.starts_with("PPPP-") && stripped.len() >= 19 {
            out_words.push("[REDACTED_LICENSE]".to_string());
        } else if stripped.starts_with("pmk_") && stripped.len() >= 12 {
            out_words.push("[REDACTED_API_KEY]".to_string());
        } else if stripped.starts_with("eyJ") && stripped.len() >= 24 && stripped.contains('.') {
            out_words.push("[REDACTED_TOKEN]".to_string());
        } else if looks_like_ipv4(stripped) {
            out_words.push("[REDACTED_IP]".to_string());
        } else if stripped.contains('@')
            && !stripped.starts_with("pumpkin:")
            && !stripped.starts_with("wasi:")
            && stripped.split_once('@').is_some_and(|(l, r)| {
                !l.is_empty()
                    && r.contains('.')
                    && !r.starts_with(['0', '1', '2', '3', '4', '5', '6', '7', '8', '9'])
            })
        {
            out_words.push("[REDACTED_EMAIL]".to_string());
        } else {
            out_words.push(word.to_string());
        }
    }

    let joined = out_words.join(" ");
    joined.chars().take(max_len).collect()
}

/// Computes the signed telemetry payload layout `{timestamp}.{body_bytes}` and signs it with
/// the given Ed25519 `SigningKey`, returning `(public_key_hex, signature_hex)`.
#[must_use]
pub fn sign_telemetry_payload(
    signing_key: &SigningKey,
    timestamp_str: &str,
    body_bytes: &[u8],
) -> (String, String) {
    let mut signed_data = Vec::with_capacity(timestamp_str.len() + 1 + body_bytes.len());
    signed_data.extend_from_slice(timestamp_str.as_bytes());
    signed_data.push(b'.');
    signed_data.extend_from_slice(body_bytes);

    let signature = signing_key.sign(&signed_data);
    let pubkey_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let sig_hex = hex::encode(signature.to_bytes());
    (pubkey_hex, sig_hex)
}

/// Manages Crashlytics identity keys, local deduplication batching, offline crash persistence,
/// and signed crash report transmission to Pumpkin Marketplace.
pub struct CrashReporter {
    data_folder: PathBuf,
    http_client: HttpClient,
}

impl CrashReporter {
    /// Creates a new `CrashReporter` using the given plugin data folder.
    #[must_use]
    pub fn new(data_folder: impl AsRef<Path>) -> Self {
        Self {
            data_folder: data_folder.as_ref().to_path_buf(),
            http_client: HttpClient::default(),
        }
    }

    fn key_path(&self) -> PathBuf {
        self.data_folder.join(CRASHLYTICS_IDENTITY_KEY_FILE)
    }

    fn pending_crash_path(&self) -> PathBuf {
        self.data_folder.join(PENDING_CRASH_FILE)
    }

    fn current_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs()
    }

    /// Loads the persisted 32-byte Ed25519 identity key from `data/crashlytics_identity.key`,
    /// or derives and persists a deterministic installation key if the file does not exist yet.
    #[must_use]
    pub fn load_or_derive_signing_key(&self, metadata: &PumpkinMetadata) -> SigningKey {
        let path = self.key_path();
        if let Some(seed) = read_signing_key(&path) {
            return SigningKey::from_bytes(&seed);
        }

        // Derive a stable installation seed from the plugin data folder + issued metadata
        // mixed with system time if creating a brand-new persisted key file.
        let mut hasher = Sha256::new();
        hasher.update(b"pumpkin_crashlytics_identity_v1:");
        hasher.update(self.data_folder.to_string_lossy().as_bytes());
        hasher.update(b":");
        hasher.update(metadata.plugin_id.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(metadata.user_id.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(metadata.issued_at.as_bytes());

        let mut seed = [0u8; 32];
        seed.copy_from_slice(&hasher.finalize());

        if std::fs::create_dir_all(&self.data_folder).is_ok() {
            let _ = std::fs::write(&path, seed);
        }

        SigningKey::from_bytes(&seed)
    }

    /// Persists a crash payload to `pending_crash.json` in case the network request fails or
    /// the guest aborts immediately after a panic.
    pub fn write_pending_crash(&self, payload: &CrashReportPayload) {
        if let Ok(bytes) = serialize_crash_payload(payload)
            && std::fs::create_dir_all(&self.data_folder).is_ok()
        {
            let _ = std::fs::write(self.pending_crash_path(), bytes);
        }
    }

    /// Removes `pending_crash.json` after a crash report is successfully delivered.
    pub fn clear_pending_crash(&self) {
        let path = self.pending_crash_path();
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Flushes any previously queued `pending_crash.json` from disk to the marketplace.
    ///
    /// # Errors
    ///
    /// Returns `CrashlyticsError` if sending the queued report fails.
    pub fn flush_pending_crash(
        &self,
        metadata: &PumpkinMetadata,
    ) -> Result<Option<CrashReportResponse>, CrashlyticsError> {
        let path = self.pending_crash_path();
        if !path.exists() {
            return Ok(None);
        }
        let bytes = read_pending_crash(&path)?;
        let payload: CrashReportPayload = serde_json::from_slice(&bytes)?;
        let resp = self.send_payload(metadata, &payload)?;
        self.clear_pending_crash();
        Ok(Some(resp))
    }

    /// Resolves the crash ingestion URL, routing official Marketplace plugins to the isolated
    /// `https://telemetry.pumpkinmc.org/v1/crash` endpoint while preserving custom/local URLs.
    #[must_use]
    pub fn resolve_crash_endpoint(marketplace_url: &str) -> String {
        let base = marketplace_url.trim_end_matches('/');
        if base.is_empty() || base.eq_ignore_ascii_case(DEFAULT_MARKETPLACE_URL) {
            format!("{DEFAULT_TELEMETRY_URL}/v1/crash")
        } else {
            format!("{base}/v1/crash")
        }
    }

    /// Signs and transmits a `CrashReportPayload` to the telemetry crash endpoint (`POST /v1/crash`).
    ///
    /// # Errors
    ///
    /// Returns `CrashlyticsError` if the metadata has no marketplace signature or the HTTP call fails.
    pub fn send_payload(
        &self,
        metadata: &PumpkinMetadata,
        payload: &CrashReportPayload,
    ) -> Result<CrashReportResponse, CrashlyticsError> {
        if marketplace_url_exceeds_limit(&metadata.marketplace_url) {
            return Err(CrashlyticsError::EndpointTooLarge);
        }
        let has_sig = payload
            .wasm_signature_hex
            .as_deref()
            .or(metadata.wasm_signature_hex.as_deref())
            .is_some_and(|s| !s.trim().is_empty())
            || metadata.issued_at.contains('#');

        if !has_sig {
            return Err(CrashlyticsError::MissingSignatureProof);
        }

        let signing_key = self.load_or_derive_signing_key(metadata);
        let json_bytes = serialize_crash_payload(payload)?;
        let timestamp_str = Self::current_timestamp().to_string();
        let (pubkey_hex, sig_hex) =
            sign_telemetry_payload(&signing_key, &timestamp_str, &json_bytes);

        let url = Self::resolve_crash_endpoint(&metadata.marketplace_url);
        debug!(
            "Transmitting plugin crash report for '{}' v{} to {}",
            metadata.plugin_name, metadata.version, url
        );

        let response_str = self.http_client.post_signed_telemetry(
            &url,
            &json_bytes,
            &pubkey_hex,
            &sig_hex,
            &timestamp_str,
        )?;
        let parsed: CrashReportResponse = serde_json::from_str(&response_str)?;
        Ok(parsed)
    }

    /// Builds, deduplicates/throttles, persists, and transmits a crash report.
    ///
    /// # Errors
    ///
    /// Returns `CrashlyticsError` if the report cannot be transmitted.
    #[allow(clippy::too_many_arguments)]
    pub fn report_crash(
        &self,
        metadata: &PumpkinMetadata,
        env: &RuntimeEnvironment,
        trap_code: &str,
        error_message: &str,
        location: Option<&str>,
        entry_hook: Option<&str>,
        backtrace: Option<Vec<CrashBacktraceFrame>>,
    ) -> Result<CrashReportResponse, CrashlyticsError> {
        if marketplace_url_exceeds_limit(&metadata.marketplace_url) {
            return Err(CrashlyticsError::EndpointTooLarge);
        }
        let backtrace = bound_backtrace(backtrace);
        let trap_code = bounded_trap_code(trap_code);
        let scrubbed_msg = scrub_crash_pii(error_message, 512);
        let scrubbed_loc = location
            .map(|l| scrub_crash_pii(l, MAX_CRASH_LOCATION_LEN))
            .filter(|l| !l.is_empty());
        let resolved_hook = entry_hook
            .map(|hook| scrub_crash_pii(hook, MAX_CRASH_CONTEXT_LEN))
            .or_else(get_crash_context)
            .filter(|hook| !hook.is_empty());

        let payload_metadata = bounded_metadata(metadata);
        let sig_hex = payload_metadata.wasm_signature_hex.clone().or_else(|| {
            payload_metadata
                .issued_at
                .split_once('#')
                .map(|(_, s)| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

        let dedup_key = format!(
            "{}:{}:{}:{}",
            trap_code,
            resolved_hook.as_deref().unwrap_or(""),
            scrubbed_loc.as_deref().unwrap_or(""),
            scrubbed_msg
        );

        let now = Self::current_timestamp();
        let mut batched_count = 1u32;

        if let Ok(mut guard) = throttle_state().lock() {
            guard.expire_pending_counts(now);
            if now.saturating_sub(guard.last_sent_timestamp) < CRASH_REPORT_COOLDOWN_SECS {
                guard.increment_pending_count(dedup_key, now);
                return Ok(CrashReportResponse {
                    status: "throttled_local".to_string(),
                    message: "Crash batched locally due to 30s per-server cooldown".to_string(),
                    fingerprint: None,
                    crash_group_id: None,
                });
            }
            if let Some(prev_count) = guard.pending_counts.remove(&dedup_key) {
                batched_count = batched_count.saturating_add(prev_count.count).clamp(1, 25);
            }
            guard.last_sent_timestamp = now;
        }

        let bounded_env = bounded_environment(env);
        let payload = CrashReportPayload {
            metadata: Some(payload_metadata),
            wasm_signature_hex: sig_hex,
            server_type: bounded_env.server_type,
            server_version: bounded_env.server_version,
            minecraft_version: bounded_env.minecraft_version,
            os: bounded_env.os,
            arch: bounded_env.arch,
            trap_code: trap_code.clone(),
            entry_hook: resolved_hook,
            error_message: if scrubbed_msg.is_empty() {
                format!("Wasmtime guest trap: {trap_code}")
            } else {
                scrubbed_msg
            },
            location: scrubbed_loc,
            backtrace,
            occurrence_count: Some(batched_count),
        };

        // Persist before attempting network transmission in case the guest terminates
        self.write_pending_crash(&payload);

        match self.send_payload(metadata, &payload) {
            Ok(resp) => {
                self.clear_pending_crash();
                Ok(resp)
            }
            Err(err) => {
                warn!("Crash report queued to disk after transmission error: {err}");
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_stale_unique_fingerprints_but_keeps_recent_batch_counts() {
        let mut state = CrashThrottleState::default();
        state.pending_counts.insert(
            "expired".to_string(),
            PendingCrashCount {
                count: 3,
                last_seen_timestamp: 100,
            },
        );
        state.pending_counts.insert(
            "recent".to_string(),
            PendingCrashCount {
                count: 4,
                last_seen_timestamp: 100 + CRASH_REPORT_COOLDOWN_SECS - 1,
            },
        );

        state.expire_pending_counts(100 + CRASH_REPORT_COOLDOWN_SECS);

        assert!(!state.pending_counts.contains_key("expired"));
        assert_eq!(
            state
                .pending_counts
                .get("recent")
                .map(|pending| pending.count),
            Some(4)
        );
    }

    #[test]
    fn pii_scrubbing_only_processes_a_bounded_complete_word_prefix() {
        let scrubbed = scrub_crash_pii(
            "safe user@example.com more text that must not be processed",
            22,
        );

        assert_eq!(scrubbed, "safe [REDACTED_EMAIL]");
        assert_eq!(scrub_crash_pii("safe pmk_12345678901234567890", 10), "safe");
        assert!(scrub_crash_pii("oversizedpmk_12345678901234567890", 10).is_empty());
    }

    #[test]
    fn trap_code_is_bounded_before_deduplication_and_payload_creation() {
        let trap_code =
            bounded_trap_code(&format!("{}suffix", "x".repeat(MAX_CRASH_TRAP_CODE_LEN)));

        assert_eq!(trap_code.len(), MAX_CRASH_TRAP_CODE_LEN);
        assert!(!trap_code.ends_with("suffix"));
    }

    #[test]
    fn bounds_backtrace_frame_count_and_name_lengths_in_place() {
        let oversized_name = "é".repeat(MAX_CRASH_BACKTRACE_NAME_LEN + 10);
        let backtrace = Some(
            (0..MAX_CRASH_BACKTRACE_FRAMES + 1)
                .map(|_| CrashBacktraceFrame {
                    func_index: None,
                    func_name: Some(oversized_name.clone()),
                    module_name: Some(oversized_name.clone()),
                    wasm_offset: None,
                })
                .collect(),
        );

        let bounded = bound_backtrace(backtrace).expect("backtrace was provided");

        assert_eq!(bounded.len(), MAX_CRASH_BACKTRACE_FRAMES);
        for frame in bounded {
            assert_eq!(
                frame.func_name.as_deref().map(|name| name.chars().count()),
                Some(MAX_CRASH_BACKTRACE_NAME_LEN)
            );
            assert_eq!(
                frame
                    .module_name
                    .as_deref()
                    .map(|name| name.chars().count()),
                Some(MAX_CRASH_BACKTRACE_NAME_LEN)
            );
        }
    }

    #[test]
    fn crash_context_and_direct_hooks_are_bounded_before_ownership() {
        let oversized_hook = "hook ".repeat(256);
        let stored_hook = bounded_crash_context(&oversized_hook)
            .expect("context should contain a complete prefix");
        assert!(stored_hook.chars().count() <= MAX_CRASH_CONTEXT_LEN);

        let direct_hook = scrub_crash_pii(&oversized_hook, MAX_CRASH_CONTEXT_LEN);
        assert!(direct_hook.chars().count() <= MAX_CRASH_CONTEXT_LEN);

        let boundary_secret = format!(
            "{} pmk_12345678901234567890",
            "h".repeat(MAX_CRASH_CONTEXT_LEN - 5)
        );
        assert!(
            !bounded_crash_context(&boundary_secret)
                .unwrap_or_default()
                .contains("pmk_")
        );
        assert!(!scrub_crash_pii(&boundary_secret, MAX_CRASH_CONTEXT_LEN).contains("pmk_"));
    }

    #[test]
    fn bounded_crash_location_keeps_line_and_column_with_long_file_names() {
        let location = bounded_crash_location(&"source/".repeat(100), 123, 45);
        let scrubbed = scrub_crash_pii(&location, MAX_CRASH_LOCATION_LEN);

        assert!(location.chars().count() <= MAX_CRASH_LOCATION_LEN);
        assert!(scrubbed.ends_with(":123:45"));
    }

    #[test]
    fn send_payload_rejects_oversized_marketplace_urls() {
        let metadata = PumpkinMetadata {
            marketplace_url: "x".repeat(MAX_METADATA_URL_LEN + 1),
            plugin_id: 1,
            plugin_name: String::new(),
            version: String::new(),
            dev_id: 1,
            dev_name: String::new(),
            is_paid: false,
            user_id: 0,
            license_key: None,
            issued_at: String::new(),
            wasm_signature_hex: None,
        };
        let payload = CrashReportPayload {
            metadata: None,
            wasm_signature_hex: None,
            server_type: String::new(),
            server_version: String::new(),
            minecraft_version: None,
            os: None,
            arch: None,
            trap_code: String::new(),
            entry_hook: None,
            error_message: String::new(),
            location: None,
            backtrace: None,
            occurrence_count: None,
        };

        assert!(matches!(
            CrashReporter::new(".").send_payload(&metadata, &payload),
            Err(CrashlyticsError::EndpointTooLarge)
        ));
    }

    #[test]
    fn caps_pending_fingerprints_and_evicts_least_recently_seen() {
        let mut state = CrashThrottleState::default();
        for index in 0..MAX_PENDING_FINGERPRINTS {
            state.increment_pending_count(format!("fingerprint-{index}"), index as u64);
        }
        state.increment_pending_count("fingerprint-1".to_string(), 5_000);
        state.increment_pending_count("new-fingerprint".to_string(), 5_001);

        assert_eq!(state.pending_counts.len(), MAX_PENDING_FINGERPRINTS);
        assert!(!state.pending_counts.contains_key("fingerprint-0"));
        assert_eq!(
            state
                .pending_counts
                .get("fingerprint-1")
                .map(|pending| pending.count),
            Some(2)
        );
        assert!(state.pending_counts.contains_key("new-fingerprint"));
    }

    #[test]
    fn hard_cap_bounds_retention_even_without_later_expiry_activity() {
        let mut state = CrashThrottleState::default();
        for index in 0..=MAX_PENDING_FINGERPRINTS {
            state.increment_pending_count(format!("fingerprint-{index}"), index as u64);
        }

        assert_eq!(state.pending_counts.len(), MAX_PENDING_FINGERPRINTS);
    }

    #[test]
    fn bounds_metadata_and_environment_payload_fields() {
        let huge = "x".repeat(2_000);
        let metadata = PumpkinMetadata {
            marketplace_url: format!("https://example.test/{huge}"),
            plugin_id: 42,
            plugin_name: huge.clone(),
            version: huge.clone(),
            dev_id: 7,
            dev_name: huge.clone(),
            is_paid: true,
            user_id: 9,
            license_key: Some(huge.clone()),
            issued_at: format!("{}#required-signature", huge),
            wasm_signature_hex: Some("required-signature".to_string()),
        };
        let env = RuntimeEnvironment {
            server_type: huge.clone(),
            server_version: huge.clone(),
            minecraft_version: Some(huge.clone()),
            os: Some(huge.clone()),
            arch: Some(huge.clone()),
        };

        let bounded_meta = bounded_metadata(&metadata);
        let bounded_env = bounded_environment(&env);

        assert_eq!(bounded_meta.plugin_id, metadata.plugin_id);
        assert_eq!(bounded_meta.user_id, metadata.user_id);
        assert_eq!(bounded_meta.wasm_signature_hex, metadata.wasm_signature_hex);

        let mut oversized_signature = metadata.clone();
        oversized_signature.wasm_signature_hex = Some(huge.clone());
        assert!(
            bounded_metadata(&oversized_signature)
                .wasm_signature_hex
                .unwrap()
                .chars()
                .count()
                <= MAX_METADATA_FIELD_LEN
        );
        assert!(bounded_meta.plugin_name.chars().count() <= MAX_METADATA_FIELD_LEN);
        assert!(bounded_meta.marketplace_url.chars().count() <= MAX_METADATA_URL_LEN);
        assert!(bounded_meta.issued_at.chars().count() <= MAX_METADATA_FIELD_LEN * 2 + 1);
        assert!(bounded_env.server_type.chars().count() <= MAX_ENVIRONMENT_FIELD_LEN);
        assert!(bounded_env.server_version.chars().count() <= MAX_ENVIRONMENT_FIELD_LEN);
        assert!(
            bounded_env.minecraft_version.unwrap().chars().count() <= MAX_ENVIRONMENT_FIELD_LEN
        );
        assert_eq!(
            CrashReporter::resolve_crash_endpoint(&metadata.marketplace_url),
            format!("{}/v1/crash", metadata.marketplace_url)
        );
    }

    #[test]
    fn rejects_oversized_pending_crash_file_before_reading_it_fully() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pumpkin-pending-crash-{}-{unique}.json",
            std::process::id()
        ));
        std::fs::write(&path, vec![b'x'; MAX_PENDING_CRASH_BYTES + 1])
            .expect("temporary oversized file should be written");

        let result = read_pending_crash(&path);
        let _ = std::fs::remove_file(path);

        assert!(matches!(
            result,
            Err(CrashlyticsError::PendingCrashTooLarge)
        ));
    }

    #[test]
    fn rejects_oversized_serialized_crash_payloads() {
        let payload = CrashReportPayload {
            metadata: None,
            wasm_signature_hex: None,
            server_type: String::new(),
            server_version: String::new(),
            minecraft_version: None,
            os: None,
            arch: None,
            trap_code: String::new(),
            entry_hook: None,
            error_message: "x".repeat(MAX_PENDING_CRASH_BYTES + 1),
            location: None,
            backtrace: None,
            occurrence_count: None,
        };

        assert!(matches!(
            serialize_crash_payload(&payload),
            Err(CrashlyticsError::PayloadTooLarge)
        ));
    }

    #[test]
    fn oversized_identity_key_files_are_rejected_after_bounded_read() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pumpkin-crash-key-{}-{unique}.bin",
            std::process::id()
        ));
        std::fs::write(&path, vec![0; 1024 * 1024])
            .expect("temporary oversized key should be written");

        assert!(read_signing_key(&path).is_none());
        let _ = std::fs::remove_file(path);
    }
}

/// Installs the global Rust panic hook that automatically captures uncaught plugin panics
/// (message, source file/line/column, and active `entry_hook`) and reports them to
/// Pumpkin Marketplace Crashlytics.
///
/// Safe to call multiple times; the hook is registered at most once per plugin instance.
pub fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            let msg = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
                *s
            } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
                s.as_str()
            } else {
                "Uncaught plugin guest panic"
            };

            let location = panic_info
                .location()
                .map(|loc| bounded_crash_location(loc.file(), loc.line(), loc.column()));

            if let (Some(meta), Some(folder)) = (crate::get_metadata(), crate::get_data_folder()) {
                let env = crate::get_runtime_environment();
                let reporter = CrashReporter::new(folder);
                let _ = reporter.report_crash(
                    meta,
                    &env,
                    "panic",
                    msg,
                    location.as_deref(),
                    None,
                    None,
                );
            }

            prev_hook(panic_info);
        }));
    });
}
