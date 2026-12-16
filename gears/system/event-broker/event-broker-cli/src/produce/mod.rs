//! `eventctl produce`: one event built from the body the caller gives, and
//! the pipe form's primitives.

pub mod batcher;
pub mod event_input;
pub mod line_reader;
mod run;
pub mod type_directory;

pub use batcher::{Batch, Batcher, NumberedEvent};
pub use event_input::{EventDefaults, EventInput, InputError, ProduceScope};
pub use line_reader::{LineItem, LineReader, MAX_LINE_BYTES};
pub use run::{ProduceEnd, run};
pub use type_directory::{BatchKey, TypeDirectory};
