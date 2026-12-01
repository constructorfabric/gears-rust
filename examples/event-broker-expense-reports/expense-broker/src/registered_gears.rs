//! Links every gear the broker runs in-process, so their `inventory`
//! registrations are present in the binary. `event_broker_expense_reports_events` is not a gear: it
//! is named for its topic and event type declarations, which the
//! types-registry publishes at start.

use event_broker as _;

use api_gateway as _;
use authn_resolver as _;
use authz_resolver as _;
use cluster as _;
use types_registry as _;

use event_broker_expense_reports_policy as _;
use oidc_authn_plugin as _;

use event_broker_expense_reports_events as _;
