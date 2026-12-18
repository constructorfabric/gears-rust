//! What a sequence looks like once it reaches the wire.
//!
//! `Sequence` is a newtype over `i64` and the serde representation is meant to
//! be indistinguishable from the integer it wraps. That claim is only checkable
//! where a sequence actually renders, which is here: the SDK's own `Event`
//! derives nothing but `Debug` and `Clone`, deliberately, because wire
//! (de)serialization is the transport's concern rather than the model's.

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use uuid::Uuid;

use super::dto::EventPayloadDto;
use crate::domain::model::{Event, Sequence};

fn occurred_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0)
        .single()
        .expect("a fixed instant")
}

fn event(sequence: Option<Sequence>) -> Event {
    Event {
        id: Uuid::nil(),
        r#type: gts::GtsTypeId::try_new(toolkit_gts::gts_id!(
            "gts.cf.core.events.event.v1~x.eb.orders.created.v1~"
        ))
        .expect("valid GTS type id"),
        topic: toolkit_gts::GtsInstanceId::try_new(
            "gts.cf.core.events.topic.v1~x.eb.orders.acme.v1",
        )
        .expect("static gts id is valid"),
        subject_tenant: Uuid::nil(),
        source: "wire".to_owned(),
        subject: "order-1".to_owned(),
        subject_type: gts::GtsTypeId::new("gts.x.eb.dto.subject.v1~"),
        subject_owner: None,
        occurred_at: occurred_at(),
        trace_parent: None,
        data: json!({ "n": 1 }),
        meta: None,
        ingest: None,
        partition: Some(0),
        sequence,
        sequence_time: None,
    }
}

/// A stamped sequence renders as a bare JSON number, not as an object or a
/// string - the whole body is asserted so a wrapper appearing anywhere in it
/// would fail here.
#[test]
fn a_stamped_sequence_renders_as_a_bare_number() {
    let dto = EventPayloadDto::from(event(Some(Sequence::assigned(42))));

    assert_eq!(
        serde_json::to_value(&dto).expect("the DTO must serialise"),
        json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "type": "gts.cf.core.events.event.v1~x.eb.orders.created.v1~",
            "subject_tenant": "00000000-0000-0000-0000-000000000000",
            "source": "wire",
            "subject": "order-1",
            "subject_type": "gts.x.eb.dto.subject.v1~",
            "occurred_at": "2026-09-07T12:00:00Z",
            "data": { "n": 1 },
            "partition": 0,
            "sequence": 42,
            "sequence_time": null,
        })
    );
}

/// An event the broker has not yet stamped renders `null`, which is what makes
/// "no sequence" distinguishable from `Sequence::NONE` on the wire.
#[test]
fn an_unstamped_sequence_renders_null() {
    let dto = EventPayloadDto::from(event(None));

    assert_eq!(
        serde_json::to_value(&dto).expect("the DTO must serialise")["sequence"],
        json!(null)
    );
}

/// The type is 64-bit and stays 64-bit across the crossing: a value past
/// `i32::MAX` survives rather than truncating or being emitted as a string.
#[test]
fn a_sequence_beyond_32_bits_survives_the_crossing() {
    let beyond = i64::from(i32::MAX) + 1;
    let dto = EventPayloadDto::from(event(Some(Sequence::assigned(beyond))));

    assert_eq!(
        serde_json::to_value(&dto).expect("the DTO must serialise")["sequence"],
        json!(2_147_483_648_i64)
    );
}

/// A delivered event names its owner and never its ingest stamp; an unowned
/// event leaves the owner out.
#[test]
fn a_delivered_event_carries_its_owner_and_never_its_ingest_stamp() {
    let stamp = Some(crate::domain::model::IngestStamp {
        tenant: Uuid::from_u128(0x7e),
        actor: Uuid::from_u128(0xac),
    });
    let owned = Event {
        subject_owner: Some(Uuid::from_u128(0x0e)),
        ingest: stamp,
        ..event(Some(Sequence::assigned(1)))
    };
    let unowned = Event {
        ingest: stamp,
        ..event(Some(Sequence::assigned(2)))
    };

    let bodies = [owned, unowned].map(|event| {
        serde_json::to_value(EventPayloadDto::from(event)).expect("the DTO must serialise")
    });

    assert_eq!(
        bodies,
        [
            json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "type": "gts.cf.core.events.event.v1~x.eb.orders.created.v1~",
                "subject_tenant": "00000000-0000-0000-0000-000000000000",
                "source": "wire",
                "subject": "order-1",
                "subject_type": "gts.x.eb.dto.subject.v1~",
                "subject_owner": "00000000-0000-0000-0000-00000000000e",
                "occurred_at": "2026-09-07T12:00:00Z",
                "data": { "n": 1 },
                "partition": 0,
                "sequence": 1,
                "sequence_time": null,
            }),
            json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "type": "gts.cf.core.events.event.v1~x.eb.orders.created.v1~",
                "subject_tenant": "00000000-0000-0000-0000-000000000000",
                "source": "wire",
                "subject": "order-1",
                "subject_type": "gts.x.eb.dto.subject.v1~",
                "occurred_at": "2026-09-07T12:00:00Z",
                "data": { "n": 1 },
                "partition": 0,
                "sequence": 2,
                "sequence_time": null,
            }),
        ]
    );
}

/// A delivered event with no owner, no trace context and no body carries none
/// of them on the wire: a no-value optional member is absent, never `null`.
#[test]
fn a_delivered_event_omits_its_no_value_optional_members() {
    let event = Event {
        data: serde_json::Value::Null,
        sequence_time: Some(occurred_at()),
        ..event(Some(Sequence::assigned(1)))
    };

    assert_eq!(
        serde_json::to_value(EventPayloadDto::from(event)).expect("the DTO must serialise"),
        json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "type": "gts.cf.core.events.event.v1~x.eb.orders.created.v1~",
            "subject_tenant": "00000000-0000-0000-0000-000000000000",
            "source": "wire",
            "subject": "order-1",
            "subject_type": "gts.x.eb.dto.subject.v1~",
            "occurred_at": "2026-09-07T12:00:00Z",
            "partition": 0,
            "sequence": 1,
            "sequence_time": "2026-09-07T12:00:00Z",
        })
    );
}

/// The skip only hides a no-value member: an event that carries an owner and a
/// trace parent delivers both.
#[test]
fn an_event_with_a_set_owner_and_trace_parent_delivers_both() {
    let event = Event {
        subject_owner: Some(Uuid::from_u128(0x0e)),
        trace_parent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned()),
        sequence_time: Some(occurred_at()),
        ..event(Some(Sequence::assigned(7)))
    };

    assert_eq!(
        serde_json::to_value(EventPayloadDto::from(event)).expect("the DTO must serialise"),
        json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "type": "gts.cf.core.events.event.v1~x.eb.orders.created.v1~",
            "subject_tenant": "00000000-0000-0000-0000-000000000000",
            "source": "wire",
            "subject": "order-1",
            "subject_type": "gts.x.eb.dto.subject.v1~",
            "subject_owner": "00000000-0000-0000-0000-00000000000e",
            "occurred_at": "2026-09-07T12:00:00Z",
            "trace_parent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            "data": { "n": 1 },
            "partition": 0,
            "sequence": 7,
            "sequence_time": "2026-09-07T12:00:00Z",
        })
    );
}
