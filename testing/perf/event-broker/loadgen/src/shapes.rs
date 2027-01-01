//! Event bodies (`data`) for the `empty` and `flat` shapes, and the weighted
//! choice between a topic's event types.

use std::num::NonZeroUsize;

use serde_json::{Map, Value, json};

use crate::error::LoadgenError;

/// A body generator for one event type. Bodies are deterministic, so the value
/// is built once.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeGenerator {
    value: Value,
}

impl ShapeGenerator {
    /// The `empty` shape: `data` is `null`.
    #[must_use]
    pub fn empty() -> Self {
        Self { value: Value::Null }
    }

    /// The `flat` shape: fields `f00 .. f<n-1>` cycling string, integer,
    /// number and boolean, as the runner's rendered schema declares them. The
    /// strings are padded with `x` so the encoded value is exactly `bytes`
    /// long; the padding is split evenly and the remainder goes to `f00`.
    ///
    /// # Errors
    ///
    /// [`LoadgenError::Invalid`] when `bytes` is below
    /// [`flat_min_bytes`] for `fields`.
    pub fn flat(fields: NonZeroUsize, bytes: usize) -> Result<Self, LoadgenError> {
        let min = flat_min_bytes(fields);
        let Some(padding) = bytes.checked_sub(min) else {
            return Err(LoadgenError::Invalid(format!(
                "flat body of {bytes} bytes is below the {min}-byte minimum for {fields} fields"
            )));
        };
        let strings = string_field_count(fields);
        let each = padding.div_euclid(strings);
        let remainder = padding.rem_euclid(strings);
        let value = flat_value(fields, |index| {
            let extra = if index == 0 { remainder } else { 0 };
            "x".repeat(each + extra)
        });
        Ok(Self { value })
    }

    /// The body for the next event.
    #[must_use]
    pub fn value(&self) -> Value {
        self.value.clone()
    }
}

/// The encoded size of a `flat` value with every string empty.
#[must_use]
pub fn flat_min_bytes(fields: NonZeroUsize) -> usize {
    encoded_len(&flat_value(fields, |_| String::new()))
}

fn encoded_len(value: &Value) -> usize {
    value.to_string().len()
}

/// Fields `f00, f04, f08, ..` are the strings; `f00` always is one.
fn string_field_count(fields: NonZeroUsize) -> usize {
    fields.get().div_ceil(4)
}

fn flat_value(fields: NonZeroUsize, string: impl Fn(usize) -> String) -> Value {
    let mut object = Map::new();
    for index in 0..fields.get() {
        let value = match index.rem_euclid(4) {
            0 => Value::String(string(index)),
            1 => json!(0),
            2 => json!(0.5),
            _ => json!(true),
        };
        object.insert(format!("f{index:02}"), value);
    }
    Value::Object(object)
}

/// Smooth weighted round robin over a topic's event types: each pick adds every
/// weight to its running value, takes the largest (the first on a tie), and
/// subtracts the total from it. Weights `[4, 1]` pick `0, 0, 1, 0, 0`.
#[derive(Debug, Clone)]
pub struct WeightedPicker {
    weights: Vec<i64>,
    current: Vec<i64>,
    total: i64,
}

impl WeightedPicker {
    /// A picker over `weights`, one per event type.
    #[must_use]
    pub fn new(weights: Vec<u32>) -> Self {
        let weights: Vec<i64> = weights.into_iter().map(i64::from).collect();
        let total = weights.iter().sum();
        let current = vec![0; weights.len()];
        Self {
            weights,
            current,
            total,
        }
    }

    /// The index of the next pick. An empty picker always answers 0; the phase
    /// file is refused before a topic without event types gets one.
    pub fn pick(&mut self) -> usize {
        for (current, weight) in self.current.iter_mut().zip(&self.weights) {
            *current += weight;
        }
        let mut best = 0;
        let mut best_value = i64::MIN;
        for (index, &value) in self.current.iter().enumerate() {
            if value > best_value {
                best = index;
                best_value = value;
            }
        }
        if let Some(chosen) = self.current.get_mut(best) {
            *chosen -= self.total;
        }
        best
    }
}

#[cfg(test)]
#[path = "shapes_tests.rs"]
mod tests;
