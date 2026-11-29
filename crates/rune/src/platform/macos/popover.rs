//! An overlay presented in an AppKit `NSPopover` (`OverlayOptions::popover`).
//!
//! The overlay's panel keeps winit's view while hidden. Shown, the view moves into the
//! popover's view controller: AppKit draws the arrow, material and shadow, animates it in, out
//! and through size changes, and closes it on a click outside. The bridge points the source
//! window's readbacks at the popover's window meanwhile, and the hidden panel's frame follows
//! the view on screen, so pointer sampling, which measures from the panel, stays exact. Once
//! AppKit reports the popover closed the view returns to the panel.

#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSApplication, NSPanel, NSScreen, NSView, NSWindow};
use objc2_foundation::{NSPoint, NSRect, NSSize};

use crate::{NativePopover, PopoverEdge};

/// `NSPopoverBehaviorTransient`: closes on a click outside, Escape included.
const TRANSIENT: isize = 1;

/// What the delegate and the panel share.
struct Shared {
    panel: Retained<NSPanel>,
    source: Retained<NSWindow>,
    view: Retained<NSView>,
    /// Rune asked it to close, so AppKit's report isn't a dismissal.
    closing: Cell<bool>,
    dismiss: RefCell<Option<Box<dyn Fn()>>>,
}

impl Shared {
    /// Returns the view to the panel once AppKit has let it go.
    fn closed(&self) {
        crate::platform::macos::panel_bridge::set_host(&self.source, None);
        // SAFETY: main-thread AppKit calls on objects the host retains.
        unsafe {
            let _: () = msg_send![&*self.view, removeFromSuperview];
        }
        self.panel.setContentView(Some(&self.view));
        if !self.closing.replace(false)
            && let Some(dismiss) = &*self.dismiss.borrow()
        {
            dismiss();
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RunePopoverDelegate"]
    #[ivars = Rc<Shared>]
    struct Delegate;

    impl Delegate {
        #[unsafe(method(popoverDidClose:))]
        fn did_close(&self, _notification: &AnyObject) { self.ivars().closed(); }
    }
);

pub(crate) struct PopoverHost {
    shared: Rc<Shared>,
    /// A fresh popover for each showing: AppKit keeps state in a closed one (its controller's
    /// view, its frame) that a later showing mustn't inherit.
    popover: RefCell<Retained<AnyObject>>,
    delegate: Retained<Delegate>,
}

impl PopoverHost {
    pub(crate) fn new(
        panel: &Retained<NSPanel>,
        source: &Retained<NSWindow>,
        view: &Retained<NSView>,
    ) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let shared = Rc::new(Shared {
            panel: panel.clone(),
            source: source.clone(),
            view: view.clone(),
            closing: Cell::new(false),
            dismiss: RefCell::new(None),
        });
        let delegate: Retained<Delegate> = {
            let this = mtm.alloc::<Delegate>().set_ivars(shared.clone());
            // SAFETY: `NSObject`'s designated initializer on a freshly allocated instance.
            unsafe { msg_send![super(this), init] }
        };
        let popover = RefCell::new(make_popover(&delegate)?);
        Some(PopoverHost { shared, popover, delegate })
    }

    pub(crate) fn on_dismiss(&self, f: Box<dyn Fn()>) {
        *self.shared.dismiss.borrow_mut() = Some(f);
    }

    pub(crate) fn shown(&self) -> bool {
        // SAFETY: a property read on the main thread.
        unsafe { msg_send![&**self.popover.borrow(), isShown] }
    }

    /// Shows the popover at `size` beside `at`'s anchor, or moves and resizes it there.
    pub(crate) fn present(&self, at: NativePopover, size: (f32, f32)) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some((window, rect)) = anchor_window(mtm, &self.shared.source, at.anchor) else {
            return;
        };
        let Some(content) = window.contentView() else {
            return;
        };
        let local = content.convertRect_fromView(window.convertRectFromScreen(rect), None);
        let edge = native_edge(at.edge, content.isFlipped());
        if !self.shown() {
            let Some(fresh) = make_popover(&self.delegate) else {
                return;
            };
            self.shared.closing.set(false);
            self.shared.panel.setContentView(None);
            // SAFETY: main-thread AppKit calls on the new popover and its controller.
            unsafe {
                let controller: *mut AnyObject = msg_send![&*fresh, contentViewController];
                let _: () = msg_send![controller, setView: &*self.shared.view];
            }
            let old = self.popover.replace(fresh);
            // SAFETY: the closed popover no longer reports to the delegate.
            unsafe {
                let _: () = msg_send![&*old, setDelegate: std::ptr::null_mut::<AnyObject>()];
            }
        }
        let popover = self.popover.borrow();
        crate::platform::macos::appearance::set_object_appearance(&popover, at.scheme);
        let size = NSSize::new(f64::from(size.0), f64::from(size.1));
        // SAFETY: main-thread AppKit calls; `content` is a live view in a visible window.
        unsafe {
            let _: () = msg_send![&**popover, setContentSize: size];
            let _: () = msg_send![&**popover, showRelativeToRect: local, ofView: &*content, preferredEdge: edge];
        }
        drop(popover);
        if let Some(host) = self.shared.view.window() {
            host.setAcceptsMouseMovedEvents(true);
            crate::platform::macos::panel_bridge::set_host(&self.shared.source, Some(&host));
        }
        self.follow_view();
    }

    /// Resizes a shown popover; AppKit animates it.
    pub(crate) fn resize(&self, size: (f32, f32)) {
        let size = NSSize::new(f64::from(size.0), f64::from(size.1));
        // SAFETY: a property write on the main thread.
        unsafe {
            let _: () = msg_send![&**self.popover.borrow(), setContentSize: size];
        }
        self.follow_view();
    }

    pub(crate) fn close(&self) {
        if !self.shown() {
            return;
        }
        self.shared.closing.set(true);
        // SAFETY: main-thread AppKit call; `popoverDidClose:` follows once its animation ends.
        unsafe {
            let _: () = msg_send![&**self.popover.borrow(), close];
        }
    }

    /// Keeps the hidden panel and the source window over the view's place on screen, where
    /// pointer sampling and winit's geometry look for it.
    pub(crate) fn follow_view(&self) {
        let view = &self.shared.view;
        let Some(host) = view.window() else { return };
        if !self.shown() {
            return;
        }
        let rect = host.convertRectToScreen(view.convertRect_toView(view.bounds(), None));
        if self.shared.panel.frame() != rect {
            self.shared.source.setFrame_display(rect, false);
            self.shared.panel.setFrame_display(rect, false);
        }
    }
}

impl Drop for PopoverHost {
    fn drop(&mut self) {
        // SAFETY: main-thread AppKit calls on retained objects.
        unsafe {
            let _: () = msg_send![&**self.popover.borrow(), setDelegate: std::ptr::null_mut::<AnyObject>()];
            if self.shown() {
                self.shared.closing.set(true);
                let _: () = msg_send![&**self.popover.borrow(), close];
            }
        }
        if !self
            .shared
            .view
            .window()
            .is_some_and(|w| std::ptr::eq(&*w, &**self.shared.panel as &NSWindow))
        {
            self.shared.closed();
        }
    }
}

/// A transient, animated popover with an empty controller, reporting to `delegate`, which the
/// host retains since `NSPopover` keeps its delegate weakly.
fn make_popover(delegate: &Delegate) -> Option<Retained<AnyObject>> {
    // SAFETY: AppKit classes and selectors on the main thread.
    unsafe {
        let popover: Retained<AnyObject> = msg_send![AnyClass::get(c"NSPopover")?, new];
        let controller: Retained<AnyObject> = msg_send![AnyClass::get(c"NSViewController")?, new];
        let _: () = msg_send![&*popover, setContentViewController: &*controller];
        let _: () = msg_send![&*popover, setBehavior: TRANSIENT];
        let _: () = msg_send![&*popover, setAnimates: true];
        let _: () = msg_send![&*popover, setDelegate: delegate];
        Some(popover)
    }
}

/// The frontmost ordinary window holding the anchor's centre, and the anchor in AppKit's
/// bottom-left screen space.
fn anchor_window(
    mtm: MainThreadMarker,
    source: &NSWindow,
    [x, y, w, h]: [f32; 4],
) -> Option<(Retained<NSWindow>, NSRect)> {
    let primary = NSScreen::screens(mtm).firstObject()?.frame();
    let top = primary.origin.y + primary.size.height;
    let rect = NSRect::new(
        NSPoint::new(f64::from(x), top - f64::from(y + h)),
        NSSize::new(f64::from(w), f64::from(h)),
    );
    let centre = NSPoint::new(
        rect.origin.x + rect.size.width / 2.0,
        rect.origin.y + rect.size.height / 2.0,
    );
    // SAFETY: `orderedWindows` returns the app's windows front to back, on the main thread.
    let windows: Retained<objc2_foundation::NSArray<NSWindow>> =
        unsafe { msg_send![&*NSApplication::sharedApplication(mtm), orderedWindows] };
    let window = windows.iter().find(|window| {
        let frame = window.frame();
        window.isVisible()
            && !std::ptr::eq(&**window, source)
            && !crate::platform::macos::is_panel_object(window)
            && centre.x >= frame.origin.x
            && centre.x <= frame.origin.x + frame.size.width
            && centre.y >= frame.origin.y
            && centre.y <= frame.origin.y + frame.size.height
    })?;
    Some((window, rect))
}

/// `NSRectEdge` in the anchor view's own coordinates.
fn native_edge(edge: PopoverEdge, flipped: bool) -> usize {
    const MIN_X: usize = 0;
    const MIN_Y: usize = 1;
    const MAX_X: usize = 2;
    const MAX_Y: usize = 3;
    match (edge, flipped) {
        (PopoverEdge::Left, _) => MIN_X,
        (PopoverEdge::Right, _) => MAX_X,
        (PopoverEdge::Top, false) | (PopoverEdge::Bottom, true) => MAX_Y,
        (PopoverEdge::Top, true) | (PopoverEdge::Bottom, false) => MIN_Y,
    }
}
