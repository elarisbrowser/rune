//! Surfaces of the app's shown under a Wayland window (`NativeSurface::set_wayland_surface`).
//!
//! Each becomes a subsurface of the window's own `wl_surface`, placed below it and desynchronized,
//! so what the app commits to it reaches the screen as it commits it, without a frame of the
//! window's. The window punches the surface's place out of its pixels so the subsurface shows
//! through, and moves the subsurface with the place: a subsurface's position takes effect with the
//! parent's next commit, which is the frame that moved it.
//!
//! The app sizes the surface to its place (`WaylandSurface::on_resize`). The size is surface
//! state, so while the place changes the subsurface is synchronized: the new size waits in the
//! surface's cache and the window's commit applies it together with the position and the hole.
//! The frame after the place settles desynchronizes it again. When a surface has a backdrop
//! colour (`WaylandSurface::backdrop`), one more subsurface lies under them all, one pixel of the
//! colour stretched over the whole window, so wherever a hole shows past its surface it shows the
//! colour instead of what is behind the window. That happens when a buffer drawn for an older size
//! is smaller than its place, and while Hyprland animates the window's size: it crops the window's
//! own surface to the animated box but scales each subsurface by the animated box over the size the
//! window last acked, so a surface away from the window's origin pulls in from its hole's far edges.
//! A subsurface at the origin the size of the window scales to exactly the animated box.
//!
//! This binds `wl_compositor`, `wl_subcompositor`, `wp_viewporter` and
//! `wp_single_pixel_buffer_manager_v1` on winit's own display connection, in a private queue, as
//! `activation` does.

use std::collections::HashSet;
use std::sync::Mutex;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use rune_core::Color;
use rune_media::native_surface::SurfaceDraw;
use rune_media::native_surface::linux::WaylandSurface;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use winit::window::Window;

/// The app surfaces some window has made its subsurface: a `wl_surface` may have one role, so a
/// surface moving to another window waits until the first lets it go.
static CLAIMED: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

fn claim(surface: usize) -> bool {
    CLAIMED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_or_insert_with(HashSet::new).insert(surface)
}

fn unclaim(surface: usize) {
    if let Some(claimed) = CLAIMED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
        claimed.remove(&surface);
    }
}

struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

/// Objects whose events carry nothing the layers need.
macro_rules! ignore_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for State {
            fn event(_: &mut Self, _: &$proxy, _: <$proxy as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(WlCompositor, WlSurface, WlRegion, WlBuffer, WlSubcompositor, WlSubsurface, WpViewporter, WpViewport, WpSinglePixelBufferManagerV1);

/// One app surface under the window.
struct Layer {
    /// The `NativeSurface` it shows (`NativeSurface::key`).
    key: usize,
    surface: WaylandSurface,
    /// The same surface, as a proxy on this connection.
    child: WlSurface,
    subsurface: WlSubsurface,
    /// Where it is and how big, in the window surface's logical coordinates.
    position: (i32, i32),
    size: (i32, i32),
    /// Synchronized with the window, until the frame after its place last changed.
    synced: bool,
}

/// A solid colour under every layer, at the window's origin and its size: always synchronized, so
/// its size lands with the window's commit.
struct Backdrop {
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
    buffer: WlBuffer,
    color: Color,
    /// In the window surface's logical coordinates; (0, 0) until first sized.
    size: (i32, i32),
}

/// What makes backdrops, when the compositor has it all.
struct Painter {
    compositor: WlCompositor,
    viewporter: WpViewporter,
    pixels: WpSinglePixelBufferManagerV1,
}

/// One Wayland window's app surfaces, made on first use and kept with the window.
pub(crate) struct SurfaceLayers {
    conn: Connection,
    queue: EventQueue<State>,
    subcompositor: WlSubcompositor,
    painter: Option<Painter>,
    parent: WlSurface,
    layers: Vec<Layer>,
    backdrop: Option<Backdrop>,
}

impl SurfaceLayers {
    /// None off Wayland, or when the compositor lacks `wl_subcompositor`.
    #[allow(unsafe_code)]
    pub(crate) fn new(window: &Window) -> Option<Self> {
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(handle)) =
            (window.display_handle().ok()?.as_raw(), window.window_handle().ok()?.as_raw())
        else {
            return None;
        };
        // SAFETY: winit owns this `wl_display` and keeps it alive for the event loop, which
        // outlives every window; a foreign backend never closes it.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<State>(&conn).ok()?;
        let subcompositor = globals.bind::<WlSubcompositor, _, _>(&queue.handle(), 1..=1, ()).ok()?;
        let painter = (|| {
            Some(Painter {
                compositor: globals.bind::<WlCompositor, _, _>(&queue.handle(), 4..=6, ()).ok()?,
                viewporter: globals.bind::<WpViewporter, _, _>(&queue.handle(), 1..=1, ()).ok()?,
                pixels: globals.bind::<WpSinglePixelBufferManagerV1, _, _>(&queue.handle(), 1..=1, ()).ok()?,
            })
        })();
        // SAFETY: the pointer is the live `wl_surface` proxy winit created for this window, and
        // the layers are dropped before the window.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast()) }.ok()?;
        let parent = WlSurface::from_id(&conn, id).ok()?;
        Some(Self { conn, queue, subcompositor, painter, parent, layers: Vec::new(), backdrop: None })
    }

    /// Puts the app surfaces among `surfaces` under the window at their places, given in physical
    /// pixels of a window `window` big at `scale`, and takes away those no longer drawn. Call it
    /// before the frame that draws them presents, which commits the positions. Returns the keys of
    /// the surfaces under the window, whose places the frame punches out. While any place is
    /// settling (`settling`), the window needs one more frame.
    #[allow(unsafe_code)]
    pub(crate) fn sync(&mut self, surfaces: &[SurfaceDraw], scale: f64, window: (u32, u32)) -> Vec<usize> {
        let scale = scale.max(f64::EPSILON);
        let logical = |v: f64| (v / scale).round() as i32;
        let mut kept = Vec::with_capacity(surfaces.len());
        for draw in surfaces {
            let Some(surface) = draw.surface.wayland_surface() else { continue };
            let key = draw.surface.key();
            if kept.contains(&key) {
                continue;
            }
            let logical = |v: f32| logical(f64::from(v));
            let position = (logical(draw.rect[0]), logical(draw.rect[1]));
            let size = (logical(draw.rect[2]).max(1), logical(draw.rect[3]).max(1));
            let at = self.layers.iter().position(|layer| layer.key == key && layer.surface.same(&surface));
            let index = match at {
                Some(index) => index,
                None => {
                    // A surface still under another window (or under this one for another key)
                    // waits for that one to let it go.
                    if !claim(surface.as_ptr() as usize) {
                        continue;
                    }
                    // SAFETY: `WaylandSurface` promises a live `wl_surface` on this connection,
                    // kept alive by its handle, which the layer holds.
                    let child = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }
                        .ok()
                        .and_then(|id| WlSurface::from_id(&self.conn, id).ok());
                    let Some(child) = child else {
                        unclaim(surface.as_ptr() as usize);
                        continue;
                    };
                    // A new subsurface starts synchronized, so its first size and position
                    // land together below.
                    let subsurface = self.subcompositor.get_subsurface(&child, &self.parent, &self.queue.handle(), ());
                    subsurface.place_below(&self.parent);
                    self.layers.push(Layer { key, surface, child, subsurface, position: (i32::MIN, 0), size: (0, 0), synced: true });
                    self.layers.len() - 1
                }
            };
            self.layers[index].place(position, size);
            kept.push(key);
        }
        self.layers.retain(|layer| {
            let keep = kept.contains(&layer.key);
            if !keep {
                remove(layer);
            }
            keep
        });
        let color = self.layers.iter().find_map(|layer| layer.surface.backdrop_color());
        self.place_backdrop(color, (logical(f64::from(window.0)), logical(f64::from(window.1))));
        self.queue.flush().ok();
        kept
    }

    /// Keeps the backdrop under every layer, in `color` and the window's logical `size`, or takes
    /// it away when there is no colour or no layer.
    fn place_backdrop(&mut self, color: Option<Color>, size: (i32, i32)) {
        if let Some(backdrop) = self.backdrop.take_if(|backdrop| Some(backdrop.color) != color || self.layers.is_empty()) {
            backdrop.destroy();
        }
        let (Some(color), Some(painter), Some(bottom)) = (color, &self.painter, self.layers.first()) else { return };
        let backdrop = self.backdrop.get_or_insert_with(|| {
            let handle = self.queue.handle();
            let surface = painter.compositor.create_surface(&handle, ());
            let region = painter.compositor.create_region(&handle, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            // Layers come below the window as they arrive, each above the last, so the first is
            // the lowest.
            let subsurface = self.subcompositor.get_subsurface(&surface, &self.parent, &handle, ());
            subsurface.place_below(&bottom.child);
            let viewport = painter.viewporter.get_viewport(&surface, &handle, ());
            let [r, g, b, a] = color.premul_srgb(1.0).map(|c| (f64::from(c.clamp(0.0, 1.0)) * f64::from(u32::MAX)) as u32);
            let buffer = painter.pixels.create_u32_rgba_buffer(r, g, b, a, &handle, ());
            Backdrop { surface, subsurface, viewport, buffer, color, size: (0, 0) }
        });
        if backdrop.size != size {
            backdrop.viewport.set_destination(size.0.max(1), size.1.max(1));
            // Hyprland applies a viewport's size only together with a buffer.
            backdrop.surface.attach(Some(&backdrop.buffer), 0, 0);
            backdrop.surface.damage_buffer(0, 0, 1, 1);
            backdrop.surface.commit();
            backdrop.size = size;
        }
    }

    /// Whether a surface's place changed last frame, so one more frame must commit the window to
    /// hand the surface back its own timing.
    pub(crate) fn settling(&self) -> bool {
        self.layers.iter().any(|layer| layer.synced)
    }

    /// Whether any app surface is under the window.
    pub(crate) fn any(&self) -> bool {
        !self.layers.is_empty()
    }
}

impl Layer {
    /// Moves and sizes the surface for the window's next commit, or, once its place holds, lets
    /// it commit on its own again.
    fn place(&mut self, position: (i32, i32), size: (i32, i32)) {
        if position == self.position && size == self.size {
            if self.synced {
                self.subsurface.set_desync();
                // Applies what the app committed while synchronized, instead of waiting for its
                // next frame, which may not come. The app's hook commits under its own lock, so
                // this never commits a frame it is halfway through.
                if !self.surface.resized(size.0, size.1) {
                    self.child.commit();
                }
                self.synced = false;
            }
            return;
        }
        if !self.synced {
            self.subsurface.set_sync();
            self.synced = true;
        }
        if size != self.size {
            // The app's commit is cached until the window's, which carries the matching hole.
            self.surface.resized(size.0, size.1);
            self.size = size;
        }
        if position != self.position {
            self.subsurface.set_position(position.0, position.1);
            self.position = position;
        }
    }
}

/// Unmaps `layer`'s surface and takes its role away, so another window may take it.
fn remove(layer: &Layer) {
    // Hyprland keeps drawing a surface whose subsurface is destroyed while it still holds a
    // buffer, so the surface drops its buffer first. Desynchronized, the commit lands at once.
    layer.subsurface.set_desync();
    layer.child.attach(None, 0, 0);
    layer.child.commit();
    layer.subsurface.destroy();
    unclaim(layer.surface.as_ptr() as usize);
}

impl Backdrop {
    fn destroy(self) {
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
        self.buffer.destroy();
    }
}

impl Drop for SurfaceLayers {
    fn drop(&mut self) {
        for layer in &self.layers {
            remove(layer);
        }
        if let Some(backdrop) = self.backdrop.take() {
            backdrop.destroy();
        }
        self.subcompositor.destroy();
        if let Some(painter) = &self.painter {
            painter.viewporter.destroy();
            painter.pixels.destroy();
        }
        self.queue.flush().ok();
    }
}
