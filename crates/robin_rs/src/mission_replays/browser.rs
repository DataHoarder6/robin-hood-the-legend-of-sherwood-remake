//! Browser builds keep no local attempt links and cannot open a replay viewer.
//!
//! A browser session can still export a bounded compact replay to a diagnostic
//! report. That path never claims a local file: it validates the exported
//! bytes, names one virtual attachment, and says the snapshot is whole.

// TODO: Persist browser recordings and open playback in an isolated browser session.

#[cfg(target_arch = "wasm32")]
use super::RecordingIndex;
#[cfg(target_arch = "wasm32")]
use robin_engine::campaign_history::MissionAttemptKey;
#[cfg(any(target_arch = "wasm32", test))]
use robin_run_protocol::diagnostics::{
    DiagnosticAttachmentV1, DiagnosticReplayV1, compact_replay_attachment,
};
#[cfg(target_arch = "wasm32")]
use std::path::PathBuf;

/// Name used for the replay carried by a browser diagnostic report.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) const DIAGNOSTIC_REPLAY_FILENAME: &str = "browser-replay.rhrec";

/// A browser diagnostic report has no filesystem, so its replay travels as a
/// bounded base64 attachment plus a descriptor that names it. The bytes come
/// from the same coherent `get-replay` export the share button uses.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct BrowserReplayAttachment {
    pub(crate) attachment: DiagnosticAttachmentV1,
    pub(crate) replay: DiagnosticReplayV1,
}

/// Validate and encode one browser replay export for a diagnostic report.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn browser_replay_attachment(bytes: &[u8]) -> Result<BrowserReplayAttachment, String> {
    validate_diagnostic_replay(bytes)?;
    let (attachment, replay) =
        compact_replay_attachment(DIAGNOSTIC_REPLAY_FILENAME.to_owned(), bytes, true)
            .map_err(str::to_owned)?;
    Ok(BrowserReplayAttachment { attachment, replay })
}

/// JS entry point for the browser report form. It returns
/// `{ attachment: { filename, content }, replay: { filename, format, complete } }`
/// so the form and the Rust validator agree on one shape.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn browser_diagnostic_replay(
    bytes: &[u8],
) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue> {
    let attachment = browser_replay_attachment(bytes)
        .map_err(|error| wasm_bindgen::JsValue::from_str(&error))?;
    serde_wasm_bindgen::to_value(&attachment)
        .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

/// Validate the bytes a browser report wants to attach. `get-replay` exports
/// the same bounded compact artifact the share link uses; a truncated export
/// is not a replay and must not be filed as one.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn validate_diagnostic_replay(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("browser replay export is empty".into());
    }
    crate::replay_format::preflight_compact_transport(
        bytes,
        &crate::replay_format::LOCAL_CUSTOM_REPLAY_ADMISSION_LIMITS,
    )
    .map(|_| ())
    .map_err(|error| format!("browser replay export is invalid: {error}"))
}

/// Browser builds own no background scan or active recording path.
#[cfg(target_arch = "wasm32")]
#[derive(Debug, Default)]
pub(super) struct Runtime;

#[cfg(target_arch = "wasm32")]
impl RecordingIndex {
    /// There is no local recording directory to scan.
    pub(crate) fn refresh_index(&self) -> Result<(), String> {
        Ok(())
    }

    /// No scan is ever started, so none completes.
    pub(crate) fn take_completion(&self) -> Option<Result<(), String>> {
        None
    }

    /// Nothing to cancel or join.
    pub(crate) fn shutdown(&self) -> Result<(), String> {
        Ok(())
    }

    /// Browser recordings are not linked to attempts yet.
    pub(crate) fn recording_finished(&self, _key: MissionAttemptKey, _completed_at: Option<i64>) {}

    /// Browser recordings are not linked to attempts yet.
    pub(crate) fn find(
        &self,
        _key: MissionAttemptKey,
        _completed_at: Option<i64>,
    ) -> Option<PathBuf> {
        None
    }
}

/// Playback cannot work in a browser, so the campaign map must not offer Watch.
#[cfg(target_arch = "wasm32")]
pub(crate) const fn replay_playback_available() -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn watch(
    _path: &std::path::Path,
    _expected: (MissionAttemptKey, Option<i64>),
) -> Result<(), String> {
    Err("Local replay playback requires the desktop game.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_replay_attachment_rejects_unusable_exports() {
        assert_eq!(DIAGNOSTIC_REPLAY_FILENAME, "browser-replay.rhrec");
        assert!(validate_diagnostic_replay(b"").is_err());
        assert!(validate_diagnostic_replay(b"not-a-replay").is_err());
        assert!(
            validate_diagnostic_replay(
                &[b'R';
                    crate::replay_format::LOCAL_CUSTOM_REPLAY_ADMISSION_LIMITS.max_input_bytes + 1]
            )
            .is_err()
        );
    }
}
