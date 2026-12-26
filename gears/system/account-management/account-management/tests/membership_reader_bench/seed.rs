use crate::membership_reader::population::AM_PROFILE;
use crate::membership_reader::seed::groups_per_user;

#[test]
fn only_the_number_of_groups_of_a_user_grows_with_the_links() {
    for (links, groups) in [(300_000, 1), (3_000_000, 10), (30_000_000, 100)] {
        assert_eq!(groups_per_user(&AM_PROFILE, links).unwrap(), groups);
    }
    // Not a multiple, none at all, and more than there are groups.
    for links in [300_001, 0, 60_300_000] {
        let err = groups_per_user(&AM_PROFILE, links).unwrap_err().to_string();
        assert!(err.contains(&links.to_string()), "{err}");
    }
}
