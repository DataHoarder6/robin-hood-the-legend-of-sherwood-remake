//! Private, bounded crash and bug reports. Never used as ranked evidence.
use base64::Engine as _;
use serde::{Deserialize, Serialize};
pub const MAX_DIAGNOSTIC_BODY_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_DIAGNOSTIC_LOG_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_DIAGNOSTIC_ATTACHMENT_BYTES: usize = 224 * 1024 * 1024;
/// Raw replay bytes carried by one attachment, before base64/JSON encoding.
pub const MAX_DIAGNOSTIC_REPLAY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticAttachmentV1 {
    pub filename: String,
    pub content: String,
}

/// How the replay attachment is encoded. `jsonl` is the recorder's own text
/// stream; `compact` is the bounded binary replay artifacts use for sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticReplayFormatV1 {
    Jsonl,
    Compact,
}
impl DiagnosticReplayFormatV1 {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Compact => "compact",
        }
    }
}

/// Describes which attachment is the replay and what fidelity it has.
/// `complete: false` means the tail was cut at the last complete JSONL record;
/// the prefix is still coherent and playable, but it is not the whole attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticReplayV1 {
    pub filename: String,
    pub format: DiagnosticReplayFormatV1,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticReportV1 {
    pub schema_version: u32,
    pub kind: DiagnosticKindV1,
    pub description: String,
    pub engine_commit: String,
    pub platform: String,
    pub occurred_at_unix_ms: u64,
    pub backtrace: Option<String>,
    pub recent_log: String,
    pub attachments: Vec<DiagnosticAttachmentV1>,
    pub warnings: Vec<String>,
    /// Optional for older reports: a report without a descriptor has no replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<DiagnosticReplayV1>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKindV1 {
    Bug,
    Panic,
    FatalError,
}
impl DiagnosticKindV1 {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Panic => "panic",
            Self::FatalError => "fatal_error",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticReceiptV1 {
    pub schema_version: u32,
    pub report_id: String,
}
impl DiagnosticReportV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != 1 {
            return Err("unsupported diagnostics schema");
        }
        if self.description.trim().is_empty() || self.description.len() > 16384 {
            return Err("invalid description length");
        }
        if self.engine_commit.is_empty()
            || self.engine_commit.len() > 128
            || self.platform.is_empty()
            || self.platform.len() > 128
        {
            return Err("invalid build/platform");
        }
        if self.recent_log.len() > MAX_DIAGNOSTIC_LOG_BYTES
            || self
                .backtrace
                .as_ref()
                .is_some_and(|s| s.len() > MAX_DIAGNOSTIC_LOG_BYTES)
        {
            return Err("diagnostic text too large");
        }
        if self.attachments.len() > 64
            || self.warnings.len() > 64
            || self.warnings.iter().any(|s| s.len() > 1024)
        {
            return Err("too many attachments or warnings");
        }
        let mut names = std::collections::BTreeSet::new();
        let mut total = 0;
        for attachment in &self.attachments {
            if !valid_attachment_name(&attachment.filename) || !names.insert(&attachment.filename) {
                return Err("invalid or duplicate attachment name");
            }
            total += attachment.content.len();
            if total > MAX_DIAGNOSTIC_ATTACHMENT_BYTES {
                return Err("attachments too large");
            }
        }
        if let Some(replay) = &self.replay {
            if !valid_attachment_name(&replay.filename) || !names.contains(&replay.filename) {
                return Err("replay descriptor names no attachment");
            }
            let content = &self
                .attachments
                .iter()
                .find(|item| item.filename == replay.filename)
                .expect("name was checked against the attachment set")
                .content;
            match replay.format {
                DiagnosticReplayFormatV1::Compact => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(content)
                        .map_err(|_| "replay attachment is not valid base64")?;
                    if bytes.is_empty() || bytes.len() > MAX_DIAGNOSTIC_REPLAY_BYTES {
                        return Err("replay attachment is empty or too large");
                    }
                }
                DiagnosticReplayFormatV1::Jsonl => {
                    if content.is_empty() || content.len() > MAX_DIAGNOSTIC_REPLAY_BYTES {
                        return Err("replay attachment is empty or too large");
                    }
                    if replay.complete {
                        let mut lines = content.lines();
                        if !content.ends_with('\n') {
                            return Err("complete replay does not end at a record boundary");
                        }
                        if lines
                            .any(|line| serde_json::from_str::<serde_json::Value>(line).is_err())
                        {
                            return Err("complete replay has a malformed record");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn valid_attachment_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Build the base64 attachment and its descriptor together, so a report can
/// never claim a replay that was not actually attached (or vice versa).
pub fn compact_replay_attachment(
    filename: String,
    bytes: &[u8],
    complete: bool,
) -> Result<(DiagnosticAttachmentV1, DiagnosticReplayV1), &'static str> {
    if !valid_attachment_name(&filename) {
        return Err("invalid replay attachment name");
    }
    if bytes.is_empty() || bytes.len() > MAX_DIAGNOSTIC_REPLAY_BYTES {
        return Err("replay attachment is empty or too large");
    }
    Ok((
        DiagnosticAttachmentV1 {
            content: base64::engine::general_purpose::STANDARD.encode(bytes),
            filename: filename.clone(),
        },
        DiagnosticReplayV1 {
            filename,
            format: DiagnosticReplayFormatV1::Compact,
            complete,
        },
    ))
}

/// The text counterpart of [`compact_replay_attachment`], used by the native
/// recorder where a replay is already JSONL on disk.
pub fn jsonl_replay_attachment(
    filename: String,
    content: String,
    complete: bool,
) -> Result<(DiagnosticAttachmentV1, DiagnosticReplayV1), &'static str> {
    if !valid_attachment_name(&filename) {
        return Err("invalid replay attachment name");
    }
    if content.is_empty() || content.len() > MAX_DIAGNOSTIC_REPLAY_BYTES {
        return Err("replay attachment is empty or too large");
    }
    Ok((
        DiagnosticAttachmentV1 {
            filename: filename.clone(),
            content,
        },
        DiagnosticReplayV1 {
            filename,
            format: DiagnosticReplayFormatV1::Jsonl,
            complete,
        },
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unbounded_text_and_attachment_paths() {
        let mut report = DiagnosticReportV1 {
            schema_version: 1,
            kind: DiagnosticKindV1::Bug,
            description: "stuck".into(),
            engine_commit: "test".into(),
            platform: "test".into(),
            occurred_at_unix_ms: 0,
            backtrace: None,
            recent_log: String::new(),
            attachments: vec![],
            warnings: vec![],
            replay: None,
        };
        assert!(report.validate().is_ok());
        report.attachments.push(DiagnosticAttachmentV1 {
            filename: "../secret".into(),
            content: String::new(),
        });
        assert!(report.validate().is_err());
        report.attachments.clear();
        report.recent_log = "x".repeat(MAX_DIAGNOSTIC_LOG_BYTES + 1);
        assert!(report.validate().is_err());
    }

    #[test]
    fn replay_descriptor_must_name_a_valid_attached_replay() {
        let mut report = DiagnosticReportV1 {
            schema_version: 1,
            kind: DiagnosticKindV1::Bug,
            description: "stuck".into(),
            engine_commit: "test".into(),
            platform: "test".into(),
            occurred_at_unix_ms: 0,
            backtrace: None,
            recent_log: String::new(),
            attachments: vec![],
            warnings: vec![],
            replay: None,
        };
        let (attachment, descriptor) =
            compact_replay_attachment("browser-replay.rhrec".into(), b"RHREC\x01payload", true)
                .unwrap();
        report.replay = Some(descriptor);
        assert_eq!(
            report.validate(),
            Err("replay descriptor names no attachment")
        );
        report.attachments.push(attachment);
        assert!(report.validate().is_ok());
        report.replay.as_mut().unwrap().filename = "../missing".into();
        assert!(report.validate().is_err());
    }

    #[test]
    fn replay_helpers_reject_empty_and_unbounded_payloads() {
        assert!(compact_replay_attachment("r.rhrec".into(), b"", true).is_err());
        assert!(
            compact_replay_attachment(
                "r.rhrec".into(),
                &[7; MAX_DIAGNOSTIC_REPLAY_BYTES + 1],
                true
            )
            .is_err()
        );
        let (attachment, descriptor) =
            jsonl_replay_attachment("chunk.rhrec.jsonl".into(), "{}\n".into(), true).unwrap();
        assert_eq!(descriptor.format, DiagnosticReplayFormatV1::Jsonl);
        assert_eq!(attachment.content, "{}\n");
        let mut report = DiagnosticReportV1 {
            schema_version: 1,
            kind: DiagnosticKindV1::Bug,
            description: "stuck".into(),
            engine_commit: "test".into(),
            platform: "test".into(),
            occurred_at_unix_ms: 0,
            backtrace: None,
            recent_log: String::new(),
            attachments: vec![attachment],
            warnings: vec![],
            replay: Some(descriptor),
        };
        assert!(report.validate().is_ok());
        report.replay.as_mut().unwrap().complete = false;
        report.attachments[0].content = "{\"f\":".into();
        assert!(
            report.validate().is_ok(),
            "a prefix is allowed to be partial"
        );
        report.replay.as_mut().unwrap().complete = true;
        assert!(report.validate().is_err());
    }
}

/// Compress the entire JSON document with zstd before testing the upload budget.
pub fn compress_report(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let compressed = zstd::stream::encode_all(bytes, 3)?;
    if compressed.len() > MAX_DIAGNOSTIC_BODY_BYTES {
        return Err(std::io::Error::other(
            "report exceeds 100 MiB compressed upload limit",
        ));
    }
    Ok(compressed)
}

#[cfg(test)]
mod compression_tests {
    use super::*;
    #[test]
    fn compresses_large_report_for_local_roundtrip() {
        let raw = vec![b'x'; 24 * 1024 * 1024];
        let compressed = compress_report(&raw).unwrap();
        assert!(compressed.len() < MAX_DIAGNOSTIC_BODY_BYTES);
        assert_eq!(
            zstd::stream::decode_all(compressed.as_slice()).unwrap(),
            raw
        );
    }
}
