use toolkit_canonical_errors::CanonicalError;

use super::*;

#[tokio::test]
async fn simultaneous_registries_hold_only_their_requested_bases() -> Result<()> {
    let permission = GtsId::try_new("gts.cf.toolkit.authz.permission.v1~")?;
    let plugin = GtsId::try_new("gts.cf.toolkit.plugins.plugin.v1~")?;
    let first = TestRegistry::new(&[permission.as_ref()]).await?;
    let second = TestRegistry::new(&[plugin.as_ref()]).await?;

    for (registry, present, absent) in [
        (&first, &permission, &plugin),
        (&second, &plugin, &permission),
    ] {
        assert_eq!(registry.status(present).await?, LifecycleStatus::Active);
        assert_absent(registry, absent).await;
    }
    Ok(())
}

#[tokio::test]
async fn empty_registry_excludes_linked_platform_types() -> Result<()> {
    let empty = TestRegistry::new(&[]).await?;
    let permission = GtsId::try_new("gts.cf.toolkit.authz.permission.v1~")?;
    assert_absent(&empty, &permission).await;
    Ok(())
}

async fn assert_absent(registry: &TestRegistry, absent: &GtsId) {
    let Err(error) = registry.status(absent).await else {
        panic!("unrequested base {absent} was seeded");
    };
    assert!(
        matches!(error, CanonicalError::NotFound { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_fixture_debugs_without_its_handles() -> Result<()> {
    let registry = TestRegistry::new(&[]).await?;
    assert_eq!(format!("{registry:?}"), "TestRegistry { .. }");
    Ok(())
}

#[tokio::test]
async fn a_missing_base_fails_setup_with_its_identifier() {
    let missing = "gts.cf.test.unlinked.base.v1~";
    let Err(error) = TestRegistry::new(&[missing]).await else {
        panic!("an unlinked base should fail setup");
    };
    assert!(error.to_string().contains(missing), "{error:?}");
}

/// The configured registration policy applies, and only where it is set.
#[tokio::test]
async fn a_configured_registry_admits_the_vendor_its_policy_opens() -> Result<()> {
    let schema = |id: &str| {
        serde_json::json!({
            "$id": format!("gts://{id}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
        })
    };
    let config: TypesRegistryConfig = serde_json::from_value(serde_json::json!({
        "registration_policy": { "gts.acme.open.*": { "allowed_vendors": ["acme"] } }
    }))?;
    let publisher = || -> Result<PublisherContext> {
        Ok(PublisherContext {
            name: "testing-tests".to_owned(),
            version: env!("CARGO_PKG_VERSION").parse()?,
        })
    };
    let open = "gts.acme.open.docs.thing.v1~";
    let closed = "gts.acme.closed.docs.thing.v1~";

    let configured = TestRegistry::with_config(&[], config).await?;
    let document = [(GtsId::try_new(open)?, schema(open))];
    configured.publish(publisher()?, &document).await?;
    assert_eq!(
        configured.status(&GtsId::try_new(open)?).await?,
        LifecycleStatus::Active
    );

    let outside = [(GtsId::try_new(closed)?, schema(closed))];
    let by_default = TestRegistry::new(&[]).await?;
    for (registry, refused) in [(&configured, &outside), (&by_default, &document)] {
        let Err(error) = registry.publish(publisher()?, refused).await else {
            panic!("{} is outside the policy", refused[0].0);
        };
        assert!(
            format!("{error:#}").contains("REGISTRATION_POLICY_ALLOWED_VENDORS"),
            "{error:#}"
        );
    }
    Ok(())
}
