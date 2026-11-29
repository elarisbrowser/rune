use crate::el::Tx;

use super::App;

/// Decision returned by [`App::on_close_request`] and
/// [`WindowSpec::on_close_request`](crate::WindowSpec::on_close_request) when a native window
/// receives a close request (`WindowEvent::CloseRequested`).
///
/// ```no_run
/// use rune::{App, AppSpec, CloseResponse, el};
///
/// let spec = AppSpec::new("Draft", (480.0, 320.0), || true, |_, _| el());
/// App::new(spec)
///     .on_close_request(|has_unsaved, _| {
///         if *has_unsaved { CloseResponse::Defer } else { CloseResponse::Close }
///     })
///     .run();
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseResponse {
    /// Proceed with closing the window as usual (running [`App::on_close`], and finishing or
    /// hiding the window according to [`App::keep_running`]).
    Close,
    /// Keep the window open and commit any state or [`Tx`] changes made in the hook. Close the
    /// window later with [`Tx::close_window`], [`AppHandle::close`], or
    /// [`WindowHandle::close`](crate::WindowHandle::close).
    Defer,
}

impl From<bool> for CloseResponse {
    fn from(close: bool) -> Self {
        if close { Self::Close } else { Self::Defer }
    }
}

enum CloseRequestHookKind<S: 'static> {
    Response(fn(&mut S, &mut Tx) -> CloseResponse),
    LegacyBool(fn(&mut S, &mut Tx) -> bool),
}

impl<S: 'static> Copy for CloseRequestHookKind<S> {}
impl<S: 'static> Clone for CloseRequestHookKind<S> {
    fn clone(&self) -> Self { *self }
}

/// Callback stored by a close-request builder. Kept public only so the builder can accept both
/// the original boolean decision and the richer [`CloseResponse`] without erasing function types.
#[doc(hidden)]
pub struct CloseRequestHook<S: 'static>(CloseRequestHookKind<S>);

impl<S: 'static> Clone for CloseRequestHook<S> {
    fn clone(&self) -> Self { *self }
}

impl<S: 'static> Copy for CloseRequestHook<S> {}

impl<S: 'static> CloseRequestHook<S> {
    pub(crate) fn response(f: fn(&mut S, &mut Tx) -> CloseResponse) -> Self {
        Self(CloseRequestHookKind::Response(f))
    }

    pub(crate) fn run(&self, state: &mut S, tx: &mut Tx) -> CloseResponse {
        match self.0 {
            CloseRequestHookKind::Response(f) => {
                #[cfg(feature = "hot")]
                { crate::hot::patched_or_original!("on_close_request", f, state, tx) }
                #[cfg(not(feature = "hot"))]
                { f(state, tx) }
            }
            CloseRequestHookKind::LegacyBool(f) => {
                #[cfg(feature = "hot")]
                let close = crate::hot::patched_or_original!("on_close_request_legacy_bool", f, state, tx);
                #[cfg(not(feature = "hot"))]
                let close = f(state, tx);
                close.into()
            }
        }
    }
}

/// Return type accepted by `on_close_request`; `bool` remains supported for existing apps.
#[doc(hidden)]
pub trait CloseRequestOutput: close_request_output_sealed::Sealed + Sized + 'static {
    #[doc(hidden)]
    fn hook<S: 'static>(f: fn(&mut S, &mut Tx) -> Self) -> CloseRequestHook<S>;
}

mod close_request_output_sealed {
    pub trait Sealed {}
    impl Sealed for super::CloseResponse {}
    impl Sealed for bool {}
}

impl CloseRequestOutput for CloseResponse {
    fn hook<S: 'static>(f: fn(&mut S, &mut Tx) -> Self) -> CloseRequestHook<S> {
        CloseRequestHook::response(f)
    }
}

impl CloseRequestOutput for bool {
    fn hook<S: 'static>(f: fn(&mut S, &mut Tx) -> Self) -> CloseRequestHook<S> {
        CloseRequestHook(CloseRequestHookKind::LegacyBool(f))
    }
}

impl<S: 'static> App<S> {
    /// Intercepts a user-initiated window-close request (the native close button, Alt+F4, the
    /// window menu's Close, macOS unhandled ⌘W / Window › Close, and assistive activation of the
    /// custom close button) before the window hides, changes lifecycle or first-frame state, or
    /// runs [`App::on_close`].
    ///
    /// Runs inside a normal update transaction so the callback may update state or issue [`Tx`]
    /// requests (for example showing an unsaved-changes confirmation dialog). Returning
    /// [`CloseResponse::Defer`] keeps the window open, commits those changes, and requests a
    /// redraw; close the window later with [`Tx::close_window`], [`AppHandle::close`], or
    /// [`WindowHandle::close`](crate::WindowHandle::close). Returning [`CloseResponse::Close`]
    /// proceeds with closing as usual (running [`App::on_close`]).
    ///
    /// Programmatic close (`Tx::close_window`, `AppHandle::close`, `WindowHandle::close`),
    /// application quit/relaunch, teardown, and an already-exiting event loop bypass this hook
    /// so an approved close completes without re-asking. Apps that do not register this hook
    /// keep the existing close behaviour. Headless scripts deliver it with
    /// `{"close_request": true}`. Ignored on web.
    ///
    /// ```no_run
    /// use rune::{App, AppSpec, CloseResponse, el};
    ///
    /// struct Draft { dirty: bool, confirm_close: bool }
    ///
    /// let spec = AppSpec::new("Draft", (480.0, 320.0), || Draft { dirty: true, confirm_close: false }, |_, _| el());
    /// App::new(spec)
    ///     .on_close_request(|draft, _| {
    ///         if draft.dirty {
    ///             draft.confirm_close = true;
    ///             CloseResponse::Defer
    ///         } else {
    ///             CloseResponse::Close
    ///         }
    ///     })
    ///     .run();
    /// ```
    pub fn on_close_request<R: CloseRequestOutput>(mut self, f: fn(&mut S, &mut Tx) -> R) -> Self {
        self.on_close_request = Some(R::hook(f));
        self
    }
}
