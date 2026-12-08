//! User-visible application version shared by startup and menu UI.

/// The version embedded in this binary.
///
/// Native release builds receive the exact version passed to Velopack from
/// the release workflow. Local and other builds fall back to Cargo's package
/// version.
pub const PACKAGE_VERSION: &str = package_version(
    option_env!("ROBIN_PACKAGE_VERSION"),
    env!("CARGO_PKG_VERSION"),
);

/// Pick the release workflow's version when it supplied one, else Cargo's.
///
/// The argument is explicit so the override rule is testable without setting
/// a process environment variable.
const fn package_version(
    override_version: Option<&'static str>,
    cargo_version: &'static str,
) -> &'static str {
    match override_version {
        Some(version) => version,
        None => cargo_version,
    }
}

/// Identity `--version` prints: the package version plus the engine commit the
/// final artifact was built from.
///
/// `PACKAGE_VERSION` is the same for every build of a release tag, so on its
/// own it cannot say which commit produced the binary. The commit part is the
/// 12-hex prefix the replay format and multiplayer tickets already use.
pub fn cli_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| format!("{}+{}", PACKAGE_VERSION, robin_build_info::short_commit()))
}

/// Format the embedded version for display in the game UI.
pub fn version_label() -> String {
    format!("v{PACKAGE_VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_contains_embedded_package_version() {
        assert_eq!(version_label(), format!("v{PACKAGE_VERSION}"));
    }

    #[test]
    fn package_version_prefers_the_release_override() {
        assert_eq!(
            package_version(Some("0.9.0-nightly.20260101"), "0.9.0"),
            "0.9.0-nightly.20260101"
        );
    }

    #[test]
    fn package_version_falls_back_to_cargo_without_an_override() {
        assert_eq!(package_version(None, "0.9.0"), "0.9.0");
    }

    #[test]
    fn cli_version_starts_with_the_embedded_package_version() {
        assert!(cli_version().starts_with(PACKAGE_VERSION));
    }
}
