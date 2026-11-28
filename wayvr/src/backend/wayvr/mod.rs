pub mod client;
mod comp;
pub mod hit_test;
mod icon;
mod image_importer;
mod input_capture;
pub mod process;
mod session;
mod session_protocol;
mod time;
pub mod window;

use anyhow::Context;
use comp::Application;
use glam::{DVec2, Vec2};
use session::{SessionRegistry, app_key, tag_key};
use slotmap::{DenseSlotMap, SecondaryMap};
use smallvec::SmallVec;
use smithay::{
    backend::input::Keycode,
    desktop::PopupManager,
    input::{SeatState, keyboard::XkbConfig, pointer::CursorImageStatus},
    output::{Mode, Output},
    reexports::{
        wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager as kde_decoration,
        wayland_server::{
            self, Resource,
            backend::ClientId,
            protocol::{wl_buffer, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Size},
    wayland::{
        compositor::{self, SurfaceData, with_states},
        dmabuf::{DmabufFeedbackBuilder, DmabufState},
        relative_pointer::RelativePointerManagerState,
        selection::{
            data_device::DataDeviceState, ext_data_control as selection_ext,
            primary_selection::PrimarySelectionState, wlr_data_control as selection_wlr,
        },
        shell::{
            kde::decoration::KdeDecorationState,
            xdg::{
                SurfaceCachedState, ToplevelSurface, XdgShellState, XdgToplevelSurfaceData,
                decoration::XdgDecorationState,
            },
        },
        shm::ShmState,
        viewporter::ViewporterState,
    },
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_protocols::xdg::shell::server::xdg_toplevel;
use wayvr_ipc::packet_client::{PositionMode, WvrProcessLaunchParams};
use wgui::{gfx::ImageView, globals::WguiGlobals, log::LogErr};
use wlx_capture::frame::Transform;
use wlx_common::{
    astr_containers::AStrMapExt,
    audio,
    config::{DefaultPositioning, GeneralConfig, InputCaptureMethod},
    desktop_finder::DesktopFinder,
    overlays::BackendAttribValue,
};
use xkbcommon::xkb;

use crate::{
    backend::{
        input::InputState,
        task::{OverlayTask, SpawnPos, TaskContainer, TaskType, ToggleMode},
        wayvr::{
            image_importer::ImageImporter,
            input_capture::InputCapture,
            process::{KillSignal, Process},
            window::CreateWindowParams,
        },
    },
    graphics::WGfxExtras,
    ipc::{event_queue::SyncEventQueue, ipc_server},
    overlays::{
        anchor::ALTTAB_HELP_NAME,
        drag_item::{DRAG_ITEM_NAME, create_drag_item},
        keyboard::KEYBOARD_NAME,
        wayvr::{WvrCommand, create_wl_window_overlay},
    },
    state::AppState,
    subsystem::{
        dbus::DbusConnector,
        hid::{self, MODS_TO_KEYS, WheelDelta},
        input::HidWrapper,
    },
    windowing::{
        OverlayID, OverlaySelector, backend::OverlayEventData, client_size_from_overlay_size,
        overlay_size_from_client_size,
    },
};

pub use hit_test::{WvrHitTarget, build_hit_context};

fn saved_window_size(
    config: &GeneralConfig,
    name: Option<&str>,
    restore_on_spawn: bool,
) -> Option<[u32; 2]> {
    if !restore_on_spawn {
        return None;
    }
    config.attribs.arc_get(name?).and_then(|attrs| {
        attrs.iter().find_map(|attr| match attr {
            BackendAttribValue::WindowSize(size) => Some(*size),
            _ => None,
        })
    })
}

#[derive(Debug, Clone)]
pub struct WaylandEnv {
    pub display_num: u32,
}

impl WaylandEnv {
    pub fn wayland_display_num_string(&self) -> String {
        // e.g. "wayland-20"
        format!("wayland-{}", self.display_num)
    }
    pub fn display_num_string(&self) -> String {
        // e.g. ":20"
        format!(":{}", self.display_num)
    }
}

#[derive(Clone)]
pub struct ProcessWayVREnv {
    pub display_auth: Option<String>,
    pub display_name: Option<String>, // Externally spawned process by a user script
}

#[derive(Clone)]
pub enum WayVRTask {
    NewToplevel(ClientId, ToplevelSurface),
    FirstToplevelCommit(ToplevelSurface),
    DropToplevel(ClientId, ToplevelSurface),
    MinimizeRequest(ClientId, ToplevelSurface),
    TitleChange(ClientId, ToplevelSurface),
    IconChange(ToplevelSurface),
    WindowIdentityChanged(ToplevelSurface),
    FreezeWindowState(ToplevelSurface, Arc<str>),
    RenameWindowState(Arc<str>, Arc<str>),
    ForgetWindowState(Arc<str>),
    VisibilityChange(window::WindowHandle, bool),
    ProcessTerminationRequest(process::ProcessHandle, KillSignal),
    CloseWindowRequest(window::WindowHandle),
    DndStarted {
        icon: Option<WlSurface>,
        pointer: usize,
    },
    DndDropped,
}

#[derive(Clone)]
struct PendingRelease {
    index: MouseIndex,
    pos: Vec2,
    target: PointerFocusTarget,
    hover_window: window::WindowHandle,
    freeze_until: Instant,
}

pub struct WvrServerState {
    pub manager: client::WayVRCompositor,
    pub wm: window::WindowManager,
    pub processes: DenseSlotMap<process::ProcessHandle, process::Process>,
    pub dbus_address: Option<Arc<str>>,
    pub tasks: SyncEventQueue<WayVRTask>,
    ticks: u64,
    cur_modifiers: u8,
    mouse_freeze: Instant,
    pending_release: Option<PendingRelease>,
    last_hover: Option<window::MouseState>,
    window_to_overlay: HashMap<window::WindowHandle, OverlayID>,
    overlay_to_window: SecondaryMap<OverlayID, window::WindowHandle>,
    process_overlays: HashMap<process::ProcessHandle, Vec<OverlayID>>,
    input_capture: Option<InputCapture>,
    input_capture_init_attempted: bool,
    capture_input: bool,
    has_input_focus: bool,
    grab_toast_sent: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MouseIndex {
    Left,
    Center,
    Right,
}

#[derive(Clone)]
pub enum PointerFocusTarget {
    Surface { surface: WlSurface, origin: Vec2 },
    Toplevel,
    None,
}

const KEY_REPEAT_DELAY: i32 = 500;
const KEY_REPEAT_RATE: i32 = 50;
const WAYVR_SCREEN_RES: [i32; 2] = [2560, 1440];

impl WvrServerState {
    #[allow(clippy::tuple_array_conversions)]
    pub fn new(
        gfx_extras: &WGfxExtras,
        config: &GeneralConfig,
        capture_input: bool,
    ) -> anyhow::Result<Self> {
        const fn filter_allow_any(_: &wayland_server::Client) -> bool {
            true
        }
        log::info!("Initializing WayVR server");
        let display: wayland_server::Display<Application> = wayland_server::Display::new()?;
        let dh = display.handle();
        let compositor = compositor::CompositorState::new::<Application>(&dh);
        let xdg_shell = XdgShellState::new::<Application>(&dh);
        let _session_global = dh.create_global::<Application,
            session_protocol::server::xdg_session_manager_v1::XdgSessionManagerV1, _>(1, ());
        let xdg_toplevel_tags =
            smithay::wayland::xdg_toplevel_tag::XdgToplevelTagManager::new::<Application>(&dh);
        let mut xdg_toplevel_icons =
            smithay::wayland::xdg_toplevel_icon::XdgToplevelIconManager::new::<Application>(&dh);
        xdg_toplevel_icons.add_icon_size(64);
        if std::env::var("WAYVR_DISABLE_TOPLEVEL_ICONS")
            .ok()
            .as_deref()
            .is_some_and(|value| !value.is_empty() && value != "0")
        {
            dh.disable_global::<Application>(xdg_toplevel_icons.global());
        }
        let stored_keys: HashSet<Arc<str>> = config
            .sets
            .iter()
            .flat_map(|set| set.overlays.keys().chain(set.hidden_overlays.keys()))
            .cloned()
            .collect();
        let mut seat_state = SeatState::new();
        let shm = ShmState::new::<Application>(&dh, Vec::new());
        let data_device = DataDeviceState::new::<Application>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Application>(&dh);
        let mut seat = seat_state.new_wl_seat(&dh, "wayvr");

        let ext_data_control_state = selection_ext::DataControlState::new::<Application, _>(
            &dh,
            Some(&primary_selection_state),
            filter_allow_any,
        );
        let wlr_data_control_state = selection_wlr::DataControlState::new::<Application, _>(
            &dh,
            Some(&primary_selection_state),
            filter_allow_any,
        );

        let xdg_decoration_state = XdgDecorationState::new::<Application>(&dh);
        let kde_decoration_state =
            KdeDecorationState::new::<Application>(&dh, kde_decoration::Mode::Server);
        let relative_pointer_state = RelativePointerManagerState::new::<Application>(&dh);
        let viewporter = ViewporterState::new::<Application>(&dh);

        let dummy_milli_hz = 60000; /* refresh rate in millihertz */

        let output = Output::new(
            String::from("wayvr_display"),
            smithay::output::PhysicalProperties {
                size: (530, 300).into(), //physical size in millimeters
                subpixel: smithay::output::Subpixel::None,
                make: String::from("Completely Legit"),
                model: String::from("Virtual WayVR Display"),
                serial_number: String::new(),
            },
        );

        let mode = Mode {
            refresh: dummy_milli_hz,
            size: (WAYVR_SCREEN_RES[0], WAYVR_SCREEN_RES[1]).into(), //logical size in pixels
        };

        let _global = output.create_global::<Application>(&dh);
        output.change_current_state(Some(mode), None, None, None);
        output.set_preferred(mode);

        let main_device = {
            let (major, minor) = gfx_extras.drm_device.as_ref().context("No DRM device!")?;
            libc::makedev(*major as _, *minor as _)
        };

        // this will throw a compile-time error if smithay's drm-fourcc is out of sync with wlx-capture's
        let mut formats: Vec<smithay::backend::allocator::Format> = vec![];

        for f in &*gfx_extras.drm_formats {
            formats.push(*f);
        }

        let dmabuf_state = DmabufFeedbackBuilder::new(main_device, formats.clone())
            .build()
            .map_or_else(
                |_| {
                    log::info!("Falling back to zwp_linux_dmabuf_v1 version 3.");
                    let mut dmabuf_state = DmabufState::new();
                    let dmabuf_global =
                        dmabuf_state.create_global::<Application>(&display.handle(), formats);
                    (dmabuf_state, dmabuf_global, None)
                },
                |default_feedback| {
                    let mut dmabuf_state = DmabufState::new();
                    let dmabuf_global = dmabuf_state
                        .create_global_with_default_feedback::<Application>(
                            &display.handle(),
                            &default_feedback,
                        );
                    (dmabuf_state, dmabuf_global, Some(default_feedback))
                },
            );

        let seat_keyboard =
            seat.add_keyboard(XkbConfig::default(), KEY_REPEAT_DELAY, KEY_REPEAT_RATE)?;
        let seat_pointer = seat.add_pointer();

        let tasks = SyncEventQueue::new();

        let dma_importer = ImageImporter::new(gfx_extras.gfx_pool.clone());

        let state = Application {
            output,
            image_importer: dma_importer,
            display_handle: dh,
            compositor,
            xdg_shell,
            xdg_toplevel_tags,
            xdg_toplevel_icons,
            pending_icon_changes: HashMap::new(),
            current_icons: HashMap::new(),
            sessions: SessionRegistry::new(stored_keys),
            toplevel_tags: HashMap::new(),
            seat,
            seat_state,
            shm,
            data_device,
            primary_selection_state,
            wlr_data_control_state,
            ext_data_control_state,
            xdg_decoration_state,
            kde_decoration_state,
            relative_pointer_state,
            wayvr_tasks: tasks.clone(),
            dmabuf_state,
            popup_manager: PopupManager::default(),
            viewporter,
            redraw_requests: HashSet::new(),
            no_server_decorations: HashSet::new(),
            pending_frame_callbacks: HashMap::new(),
            cursor_image: CursorImageStatus::default_named(),
            vr_pointer: 0,
            pointer_button_owner: None,
            dnd_pointer: None,
        };

        Ok(Self {
            manager: client::WayVRCompositor::new(state, display, seat_keyboard, seat_pointer)?,
            processes: Default::default(),
            dbus_address: None,
            wm: window::WindowManager::new(),
            ticks: 0,
            tasks,
            cur_modifiers: 0,
            mouse_freeze: Instant::now(),
            pending_release: None,
            last_hover: None,
            window_to_overlay: HashMap::new(),
            overlay_to_window: SecondaryMap::new(),
            process_overlays: HashMap::new(),
            input_capture: None,
            input_capture_init_attempted: false,
            capture_input,
            has_input_focus: false,
            grab_toast_sent: false,
        })
    }

    #[allow(clippy::too_many_lines)]
    pub fn tick_events(app: &mut AppState) -> anyhow::Result<()> {
        let Some(wvr_server) = app.wvr_server.as_mut() else {
            return Ok(());
        };

        app.ipc_server.tick(&mut ipc_server::TickParams {
            wvr_server,
            input_state: &app.input_state,
            signals: &app.wayvr_signals,
            hid_wrapper: &mut app.hid_provider,
        });

        // Keep launch records while wl client is attached
        let attached_processes: HashSet<_> = wvr_server
            .manager
            .clients
            .iter()
            .map(|client| client.process)
            .collect();
        let mut to_remove: SmallVec<[process::ProcessHandle; 2]> = SmallVec::new();

        for (handle, process) in &mut wvr_server.processes {
            if !process.is_running() && !attached_processes.contains(&handle) {
                to_remove.push(handle);
            }
        }

        for p_handle in &to_remove {
            wvr_server.processes.remove(*p_handle);
            wvr_server.process_removed(&mut app.tasks, *p_handle);
        }

        while let Some(task) = wvr_server.tasks.read() {
            match task {
                WayVRTask::NewToplevel(client_id, toplevel) => {
                    log::debug!(
                        "NewToplevel: client: {client_id:?}, toplevel: {:?}",
                        toplevel.xdg_toplevel().id()
                    );
                    let toplevel = Rc::new(toplevel);

                    // Attach newly created toplevel surfaces to displays
                    for client in &wvr_server.manager.clients {
                        if client.client.id() != client_id {
                            continue;
                        }

                        let process_handle = client.process;
                        if !wvr_server.processes.contains_key(process_handle) {
                            log::error!(
                                "WayVR window creation failed: Process for PID {} was removed after the client connected.",
                                client.pid
                            );
                            continue;
                        }

                        let output_bounds = wvr_server.manager.state.output_logical_size();

                        let (min_size, max_size) = with_states(toplevel.wl_surface(), |state| {
                            let mut guard = state.cached_state.get::<SurfaceCachedState>();
                            let current = guard.current();

                            let mut min_size = current.min_size;
                            let mut max_size = current.max_size;

                            if min_size.is_empty() {
                                min_size = Size::new(1, 1);
                            }

                            if max_size.is_empty() {
                                max_size = output_bounds;
                            } else {
                                max_size = max_size.clamp(Size::new(1, 1), output_bounds);
                            }

                            (min_size, max_size)
                        });

                        // Size, icon & fallback title comes from process
                        let (fallback_size, pos, fallback_title, icon, is_cage) =
                            match wvr_server.processes.get(process_handle) {
                                Some(Process::Managed(p)) => {
                                    let size: Size<i32, Logical> =
                                        Size::new(p.resolution[0] as _, p.resolution[1] as _);

                                    (
                                        size.clamp(min_size, max_size),
                                        p.pos_mode,
                                        Some(p.app_name.clone()),
                                        p.icon.clone(),
                                        p.exec_path.ends_with("cage"),
                                    )
                                }
                                _ => (
                                    Size::new(1920, 1080).clamp(min_size, max_size),
                                    match app.session.config.default_positioning {
                                        DefaultPositioning::Anchored => PositionMode::Anchor,
                                        DefaultPositioning::Floating => PositionMode::Float,
                                        DefaultPositioning::Static => PositionMode::Static,
                                    },
                                    None,
                                    None,
                                    false,
                                ),
                            };

                        let (xdg_title, app_id): (Option<String>, Option<String>) =
                            with_states(toplevel.wl_surface(), |states| {
                                states.data_map.get::<XdgToplevelSurfaceData>().map_or(
                                    (None, None),
                                    |t| {
                                        let t = t.lock().unwrap();
                                        (t.title.clone(), t.app_id.clone())
                                    },
                                )
                            });
                        let app_id: Option<Arc<str>> =
                            app_id.filter(|s| !s.is_empty()).map(Into::into);
                        let parent = toplevel.parent().and_then(|surface| {
                            wvr_server
                                .wm
                                .windows
                                .iter()
                                .find(|(_, window)| *window.toplevel.wl_surface() == surface)
                                .map(|(handle, _)| handle)
                        });
                        let (name, restore_on_spawn) =
                            wvr_server.window_identity(&toplevel, app_id.as_deref(), parent, None);
                        let ssd = wvr_server
                            .manager
                            .state
                            .has_server_side_decorations(toplevel.wl_surface());
                        let initial_size = saved_window_size(
                            &app.session.config,
                            name.as_deref(),
                            restore_on_spawn,
                        )
                        .map_or(fallback_size, |size| {
                            client_size_from_overlay_size(size, ssd).clamp(min_size, max_size)
                        });
                        let initial_overlay_size = overlay_size_from_client_size(
                            [initial_size.w as u32, initial_size.h as u32],
                            ssd,
                        );

                        let window_handle = wvr_server.wm.create_window(CreateWindowParams {
                            toplevel: toplevel.clone(),
                            process: process_handle,
                            bounds: output_bounds,
                            min_size,
                            max_size,
                            size_x: initial_size.w as _,
                            size_y: initial_size.h as _,
                            app_id: app_id.clone(),
                            parent,
                            name: name.clone(),
                            restore_on_spawn,
                        });

                        toplevel.with_pending_state(|state| {
                            state.bounds = Some(output_bounds);
                            // suggest an initial size but let the app request a different one
                            state.size = Some(initial_size);
                            state.states.set(xdg_toplevel::State::Activated);
                        });
                        // xdg-shell requires an empty commit before initial configure
                        if wvr_server
                            .manager
                            .state
                            .sessions
                            .committed_toplevels
                            .contains(&toplevel.xdg_toplevel().id())
                        {
                            wvr_server.send_first_configure(&toplevel);
                        }

                        let mut title: Arc<str> = fallback_title
                            .map(Arc::from)
                            .or_else(|| name.clone())
                            .unwrap_or_else(|| format!("P{}", client.pid).into());

                        let spawn_pos = SpawnPos::WlDefault(
                            window_handle,
                            wvr_server.last_process_overlay(process_handle),
                        );

                        let mut icon = icon;

                        // Try to get title from xdg_toplevel, unless it's running in cage
                        if !is_cage {
                            let mut needs_title = true;
                            if let Some(xdg_title) = xdg_title {
                                needs_title = false;
                                title = xdg_title.into();
                            }

                            // Try to get title & icon from desktop entry
                            if let Some(app_id) = app_id.as_deref()
                                && let Some(desktop_entry) =
                                    app.desktop_finder.get_cached_entry(app_id)
                            {
                                if needs_title {
                                    title = desktop_entry.app_name.as_ref().into();
                                }
                                if icon.is_none()
                                    && let Some(icon_path) = desktop_entry.icon_path.as_ref()
                                {
                                    icon = Some(icon_path.as_ref().into());
                                }
                            }
                        }

                        let icon = icon::toplevel_icon(
                            toplevel.wl_surface(),
                            &wvr_server.manager.state.current_icons,
                            &app.desktop_finder,
                        )
                        .or(icon);

                        // Fall back to identicon
                        let icon = match icon {
                            Some(icon) => icon,
                            None => DesktopFinder::create_icon(&title)?.into(),
                        };

                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
                            OverlaySelector::Nothing,
                            spawn_pos,
                            Box::new(move |app: &mut AppState| {
                                let (identity, restore_on_spawn, overlay_size) = app
                                    .wvr_server
                                    .as_ref()
                                    .and_then(|wvr| {
                                        wvr.wm.windows.get(window_handle).map(|win| {
                                            let ssd =
                                                wvr.manager.state.has_server_side_decorations(
                                                    win.toplevel.wl_surface(),
                                                );
                                            (
                                                win.name.clone(),
                                                win.restore_on_spawn,
                                                overlay_size_from_client_size(
                                                    [win.size_x, win.size_y],
                                                    ssd,
                                                ),
                                            )
                                        })
                                    })
                                    .unwrap_or((None, false, initial_overlay_size));
                                let persistent = identity.is_some();
                                let name =
                                    identity.unwrap_or_else(|| window_handle.transient_name());
                                let icon = app
                                    .wvr_server
                                    .as_ref()
                                    .and_then(|wvr| {
                                        wvr.wm.windows.get(window_handle).and_then(|window| {
                                            icon::toplevel_icon(
                                                window.toplevel.wl_surface(),
                                                &wvr.manager.state.current_icons,
                                                &app.desktop_finder,
                                            )
                                        })
                                    })
                                    .unwrap_or(icon);
                                create_wl_window_overlay(
                                    name,
                                    title,
                                    persistent,
                                    restore_on_spawn,
                                    app,
                                    window_handle,
                                    icon,
                                    overlay_size,
                                    pos,
                                )
                                .context("Could not create WvrWindow overlay")
                                .inspect_err(|e| log::warn!("{e:?}"))
                                .ok()
                            }),
                        )));
                    }
                }
                WayVRTask::FirstToplevelCommit(toplevel) => {
                    let has_window = wvr_server.wm.find_window_handle(&toplevel).is_some();
                    log::debug!(
                        "FirstToplevelCommit toplevel: {:?}, has_window: {has_window}",
                        toplevel.xdg_toplevel().id()
                    );
                    if has_window {
                        wvr_server.send_first_configure(&toplevel);
                    }
                }
                WayVRTask::DropToplevel(client_id, toplevel) => {
                    for client in &wvr_server.manager.clients {
                        if client.client.id() != client_id {
                            continue;
                        }

                        let Some(window_handle) = wvr_server.wm.find_window_handle(&toplevel)
                        else {
                            log::warn!("DropToplevel: Couldn't find matching window handle");
                            continue;
                        };

                        let process_handle = wvr_server
                            .wm
                            .windows
                            .get(window_handle)
                            .map(|window| window.process);

                        if let Some(oid) = wvr_server.window_to_overlay.remove(&window_handle) {
                            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Drop(
                                OverlaySelector::Id(oid),
                            )));
                            wvr_server.overlay_to_window.remove(oid);

                            if let Some(process_handle) = process_handle.as_ref() {
                                let empty = if let Some(overlays) =
                                    wvr_server.process_overlays.get_mut(process_handle)
                                {
                                    overlays.retain(|other| *other != oid);
                                    overlays.is_empty()
                                } else {
                                    false
                                };

                                if empty {
                                    wvr_server.process_overlays.remove(process_handle);
                                }
                            }
                        }

                        if let Some(key) = wvr_server
                            .wm
                            .windows
                            .get(window_handle)
                            .and_then(|w| w.name.clone())
                        {
                            wvr_server.manager.state.sessions.stored_keys.insert(key);
                        }
                        wvr_server.wm.remove_window(window_handle);
                    }
                }
                WayVRTask::WindowIdentityChanged(toplevel) => {
                    let Some(handle) = wvr_server.wm.find_window_handle(&toplevel) else {
                        continue;
                    };
                    let app_id: Option<Arc<str>> = with_states(toplevel.wl_surface(), |states| {
                        states
                            .data_map
                            .get::<XdgToplevelSurfaceData>()
                            .and_then(|d| {
                                d.lock()
                                    .unwrap()
                                    .app_id
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(Into::into)
                            })
                    });
                    let parent = toplevel.parent().and_then(|surface| {
                        wvr_server
                            .wm
                            .windows
                            .iter()
                            .find(|(_, w)| *w.toplevel.wl_surface() == surface)
                            .map(|(id, _)| id)
                    });
                    let (key, restore) = wvr_server.window_identity(
                        &toplevel,
                        app_id.as_deref(),
                        parent,
                        Some(handle),
                    );
                    let saved_size =
                        saved_window_size(&app.session.config, key.as_deref(), restore);
                    let ssd = wvr_server
                        .manager
                        .state
                        .has_server_side_decorations(toplevel.wl_surface());
                    if let Some(window) = wvr_server.wm.windows.get_mut(handle) {
                        window.app_id = app_id;
                        window.parent = parent;
                        if window.name != key || window.restore_on_spawn != restore {
                            window.name.clone_from(&key);
                            window.restore_on_spawn = restore;
                            if !toplevel.is_initial_configure_sent()
                                && let Some(size) = saved_size
                            {
                                let size = window.clamp_configure_size(
                                    client_size_from_overlay_size(size, ssd),
                                    window.bounds,
                                );
                                toplevel.with_pending_state(|state| state.size = Some(size));
                                window.remember_committed_size(size, None);
                            }
                            if let Some(oid) = wvr_server.window_to_overlay.get(&handle) {
                                let persistent = key.is_some();
                                let name = key.unwrap_or_else(|| handle.transient_name());
                                app.tasks
                                    .enqueue(TaskType::Overlay(OverlayTask::SetOverlayName(
                                        *oid, name, persistent, restore,
                                    )));
                            }
                        }
                    }
                }
                WayVRTask::FreezeWindowState(toplevel, key) => {
                    if let Some(handle) = wvr_server.wm.find_window_handle(&toplevel)
                        && let Some(oid) = wvr_server.window_to_overlay.get(&handle)
                    {
                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::ForgetWindowState(*oid, key)));
                    }
                }
                WayVRTask::RenameWindowState(old, new) => {
                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::RenameWindowState(old, new)));
                }
                WayVRTask::ForgetWindowState(key) => {
                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::ClearWindowState(key)));
                }
                WayVRTask::VisibilityChange(window_handle, visible) => {
                    if let Some(oid) = wvr_server.window_to_overlay.get(&window_handle) {
                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                                OverlaySelector::Id(*oid),
                                if visible {
                                    ToggleMode::EnsureOn
                                } else {
                                    ToggleMode::EnsureOff
                                },
                            )));
                    }
                }
                WayVRTask::MinimizeRequest(client_id, toplevel) => {
                    for client in &wvr_server.manager.clients {
                        if client.client.id() != client_id {
                            continue;
                        }

                        let Some(window_handle) = wvr_server.wm.find_window_handle(&toplevel)
                        else {
                            log::warn!("MinimizeRequest: Couldn't find matching window handle");
                            continue;
                        };

                        if let Some(oid) = wvr_server.window_to_overlay.get(&window_handle) {
                            app.tasks
                                .enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                                    OverlaySelector::Id(*oid),
                                    ToggleMode::EnsureOff,
                                )));
                        }
                    }
                }
                WayVRTask::IconChange(toplevel) => {
                    if let Some(handle) = wvr_server.wm.find_window_handle(&toplevel)
                        && let Some(oid) = wvr_server.window_to_overlay.get(&handle)
                    {
                        let icon = icon::toplevel_icon(
                            toplevel.wl_surface(),
                            &wvr_server.manager.state.current_icons,
                            &app.desktop_finder,
                        );
                        let fallback = wvr_server
                            .wm
                            .windows
                            .get(handle)
                            .and_then(|w| w.app_id.as_deref())
                            .and_then(|id| app.desktop_finder.get_cached_entry(id))
                            .and_then(|entry| entry.icon_path.as_ref())
                            .map(|s| Arc::<str>::from(s.as_ref()));
                        let icon = icon.or(fallback).or_else(|| {
                            let title =
                                with_states(toplevel.wl_surface(), |states| {
                                    states.data_map.get::<XdgToplevelSurfaceData>().and_then(
                                        |data| data.lock().ok().and_then(|data| data.title.clone()),
                                    )
                                })
                                .unwrap_or_else(|| "window".to_owned());
                            DesktopFinder::create_icon(&title).ok().map(Into::into)
                        });
                        if let Some(icon) = icon {
                            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                                OverlaySelector::Id(*oid),
                                Box::new(move |app, owc| {
                                    let _ = owc.backend.notify(
                                        app,
                                        OverlayEventData::WvrCommand(WvrCommand::SetIcon(icon)),
                                    );
                                }),
                            )));
                        }
                    }
                }
                WayVRTask::TitleChange(client_id, toplevel) => {
                    for client in &wvr_server.manager.clients {
                        if client.client.id() != client_id {
                            continue;
                        }
                        let Some(window_handle) = wvr_server.wm.find_window_handle(&toplevel)
                        else {
                            log::warn!("TitleChange: Couldn't find matching window handle");
                            continue;
                        };
                        if let Some(oid) = wvr_server.window_to_overlay.get(&window_handle) {
                            let title: Option<Arc<str>> =
                                with_states(toplevel.wl_surface(), |states| {
                                    states
                                        .data_map
                                        .get::<XdgToplevelSurfaceData>()
                                        .and_then(|data| {
                                            data.lock().ok().and_then(|data| data.title.clone())
                                        })
                                        .filter(|title| !title.is_empty())
                                        .map(Into::into)
                                });
                            if let Some(title) = title {
                                app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                                    OverlaySelector::Id(*oid),
                                    Box::new(move |app, owc| {
                                        owc.title = Some(title);
                                        let _ = owc.backend.notify(
                                            app,
                                            OverlayEventData::WvrCommand(WvrCommand::ReloadTitle),
                                        );
                                    }),
                                )));
                            }
                        }
                    }
                }
                WayVRTask::ProcessTerminationRequest(process_handle, signal) => {
                    if let Some(process) = wvr_server.processes.get_mut(process_handle) {
                        process.kill(signal);
                    }

                    // Don't clean up all windows in case of SIGTERM,
                    // the app might display a confirmation dialog, etc.
                    if !matches!(signal, KillSignal::Kill) {
                        continue;
                    }

                    for (h, w) in &wvr_server.wm.windows {
                        if w.process != process_handle {
                            continue;
                        }

                        let Some(oid) = wvr_server.window_to_overlay.get(&h) else {
                            continue;
                        };
                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Drop(
                            OverlaySelector::Id(*oid),
                        )));
                    }
                }
                WayVRTask::CloseWindowRequest(window_handle) => {
                    if let Some(w) = wvr_server.wm.windows.get(window_handle) {
                        log::info!("Sending window close to {window_handle:?}");
                        w.toplevel.send_close();
                    } else {
                        log::warn!(
                            "Could not close window - no such handle found: {window_handle:?}"
                        );
                    }
                }
                WayVRTask::DndStarted { icon, pointer } => {
                    // don't freeze on drag start
                    wvr_server.mouse_freeze = Instant::now();
                    wvr_server.pending_release = None;

                    let selector = OverlaySelector::Name(DRAG_ITEM_NAME.clone());

                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::DropImmediate(
                            selector.clone(),
                        )));

                    if let Some(icon) = icon {
                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
                            selector,
                            SpawnPos::FixedNoRealign,
                            Box::new(move |app| {
                                create_drag_item(app, icon, pointer)
                                    .inspect_err(|e| {
                                        log::warn!("Could not create drag item overlay: {e:?}");
                                    })
                                    .ok()
                            }),
                        )));
                    }
                }
                WayVRTask::DndDropped => {
                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::DropImmediate(
                            OverlaySelector::Name(DRAG_ITEM_NAME.clone()),
                        )));
                }
            }
        }

        wvr_server.manager.tick_wayland(&mut wvr_server.processes)?;

        if wvr_server.ticks.is_multiple_of(200) {
            wvr_server.manager.cleanup_clients();
            wvr_server.manager.cleanup_handles();
        }

        wvr_server.process_input_capture(
            &mut app.input_state,
            &mut app.tasks,
            &mut app.hid_provider,
            &mut app.audio,
            &app.wgui_globals,
            &app.session.config,
            &app.dbus,
        );

        wvr_server.ticks += 1;

        Ok(())
    }

    pub fn config_changed(&mut self, config: &GeneralConfig) {
        if let Some(cap) = self.input_capture.as_mut() {
            let _ = cap
                .set_pointer_accel(config.wvr_mouse_acceleration, config.wvr_mouse_speed)
                .log_err("Could not set mouse accel/speed");
        }
    }

    pub fn terminate_process(
        &mut self,
        process_handle: process::ProcessHandle,
        signal: KillSignal,
    ) {
        self.tasks
            .send(WayVRTask::ProcessTerminationRequest(process_handle, signal));
    }

    pub fn close_window(&mut self, window_handle: window::WindowHandle) {
        self.tasks
            .send(WayVRTask::CloseWindowRequest(window_handle));
    }

    pub fn overlay_added(&mut self, oid: OverlayID, window: window::WindowHandle) {
        self.overlay_to_window.insert(oid, window);
        self.window_to_overlay.insert(window, oid);

        if let Some(process_handle) = self.wm.windows.get(window).map(|window| window.process) {
            let overlays = self.process_overlays.entry(process_handle).or_default();
            overlays.retain(|other| *other != oid);
            overlays.push(oid);
        }
    }

    fn last_process_overlay(&self, process_handle: process::ProcessHandle) -> Option<OverlayID> {
        self.process_overlays
            .get(&process_handle)
            .and_then(|overlays| overlays.last())
            .copied()
    }

    /// session restore send as part of first configure
    fn send_first_configure(&self, toplevel: &ToplevelSurface) {
        if toplevel.is_initial_configure_sent() {
            return;
        }
        if let Some(s) = self.manager.state.sessions.get_toplevel(toplevel)
            && s.restore_requested
            && self.manager.state.sessions.stored_keys.contains(&s.key)
            && let Some(resource) = s.restore_resource.as_ref()
        {
            resource.restored();
        }
        let serial = toplevel.send_configure();
        log::debug!(
            "Initial configure sent: to toplevel: {:?}, serial: {serial:?}",
            toplevel.xdg_toplevel().id()
        );
    }

    /// Identifier key based on xdg session or app_id+tags or app_id+pid
    fn window_identity(
        &self,
        toplevel: &ToplevelSurface,
        app_id: Option<&str>,
        parent: Option<window::WindowHandle>,
        except: Option<window::WindowHandle>,
    ) -> (Option<Arc<str>>, bool) {
        let session = self.manager.state.sessions.get_toplevel(toplevel);
        let tag = self
            .manager
            .state
            .toplevel_tags
            .get(&toplevel.xdg_toplevel().id());
        let identity = session
            .map(|s| (s.key.clone(), s.restore_requested))
            .or_else(|| {
                app_id
                    .zip(tag)
                    .map(|(app_id, tag)| (tag_key(app_id, tag), true))
            })
            .or_else(|| {
                let app_id = app_id?;
                if parent.is_some()
                    || self.wm.windows.iter().any(|(id, w)| {
                        Some(id) != except
                            && w.parent.is_none()
                            && w.app_id.as_deref() == Some(app_id)
                    })
                {
                    None
                } else {
                    Some((app_key(app_id), true))
                }
            });
        match identity {
            Some((key, restore))
                if !self
                    .wm
                    .windows
                    .iter()
                    .any(|(id, w)| Some(id) != except && w.name.as_ref() == Some(&key)) =>
            {
                (Some(key), restore)
            }
            _ => (None, false),
        }
    }

    pub fn process_removed(&mut self, tasks: &mut TaskContainer, process: process::ProcessHandle) {
        let mut to_remove = vec![];

        for (hnd, win) in &self.wm.windows {
            if win.process != process {
                continue;
            }

            if let Some(oid) = self.window_to_overlay.get(&hnd).copied() {
                tasks.enqueue(TaskType::Overlay(OverlayTask::Drop(OverlaySelector::Id(
                    oid,
                ))));

                self.overlay_to_window.remove(oid);
                self.window_to_overlay.remove(&hnd);
            }

            to_remove.push(hnd);
        }

        for hnd in &to_remove {
            self.wm.windows.remove(*hnd);
        }

        self.process_overlays.remove(&process);
    }

    pub fn get_overlay_id(&self, window: window::WindowHandle) -> Option<OverlayID> {
        self.window_to_overlay.get(&window).copied()
    }

    #[allow(clippy::match_same_arms)]
    pub fn hit_target_to_focus(
        &self,
        target: WvrHitTarget,
        hover_window: window::WindowHandle,
        _default_pos: Vec2,
    ) -> PointerFocusTarget {
        match target {
            WvrHitTarget::Panel(_) => PointerFocusTarget::None,
            WvrHitTarget::Toplevel { .. } => {
                self.wm
                    .windows
                    .get(hover_window)
                    .map_or(PointerFocusTarget::Toplevel, |w| {
                        let surface = w.toplevel.wl_surface().clone();
                        PointerFocusTarget::Surface {
                            surface,
                            origin: glam::Vec2::ZERO,
                        }
                    })
            }
            WvrHitTarget::Surface {
                surface, origin, ..
            } => PointerFocusTarget::Surface { surface, origin },
            WvrHitTarget::Popup {
                surface, origin, ..
            } => PointerFocusTarget::Surface { surface, origin },
        }
    }

    pub fn pointer_is_grabbed(&self) -> bool {
        self.manager.seat_pointer.is_grabbed()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process_input_capture(
        &mut self,
        input_state: &mut InputState,
        tasks: &mut TaskContainer,
        hid_wrapper: &mut HidWrapper,
        audio: &mut Box<dyn audio::AudioProvider>,
        globals: &WguiGlobals,
        config: &GeneralConfig,
        dbus: &DbusConnector,
    ) {
        let input_capture = match (self.input_capture.as_mut(), config.wvr_input_capture) {
            (Some(cap), InputCaptureMethod::Evdev) => cap,
            (Some(_), InputCaptureMethod::None) => {
                self.input_capture.take();
                return;
            }
            (None, InputCaptureMethod::Evdev) if !self.input_capture_init_attempted => {
                let capture_input = self.capture_input;
                self.input_capture = InputCapture::new(dbus.address().cloned(), capture_input)
                    .log_err("Could not initialize evdev input capture")
                    .ok();
                self.input_capture_init_attempted = true;
                if let Some(cap) = self.input_capture.as_mut() {
                    cap
                } else {
                    let text = &globals
                        .i18n()
                        .translate("NOTIFICATION.CANNOT_CAPTURE_KBD_MOUSE");
                    let _ = dbus.notify_send("WayVR", text, 1, 5000, 0, true);
                    return;
                }
            }
            (None, InputCaptureMethod::Evdev) => {
                return;
            }
            (None, InputCaptureMethod::None) => {
                self.input_capture_init_attempted = false;
                return;
            }
        };

        let mut mouse_delta = DVec2::ZERO;
        let mut mouse_delta_raw = DVec2::ZERO;

        for ev in input_capture.drain_events() {
            match ev {
                input_capture::CapturedEvent::Key { code, pressed } => {
                    let vk = (code as u32) + 8;
                    if input_state.picking_focus.is_aiming() {
                        if (hid::VirtualKey::Q as u32) == vk {
                            input_state.handsfree_state.grab = pressed;
                            input_state.handsfree_state.grab_float = pressed;
                        } else if (hid::VirtualKey::A as u32) == vk {
                            input_state.handsfree_state.grab = pressed;
                        } else if (hid::VirtualKey::W as u32) == vk {
                            input_state.handsfree_state.click = pressed;
                        } else if (hid::VirtualKey::E as u32) == vk && pressed {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleEditMode));
                        } else if (hid::VirtualKey::D as u32) == vk && pressed {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleDashboard));
                        } else if (hid::VirtualKey::T as u32) == vk && pressed {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                                OverlaySelector::Name(KEYBOARD_NAME.into()),
                                ToggleMode::Toggle,
                            )));
                        } else if (hid::VirtualKey::R as u32) == vk && pressed {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ShowHide));
                        } else if ((hid::VirtualKey::N1 as u32) == vk
                            || (hid::VirtualKey::KP_1 as u32) == vk)
                            && pressed
                        {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleSet(0)));
                        } else if ((hid::VirtualKey::N2 as u32) == vk
                            || (hid::VirtualKey::KP_2 as u32) == vk)
                            && pressed
                        {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleSet(1)));
                        } else if ((hid::VirtualKey::N3 as u32) == vk
                            || (hid::VirtualKey::KP_3 as u32) == vk)
                            && pressed
                        {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleSet(2)));
                        } else if ((hid::VirtualKey::N4 as u32) == vk
                            || (hid::VirtualKey::KP_4 as u32) == vk)
                            && pressed
                        {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleSet(3)));
                        } else if ((hid::VirtualKey::N5 as u32) == vk
                            || (hid::VirtualKey::KP_5 as u32) == vk)
                            && pressed
                        {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleSet(4)));
                        } else if ((hid::VirtualKey::N6 as u32) == vk
                            || (hid::VirtualKey::KP_6 as u32) == vk)
                            && pressed
                        {
                            tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleSet(5)));
                        }
                    } else if self.has_input_focus {
                        self.manager.send_key(vk, pressed);
                    } else if let Some(vk) = hid::VirtualKey::from_repr(vk as u16) {
                        hid_wrapper.inner.send_key(vk, pressed);
                    }
                }
                input_capture::CapturedEvent::PointerButton { button, pressed } => {
                    let Some(mouse_index) = Self::button_to_mouse_index(button) else {
                        continue;
                    };
                    if input_state.picking_focus.is_aiming() {
                        match mouse_index {
                            MouseIndex::Left => input_state.handsfree_state.click = pressed,
                            MouseIndex::Right => {
                                input_state.handsfree_state.click = pressed;
                                input_state.handsfree_state.click_modifier_right = pressed;
                            }
                            MouseIndex::Center if pressed => {
                                tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleEditMode));
                            }
                            _ => {}
                        }
                    } else if self.has_input_focus {
                        self.manager.send_pointer_button(mouse_index, pressed);
                    } else {
                        hid_wrapper.inner.send_button(button as u16, pressed);
                    }
                }
                input_capture::CapturedEvent::PointerMotion {
                    dx,
                    dy,
                    dx_raw,
                    dy_raw,
                } => {
                    mouse_delta += DVec2 { x: dx, y: dy };
                    mouse_delta_raw += DVec2 {
                        x: dx_raw,
                        y: dy_raw,
                    };
                }
                input_capture::CapturedEvent::PointerAxis {
                    horizontal_v120,
                    vertical_v120,
                } => {
                    let mut delta = WheelDelta {
                        x: horizontal_v120 as f32,
                        y: vertical_v120 as f32,
                    };
                    if input_state.picking_focus.is_aiming() {
                        input_state.handsfree_state.scroll_y = (vertical_v120 as f32) * -0.12;
                    } else if self.has_input_focus {
                        self.manager.send_pointer_axis_wheel_raw(delta);
                    } else {
                        delta.y *= -1.0;
                        hid_wrapper.inner.wheel(delta);
                    }
                }
                input_capture::CapturedEvent::Grabbed => {
                    audio.play_sample("input_grab");
                    if !self.grab_toast_sent {
                        self.grab_toast_sent = true;
                        let text = &globals.i18n().translate("NOTIFICATION.WE_ARE_GRABBING");
                        let _ = dbus.notify_send("WayVR", text, 1, 5000, 0, true);
                    }
                }
                input_capture::CapturedEvent::Ungrabbed => {
                    hid_wrapper.inner.send_key(hid::VirtualKey::LSuper, false);
                    hid_wrapper.inner.send_key(hid::VirtualKey::RSuper, false);
                    self.manager.release_all_keys();
                    audio.play_sample("input_ungrab");
                }
                input_capture::CapturedEvent::KeyCombo { combo, pressed } => match combo {
                    input_capture::KeyCombo::CloseApp if pressed => {
                        if let Some(hover) = self.wm.mouse.as_mut() {
                            let window_handle = hover.hover_window;
                            self.close_window(window_handle);
                        }
                    }
                    input_capture::KeyCombo::SwitchApp => {
                        if pressed {
                            let pressed_keys = self.manager.seat_keyboard.pressed_keys();
                            for vk in [hid::VirtualKey::LSuper, hid::VirtualKey::RSuper] {
                                hid_wrapper.inner.send_key(vk, false);
                                if pressed_keys.contains(&Keycode::new(vk as u32)) {
                                    self.manager.send_key(vk as u32, false);
                                }
                            }
                            input_state.picking_focus = super::input::FocusPickState::Aiming;
                            tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                                OverlaySelector::Name(ALTTAB_HELP_NAME.clone()),
                                Box::new(move |app, o| {
                                    o.activate(app, true);
                                }),
                            )));
                        } else {
                            input_state.picking_focus = super::input::FocusPickState::Picking;

                            tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                                OverlaySelector::Name(ALTTAB_HELP_NAME.clone()),
                                Box::new(move |_app, o| {
                                    o.deactivate();
                                }),
                            )));
                            tasks.enqueue_at(
                                TaskType::Global(Box::new(|app| {
                                    app.input_state.stop_picking();

                                    let _ = std::mem::take(&mut app.input_state.handsfree_state);
                                })),
                                Instant::now() + Duration::from_millis(50),
                            );
                        }
                    }
                    _ => {}
                },
            }
        }

        if mouse_delta.length_squared() > 1e-6 {
            if self.has_input_focus {
                'mouse_update: {
                    let Some(hover) = self.wm.mouse.or(self.last_hover) else {
                        break 'mouse_update;
                    };

                    let Some(window) = self.wm.windows.get(hover.hover_window) else {
                        self.last_hover = None;
                        break 'mouse_update;
                    };
                    let toplevel = window.toplevel.wl_surface().clone();
                    let inner_extent = with_states(&toplevel, |states| {
                        SurfaceBufWithImage::get_from_surface(states)
                            .map_or([1, 1], |s| s.image.extent_2d())
                    });

                    let hit_ctx = build_hit_context(
                        &toplevel,
                        &self.manager.state.popup_manager,
                        inner_extent,
                        self.manager.state.has_server_side_decorations(&toplevel),
                    );

                    let new_x = (hover.pos.x + mouse_delta.x).clamp(0., inner_extent[0] as f64);
                    let new_y = (hover.pos.y + mouse_delta.y).clamp(0., inner_extent[1] as f64);
                    let new_pos = DVec2::new(new_x, new_y);
                    let new_pos_f32 = Vec2::new(new_x as f32, new_y as f32);

                    let target = hit_ctx.hit_target_at(new_pos_f32);
                    let focus_target = self.hit_target_to_focus(
                        target.unwrap_or(WvrHitTarget::Toplevel { pos: new_pos_f32 }),
                        hover.hover_window,
                        new_pos_f32,
                    );
                    self.send_mouse_move_relative(
                        focus_target,
                        new_pos,
                        mouse_delta,
                        mouse_delta_raw,
                        hover.hover_window,
                    );
                }
            } else {
                // no has_input_focus → send back to desktop
                hid_wrapper.inner.mouse_move_rel(mouse_delta);
            }
        }
    }

    const fn button_to_mouse_index(button: u32) -> Option<MouseIndex> {
        match button {
            272 => Some(MouseIndex::Left),
            273 => Some(MouseIndex::Right),
            274 => Some(MouseIndex::Center),
            _ => None,
        }
    }

    /// Use HidWrapper::set_input_focus instead!!!
    pub fn set_input_focus(&mut self, has_focus: bool) {
        if self.has_input_focus && !has_focus {
            let pos = self
                .wm
                .mouse
                .as_ref()
                .map_or(DVec2::ZERO, |mouse| mouse.pos);
            self.manager
                .send_mouse_move(None, pos, DVec2::ZERO, DVec2::ZERO);
            self.manager.state.cursor_image = CursorImageStatus::default_named();
        }
        self.has_input_focus = has_focus;
        if !has_focus {
            self.wm.mouse = None;
            self.last_hover = None;
        }
    }

    pub fn leave_overlay(&mut self, window: window::WindowHandle, pointer: usize) {
        if self.manager.state.vr_pointer != pointer || self.dnd_active_for_pointer(pointer) {
            return;
        }
        let Some(mouse) = self
            .wm
            .mouse
            .as_ref()
            .filter(|mouse| mouse.hover_window == window)
        else {
            return;
        };
        let pos = mouse.pos;
        self.manager
            .send_mouse_move(None, pos, DVec2::ZERO, DVec2::ZERO);
        self.wm.mouse = None;
    }

    pub const fn get_focused_window(&self) -> Option<window::WindowHandle> {
        if !self.has_input_focus {
            return None;
        }
        self.wm.keyboard_focus
    }

    fn get_mouse_focus(
        &mut self,
        target: PointerFocusTarget,
        hover_window: window::WindowHandle,
        pressed: bool,
    ) -> (Option<(WlSurface, Vec2)>, Option<WlSurface>) {
        match target {
            PointerFocusTarget::Surface { surface, origin } => (Some((surface, origin)), None),
            PointerFocusTarget::Toplevel => {
                let surface = self
                    .wm
                    .windows
                    .get(hover_window)
                    .map(|x| x.toplevel.wl_surface().clone());

                (
                    surface.clone().map(|surface| (surface, Vec2::ZERO)),
                    pressed.then_some(surface).flatten(),
                )
            }
            PointerFocusTarget::None => {
                let surface = self
                    .wm
                    .windows
                    .get(hover_window)
                    .map(|x| x.toplevel.wl_surface().clone());
                (None, pressed.then_some(surface).flatten())
            }
        }
    }

    fn get_mouse_relative(&self, global_pos: DVec2, hover_window: window::WindowHandle) -> DVec2 {
        let Some(ref mouse) = self.wm.mouse else {
            return DVec2::ZERO;
        };
        if hover_window != mouse.hover_window {
            // don't twitch if we just switched windows
            return DVec2::ZERO;
        }
        global_pos - mouse.pos
    }

    const fn set_mouse_state(&mut self, hover_window: window::WindowHandle, pos: DVec2) {
        let mouse = window::MouseState { hover_window, pos };
        self.wm.mouse = Some(mouse);
        self.last_hover = Some(mouse);
    }

    fn send_mouse_move_relative(
        &mut self,
        target: PointerFocusTarget,
        global_pos: DVec2,
        delta: DVec2,
        delta_unaccel: DVec2,
        hover_window: window::WindowHandle,
    ) {
        let (focus, _) = self.get_mouse_focus(target, hover_window, false);

        self.manager
            .send_mouse_move(focus, global_pos, delta, delta_unaccel);
        self.mouse_freeze = Instant::now() + Duration::from_millis(1);
        self.set_mouse_state(hover_window, global_pos);
    }

    pub fn send_mouse_move(
        &mut self,
        target: PointerFocusTarget,
        global_pos: Vec2,
        hover_window: window::WindowHandle,
        picking_focus: bool,
    ) {
        if self.mouse_freeze > Instant::now() {
            return;
        }

        let global_pos = DVec2::from(global_pos);

        let (focus, focus_keyboard) = self.get_mouse_focus(target, hover_window, picking_focus);
        if focus_keyboard.is_some() {
            self.manager.seat_keyboard.set_focus(
                &mut self.manager.state,
                focus_keyboard,
                self.manager.serial_counter.next_serial(),
            );

            self.wm.keyboard_focus = Some(hover_window);
        }

        let linear_delta = self.get_mouse_relative(global_pos, hover_window);
        self.manager
            .send_mouse_move(focus, global_pos, linear_delta, linear_delta);
        self.mouse_freeze = Instant::now() + Duration::from_millis(1);
        self.set_mouse_state(hover_window, global_pos);
    }

    pub fn send_mouse_button(
        &mut self,
        mut target: PointerFocusTarget,
        mut global_pos: Vec2,
        mut hover_window: window::WindowHandle,
        index: MouseIndex,
        pressed: bool,
        click_freeze: i32,
    ) {
        let now = Instant::now();
        let frozen = self.mouse_freeze > now
            && self
                .wm
                .mouse
                .is_some_and(|mouse| mouse.hover_window == hover_window);

        if pressed {
            if let Some(mouse) = frozen.then_some(self.wm.mouse).flatten() {
                global_pos = mouse.pos.as_vec2();
            }
            let freeze_until = now + Duration::from_millis(click_freeze.max(0) as u64);
            self.mouse_freeze = freeze_until;
            self.pending_release = Some(PendingRelease {
                index,
                pos: global_pos,
                target: target.clone(),
                hover_window,
                freeze_until,
            });
        } else if let Some(pending) = self.pending_release.take()
            && pending.index == index
            && pending.freeze_until > now
        {
            target = pending.target;
            global_pos = pending.pos;
            hover_window = pending.hover_window;
        }

        let (focus, focus_keyboard) = self.get_mouse_focus(target, hover_window, pressed);

        if focus_keyboard.is_some() {
            self.manager.seat_keyboard.set_focus(
                &mut self.manager.state,
                focus_keyboard,
                self.manager.serial_counter.next_serial(),
            );

            self.wm.keyboard_focus = Some(hover_window);
        }

        let global_pos = DVec2::from(global_pos);
        let linear_delta = self.get_mouse_relative(global_pos, hover_window);

        self.manager
            .send_mouse_move(focus, global_pos, linear_delta, linear_delta);
        self.set_mouse_state(hover_window, global_pos);
        self.manager.send_pointer_button(index, pressed);
    }

    pub fn send_pending_release(&mut self, index: MouseIndex, click_freeze: i32) -> bool {
        let Some(pending) = self
            .pending_release
            .as_ref()
            .filter(|pending| pending.index == index && pending.freeze_until > Instant::now())
            .cloned()
        else {
            return false;
        };

        self.send_mouse_button(
            pending.target,
            pending.pos,
            pending.hover_window,
            index,
            false,
            click_freeze,
        );
        true
    }

    pub const fn set_vr_pointer(&mut self, pointer: usize) {
        self.manager.state.vr_pointer = pointer;
    }

    pub fn set_vr_pointer_button(&mut self, pointer: usize, pressed: bool) {
        self.manager.state.vr_pointer = pointer;
        if pressed {
            self.manager.state.pointer_button_owner = Some(pointer);
        } else if self.manager.state.dnd_pointer.is_none()
            && self.manager.state.pointer_button_owner == Some(pointer)
        {
            self.manager.state.pointer_button_owner = None;
        }
    }

    pub const fn dnd_active(&self) -> bool {
        self.manager.state.dnd_pointer.is_some()
    }

    pub fn dnd_active_for_pointer(&self, pointer: usize) -> bool {
        self.manager.state.dnd_pointer == Some(pointer)
    }

    pub fn clear_dnd_focus(&mut self, pointer: usize) {
        if !self.dnd_active_for_pointer(pointer) {
            return;
        }

        let pos = self
            .wm
            .mouse
            .as_ref()
            .map_or(DVec2::ZERO, |mouse| mouse.pos);
        self.manager
            .send_mouse_move(None, pos, DVec2::ZERO, DVec2::ZERO);
    }

    pub fn send_dnd_release(&mut self, index: MouseIndex) {
        self.pending_release = None;
        self.manager.send_pointer_button(index, false);
    }

    pub fn send_mouse_scroll(
        &mut self,
        target: PointerFocusTarget,
        hover_window: window::WindowHandle,
        global_pos: Vec2,
        delta: WheelDelta,
    ) {
        let global_pos = DVec2::from(global_pos);
        let (focus, _) = self.get_mouse_focus(target, hover_window, false);
        if self.manager.seat_pointer.current_focus()
            != focus.as_ref().map(|(surface, _)| surface.clone())
        {
            self.manager
                .send_mouse_move(focus, global_pos, DVec2::ZERO, DVec2::ZERO);
        }
        self.set_mouse_state(hover_window, global_pos);

        self.manager.send_pointer_axis_wheel_accumulated(delta);
    }

    pub fn send_key(&mut self, virtual_key: u32, down: bool) {
        self.manager.send_key(virtual_key, down);
    }

    pub fn set_keymap(&mut self, keymap: &xkb::Keymap) -> anyhow::Result<()> {
        self.manager.set_keymap(keymap)
    }

    pub fn set_modifiers(&mut self, modifiers: u8) {
        let changed = self.cur_modifiers ^ modifiers;
        for i in 0..8 {
            let m = 1 << i;
            if changed & m != 0
                && let Some(vk) = MODS_TO_KEYS.get(m).into_iter().flatten().next()
            {
                self.send_key(*vk as u32, modifiers & m != 0);
            }
        }
        self.cur_modifiers = modifiers;
    }

    pub fn set_clipboard(&mut self, content: &str) {
        self.manager.state.set_clipboard_text(content);
    }

    pub fn launch_process(
        &mut self,
        params: WvrProcessLaunchParams,
    ) -> anyhow::Result<process::ProcessHandle> {
        let mut argv_iter = params.argv.iter().map(String::as_str);
        let exec_path = argv_iter
            .next()
            .context("No executable for process_launch")?;
        let exec_args = argv_iter.collect::<Box<_>>();
        let env_vec = ipc_server::gen_env_vec(&params.env);

        self.spawn_process(
            &params.name,
            exec_path,
            &exec_args,
            &env_vec,
            params.resolution,
            params.pos_mode,
            None,
            params.icon.as_deref(),
            params.userdata,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_process(
        &mut self,
        app_name: &str,
        exec_path: &str,
        args: &[&str],
        env: &[(&str, &str)],
        resolution: [u32; 2],
        pos_mode: PositionMode,
        working_dir: Option<&str>,
        icon: Option<&str>,
        userdata: HashMap<String, String>,
    ) -> anyhow::Result<process::ProcessHandle> {
        let auth_key = generate_auth_key();

        let is_flatpak =
            exec_path.ends_with("flatpak") && args.first().is_some_and(|a| *a == "run");

        let mut cmd = std::process::Command::new(exec_path);
        self.configure_env(&mut cmd, auth_key.as_str(), is_flatpak, args);

        if let Some(working_dir) = working_dir {
            cmd.current_dir(working_dir);
        }

        for e in env {
            cmd.env(e.0, e.1);
        }

        let child = cmd.spawn().context("Failed to spawn child process")?;

        let handle = self
            .processes
            .insert(process::Process::Managed(process::WayVRProcess {
                auth_key,
                child,
                exec_path: String::from(exec_path),
                app_name: String::from(app_name),
                userdata,
                args: args.iter().map(|x| String::from(*x)).collect(),
                working_dir: working_dir.map(String::from),
                env: env
                    .iter()
                    .map(|(a, b)| (String::from(*a), String::from(*b)))
                    .collect(),
                icon: icon.map(Arc::from),
                resolution,
                pos_mode,
            }));

        Ok(handle)
    }

    fn configure_env(
        &self,
        cmd: &mut std::process::Command,
        auth_key: &str,
        is_flatpak: bool,
        args: &[&str],
    ) {
        let wayland_display = self.manager.wayland_env.wayland_display_num_string();
        let x11_display = self.manager.wayland_env.display_num_string();

        // these go to env for flatpak as well
        cmd.env("WAYLAND_DISPLAY", wayland_display);
        cmd.env("DISPLAY", x11_display);
        if let Some(address) = &self.dbus_address {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", address.as_ref());
        }

        if is_flatpak {
            // need to inject --env after "run" because --env is a
            // "flatpak run" arg, not a global "flatpak" arg
            let mut iter = args.iter();

            if let Some(first) = iter.next() {
                // add "run"
                cmd.arg(first);
            } else {
                // idk so let's just bail
                return;
            }

            // add args for "flatpak run"
            cmd.arg(format!("--env=WAYVR_DISPLAY_AUTH={auth_key}"));
            cmd.arg("--env=GDK_BACKEND=wayland,x11");
            cmd.arg("--env=QT_QPA_PLATFORM=wayland;xcb");
            cmd.arg("--env=SDL_VIDEODRIVER=wayland");
            cmd.arg("--env=CLUTTER_BACKEND=wayland");
            cmd.arg("--env=MOZ_ENABLE_WAYLAND=1");
            cmd.arg("--env=ELECTRON_OZONE_PLATFORM_HINT=wayland");

            // flatpak app id / remaining args
            for arg in iter {
                cmd.arg(arg);
            }

            return;
        }

        cmd.env("WAYVR_DISPLAY_AUTH", auth_key);
        cmd.env("GDK_BACKEND", "wayland,x11");
        cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
        cmd.env("SDL_VIDEODRIVER", "wayland");
        cmd.env("CLUTTER_BACKEND", "wayland");
        cmd.env("MOZ_ENABLE_WAYLAND", "1");
        cmd.env("ELECTRON_OZONE_PLATFORM_HINT", "wayland");

        cmd.args(args);
    }
}

fn generate_auth_key() -> String {
    let uuid = uuid::Uuid::new_v4();
    uuid.to_string()
}

struct SurfaceBufWithImageContainer {
    inner: RefCell<Option<SurfaceBufWithImage>>,
    retained_dmabuf_buffer: RefCell<Option<wl_buffer::WlBuffer>>,
}

#[derive(Clone)]
#[allow(dead_code)]
pub struct SurfaceBufWithImage {
    pub image: Arc<ImageView>,
    pub transform: Transform,
    pub scale: i32,
    pub dmabuf: bool,
    pub has_alpha: bool,
}

impl SurfaceBufWithImage {
    /// Logical size of wl_surface after buffer scaling and wp_viewport
    pub fn logical_size(&self, surface_data: &SurfaceData) -> Size<i32, Logical> {
        use smithay::wayland::viewporter::ViewportCachedState;

        let extent = self.image.extent_2d();
        let scale = self.scale.max(1) as u32;
        let buffer_size = Size::new(
            (extent[0] / scale).max(1) as i32,
            (extent[1] / scale).max(1) as i32,
        );

        let mut guard = surface_data.cached_state.get::<ViewportCachedState>();
        guard.current().size().unwrap_or(buffer_size)
    }

    /// Normalized source rectangle in backing image cropped by wp_viewport
    pub fn source_uv(&self, surface_data: &SurfaceData) -> [f32; 4] {
        use smithay::wayland::viewporter::ViewportCachedState;

        let extent = self.image.extent_2d();
        let scale = self.scale.max(1) as f64;
        let buffer_w = (extent[0] as f64 / scale).max(1.0);
        let buffer_h = (extent[1] as f64 / scale).max(1.0);

        let mut guard = surface_data.cached_state.get::<ViewportCachedState>();
        let viewport = *guard.current();
        drop(guard);
        let Some(src) = viewport.src else {
            return [0.0, 0.0, 1.0, 1.0];
        };

        let u0 = (src.loc.x / buffer_w).clamp(0.0, 1.0) as f32;
        let v0 = (src.loc.y / buffer_h).clamp(0.0, 1.0) as f32;
        let u1 = ((src.loc.x + src.size.w) / buffer_w).clamp(0.0, 1.0) as f32;
        let v1 = ((src.loc.y + src.size.h) / buffer_h).clamp(0.0, 1.0) as f32;
        [u0, v0, u1, v1]
    }

    fn apply_to_surface(
        self,
        surface_data: &SurfaceData,
        retained_buffer: Option<wl_buffer::WlBuffer>,
    ) -> Option<wl_buffer::WlBuffer> {
        if let Some(container) = surface_data.data_map.get::<SurfaceBufWithImageContainer>() {
            container.inner.replace(Some(self));
            container.retained_dmabuf_buffer.replace(retained_buffer)
        } else {
            surface_data
                .data_map
                .insert_if_missing(|| SurfaceBufWithImageContainer {
                    inner: RefCell::new(Some(self)),
                    retained_dmabuf_buffer: RefCell::new(retained_buffer),
                });
            None
        }
    }

    pub fn get_from_surface(surface_data: &SurfaceData) -> Option<Self> {
        surface_data
            .data_map
            .get::<SurfaceBufWithImageContainer>()
            .and_then(|x| x.inner.borrow().clone())
    }

    fn remove_from_surface(surface_data: &SurfaceData) -> Option<wl_buffer::WlBuffer> {
        surface_data
            .data_map
            .get::<SurfaceBufWithImageContainer>()
            .and_then(|container| {
                container.inner.replace(None);
                container.retained_dmabuf_buffer.replace(None)
            })
    }
}
