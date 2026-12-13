// `after` takes runtime gear names; a gear that is not linked is fine, because
// `after` only orders and links nothing.

#[toolkit::gear(
    name = "orders",
    after = ["tenant-resolver", "not-linked-anywhere"],
    capabilities = []
)]
#[derive(Default)]
pub struct OrdersGear;

#[async_trait::async_trait]
impl toolkit::Gear for OrdersGear {
    async fn init(&self, _ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

fn main() {}
