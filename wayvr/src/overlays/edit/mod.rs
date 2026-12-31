use std::{
    any::Any,
    cell::RefCell,
    mem::{self, ManuallyDrop},
    rc::Rc,
    str::FromStr,
    time::{Duration, Instant},
};

use anyhow::Context;
use glam::{Vec2, vec2};
use slotmap::Key;
use strum::{AsRefStr, EnumString};
use wgui::{
    animation::{Animation, AnimationDuration, AnimationEasing},
    components::{
        button::ComponentButton,
        checkbox::ComponentCheckbox,
        slider::{self, ComponentSlider},
        tabs::ComponentTabs,
    },
    event::{CallbackDataCommon, EventCallback, StyleSetRequest},
    i18n::Translation,
    layout::{Layout, LayoutTask, WidgetID},
    parser::Fetchable,
    taffy::Display,
    task::Tasks,
    widget::EventResult,
};
use wlx_common::{
    overlays::{BackendAttrib, BackendAttribValue, StereoMode},
    windowing::Positioning,
};

use crate::{
    attrib_value,
    backend::{
        self,
        input::HoverResult,
        task::{OverlayTask, TaskContainer, TaskType},
    },
    gui::panel::{
        GuiPanel, NewGuiPanelParams, OnCustomAttribFunc,
        button::{BUTTON_EVENT_SUFFIX, BUTTON_EVENTS},
    },
    overlays::edit::attrib::SettingKeys,
    state::AppState,
    subsystem::hid::WheelDelta,
    windowing::{
        OverlayID, OverlaySelector,
        backend::{DummyBackend, OverlayBackend, OverlayEventData, RenderResources, ShouldRender},
        window::{self, OverlayWindowConfig},
    },
};

pub mod attrib;

enum ResizeState {
    None,
    Start {
        overlay_id: OverlayID,
    },
    Active {
        overlay_id: OverlayID,
        pointer: usize,
        start_uv: Vec2,
        last_uv: Vec2,
        last_extent: [u32; 2],
    },
}

#[derive(Clone, Copy, Default, AsRefStr, EnumString, Eq, PartialEq)]
enum TabType {
    #[default]
    General,
    Appearance,
    Misc,
}

#[derive(Clone)]
enum LocalTask {
    SetTabType(TabType),
    SetWidgetVisible(WidgetID, bool),
    SetStereoFullFrameTranslation(StereoMode),
    Delete(OverlayID),
}

struct EditWidgets {
    current_tab: TabType,

    tabs_categories: Rc<ComponentTabs>,

    // top tabs
    id_tab_general: WidgetID,
    id_tab_appearance: WidgetID,
    id_tab_misc: WidgetID,

    // settings
    cb_additive: Rc<ComponentCheckbox>,
    cb_align_to_hmd: Rc<ComponentCheckbox>,
    cb_angle_fade: Rc<ComponentCheckbox>,
    cb_block_input: Rc<ComponentCheckbox>,
    cb_global: Rc<ComponentCheckbox>,
    cb_stereo_adjust_mouse: Rc<ComponentCheckbox>,
    cb_stereo_full_frame: Rc<ComponentCheckbox>,
    slider_alpha: Rc<ComponentSlider>,
    slider_curve: Rc<ComponentSlider>,
    slider_lerp: Rc<ComponentSlider>,
    tabs_grabbing: Rc<ComponentTabs>,
    tabs_interaction: Rc<ComponentTabs>,
    tabs_mouse_fixes: Rc<ComponentTabs>,
    tabs_positioning: Rc<ComponentTabs>,
    tabs_stereo: Rc<ComponentTabs>,

    // various
    id_interpolation_parent: WidgetID,
    id_settings_content_parent: WidgetID,
    id_sprite_no_grab: WidgetID,
    id_sprite_no_touch: WidgetID,
    btn_remove: Rc<ComponentButton>,
}

struct EditModeState {
    tasks: Rc<RefCell<TaskContainer>>,
    local_tasks: Tasks<LocalTask>,

    id: OverlayID,
    resize: ResizeState,

    // FIXME: late initialization
    widgets: Option<EditWidgets>,
}

impl EditModeState {
    fn switch_tab(&mut self, layout: &mut Layout, tab_type: TabType) {
        let Some(widgets) = &mut self.widgets else {
            return;
        };

        widgets.current_tab = tab_type;

        let set_visible = |id: WidgetID, target: TabType| {
            let task = LayoutTask::SetWidgetVisible(id, tab_type == target);
            layout.tasks.push(task);
        };

        set_visible(widgets.id_tab_general, TabType::General);
        set_visible(widgets.id_tab_appearance, TabType::Appearance);
        set_visible(widgets.id_tab_misc, TabType::Misc);
    }

    fn resize_end(&mut self, app: &mut AppState) {
        if let ResizeState::Active { overlay_id, .. } =
            std::mem::replace(&mut self.resize, ResizeState::None)
        {
            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                OverlaySelector::Id(overlay_id),
                Box::new(|_app, owc| {
                    owc.resizing = false;
                }),
            )));
        }
    }
}

type EditModeWrapPanel = GuiPanel<EditModeState>;

impl EditModeWrapPanel {
    fn update(&mut self, app: &mut AppState) {
        let layout = &mut self.layout;
        for task in self.state.local_tasks.drain() {
            match task {
                LocalTask::SetTabType(tab_type) => {
                    self.state.switch_tab(layout, tab_type);
                }
                LocalTask::SetWidgetVisible(widget_id, n) => {
                    layout
                        .tasks
                        .push(LayoutTask::SetWidgetVisible(widget_id, n));
                }
                LocalTask::SetStereoFullFrameTranslation(stereo) => {
                    if let Some(widgets) = &self.state.widgets {
                        widgets.cb_stereo_full_frame.set_text(
                            &mut layout.common(),
                            Translation::from_translation_key(get_stereo_full_frame_translation(
                                stereo,
                            )),
                        );
                    }
                }
                LocalTask::Delete(id) => {
                    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                        OverlaySelector::Id(id),
                        Box::new(move |_app, owc| {
                            owc.active_state = None;
                        }),
                    )));
                }
            }
        }
    }
}

#[derive(Default)]
pub struct EditWrapperManager {
    #[allow(dead_code)]
    edit_mode: bool,
    panel_pool: Vec<EditModeWrapPanel>,
}

impl EditWrapperManager {
    pub fn wrap_edit_mode(
        &mut self,
        id: OverlayID,
        owc: &mut OverlayWindowConfig,
        app: &mut AppState,
    ) -> anyhow::Result<()> {
        if owc.editing {
            return Ok(());
        }

        log::debug!("EditMode wrap on {}", owc.name);
        let mut panel = self.panel_pool.pop();
        if panel.is_none() {
            panel = Some(make_edit_panel(app)?);
        }
        let mut panel = panel.unwrap();
        reset_panel(&mut panel, id, owc)?;

        let inner = mem::replace(&mut owc.backend, Box::new(DummyBackend {}));

        owc.backend = Box::new(EditModeBackendWrapper {
            inner: ManuallyDrop::new(inner),
            panel: ManuallyDrop::new(panel),
            extent: [0, 0],
            last_render: Instant::now(),
            can_render_inner: false,
        });
        owc.editing = true;

        Ok(())
    }

    pub fn unwrap_edit_mode(
        &mut self,
        owc: &mut OverlayWindowConfig,
        app: &mut AppState,
    ) -> anyhow::Result<()> {
        if !owc.editing {
            return Ok(());
        }

        log::debug!("EditMode unwrap on {}", owc.name);
        let wrapper = mem::replace(&mut owc.backend, Box::new(DummyBackend {}));
        let mut wrapper: Box<dyn Any> = wrapper;
        let wrapper = wrapper
            .downcast_mut::<EditModeBackendWrapper>()
            .expect("Wrong type to unwrap");

        let panel = unsafe { ManuallyDrop::take(&mut wrapper.panel) };
        self.panel_pool.push(panel);

        let inner = unsafe { ManuallyDrop::take(&mut wrapper.inner) };
        owc.backend = inner;
        owc.editing = false;

        owc.backend.resume(app)
    }
}

pub struct EditModeBackendWrapper {
    panel: ManuallyDrop<EditModeWrapPanel>,
    inner: ManuallyDrop<Box<dyn OverlayBackend>>,

    extent: [u32; 2],
    last_render: Instant,
    can_render_inner: bool,
}

impl OverlayBackend for EditModeBackendWrapper {
    fn init(&mut self, app: &mut crate::state::AppState) -> anyhow::Result<()> {
        self.inner.init(app)?;
        self.panel.init(app)
    }
    fn pause(&mut self, app: &mut crate::state::AppState) -> anyhow::Result<()> {
        self.inner.pause(app)?;
        self.panel.pause(app)
    }
    fn resume(&mut self, app: &mut crate::state::AppState) -> anyhow::Result<()> {
        self.inner.resume(app)?;
        self.panel.resume(app)
    }
    fn should_render(&mut self, app: &mut crate::state::AppState) -> anyhow::Result<ShouldRender> {
        self.panel.update(app);

        {
            let mut local_tasks = self.panel.state.tasks.borrow_mut();
            app.tasks.transfer_from(&mut local_tasks);
        }

        let inner = self.inner.should_render(app)?;

        if !matches!(inner, ShouldRender::Unable)
            && let Some(ref frame_meta) = self.inner.frame_meta()
        {
            let (width_px, height_px) = frame_meta.extent.into();

            let new_size = vec2(width_px as _, height_px as _);
            if !self.panel.max_size.abs_diff_eq(new_size, 0.1) {
                log::debug!("EditWrapperGui size {} → {new_size}", self.panel.max_size);
                self.panel.max_size = new_size;

                let gui_scale = (new_size.x).min(new_size.y) / 450.0;
                self.panel.gui_scale = (gui_scale * 10.0).round() / 10.0;
                self.panel.update_layout(app)?;
            }

            self.can_render_inner = true;
        } else {
            self.can_render_inner = false;
            if self.last_render.elapsed() < Duration::from_millis(100) {
                return Ok(ShouldRender::Unable);
            }
        }

        let panel = self.panel.should_render(app)?;

        #[allow(clippy::match_same_arms)]
        Ok(match (inner, panel) {
            (ShouldRender::Should, ShouldRender::Should) => ShouldRender::Should,
            (ShouldRender::Should, ShouldRender::Can) => ShouldRender::Should,
            (ShouldRender::Can, ShouldRender::Should) => ShouldRender::Should,
            (ShouldRender::Can, ShouldRender::Can) => ShouldRender::Can,
            // only if last render was more than 100ms ago.
            (ShouldRender::Unable, ShouldRender::Should) => ShouldRender::Should,
            _ => ShouldRender::Unable,
        })
    }
    fn render(
        &mut self,
        app: &mut crate::state::AppState,
        rdr: &mut RenderResources,
    ) -> anyhow::Result<()> {
        if self.can_render_inner {
            self.inner.render(app, rdr)?;
        }

        // during resize, just fade the color
        if matches!(self.panel.state.resize, ResizeState::None) {
            self.panel.render(app, rdr)?;
            // `GuiPanel` is not stereo-aware, so just render the same pass twice
            if rdr.cmd_bufs.len() > 1 {
                rdr.cmd_bufs.reverse();
                self.panel.render(app, rdr)?;
                rdr.cmd_bufs.reverse();
            }
        }

        self.extent = rdr.extent;

        Ok(())
    }
    fn frame_meta(&mut self) -> Option<crate::windowing::backend::FrameMeta> {
        self.inner.frame_meta()
    }
    fn on_hover(
        &mut self,
        app: &mut crate::state::AppState,
        hit: &crate::backend::input::PointerHit,
    ) -> HoverResult {
        // pass through hover events to force pipewire to capture frames for us
        let _ = self.inner.on_hover(app, hit);
        let res = self.panel.on_hover(app, hit);

        match &mut self.panel.state.resize {
            ResizeState::Active {
                overlay_id,
                pointer,
                start_uv,
                last_uv,
                last_extent,
            } if *pointer == hit.pointer => {
                fn lerp_u32(a: [u32; 2], b: [u32; 2], t: f32) -> [u32; 2] {
                    [
                        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t).round() as u32,
                        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t).round() as u32,
                    ]
                }

                // freshest extent we can get is from last frame, so use uv from that frame
                let want_extent = resize_centered_from_uv(*start_uv, *last_uv, self.extent);

                app.tasks
                    .enqueue(TaskType::Overlay(OverlayTask::ResizeOverlay(
                        OverlaySelector::Id(*overlay_id),
                        lerp_u32(*last_extent, want_extent, 0.33),
                    )));

                *last_uv = hit.uv;
                *last_extent = self.extent;
            }
            _ => {}
        }

        res
    }
    fn on_left(&mut self, app: &mut crate::state::AppState, pointer: usize) {
        self.panel.state.resize_end(app);

        self.inner.on_left(app, pointer);
        self.panel.on_left(app, pointer);
    }
    fn on_pointer(
        &mut self,
        app: &mut crate::state::AppState,
        hit: &crate::backend::input::PointerHit,
        pressed: bool,
    ) {
        self.panel.on_pointer(app, hit, pressed);

        if let ResizeState::Start { overlay_id } = &mut self.panel.state.resize {
            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                OverlaySelector::Id(*overlay_id),
                Box::new(|_app, owc| {
                    owc.resizing = true;
                }),
            )));

            let last_uv = hit.uv;
            self.panel.state.resize = ResizeState::Active {
                overlay_id: *overlay_id,
                pointer: hit.pointer,
                start_uv: last_uv,
                last_uv,
                last_extent: self.extent,
            };
        }
    }
    fn on_scroll(
        &mut self,
        app: &mut crate::state::AppState,
        hit: &crate::backend::input::PointerHit,
        delta: WheelDelta,
    ) {
        self.panel.on_scroll(app, hit, delta);
    }
    fn notify(&mut self, app: &mut AppState, event_data: OverlayEventData) -> anyhow::Result<()> {
        self.panel.notify(app, event_data.clone())?;
        self.inner.notify(app, event_data)
    }
    fn get_interaction_transform(&mut self) -> Option<glam::Affine2> {
        self.inner.get_interaction_transform()
    }
    fn get_attrib(&self, attrib: BackendAttrib) -> Option<BackendAttribValue> {
        self.inner.get_attrib(attrib)
    }
    fn set_attrib(&mut self, app: &mut AppState, value: BackendAttribValue) -> bool {
        self.inner.set_attrib(app, value)
    }
}

#[allow(clippy::too_many_lines)]
fn make_edit_panel(app: &mut AppState) -> anyhow::Result<EditModeWrapPanel> {
    let state = EditModeState {
        id: OverlayID::null(),
        tasks: Rc::new(RefCell::new(TaskContainer::new())),
        resize: ResizeState::None,
        widgets: Default::default(),
        local_tasks: Default::default(),
    };

    let on_custom_attrib: OnCustomAttribFunc = Box::new(move |layout, parser, attribs, _app| {
        let Ok(button) = parser
            .fetch_component_from_widget_id_as::<ComponentButton>(&layout.state, attribs.widget_id)
        else {
            return;
        };

        for (name, kind, test_button, test_duration) in &BUTTON_EVENTS {
            for suffix in BUTTON_EVENT_SUFFIX {
                let name = &format!("{name}{suffix}");
                let Some(action) = attribs.get_value(name) else {
                    break;
                };

                let mut args = action.split_whitespace();
                let Some(command) = args.next() else {
                    continue;
                };

                let button = button.clone();

                let callback: EventCallback<AppState, EditModeState> = match command {
                    "::EditModeResizeStart" => Box::new(move |_common, data, app, state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        state.resize = ResizeState::Start {
                            overlay_id: state.id,
                        };
                        Ok(EventResult::Consumed)
                    }),
                    "::EditModeResizeStop" => Box::new(move |_common, data, app, state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        state.resize_end(app);
                        Ok(EventResult::Consumed)
                    }),
                    _ => return,
                };

                let id = layout.add_event_listener(attribs.widget_id, *kind, callback);
                log::debug!("Registered {action} on {:?} as {id:?}", attribs.widget_id);
            }
        }
    });

    let mut panel = GuiPanel::new_from_template(
        app,
        "gui/edit.xml",
        state,
        NewGuiPanelParams {
            on_custom_attrib: Some(on_custom_attrib),
            resize_to_parent: true,
            ..Default::default()
        },
    )?;

    let current_tab = TabType::General;
    panel
        .state
        .local_tasks
        .push(LocalTask::SetTabType(current_tab));

    let id_tab_appearance = panel.parser_state.get_widget_id("tab_appearance")?;
    let id_tab_general = panel.parser_state.get_widget_id("tab_general")?;
    let id_tab_misc = panel.parser_state.get_widget_id("tab_misc")?;
    let id_interpolation_parent = panel.parser_state.get_widget_id("interpolation_parent")?;
    let id_sprite_no_grab = panel.parser_state.get_widget_id("sprite_no_grab")?;
    let id_sprite_no_touch = panel.parser_state.get_widget_id("sprite_no_touch")?;
    let id_settings_content_parent = panel
        .parser_state
        .get_widget_id("settings_content_parent")?;

    let ps = &mut panel.parser_state;
    let widgets = EditWidgets {
        current_tab,
        tabs_categories: ps.fetch_component_as::<ComponentTabs>("tabs_categories")?,
        id_tab_general,
        id_tab_appearance,
        id_tab_misc,
        cb_additive: ps.fetch_component_as::<ComponentCheckbox>("cb_additive")?,
        cb_align_to_hmd: ps.fetch_component_as::<ComponentCheckbox>("cb_align_to_hmd")?,
        cb_angle_fade: ps.fetch_component_as::<ComponentCheckbox>("cb_angle_fade")?,
        cb_block_input: ps.fetch_component_as::<ComponentCheckbox>("cb_block_input")?,
        cb_global: ps.fetch_component_as::<ComponentCheckbox>("cb_global")?,
        cb_stereo_adjust_mouse: ps
            .fetch_component_as::<ComponentCheckbox>("cb_stereo_adjust_mouse")?,
        cb_stereo_full_frame: ps.fetch_component_as::<ComponentCheckbox>("cb_stereo_full_frame")?,
        slider_alpha: ps.fetch_component_as::<ComponentSlider>("slider_alpha")?,
        slider_curve: ps.fetch_component_as::<ComponentSlider>("slider_curve")?,
        slider_lerp: ps.fetch_component_as::<ComponentSlider>("slider_lerp")?,
        tabs_grabbing: ps.fetch_component_as::<ComponentTabs>("tabs_grabbing")?,
        tabs_interaction: ps.fetch_component_as::<ComponentTabs>("tabs_interaction")?,
        tabs_mouse_fixes: ps.fetch_component_as::<ComponentTabs>("tabs_mouse_fixes")?,
        tabs_positioning: ps.fetch_component_as::<ComponentTabs>("tabs_positioning")?,
        tabs_stereo: ps.fetch_component_as::<ComponentTabs>("tabs_stereo")?,
        id_interpolation_parent,
        id_settings_content_parent,
        id_sprite_no_grab,
        id_sprite_no_touch,
        btn_remove: ps.fetch_component_as::<ComponentButton>("btn_remove")?,
    };

    panel.state.widgets = Some(widgets);

    Ok(panel)
}

pub const fn get_stereo_full_frame_translation(stereo: StereoMode) -> &'static str {
    match stereo {
        StereoMode::LeftRight | StereoMode::RightLeft => "EDIT_MODE.STEREO_3D_MODE.FULL_FRAME_SBS",
        StereoMode::TopBottom => "EDIT_MODE.STEREO_3D_MODE.FULL_FRAME_TAB",
        StereoMode::BottomTop => "EDIT_MODE.STEREO_3D_MODE.FULL_FRAME_BAT",
        StereoMode::None => "EDIT_MODE.STEREO_3D_MODE.FULL_FRAME",
    }
}

const fn bool_to_str(b: bool) -> &'static str {
    if b { "1" } else { "0" }
}

fn str_to_bool(s: &str) -> bool {
    s != "0"
}

// T: either bool or float
type FuncMut<T> = fn(&mut OverlayWindowConfig) -> Option<&mut T>;
type FuncGet<T> = fn(&OverlayWindowConfig) -> Option<T>;
type FuncSet<T> = fn(&mut OverlayWindowConfig, T);

type FuncAttrib<V> = fn(V) -> BackendAttribValue;
type FuncSetState<V> = fn(&mut AppState, &mut OverlayWindowConfig, V);

fn push_task_modify(
    tasks: &Rc<RefCell<TaskContainer>>,
    id: OverlayID,
    func: Box<backend::task::ModifyOverlayTask>,
) {
    tasks
        .borrow_mut()
        .enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Id(id),
            func,
        )));
}

fn enqueue_set_value<T: Copy + Send + 'static>(
    tasks: &Rc<RefCell<TaskContainer>>,
    id: OverlayID,
    func: FuncMut<T>,
    value: T,
) {
    push_task_modify(
        tasks,
        id,
        Box::new(move |_app, owc| {
            if let Some(v) = func(owc) {
                *v = value;
                owc.dirty = true;
            }
        }),
    );
}

fn enqueue_set_value_setter<T: Copy + Send + 'static>(
    tasks: &Rc<RefCell<TaskContainer>>,
    id: OverlayID,
    func_set: FuncSet<T>,
    value: T,
) {
    push_task_modify(
        tasks,
        id,
        Box::new(move |_app, owc| {
            func_set(owc, value);
            owc.dirty = true;
        }),
    );
}

fn enqueue_set_attrib<V: Copy + Send + 'static>(
    tasks: &Rc<RefCell<TaskContainer>>,
    id: OverlayID,
    value: V,
    func: FuncAttrib<V>,
) {
    push_task_modify(
        tasks,
        id,
        Box::new(move |app, owc| {
            owc.backend.set_attrib(app, func(value));
        }),
    );
}

fn enqueue_set_state<V: Copy + Send + 'static>(
    tasks: &Rc<RefCell<TaskContainer>>,
    id: OverlayID,
    value: V,
    func: FuncSetState<V>,
) {
    push_task_modify(
        tasks,
        id,
        Box::new(move |app, owc| {
            func(app, owc, value);
            owc.dirty = true;
        }),
    );
}

struct HandleParams<'a> {
    com: &'a mut CallbackDataCommon<'a>,
    tasks: &'a Rc<RefCell<TaskContainer>>,
    owc: &'a mut OverlayWindowConfig,
    id: OverlayID,
}

fn handle_slider(
    par: &mut HandleParams,
    slider: &Rc<ComponentSlider>,
    func_get: FuncGet<f32>,
    func_set: FuncSet<f32>,
) {
    let Some(cur_state) = func_get(par.owc) else {
        return;
    };

    slider.set_value_primary(par.com, cur_state, false);
    let id = par.id;

    slider.on_value_changed({
        let tasks = par.tasks.clone();
        Box::new(move |_, e| {
            if e.index != slider::ValueIndex::Primary {
                return;
            }
            enqueue_set_value_setter(&tasks, id, func_set, e.value);
        })
    });
}

fn handle_checkbox_bool(par: &mut HandleParams, cb: &Rc<ComponentCheckbox>, func: FuncMut<bool>) {
    let Some(cur_state) = func(par.owc) else {
        debug_assert!(false);
        return;
    };

    let id = par.id;

    cb.set_checked(par.com, *cur_state);
    cb.on_toggle({
        let tasks = par.tasks.clone();
        Box::new(move |_, e| {
            let flag = e.checked;
            enqueue_set_value(&tasks, id, func, flag);
            Ok(())
        })
    });
}

fn handle_checkbox_attrib(
    par: &mut HandleParams,
    cb: &Rc<ComponentCheckbox>,
    cur_state: bool,
    func: FuncAttrib<bool>,
) {
    cb.set_checked(par.com, cur_state);
    let tasks = par.tasks.clone();
    let id = par.id;
    cb.on_toggle(Box::new(move |_, e| {
        enqueue_set_attrib(&tasks, id, e.checked, func);
        Ok(())
    }));
}

fn handle_tabs_bool<U: Clone + 'static>(
    par: &mut HandleParams,
    local_tasks: Tasks<LocalTask>,
    tabs: &Rc<ComponentTabs>,
    func: FuncMut<bool>,
    user: U,
    on_set: fn(&Tasks<LocalTask>, U, bool),
) {
    let Some(cur_state) = func(par.owc) else {
        debug_assert!(false);
        return;
    };

    tabs.select_entry(par.com, bool_to_str(*cur_state), false);
    tabs.on_select({
        let tasks = par.tasks.clone();
        let id = par.id;
        Rc::new(move |_, e| {
            let flag = str_to_bool(&e.name);
            on_set(&local_tasks, user.clone(), flag);
            enqueue_set_value(&tasks, id, func, flag);
            Ok(())
        })
    });
}

fn handle_tabs_attrib<V: SettingKeys>(
    par: &mut HandleParams,
    local_tasks: &Tasks<LocalTask>,
    tabs: &Rc<ComponentTabs>,
    cur: V,
    func: FuncAttrib<V>,
    label: Option<fn(V) -> LocalTask>,
) {
    if let Some(label) = label {
        local_tasks.push(label(cur));
    }

    tabs.select_entry(par.com, cur.as_str(), false);
    let tasks = par.tasks.clone();
    let local_tasks = local_tasks.clone();
    let id = par.id;

    tabs.on_select(Rc::new(move |_, e| {
        let value = V::from_str(&e.name).context("attrib by key not found")?;
        if let Some(label) = label {
            local_tasks.push(label(value));
        }
        enqueue_set_attrib(&tasks, id, value, func);
        Ok(())
    }));
}

fn handle_tabs_state<V: SettingKeys, U: Clone + 'static>(
    par: &mut HandleParams,
    local_tasks: Tasks<LocalTask>,
    tabs: &Rc<ComponentTabs>,
    func_get: FuncGet<V>,
    func_set: FuncSetState<V>,
    user: U,
    on_set: fn(&Tasks<LocalTask>, U, &V),
) {
    let Some(cur_state) = func_get(par.owc) else {
        return;
    };

    tabs.select_entry(par.com, cur_state.as_str(), false);
    let tasks = par.tasks.clone();
    let id = par.id;

    tabs.on_select(Rc::new(move |_, e| {
        let Some(value) = V::from_str(&e.name) else {
            debug_assert!(false);
            return Ok(());
        };
        on_set(&local_tasks, user.clone(), &value);
        enqueue_set_state(&tasks, id, value, func_set);
        Ok(())
    }));
}

macro_rules! tabs_attrib {
    ($par:expr, $local_tasks:expr, $tabs:expr, $name:ident) => {
        if let Some(cur) = crate::attrib_value!(
            $par.owc.backend.get_attrib(BackendAttrib::$name),
            BackendAttribValue::$name
        ) {
            handle_tabs_attrib(
                $par,
                $local_tasks,
                $tabs,
                cur,
                BackendAttribValue::$name,
                None,
            );
        }
    };
}
macro_rules! checkbox_attrib {
    ($par:expr, $cb:expr, $name:ident) => {
        if let Some(cur) = crate::attrib_value!(
            $par.owc.backend.get_attrib(BackendAttrib::$name),
            BackendAttribValue::$name
        ) {
            handle_checkbox_attrib($par, $cb, cur, BackendAttribValue::$name);
        }
    };
}

#[allow(clippy::trivially_copy_pass_by_ref)] /* shhhhh */
fn on_positioning_set(
    tasks: &Tasks<LocalTask>,
    id_interpolation_parent: WidgetID,
    positioning: &Positioning,
) {
    tasks.push(LocalTask::SetWidgetVisible(
        id_interpolation_parent,
        positioning.is_lerpable(),
    ));
}

fn set_positioning(app: &mut AppState, owc: &mut OverlayWindowConfig, positioning: Positioning) {
    let Some(state) = &mut owc.active_state else {
        return;
    };

    // Keep the current interpolation if we're switching the mode
    let lerp = state.positioning.get_lerp().unwrap_or(1.0);
    state.positioning = if positioning.is_lerpable() {
        positioning.with_lerp(lerp)
    } else {
        positioning
    };
    window::save_transform(state, app);
}

fn set_sprite_no_state(local_tasks: &Tasks<LocalTask>, id: WidgetID, v: bool) {
    local_tasks.push(LocalTask::SetWidgetVisible(id, /* negation! */ !v));
}

fn reset_panel(
    panel: &mut EditModeWrapPanel,
    id: OverlayID,
    owc: &mut OverlayWindowConfig,
) -> anyhow::Result<()> {
    panel.state.id = id;
    let tasks = panel.state.tasks.clone();
    let local_tasks = panel.state.local_tasks.clone();

    let widgets = panel.state.widgets.as_ref().unwrap() /* wants panic */;

    // content slide
    Animation::effect_slide(
        widgets.id_settings_content_parent,
        AnimationDuration::Seconds(0.5),
        AnimationEasing::OutQuint,
        Vec2::new(0.0, 5.0),
    )
    .submit_l(&mut panel.layout);

    let mut com = panel.layout.common();

    widgets
        .tabs_categories
        .select_entry(&mut com, widgets.current_tab.as_ref(), false);

    widgets.tabs_categories.on_select({
        let tasks = panel.state.local_tasks.clone();
        Rc::new(move |_, e| {
            tasks.push(LocalTask::SetTabType(TabType::from_str(&e.name)?));
            Ok(())
        })
    });

    let mut par = HandleParams {
        com: &mut com,
        tasks: &tasks,
        owc,
        id,
    };

    handle_tabs_bool(
        &mut par,
        local_tasks.clone(),
        &widgets.tabs_grabbing,
        |owc| owc.active_state.as_mut().map(|s| &mut s.grabbable),
        widgets.id_sprite_no_grab,
        set_sprite_no_state,
    );

    handle_tabs_bool(
        &mut par,
        local_tasks.clone(),
        &widgets.tabs_interaction,
        |owc| owc.active_state.as_mut().map(|s| &mut s.interactable),
        widgets.id_sprite_no_touch,
        set_sprite_no_state,
    );

    handle_checkbox_bool(&mut par, &widgets.cb_align_to_hmd, |owc| {
        owc.active_state.as_mut().map(|s| &mut s.align_to_hmd)
    });

    handle_checkbox_bool(&mut par, &widgets.cb_block_input, |owc| {
        owc.active_state.as_mut().map(|s| &mut s.block_input)
    });

    handle_checkbox_bool(&mut par, &widgets.cb_additive, |owc| {
        owc.active_state.as_mut().map(|s| &mut s.additive)
    });

    handle_checkbox_bool(&mut par, &widgets.cb_global, |owc| Some(&mut owc.global));

    handle_checkbox_bool(&mut par, &widgets.cb_angle_fade, |owc| {
        owc.active_state.as_mut().map(|s| &mut s.angle_fade)
    });

    // Positioning
    handle_tabs_state(
        &mut par,
        local_tasks.clone(),
        &widgets.tabs_positioning,
        |owc| owc.active_state.as_ref().map(|s| s.positioning),
        set_positioning,
        widgets.id_interpolation_parent,
        on_positioning_set,
    );

    if let Some(ows) = &par.owc.active_state {
        on_positioning_set(
            &local_tasks,
            widgets.id_interpolation_parent,
            &ows.positioning,
        );

        set_sprite_no_state(&local_tasks, widgets.id_sprite_no_grab, ows.grabbable);
        set_sprite_no_state(&local_tasks, widgets.id_sprite_no_touch, ows.interactable);
    }

    // Mouse fixes
    tabs_attrib!(
        &mut par,
        &local_tasks,
        &widgets.tabs_mouse_fixes,
        MouseTransform
    );

    handle_slider(
        &mut par,
        &widgets.slider_alpha,
        |owc| owc.active_state.as_ref().map(|s| s.alpha),
        |owc, value| {
            if let Some(s) = &mut owc.active_state {
                s.alpha = value;
            }
        },
    );

    handle_slider(
        &mut par,
        &widgets.slider_curve,
        |owc| owc.active_state.clone().map(|s| s.curvature.unwrap_or(0.0)),
        |owc, value| {
            if let Some(s) = &mut owc.active_state {
                s.curvature = if value < 0.005 { None } else { Some(value) };
            }
        },
    );

    handle_slider(
        &mut par,
        &widgets.slider_lerp,
        |owc| {
            owc.active_state
                .as_ref()
                .map(|s| s.positioning.get_lerp().unwrap_or(1.0))
        },
        |owc, value| {
            if let Some(s) = &mut owc.active_state {
                s.positioning = s.positioning.with_lerp(value);
            }
        },
    );

    checkbox_attrib!(&mut par, &widgets.cb_stereo_adjust_mouse, StereoAdjustMouse);

    checkbox_attrib!(&mut par, &widgets.cb_stereo_full_frame, StereoFullFrame);

    if let Some(cur) = crate::attrib_value!(
        par.owc.backend.get_attrib(BackendAttrib::Stereo),
        BackendAttribValue::Stereo
    ) {
        handle_tabs_attrib(
            &mut par,
            &local_tasks,
            &widgets.tabs_stereo,
            cur,
            BackendAttribValue::Stereo,
            Some(|stereo: StereoMode| -> LocalTask {
                LocalTask::SetStereoFullFrameTranslation(stereo)
            }),
        );
    }

    widgets.btn_remove.on_click({
        let local_tasks = local_tasks.clone();
        Rc::new(move |_, _| {
            local_tasks.push(LocalTask::Delete(id));
            Ok(())
        })
    });

    let resizable = attrib_value!(
        owc.backend.get_attrib(BackendAttrib::Resizable),
        BackendAttribValue::Resizable
    )
    .unwrap_or(false);
    let c = panel
        .parser_state
        .fetch_component_as::<ComponentButton>("resize_corner")?;
    let common = CallbackDataCommon {
        state: &panel.layout.state,
        alterables: &mut panel.layout.alterables,
    };
    common.alterables.set_style(
        c.get_rect(),
        StyleSetRequest::Display(if resizable {
            Display::Block
        } else {
            Display::None
        }),
    );

    Ok(())
}

pub fn resize_centered_from_uv(grab_uv: Vec2, cur_uv: Vec2, cur_extent: [u32; 2]) -> [u32; 2] {
    const MIN_SIZE: Vec2 = Vec2::new(160.0, 160.0);
    const CENTER_DEADZONE: f32 = 0.1;

    let cur_extent_v = Vec2::new(cur_extent[0] as f32, cur_extent[1] as f32);
    let grab_from_center = grab_uv - Vec2::splat(0.5);
    let cur_from_center = (cur_uv - Vec2::splat(0.5)) * cur_extent_v;

    let mut out = cur_extent_v;
    if grab_from_center.x.abs() > CENTER_DEADZONE {
        out.x = (cur_from_center.x / grab_from_center.x).abs();
    }

    if grab_from_center.y.abs() > CENTER_DEADZONE {
        out.y = (cur_from_center.y / grab_from_center.y).abs();
    }

    out = out.max(MIN_SIZE);

    [out.x.round() as u32, out.y.round() as u32]
}
