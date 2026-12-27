use super::{GroupName, MAX_NAME_CHARS, UserGroupState};
use crate::domain::error::DomainError;

#[track_caller]
fn name(raw: &str) -> GroupName {
    GroupName::normalize(raw).unwrap_or_else(|err| panic!("{raw:?}: {err}"))
}

#[track_caller]
fn assert_refused(raw: &str) {
    let err = GroupName::normalize(raw).expect_err(raw);
    let DomainError::Validation { detail } = &err else {
        panic!("{raw:?} gave {err:?}");
    };
    assert!(detail.starts_with("user group name must"), "{detail}");
}

#[test]
fn a_name_is_trimmed() {
    assert_eq!(name("  Night shift\t\n").as_str(), "Night shift");
}

#[test]
fn a_name_is_composed_before_it_is_counted_and_compared() {
    let composed = "\u{c4}".repeat(MAX_NAME_CHARS);
    // Two characters for each letter: too long if it were counted first.
    let decomposed = "A\u{308}".repeat(MAX_NAME_CHARS);
    assert_eq!(decomposed.chars().count(), 2 * MAX_NAME_CHARS);

    let name = name(&decomposed);

    assert_eq!(name.as_str(), composed);
    assert_eq!(name.key(), "\u{e4}".repeat(MAX_NAME_CHARS));
}

#[test]
fn a_blank_name_is_refused() {
    for raw in ["", "   ", "\t\n"] {
        assert_refused(raw);
    }
}

#[test]
fn a_control_character_inside_a_name_is_refused() {
    // PostgreSQL cannot store U+0000 at all.
    for raw in ["Night\u{0}shift", "Night\nshift", "Night shift\u{0}"] {
        assert_refused(raw);
    }
}

/// `Admins` and `Admins` with one of these look the same, or the text around it
/// does not read as it is stored.
#[test]
fn a_character_that_hides_something_is_refused() {
    let bidi = ('\u{202a}'..='\u{202e}').chain('\u{2066}'..='\u{2069}');
    let bidi = bidi.chain(['\u{61c}', '\u{200e}', '\u{200f}']);
    let invisible = ['\u{200b}', '\u{2060}', '\u{feff}', '\u{ad}'];
    for hidden in bidi.chain(invisible) {
        for raw in [
            format!("Admins{hidden}"),
            format!("{hidden}Admins"),
            format!("Ad{hidden}mins"),
            hidden.to_string(),
        ] {
            assert_refused(&raw);
        }
    }
}

/// Persian needs the one and many emoji need the other.
#[test]
fn a_joiner_is_part_of_a_name_and_not_of_its_key() {
    let persian = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    for raw in [persian, family] {
        assert_eq!(name(raw).as_str(), raw);
    }

    for twin in [
        "Admins\u{200d}",
        "\u{200c}Admins",
        "Ad\u{200c}\u{200d}mins",
        // The space is at the end when the joiner is left out.
        "Admins \u{200d}",
        "\u{200d} Admins",
    ] {
        assert_eq!(name(twin).key(), name("admins").key(), "{twin:?}");
    }
    // Two characters that a joiner keeps apart are one letter without it.
    assert_eq!(name("a\u{200d}\u{308}rzte").key(), name("\u{e4}rzte").key());
}

/// A reader sees none of them, so none makes another name. They are not refused,
/// because emoji, flags and Japanese names need some of them.
#[test]
fn what_nobody_sees_is_part_of_a_name_and_not_of_its_key() {
    let heart = "\u{2764}\u{fe0f}";
    let katsuragi = "\u{845b}\u{e0100}\u{57ce}";
    let wales = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}";
    for raw in [heart, katsuragi, wales] {
        assert_eq!(name(raw).as_str(), raw);
    }
    assert_eq!(name(heart).key(), "\u{2764}");

    let unseen = [
        '\u{34f}',  // combining grapheme joiner
        '\u{115f}', // Hangul fillers
        '\u{1160}',
        '\u{3164}',
        '\u{ffa0}',
        '\u{17b4}', // Khmer inherent vowel
        '\u{180b}', // Mongolian variation selector
        '\u{2061}', // function application
        '\u{206a}', // deprecated format characters
        '\u{206f}',
        '\u{2800}', // Braille pattern without a dot
        '\u{fe00}', // variation selectors
        '\u{fe0f}',
        '\u{e0100}',
        '\u{fff0}',
        '\u{1d173}', // musical format character
        '\u{e0001}', // language tags
        '\u{e0061}',
    ];
    for unseen in unseen {
        for twin in [
            format!("Admins{unseen}"),
            format!("{unseen}Admins"),
            format!("Ad{unseen}mins"),
            format!("{unseen} Admins {unseen}"),
        ] {
            let twin = name(&twin);
            assert!(twin.as_str().contains(unseen), "{unseen:?} is stored");
            assert_eq!(twin.key(), "admins", "{twin:?}");
        }
    }
}

#[test]
fn a_name_needs_a_character_that_can_be_seen() {
    for raw in [
        "\u{200d}",
        "\u{200c} \u{200d}",
        "\u{3164}",        // Hangul filler
        "\u{2800}",        // Braille pattern without a dot
        "\u{fe0f}\u{34f}", // variation selector, grapheme joiner
        "\u{e0041}",       // a letter of a language tag
    ] {
        assert_refused(raw);
    }
}

#[test]
fn a_name_of_255_characters_is_accepted_whatever_its_size_in_bytes() {
    // Two bytes per character: a limit on bytes would refuse it.
    let raw = "\u{e9}".repeat(MAX_NAME_CHARS);
    assert_eq!(raw.len(), 510);
    assert_eq!(name(&raw).as_str(), raw);
}

#[test]
fn a_name_of_256_characters_is_refused() {
    assert_refused(&"a".repeat(MAX_NAME_CHARS + 1));
}

/// Composing costs time for every byte, so the size is checked before. 4 KiB are
/// enough for 255 letters in any form.
#[test]
fn a_raw_name_of_more_than_4_kib_is_refused_whatever_becomes_of_it() {
    let padded = |spaces| format!("{}Admins", " ".repeat(spaces));
    assert_eq!(name(&padded(4_090)).as_str(), "Admins");
    assert_refused(&padded(4_091));
}

#[test]
fn the_length_is_checked_after_trimming() {
    let padded = format!("  {}  ", "a".repeat(MAX_NAME_CHARS));
    assert_eq!(name(&padded).as_str(), "a".repeat(MAX_NAME_CHARS));
}

#[test]
fn names_that_differ_only_in_case_have_one_key() {
    for (one, other) in [
        ("Night Shift", "nIGHT sHIFT"),
        // Outside ASCII, where the database functions disagree.
        ("\u{c4}rzte", "\u{e4}rzte"),
        ("\u{41e}\u{43f}\u{441}", "\u{43e}\u{41f}\u{421}"),
    ] {
        assert_eq!(name(one).key(), name(other).key());
    }
    assert_ne!(name("Arzte").key(), name("\u{c4}rzte").key());
}

/// These capital letters have no composed form, so their lowercase form is
/// decomposed. The small letters have one.
#[test]
fn a_letter_whose_capital_form_is_not_composed_has_one_key() {
    for (small, capital) in [
        ("\u{390}", "\u{3aa}\u{301}"), // Greek iota with dialytika and tonos
        ("\u{1f0}", "J\u{30c}"),       // j with caron
    ] {
        let key = |raw| name(raw).key();
        assert_eq!(key(small), key(capital), "{small}");
        assert_eq!(key(&small.to_uppercase()), key(capital), "{small}");
    }
}

#[test]
fn a_state_survives_the_round_trip_through_the_database_encoding() {
    for (state, encoded) in [(UserGroupState::Active, 0), (UserGroupState::Deleting, 1)] {
        assert_eq!(state.as_smallint(), encoded);
        assert_eq!(UserGroupState::from_smallint(encoded), Some(state));
    }
}

#[test]
fn an_unknown_state_is_not_decoded() {
    for value in [-1, 2, i16::MAX] {
        assert_eq!(UserGroupState::from_smallint(value), None);
    }
}
