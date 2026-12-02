//! Links every gear the reports service runs in-process, so their `inventory`
//! registrations are present in the binary.

use event_broker_expense_reports_service as _;

use authn_resolver as _;
use oidc_authn_plugin as _;
