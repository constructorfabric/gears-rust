use std::sync::Arc;

use identity_resolver_sdk::IdentityResolverPluginBackend;
use identity_resolver_sdk::testing::{TestRecords, conformance};

use super::*;

/// The username of every user of these tests. No message has it.
const NAME: &str = "name-sentinel-6c2e";

const fn uuid(id: u128) -> Uuid {
    Uuid::from_u128(id)
}

fn user(tenant: u128, id: u128) -> UserConfig {
    UserConfig {
        tenant_id: TenantId(uuid(tenant)),
        id: UserId(uuid(id)),
        username: Some(NAME.to_owned()),
        first_name: None,
        last_name: None,
        display_name: None,
        email: None,
        hidden_from: HiddenFrom::Nobody,
    }
}

fn verifier(tenant: u128, subject: u128) -> VerifierConfig {
    VerifierConfig {
        tenant_id: TenantId(uuid(tenant)),
        subject_id: uuid(subject),
    }
}

fn config(users: Vec<UserConfig>, verifiers: Vec<VerifierConfig>) -> StaticIdentityPluginConfig {
    StaticIdentityPluginConfig {
        vendor: "acme".to_owned(),
        priority: 0,
        users,
        verifiers,
    }
}

fn ctx(tenant: u128, subject: u128) -> SecurityContext {
    let ctx = SecurityContext::builder().subject_id(uuid(subject));
    ctx.subject_tenant_id(uuid(tenant)).build().unwrap()
}

/// The users and viewers of the suite.
fn with_records(records: TestRecords) -> Service {
    let users = records.users.into_iter().map(|user| UserConfig {
        tenant_id: user.info.tenant_id,
        id: user.info.id,
        username: user.info.username,
        first_name: user.info.first_name,
        last_name: user.info.last_name,
        display_name: user.info.display_name,
        email: user.info.email,
        hidden_from: HiddenFrom::Subjects(user.hidden_from),
    });
    let verifiers = records.viewers.into_iter();
    let verifiers = verifiers.filter(|viewer| viewer.may_verify);
    let verifiers = verifiers.map(|viewer| VerifierConfig {
        tenant_id: viewer.tenant_id,
        subject_id: viewer.subject_id,
    });
    let config = config(users.collect(), verifiers.collect());
    Service::from_config(config).expect("a valid configuration")
}

/// Every subject of a tenant may look up the users of that tenant. The README says it.
#[tokio::test]
async fn the_plugin_passes_the_conformance_suite() {
    let suite = conformance::Suite::new().without_lookup_permission();
    suite
        .run(|records| async {
            Arc::new(with_records(records)) as Arc<dyn IdentityResolverPluginBackend>
        })
        .await;
}

#[test]
fn a_wrong_entry_is_refused_by_its_place() {
    let users = || vec![user(1, 5), user(1, 6), user(2, 6)];
    let hidden_from =
        |subjects: &[u128]| HiddenFrom::Subjects(subjects.iter().copied().map(uuid).collect());
    let hidden_user = |subjects| {
        let mut hidden = user(1, 7);
        hidden.hidden_from = hidden_from(subjects);
        config(vec![user(1, 5), hidden], Vec::new())
    };
    for (config, message) in [
        (config(vec![user(0, 5)], Vec::new()), "users[0].tenant_id"),
        (
            config(vec![user(1, 5), user(1, 0)], Vec::new()),
            "users[1].id",
        ),
        (
            config(vec![user(1, 5), user(1, 5)], Vec::new()),
            "users[1] is the user of users[0]",
        ),
        (hidden_user(&[5, 0]), "users[1].hidden_from[1]"),
        (
            hidden_user(&[5, 6, 5]),
            "users[1].hidden_from[2] is there twice",
        ),
        (
            config(users(), vec![verifier(0, 5)]),
            "verifiers[0].tenant_id",
        ),
        (
            config(users(), vec![verifier(1, 0)]),
            "verifiers[0].subject_id",
        ),
        (
            config(users(), vec![verifier(1, 5), verifier(1, 5)]),
            "verifiers[1] is there twice",
        ),
    ] {
        let err = Service::from_config(config).err().expect(message);
        assert!(err.to_string().contains(message), "{err}");
        assert!(!format!("{err:#}").contains(NAME), "{err:#}");
    }
}

/// The same id in two tenants is two users.
#[test]
fn a_user_is_known_by_tenant_and_id_and_a_deployment_can_have_none() {
    let service = Service::from_config(config(vec![user(1, 6), user(2, 6)], Vec::new()));
    let service = service.expect("valid");
    let user = |tenant| UserRef::new(TenantId(uuid(tenant)), UserId(uuid(6)));
    assert!(service.is_user(&user(1)) && service.is_user(&user(2)));
    assert!(!service.is_user(&user(3)));

    let service = Service::from_config(config(Vec::new(), Vec::new()));
    let service = service.expect("nobody");
    assert!(!service.is_user(&user(1)));
    let tenant = TenantId(uuid(1));
    assert!(
        service
            .users(&ctx(1, 5), tenant, [UserId(uuid(6))])
            .is_empty()
    );
}

/// `hidden_from` is about what a viewer sees. Whether the user is there does not depend
/// on it.
#[test]
fn a_hidden_user_is_still_a_user_of_the_tenant() {
    let mut hidden = user(1, 5);
    hidden.hidden_from = HiddenFrom::Everyone;
    let service = Service::from_config(config(vec![hidden], Vec::new()));
    let service = service.expect("valid");
    let tenant = TenantId(uuid(1));

    let user = UserRef::new(tenant, UserId(uuid(5)));
    assert!(service.is_user(&user));
    assert!(service.users(&ctx(1, 5), tenant, [user.user_id]).is_empty());
}

#[test]
fn a_user_can_be_hidden_from_nobody_from_some_and_from_everyone() {
    for (hidden_from, seen_by_5, seen_by_6) in [
        (HiddenFrom::Nobody, 1, 1),
        (HiddenFrom::Subjects(Vec::new()), 1, 1),
        (HiddenFrom::Subjects(vec![uuid(5)]), 0, 1),
        (HiddenFrom::Everyone, 0, 0),
    ] {
        let mut user = user(1, 9);
        user.hidden_from = hidden_from;
        let service = Service::from_config(config(vec![user], Vec::new()));
        let (service, tenant) = (service.expect("valid"), TenantId(uuid(1)));
        for (subject, expected) in [(5, seen_by_5), (6, seen_by_6)] {
            let viewer = ctx(1, subject);
            let found = service.users(&viewer, tenant, [UserId(uuid(9))]);
            assert_eq!(found.len(), expected);
        }
    }
}

/// The permission is one for a tenant and a subject together.
#[test]
fn a_verifier_may_verify_in_the_own_tenant_only() {
    let verifiers = vec![verifier(1, 5)];
    let service = Service::from_config(config(Vec::new(), verifiers));
    let service = service.expect("valid");
    for (viewer, tenant, expected) in [
        (ctx(1, 5), 1, true),
        (ctx(1, 6), 1, false),
        (ctx(1, 5), 2, false),
        (ctx(2, 5), 1, false),
        (ctx(2, 5), 2, false),
    ] {
        assert_eq!(
            service.may_verify(&viewer, TenantId(uuid(tenant))),
            expected
        );
    }
}
