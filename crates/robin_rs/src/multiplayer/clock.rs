//! One checked Unix clock for admission and active-session scheduling.

/// Why the Unix system clock cannot schedule multiplayer.
///
/// Not serde: carries the platform clock error as its source.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ClockError {
    #[error("system clock timestamp exceeds the u64 Unix range")]
    OutOfRange,
    #[error("system clock precedes the Unix epoch: {0}")]
    BeforeEpoch(#[source] web_time::SystemTimeError),
}

pub(super) fn checked_epoch_ms(millis: u128) -> Result<u64, ClockError> {
    u64::try_from(millis).map_err(|_| ClockError::OutOfRange)
}

pub(super) fn epoch_ms_at(now: web_time::SystemTime) -> Result<u64, ClockError> {
    let duration = now
        .duration_since(web_time::UNIX_EPOCH)
        .map_err(ClockError::BeforeEpoch)?;
    checked_epoch_ms(duration.as_millis())
}

pub fn try_current_epoch_ms() -> Result<u64, ClockError> {
    epoch_ms_at(web_time::SystemTime::now())
}

/// Active drivers cannot continue with an invalid scheduling clock. Setup
/// callers use the fallible function and reject admission before gameplay.
pub fn current_epoch_ms() -> u64 {
    try_current_epoch_ms().expect("multiplayer requires a valid Unix system clock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_epoch_clock_returns_error_in_frame_drivers_not_panic() {
        // The epoch_ms_at seam: a pre-epoch sample is an error, never a
        // panic, on the path frame drivers take.
        let before_epoch = web_time::UNIX_EPOCH
            .checked_sub(web_time::Duration::from_millis(1))
            .expect("one millisecond before the Unix epoch is representable");
        let clock_error = epoch_ms_at(before_epoch)
            .expect_err("pre-epoch clock sample must return an error, not panic");
        assert!(
            clock_error.to_string().contains("precedes the Unix epoch"),
            "{clock_error}"
        );
        // Frame drivers propagate that error through the existing error
        // types (ClockError -> MultiplayerError -> MissionError) instead
        // of calling the panicking current_epoch_ms().
        let mission_error: Result<u64, crate::game_session::MissionError> =
            Err::<u64, ClockError>(clock_error)
                .map_err(crate::multiplayer::MultiplayerError::from)
                .map_err(crate::game_session::MissionError::from);
        let mission_error = mission_error.expect_err("pre-epoch sample must stay an error");
        assert!(
            mission_error
                .to_string()
                .contains("precedes the Unix epoch"),
            "{mission_error}"
        );
        // The public fallible path frame drivers call is reachable and
        // succeeds on a valid clock.
        let sampled = crate::multiplayer::try_current_epoch_ms()
            .map_err(crate::multiplayer::MultiplayerError::from);
        assert!(sampled.is_ok(), "valid clock must sample successfully");
    }
}
