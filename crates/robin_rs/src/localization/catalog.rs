//! Single lookup boundary for port-owned text. Missing locales explicitly use English.
//!
//! The strings live in the embedded `data/catalog.toml`; tables there are
//! keyed by `PortTextKey`, `GameplaySetting` and `RelativeTimeUnit` variant
//! names. Parsing rejects incomplete or unknown rows.
use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::{PortTextKey, RelativeTimeUnit, feature40_text, locale_primary};
use crate::gameplay_settings::GameplaySetting;

pub(super) fn text(locale: Option<&str>, key: PortTextKey) -> &'static str {
    let language = locale
        .map(locale_primary)
        .unwrap_or(std::borrow::Cow::Borrowed("en"));
    if let PortTextKey::SaveRelativeTime {
        unit,
        future,
        singular,
    } = key
    {
        // Relative-time translations must supply whole phrases and their own
        // plural selection. Until available, fall back as a complete English
        // message rather than combining localized affixes with English units.
        let row = &CATALOG
            .save_relative_time
            .iter()
            .find(|row| row.0 == unit)
            .expect("every relative-time unit has English templates")
            .1;
        return match (future, singular) {
            (false, true) => &row.past_singular,
            (false, false) => &row.past_plural,
            (true, true) => &row.future_singular,
            (true, false) => &row.future_plural,
        };
    }
    if let PortTextKey::GameplayLabel(setting) | PortTextKey::GameplayTooltip(setting) = key {
        let row = &CATALOG
            .gameplay
            .iter()
            .find(|row| row.0 == setting)
            .expect("every gameplay setting has catalogue text")
            .1;
        let (label, help) = if language == "de" {
            (&row.de_label, &row.de_tooltip)
        } else {
            (&row.en_label, &row.en_tooltip)
        };
        return if matches!(key, PortTextKey::GameplayLabel(_)) {
            label
        } else {
            help
        };
    }
    if let Some(text) = feature40_text::text(locale.unwrap_or("en-US"), key)
        .or_else(|| feature40_text::text("en-US", key))
    {
        return text;
    }
    let row = CATALOG
        .basic
        .get(&format!("{key:?}"))
        .expect("every port-owned key has English catalogue text");
    row.get(language.as_ref()).unwrap_or(&row["en"])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GameplayRow {
    en_label: String,
    en_tooltip: String,
    de_label: String,
    de_tooltip: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelativeTimeRow {
    past_singular: String,
    past_plural: String,
    future_singular: String,
    future_plural: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogSource {
    /// `PortTextKey` variant name -> language -> text.
    basic: HashMap<String, HashMap<String, String>>,
    gameplay: HashMap<String, GameplayRow>,
    save_relative_time: HashMap<String, RelativeTimeRow>,
}

struct Catalog {
    basic: HashMap<String, HashMap<String, String>>,
    gameplay: Vec<(GameplaySetting, GameplayRow)>,
    save_relative_time: Vec<(RelativeTimeUnit, RelativeTimeRow)>,
}

const RELATIVE_TIME_UNITS: [RelativeTimeUnit; 7] = [
    RelativeTimeUnit::Second,
    RelativeTimeUnit::Minute,
    RelativeTimeUnit::Hour,
    RelativeTimeUnit::Day,
    RelativeTimeUnit::Week,
    RelativeTimeUnit::Month,
    RelativeTimeUnit::Year,
];

/// Moves one row per expected variant out of `rows`; missing and leftover
/// rows are malformed data.
fn take_rows<K: Copy + std::fmt::Debug, V>(
    table: &str,
    keys: &[K],
    mut rows: HashMap<String, V>,
) -> Vec<(K, V)> {
    let taken = keys
        .iter()
        .map(|key| {
            let row = rows
                .remove(&format!("{key:?}"))
                .unwrap_or_else(|| panic!("catalogue table `{table}` is missing {key:?}"));
            (*key, row)
        })
        .collect();
    assert!(
        rows.is_empty(),
        "catalogue table `{table}` has unknown rows: {:?}",
        rows.keys().collect::<Vec<_>>()
    );
    taken
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    let source: CatalogSource = toml::from_str(include_str!("data/catalog.toml"))
        .unwrap_or_else(|error| panic!("malformed port text catalogue: {error}"));
    // TODO: `PortTextKey` has no variant list, so a misspelt `basic` key is
    // only caught by `basic_keys_keep_every_language`, not at parse time.
    for (key, row) in &source.basic {
        assert!(
            row.contains_key("en"),
            "catalogue key {key} has no English text"
        );
        for (language, value) in row {
            assert!(
                !value.is_empty(),
                "catalogue key {key} has empty {language}"
            );
        }
    }
    Catalog {
        basic: source.basic,
        gameplay: take_rows("gameplay", &GameplaySetting::ALL, source.gameplay),
        save_relative_time: take_rows(
            "save_relative_time",
            &RELATIVE_TIME_UNITS,
            source.save_relative_time,
        ),
    }
});

#[test]
fn gameplay_keys_have_explicit_fallbacks() {
    for setting in GameplaySetting::ALL {
        for key in [
            PortTextKey::GameplayLabel(setting),
            PortTextKey::GameplayTooltip(setting),
        ] {
            assert!(!text(Some("de-DE"), key).is_empty());
            assert_eq!(text(Some("untranslated"), key), text(Some("en"), key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Languages each basic key carried when the tables moved to data.
    const BASIC_LANGUAGES: &[(&str, &[&str])] = &[
        ("PreservedLivesSummary", &["de", "en"]),
        ("PreservedLivesUnknownCount", &["de", "en"]),
        ("SaveNewSaveLabel", &["en"]),
        ("SaveNewSaveHint", &["en"]),
        ("SaveMission", &["en"]),
        ("SavePlayer", &["en"]),
        ("SaveSaved", &["en"]),
        ("SaveExactDate", &["en"]),
        ("SaveCampaignProgress", &["en"]),
        ("SaveMissions", &["en"]),
        ("SaveGangSize", &["en"]),
        ("SaveRansom", &["en"]),
        ("SaveBlazons", &["en"]),
        ("SaveAmulets", &["en"]),
        ("SaveLegacyValueUnavailable", &["en"]),
        ("SaveInvalidTimestamp", &["en"]),
        ("SaveRelativeTimeUnavailable", &["en"]),
        ("SaveLocalTimeUnavailable", &["en"]),
        ("SaveJustNow", &["en"]),
        ("SaveCompactSaved", &["en"]),
        ("SaveCompactCampaignProgress", &["en"]),
        ("SaveCompactMissions", &["en"]),
        ("SaveCompactGangSize", &["en"]),
        ("SaveCompactRansom", &["en"]),
        ("SaveCompactBlazons", &["en"]),
        ("SaveCompactAmulets", &["en"]),
        ("CampaignClassicMap", &["de", "en"]),
        ("CampaignProgressTree", &["de", "en"]),
        ("CampaignSherwoodMuseum", &["de", "en"]),
        ("GameAutosaved", &["de", "en"]),
        ("AutosaveFailed", &["de", "en"]),
        ("SaveFailed", &["de", "en"]),
        (
            "Language",
            &["de", "fr", "it", "es", "ru", "ja", "cs", "pl", "en"],
        ),
        (
            "Automatic",
            &["de", "fr", "it", "es", "ru", "ja", "cs", "pl", "en"],
        ),
        (
            "Apply",
            &["de", "fr", "it", "es", "ru", "ja", "cs", "pl", "en"],
        ),
        ("InstalledLanguages", &["en"]),
        ("OptionalEnglishFallback", &["en"]),
    ];

    /// Campaign-manager labels, status words, history captions and recovery
    /// guidance. The shipping menu tables contain none of these rows, so the
    /// catalogue is their only translated source.
    const CAMPAIGN_LANGUAGES: &[&str] = &[
        "CampaignManagerTitle",
        "CampaignTab",
        "HallOfDeedsTab",
        "AchievementsTab",
        "MissionDetailsTab",
        "WalkableHallTab",
        "BackButton",
        "PreviousButton",
        "NextButton",
        "InspectButton",
        "DetailsButton",
        "LeaderboardButton",
        "FullCampaignBoardButton",
        "CampaignHintDetails",
        "CampaignHintAchievements",
        "CampaignHintGallery",
        "CampaignHintTree",
        "StatusLocked",
        "StatusAvailable",
        "StatusInProgress",
        "StatusCompleted",
        "StatusLost",
        "StatusExpired",
        "AvailabilityReady",
        "AvailabilityCompletedReplay",
        "KindStory",
        "KindOptional",
        "KindAmbush",
        "KindTraining",
        "KindCampaignEvent",
        "KindEpilogue",
        "KindArchived",
        "KindEvent",
        "KindUnplayed",
        "HistoryAllAttempts",
        "HistoryWins",
        "HistoryCurrentCampaign",
        "HistoryAttempts",
        "HistoryBest",
        "HistoryScore",
        "HistoryDateUnknown",
        "HistoryTimeUnknown",
        "HistoryKindCampaign",
        "HistoryKindPractice",
        "HistoryNoRecording",
        "HistorySubmitted",
        "HistoryNotSubmitted",
        "HistorySeeStatus",
        "HistoryNoPlays",
        "HistoryOfferedHere",
        "HistoryEntryRequirements",
        "HistoryMissionBriefing",
        "HistoryBriefingMissing",
        "SummaryNoDescription",
        "SummaryNoMissions",
        "SummaryBrowseOnly",
        "SummaryPracticeReplay",
        "SummaryInspectMission",
        "SummaryViewDetails",
        "SummaryEarned",
        "SummaryNotEarned",
        "HallWalkHint",
        "HallNearExhibit",
        "HallEnterHint",
        "HallExitHint",
        "HallNoExhibits",
        "SaveRecoveryGuidance",
        "SaveRecoveryOpenReadOnly",
    ];

    #[test]
    fn basic_keys_keep_every_language() {
        assert_eq!(
            CATALOG.basic.len(),
            BASIC_LANGUAGES.len() + CAMPAIGN_LANGUAGES.len()
        );
        for (key, languages) in BASIC_LANGUAGES {
            let row = CATALOG
                .basic
                .get(*key)
                .unwrap_or_else(|| panic!("catalogue lost {key}"));
            assert_eq!(row.len(), languages.len(), "{key}");
            for language in *languages {
                assert!(row.contains_key(*language), "{key} lost {language}");
            }
        }
        for key in CAMPAIGN_LANGUAGES {
            let row = CATALOG
                .basic
                .get(*key)
                .unwrap_or_else(|| panic!("catalogue lost {key}"));
            assert_eq!(row.len(), 2, "{key}");
            assert_eq!(row["en"], text(Some("en-US"), campaign_key(key)));
            assert_eq!(row["de"], text(Some("de-DE"), campaign_key(key)));
        }
    }

    /// A catalogue row name is the `PortTextKey` variant name. The test keys
    /// below exhaust the campaign additions; keeping the name mapping here
    /// prevents a renamed variant from silently falling back to English.
    fn campaign_key(name: &str) -> PortTextKey {
        match name {
            "CampaignManagerTitle" => PortTextKey::CampaignManagerTitle,
            "CampaignTab" => PortTextKey::CampaignTab,
            "HallOfDeedsTab" => PortTextKey::HallOfDeedsTab,
            "AchievementsTab" => PortTextKey::AchievementsTab,
            "MissionDetailsTab" => PortTextKey::MissionDetailsTab,
            "WalkableHallTab" => PortTextKey::WalkableHallTab,
            "BackButton" => PortTextKey::BackButton,
            "PreviousButton" => PortTextKey::PreviousButton,
            "NextButton" => PortTextKey::NextButton,
            "InspectButton" => PortTextKey::InspectButton,
            "DetailsButton" => PortTextKey::DetailsButton,
            "LeaderboardButton" => PortTextKey::LeaderboardButton,
            "FullCampaignBoardButton" => PortTextKey::FullCampaignBoardButton,
            "CampaignHintDetails" => PortTextKey::CampaignHintDetails,
            "CampaignHintAchievements" => PortTextKey::CampaignHintAchievements,
            "CampaignHintGallery" => PortTextKey::CampaignHintGallery,
            "CampaignHintTree" => PortTextKey::CampaignHintTree,
            "StatusLocked" => PortTextKey::StatusLocked,
            "StatusAvailable" => PortTextKey::StatusAvailable,
            "StatusInProgress" => PortTextKey::StatusInProgress,
            "StatusCompleted" => PortTextKey::StatusCompleted,
            "StatusLost" => PortTextKey::StatusLost,
            "StatusExpired" => PortTextKey::StatusExpired,
            "AvailabilityReady" => PortTextKey::AvailabilityReady,
            "AvailabilityCompletedReplay" => PortTextKey::AvailabilityCompletedReplay,
            "KindStory" => PortTextKey::KindStory,
            "KindOptional" => PortTextKey::KindOptional,
            "KindAmbush" => PortTextKey::KindAmbush,
            "KindTraining" => PortTextKey::KindTraining,
            "KindCampaignEvent" => PortTextKey::KindCampaignEvent,
            "KindEpilogue" => PortTextKey::KindEpilogue,
            "KindArchived" => PortTextKey::KindArchived,
            "KindEvent" => PortTextKey::KindEvent,
            "KindUnplayed" => PortTextKey::KindUnplayed,
            "HistoryAllAttempts" => PortTextKey::HistoryAllAttempts,
            "HistoryWins" => PortTextKey::HistoryWins,
            "HistoryCurrentCampaign" => PortTextKey::HistoryCurrentCampaign,
            "HistoryAttempts" => PortTextKey::HistoryAttempts,
            "HistoryBest" => PortTextKey::HistoryBest,
            "HistoryScore" => PortTextKey::HistoryScore,
            "HistoryDateUnknown" => PortTextKey::HistoryDateUnknown,
            "HistoryTimeUnknown" => PortTextKey::HistoryTimeUnknown,
            "HistoryKindCampaign" => PortTextKey::HistoryKindCampaign,
            "HistoryKindPractice" => PortTextKey::HistoryKindPractice,
            "HistoryNoRecording" => PortTextKey::HistoryNoRecording,
            "HistorySubmitted" => PortTextKey::HistorySubmitted,
            "HistoryNotSubmitted" => PortTextKey::HistoryNotSubmitted,
            "HistorySeeStatus" => PortTextKey::HistorySeeStatus,
            "HistoryNoPlays" => PortTextKey::HistoryNoPlays,
            "HistoryOfferedHere" => PortTextKey::HistoryOfferedHere,
            "HistoryEntryRequirements" => PortTextKey::HistoryEntryRequirements,
            "HistoryMissionBriefing" => PortTextKey::HistoryMissionBriefing,
            "HistoryBriefingMissing" => PortTextKey::HistoryBriefingMissing,
            "SummaryNoDescription" => PortTextKey::SummaryNoDescription,
            "SummaryNoMissions" => PortTextKey::SummaryNoMissions,
            "SummaryBrowseOnly" => PortTextKey::SummaryBrowseOnly,
            "SummaryPracticeReplay" => PortTextKey::SummaryPracticeReplay,
            "SummaryInspectMission" => PortTextKey::SummaryInspectMission,
            "SummaryViewDetails" => PortTextKey::SummaryViewDetails,
            "SummaryEarned" => PortTextKey::SummaryEarned,
            "SummaryNotEarned" => PortTextKey::SummaryNotEarned,
            "HallWalkHint" => PortTextKey::HallWalkHint,
            "HallNearExhibit" => PortTextKey::HallNearExhibit,
            "HallEnterHint" => PortTextKey::HallEnterHint,
            "HallExitHint" => PortTextKey::HallExitHint,
            "HallNoExhibits" => PortTextKey::HallNoExhibits,
            "SaveRecoveryGuidance" => PortTextKey::SaveRecoveryGuidance,
            "SaveRecoveryOpenReadOnly" => PortTextKey::SaveRecoveryOpenReadOnly,
            other => panic!("no PortTextKey for campaign catalogue row {other}"),
        }
    }

    #[test]
    fn campaign_text_has_translations_and_english_fallback() {
        for key in CAMPAIGN_LANGUAGES {
            let key = campaign_key(key);
            assert!(!text(Some("en"), key).is_empty(), "{key:?}");
            assert!(!text(Some("de"), key).is_empty(), "{key:?}");
            assert_eq!(text(Some("fr"), key), text(None, key), "{key:?}");
            assert_eq!(text(Some("untranslated"), key), text(None, key), "{key:?}");
        }
        // Shortcut labels legitimately keep their letter in every language;
        // the translated sentences and status words must not fall back.
        assert_eq!(
            text(Some("de-DE"), PortTextKey::CampaignManagerTitle),
            "Kampagnenverwaltung"
        );
        assert_eq!(
            text(Some("de-DE"), PortTextKey::StatusInProgress),
            "In Bearbeitung"
        );
        assert_eq!(
            text(Some("de-DE"), PortTextKey::HistoryKindPractice),
            "Übung"
        );
        assert_eq!(
            text(Some("de-DE"), PortTextKey::HallWalkHint),
            "WASD / Pfeiltasten: laufen / Eingabe: nahes Exponat ansehen / H oder Esc: verlassen"
        );
    }

    #[test]
    fn recovery_guidance_keeps_its_named_placeholders() {
        for locale in [None, Some("de-DE")] {
            let guidance = text(locale, PortTextKey::SaveRecoveryGuidance);
            for placeholder in ["{retry}", "{read_only}", "{quit}", "{error}"] {
                assert!(guidance.contains(placeholder), "{locale:?} {placeholder}");
            }
            assert!(!guidance.contains("{unknown}"));
        }
    }

    #[test]
    fn parsed_text_matches_former_constants() {
        use crate::gameplay_settings::GameplaySetting;
        let samples = [
            (Some("ru"), PortTextKey::Automatic, "Автоматически"),
            (
                Some("de-DE"),
                PortTextKey::SaveFailed,
                "Speichern fehlgeschlagen – vor erneutem Versuch das Protokoll prüfen.",
            ),
            (
                Some("fr"),
                PortTextKey::SaveCampaignProgress,
                "Campaign: {progress}%",
            ),
            (None, PortTextKey::SaveNewSaveLabel, "< New Save >"),
            (
                Some("de"),
                PortTextKey::GameplayTooltip(GameplaySetting::FixHardReactionTimes),
                "Den vorgesehenen Reaktionszeitfaktor für Schwer verwenden.",
            ),
            (
                Some("ja"),
                PortTextKey::GameplayLabel(GameplaySetting::FogOfWar),
                "Fog of War",
            ),
            (
                Some("de"),
                PortTextKey::SaveRelativeTime {
                    unit: RelativeTimeUnit::Week,
                    future: true,
                    singular: false,
                },
                "in {value} weeks",
            ),
            (
                Some("en-US"),
                PortTextKey::SpellforgeHostAttestation,
                "Host {host} attests permission to redistribute `{title}` from {source} for this multiplayer session",
            ),
            (
                Some("en-US"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("de-DE"),
                PortTextKey::SpellforgeHostAttestation,
                "Host {host} bestätigt die Erlaubnis, `{title}` aus {source} für diese Mehrspielersitzung weiterzuverteilen",
            ),
            (
                Some("de-DE"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("ja"),
                PortTextKey::SpellforgeHostAttestation,
                "ホスト {host} は、このマルチプレイセッションで {source} の `{title}` を再配布する権限があると表明します",
            ),
            (
                Some("ja"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("ru-RU"),
                PortTextKey::SpellforgeHostAttestation,
                "Хост {host} подтверждает право распространять `{title}` из {source} в этом сетевом сеансе",
            ),
            (
                Some("ru-RU"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Мод] {title} - {version}",
            ),
            (
                Some("cs"),
                PortTextKey::SpellforgeHostAttestation,
                "Hostitel {host} potvrzuje oprávnění redistribuovat `{title}` ze zdroje {source} pro tuto hru více hráčů",
            ),
            (
                Some("cs"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("pl"),
                PortTextKey::SpellforgeHostAttestation,
                "Host {host} potwierdza prawo do rozpowszechniania `{title}` ze źródła {source} w tej sesji wieloosobowej",
            ),
            (
                Some("pl"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("fr"),
                PortTextKey::SpellforgeHostAttestation,
                "L'hôte {host} atteste être autorisé à redistribuer `{title}` depuis {source} pour cette session multijoueur",
            ),
            (
                Some("fr"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("it"),
                PortTextKey::SpellforgeHostAttestation,
                "L'host {host} attesta il permesso di ridistribuire `{title}` da {source} per questa sessione multigiocatore",
            ),
            (
                Some("it"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
            (
                Some("es"),
                PortTextKey::SpellforgeHostAttestation,
                "El anfitrión {host} certifica que tiene permiso para redistribuir `{title}` desde {source} en esta sesión multijugador",
            ),
            (
                Some("es"),
                PortTextKey::SpellforgeMpModMissionLabel,
                "[Mod] {title} - {version}",
            ),
        ];
        for (locale, key, expected) in samples {
            assert_eq!(text(locale, key), expected, "{locale:?} {key:?}");
        }
    }
}
