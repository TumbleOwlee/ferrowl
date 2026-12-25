//! The low-level, full-fidelity inbound handler for the CS role.

use std::future::Future;
use std::pin::Pin;

use crate::action::Version;
use crate::error::CallError;

/// Work the connection runs after it queued the answer to an inbound Call.
pub type FollowUp = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Answers CSMS-initiated Calls (e.g. `RemoteStartTransaction`, `Reset`, `ChangeConfiguration`)
/// with full wire fidelity over `rust_ocpp`'s own request/response structs. Uses native RPITIT to
/// mirror [`LogFn`](crate::LogFn) — no `async-trait`. Returning [`Err(CallError)`](CallError)
/// rejects the Call at the protocol level (a `CallError` frame is sent back) without tearing down
/// the connection.
pub trait CsActionHandler<V: Version>: Send + Sync + 'static {
    fn handle_call(
        &self,
        action: V::Action,
    ) -> impl Future<Output = Result<V::Response, CallError>> + Send;

    /// Answers the Call and may return a [`FollowUp`]. The connection runs it after it queued the
    /// answer for sending, and a teardown drops it unfinished (OC-R-216, OC-E-105). The
    /// connection calls only this method, so a handler that overrides it must keep
    /// [`handle_call`](Self::handle_call) consistent with it.
    fn handle_call_with_follow_up(
        &self,
        action: V::Action,
    ) -> impl Future<Output = (Result<V::Response, CallError>, Option<FollowUp>)> + Send {
        let answer = self.handle_call(action);
        async move { (answer.await, None) }
    }

    fn on_connected(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    fn on_disconnected(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}
