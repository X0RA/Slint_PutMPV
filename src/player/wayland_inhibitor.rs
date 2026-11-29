//! Wayland idle inhibition via `idle-inhibit-unstable-v1` (`zwp_idle_inhibit_manager_v1`).
//!
//! All calls run on the Slint UI thread, where the window's `wl_display` and
//! `wl_surface` live. `on_surface_teardown` must be called synchronously from
//! `RenderingState::RenderingTeardown` so the guest Wayland backend and proxies
//! are destroyed before winit drops the underlying surface/display.

use std::cell::RefCell;
use std::sync::{mpsc::Sender, Weak};

use super::sleep_inhibitor::WorkerMessage;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use slint::ComponentHandle;
use tracing::{debug, warn};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};

use crate::AppWindow;

thread_local! {
    static WAYLAND_INHIBITOR: RefCell<WaylandInhibitorState> =
        RefCell::new(WaylandInhibitorState::default());
}

#[derive(Default)]
struct WaylandInhibitorState {
    surface_ready: bool,
    desired_active: bool,
    session: Option<WaylandSession>,
    inhibitor: Option<ZwpIdleInhibitorV1>,
    worker: Weak<Sender<WorkerMessage>>,
    unsupported: bool,
    logged_error: bool,
}

impl WaylandInhibitorState {
    fn notify_worker(&self, covered: bool) {
        if let Some(worker) = self.worker.upgrade() {
            let _ = worker.send(WorkerMessage::WaylandCoverage(covered));
        }
    }

    fn release_inhibitor(&mut self) {
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
            if let Some(session) = &self.session {
                if let Err(e) = session.conn.flush() {
                    warn!("could not flush Wayland idle inhibitor release: {e}");
                }
            }
            self.notify_worker(false);
        }
    }

    fn reconcile(&mut self, app: &AppWindow) {
        if !self.desired_active {
            self.release_inhibitor();
            return;
        }
        if !self.surface_ready || self.unsupported || self.inhibitor.is_some() {
            return;
        }
        let session = match &mut self.session {
            Some(session) => session,
            slot @ None => match bind_window(app) {
                AcquireOutcome::Bound(session) => slot.insert(session),
                AcquireOutcome::NotWayland => {
                    self.unsupported = true;
                    return;
                }
                AcquireOutcome::NotReady => return,
                AcquireOutcome::Unsupported => {
                    if !self.logged_error {
                        debug!("Wayland compositor does not advertise zwp_idle_inhibit_manager_v1");
                        self.logged_error = true;
                    }
                    self.unsupported = true;
                    return;
                }
                AcquireOutcome::Failed(message) => {
                    if !self.logged_error {
                        warn!("could not acquire Wayland idle inhibitor: {message}");
                        self.logged_error = true;
                    }
                    return;
                }
            },
        };
        let inhibitor =
            session
                .manager
                .create_inhibitor(&session.surface, &session.queue.handle(), ());
        if let Err(e) = session.conn.flush() {
            inhibitor.destroy();
            warn!("could not flush Wayland idle inhibitor: {e}");
            return;
        }
        self.inhibitor = Some(inhibitor);
        self.logged_error = false;
        self.notify_worker(true);
    }
}

pub(super) fn attach(worker: Weak<Sender<WorkerMessage>>) {
    WAYLAND_INHIBITOR.with(|cell| {
        let mut state = cell.borrow_mut();
        state.worker = worker;
        state.notify_worker(state.inhibitor.is_some());
    });
}

/// Marks the window surface ready for Wayland handle extraction. Called from
/// `RenderingState::RenderingSetup` on the Slint UI thread.
pub(super) fn mark_surface_ready() {
    WAYLAND_INHIBITOR.with(|cell| {
        let mut state = cell.borrow_mut();
        state.surface_ready = true;
        state.unsupported = false;
    });
}

/// Reconciles the Wayland inhibitor against the latest requested playback
/// state. Must be called on the Slint UI thread outside winit's render borrow.
pub(super) fn reconcile(app: &AppWindow) {
    WAYLAND_INHIBITOR.with(|cell| {
        cell.borrow_mut().reconcile(app);
    });
}

/// Updates the desired playback inhibition state and immediately acquires or
/// releases the Wayland idle inhibitor. Must be called on the Slint UI thread.
pub(super) fn set_active(app: &AppWindow, active: bool) {
    WAYLAND_INHIBITOR.with(|cell| {
        let mut state = cell.borrow_mut();
        state.desired_active = active;
        state.reconcile(app);
    });
}

/// Synchronously destroys the Wayland idle inhibitor and guest backend before
/// winit drops the underlying `wl_surface` / `wl_display`. Must be called from
/// `RenderingState::RenderingTeardown` on the Slint UI thread.
pub(super) fn on_surface_teardown() {
    WAYLAND_INHIBITOR.with(|cell| {
        let mut state = cell.borrow_mut();
        state.surface_ready = false;
        state.release_inhibitor();
        state.session = None;
    });
}

struct WaylandSession {
    surface: WlSurface,
    manager: ZwpIdleInhibitManagerV1,
    queue: EventQueue<RegistryState>,
    conn: Connection,
}

impl Drop for WaylandSession {
    fn drop(&mut self) {
        self.manager.destroy();
        if let Err(e) = self.conn.flush() {
            warn!("could not flush Wayland idle inhibitor release: {e}");
        }
    }
}

#[derive(Default)]
struct RegistryState {
    manager: Option<ZwpIdleInhibitManagerV1>,
}

impl Dispatch<WlRegistry, ()> for RegistryState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if state.manager.is_none() && interface == ZwpIdleInhibitManagerV1::interface().name {
                let manager =
                    registry.bind::<ZwpIdleInhibitManagerV1, _, _>(name, version.min(1), qh, ());
                state.manager = Some(manager);
            }
        }
    }
}

impl Dispatch<ZwpIdleInhibitManagerV1, ()> for RegistryState {
    fn event(
        _: &mut Self,
        _: &ZwpIdleInhibitManagerV1,
        _: <ZwpIdleInhibitManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpIdleInhibitorV1, ()> for RegistryState {
    fn event(
        _: &mut Self,
        _: &ZwpIdleInhibitorV1,
        _: <ZwpIdleInhibitorV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

enum AcquireOutcome {
    Bound(WaylandSession),
    NotWayland,
    NotReady,
    Unsupported,
    Failed(String),
}

fn bind_window(app: &AppWindow) -> AcquireOutcome {
    let slint_handle = app.window().window_handle();
    let Ok(display_handle) = slint_handle.display_handle() else {
        return AcquireOutcome::NotReady;
    };
    let Ok(window_handle) = slint_handle.window_handle() else {
        return AcquireOutcome::NotReady;
    };

    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window)) =
        (display_handle.as_raw(), window_handle.as_raw())
    else {
        return AcquireOutcome::NotWayland;
    };

    // SAFETY: We are on the Slint UI thread while the winit window is realized
    // (`surface_ready == true`), and `on_surface_teardown` drops the returned
    // guard synchronously in `RenderingTeardown` before winit destroys the
    // `wl_surface` or `wl_display`.
    let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
    let conn = Connection::from_backend(backend);
    let mut queue: EventQueue<RegistryState> = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = RegistryState::default();
    if let Err(e) = queue.roundtrip(&mut state) {
        return AcquireOutcome::Failed(format!("Wayland registry roundtrip failed: {e}"));
    }

    let Some(manager) = state.manager else {
        return AcquireOutcome::Unsupported;
    };

    // SAFETY: `window.surface` is the live `wl_surface` proxy owned by winit
    // for this window; `ObjectId::from_ptr` does not take ownership of foreign
    // proxies, so dropping our guest `Connection` will not destroy it.
    let surface_id =
        match unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast()) }
        {
            Ok(id) => id,
            Err(e) => {
                manager.destroy();
                let _ = conn.flush();
                return AcquireOutcome::Failed(format!("invalid wl_surface handle: {e}"));
            }
        };
    let surface = match WlSurface::from_id(&conn, surface_id) {
        Ok(surface) => surface,
        Err(e) => {
            manager.destroy();
            let _ = conn.flush();
            return AcquireOutcome::Failed(format!("could not bind wl_surface proxy: {e}"));
        }
    };

    AcquireOutcome::Bound(WaylandSession {
        surface,
        manager,
        queue,
        conn,
    })
}
