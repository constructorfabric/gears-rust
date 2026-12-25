use super::{MAX_NAME_CHARS, UserGroupState, group_name_key, normalize_group_name};
use crate::domain::error::DomainError;

#[test]
fn a_name_is_trimmed() {
    assert_eq!(
        normalize_group_name("  Night shift\t\n").expect("valid name"),
        "Night shift"
    );
}

#[test]
fn a_blank_name_is_refused() {
    for raw in ["", "   ", "\t\n"] {
        let err = normalize_group_name(raw).expect_err("a blank name has no content");
        assert!(
            matches!(err, DomainError::Validation { .. }),
            "{raw:?} gave {err:?}"
        );
    }
}

#[test]
fn a_name_of_255_characters_is_accepted_whatever_its_size_in_bytes() {
    // Two bytes per character: a limit on bytes would refuse it.
    let name = "\u{e9}".repeat(MAX_NAME_CHARS);
    assert_eq!(name.len(), 510);
    assert_eq!(normalize_group_name(&name).expect("255 characters"), name);
}

#[test]
fn a_name_of_256_characters_is_refused() {
    let err = normalize_group_name(&"a".repeat(MAX_NAME_CHARS + 1)).expect_err("256 characters");
    assert!(matches!(err, DomainError::Validation { .. }), "got {err:?}");
}

#[test]
fn the_length_is_checked_after_trimming() {
    let padded = format!("  {}  ", "a".repeat(MAX_NAME_CHARS));
    assert_eq!(
        normalize_group_name(&padded).expect("255 characters without the padding"),
        "a".repeat(MAX_NAME_CHARS)
    );
}

#[test]
fn names_that_differ_only_in_case_have_one_key() {
    for (one, other) in [
        ("Night Shift", "nIGHT sHIFT"),
        // Outside ASCII, where the database functions disagree.
        ("\u{c4}rzte", "\u{e4}rzte"),
        ("\u{41e}\u{43f}\u{441}", "\u{43e}\u{41f}\u{421}"),
    ] {
        assert_eq!(group_name_key(one), group_name_key(other));
    }
    assert_ne!(group_name_key("Arzte"), group_name_key("\u{c4}rzte"));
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
