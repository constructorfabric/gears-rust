use event_broker_sdk::{DirectProducer, TxProducerRegistration};

fn main() {
    let _ = DirectProducer::builder().registration(TxProducerRegistration::Stateless);
}
