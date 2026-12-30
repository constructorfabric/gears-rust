//! The contracts of the identity resolver.
//!
//! [`IdentityResolverApi`] is what a consumer calls, through `ClientHub` in process or
//! through a REST client. The resolver answers it with the
//! [`IdentityResolverPluginBackend`] that it selects by vendor. Plugins run in the
//! process of the resolver.
//!
//! `#[toolkit::contract]` drops the default body of a method, so a new method
//! breaks every implementation. New inputs and outputs are fields of the requests
//! and responses instead, with the rules of [`crate::models`].

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use crate::models::{
    GetUsersRequest, GetUsersResponse, IsUserInTenantRequest, IsUserInTenantResponse,
};

/// What one viewer may see of users: the records with their names, and whether a user
/// belongs to a tenant.
///
/// # `ctx` is the viewer
///
/// This is a **tenant-plane** contract: a call is made for a user and has the token of
/// that user, the bearer. `ctx` is the viewer, the user or service that looks at the
/// records. The provider knows what this viewer may see and applies it to every record.
/// The resolver passes the context on and never widens it. Over REST the bearer of the
/// viewer travels, and the credential of a workload cannot stand in for it. So a context
/// without a bearer, for example one that a gear has built itself, never works with a
/// resolver in another process. With one in the same process it depends on the plugin: a
/// provider in another service can need the bearer too.
///
/// # The tenant is always given
///
/// It is the home tenant of the users. Neither the resolver nor a provider tries
/// another tenant, and none of them guesses one from the viewer, from the resource or
/// from an id. The same user id in another tenant is
/// another person or nobody, so a question with a wrong tenant gets a wrong name or
/// none.
///
/// # Missing and hidden look the same
///
/// A record that is not there and one that the viewer may not see are both left out
/// of the answer. Nobody learns from it that a hidden user exists. A viewer who may
/// not use an operation at all gets `PermissionDenied`.
///
/// There is one exception, and it is not about records:
/// [`Self::is_user_in_tenant`] says whether a person exists.
///
/// # A short answer is no failure in disguise
///
/// If the provider fails for a part of the ids, the whole call is an error. So an id
/// that is not in the answer is missing or hidden, and nothing else.
///
/// # What a name says
///
/// A name is what the provider has at the moment of the call. It is not unique, and it
/// can change. That a name is not there can have many reasons: the provider does not
/// have it, the viewer may not see it, or there is no such record.
///
/// # An answer is for one viewer and one moment
///
/// An answer is for this viewer, this tenant and these ids, at the moment of the call.
/// Another viewer of the same tenant can get fewer records. Neither the SDK nor the
/// resolver keeps a record. Nothing tells when a viewer loses the permission, when a
/// record becomes hidden, or when a person changes or removes a name.
///
/// The provider can be in another process, and one in the same process can read a
/// database of its own. So a call inside a database transaction holds the transaction
/// for as long as the provider needs.
///
/// The `Debug` forms of the records show no name, no e-mail address and no id of a
/// user. Their JSON form does.
///
/// # When to call it
///
/// Get the client in `post_init`, and call it from `start` on. A resolver in the
/// same process answers after its own `post_init`, when every plugin is there.
/// Before that each call is `ServiceUnavailable`. The host runs `post_init` for
/// one gear after the other, and `#[toolkit::consumes]` gives them no order. So a
/// call in the `post_init` of a consumer can come too early. Never wait there for
/// an answer: the resolver may be behind you, and then the start-up hangs. An
/// entry in `deps` would give the order, but then the gear starts only with a
/// resolver in its own process.
#[toolkit::contract(gear = "identity-resolver", version = "v1")]
pub trait IdentityResolverApi: Send + Sync {
    /// The users of one tenant with these ids, in no particular order. A user who
    /// is missing or hidden is left out.
    ///
    /// A call has 1 to [`MAX_LOOKUP_IDS`](crate::MAX_LOOKUP_IDS) different ids.
    /// Repeated ones do not count, and each user is in the answer once. Over REST
    /// the limit of the resolver on the size of a body bounds how often an id can
    /// be repeated. The clients of this SDK send each id once.
    ///
    /// # Errors
    ///
    /// `PermissionDenied` when the viewer may not look up users of this tenant at
    /// all. An unknown tenant gives the same error. `Unauthenticated` without a viewer,
    /// or when the provider does not accept the credential of the viewer.
    /// `InvalidArgument` for no ids, too many or a nil one. Any other error: the records
    /// are not known now.
    #[idempotency(SafeRead)]
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError>;

    /// Whether the user belongs to the tenant now. The provider asks its authority
    /// and answers from no cache. It is for a consumer that is about to store a
    /// reference to a user: the answer is a yes or a no, without a record.
    ///
    /// **This is the exception from "missing and hidden look the same".** The
    /// answer says whether a person exists, also one whose record the viewer may
    /// not see. So it needs a permission of its own at the provider. Without that
    /// permission the answer is `PermissionDenied`, and it comes before the
    /// provider looks for the user: it is the same for a user who exists and for
    /// one who does not.
    ///
    /// `in_tenant` is `false` only when the authority says that the user is not
    /// there. A denial, a timeout and a provider that cannot check are errors, and a
    /// record that [`Self::get_users`] leaves out does not mean `false` either.
    ///
    /// # Errors
    ///
    /// `PermissionDenied` when the viewer may not verify users of this tenant, also for
    /// an unknown tenant. `Unauthenticated` as for [`Self::get_users`].
    /// `InvalidArgument` for a nil id. Any other error: it is not known whether the user
    /// is there.
    #[idempotency(SafeRead)]
    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError>;
}

/// What a plugin implements: the provider of the records behind the resolver. The
/// operations and their meaning are those of [`IdentityResolverApi`].
///
/// A plugin must:
///
/// * decide by `ctx` what the viewer may see, for every record. The tenant of the
///   viewer alone does not say it. The only exception is a provider that has no finer
///   rule, and the documentation of its plugin says so. A cache has the viewer in its key;
/// * leave out a record that the viewer may not see, without a sign that it exists. A
///   provider with one permission for all users of a tenant hides no single user, and the
///   documentation of the plugin says so;
/// * check the rights of the viewer with the rules of its provider, before it reads
///   anything. The documentation of every plugin names the permission or the rule behind
///   each operation. A provider without a permission for `get_users` lets every subject of
///   a tenant look up its users, and the documentation says so;
/// * answer `PermissionDenied` when the viewer may not use the operation, or not in
///   this tenant. An unknown tenant and one that the viewer may not read give the same
///   refusal;
/// * answer `Unauthenticated` only about the credential of the viewer: the provider
///   does not accept it, or needs one and there is none. It is the same for every id. A
///   provider that refuses the credential of the plugin itself is `Internal`;
/// * demand a permission of its own for `is_user_in_tenant`, and check it before it
///   looks for the user. This permission does not open `get_users`, and the one for
///   `get_users` is not needed for it;
/// * look only in the tenant of the request;
/// * read the current state, so that it sees a change that was confirmed before the
///   call, whichever replica made it;
/// * fail the whole call when its provider fails for a part of the ids;
/// * give each record once, and no record that nobody asked for;
/// * leave a field empty that its provider does not have, and never make one up from
///   another field, such as a first and a last name from a display name. Only a display
///   name may be one that the provider forms from the first and the last name;
/// * ask no service that itself calls [`IdentityResolverApi`]: the two would wait for
///   each other;
/// * put no name, no address and no id of a user into a log line or an error;
/// * end its work within a time limit of its own, and accept that a call is dropped
///   at any time;
/// * pass the suite of `testing::conformance` (feature `test-util`).
///
/// The resolver has checked the request: there is a viewer, no id is nil, and each
/// id is there once. Of the errors of a plugin the resolver keeps
/// `InvalidArgument`, `Unauthenticated`, `PermissionDenied` and `ServiceUnavailable`,
/// with a text of its own. `DeadlineExceeded` becomes `ServiceUnavailable`, and
/// everything else `Internal`, also a `NotFound`: a missing record is left out.
///
/// Register the implementation in `ClientHub` under the scope of the GTS instance
/// of the plugin, see
/// [`IdentityResolverPluginSpecV1`](crate::IdentityResolverPluginSpecV1).
#[toolkit::contract(gear = "identity-resolver", version = "v1")]
pub trait IdentityResolverPluginBackend: Send + Sync {
    /// See [`IdentityResolverApi::get_users`]. The resolver checks the answer.
    ///
    /// # Errors
    ///
    /// `PermissionDenied` when the viewer may not look up users of this tenant.
    /// `Unauthenticated` when the credential of the viewer is not accepted.
    /// `ServiceUnavailable` when the provider cannot be read now, also for a part of
    /// the ids.
    #[idempotency(SafeRead)]
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError>;

    /// See [`IdentityResolverApi::is_user_in_tenant`].
    ///
    /// # Errors
    ///
    /// `PermissionDenied` when the viewer may not verify users of this tenant,
    /// before anything is looked up. `ServiceUnavailable` when the authority cannot
    /// be asked now.
    #[idempotency(SafeRead)]
    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "contract_tests.rs"]
mod contract_tests;
