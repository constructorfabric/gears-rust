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
