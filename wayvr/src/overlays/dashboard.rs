use anyhow::Context;
use dash_frontend::frontend::{self, FrontendTask, FrontendUpdateParams};
use glam::{Affine2, Affine3A, Quat, Vec2, vec2, vec3};
use std::{
    ops::Add,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use wayvr_ipc::{
    packet_client::WvrProcessLaunchParams,
    packet_server::{WvrProcess, WvrProcessHandle, WvrWindow, WvrWindowHandle},
};
use wgui::{
    event::{
        DeviceBitmask, Event as WguiEvent, MouseButtonEvent, MouseButtonIndex, MouseLeaveEvent,
        MouseMotionEvent, MouseWheelEvent,
    },
    gfx::cmd::WGfxClearMode,
    renderer::context::Context as WguiContext,
    widget::EventResult,
};
use wlx_common::{
    dash_interface::{self, ConfigChangeKind, DashBackendTask, DashInterface, DashPlayspaceTask},
    locale::WayVRLangProvider,
    overlays::{BackendAttrib, BackendAttribValue},
};
use wlx_common::{
    timestep::{self, Timestep},
    windowing::{OverlayWindowState, Positioning},
};

#[cfg(feature = "openxr")]
use libmonado::{ClientLogic, DeviceLogic};

use crate::{
    RESTART, RUNNING,
    backend::{
        input::{Haptics, HoverResult, PointerHit, PointerMode},
        task::{GlobalChange, OverlayTask, PlayspaceTask, TaskType, ToggleMode},
        wayvr::{
            process::{KillSignal, ProcessHandle},
            window::WindowHandle,
        },
    },
    config::{none_if_0, save_settings},
    state::AppState,
    subsystem::hid::WheelDelta,
    windowing::{
        OverlaySelector, Z_ORDER_DASHBOARD,
        backend::{
            FrameMeta, OverlayBackend, OverlayEventData, RenderResources, ShouldRender,
            ui_transform,
        },
        window::{OverlayCategory, OverlayWindowConfig, realign},
    },
};

pub const DASH_NAME: &str = "Dashboard";

const DASH_RES_U32A: [u32; 2] = [1920, 1080];
const DASH_RES_VEC2: Vec2 = vec2(DASH_RES_U32A[0] as _, DASH_RES_U32A[1] as _);

pub struct DashFrontend {
    inner: frontend::Frontend<AppState>,
    initialized: bool,
    interaction_transform: Option<Affine2>,
    timestep: Timestep,
    has_focus: [bool; 2],
    context: WguiContext,
    tutorial: bool,
}

const GUI_SCALE: f32 = 2.0;

impl DashFrontend {
    fn new(app: &mut AppState) -> anyhow::Result<Self> {
        let tutorial = !app.session.config.tutorial_graduated;

        let frontend = frontend::Frontend::new(frontend::InitParams {
            interface: Box::new(DashInterfaceLive::new()),
            lang_provider: &WayVRLangProvider::from_config(&app.session.config),
            show_welcome: tutorial,
            has_monado: app.feats.xr_backend.is_open_xr(),
            theme: app.wgui_theme.clone(),
            color_palette: &app.session.config.color_palette,
            executor: app.executor.clone(),
        })?;

        frontend
            .tasks
            .push(FrontendTask::PlaySound(frontend::SoundType::Startup));

        let context = WguiContext::new(&mut app.wgui_shared, 1.0)?;
        Ok(Self {
            inner: frontend,
            initialized: false,
            interaction_transform: None,
            timestep: Timestep::new(60.0),
            has_focus: [false, false],
            context,
            tutorial,
        })
    }

    fn update(&mut self, app: &mut AppState, timestep_alpha: f32) -> anyhow::Result<()> {
        let res = self.inner.update(FrontendUpdateParams {
            data: app,
            width: DASH_RES_VEC2.x / GUI_SCALE,
            height: DASH_RES_VEC2.y / GUI_SCALE,
            timestep_alpha,
        })?;
        self.inner.process_update(res, &mut app.audio)?;
        Ok(())
    }

    fn push_event(&mut self, event: &WguiEvent) -> EventResult {
        match self.inner.layout.push_event(event, &mut (), &mut ()) {
            Ok(r) => r,
            Err(e) => {
                log::error!("Failed to push event: {e:?}");
                EventResult::NoHit
            }
        }
    }
}

impl OverlayBackend for DashFrontend {
    fn init(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        self.context
            .update_viewport(&mut app.wgui_shared, DASH_RES_U32A, GUI_SCALE)?;
        self.interaction_transform = Some(ui_transform(DASH_RES_U32A));

        if self.inner.layout.content_size.x * self.inner.layout.content_size.y != 0.0 {
            self.update(app, 0.0)?;
            self.initialized = true;
        }
        Ok(())
    }

    fn pause(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        if app.session.config_dirty {
            save_settings(&app.session.config)?;
            app.session.config_dirty = false;
        }

        Ok(())
    }

    fn resume(&mut self, _app: &mut AppState) -> anyhow::Result<()> {
        self.inner.layout.mark_redraw();
        self.timestep.reset();
        Ok(())
    }

    fn should_render(&mut self, app: &mut AppState) -> anyhow::Result<ShouldRender> {
        while self.timestep.on_tick() {
            self.inner.layout.tick()?;
        }

        if let Err(e) = self.update(app, self.timestep.alpha) {
            log::error!("uncaught exception: {e:?}");
        }

        Ok(if self.inner.layout.check_toggle_needs_redraw() {
            ShouldRender::Should
        } else {
            ShouldRender::Can
        })
    }

    fn render(&mut self, app: &mut AppState, rdr: &mut RenderResources) -> anyhow::Result<()> {
        let globals = self.inner.layout.state.globals.clone(); // sorry
        let mut globals = globals.get();

        let primitives = wgui::drawing::draw(&mut wgui::drawing::DrawParams {
            globals: &mut globals,
            layout: &mut self.inner.layout,
            debug_draw: false,
            timestep_alpha: self.timestep.alpha,
        })?;
        self.context.draw(
            &globals.font_system,
            &mut app.wgui_shared,
            rdr.cmd_buf_single(),
            &primitives,
        )?;
        Ok(())
    }

    fn frame_meta(&mut self) -> Option<FrameMeta> {
        Some(FrameMeta {
            clear: WGfxClearMode::Clear([0., 0., 0., 0.]),
            extent: [DASH_RES_U32A[0], DASH_RES_U32A[1]],
            ..Default::default()
        })
    }

    fn notify(&mut self, app: &mut AppState, data: OverlayEventData) -> anyhow::Result<()> {
        if !self.tutorial {
            return Ok(());
        }

        // if we're grabbed, stop following the hmd
        if let OverlayEventData::OverlayGrabbed { name, .. } = data
            && &*name == DASH_NAME
        {
            self.tutorial = false;
            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                OverlaySelector::Name(name),
                Box::new(|_app, owc| {
                    if let Some(active_state) = owc.active_state.as_mut() {
                        active_state.positioning = Positioning::Floating;
                    }
                }),
            )));
        }

        Ok(())
    }

    fn on_scroll(&mut self, _app: &mut AppState, hit: &PointerHit, delta: WheelDelta) {
        let e = WguiEvent::MouseWheel(MouseWheelEvent {
            delta: vec2(delta.x, delta.y) / 8.0,
            pos: hit.uv * self.inner.layout.content_size,
            device: DeviceBitmask::from_index(hit.pointer),
        });
        self.push_event(&e);
    }

    fn on_hover(&mut self, _app: &mut AppState, hit: &PointerHit) -> HoverResult {
        let e = &WguiEvent::MouseMotion(MouseMotionEvent {
            pos: hit.uv * self.inner.layout.content_size,
            device: DeviceBitmask::from_index(hit.pointer),
        });

        self.has_focus[hit.pointer] = true;

        let result = self.push_event(e);

        HoverResult {
            consume: result != EventResult::NoHit,
            haptics: self
                .inner
                .layout
                .check_toggle_haptics_triggered()
                .then_some(Haptics {
                    intensity: 0.1,
                    duration: 0.01,
                    frequency: 5.0,
                }),
        }
    }

    fn on_left(&mut self, _app: &mut AppState, pointer: usize) {
        let e = WguiEvent::MouseLeave(MouseLeaveEvent {
            device: DeviceBitmask::from_index(pointer),
        });
        self.has_focus[pointer] = false;
        self.push_event(&e);
    }

    fn on_pointer(&mut self, _app: &mut AppState, hit: &PointerHit, pressed: bool) {
        let index = match hit.mode {
            PointerMode::Left => MouseButtonIndex::Left,
            PointerMode::Right => MouseButtonIndex::Right,
            PointerMode::Middle => MouseButtonIndex::Middle,
            _ => return,
        };

        let e = if pressed {
            WguiEvent::MouseDown(MouseButtonEvent {
                pos: hit.uv * self.inner.layout.content_size,
                index,
                device: DeviceBitmask::from_index(hit.pointer),
            })
        } else {
            WguiEvent::MouseUp(MouseButtonEvent {
                pos: hit.uv * self.inner.layout.content_size,
                index,
                device: DeviceBitmask::from_index(hit.pointer),
            })
        };
        self.push_event(&e);

        // released while off-panel → send mouse leave as well
        if !pressed && !self.has_focus[hit.pointer] {
            let e = WguiEvent::MouseMotion(MouseMotionEvent {
                pos: vec2(-1., -1.),
                device: DeviceBitmask::from_index(hit.pointer),
            });
            self.push_event(&e);
            let e = WguiEvent::MouseLeave(MouseLeaveEvent {
                device: DeviceBitmask::from_index(hit.pointer),
            });
            self.push_event(&e);
        }
    }

    fn get_interaction_transform(&mut self) -> Option<Affine2> {
        self.interaction_transform
    }
    fn get_attrib(&self, _attrib: BackendAttrib) -> Option<BackendAttribValue> {
        None
    }
    fn set_attrib(&mut self, _app: &mut AppState, _value: BackendAttribValue) -> bool {
        false
    }
}

fn tutorial_spawn_effect(app: &mut AppState) {
    let dash_name: Arc<str> = DASH_NAME.into();

    app.tasks.enqueue_at(
        TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(dash_name.clone()),
            Box::new(|app, owc| {
                let hmd = &app.input_state.hmd;
                let pos = hmd.translation + hmd.z_axis * -2.0;
                let mut transform = Affine3A::from_rotation_translation(Quat::IDENTITY, pos.into());
                realign(&mut transform, hmd, 1.0, app.session.config.snap_angle_deg);

                owc.active_state = Some(OverlayWindowState {
                    saved_transform: Some(Affine3A::from_translation(vec3(0., -0.1, -0.95))),
                    transform,
                    grabbable: true,
                    interactable: true,
                    positioning: Positioning::FollowHead { lerp: 0.01 },
                    curvature: none_if_0(app.session.config.default_curvature),
                    alpha: 0.1,
                    ..Default::default()
                });
            }),
        )),
        Instant::now().add(Duration::from_millis(500)),
    );

    // hacky fade in over time
    for i in 0..46 {
        app.tasks.enqueue_at(
            TaskType::Overlay(OverlayTask::Modify(
                OverlaySelector::Name(dash_name.clone()),
                Box::new(|_app, owc| {
                    if let Some(active_state) = owc.active_state.as_mut() {
                        active_state.alpha = (active_state.alpha + 0.025).min(1.0);
                    }
                }),
            )),
            Instant::now().add(Duration::from_millis(500 + 40 * i)),
        );
    }
}

pub fn create_dash_frontend(app: &mut AppState) -> anyhow::Result<OverlayWindowConfig> {
    if !app.session.config.tutorial_graduated {
        tutorial_spawn_effect(app);
    }

    Ok(OverlayWindowConfig {
        name: DASH_NAME.into(),
        default_state: OverlayWindowState {
            transform: Affine3A::from_translation(vec3(0., 0., -0.1)),
            grabbable: true,
            interactable: true,
            positioning: Positioning::Floating,
            curvature: none_if_0(app.session.config.default_curvature),
            ..OverlayWindowState::default()
        },
        z_order: Z_ORDER_DASHBOARD,
        category: OverlayCategory::Dashboard,
        global: true,
        ..OverlayWindowConfig::from_backend(Box::new(DashFrontend::new(app)?))
    })
}
pub struct DashInterfaceLive {}

impl DashInterfaceLive {
    pub const fn new() -> Self {
        Self {}
    }
}

impl DashInterface<AppState> for DashInterfaceLive {
    fn enumerate_vulkan_devices(&mut self, data: &mut AppState) -> anyhow::Result<Vec<String>> {
        data.gfx.enumerate_devices()
    }

    fn get_version_string(&self, _: &mut AppState) -> String {
        crate::get_version_string()
    }

    fn window_list(&mut self, app: &mut AppState) -> anyhow::Result<Vec<WvrWindow>> {
        let wvr_server = app.wvr_server.as_mut().unwrap();
        Ok(wvr_server
            .wm
            .windows
            .iter()
            .map(|(handle, win)| WvrWindow {
                handle: WindowHandle::as_packet(handle),
                process_handle: ProcessHandle::as_packet(win.process),
                size_x: win.size_x,
                size_y: win.size_y,
                visible: win.visible,
            })
            .collect())
    }

    fn window_request_close(
        &mut self,
        app: &mut AppState,
        handle: WvrWindowHandle,
    ) -> anyhow::Result<()> {
        let wvr_server = app.wvr_server.as_mut().unwrap();
        wvr_server
            .wm
            .remove_window(WindowHandle::from_packet(handle));
        Ok(())
    }

    fn process_get(&mut self, app: &mut AppState, handle: WvrProcessHandle) -> Option<WvrProcess> {
        let wvr_server = app.wvr_server.as_mut().unwrap();
        let handle = ProcessHandle::from_packet(handle);
        wvr_server
            .processes
            .get(handle)
            .map(|x| x.to_packet(handle))
    }

    fn process_launch(
        &mut self,
        app: &mut AppState,
        auto_start: bool,
        params: WvrProcessLaunchParams,
    ) -> anyhow::Result<WvrProcessHandle> {
        if auto_start {
            app.session.config.autostart_apps.push(params.clone());
            save_settings(&app.session.config)?;
        }

        let wvr_server = app.wvr_server.as_mut().unwrap();
        wvr_server
            .launch_process(params)
            .map(ProcessHandle::as_packet)
    }

    fn process_list(&mut self, app: &mut AppState) -> anyhow::Result<Vec<WvrProcess>> {
        let wvr_server = app.wvr_server.as_mut().unwrap();
        Ok(wvr_server
            .processes
            .iter()
            .map(|(hnd, p)| p.to_packet(hnd))
            .collect())
    }

    fn process_terminate(
        &mut self,
        app: &mut AppState,
        handle: WvrProcessHandle,
    ) -> anyhow::Result<()> {
        let wvr_server = app.wvr_server.as_mut().unwrap();
        wvr_server.terminate_process(ProcessHandle::from_packet(handle), KillSignal::Term);
        Ok(())
    }

    fn window_set_visible(
        &mut self,
        app: &mut AppState,
        handle: WvrWindowHandle,
        visible: bool,
    ) -> anyhow::Result<()> {
        let wvr_server = app.wvr_server.as_mut().unwrap();
        let Some(oid) = wvr_server.get_overlay_id(WindowHandle::from_packet(handle)) else {
            return Ok(());
        };

        app.tasks
            .enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                OverlaySelector::Id(oid),
                if visible {
                    ToggleMode::EnsureOn
                } else {
                    ToggleMode::EnsureOff
                },
            )));
        Ok(())
    }

    fn playspace_task(
        &mut self,
        app: &mut AppState,
        mode: DashPlayspaceTask,
    ) -> anyhow::Result<()> {
        let task = match mode {
            DashPlayspaceTask::FixFloor => PlayspaceTask::FixFloor,
            DashPlayspaceTask::Recenter => PlayspaceTask::Recenter,
            DashPlayspaceTask::Reset => PlayspaceTask::Reset,
            DashPlayspaceTask::SaveCenter => PlayspaceTask::SaveCenter,
            DashPlayspaceTask::ResetCenter => PlayspaceTask::ResetCenter,
        };
        app.tasks.enqueue(TaskType::Playspace(task));
        Ok(())
    }

    #[allow(unreachable_patterns, unused_variables)]
    fn backend_task(&mut self, app: &mut AppState, mode: DashBackendTask) -> anyhow::Result<()> {
        #[cfg(feature = "openvr")]
        if app.feats.xr_backend.is_open_vr() {
            use crate::backend::task::OpenVrTask;
            let task = match mode {
                DashBackendTask::ShowBindingsUI => OpenVrTask::ShowBindingsUI,
                _ => return Ok(()),
            };
            app.tasks.enqueue(TaskType::OpenVR(task));
        }
        Ok(())
    }

    fn desktop_finder<'a>(
        &'a mut self,
        data: &'a mut AppState,
    ) -> &'a mut wlx_common::desktop_finder::DesktopFinder {
        &mut data.desktop_finder
    }

    fn general_config<'a>(
        &'a mut self,
        data: &'a mut AppState,
    ) -> &'a mut wlx_common::config::GeneralConfig {
        &mut data.session.config
    }

    fn config_changed(&mut self, data: &mut AppState, kind: ConfigChangeKind) {
        data.session.config_dirty = true;

        match kind {
            ConfigChangeKind::WguiColorPaletteChange => {
                data.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                        GlobalChange::ColorPalette,
                    )));
            }
            ConfigChangeKind::OverlayConfig => {
                data.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                        GlobalChange::Settings,
                    )));
            }
            ConfigChangeKind::KeyboardModel => {
                data.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                        GlobalChange::RecreateKeyboard,
                    )));
            }
            ConfigChangeKind::WatchContents => {
                data.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                        GlobalChange::RecreateWatch,
                    )));
            }
            ConfigChangeKind::KeyboardLayouts => {
                data.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                        GlobalChange::KeyboardLayoutsChanged,
                    )));
            }
            ConfigChangeKind::CustomPanel(name) => {
                data.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                        GlobalChange::CustomPanel(name),
                    )));
            }
            ConfigChangeKind::EnvironmentBlend => {
                #[cfg(feature = "openxr")]
                {
                    use crate::backend::task::OpenXrTask;
                    data.tasks
                        .enqueue(TaskType::OpenXR(OpenXrTask::EnvironmentChanged));
                }
            }
            ConfigChangeKind::WvrServerConfig => {
                if let Some(wvr_server) = data.wvr_server.as_mut() {
                    wvr_server.config_changed(&data.session.config);
                }
            }
            _ => {}
        }
    }

    fn close(&mut self, _data: &mut AppState) {
        RUNNING.store(false, Ordering::Relaxed);
    }

    fn restart(&mut self, _data: &mut AppState) {
        RUNNING.store(false, Ordering::Relaxed);
        RESTART.store(true, Ordering::Relaxed);
    }

    fn toggle_dashboard(&mut self, data: &mut AppState) {
        data.tasks
            .enqueue(TaskType::Overlay(OverlayTask::ToggleDashboard));
    }

    fn get_feats(&mut self, data: &mut AppState) -> dash_interface::InterfaceFeats {
        data.feats
    }

    fn audio_snapshot(
        &mut self,
        app: &mut AppState,
    ) -> Option<Arc<wlx_common::audio_devices::AudioSnapshot>> {
        #[cfg(feature = "pipewire")]
        return app.audio_service.as_ref()?.snapshot();
        #[cfg(not(feature = "pipewire"))]
        None
    }

    fn audio_task(
        &mut self,
        app: &mut AppState,
        task: wlx_common::audio_devices::AudioTask,
    ) -> anyhow::Result<()> {
        #[cfg(feature = "pipewire")]
        {
            let audio = app
                .audio_service
                .as_mut()
                .context("audio service unavailable")?;

            audio.task(task);
        }
        Ok(())
    }

    fn hmd_stats(&mut self, data: &mut AppState) -> dash_interface::HmdStats {
        dash_interface::HmdStats {
            rotations_rad: data.input_state.head_yaw_total as f32,
            session_time_ms: timestep::get_micros() / 1000,
            ipd: data.input_state.ipd,
        }
    }

    #[cfg(feature = "openxr")]
    fn monado_client_list(
        &mut self,
        app: &mut AppState,
        filtered: bool,
    ) -> anyhow::Result<Vec<dash_interface::MonadoClient>> {
        let Some(monado) = &mut app.monado_state else {
            return Ok(Vec::new()); // no monado available
        };

        let clients = if filtered {
            monado_list_clients_filtered(&mut monado.ipc)?
        } else {
            monado.ipc.clients()?.into_iter().collect()
        };

        let mut res = Vec::<dash_interface::MonadoClient>::new();

        for mut client in clients {
            let client_id = client.id();
            let name = client.name()?;
            let state = client.state()?;

            res.push(dash_interface::MonadoClient {
                id: client_id as i64,
                name,
                is_primary: state.contains(libmonado::ClientState::ClientPrimaryApp),
                is_active: state.contains(libmonado::ClientState::ClientSessionActive),
                is_visible: state.contains(libmonado::ClientState::ClientSessionVisible),
                is_focused: state.contains(libmonado::ClientState::ClientSessionFocused),
                is_overlay: state.contains(libmonado::ClientState::ClientSessionOverlay),
                is_io_active: state.contains(libmonado::ClientState::ClientIoActive),
            });
        }

        Ok(res)
    }

    #[cfg(feature = "openxr")]
    fn monado_client_focus(&mut self, app: &mut AppState, client_id: i64) -> anyhow::Result<()> {
        let Some(monado) = &mut app.monado_state else {
            return Ok(()); // no monado available
        };

        monado_client_focus(&mut monado.ipc, client_id)
    }

    #[cfg(feature = "openxr")]
    fn monado_brightness_get(&mut self, app: &mut AppState) -> Option<f32> {
        let Some(monado) = &mut app.monado_state else {
            return None;
        };

        monado_get_brightness(&mut monado.ipc)
    }

    #[cfg(feature = "openxr")]
    fn monado_brightness_set(&mut self, app: &mut AppState, brightness: f32) -> Option<()> {
        let Some(monado) = &mut app.monado_state else {
            return None;
        };

        monado_set_brightness(&mut monado.ipc, brightness).ok()
    }

    #[cfg(feature = "openxr")]
    fn monado_metrics_set_enabled(&mut self, app: &mut AppState, enabled: bool) -> bool {
        #[cfg(feature = "feat-monado-metrics")]
        {
            let Some(monado) = &mut app.monado_state else {
                return false;
            };

            if let Err(e) = monado.set_metrics_enabled(enabled) {
                log::error!("failed to enable metrics: {e:?}");
                return false;
            }
            true
        }
        #[cfg(not(feature = "feat-monado-metrics"))]
        #[allow(path_statements)]
        {
            app;
            enabled;
            false
        }
    }

    #[cfg(feature = "openxr")]
    #[allow(clippy::match_same_arms)]
    fn monado_metrics_dump_session_frames(
        &mut self,
        app: &mut AppState,
    ) -> Vec<dash_interface::MonadoDumpSessionFrame> {
        #[cfg(feature = "feat-monado-metrics")]
        {
            let Some(monado) = &mut app.monado_state else {
                return Vec::new();
            };
            let Some(metrics) = &mut monado.metrics else {
                return Vec::new(); // metrics not enabled or not available
            };

            metrics
                .dump_records()
                .iter()
                .filter_map(|record| {
                    use crate::subsystem::monado_metrics::proto::record;
                    let record = record.record?;
                    match record {
                        record::Record::SessionFrame(sframe) => {
                            // map it to our struct
                            Some(dash_interface::MonadoDumpSessionFrame {
                                session_id: sframe.session_id,
                                frame_id: sframe.frame_id,
                                predicted_frame_time_ns: sframe.predicted_frame_time_ns,
                                predicted_wake_up_time_ns: sframe.predicted_wake_up_time_ns,
                                predicted_gpu_done_time_ns: sframe.predicted_gpu_done_time_ns,
                                predicted_display_time_ns: sframe.predicted_display_time_ns,
                                predicted_display_period_ns: sframe.predicted_display_period_ns,
                                display_time_ns: sframe.display_time_ns,
                                when_predicted_ns: sframe.when_predicted_ns,
                                when_wait_woke_ns: sframe.when_wait_woke_ns,
                                when_begin_ns: sframe.when_begin_ns,
                                when_delivered_ns: sframe.when_delivered_ns,
                                when_gpu_done_ns: sframe.when_gpu_done_ns,
                                discarded: sframe.discarded,
                            })
                        }
                        record::Record::Version(_) => None,
                        record::Record::Used(_) => None,
                        record::Record::SystemFrame(_) => None,
                        record::Record::SystemGpuInfo(_) => None,
                        record::Record::SystemPresentInfo(_) => None,
                    }
                })
                .collect()
        }
        #[cfg(not(feature = "feat-monado-metrics"))]
        #[allow(path_statements)]
        {
            app;
            Vec::new()
        }
    }

    #[cfg(not(feature = "openxr"))]
    fn monado_client_list(
        &mut self,
        _: &mut AppState,
        _filtered: bool,
    ) -> anyhow::Result<Vec<dash_interface::MonadoClient>> {
        anyhow::bail!("Not supported in this build.")
    }
    #[cfg(not(feature = "openxr"))]
    fn monado_client_focus(&mut self, _: &mut AppState, _: i64) -> anyhow::Result<()> {
        anyhow::bail!("Not supported in this build.")
    }
    #[cfg(not(feature = "openxr"))]
    fn monado_brightness_get(&mut self, _: &mut AppState) -> Option<f32> {
        None
    }
    #[cfg(not(feature = "openxr"))]
    fn monado_brightness_set(&mut self, _: &mut AppState, _: f32) -> Option<()> {
        None
    }

    #[cfg(not(feature = "openxr"))]
    fn monado_metrics_set_enabled(&mut self, _: &mut AppState, _enabled: bool) -> bool {
        // not supported in this build
        false
    }

    #[cfg(not(feature = "openxr"))]
    fn monado_metrics_dump_session_frames(
        &mut self,
        _: &mut AppState,
    ) -> Vec<dash_interface::MonadoDumpSessionFrame> {
        Vec::new() // not supported in this build
    }
}

#[cfg(feature = "openxr")]
fn monado_get_brightness(monado: &mut libmonado::Monado) -> Option<f32> {
    let device = monado.device_from_role(libmonado::DeviceRole::Head).ok()?;
    device.brightness().ok()
}

#[cfg(feature = "openxr")]
fn monado_set_brightness(monado: &mut libmonado::Monado, brightness: f32) -> anyhow::Result<()> {
    let device = monado.device_from_role(libmonado::DeviceRole::Head)?;
    device.set_brightness(brightness, false)?;
    Ok(())
}

#[cfg(feature = "openxr")]
fn monado_list_clients_filtered(
    monado: &mut libmonado::Monado,
) -> anyhow::Result<Vec<libmonado::Client<'_>>> {
    let mut clients: Vec<_> = monado.clients()?.into_iter().collect();

    let clients: Vec<_> = clients
        .iter_mut()
        .filter_map(|client| {
            use libmonado::ClientState;
            let Ok(state) = client.state() else {
                return None;
            };

            if !state.contains(ClientState::ClientSessionActive)
                || state.contains(ClientState::ClientSessionOverlay)
            {
                return None;
            }

            Some(client.clone())
        })
        .collect();

    Ok(clients)
}

#[cfg(feature = "openxr")]
fn monado_client_focus(monado: &mut libmonado::Monado, client_id: i64) -> anyhow::Result<()> {
    let clients = monado_list_clients_filtered(monado)?;

    for mut client in clients {
        if client.id() != client_id as u32 {
            continue;
        }

        log::info!("Monado focus set to {client_id}");
        client.set_primary()?;
        return Ok(());
    }

    Ok(())
}
