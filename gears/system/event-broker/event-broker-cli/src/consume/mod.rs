//! `eventctl consume`: the events one ephemeral group reads.

pub mod args;
mod ephemeral_group;
mod positions;
mod print_handler;
mod run;
mod run_end;
mod run_offsets;

pub use args::{ConsumeArgs, ConsumeArgsError, ConsumeScope};
pub use ephemeral_group::{AfterDelete, EphemeralGroups, JournalError, JournalLock, SweepReport};
pub use positions::StartPosition;
pub use run::{ConsumeEnd, run};
pub use run_end::CauseContext;
pub use run_offsets::RunOffsets;
