//! The JSON bodies of the report routes, and the list route's query.

use std::num::IntErrorKind;

use sea_orm::sea_query::prelude::chrono::SecondsFormat;
use sea_orm::sea_query::prelude::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::config::SignInSettings;
use crate::domain::{
    AmountField, Report, ReportCursor, ReportId, ReportList, ReportPage, ReportsError,
};

use super::feed_cursor::FeedConsumer;

/// A report request: the travel and meal amounts, each from 1 to 1,000,000 cents.
#[derive(Debug, Clone, PartialEq, Eq)]
#[toolkit_macros::api_dto(request)]
pub struct SubmitReportDto {
    /// Travel expenses in cents, from 1 to 1,000,000.
    pub travel_cents: i64,
    /// Meal expenses in cents, from 1 to 1,000,000.
    pub meals_cents: i64,
}

/// Why a request body holds no report request: the first amount that is
/// missing or not a whole number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyFieldError {
    /// The amount at fault.
    pub field: AmountField,
    /// What is wrong with it.
    pub kind: BodyFieldKind,
}

/// What is wrong with an amount of a request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFieldKind {
    /// The body has no such member, or is not a JSON object.
    Missing,
    /// The member is not a JSON integer: a string, `null`, a fraction or a
    /// boolean, for example.
    NotWholeNumber,
}

impl TryFrom<&Value> for SubmitReportDto {
    type Error = BodyFieldError;

    /// Reads the two amounts from `body`, travel first. The bounds are the
    /// domain's: an integer of any size passes here, one above `i64::MAX` as
    /// `i64::MAX`.
    fn try_from(body: &Value) -> Result<Self, Self::Error> {
        Ok(Self {
            travel_cents: BodyFieldError::amount(body, AmountField::TravelCents)?,
            meals_cents: BodyFieldError::amount(body, AmountField::MealsCents)?,
        })
    }
}

impl BodyFieldError {
    /// The member of `body` that holds `field`, as a whole number of cents.
    fn amount(body: &Value, field: AmountField) -> Result<i64, Self> {
        let refused = |kind| Self { field, kind };
        let Some(member) = body.get(field.name()) else {
            return Err(refused(BodyFieldKind::Missing));
        };
        match (member.as_i64(), member.as_u64()) {
            (Some(cents), _) => Ok(cents),
            (None, Some(_)) => Ok(i64::MAX),
            (None, None) => Err(refused(BodyFieldKind::NotWholeNumber)),
        }
    }
}

/// The answer to an accepted report request: the id of the report it becomes.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct SubmittedDto {
    /// The report's id, a version-7 UUID.
    pub report_id: Uuid,
}

impl From<ReportId> for SubmittedDto {
    fn from(report_id: ReportId) -> Self {
        Self {
            report_id: report_id.into(),
        }
    }
}

/// A path's `report_id` segment that is not a UUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportIdNotUuid;

impl ReportIdNotUuid {
    /// The report id `segment` names.
    ///
    /// # Errors
    ///
    /// [`ReportIdNotUuid`] when `segment` is not a UUID.
    pub fn parse(segment: &str) -> Result<ReportId, Self> {
        Uuid::parse_str(segment)
            .map(ReportId::from)
            .map_err(|_| Self)
    }
}

/// A completed report: its amounts and their total in cents, and when it
/// was completed.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct ReportDto {
    /// The report's id.
    pub report_id: Uuid,
    /// Travel expenses in cents.
    pub travel_cents: i64,
    /// Meal expenses in cents.
    pub meals_cents: i64,
    /// The sum of the two amounts, in cents.
    pub total_cents: i64,
    /// When the report was completed, RFC 3339 in UTC.
    pub completed_at: DateTime<Utc>,
}

impl From<Report> for ReportDto {
    fn from(report: Report) -> Self {
        Self {
            report_id: report.id.into(),
            travel_cents: report.travel_cents,
            meals_cents: report.meals_cents,
            total_cents: report.total_cents,
            completed_at: report.completed_at.into(),
        }
    }
}

/// The list route's query: the page's limit and, past the first page, the
/// cursor it starts after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListQuery {
    /// `limit`, [`ReportPage::MOST`] when absent; its bounds are the
    /// domain's.
    pub limit: i64,
    /// `before`, the position the page starts after; none for the first page.
    pub before: Option<ReportCursor>,
}

/// Why the list route's query holds no page: the parameter at fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryFieldError {
    /// `limit` is not a whole number.
    LimitNotWholeNumber,
    /// `before` is not a cursor this service wrote.
    BeforeNotCursor,
}

impl ListQuery {
    /// Reads `limit` and `before` from the raw query string `query`, `limit`
    /// first; the first of a repeated parameter counts, and any other
    /// parameter is ignored. A `limit` past `i64` reads as `i64::MAX` or
    /// `i64::MIN`, for the domain to refuse.
    ///
    /// # Errors
    ///
    /// [`QueryFieldError`] naming the first parameter that cannot be read.
    pub fn parse(query: &str) -> Result<Self, QueryFieldError> {
        let pairs: Vec<_> = url::form_urlencoded::parse(query.as_bytes()).collect();
        let first = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_ref())
        };
        let limit = match first("limit") {
            None => ReportPage::MOST,
            Some(text) => text.parse::<i64>().or_else(|error| match error.kind() {
                IntErrorKind::PosOverflow => Ok(i64::MAX),
                IntErrorKind::NegOverflow => Ok(i64::MIN),
                _ => Err(QueryFieldError::LimitNotWholeNumber),
            })?,
        };
        let before = first("before").map(CursorText::parse).transpose()?;
        Ok(Self { limit, before })
    }

    /// The page this query names.
    ///
    /// # Errors
    ///
    /// [`ReportsError::LimitOutOfRange`] when `limit` is not from 1 to 20.
    pub fn page(self) -> Result<ReportPage, ReportsError> {
        match self.before {
            None => ReportPage::newest(self.limit),
            Some(position) => ReportPage::before(self.limit, position),
        }
    }
}

/// A page position as the list route writes it in `next_before` and takes
/// it back in `before`: `<completed_at>_<report_id>`, `completed_at` in RFC
/// 3339 UTC with the fraction the database stores (none, 3, 6 or 9 digits),
/// `report_id` hyphenated in lower case. A client treats it as opaque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorText(String);

impl From<ReportCursor> for CursorText {
    fn from(cursor: ReportCursor) -> Self {
        let completed_at = DateTime::<Utc>::from(cursor.completed_at())
            .to_rfc3339_opts(SecondsFormat::AutoSi, true);
        Self(format!("{completed_at}_{}", cursor.report_id()))
    }
}

impl From<CursorText> for String {
    fn from(text: CursorText) -> Self {
        text.0
    }
}

impl CursorText {
    /// The position `text` names, when `text` is exactly what the list route
    /// writes for it.
    ///
    /// # Errors
    ///
    /// [`QueryFieldError::BeforeNotCursor`] for any other text, another
    /// spelling of the same position included.
    pub fn parse(text: &str) -> Result<ReportCursor, QueryFieldError> {
        let (completed_at, report_id) = text
            .split_once('_')
            .ok_or(QueryFieldError::BeforeNotCursor)?;
        let completed_at = DateTime::parse_from_rfc3339(completed_at)
            .map_err(|_| QueryFieldError::BeforeNotCursor)?;
        let report_id = Uuid::parse_str(report_id).map_err(|_| QueryFieldError::BeforeNotCursor)?;
        let cursor = ReportCursor::new(completed_at.to_utc().into(), report_id.into());
        (Self::from(cursor).0 == text)
            .then_some(cursor)
            .ok_or(QueryFieldError::BeforeNotCursor)
    }
}

/// One page of the caller's reports, newest first.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct ReportListDto {
    /// When the reports were read, RFC 3339 in UTC with milliseconds.
    pub as_of: String,
    /// The page's reports, newest first.
    pub items: Vec<ReportDto>,
    /// The cursor of the next page, to send as `before`; null on the last page.
    pub next_before: Option<String>,
}

impl From<ReportList> for ReportListDto {
    fn from(list: ReportList) -> Self {
        Self {
            as_of: DateTime::<Utc>::from(list.as_of).to_rfc3339_opts(SecondsFormat::Millis, true),
            items: list.items.into_iter().map(ReportDto::from).collect(),
            next_before: list
                .next_before
                .map(|cursor| CursorText::from(cursor).into()),
        }
    }
}

/// How many reports were completed in the caller's tenant.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct TenantActivityDto {
    /// The number of reports completed in the caller's tenant, every user's counted.
    pub completed_reports: u64,
}

/// The feed route's query: `since`, the instant of the snapshot the page
/// read before it opened the feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinceQuery {
    /// `since`, in UTC.
    pub since: DateTime<Utc>,
}

/// Why the feed route's query holds no `since`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinceFieldError {
    /// The query has no `since`.
    Missing,
    /// `since` is not an RFC 3339 time.
    NotRfc3339,
}

impl SinceQuery {
    /// Reads `since` from the raw query string `query`; the first of a
    /// repeated `since` counts, and any other parameter is ignored.
    ///
    /// # Errors
    ///
    /// [`SinceFieldError`] when `since` is missing or not an RFC 3339 time.
    pub fn parse(query: &str) -> Result<Self, SinceFieldError> {
        let since = url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "since")
            .map(|(_, value)| value)
            .ok_or(SinceFieldError::Missing)?;
        DateTime::parse_from_rfc3339(&since)
            .map(|since| Self {
                since: since.to_utc(),
            })
            .map_err(|_| SinceFieldError::NotRfc3339)
    }
}

/// The `data` of a feed frame: only the id the page reads the rest by, or
/// the consumer a `cursor_reset` names.
#[derive(Debug, Clone, PartialEq, Eq)]
#[toolkit_macros::api_dto(response)]
#[serde(untagged)]
pub enum FeedFrameDataDto {
    /// A `report_ready` frame: the caller's report that is ready to read.
    Ready {
        /// The report's id.
        report_id: Uuid,
    },
    /// A `report_completed` frame: a report of the caller's tenant was
    /// completed.
    Completed {
        /// The completed event's id.
        event_id: Uuid,
    },
    /// A `cursor_reset` frame: the broker refused where this consumer
    /// resumed, and it reads from the earliest event the broker holds.
    Reset {
        /// The consumer that was reset.
        consumer: FeedConsumerDto,
    },
}

/// A consumer of the feed, as a `cursor_reset` frame names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[toolkit_macros::api_dto(response)]
pub enum FeedConsumerDto {
    /// The caller's own ready reports (`report_ready` frames).
    MyReports,
    /// The completions of the caller's tenant (`report_completed` frames).
    TenantActivity,
}

impl From<FeedConsumer> for FeedConsumerDto {
    fn from(consumer: FeedConsumer) -> Self {
        match consumer {
            FeedConsumer::MyReports => Self::MyReports,
            FeedConsumer::TenantActivity => Self::TenantActivity,
        }
    }
}

/// The settings the page signs users in with, none of them a secret.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
pub struct SignInDto {
    /// The identity provider's base URL, as a browser reaches it.
    pub url: String,
    /// The realm the page's users sign in to.
    pub realm: String,
    /// The page's client, a public one.
    pub client_id: String,
}

impl From<&SignInSettings> for SignInDto {
    fn from(settings: &SignInSettings) -> Self {
        Self {
            url: settings.url().to_owned(),
            realm: settings.realm().to_owned(),
            client_id: settings.client_id().to_owned(),
        }
    }
}

#[cfg(test)]
#[path = "dto_tests.rs"]
mod dto_tests;
