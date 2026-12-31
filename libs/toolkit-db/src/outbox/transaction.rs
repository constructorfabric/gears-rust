use crate::DbError;
use crate::{Db, DbTx};

use super::Wake;

/// Run `f` in a transaction and fire the outbox wake the closure returns:
/// the closure hands back `(T, Wake)`, this helper fires the wake, and only
/// the value `T` is returned to the caller.
///
/// Two kinds of wake meet here:
///
/// - The closure's enqueues through `tx` defer to the transaction's commit
///   collector (`crate::secure::defer_to_commit`): the commit fires them
///   (the commit hook), and every other exit - a rollback, a failed commit,
///   a dropped future - discards them. The [`Wake`] an enqueue on this
///   transaction returns is a deferred handle: its [`Wake::fire`] is a no-op
///   (the commit already fired it), while a [`Wake::discard`] before the
///   commit cancels the commit-time wake. Automatic collection applies only
///   while this transaction's collector is active: an enqueue made through
///   an outer transaction's handle from inside this one is not collected -
///   its wake stays live, and dropping it unfired delays that partition's
///   delivery to the cold reconciler.
/// - A wake the closure accumulated outside that deferral (an enqueue on a
///   connection or a legacy `SecureTx`) stays live: the [`Wake`] the closure
///   hands back to this helper still owns it, and the `wake.fire()` call
///   below is what announces
///   it. On a deferred-only wake that fire is a spent no-op. Do not return
///   a live wake from an outer transaction to an inner call of this helper:
///   it fires whatever the closure returns, so retain the wake until its
///   own transaction commits.
///
/// If the closure returns `Err`, the transaction rolls back and this
/// transaction's deferred wakes are discarded. That does not undo wakes
/// whose rows are already durable: an inner transaction may have committed
/// and fired at its own commit, and a live wake tied to an independently
/// committed connection or legacy `SecureTx` write is the caller's to
/// handle.
///
/// # Errors
///
/// Returns `E` if the transaction cannot be started, the closure returns an
/// error, or the commit fails.
pub async fn in_transaction<F, T, E>(db: &Db, f: F) -> Result<T, E>
where
    E: From<DbError> + Send + 'static,
    F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<(T, Wake), E> + Send,
    T: Send + 'static,
{
    let (value, wake) = db
        .transaction(crate::TxConfig::DATABASE_DEFAULTS, f)
        .await?;
    wake.fire();
    Ok(value)
}

/// Compatibility adapter for boxed callbacks.
pub mod legacy {
    use std::future::Future;
    use std::pin::Pin;

    use crate::DbError;
    use crate::legacy::DbExt;
    use crate::secure::{Db, DbTx};

    use super::Wake;

    /// Run `f` in a transaction and fire the outbox wake the closure returns:
    /// the closure hands back `(T, Wake)`, this helper fires the wake, and only
    /// the value `T` is returned to the caller.
    ///
    /// Two kinds of wake meet here:
    ///
    /// - The closure's enqueues through `tx` defer to the transaction's commit
    ///   collector (`crate::secure::defer_to_commit`): the commit fires them
    ///   (the commit hook), and every other exit - a rollback, a failed commit,
    ///   a dropped future - discards them. The [`Wake`] an enqueue on this
    ///   transaction returns is a deferred handle: its [`Wake::fire`] is a no-op
    ///   (the commit already fired it), while a [`Wake::discard`] before the
    ///   commit cancels the commit-time wake. Automatic collection applies only
    ///   while this transaction's collector is active: an enqueue made through
    ///   an outer transaction's handle from inside this one is not collected -
    ///   its wake stays live, and dropping it unfired delays that partition's
    ///   delivery to the cold reconciler.
    /// - A wake the closure accumulated outside that deferral (an enqueue on a
    ///   connection or a legacy `SecureTx`) stays live: the [`Wake`] the closure
    ///   hands back to this helper still owns it, and the `wake.fire()` call
    ///   below is what announces
    ///   it. On a deferred-only wake that fire is a spent no-op. Do not return
    ///   a live wake from an outer transaction to an inner call of this helper:
    ///   it fires whatever the closure returns, so retain the wake until its
    ///   own transaction commits.
    ///
    /// If the closure returns `Err`, the transaction rolls back and this
    /// transaction's deferred wakes are discarded. That does not undo wakes
    /// whose rows are already durable: an inner transaction may have committed
    /// and fired at its own commit, and a live wake tied to an independently
    /// committed connection or legacy `SecureTx` write is the caller's to
    /// handle.
    ///
    /// # Errors
    ///
    /// Returns `E` if the transaction cannot be started, the closure returns an
    /// error, or the commit fails.
    pub async fn in_transaction<F, T, E>(db: &Db, f: F) -> Result<T, E>
    where
        E: From<DbError> + Send + 'static,
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = Result<(T, Wake), E>> + Send + 'a>>
            + Send,
        T: Send + 'static,
    {
        let (value, wake) = db.transaction_ref_mapped(f).await?;
        wake.fire();
        Ok(value)
    }
}
