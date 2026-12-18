use event_broker_sdk::TxProducerSetup;
use toolkit_db::outbox::OutboxBuilder;

fn wire(setup: TxProducerSetup, a: OutboxBuilder, b: OutboxBuilder) {
    let _ = setup.register(a);
    let _ = setup.start(b);
}

fn main() {}
