//! The models of the contract are JSON objects and nothing else.
//!
//! `serde` reads a struct also from an array that has the values in the order of
//! the fields. So `[[]]` would be a set without groups, and `["absent",false]` a group
//! that is not there. A body that is no answer must not look like one.

use serde::Deserializer;
use serde::de::Visitor;

/// Reads a struct from the map of `D` only.
pub struct ObjectOnly<D>(
    /// The deserializer with the model.
    pub D,
);

impl<'de, D: Deserializer<'de>> Deserializer<'de> for ObjectOnly<D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.0.deserialize_map(visitor)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
        unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier
        ignored_any
    }
}

/// Implements `Deserialize` for a model through [`ObjectOnly`]. The fields must be
/// those of the model: the compiler refuses a missing or a wrong one. With
/// `deny_unknown_fields` the model refuses a field that it does not have. The same
/// attribute on the model itself puts this into the `OpenAPI` schema.
macro_rules! object_only {
    ($name:literal, $model:ident { $($field:ident: $ty:ty),+ } $(, $deny:ident)?) => {
        impl<'de> serde::Deserialize<'de> for $model {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(serde::Deserialize)]
                #[serde(remote = $name $(, $deny)?)]
                struct Fields {
                    $($field: $ty),+
                }
                Fields::deserialize($crate::json::ObjectOnly(deserializer))
            }
        }
    };
}
pub(crate) use object_only;
