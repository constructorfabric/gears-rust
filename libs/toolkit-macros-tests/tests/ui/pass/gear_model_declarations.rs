// `#[gear]` arguments in the shapes real gears write them, read through
// `toolkit-macro-model`: Event Broker's explicit `lifecycle(..., stop_timeout)`
// and empty `deps = []`, service-discovery's `one_per_installation = true`, and
// a legacy `deps` entry whose registered name comes from the model's rule.
use anyhow::Result;
use tokio_util::sync::CancellationToken;
use toolkit_macros::gear;

#[derive(Default)]
#[gear(
    name = "model-declarations",
    deps = [],
    capabilities = [stateful],
    lifecycle(entry = "serve", stop_timeout = "30s"),
    one_per_installation = true,
)]
pub struct Declarations;

impl Declarations {
    async fn serve(&self, _cancel: CancellationToken) -> Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl toolkit::Gear for Declarations {
    async fn init(&self, _ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

// A `deps` crate identifier: the macro re-exports the crate and registers the
// hyphenated name the model derives.
#[derive(Default)]
#[gear(name = "with-legacy-dep", deps = [tokio_util])]
pub struct WithLegacyDep;

#[async_trait::async_trait]
impl toolkit::Gear for WithLegacyDep {
    async fn init(&self, _ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

fn main() {
    assert_eq!(Declarations::MODULE_NAME, "model-declarations");
    assert_eq!(WithLegacyDep::MODULE_NAME, "with-legacy-dep");
}
