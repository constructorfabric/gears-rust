use std::collections::HashSet;

use task_engine_sdk::gts;

use super::*;

#[test]
fn every_document_has_a_valid_identifier() {
    let entities = publication_entities().expect("the documents are valid");
    assert_eq!(entities.len(), DOCUMENTS.len());
    let ids: HashSet<String> = entities.iter().map(|(id, _)| id.to_string()).collect();
    assert_eq!(ids.len(), entities.len(), "an identifier is repeated");
    for expected in [
        gts::TASK_TYPE,
        gts::QUEUE_TYPE,
        gts::ENTRY_TYPE,
        gts::DEFAULT_QUEUE,
        gts::SYSTEM_QUEUE,
        gts::DEAD_LETTER_QUEUE,
        gts::ENTRY_NOTE,
        gts::ENTRY_WORK,
        gts::ENTRY_ISSUE,
        gts::ENTRY_MEASUREMENT,
        gts::ENTRY_OBSERVATION,
    ] {
        assert!(ids.contains(expected), "{expected} is not published");
    }
    for permission in gts::PERMISSIONS {
        assert!(
            ids.contains(permission.id),
            "{} is not published",
            permission.id
        );
    }
}

#[test]
fn a_type_is_published_before_what_depends_on_it() {
    let entities = publication_entities().expect("the documents are valid");
    let position = |wanted: &str| {
        entities
            .iter()
            .position(|(id, _)| id.to_string() == wanted)
            .unwrap_or_else(|| panic!("{wanted} is not published"))
    };
    assert!(position(gts::ENTRY_TYPE) < position(gts::ENTRY_NOTE));
    assert!(position(gts::QUEUE_TYPE) < position(gts::DEFAULT_QUEUE));
}
