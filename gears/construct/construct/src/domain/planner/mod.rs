pub mod agent;
pub mod build;
pub mod candidates;
pub mod catalog;
pub mod draft;
pub mod manage;
pub mod processing;
pub mod prompt;
pub mod tools;

#[cfg(test)]
mod agent_test;
#[cfg(test)]
mod candidates_test;
#[cfg(test)]
mod catalog_test;
#[cfg(test)]
mod draft_test;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod manage_test;
#[cfg(test)]
mod processing_test;
#[cfg(test)]
mod prompt_test;
#[cfg(test)]
mod test_data;
