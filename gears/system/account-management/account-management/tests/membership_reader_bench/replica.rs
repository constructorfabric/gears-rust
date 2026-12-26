use identity_resolver_sdk::UserGroupId;
use uuid::Uuid;

use crate::membership_reader::population::TestUser;
use crate::membership_reader::replica::compare;

#[test]
fn only_the_groups_of_the_seed_are_right_each_one_once() {
    let groups =
        |numbers: &[u128]| -> Vec<Uuid> { numbers.iter().copied().map(Uuid::from_u128).collect() };
    let user = TestUser {
        tenant: Uuid::nil(),
        id: Uuid::nil(),
        groups: groups(&[1, 2, 3]),
    };
    let check = |answer: &[u128]| {
        let answer = groups(answer).into_iter().map(UserGroupId);
        compare(&user, answer.collect())
    };
    for right in [[1, 2, 3], [3, 1, 2]] {
        check(&right).expect("the order does not matter");
    }
    for wrong in [&[1, 2][..], &[], &[1, 2, 3, 4], &[1, 2, 4], &[1, 2, 3, 3]] {
        check(wrong).expect_err("not the seed");
    }
    let err = check(&[1, 2, 4]).unwrap_err().to_string();
    assert!(err.contains("3 groups: 2 of them and 1 others"), "{err}");
}
