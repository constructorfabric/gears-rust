use super::{ReplicaId, ReplicaIdError};

#[test]
fn a_replica_id_of_one_to_64_bytes_is_kept_as_given() {
    let at_bound = "r".repeat(64);
    let ids = [
        ReplicaId::try_new("r".to_owned()),
        ReplicaId::try_new(at_bound.clone()),
    ];
    assert_eq!(
        ids.map(|id| id.map(|id| id.as_str().to_owned())),
        [Ok("r".to_owned()), Ok(at_bound)]
    );
}

#[test]
fn an_empty_or_65_byte_replica_id_is_refused_by_its_length_only() {
    let refused = [
        ReplicaId::try_new(String::new()),
        ReplicaId::try_new("r".repeat(65)),
    ];
    assert_eq!(
        &refused,
        &[
            Err(ReplicaIdError::Empty),
            Err(ReplicaIdError::TooLong { len: 65 })
        ]
    );
    assert_eq!(
        refused.map(|refusal| refusal.map_err(|error| error.to_string())),
        [
            Err(
                "is empty; a replica id is 1 to 64 bytes, the length of reports.handled_by"
                    .to_owned()
            ),
            Err(
                "is 65 bytes; a replica id is 1 to 64 bytes, the length of reports.handled_by"
                    .to_owned()
            ),
        ]
    );
}
