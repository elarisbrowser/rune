//! Native panel presentation: prewarm, sharing, and fenced fades. `Presence` decides; this
//! carries out what it asks of AppKit.

use std::{cell::Cell, rc::Rc, time::Duration};
use objc2::{msg_send, rc::Retained};
use objc2_app_kit::NSPanel;
use crate::machine::{Attempt, Effects};
use super::{Panel, set_sharing};
use super::presence::{Effect, Event, Presence};

pub(crate) struct Prewarm {
    presence: Rc<Cell<Presence>>,
    panel: Retained<NSPanel>,
    /// A popover presents the view, so the panel never orders in.
    hosted: bool,
}
impl Drop for Prewarm {
    fn drop(&mut self) {
        let effects = step(&self.presence, Event::PrewarmEnds);
        if self.hosted { hosted(&self.presence, effects) } else { carry_out(&self.panel, &self.presence, effects) }
    }
}

/// Copied out and back, so nothing is held while AppKit runs: a fade's completion can step it
/// from inside `carry_out`.
fn step(presence: &Cell<Presence>, event: Event) -> Effects<Effect> {
    let mut now = presence.get();
    let effects = now.step(event);
    presence.set(now);
    effects
}

fn carry_out(panel: &Retained<NSPanel>, presence: &Rc<Cell<Presence>>, effects: Effects<Effect>) {
    for effect in effects {
        match effect {
            Effect::SetSharing(exclude) => set_sharing(panel, exclude),
            Effect::RejoinSpaces => rejoin_spaces(panel),
            Effect::OrderIn { clear_alpha } => if !panel.isVisible() {
                if clear_alpha { panel.setAlphaValue(0.0); }
                panel.orderFrontRegardless();
            },
            Effect::OrderOut => panel.orderOut(None),
            Effect::SetAlpha(alpha) => panel.setAlphaValue(alpha),
            Effect::IgnoreMouse => panel.setIgnoresMouseEvents(true),
            Effect::DrawOccluded(on) => presence.set(presence.get().with_draws_occluded(on)),
            Effect::Fade { alpha, over } => fade(panel, presence, alpha, over),
            Effect::ResignKey => panel.resignKeyWindow(),
        }
    }
}

/// Shown in a popover, the panel stays ordered out and keeps its alpha: only what it draws changes.
fn hosted(presence: &Cell<Presence>, effects: Effects<Effect>) {
    for effect in effects {
        if let Effect::DrawOccluded(on) = effect { presence.set(presence.get().with_draws_occluded(on)); }
    }
}

/// Ensures a panel lands on the active Space before it orders in.
///
/// For `CanJoinAllSpaces` panels (overlays and non-launcher floating panels), an
/// activation-policy change (its Dock icon shown or hidden) can leave the window server
/// tying the panel to one Space while AppKit still reports the old mask, and setting the
/// same mask again changes nothing. Clearing to `Default` and restoring the mask forces
/// the window server to apply it again, ordering out first if the panel is still shown on
/// another Space.
///
/// For `MoveToActiveSpace` panels (launchers), a panel still shown on another Space orders
/// out first so `OrderIn` (`orderFrontRegardless`) moves it onto the active Space; an
/// already hidden panel needs no mask reset.
fn rejoin_spaces(panel: &NSPanel) {
    use crate::window::spec::{RejoinAction, rejoin_spaces_action, sanitize_collection_behavior};
    use objc2_app_kit::NSWindowCollectionBehavior as Behavior;
    let behavior = panel.collectionBehavior();
    match rejoin_spaces_action(behavior.0, panel.isVisible(), panel.isOnActiveSpace()) {
        RejoinAction::None => {}
        RejoinAction::OrderOut => panel.orderOut(None),
        RejoinAction::ResetAllSpaces { order_out } => {
            if order_out { panel.orderOut(None); }
            let sanitized = Behavior(sanitize_collection_behavior(behavior.0));
            panel.setCollectionBehavior(Behavior::Default);
            panel.setCollectionBehavior(sanitized);
        }
    }
}

/// Animates the panel's alpha to `alpha`, replacing any fade in flight. Over a length, its
/// completion reports back under the fence; with none, it lands at once.
#[allow(unsafe_code)]
fn fade(panel: &Retained<NSPanel>, presence: &Rc<Cell<Presence>>, alpha: f64, over: Option<(Duration, Attempt)>) {
    use objc2::runtime::{AnyClass, AnyObject};
    // SAFETY: AppKit calls on the main thread; the completion handler runs there too.
    unsafe {
        if let Some(context) = AnyClass::get(c"NSAnimationContext") {
            let _: () = msg_send![context, beginGrouping];
            let current: *mut AnyObject = msg_send![context, currentContext];
            let _: () = msg_send![current, setDuration: over.map_or(0.0, |(length, _)| length.as_secs_f64())];
            if let Some((_, fence)) = over {
                let (panel, presence) = (panel.clone(), presence.clone());
                let done = block2::RcBlock::new(move || {
                    let effects = step(&presence, Event::FadeEnded { fence });
                    carry_out(&panel, &presence, effects);
                });
                let _: () = msg_send![current, setCompletionHandler: &*done];
            }
            let animator: *mut AnyObject = msg_send![&**panel, animator];
            let _: () = msg_send![animator, setAlphaValue: alpha];
            let _: () = msg_send![context, endGrouping];
        }
        if over.is_none() { panel.setAlphaValue(alpha); }
    }
}

impl Panel {
    /// Reveals the panel, fading its alpha in over `fade` (instantly when zero).
    pub fn show(&self, fade: Duration) {
        if let Some(at) = self.popover_at.get() {
            // AppKit animates the popover; the panel stays out of sight.
            hosted(&self.presence, step(&self.presence, Event::Show { fade: Duration::ZERO }));
            self.refresh_monitors();
            self.present_popover(at);
            self.pointer.observe(&self.panel, self.wake.as_ref());
            return;
        }
        self.keep_view();
        let effects = step(&self.presence, Event::Show { fade });
        self.refresh_monitors();
        self.pointer.observe(&self.panel, self.wake.as_ref());
        carry_out(&self.panel, &self.presence, effects);
        if self.options.attach_to_key_window { self.attach(); }
    }

    /// Makes the panel a child of the app's key window, at its level.
    #[allow(unsafe_code)]
    fn attach(&self) {
        let Some(mtm) = objc2::MainThreadMarker::new() else { return };
        let Some(key) = objc2_app_kit::NSApplication::sharedApplication(mtm).keyWindow() else { return };
        if std::ptr::eq(&*key, &**self.panel as &objc2_app_kit::NSWindow) { return; }
        let already = self.parent.borrow().as_ref().is_some_and(|p| std::ptr::eq(&**p, &*key));
        if already { return; }
        self.detach();
        self.panel.setLevel(key.level());
        // SAFETY: both are live windows on the main thread; `detach` removes the child before
        // the panel or its parent reference goes.
        unsafe { key.addChildWindow_ordered(&self.panel, objc2_app_kit::NSWindowOrderingMode::Above) };
        *self.parent.borrow_mut() = Some(key);
    }

    /// Takes the panel off the window it's a child of.
    pub(super) fn detach(&self) {
        if let Some(parent) = self.parent.borrow_mut().take() { parent.removeChildWindow(&self.panel); }
    }

    /// Lets the hidden panel draw until the guard drops: a prewarm, or a popover's first frame
    /// before AppKit shows it.
    pub fn prewarm(&self) -> Prewarm {
        let hosted_view = self.popover_at.get().is_some();
        debug_assert!(self.options.prewarm || hosted_view);
        let effects = step(&self.presence, Event::PrewarmBegins);
        if hosted_view { hosted(&self.presence, effects) } else { carry_out(&self.panel, &self.presence, effects) }
        Prewarm { presence: self.presence.clone(), panel: self.panel.clone(), hosted: hosted_view }
    }

    /// Whether the overlay opens in a popover that isn't showing yet, so its first frame must
    /// be drawn before AppKit animates it in.
    pub fn opens_popover(&self) -> bool { self.popover_at.get().is_some() && !self.popover_shown() }

    /// Hides the panel, fading its alpha out over `fade` (instantly when zero). Input stops at
    /// once; `show` restores hit-testing through `pointer.observe`.
    pub fn hide(&self, fade: Duration) {
        if self.popover_at.get().is_some() || self.popover_shown() {
            hosted(&self.presence, step(&self.presence, Event::Hide { fade: Duration::ZERO }));
            self.stop_pointer();
            if let Some(host) = &*self.popover.borrow() { host.close(); }
            return;
        }
        let effects = step(&self.presence, Event::Hide { fade });
        self.stop_pointer();
        carry_out(&self.panel, &self.presence, effects);
        self.detach();
    }

    /// `sharingType` none while shown, or read-only so recorders see the panel again. Hidden,
    /// the panel stays read-only and the request applies at its next show.
    pub fn set_capture_exclusion(&self, exclude: bool) -> crate::OverlaySupport {
        let effects = step(&self.presence, Event::Request { exclude });
        carry_out(&self.panel, &self.presence, effects);
        self.capture_exclusion()
    }
}
