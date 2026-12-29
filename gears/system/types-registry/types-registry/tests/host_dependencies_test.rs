//! What linking the registry brings into a host besides the registry.

use toolkit::discovery::ConsumerRegistration;
use types_registry::TypesRegistryGear;

/// The registry consumes no other gear, and nothing it links may do so on its
/// behalf.
///
/// A crate registers the gears it consumes at link time, and the host waits for
/// each before it reports ready. Every embedded host runs the registry, so an
/// SDK linked for its GTS documents alone would make all of them wait for a
/// gear that few of them have. `cluster-sdk` is such an SDK: with its
/// `grpc-client` feature, which any crate of the same build may enable, it
/// registers the `cluster` gear.
#[test]
fn the_registry_adds_no_consumed_gear_to_its_host() {
    // Named so that the gear, and all it reaches, is linked.
    let _gear = TypesRegistryGear::default();
    let consumed: Vec<_> = toolkit::inventory::iter::<ConsumerRegistration>
        .into_iter()
        .map(|consumer| (consumer.owner_gear, consumer.dep_gear))
        .collect();
    assert_eq!(consumed, []);
}
