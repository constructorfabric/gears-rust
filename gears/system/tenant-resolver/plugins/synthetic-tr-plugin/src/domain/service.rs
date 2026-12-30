//! Domain service for the synthetic tenant resolver plugin.

use tenant_resolver_sdk::{TenantId, TenantInfo, TenantStatus};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::config::SyntheticTrPluginConfig;

/// A tree that is computed, not stored: a root, and `tenants` children with the
/// ids `root + 1` to `root + tenants`. The first `partner_tenants` of them are
/// under a partner, which is a tenant under the root.
///
/// Every answer about one tenant costs the same for any number of tenants.
#[domain_model]
pub struct Service {
    /// The id of the root, as a number.
    root: u128,
    /// The number of children, with the ones of the partner.
    tenants: u64,
    /// The number of children under the partner. 0: there is no partner.
    partner_tenants: u64,
}

/// Where a tenant is in the tree.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Root,
    /// The tenant between the root and the first children.
    Partner,
    /// A child, with its number (from 1).
    Child(u64),
}

impl Service {
    /// Creates the service from configuration.
    ///
    /// # Errors
    ///
    /// Propagates [`SyntheticTrPluginConfig::validate`] errors.
    pub fn from_config(cfg: &SyntheticTrPluginConfig) -> anyhow::Result<Self> {
        cfg.validate()?;
        Ok(Self {
            root: cfg.root_id.as_u128(),
            tenants: cfg.tenants,
            partner_tenants: cfg.partner_tenants,
        })
    }

    /// The tenant above a place; `None` for the root.
    pub(super) fn parent(&self, place: Place) -> Option<Place> {
        match place {
            Place::Root => None,
            Place::Child(number) if number <= self.partner_tenants => Some(Place::Partner),
            Place::Partner | Place::Child(_) => Some(Place::Root),
        }
    }

    /// The tenants above a place, from its parent to the root.
    pub(super) fn above(&self, place: Place) -> impl Iterator<Item = Place> + '_ {
        std::iter::successors(self.parent(place), |place| self.parent(*place))
    }

    /// The tenants under a place, down to `max_depth` levels.
    pub(super) fn below(
        &self,
        place: Place,
        max_depth: Option<u32>,
    ) -> impl Iterator<Item = Place> + '_ {
        let deep = |levels| max_depth.is_none_or(|depth| depth >= levels);
        let has_partner = self.partner_tenants > 0;
        let (partner, first, last) = match place {
            // The partner and its tenants are two levels.
            Place::Root if deep(2) => (has_partner, 1, self.tenants),
            Place::Root if deep(1) => {
                // `None`: the partner has all children, also number `u64::MAX`.
                match self.partner_tenants.checked_add(1) {
                    Some(first) => (has_partner, first, self.tenants),
                    None => (has_partner, 1, 0),
                }
            }
            Place::Partner if deep(1) => (false, 1, self.partner_tenants),
            _ => (false, 1, 0),
        };
        partner
            .then_some(Place::Partner)
            .into_iter()
            .chain((first..=last).map(Place::Child))
    }

    /// Where the tenant is in the tree; `None` when it is not in the tree.
    pub(super) fn place(&self, id: TenantId) -> Option<Place> {
        let offset = id.0.as_u128().checked_sub(self.root)?;
        if self.partner_tenants > 0 && offset == u128::from(self.tenants) + 1 {
            return Some(Place::Partner);
        }
        match u64::try_from(offset) {
            Ok(0) => Some(Place::Root),
            Ok(number) if number <= self.tenants => Some(Place::Child(number)),
            _ => None,
        }
    }

    /// The id of the tenant at a place. `validate` proved that it fits.
    pub(super) fn id(&self, place: Place) -> TenantId {
        let offset = match place {
            Place::Root => 0,
            Place::Partner => u128::from(self.tenants) + 1,
            Place::Child(number) => u128::from(number),
        };
        TenantId(Uuid::from_u128(self.root.saturating_add(offset)))
    }

    /// The tenant at a place.
    pub(super) fn tenant(&self, place: Place) -> TenantInfo {
        TenantInfo {
            id: self.id(place),
            name: match place {
                Place::Root => "Root".to_owned(),
                Place::Partner => "Partner".to_owned(),
                Place::Child(number) => format!("Tenant {number}"),
            },
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: self.parent(place).map(|parent| self.id(parent)),
            self_managed: false,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
