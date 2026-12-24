#![allow(clippy::unwrap_used, clippy::expect_used)]

use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::service::{DbProvider, ServiceConfig};
use crate::test_support::{build_services, ctx_allow_tenants, ctx_deny_all, inmem_db, seed_user};
use users_info_sdk::{NewAddress, NewCity, NewUser, UserPatch};

#[tokio::test]
async fn tenant_scope_only_sees_its_tenant() {
    let db = inmem_db().await;
    let tenant1 = Uuid::new_v4();
    let tenant2 = Uuid::new_v4();

    let user1 = Uuid::new_v4();
    let user2 = Uuid::new_v4();
    let conn = db.conn().unwrap();
    seed_user(&conn, user1, tenant1, "u1@example.com", "U1").await;
    seed_user(&conn, user2, tenant2, "u2@example.com", "U2").await;

    let services = build_services(db, ServiceConfig::default());
    let ctx_t1 = ctx_allow_tenants(&[tenant1]);

    let page = services
        .users
        .list_users_page(&ctx_t1, &toolkit_odata::ODataQuery::default())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].tenant_id, tenant1);
}

#[tokio::test]
async fn deny_all_returns_forbidden() {
    let db = inmem_db().await;
    let tenant = Uuid::new_v4();
    let conn = db.conn().unwrap();
    seed_user(&conn, Uuid::new_v4(), tenant, "u@example.com", "U").await;

    let services = build_services(db, ServiceConfig::default());
    let ctx = ctx_deny_all();

    // Anonymous context has no tenant → mock returns empty constraints
    // → Decision Matrix: require_constraints=true + empty → ConstraintsRequiredButAbsent → Forbidden
    let result = services
        .users
        .list_users_page(&ctx, &toolkit_odata::ODataQuery::default())
        .await;
    let err = result.unwrap_err();
    assert!(
        matches!(err, DomainError::Forbidden),
        "Expected DomainError::Forbidden for anonymous context, got: {err:?}"
    );
}

#[tokio::test]
async fn create_user_with_transaction() {
    let db = inmem_db().await;
    let tenant_id = Uuid::new_v4();

    let services = build_services(db, ServiceConfig::default());
    // Use a context with tenants, not root, because insert requires tenant scope
    let ctx = ctx_allow_tenants(&[tenant_id]);

    let new_user = NewUser {
        id: None,
        tenant_id,
        email: "test@example.com".to_owned(),
        display_name: "Test User".to_owned(),
    };

    let result = services.users.create_user(&ctx, new_user).await;
    assert!(result.is_ok(), "create_user failed: {:?}", result.err());

    let created = result.unwrap();
    assert_eq!(created.email, "test@example.com");
    assert_eq!(created.display_name, "Test User");
    assert_eq!(created.tenant_id, tenant_id);
}

#[tokio::test]
async fn dbprovider_transaction_smoke() {
    use crate::domain::repos::UsersRepository;
    use crate::infra::storage::OrmUsersRepository;
    use toolkit_security::AccessScope;

    let provider = DbProvider::new(inmem_db().await);
    let tenant_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();

    provider
        .transaction(async |tx| {
            seed_user(tx, user_id, tenant_id, "commit@example.com", "Tx User").await;
            Ok(())
        })
        .await
        .unwrap();

    let repo = OrmUsersRepository::new(ServiceConfig::default().limit_cfg());
    let scope = AccessScope::for_tenants(vec![tenant_id]);
    let conn = provider.conn().unwrap();
    assert!(repo.get(&conn, &scope, user_id).await.unwrap().is_some());
}

#[tokio::test]
async fn domain_error_rolls_back_the_insert() {
    use crate::domain::repos::UsersRepository;
    use crate::infra::storage::OrmUsersRepository;
    use toolkit_db::secure::TxConfig;
    use toolkit_security::AccessScope;

    let provider = DbProvider::new(inmem_db().await);
    let repo = OrmUsersRepository::new(ServiceConfig::default().limit_cfg());
    let tenant_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let scope = AccessScope::for_tenants(vec![tenant_id]);

    let result = provider
        .transaction(async |tx| {
            seed_user(tx, user_id, tenant_id, "tx@example.com", "Tx User").await;
            assert!(repo.get(tx, &scope, user_id).await?.is_some());
            Err::<(), _>(DomainError::Forbidden)
        })
        .await;
    assert!(matches!(result, Err(DomainError::Forbidden)));

    let persisted = provider
        .transaction_with_config(TxConfig::read_only(), async |tx| {
            repo.get(tx, &scope, user_id).await
        })
        .await
        .unwrap();
    assert!(persisted.is_none());
}

#[tokio::test]
async fn retry_preserves_typed_database_errors_and_rolls_back_before_replay() {
    use sea_orm::{DbErr, RuntimeErr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use toolkit_db::secure::{ScopeError, TxConfig};
    use toolkit_db::{DbError, HasRetrySource};

    let provider = DbProvider::new(inmem_db().await);
    let tenant_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let attempts = AtomicUsize::new(0);
    let busy = || {
        DbErr::Exec(RuntimeErr::Internal(
            "error returned from database: (code: 5) database is locked".to_owned(),
        ))
    };

    provider
        .transaction_with_retry(TxConfig::serializable(), async |tx| {
            // Reusing the ID would fail if either rejected attempt persisted its insert.
            seed_user(tx, user_id, tenant_id, "retry@example.com", "Retry").await;
            match attempts.fetch_add(1, Ordering::Relaxed) {
                0 => Err(DomainError::from(ScopeError::Db(busy()))),
                1 => Err(DomainError::from(DbError::Sea(busy()))),
                _ => Ok(()),
            }
        })
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
    assert!(DomainError::Forbidden.retry_source().is_none());
    assert!(
        DomainError::from(ScopeError::Denied("access denied"))
            .retry_source()
            .is_none()
    );
    assert!(
        DomainError::database(busy().to_string())
            .retry_source()
            .is_none()
    );
}

#[tokio::test]
async fn create_and_update_reject_another_tenants_email() {
    let db = inmem_db().await;
    let tenant_id = Uuid::new_v4();
    let ctx = ctx_allow_tenants(&[tenant_id]);
    let email = "taken@example.com";
    seed_user(
        &db.conn().unwrap(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        email,
        "Other",
    )
    .await;
    let services = build_services(db, ServiceConfig::default());
    let new_user = |email: &str| NewUser {
        id: None,
        tenant_id,
        email: email.to_owned(),
        display_name: "Original".to_owned(),
    };

    let result = services.users.create_user(&ctx, new_user(email)).await;
    assert!(
        matches!(result, Err(DomainError::EmailAlreadyExists { email: value }) if value == email)
    );

    let user = services
        .users
        .create_user(&ctx, new_user("free@example.com"))
        .await
        .unwrap();
    let result = services
        .users
        .update_user(
            &ctx,
            user.id,
            UserPatch {
                email: Some(email.to_owned()),
                display_name: Some("Changed".to_owned()),
            },
        )
        .await;
    assert!(
        matches!(result, Err(DomainError::EmailAlreadyExists { email: value }) if value == email)
    );
    let unchanged = services.users.get_user(&ctx, user.id).await.unwrap();
    assert_eq!(unchanged.email, user.email);
    assert_eq!(unchanged.display_name, user.display_name);
}

#[tokio::test]
async fn create_rejects_an_id_already_used_in_another_tenant() {
    let db = inmem_db().await;
    let id = Uuid::new_v4();
    seed_user(
        &db.conn().unwrap(),
        id,
        Uuid::new_v4(),
        "taken@example.com",
        "Other",
    )
    .await;

    let tenant_id = Uuid::new_v4();
    let services = build_services(db, ServiceConfig::default());
    let result = services
        .users
        .create_user(
            &ctx_allow_tenants(&[tenant_id]),
            NewUser {
                id: Some(id),
                tenant_id,
                email: "free@example.com".to_owned(),
                display_name: "New".to_owned(),
            },
        )
        .await;
    assert!(matches!(result, Err(DomainError::Validation { field, .. }) if field == "id"));
}

/// Simulate another writer between the owner prefetch and the PDP response.
/// Reusing the ID in another tenant must invalidate even a grant covering both tenants.
struct ReplaceDuringAuthorization {
    db: toolkit_db::Db,
    id: Uuid,
    owner: Uuid,
    replacement_owner: Uuid,
}

#[async_trait::async_trait]
impl authz_resolver_sdk::AuthZResolverApi for ReplaceDuringAuthorization {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, toolkit_canonical_errors::CanonicalError>
    {
        use crate::domain::repos::UsersRepository;
        use crate::infra::storage::OrmUsersRepository;
        use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
        use toolkit_security::{AccessScope, pep_properties};

        assert_eq!(
            request
                .resource
                .properties
                .get(pep_properties::OWNER_TENANT_ID),
            Some(&serde_json::json!(self.owner)),
        );

        let conn = self.db.conn().unwrap();
        let repo = OrmUsersRepository::new(ServiceConfig::default().limit_cfg());
        let scope = AccessScope::for_tenants(vec![self.owner]);
        assert!(repo.delete(&conn, &scope, self.id).await.unwrap());
        seed_user(
            &conn,
            self.id,
            self.replacement_owner,
            "new@example.com",
            "Replacement",
        )
        .await;
        let grant = InPredicate::new(
            pep_properties::OWNER_TENANT_ID,
            [self.owner, self.replacement_owner],
        );
        Ok(authz_resolver_sdk::EvaluationResponse {
            decision: true,
            context: authz_resolver_sdk::EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(grant)],
                }],
                ..Default::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, toolkit_canonical_errors::CanonicalError>
    {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tokio::test]
async fn update_reads_the_latest_record_and_rechecks_ownership_after_authorization() {
    use crate::test_support::build_services_with_authz;
    use std::sync::Arc;

    let owner = Uuid::new_v4();
    let ctx = ctx_allow_tenants(&[owner]);
    for replacement_owner in [owner, Uuid::new_v4()] {
        let db = inmem_db().await;
        let id = Uuid::new_v4();
        seed_user(
            &db.conn().unwrap(),
            id,
            owner,
            "old@example.com",
            "Original",
        )
        .await;
        let authz = Arc::new(ReplaceDuringAuthorization {
            db: db.clone(),
            id,
            owner,
            replacement_owner,
        });
        let services = build_services_with_authz(db.clone(), ServiceConfig::default(), authz);
        let result = services
            .users
            .update_user(
                &ctx,
                id,
                UserPatch {
                    email: None,
                    display_name: Some("Patched".to_owned()),
                },
            )
            .await;

        let reader = build_services(db, ServiceConfig::default());
        let persisted = reader
            .users
            .get_user(&ctx_allow_tenants(&[replacement_owner]), id)
            .await
            .unwrap();
        assert_eq!(persisted.email, "new@example.com");
        if owner == replacement_owner {
            let updated = result.unwrap();
            assert_eq!(updated.email, persisted.email);
            assert_eq!(persisted.display_name, "Patched");
        } else {
            assert!(
                matches!(result, Err(DomainError::UserNotFound { id: missing }) if missing == id)
            );
            assert_eq!(persisted.display_name, "Replacement");
        }
    }
}

#[tokio::test]
async fn create_address_validates_user_exists() {
    let db = inmem_db().await;
    let tenant_id = Uuid::new_v4();

    let services = build_services(db.clone(), ServiceConfig::default());
    let ctx = ctx_allow_tenants(&[tenant_id]);

    let bogus_user_id = Uuid::new_v4();
    let result = services
        .addresses
        .create_address(
            &ctx,
            NewAddress {
                id: None,
                tenant_id,
                user_id: bogus_user_id,
                city_id: Uuid::new_v4(),
                street: "Nowhere St".to_owned(),
                postal_code: "00000".to_owned(),
            },
        )
        .await;

    assert!(result.is_err(), "Expected error for non-existent user");
}

#[tokio::test]
async fn create_address_forces_user_tenant() {
    let db = inmem_db().await;
    let tenant_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let conn = db.conn().unwrap();
    seed_user(&conn, user_id, tenant_id, "addr@example.com", "Addr User").await;

    let services = build_services(db.clone(), ServiceConfig::default());
    let ctx = ctx_allow_tenants(&[tenant_id]);

    // Create a city in the same tenant
    let city = services
        .cities
        .create_city(
            &ctx,
            NewCity {
                id: None,
                tenant_id,
                name: "Test City".to_owned(),
                country: "TC".to_owned(),
            },
        )
        .await
        .unwrap();

    // Pass a different tenant_id in NewAddress — the service must override it
    let different_tenant = Uuid::new_v4();
    let created = services
        .addresses
        .create_address(
            &ctx,
            NewAddress {
                id: None,
                tenant_id: different_tenant,
                user_id,
                city_id: city.id,
                street: "123 Main St".to_owned(),
                postal_code: "12345".to_owned(),
            },
        )
        .await
        .unwrap();

    assert_eq!(
        created.tenant_id, tenant_id,
        "Address tenant must match user's tenant, not the request"
    );
}

#[tokio::test]
async fn put_user_address_creates_then_updates() {
    let db = inmem_db().await;
    let tenant_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let conn = db.conn().unwrap();
    seed_user(&conn, user_id, tenant_id, "put@example.com", "Put User").await;

    let services = build_services(db.clone(), ServiceConfig::default());
    let ctx = ctx_allow_tenants(&[tenant_id]);

    let city = services
        .cities
        .create_city(
            &ctx,
            NewCity {
                id: None,
                tenant_id,
                name: "City A".to_owned(),
                country: "CA".to_owned(),
            },
        )
        .await
        .unwrap();

    // First PUT — should create
    let created = services
        .addresses
        .put_user_address(
            &ctx,
            user_id,
            NewAddress {
                id: None,
                tenant_id,
                user_id,
                city_id: city.id,
                street: "First St".to_owned(),
                postal_code: "11111".to_owned(),
            },
        )
        .await
        .unwrap();

    assert_eq!(created.street, "First St");
    assert_eq!(created.tenant_id, tenant_id);

    // Second PUT — should update
    let updated = services
        .addresses
        .put_user_address(
            &ctx,
            user_id,
            NewAddress {
                id: None,
                tenant_id,
                user_id,
                city_id: city.id,
                street: "Second St".to_owned(),
                postal_code: "22222".to_owned(),
            },
        )
        .await
        .unwrap();

    assert_eq!(updated.id, created.id, "Should update the same address");
    assert_eq!(updated.street, "Second St");
    assert_eq!(updated.postal_code, "22222");
}

/// A permitted LIST whose scope matches nothing is an empty page, not a
/// denial; a live OR branch still lists the caller's tenant. The query is
/// still validated, and an explicit PDP denial stays a denial.
#[tokio::test]
async fn list_with_empty_scope_is_an_empty_page() {
    use crate::test_support::{DenyAllAuthZResolver, build_services_with_authz};
    use authz_resolver_sdk::test_support::EmptyScopePdp;
    use std::sync::Arc;
    use toolkit_odata::ODataQuery;

    let db = inmem_db().await;
    let seeder = build_services(db.clone(), ServiceConfig::default());
    let mut rows = Vec::new();
    for tenant in [Uuid::new_v4(), Uuid::new_v4()] {
        let ctx = ctx_allow_tenants(&[tenant]);
        let user_id = Uuid::new_v4();
        seed_user(
            &db.conn().unwrap(),
            user_id,
            tenant,
            &format!("{user_id}@example.com"),
            "U",
        )
        .await;
        let city = seeder
            .cities
            .create_city(
                &ctx,
                NewCity {
                    id: None,
                    tenant_id: tenant,
                    name: "C".to_owned(),
                    country: "K".to_owned(),
                },
            )
            .await
            .unwrap();
        let address = seeder
            .addresses
            .create_address(
                &ctx,
                NewAddress {
                    id: None,
                    tenant_id: tenant,
                    user_id,
                    city_id: city.id,
                    street: "Main St".to_owned(),
                    postal_code: "12345".to_owned(),
                },
            )
            .await
            .unwrap();
        rows.push((tenant, user_id, city.id, address.id));
    }
    let (tenant, user_id, city_id, address_id) = rows[0];
    let ctx = ctx_allow_tenants(&[tenant]);
    let bad_order =
        ODataQuery::default().with_order(toolkit::api::odata::parse_orderby("nope asc").unwrap());

    for live in [false, true] {
        let services = build_services_with_authz(
            db.clone(),
            ServiceConfig::default(),
            Arc::new(EmptyScopePdp { live }),
        );
        let expect = |id: Uuid| if live { vec![id] } else { vec![] };

        let users = services
            .users
            .list_users_page(&ctx, &ODataQuery::default())
            .await
            .expect("a permitted LIST succeeds even when its scope is empty");
        let ids: Vec<Uuid> = users.items.iter().map(|u| u.id).collect();
        assert_eq!(ids, expect(user_id), "users, live: {live}");

        let cities = services
            .cities
            .list_cities_page(&ctx, &ODataQuery::default())
            .await
            .expect("a permitted LIST succeeds even when its scope is empty");
        let ids: Vec<Uuid> = cities.items.iter().map(|c| c.id).collect();
        assert_eq!(ids, expect(city_id), "cities, live: {live}");

        let addresses = services
            .addresses
            .list_addresses_page(&ctx, &ODataQuery::default())
            .await
            .expect("a permitted LIST succeeds even when its scope is empty");
        let ids: Vec<Uuid> = addresses.items.iter().map(|a| a.id).collect();
        assert_eq!(ids, expect(address_id), "addresses, live: {live}");

        assert!(
            services
                .users
                .list_users_page(&ctx, &bad_order)
                .await
                .is_err()
        );
        assert!(
            services
                .cities
                .list_cities_page(&ctx, &bad_order)
                .await
                .is_err()
        );
        assert!(
            services
                .addresses
                .list_addresses_page(&ctx, &bad_order)
                .await
                .is_err()
        );
    }

    let denied = build_services_with_authz(
        db.clone(),
        ServiceConfig::default(),
        Arc::new(DenyAllAuthZResolver),
    );
    let err = denied
        .cities
        .list_cities_page(&ctx, &ODataQuery::default())
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Forbidden), "{err:?}");
}
