#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management_sdk::{
    IdpGetUserRequest, IdpPluginClient, IdpUser, IdpUserOperationFailure as Failure,
};
use async_trait::async_trait;
use serde_json::json;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::{LinkedUser, LinkedUserRepo, OrphanReport};
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::OrphanCheckOutcome::{self, Absent, Failed, Present};
use crate::domain::ports::metrics::OrphanMetricsPort;
use crate::domain::system_actor::AM_SYSTEM_ACTOR_UUID;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user::pending_deprovision::DeletionPhase;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user::test_support::FakePendingDeprovisions;
use crate::domain::user_group::test_support::{TENANT_TYPE, seed_tenant};

const TENANT: Uuid = Uuid::from_u128(0xA);
const SUSPENDED: Uuid = Uuid::from_u128(0xB);
const DELETED: Uuid = Uuid::from_u128(0xC);

const LIMIT: Duration = Duration::from_secs(30);

/// A user with an id that is easy to find in a log.
fn user(number: u128) -> Uuid {
    Uuid::from_u128(0xa11c_e000_0000_0000_0000_0000_0000_0000 + number)
}

fn linked(user_id: Uuid) -> LinkedUser {
    LinkedUser {
        tenant_id: TENANT,
        user_id,
    }
}

/// The links, the provider and the metrics around one report.
#[domain_model]
#[derive(Default)]
struct Around {
    links: Mutex<Vec<LinkedUser>>,
    /// Whether the links cannot be read.
    down: Mutex<bool>,
    /// The place and the limit of each read of the links.
    asked: Mutex<Vec<(LinkedUser, u64)>>,
    /// The users of the provider.
    exist: Mutex<HashSet<Uuid>>,
    broken: Mutex<HashMap<Uuid, Failure>>,
    /// Never answers about this one.
    silent: Mutex<Option<Uuid>>,
    /// Panics about this one.
    panics_at: Mutex<Option<Uuid>>,
    /// Who was asked about, and under which subject in which tenant.
    reads: Mutex<Vec<(Uuid, [Uuid; 2])>>,
    /// A deletion of this user begins while the provider answers.
    deleted_meanwhile: Mutex<Option<Uuid>>,
    deletions: Arc<FakePendingDeprovisions>,
    counted: Mutex<HashMap<OrphanCheckOutcome, u64>>,
}

#[async_trait]
impl LinkedUserRepo for Around {
    async fn linked_users(
        &self,
        after: LinkedUser,
        limit: u64,
    ) -> Result<Vec<LinkedUser>, DomainError> {
        self.asked.lock().unwrap().push((after, limit));
        if *self.down.lock().unwrap() {
            return Err(DomainError::service_unavailable("no database"));
        }
        Ok(self.links.lock().unwrap().clone())
    }
}

#[async_trait]
impl IdpPluginClient for Around {
    async fn get_user(
        &self,
        ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, Failure> {
        let user = req.user_id;
        let subject = [ctx.subject_id(), ctx.subject_tenant_id()];
        self.reads.lock().unwrap().push((user, subject));
        if *self.silent.lock().unwrap() == Some(user) {
            std::future::pending::<()>().await;
        }
        let panics_at = *self.panics_at.lock().unwrap();
        assert_ne!(panics_at, Some(user), "a defect of the plugin");
        if *self.deleted_meanwhile.lock().unwrap() == Some(user) {
            let tenant = req.tenant_context.tenant_id;
            self.deletions.insert(tenant, user, DeletionPhase::Pending);
        }
        if let Some(failure) = self.broken.lock().unwrap().get(&user) {
            return Err(failure.clone());
        }
        if self.exist.lock().unwrap().contains(&user) {
            Ok(IdpUser::new(user, "user"))
        } else {
            Err(Failure::NotFound {
                detail: format!("no {user}"),
            })
        }
    }
}

impl OrphanMetricsPort for Around {
    fn user_group_orphan_check(&self, outcome: OrphanCheckOutcome, number: u64) {
        *self.counted.lock().unwrap().entry(outcome).or_default() += number;
    }
}

#[domain_model]
struct Fixture {
    report: OrphanReport,
    around: Arc<Around>,
}

impl Fixture {
    /// Every one of these is in a user group of [`TENANT`], and the provider
    /// has those with `true`.
    fn new(users: &[(Uuid, bool)]) -> Self {
        Self::with(users, 20, true)
    }

    fn with(users: &[(Uuid, bool)], batch: u32, known_type: bool) -> Self {
        let around = Arc::new(Around::default());
        for (user, exists) in users {
            around.links.lock().unwrap().push(linked(*user));
            if *exists {
                around.exist.lock().unwrap().insert(*user);
            }
        }
        let tenants = Arc::new(FakeTenantRepo::new());
        for (tenant, status) in [
            (TENANT, TenantStatus::Active),
            (SUSPENDED, TenantStatus::Suspended),
            (DELETED, TenantStatus::Deleted),
        ] {
            seed_tenant(&tenants, tenant, status);
        }
        let registry = MockTypesRegistry::new();
        if known_type {
            registry.seed(TENANT_TYPE, json!({ "type": "object" }));
        }
        let registry = Arc::new(registry);
        let point_read = UserPointRead::new(
            tenants as _,
            Arc::clone(&around) as _,
            Arc::clone(&registry) as _,
        );
        let report = OrphanReport::new(
            Arc::clone(&around) as _,
            Arc::clone(&around.deletions) as _,
            point_read,
            registry,
            Arc::clone(&around) as _,
            batch,
        );
        Self { report, around }
    }

    async fn run(&self) {
        self.report.run(Instant::now() + LIMIT).await;
    }

    /// Who was asked about since the last time.
    fn reads(&self) -> Vec<Uuid> {
        let reads = std::mem::take(&mut *self.around.reads.lock().unwrap());
        reads.into_iter().map(|(user, _)| user).collect()
    }

    #[track_caller]
    fn assert_counted(&self, expected: &[(OrphanCheckOutcome, u64)]) {
        let counted = std::mem::take(&mut *self.around.counted.lock().unwrap());
        assert_eq!(counted, expected.iter().copied().collect());
    }
}

// ---- What is reported ------------------------------------------------------

#[tracing_test::traced_test]
#[tokio::test]
async fn missing_users_are_counted_and_named_in_a_debug_line_only() {
    let (gone, also_gone) = (user(1), user(3));
    let f = Fixture::new(&[(gone, false), (user(2), true), (also_gone, false)]);

    f.run().await;

    f.assert_counted(&[(Present, 1), (Absent, 2)]);
    logs_assert(|lines| {
        let about_users: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("am.lifecycle") || line.contains("am.events"))
            .collect();
        let [info, debug] = about_users[..] else {
            return Err(format!("expected two lines, got {about_users:?}"));
        };
        // The ids of users belong into this target only.
        if !(info.contains("am.lifecycle") && debug.contains("am.events")) {
            return Err(format!("another target: {about_users:?}"));
        }
        if !(info.contains("INFO") && info.contains("users=2")) {
            return Err(format!("no number in: {info}"));
        }
        for id in [gone, also_gone].map(|id| id.to_string()) {
            if !(debug.contains("DEBUG") && debug.contains(&id)) {
                return Err(format!("no {id} in: {debug}"));
            }
            let named = lines.iter().filter(|line| line.contains(&id)).count();
            if named != 1 {
                return Err(format!("{id} is in {named} lines"));
            }
        }
        Ok(())
    });
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_pass_without_a_missing_user_says_nothing() {
    let f = Fixture::new(&[(user(1), true)]);

    f.run().await;

    f.assert_counted(&[(Present, 1)]);
    assert!(!logs_contain("am.lifecycle"));
}

/// A failure is not "not found". The user after it is not asked about any more,
/// and what was found before stays true.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_failure_of_the_provider_ends_the_pass_and_says_nothing_about_the_user() {
    let detail = || "for alice@example.com".to_owned();
    for failure in [
        Failure::Unavailable { detail: detail() },
        Failure::UnsupportedOperation { detail: detail() },
        Failure::InvalidRecord { detail: detail() },
        Failure::Rejected { detail: detail() },
    ] {
        let users = [(user(1), false), (user(2), true), (user(3), false)];
        let f = Fixture::new(&users);
        let kind = failure.as_metric_label();
        f.around.broken.lock().unwrap().insert(user(2), failure);

        f.run().await;

        f.assert_counted(&[(Absent, 1), (Failed, 1)]);
        assert_eq!(f.reads(), [user(1), user(2)], "{kind}");
        assert!(logs_contain(&format!("reason=identity provider: {kind}")));
    }
    assert!(!logs_contain("alice"), "the text of the provider");
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_does_not_answer_ends_the_pass_at_its_limit() {
    let f = Fixture::new(&[(user(1), false), (user(2), false), (user(3), false)]);
    *f.around.silent.lock().unwrap() = Some(user(2));
    let start = Instant::now();

    f.run().await;

    assert_eq!(start.elapsed(), LIMIT);
    f.assert_counted(&[(Absent, 1), (Failed, 1)]);
}

/// The next pass starts at another user.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_panic_of_the_provider_ends_the_pass_like_a_failure() {
    let f = Fixture::new(&[(user(1), false), (user(2), false), (user(3), false)]);
    *f.around.panics_at.lock().unwrap() = Some(user(2));

    f.run().await;

    f.assert_counted(&[(Absent, 1), (Failed, 1)]);
    assert_eq!(f.reads(), [user(1), user(2)]);
    assert!(logs_contain("panicked"));
}

/// The answers of AM's own database and of the types registry are missing.
#[tokio::test]
async fn without_the_links_or_the_type_of_the_tenant_nobody_is_missing() {
    let f = Fixture::new(&[(user(1), false)]);
    *f.around.down.lock().unwrap() = true;
    f.run().await;
    f.assert_counted(&[(Failed, 1)]);

    let f = Fixture::with(&[(user(1), false)], 20, false);
    f.run().await;
    f.assert_counted(&[(Failed, 1)]);
    assert!(f.reads().is_empty());
}

/// The links were read first. Then an administrator has deleted the user, and
/// the links go without anybody's help.
#[tokio::test]
async fn a_user_who_is_deleted_during_the_pass_is_not_missing() {
    let f = Fixture::new(&[(user(1), false), (user(2), false)]);
    *f.around.deleted_meanwhile.lock().unwrap() = Some(user(1));

    f.run().await;

    f.assert_counted(&[(Absent, 1)]);
}

#[tokio::test]
async fn a_suspended_tenant_is_checked_and_a_deleted_one_is_left_out() {
    let f = Fixture::new(&[]);
    let links = [DELETED, Uuid::from_u128(0xD), SUSPENDED].map(|tenant_id| LinkedUser {
        tenant_id,
        user_id: user(1),
    });
    f.around.links.lock().unwrap().extend(links);

    f.run().await;

    f.assert_counted(&[(Absent, 1)]);
    assert_eq!(f.reads(), [user(1)]);
}

// ---- Who is asked about ----------------------------------------------------

/// With ids that begin with a time, a random place would nearly always be before the
/// first user, and most of the others would never have a turn.
#[tokio::test]
async fn a_pass_goes_on_after_the_last_user_of_the_one_before() {
    let f = Fixture::with(&[(user(1), true), (user(2), true)], 7, true);

    f.run().await;
    f.run().await;

    let asked = f.around.asked.lock().unwrap();
    let [(_, 7), (after, 7)] = asked[..] else {
        panic!("two reads of 7 users, got {asked:?}");
    };
    assert_eq!(after, linked(user(2)));
    let system = [AM_SYSTEM_ACTOR_UUID, TENANT];
    let expected = [user(1), user(2), user(1), user(2)].map(|user| (user, system));
    assert_eq!(f.around.reads.lock().unwrap()[..], expected);
}

/// Every replica has a place of its own, and a process that starts again and again
/// must not check the first users only.
#[tokio::test]
async fn the_first_pass_of_a_process_begins_at_a_random_place() {
    let first = async || {
        let f = Fixture::new(&[(user(1), true)]);
        f.run().await;
        let asked = f.around.asked.lock().unwrap();
        asked[0].0.user_id
    };

    assert_ne!(first().await, first().await);
}

/// Otherwise nobody behind a record that is broken for good would have a turn.
#[tokio::test(start_paused = true)]
async fn a_pass_goes_on_behind_a_user_about_whom_there_was_no_answer() {
    let users = [(user(1), true), (user(2), true), (user(3), true)];
    let detail = "the record has two tenants".to_owned();
    let broken = Fixture::new(&users);
    let failure = Failure::InvalidRecord { detail };
    broken
        .around
        .broken
        .lock()
        .unwrap()
        .insert(user(2), failure);
    let silent = Fixture::new(&users);
    *silent.around.silent.lock().unwrap() = Some(user(2));
    let panics = Fixture::new(&users);
    *panics.around.panics_at.lock().unwrap() = Some(user(2));

    for f in [broken, silent, panics] {
        f.run().await;
        f.run().await;

        let asked = f.around.asked.lock().unwrap();
        assert_eq!(asked[1].0, linked(user(2)));
    }
}

#[tokio::test]
async fn a_batch_of_zero_turns_the_report_off() {
    let f = Fixture::with(&[(user(1), false)], 0, true);

    f.run().await;

    assert!(f.around.asked.lock().unwrap().is_empty());
    assert!(f.reads().is_empty());
    f.assert_counted(&[]);
}
