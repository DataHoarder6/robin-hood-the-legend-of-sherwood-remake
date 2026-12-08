//! Who owns the durable campaign save slot.
//!
//! The campaign is host-authoritative: only seat 0 may publish the
//! `Profile_NNN/` slots (`Restart`, `Continue` and the `saves.json` index) that
//! a later launch can resume. A guest that wrote the same slots would leave a
//! forked campaign behind in its own install, so it keeps only its own
//! non-campaign local state (settings and profile) and writes no campaign slot.

use robin_engine::player_command::PlayerId;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether this process may publish durable campaign slot files.
///
/// The reason is logged at most once per process: every mission bootstrap and
/// every restart request of one guest session shares the same seat fact.
pub(crate) fn campaign_slot_writable(host: &crate::host::Host) -> bool {
    let seat = host.transport.local_seat();
    if seat == PlayerId::HOST {
        return true;
    }
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            seat = ?seat,
            "guest seat does not own the campaign save slot; leaving Restart and Continue to the authoritative host"
        );
    }
    false
}
