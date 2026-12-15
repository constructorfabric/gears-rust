//! Fallback-chain ordering, fed both input orders directly: a registry mock
//! cannot hand discovery an arbitrary list order, so the tiebreak is pinned here.

use std::sync::Arc;

use async_trait::async_trait;
use bss_ledger_sdk::{CurrencyPair, ProviderRate, RateProviderError, RateProviderV1};
use toolkit_security::SecurityContext;

use super::{ChosenSource, rank_sources};

/// A client the ordering never calls.
struct Unused;

#[async_trait]
impl RateProviderV1 for Unused {
    #[allow(
        clippy::unnecessary_literal_bound,
        reason = "trait signature is `-> &str` tied to &self; this fake returns a literal"
    )]
    fn provider_id(&self) -> &str {
        "unused"
    }

    async fn fetch_latest(
        &self,
        _ctx: &SecurityContext,
        _pairs: &[CurrencyPair],
        _request_id: &str,
    ) -> Result<Vec<ProviderRate>, RateProviderError> {
        unreachable!("ordering never fetches")
    }

    async fn health(
        &self,
        _ctx: &SecurityContext,
        _request_id: &str,
    ) -> Result<(), RateProviderError> {
        unreachable!("ordering never probes")
    }
}

fn source(instance_id: &str, priority: i16) -> ChosenSource {
    ChosenSource {
        priority,
        instance_id: instance_id.to_owned(),
        client: Arc::new(Unused),
    }
}

fn ranked(mut chosen: Vec<ChosenSource>) -> Vec<String> {
    rank_sources(&mut chosen);
    chosen.into_iter().map(|c| c.instance_id).collect()
}

#[test]
fn equal_priorities_rank_the_same_way_whatever_the_input_order() {
    // Registry list order is not a stable contract, so if it decided ties the
    // provenance written onto financial rows could change between ticks with no
    // configuration change. The instance-id tiebreak pins it.
    let expected = ["a.bank", "b.ecb"];
    for order in [["a.bank", "b.ecb"], ["b.ecb", "a.bank"]] {
        let got = ranked(order.iter().map(|id| source(id, 100)).collect());
        assert_eq!(got, expected, "input order {order:?} changed the ranking");
    }
}

#[test]
fn priority_ranks_before_the_instance_id() {
    let got = ranked(vec![source("a.bank", 200), source("b.ecb", 100)]);
    assert_eq!(got, ["b.ecb", "a.bank"]);
}
