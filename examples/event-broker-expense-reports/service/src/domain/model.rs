//! What a user submits for a report, the id the report gets, the report the
//! worker stores, and the pages a user lists her reports in.

use std::fmt;
use std::time::SystemTime;

use toolkit::domain_model;
use uuid::Uuid;

use super::ReportsError;

/// The bounds of each amount, in cents: the bounds the request event's schema
/// also states, which the broker checks again at publish
/// (`event-broker-expense-reports-events`, `ReportRequestedV1`).
const AMOUNT_CENTS: std::ops::RangeInclusive<u32> = 1..=1_000_000;

/// The two amounts of a report request, in cents, each from 1 to 1,000,000.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Amounts {
    travel_cents: u32,
    meals_cents: u32,
}

/// The two amounts of a report request as the user submitted them, in cents,
/// not yet checked against their bounds.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmountsCents {
    /// The travel amount, in cents.
    pub travel_cents: i64,
    /// The meal amount, in cents.
    pub meals_cents: i64,
}

impl Amounts {
    /// The amounts of a request, checked travel first: each must be from 1 to
    /// 1,000,000 cents.
    ///
    /// # Errors
    ///
    /// [`ReportsError::AmountOutOfRange`] naming the first amount out of
    /// bounds, a negative amount or one past `u32` included.
    pub fn new(cents: AmountsCents) -> Result<Self, ReportsError> {
        Ok(Self {
            travel_cents: AmountField::TravelCents.checked(cents.travel_cents)?,
            meals_cents: AmountField::MealsCents.checked(cents.meals_cents)?,
        })
    }

    /// The travel amount, in cents.
    #[must_use]
    pub fn travel_cents(self) -> u32 {
        self.travel_cents
    }

    /// The meal amount, in cents.
    #[must_use]
    pub fn meals_cents(self) -> u32 {
        self.meals_cents
    }
}

/// One amount of a report request, named as the request names it.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmountField {
    /// `travel_cents`: the travel amount.
    TravelCents,
    /// `meals_cents`: the meal amount.
    MealsCents,
}

impl AmountField {
    /// The amount's name in the request: `travel_cents` or `meals_cents`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::TravelCents => "travel_cents",
            Self::MealsCents => "meals_cents",
        }
    }

    /// `cents` as this amount, when it is from 1 to 1,000,000.
    fn checked(self, cents: i64) -> Result<u32, ReportsError> {
        u32::try_from(cents)
            .ok()
            .filter(|cents| AMOUNT_CENTS.contains(cents))
            .ok_or(ReportsError::AmountOutOfRange { field: self })
    }
}

impl fmt::Display for AmountField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The id of a report, minted when its request is submitted: a version-7
/// UUID, so ids sort by the time they were minted.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportId(Uuid);

impl ReportId {
    /// A new id, from the current time and random bits.
    #[must_use]
    pub fn mint() -> Self {
        Self(Uuid::now_v7())
    }
}

impl From<Uuid> for ReportId {
    fn from(id: Uuid) -> Self {
        Self(id)
    }
}

impl From<ReportId> for Uuid {
    fn from(id: ReportId) -> Self {
        id.0
    }
}

impl fmt::Display for ReportId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A completed report as the worker stored it: one row of `reports`, the
/// amounts in cents as stored.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The report's id, minted when its request was submitted.
    pub id: ReportId,
    /// The tenant the report belongs to.
    pub tenant_id: Uuid,
    /// The user who submitted the request and owns the report.
    pub owner_id: Uuid,
    /// The travel amount, in cents.
    pub travel_cents: i64,
    /// The meal amount, in cents.
    pub meals_cents: i64,
    /// The sum of the two amounts, in cents.
    pub total_cents: i64,
    /// The replica id of the worker pod that stored the report.
    pub handled_by: String,
    /// When the worker stored the report.
    pub completed_at: SystemTime,
}

/// The number of reports one page may hold.
const PAGE_LIMIT: std::ops::RangeInclusive<i64> = 1..=ReportPage::MOST;

/// Which of the caller's reports one list reads: at most `limit` of them,
/// newest first, from the newest or from just before a position.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportPage {
    limit: u64,
    position: Option<ReportCursor>,
}

impl ReportPage {
    /// The most reports a page holds, and the size of a page whose caller
    /// names none.
    pub const MOST: i64 = 20;

    /// The page of the `limit` newest reports.
    ///
    /// # Errors
    ///
    /// [`ReportsError::LimitOutOfRange`] when `limit` is not from 1 to 20.
    pub fn newest(limit: i64) -> Result<Self, ReportsError> {
        Ok(Self {
            limit: Self::checked(limit)?,
            position: None,
        })
    }

    /// The page of the `limit` newest reports older than `position`, the
    /// last report of the page before.
    ///
    /// # Errors
    ///
    /// [`ReportsError::LimitOutOfRange`] when `limit` is not from 1 to 20.
    pub fn before(limit: i64, position: ReportCursor) -> Result<Self, ReportsError> {
        Ok(Self {
            limit: Self::checked(limit)?,
            position: Some(position),
        })
    }

    /// The most reports this page holds.
    #[must_use]
    pub fn limit(self) -> u64 {
        self.limit
    }

    /// The report the page starts after, none for the newest page.
    #[must_use]
    pub fn position(self) -> Option<ReportCursor> {
        self.position
    }

    /// How many rows a query of this page reads: one more than the page
    /// holds, so the extra row shows that a further page exists.
    #[must_use]
    pub fn rows_to_read(self) -> u64 {
        self.limit + 1
    }

    /// `limit` as a page's limit, when it is from 1 to 20.
    fn checked(limit: i64) -> Result<u64, ReportsError> {
        PAGE_LIMIT
            .contains(&limit)
            .then(|| u64::try_from(limit).ok())
            .flatten()
            .ok_or(ReportsError::LimitOutOfRange)
    }
}

/// The position of one report in the newest-first order of a list: when it
/// was completed, and its id for reports completed at the same instant.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportCursor {
    completed_at: SystemTime,
    report_id: ReportId,
}

impl ReportCursor {
    /// The position of the report `report_id` completed at `completed_at`.
    #[must_use]
    pub fn new(completed_at: SystemTime, report_id: ReportId) -> Self {
        Self {
            completed_at,
            report_id,
        }
    }

    /// When the report was completed.
    #[must_use]
    pub fn completed_at(self) -> SystemTime {
        self.completed_at
    }

    /// The report's id.
    #[must_use]
    pub fn report_id(self) -> ReportId {
        self.report_id
    }
}

impl From<&Report> for ReportCursor {
    fn from(report: &Report) -> Self {
        Self::new(report.completed_at, report.id)
    }
}

/// Which read of stored reports the caller asked the policy for.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportRead {
    /// One of her reports, by its id.
    Get,
    /// A page of her reports.
    List,
    /// The number of reports completed in her tenant.
    Count,
}

impl fmt::Display for ReportRead {
    /// What the caller asked to do, as a sentence's predicate.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Get => "read the report",
            Self::List => "list her reports",
            Self::Count => "count her tenant's completed reports",
        })
    }
}

/// One page of the caller's reports, newest first, as read at one instant.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportList {
    /// When the reports were read: the api's clock just before the query.
    pub as_of: SystemTime,
    /// The page's reports, newest first.
    pub items: Vec<Report>,
    /// The position of the page's last report when an older report exists,
    /// the start of the next page; none on the last page.
    pub next_before: Option<ReportCursor>,
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod model_tests;
