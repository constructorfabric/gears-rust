use crate::startup::obtained;

#[test]
fn only_a_granted_startup_lock_lets_the_startup_go_on() {
    assert_eq!(
        [obtained(Some(1)), obtained(Some(0)), obtained(None)],
        [
            Ok(()),
            Err("startup lock: another instance has held it for 60 s".to_owned()),
            Err("startup lock: the server did not grant it".to_owned()),
        ]
    );
}
