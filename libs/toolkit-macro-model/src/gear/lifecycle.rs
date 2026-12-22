//! `lifecycle(...)` of `#[toolkit::gear]`, and the rules it shares with the
//! `#[toolkit::lifecycle]` impl attribute.

use crate::anchor::Anchor;
use syn::punctuated::Punctuated;
use syn::{Expr, Ident, Lit, LitBool, Meta, MetaList, MetaNameValue, Token};

/// Entry method used when `lifecycle(...)` names none.
pub const DEFAULT_ENTRY: &str = "serve";

/// Stop timeout used when neither `stop_timeout` nor `stop_timeout_fn` is given.
pub const DEFAULT_STOP_TIMEOUT: HumanDuration = HumanDuration {
    value: 30,
    unit: DurationUnit::Secs,
};

/// Unit of a [`HumanDuration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DurationUnit {
    /// `ms`
    Millis,
    /// `s`
    Secs,
    /// `m`
    Mins,
    /// `h`
    Hours,
}

/// A duration written as `"500ms"`, `"45s"`, `"2m"` or `"1h"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HumanDuration {
    /// The number before the unit.
    pub value: u64,
    /// The unit suffix.
    pub unit: DurationUnit,
}

impl HumanDuration {
    /// Parse `"<u64><ms|s|m|h>"`.
    ///
    /// # Errors
    /// Any other spelling; the error is at the call site, as the macros have
    /// always reported it.
    pub fn parse(s: &str) -> syn::Result<Self> {
        Self::parse_at(s, &Anchor::CallSite)
    }

    fn parse_at(s: &str, anchor: &Anchor) -> syn::Result<Self> {
        let err = || {
            anchor.error(format!(
                "invalid duration: {s}. Use e.g. \"500ms\", \"45s\", \"2m\", \"1h\""
            ))
        };
        let (digits, unit) = if let Some(stripped) = s.strip_suffix("ms") {
            (stripped, DurationUnit::Millis)
        } else if let Some(stripped) = s.strip_suffix('s') {
            (stripped, DurationUnit::Secs)
        } else if let Some(stripped) = s.strip_suffix('m') {
            (stripped, DurationUnit::Mins)
        } else if let Some(stripped) = s.strip_suffix('h') {
            (stripped, DurationUnit::Hours)
        } else {
            return Err(err());
        };
        let value: u64 = digits.parse().map_err(|_| err())?;
        Ok(Self { value, unit })
    }

    /// The duration, saturating at [`std::time::Duration::MAX`].
    ///
    /// Follow-up: a value with `m` or `h` whose seconds overflow `u64` (e.g.
    /// `"307445734561825861m"`) parses here, but the macros emit
    /// `Duration::from_secs(N * 60)`, which then fails to compile. The rule is
    /// kept as the macros have always had it; rejecting such values would add a
    /// new diagnostic and belongs to a grammar change.
    #[must_use]
    pub fn to_duration(self) -> std::time::Duration {
        use std::time::Duration;
        match self.unit {
            DurationUnit::Millis => Duration::from_millis(self.value),
            DurationUnit::Secs => Duration::from_secs(self.value),
            DurationUnit::Mins => Duration::from_secs(self.value.saturating_mul(60)),
            DurationUnit::Hours => Duration::from_secs(self.value.saturating_mul(3600)),
        }
    }
}

/// How long the runtime waits for the entry task to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopTimeout {
    /// `stop_timeout = "..."`, or [`DEFAULT_STOP_TIMEOUT`].
    Fixed(HumanDuration),
    /// `stop_timeout_fn = "method"`: a method on the gear evaluated at stop.
    Method(Ident),
}

/// A gear's lifecycle settings, with defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Lifecycle {
    /// Entry method name (`entry = "..."`, or `method = "..."` on
    /// `#[toolkit::lifecycle]`).
    pub entry: String,
    /// Stop timeout.
    pub stop_timeout: StopTimeout,
    /// `await_ready`: the runtime waits for the entry's `ReadySignal`.
    pub await_ready: bool,
    /// `ready_warn_after = "..."`; only valid with `await_ready`.
    pub ready_warn_after: Option<HumanDuration>,
}

impl Lifecycle {
    /// Validate raw lifecycle settings and apply defaults. Both the
    /// `lifecycle(...)` section and `#[toolkit::lifecycle]` go through this.
    ///
    /// Checks in order: `stop_timeout` and `stop_timeout_fn` are mutually
    /// exclusive; the stop timeout is a valid duration; `ready_warn_after`
    /// requires `await_ready` (it bounds the readiness signal, so without it the
    /// value would silently do nothing); `ready_warn_after` is a valid duration.
    ///
    /// # Errors
    /// The first rule broken, at the call site.
    pub fn resolve(
        entry: String,
        stop_timeout: Option<&str>,
        stop_timeout_fn: Option<Ident>,
        await_ready: bool,
        ready_warn_after: Option<&str>,
    ) -> syn::Result<Self> {
        Self::resolve_at(
            entry,
            stop_timeout,
            stop_timeout_fn,
            await_ready,
            ready_warn_after,
            &Anchor::CallSite,
        )
    }

    fn resolve_at(
        entry: String,
        stop_timeout: Option<&str>,
        stop_timeout_fn: Option<Ident>,
        await_ready: bool,
        ready_warn_after: Option<&str>,
        anchor: &Anchor,
    ) -> syn::Result<Self> {
        let stop_timeout = match (stop_timeout, stop_timeout_fn) {
            (Some(_), Some(_)) => {
                return Err(anchor.error("stop_timeout and stop_timeout_fn are mutually exclusive"));
            }
            (None, Some(method)) => StopTimeout::Method(method),
            (Some(fixed), None) => StopTimeout::Fixed(HumanDuration::parse_at(fixed, anchor)?),
            (None, None) => StopTimeout::Fixed(DEFAULT_STOP_TIMEOUT),
        };
        if ready_warn_after.is_some() && !await_ready {
            return Err(anchor.error(
                "ready_warn_after requires await_ready (it bounds the readiness signal, which only applies when await_ready is set)",
            ));
        }
        let ready_warn_after = ready_warn_after
            .map(|s| HumanDuration::parse_at(s, anchor))
            .transpose()?;
        Ok(Self {
            entry,
            stop_timeout,
            await_ready,
            ready_warn_after,
        })
    }
}

fn string_value(value: &Expr) -> Option<&syn::LitStr> {
    match value {
        Expr::Lit(syn::ExprLit {
            lit: Lit::Str(s), ..
        }) => Some(s),
        _ => None,
    }
}

/// Parse the `lifecycle(...)` section of `#[toolkit::gear]`. A repeated key
/// keeps its last value. Errors about the section as a whole go to `anchor`.
pub(super) fn parse_section(list: &MetaList, anchor: &Anchor) -> syn::Result<Lifecycle> {
    let mut entry = DEFAULT_ENTRY.to_owned();
    let mut stop_timeout: Option<String> = None;
    let mut stop_timeout_fn: Option<Ident> = None;
    let mut await_ready = false;
    let mut ready_warn_after: Option<String> = None;

    let inner: Punctuated<Meta, Token![,]> =
        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;

    for m in inner {
        match m {
            Meta::NameValue(MetaNameValue { path, value, .. }) if path.is_ident("entry") => {
                let Some(s) = string_value(&value) else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "entry must be a string literal, e.g. entry = \"serve\"",
                    ));
                };
                entry = s.value();
            }
            Meta::NameValue(MetaNameValue { path, value, .. }) if path.is_ident("stop_timeout") => {
                let Some(s) = string_value(&value) else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "stop_timeout must be a string literal like \"45s\"",
                    ));
                };
                stop_timeout = Some(s.value());
            }
            Meta::NameValue(MetaNameValue { path, value, .. })
                if path.is_ident("stop_timeout_fn") =>
            {
                let Some(s) = string_value(&value) else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "stop_timeout_fn must name a method in a string literal",
                    ));
                };
                stop_timeout_fn = Some(s.parse()?);
            }
            Meta::NameValue(MetaNameValue { path, value, .. })
                if path.is_ident("ready_warn_after") =>
            {
                let Some(s) = string_value(&value) else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "ready_warn_after must be a string literal like \"90s\"",
                    ));
                };
                ready_warn_after = Some(s.value());
            }
            Meta::Path(p) if p.is_ident("await_ready") => {
                await_ready = true;
            }
            Meta::NameValue(MetaNameValue { path, value, .. }) if path.is_ident("await_ready") => {
                let Expr::Lit(syn::ExprLit {
                    lit: Lit::Bool(LitBool { value: b, .. }),
                    ..
                }) = value
                else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "await_ready must be a bool literal (true/false) or a bare flag",
                    ));
                };
                await_ready = b;
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "expected lifecycle args: entry=\"...\", stop_timeout=\"...\" or stop_timeout_fn=\"...\", await_ready[=true|false], ready_warn_after=\"...\"",
                ));
            }
        }
    }

    Lifecycle::resolve_at(
        entry,
        stop_timeout.as_deref(),
        stop_timeout_fn,
        await_ready,
        ready_warn_after.as_deref(),
        anchor,
    )
}
