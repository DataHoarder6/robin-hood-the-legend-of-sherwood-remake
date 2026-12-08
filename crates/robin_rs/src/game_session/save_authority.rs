//! Who owns the durable campaign save slot.
//!
//! The campaign is host-authoritative: only seat 0 may publish the
//! `Profile_NNN/` slots (`Restart`, `Continue`, `Sherwood` and the `saves.json`
//! index) that a later launch can resume. A guest that wrote the same slots
//! would leave a forked campaign behind in its own install, so it keeps only
//! its own non-campaign local state (settings and profile) and writes no
//! campaign slot, not even a diagnostic snapshot: a full campaign save under
//! `Profile_NNN/` is loadable offline whatever its label says.

use robin_engine::player_command::PlayerId;
use std::sync::atomic::{AtomicU64, Ordering};

/// The campaign-slot write asking for authority.
///
/// Each purpose reports its denial at most once per process, so a repeated
/// request stays quiet while a new path still names itself in the log.
#[derive(Clone, Copy)]
pub(crate) enum SlotWrite {
    BootstrapRestart,
    Restart,
    Continue,
    Save,
    QuickSave,
    Sherwood,
    LoadContinueMirror,
}

impl SlotWrite {
    fn bit(self) -> u64 {
        1 << self as u64
    }

    fn name(self) -> &'static str {
        match self {
            Self::BootstrapRestart => "bootstrap Restart checkpoint",
            Self::Restart => "Restart checkpoint",
            Self::Continue => "Continue autosave",
            Self::Save => "manual save",
            Self::QuickSave => "quick save",
            Self::Sherwood => "Sherwood checkpoint",
            Self::LoadContinueMirror => "Continue mirror after load",
        }
    }
}

/// Whether this process may publish durable campaign slot files for `write`.
///
/// The authority is the server-assigned seat: only `PlayerId::HOST` owns the
/// campaign. `HostTransport::authoritative_transition_actions_enabled` is
/// deliberately not used here even though it also checks the seat: it rejects
/// a reconnecting host, and a save is not a transition action. The Sherwood
/// checkpoint is written while its own `CampaignExit` transition is prepared,
/// so consulting `reconnecting()` would suppress the host's save.
pub(crate) fn campaign_slot_writable(host: &crate::host::Host, write: SlotWrite) -> bool {
    let seat = host.transport.local_seat();
    if seat == PlayerId::HOST {
        return true;
    }
    static REPORTED: AtomicU64 = AtomicU64::new(0);
    let bit = write.bit();
    if REPORTED.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        tracing::info!(
            seat = ?seat,
            write = write.name(),
            "guest seat does not own the campaign save slot; leaving this write to the authoritative host"
        );
    }
    false
}
