use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::Arc,
    sync::atomic::Ordering,
};

use anyhow::Context;
use glam::{Affine3A, Vec3, Vec3A};
use slotmap::{Key, SecondaryMap, SlotMap};
use wgui::{i18n::Translation, log::LogErr};
use wlx_common::{
    DesktopBackend,
    astr_containers::{AStrMap, AStrMapExt, AStrSetExt},
    config::{SerializedWindowSet, SttProviderKind},
    overlays::{BackendAttrib, BackendAttribValue, ToastTopic},
    windowing::{OverlayWindowState, Positioning},
};

use crate::{
    FRAME_COUNTER,
    backend::task::{CreateOverlayTask, GlobalChange, OverlayTask, SpawnPos, TaskType, ToggleMode},
    config::save_state,
    overlays::{
        anchor::{create_alltab_help, create_anchor, create_grab_help},
        custom::create_custom,
        dashboard::{DASH_NAME, create_dash_frontend},
        edit::EditWrapperManager,
        keyboard::create_keyboard,
        passthrough::{PASSTHRU_PREFIX, new_passthru},
        screen::create_screens,
        toast::Toast,
        watch::{WATCH_NAME, create_watch},
    },
    state::AppState,
    windowing::{
        OverlayID, OverlaySelector,
        backend::{OverlayEventData, OverlayMeta},
        set::OverlayWindowSet,
        snap_upright,
        window::{
            OverlayCategory, OverlayWindowData, save_transform, scalar_scale,
            spawn_transform_from_parent,
        },
    },
};

pub const MAX_OVERLAY_SETS: usize = 6;
pub const GLOBAL_SET: &str = "global";

fn launch_autostart_apps(app: &mut AppState) {
    if app.session.no_autostart {
        log::info!("Not starting apps due to --no-autostart");
        return;
    }

    let apps = app.session.config.autostart_apps.clone();

    let Some(wvr_server) = app.wvr_server.as_mut() else {
        log::warn!("Cannot launch autostart apps: no WVR server");
        return;
    };

    for params in apps {
        if let Err(e) = wvr_server.launch_process(params) {
            log::error!("Failed to launch autostart app: {e:?}");
        }
    }
}

pub struct OverlayWindowManager<T> {
    wrappers: EditWrapperManager,
    overlays: SlotMap<OverlayID, OverlayWindowData<T>>,
    sets: Vec<OverlayWindowSet>,
    global_set: OverlayWindowSet,
    /// The set that is currently visible.
    current_set: Option<usize>,
    /// The set that will be restored by show_hide.
    /// Usually the same as current_set, except it keeps its value when current_set is hidden.
    restore_set: usize,
    anchor_local: Affine3A,
    watch_id: OverlayID,
    keyboard_id: OverlayID,
    edit_mode: bool,
    dropped_overlays: VecDeque<OverlayWindowData<T>>,
    initialized: bool,
    autostart_launched: bool,
}

impl<T> OverlayWindowManager<T>
where
    T: Default,
{
    pub fn new(app: &mut AppState, headless: bool) -> anyhow::Result<Self> {
        let mut me = Self {
            wrappers: EditWrapperManager::default(),
            overlays: SlotMap::<OverlayID, OverlayWindowData<T>>::with_key(),
            current_set: Some(0),
            restore_set: 0,
            sets: vec![OverlayWindowSet::default()],
            global_set: OverlayWindowSet::default(),
            anchor_local: Affine3A::from_translation(Vec3::NEG_Z),
            watch_id: OverlayID::null(),    // set down below
            keyboard_id: OverlayID::null(), // set down below
            edit_mode: false,
            dropped_overlays: VecDeque::with_capacity(8),
            initialized: false,
            autostart_launched: false,
        };

        if headless {
            app.screens.clear();
            app.feats.desktop_backend = DesktopBackend::Headless;
            log::info!("Running in headless mode; keyboard layout is read from config.");
        } else {
            // create one window set for each screen.
            // this is the default and would be overwritten by
            // OverlayWindowManager::restore_layout down below
            match create_screens(app) {
                Ok((data, backend)) => {
                    app.feats.desktop_backend = backend;
                    let screen_count = data.screens.len();
                    for (idx, (meta, mut config)) in data.screens.into_iter().enumerate() {
                        config.show_on_spawn = true;
                        me.add(OverlayWindowData::from_config(config), app);

                        if idx + 1 < screen_count {
                            me.sets.push(OverlayWindowSet::default());
                            me.switch_to_set(app, Some(me.current_set.unwrap() + 1), false);
                        }
                        app.screens.push(meta);
                    }
                }
                Err(e) => log::error!("Unable to initialize screens: {e:?}"),
            }
        }

        let mut keyboard = OverlayWindowData::from_config(create_keyboard(app)?);
        keyboard.config.show_on_spawn = true;
        me.keyboard_id = me.add(keyboard, app);

        // is this needed?
        me.switch_to_set(app, None, false);

        // copy keyboard to all sets
        let kbd_state = me
            .sets
            .last()
            .and_then(|s| s.overlays.get(me.keyboard_id))
            .unwrap()
            .clone();
        for set in &mut me.sets {
            set.overlays.insert(me.keyboard_id, kbd_state.clone());
        }

        let anchor = OverlayWindowData::from_config(create_anchor(app)?);
        me.add(anchor, app);

        let watch = OverlayWindowData::from_config(create_watch(app)?);
        me.watch_id = me.add(watch, app);

        let dash_frontend = OverlayWindowData::from_config(create_dash_frontend(app)?);
        me.add(dash_frontend, app);

        let grab_help = OverlayWindowData::from_config(create_grab_help(app)?);
        me.add(grab_help, app);

        let alttab_help = OverlayWindowData::from_config(create_alltab_help(app)?);
        me.add(alttab_help, app);

        if cfg!(feature = "whisper")
            || matches!(app.session.config.stt_provider, SttProviderKind::WebApiStt)
        {
            use crate::overlays::whisper::create_whisper;
            let whisper = OverlayWindowData::from_config(create_whisper(app)?);
            me.add(whisper, app);
        }

        let custom_panels = app.session.config.custom_panels.clone();
        for name in custom_panels {
            let Some(panel) = create_custom(app, name) else {
                continue;
            };
            log::info!("Loaded custom panel '{}'", panel.name);
            me.add(OverlayWindowData::from_config(panel), app);
        }

        // overwrite default layout with saved layout, if exists
        me.restore_layout(app);
        me.overlays_changed(app)?;

        // recreate saved passthru overlays
        let saved_passthrus: Vec<_> = app
            .session
            .config
            .spawn_overlays
            .iter()
            .filter(|name| name.starts_with(PASSTHRU_PREFIX))
            .cloned()
            .collect();
        for name in saved_passthrus {
            if me.lookup(&name).is_none() {
                let mut config = new_passthru(name.clone(), app);
                config.show_on_spawn = me.global_set.hidden_overlays.arc_get(&name).is_none();

                me.add_with_spawn_pos(
                    OverlayWindowData::from_config(config),
                    app,
                    SpawnPos::FixedNoRealign,
                );
            }
        }

        for id in [me.watch_id, me.keyboard_id] {
            for ev in [
                OverlayEventData::NumSetsChanged(me.sets.len()),
                OverlayEventData::EditModeChanged(false),
                OverlayEventData::DevicesChanged,
            ] {
                me.mut_by_id(id).unwrap().config.backend.notify(app, ev)?;
            }
        }

        me.initialized = true;

        Ok(me)
    }

    #[allow(clippy::too_many_lines)]
    pub fn handle_task(&mut self, app: &mut AppState, task: OverlayTask) -> anyhow::Result<()> {
        match task {
            OverlayTask::ShowHide => self.show_hide(app),
            OverlayTask::ToggleSet(set) => {
                self.switch_or_toggle_set(app, set);
            }
            OverlayTask::SwitchSet(maybe_set) => {
                self.switch_to_set(app, maybe_set, false);
            }
            OverlayTask::ResetOverlay(sel) => {
                if self.mut_by_selector(&sel).is_some_and(|o| !o.config.global) {
                    self.activate_first_set_if_hidden(app);
                }
                if let Some(o) = self.mut_by_selector(&sel) {
                    let was_active = o.config.is_active();
                    o.config.activate(app, true);
                    if !was_active {
                        self.visible_overlays_changed(app)?;
                    }
                }
            }
            OverlayTask::ResizeOverlay(sel, size) => {
                let Some(id) = self.id_by_selector(&sel) else {
                    log::warn!("Overlay not found for task: {sel:?}");
                    return Ok(());
                };

                let o = &mut self.overlays[id];

                o.config
                    .backend
                    .notify(app, OverlayEventData::ResizeRequest(size))?;
            }
            OverlayTask::ToggleOverlay(sel, mode) => {
                let Some(id) = self.id_by_selector(&sel) else {
                    log::warn!("Overlay not found for task: {sel:?}");
                    return Ok(());
                };

                let was_active = self.overlays[id].config.is_active();
                let global = self.overlays[id].config.global;
                let requests_activation = match mode {
                    ToggleMode::EnsureOn | ToggleMode::Toggle => !was_active,
                    ToggleMode::EnsureOff => false,
                };

                if requests_activation
                    && !global
                    && self.activate_first_set_if_hidden(app)
                    && self.overlays[id].config.is_active()
                {
                    // activating the set already restored the overlay that the user was trying to show
                    return Ok(());
                }

                let o = &mut self.overlays[id];

                match mode {
                    ToggleMode::EnsureOn if o.config.is_active() => return Ok(()),
                    ToggleMode::EnsureOff if !o.config.is_active() => return Ok(()),
                    _ => {}
                }

                let key = o.config.name.clone();
                let parent_set = if o.config.global {
                    &mut self.global_set
                } else {
                    &mut self.sets[self.restore_set]
                };

                if let Some(active_state) = o.config.active_state.take() {
                    log::debug!("{}: toggle off", o.config.name);

                    parent_set
                        .hidden_overlays
                        .arc_set(key.clone(), active_state);
                } else if let Some(state) = parent_set.hidden_overlays.arc_rm(&key) {
                    let o = &mut self.overlays[id];
                    log::debug!("{}: toggle on", o.config.name);
                    o.config.dirty = true;
                    o.config.active_state = Some(state);
                    o.config.reset(app, false);
                } else {
                    // no saved state
                    o.config.activate(app, true);
                }
                self.visible_overlays_changed(app)?;
            }
            OverlayTask::ToggleEditMode => {
                self.set_edit_mode(!self.edit_mode, app)?;
            }
            OverlayTask::ToggleDashboard => {
                if let Some(overlay) =
                    self.mut_by_selector(&OverlaySelector::Name(DASH_NAME.into()))
                {
                    if overlay.config.active_state.is_none() {
                        overlay.config.activate(app, true);
                    } else {
                        overlay.config.deactivate();
                    }
                    self.visible_overlays_changed(app)?;
                }
            }
            OverlayTask::AddSet => {
                let new_idx = self.sets.len();
                if new_idx >= MAX_OVERLAY_SETS {
                    Toast::new(
                        ToastTopic::System,
                        Some(Translation::from_translation_key("TOAST.CANNOT_ADD_SET")),
                        Translation::from_translation_key("TOAST.MAXIMUM_SETS_REACHED"),
                    )
                    .with_timeout(5.)
                    .with_sound(true)
                    .submit(app);
                    return Ok(());
                }

                let src_set = self.current_set.unwrap_or(self.restore_set);
                self.save_active_states();
                let new_set = OverlayWindowSet::copied_from(&self.sets[src_set]);
                self.sets.push(new_set);

                self.switch_to_set(app, Some(new_idx), false);
                if !self.overlays[self.keyboard_id].config.is_active() {
                    self.overlays[self.keyboard_id].config.activate(app, true);
                }
                self.sets_changed(app);
                self.visible_overlays_changed(app)?;
            }
            OverlayTask::DeleteActiveSet => {
                let Some(set) = self.current_set else {
                    Toast::new(
                        ToastTopic::System,
                        Some(Translation::from_translation_key("TOAST.CANNOT_REMOVE_SET")),
                        Translation::from_translation_key("TOAST.NO_SET_SELECTED"),
                    )
                    .with_timeout(5.)
                    .with_sound(true)
                    .submit(app);
                    return Ok(());
                };

                if self.sets.len() <= 1 {
                    Toast::new(
                        ToastTopic::System,
                        Some(Translation::from_translation_key("TOAST.CANNOT_REMOVE_SET")),
                        Translation::from_translation_key("TOAST.LAST_EXISTING_SET"),
                    )
                    .with_timeout(5.)
                    .with_sound(true)
                    .submit(app);
                    return Ok(());
                }

                self.switch_to_set(app, None, false);
                self.sets.remove(set);
                self.restore_set = 0;
                self.sets_changed(app);
            }
            OverlayTask::GlobalChange(GlobalChange::Settings) => {
                if let Some(watch) = self.mut_by_id(self.watch_id)
                    && app.session.config.enable_watch != watch.config.active_state.is_some()
                {
                    if watch.config.active_state.is_some() {
                        watch.config.deactivate();
                    } else {
                        watch.config.activate(app, true);
                    }
                }

                for o in self.overlays.values_mut() {
                    let _ = o
                        .config
                        .backend
                        .notify(app, OverlayEventData::SettingsChanged)
                        .log_err("Could not notify SettingsChanged");
                }
            }
            OverlayTask::GlobalChange(GlobalChange::Keyboard) => {
                self.overlays_changed(app)?;
                self.sets_changed(app);
            }
            OverlayTask::GlobalChange(GlobalChange::RecreateKeyboard) => {
                self.recreate_keyboard(app)?;
            }
            OverlayTask::GlobalChange(GlobalChange::RecreateWatch) => {
                self.recreate_watch(app)?;
            }
            OverlayTask::GlobalChange(GlobalChange::KeyboardLayoutsChanged) => {
                if let Some(keyboard) = self.mut_by_id(self.keyboard_id) {
                    let _ = keyboard
                        .config
                        .backend
                        .notify(app, OverlayEventData::KeyboardLayoutsChanged)
                        .log_err("Could not update keymap cycle layouts");
                }
            }
            OverlayTask::GlobalChange(GlobalChange::ColorPalette) => {
                {
                    let mut globals = app.wgui_globals.get();
                    globals.palette =
                        wlx_common::palette::load_palette(&app.session.config.color_palette);
                }

                for o in self.overlays.values_mut() {
                    let _ = o
                        .config
                        .backend
                        .notify(app, OverlayEventData::ColorPaletteRefresh);
                }
            }
            OverlayTask::GlobalChange(GlobalChange::CustomPanel(name)) => {
                let id_to_remove = self
                    .overlays
                    .iter()
                    .find(|(_, o)| {
                        o.config.category == OverlayCategory::Panel && o.config.name == name
                    })
                    .map(|(oid, _)| oid);

                if let Some(oid) = id_to_remove
                    && let Some(o) = self.remove_by_selector(&OverlaySelector::Id(oid), app)
                {
                    log::info!("Dropped custom panel '{}'", o.config.name);
                    self.on_overlay_dropped(app, oid, &o);
                    self.dropped_overlays.push_back(o);
                }

                if app.session.config.custom_panels.arc_get(&name)
                    && let Some(panel) = create_custom(app, name)
                {
                    log::info!("Loaded custom panel '{}'", panel.name);
                    self.add(OverlayWindowData::from_config(panel), app);
                }
            }
            OverlayTask::CleanupOverlays(category) => {
                let mut ids_to_remove = vec![];
                for (oid, o) in &self.overlays {
                    if o.config.category == category {
                        continue;
                    }
                    if o.config.active_state.is_some() {
                        continue;
                    }
                    ids_to_remove.push(oid);
                }

                for oid in ids_to_remove {
                    self.remove_by_selector(&OverlaySelector::Id(oid), app);
                }
            }
            OverlayTask::Modify(sel, f) => {
                if let Some(o) = self.mut_by_selector(&sel) {
                    let was_visible = o.config.is_active();
                    let old_title = o.config.title.clone();
                    let old_icon = match o.config.backend.get_attrib(BackendAttrib::Icon) {
                        Some(BackendAttribValue::Icon(icon)) => Some(icon),
                        _ => None,
                    };
                    f(app, &mut o.config);
                    let new_icon = match o.config.backend.get_attrib(BackendAttrib::Icon) {
                        Some(BackendAttribValue::Icon(icon)) => Some(icon),
                        _ => None,
                    };
                    let title_changed = old_title != o.config.title || old_icon != new_icon;
                    let visibility_changed = was_visible != o.config.is_active();

                    if title_changed {
                        self.overlays_changed(app)?;
                    }
                    if visibility_changed {
                        let _ = self.visible_overlays_changed(app);
                    }
                } else {
                    log::warn!("Overlay not found for task: {sel:?}");
                }
            }
            OverlayTask::Spawn(sel, spawn_pos, f) => {
                self.spawn_overlay(app, sel, spawn_pos, f);
            }
            OverlayTask::Drop(sel) => {
                let id = self.id_by_selector(&sel);
                if let Some(o) = self.mut_by_selector(&sel)
                    && o.birthframe < FRAME_COUNTER.load(Ordering::Relaxed)
                    && let Some(o) = self.remove_by_selector(&sel, app)
                {
                    log::debug!("Dropping overlay {}", o.config.name);
                    if let Some(id) = id {
                        self.on_overlay_dropped(app, id, &o);
                    }
                    self.dropped_overlays.push_back(o);
                }
            }
            OverlayTask::DropImmediate(sel) => {
                let id = self.id_by_selector(&sel);
                if let Some(o) = self.remove_by_selector(&sel, app) {
                    log::debug!("Dropping overlay {} immediately", o.config.name);
                    if let Some(id) = id {
                        self.on_overlay_dropped(app, id, &o);
                    }
                    self.dropped_overlays.push_back(o);
                }
            }
            OverlayTask::SetOverlayName(id, name, persistent, restore_on_spawn) => {
                self.set_window_name(app, id, name, persistent, restore_on_spawn);
            }
            OverlayTask::ForgetWindowState(id, key) => {
                self.freeze_window_state(app, id, &key);
            }
            OverlayTask::RenameWindowState(old, new) => {
                self.rename_window_state(app, &old, &new);
            }
            OverlayTask::ClearWindowState(key) => {
                self.clear_window_state(app, &key);
            }
            OverlayTask::DropExpired(id) => {
                let should_drop = self
                    .overlays
                    .get(id)
                    .and_then(|overlay| overlay.config.lifetime.as_ref())
                    .is_some_and(super::window::OverlayLifetime::is_expired);

                if should_drop
                    && let Some(o) = self.remove_by_selector(&OverlaySelector::Id(id), app)
                {
                    log::debug!("Dropping expired overlay {}", o.config.name);
                    self.on_overlay_dropped(app, id, &o);
                    self.dropped_overlays.push_back(o);
                }
            }
            OverlayTask::ModifyPanel(task) => {
                if let Some(oid) = self.lookup(&task.overlay)
                    && let Some(o) = self.mut_by_id(oid)
                {
                    if !matches!(
                        o.config.category,
                        OverlayCategory::Panel
                            | OverlayCategory::Keyboard
                            | OverlayCategory::Internal
                    ) {
                        log::warn!(
                            "Received command for '{}', but this overlay does not support commands",
                            task.overlay
                        );
                        return Ok(());
                    }

                    o.config.backend.notify(
                        app,
                        OverlayEventData::CustomCommand {
                            element: task.element,
                            command: task.command,
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    fn spawn_overlay(
        &mut self,
        app: &mut AppState,
        sel: OverlaySelector,
        spawn_pos: SpawnPos,
        f: Box<CreateOverlayTask>,
    ) {
        let None = self.mut_by_selector(&sel) else {
            log::debug!("Could not spawn {sel:?}: exists");
            return;
        };

        let Some(overlay_config) = f(app) else {
            log::debug!("Could not spawn {sel:?}: empty config");
            return;
        };

        self.add_with_spawn_pos(
            OverlayWindowData {
                birthframe: FRAME_COUNTER.load(Ordering::Relaxed),
                ..OverlayWindowData::from_config(overlay_config)
            },
            app,
            spawn_pos,
        );
    }

    fn recreate_keyboard(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        let old_id = self.keyboard_id;

        let mut keyboard = OverlayWindowData::from_config(create_keyboard(app)?);
        keyboard.config.show_on_spawn = true;

        if let Some(keyboard) = self.mut_by_id(old_id) {
            let _ = keyboard
                .config
                .backend
                .pause(app)
                .log_err("Could not pause keyboard");
        }

        let Some(mut old_keyboard) = self.remove_by_selector(&OverlaySelector::Id(old_id), app)
        else {
            return Ok(());
        };

        let editing = old_keyboard.config.editing;
        let name = old_keyboard.config.name.clone();

        if editing {
            self.wrappers
                .unwrap_edit_mode(&mut old_keyboard.config, app)?;
        }

        let active_state = old_keyboard.config.active_state.take();

        self.dropped_overlays.push_back(old_keyboard);

        if let Some(state) = active_state
            && let Some(current_set) = self.current_set
        {
            self.sets[current_set]
                .inactive_overlays
                .arc_set(name.clone(), state);
        }

        for set in &mut self.sets {
            if let Some(state) = set.overlays.remove(old_id) {
                set.inactive_overlays.arc_set(name.clone(), state);
            }
            if let Some(state) = set.hidden_overlays.arc_rm(&name) {
                set.inactive_overlays.arc_set(name.clone(), state);
            }
        }

        self.keyboard_id = self.add(keyboard, app);

        self.edit_overlay(self.keyboard_id, editing, app);

        self.overlays_changed(app)?;
        self.sets_changed(app);
        Ok(())
    }

    fn recreate_watch(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        let old_id = self.watch_id;

        let mut watch = OverlayWindowData::from_config(create_watch(app)?);
        watch.config.show_on_spawn = app.session.config.enable_watch;

        if let Some(watch) = self.mut_by_id(old_id) {
            let _ = watch
                .config
                .backend
                .pause(app)
                .log_err("Could not pause watch");
        }

        let Some(mut old_watch) = self.remove_by_selector(&OverlaySelector::Id(old_id), app) else {
            return Ok(());
        };

        let name = old_watch.config.name.clone();

        if let Some(state) = self.global_set.overlays.remove(old_id) {
            self.global_set
                .inactive_overlays
                .arc_set(name.clone(), state);
        }
        if let Some(state) = self.global_set.hidden_overlays.arc_rm(&name) {
            self.global_set
                .inactive_overlays
                .arc_set(name.clone(), state);
        }

        let active_state = old_watch.config.active_state.take();

        self.dropped_overlays.push_back(old_watch);

        if let Some(state) = active_state {
            self.global_set
                .inactive_overlays
                .arc_set(name.clone(), state);
        }

        self.watch_id = self.add(watch, app);

        self.overlays_changed(app)?;
        self.visible_overlays_changed(app)?;
        for ev in [
            OverlayEventData::NumSetsChanged(self.sets.len()),
            OverlayEventData::EditModeChanged(self.edit_mode),
            OverlayEventData::DevicesChanged,
        ] {
            if let Some(watch) = self.mut_by_id(self.watch_id) {
                let _ = watch
                    .config
                    .backend
                    .notify(app, ev)
                    .log_err("Could not update watch after recreate");
            }
        }

        Ok(())
    }
}

const SAVED_ATTRIBS: &[BackendAttrib] = &[
    BackendAttrib::Stereo,
    BackendAttrib::StereoFullFrame,
    BackendAttrib::MouseTransform,
    BackendAttrib::WindowSize,
];

impl<T> OverlayWindowManager<T> {
    pub fn pop_dropped(&mut self) -> Option<OverlayWindowData<T>> {
        self.dropped_overlays.pop_front()
    }

    fn save_window_size(app: &mut AppState, overlay: &OverlayWindowData<T>, name: &Arc<str>) {
        if overlay.config.category != OverlayCategory::WayVR || !overlay.config.can_persist() {
            return;
        }
        let Some(BackendAttribValue::WindowSize(size)) =
            overlay.config.backend.get_attrib(BackendAttrib::WindowSize)
        else {
            return;
        };
        let mut attrs = app
            .session
            .config
            .attribs
            .arc_get(name)
            .cloned()
            .unwrap_or_default();
        attrs.retain(|attr| !matches!(attr, BackendAttribValue::WindowSize(_)));
        attrs.push(BackendAttribValue::WindowSize(size));
        app.session.config.attribs.arc_set(name.clone(), attrs);
    }

    fn on_overlay_dropped(
        &mut self,
        app: &mut AppState,
        id: OverlayID,
        overlay: &OverlayWindowData<T>,
    ) {
        let name = &overlay.config.name;
        Self::save_window_size(app, overlay, name);
        let remember_position =
            overlay.config.category == OverlayCategory::WayVR && overlay.config.can_persist();

        // keep removed overlays by name
        for set in &mut self.sets {
            let state = set.overlays.remove(id);
            let hidden_state = set.hidden_overlays.arc_rm(name);
            if remember_position {
                if let Some(state) = state.or(hidden_state) {
                    set.inactive_overlays.arc_set(name.clone(), state);
                }
            } else {
                set.inactive_overlays.arc_rm(name);
            }
        }

        let state = self.global_set.overlays.remove(id);
        let hidden_state = self.global_set.hidden_overlays.arc_rm(name);
        if remember_position {
            if let Some(state) = state.or(hidden_state) {
                self.global_set
                    .inactive_overlays
                    .arc_set(name.clone(), state);
            }

            if let Some(state) = &overlay.config.active_state {
                let set = if overlay.config.global {
                    &mut self.global_set
                } else {
                    &mut self.sets[self.current_set.unwrap_or(self.restore_set)]
                };
                set.inactive_overlays.arc_set(name.clone(), state.clone());
            }
        } else {
            // transient overlays (toasts, etc)
            self.global_set.inactive_overlays.arc_rm(name);
        }
    }

    /// Set the name of an existing window, restoring the state associated with the new name
    fn set_window_name(
        &mut self,
        app: &mut AppState,
        id: OverlayID,
        name: Arc<str>,
        persistent: bool,
        restore_on_spawn: bool,
    ) {
        let Some(overlay) = self.overlays.get(id) else {
            return;
        };
        if overlay.config.category != OverlayCategory::WayVR
            || (overlay.config.name == name
                && overlay.config.persistent == persistent
                && overlay.config.restore_on_spawn == restore_on_spawn)
        {
            return;
        }
        if self
            .overlays
            .iter()
            .any(|(other_id, other)| other_id != id && other.config.name == name)
        {
            log::debug!("Ignoring duplicate WayVR window name {name}");
            return;
        }

        let old_name = overlay.config.name.clone();
        let global = overlay.config.global;
        if old_name != name {
            for set in &mut self.sets {
                if let Some(state) = set.hidden_overlays.arc_rm(&old_name) {
                    set.hidden_overlays.arc_set(name.clone(), state);
                }
            }
            if let Some(state) = self.global_set.hidden_overlays.arc_rm(&old_name) {
                self.global_set.hidden_overlays.arc_set(name.clone(), state);
            }
        }
        {
            let config = &mut self.overlays[id].config;
            config.name = name.clone();
            config.persistent = persistent;
            config.restore_on_spawn = restore_on_spawn;
        }
        if let Err(err) = self.overlays_changed(app) {
            log::error!("Unable to update overlay name: {err:?}");
        }
        if !persistent || !restore_on_spawn {
            return;
        }

        if let Some(attrs) = app.session.config.attribs.arc_get(&name).cloned() {
            for value in attrs {
                self.overlays[id].config.backend.set_attrib(app, value);
            }
        }

        // apply to all saved states
        if global {
            if let Some(state) = self.global_set.inactive_overlays.arc_rm(&name) {
                let o = &mut self.overlays[id];
                o.config.active_state = Some(state);
                o.config.reset(app, false);
                o.config.dirty = true;
            }
        } else {
            for (i, set) in self.sets.iter_mut().enumerate() {
                let Some(state) = set.inactive_overlays.arc_rm(&name) else {
                    continue;
                };
                if self.current_set == Some(i) {
                    let o = &mut self.overlays[id];
                    o.config.active_state = Some(state);
                    o.config.reset(app, false);
                    o.config.dirty = true;
                } else {
                    set.overlays.insert(id, state);
                }
            }
        }
    }

    fn freeze_window_state(&mut self, app: &mut AppState, id: OverlayID, name: &Arc<str>) {
        let Some(overlay) = self.overlays.get(id) else {
            return;
        };
        Self::save_window_size(app, overlay, name);
        if let Some(state) = overlay.config.active_state.clone() {
            let set = if overlay.config.global {
                &mut self.global_set
            } else {
                &mut self.sets[self.current_set.unwrap_or(self.restore_set)]
            };
            set.inactive_overlays.arc_set(name.clone(), state);
        } else {
            for set in &mut self.sets {
                if let Some(state) = set.overlays.get(id) {
                    set.inactive_overlays.arc_set(name.clone(), state.clone());
                }
            }
            if let Some(state) = self.global_set.overlays.get(id) {
                self.global_set
                    .inactive_overlays
                    .arc_set(name.clone(), state.clone());
            }
        }
    }

    fn rename_window_state(&mut self, app: &mut AppState, old: &Arc<str>, new: &Arc<str>) {
        if old == new {
            return;
        }
        for set in &mut self.sets {
            if let Some(state) = set.inactive_overlays.arc_rm(old) {
                set.inactive_overlays.arc_set(new.clone(), state);
            }
            if let Some(state) = set.hidden_overlays.arc_rm(old) {
                set.hidden_overlays.arc_set(new.clone(), state);
            }
        }
        if let Some(state) = self.global_set.inactive_overlays.arc_rm(old) {
            self.global_set
                .inactive_overlays
                .arc_set(new.clone(), state);
        }
        if let Some(state) = self.global_set.hidden_overlays.arc_rm(old) {
            self.global_set.hidden_overlays.arc_set(new.clone(), state);
        }
        if let Some(attrs) = app.session.config.attribs.arc_rm(old) {
            app.session.config.attribs.arc_set(new.clone(), attrs);
        }
        for set in &mut app.session.config.sets {
            if let Some(state) = set.overlays.remove(old.as_ref()) {
                set.overlays.insert(new.clone(), state);
            }
            if let Some(state) = set.hidden_overlays.remove(old.as_ref()) {
                set.hidden_overlays.insert(new.clone(), state);
            }
        }
    }

    fn clear_window_state(&mut self, app: &mut AppState, name: &str) {
        for set in &mut self.sets {
            set.inactive_overlays.arc_rm(name);
            set.hidden_overlays.arc_rm(name);
        }
        self.global_set.inactive_overlays.arc_rm(name);
        self.global_set.hidden_overlays.arc_rm(name);
        app.session.config.attribs.arc_rm(name);
        for set in &mut app.session.config.sets {
            set.overlays.remove(name);
            set.hidden_overlays.remove(name);
        }
    }

    pub fn persist_layout(&mut self, app: &mut AppState) {
        app.session.config.spawn_overlays.clear();
        app.session.config.sets.clear();
        app.session.config.sets.reserve(self.sets.len());
        app.session.config.last_set = self.restore_set as _;

        // only safe to save when current_set is None
        let restore_after = if self.current_set.is_some() {
            self.switch_to_set(app, None, true);
            true
        } else {
            false
        };

        for set in &self.sets {
            let mut overlays: HashMap<_, _> = set
                .overlays
                .iter()
                .filter_map(|(k, v)| {
                    let o = self.overlays.get(k)?;
                    if !o.config.can_persist() {
                        return None;
                    }
                    let n = o.config.name.clone();
                    Some((n, v.clone()))
                })
                .collect();

            // overlays that we haven't seen since startup (e.g. wayvr apps)
            for (k, o) in &set.inactive_overlays {
                if !overlays.contains_key(k) {
                    overlays.insert(k.clone(), o.clone());
                }
            }

            let hidden_overlays: HashMap<_, _> = set
                .hidden_overlays
                .iter()
                .filter(|(k, _)| !overlays.contains_key(k.as_ref()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            let serialized = SerializedWindowSet {
                name: set.name.clone(),
                overlays,
                hidden_overlays,
            };
            app.session.config.sets.push(serialized);
        }

        for o in self.overlays.values() {
            if matches!(o.config.category, OverlayCategory::Passthru) {
                app.session
                    .config
                    .spawn_overlays
                    .push(o.config.name.clone());
            }
        }

        // serialize global set into `sets` with key GLOBAL_SET
        // overlays: active states + inactive states; hidden_overlays: explicitly toggled off
        let mut global_overlays: HashMap<_, _> =
            self.global_set.inactive_overlays.iter().cloned().collect();
        for o in self.overlays.values() {
            if o.config.global
                && let Some(state) = &o.config.active_state
                && o.config.can_persist()
            {
                global_overlays.insert(o.config.name.clone(), state.clone());
            }
        }
        let global_hidden: HashMap<_, _> = self
            .global_set
            .hidden_overlays
            .iter()
            .filter(|(k, _)| !global_overlays.contains_key(k.as_ref()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        app.session.config.sets.push(SerializedWindowSet {
            name: GLOBAL_SET.into(),
            overlays: global_overlays,
            hidden_overlays: global_hidden,
        });

        // BackendAttrib
        for o in self.overlays.values() {
            let attrs: Vec<_> = SAVED_ATTRIBS
                .iter()
                .filter_map(|a| o.config.backend.get_attrib(*a))
                .filter(|val| !val.is_default())
                .collect();
            if !attrs.is_empty() && o.config.can_persist() {
                app.session
                    .config
                    .attribs
                    .arc_set(o.config.name.clone(), attrs);
            }
        }

        if restore_after {
            self.switch_to_set(app, Some(self.restore_set), true);
        }
    }

    pub fn restore_layout(&mut self, app: &mut AppState) {
        if app.session.config.sets.is_empty() {
            // keep defaults
            return;
        }

        // floating transforms in older states are relative to hmd, not anchor
        if app.session.config.state_version < 1 {
            let clear_legacy_floating = |state: &mut OverlayWindowState| {
                if matches!(state.positioning, Positioning::Floating) {
                    state.saved_transform = None;
                }
            };

            for set in &mut app.session.config.sets {
                for state in set
                    .overlays
                    .values_mut()
                    .chain(set.hidden_overlays.values_mut())
                {
                    clear_legacy_floating(state);
                }
            }
            for state in app.session.config.global_set.values_mut() {
                clear_legacy_floating(state);
            }
            app.session.config.state_version = 1;
        }

        // only safe to load when current_set is None
        if self.current_set.is_some() {
            self.switch_to_set(app, None, false);
        }

        self.sets.clear();
        self.sets.reserve(app.session.config.sets.len());

        for (i, s) in app.session.config.sets.iter().enumerate() {
            if s.name.as_ref() == GLOBAL_SET {
                continue;
            }

            let mut overlays = SecondaryMap::new();
            let mut inactive_overlays = AStrMap::new();

            for (name, o) in &s.overlays {
                if let Some(id) = self.lookup(name) {
                    log::debug!("set {i}: loaded state for {name}");
                    overlays.insert(id, o.clone());
                } else {
                    log::debug!(
                        "set {i} has saved state for {name} which doesn't exist. will apply state once added."
                    );
                    inactive_overlays.arc_set(name.clone(), o.clone());
                }
            }

            let hidden_overlays: AStrMap<_> = s
                .hidden_overlays
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            self.sets.push(OverlayWindowSet {
                name: s.name.clone(),
                overlays,
                inactive_overlays,
                hidden_overlays,
            });
        }

        // global overlays: prefer `sets` with key GLOBAL_SET, fall back to legacy `global_set`
        if let Some(global_s) = app
            .session
            .config
            .sets
            .iter()
            .find(|s| s.name.as_ref() == GLOBAL_SET)
        {
            let global_s = global_s.clone();
            let mut overlays = SecondaryMap::new();
            let mut inactive_overlays = AStrMap::new();

            for (name, o) in &global_s.overlays {
                if let Some(id) = self.lookup(name) {
                    log::debug!("global set: loaded state for {name}");
                    overlays.insert(id, o.clone());
                    if let Some(ov) = self.mut_by_id(id)
                        && ov.config.active_state.is_some()
                    {
                        ov.config.global = true;
                        ov.config.active_state = Some(o.clone());
                        ov.config.reset(app, false);
                    }
                } else {
                    log::debug!(
                        "global set has saved state for {name} which doesn't exist. will apply state once added."
                    );
                    inactive_overlays.arc_set(name.clone(), o.clone());
                }
            }

            let hidden_overlays: AStrMap<_> = global_s
                .hidden_overlays
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            self.global_set.overlays = overlays;
            self.global_set.inactive_overlays = inactive_overlays;
            self.global_set.hidden_overlays = hidden_overlays;
        } else {
            for (name, mut ows) in app.session.config.global_set.clone() {
                // fix angle_fade missing on watch if loading older state
                if name.as_ref() == WATCH_NAME {
                    ows.angle_fade = true;
                }

                if let Some(oid) = self.lookup(&name)
                    && let Some(o) = self.mut_by_id(oid)
                    && o.config.active_state.is_some()
                {
                    o.config.global = true;
                    o.config.active_state = Some(ows);
                    o.config.reset(app, false);
                    log::debug!("global set: loaded state for {name}");
                } else {
                    log::debug!(
                        "global set has saved state for {name} which doesn't exist or is inactive. will apply state once added."
                    );
                    self.global_set.inactive_overlays.arc_set(name, ows);
                }
            }
        }

        for (name, attribs) in &app.session.config.attribs.clone() {
            let Some(oid) = self.lookup(name) else {
                continue;
            };
            let Some(o) = self.mut_by_id(oid) else {
                continue;
            };

            for value in attribs {
                o.config.backend.set_attrib(app, value.clone());
            }
        }

        self.restore_set = (app.session.config.last_set as usize).min(self.sets.len() - 1);
    }

    pub const fn get_edit_mode(&self) -> bool {
        self.edit_mode
    }

    pub const fn get_current_set(&self) -> Option<usize> {
        self.current_set
    }

    pub const fn get_total_sets(&self) -> usize {
        self.sets.len()
    }

    pub fn list_overlays(&self, visible: bool, hidden: bool) -> Vec<String> {
        let current = self
            .current_set
            .unwrap_or(self.restore_set)
            .min(self.sets.len() - 1);
        let mut names = Vec::new();

        for (id, o) in &self.overlays {
            let active = o.config.is_active();

            // non-global overlays saved in another set belong to that set
            if !o.config.global
                && self
                    .sets
                    .iter()
                    .enumerate()
                    .any(|(i, set)| i != current && set.overlays.contains_key(id))
            {
                continue;
            }

            if (active && visible) || (!active && hidden) {
                names.push(o.config.name.to_string());
            }
        }

        names
    }

    pub fn set_edit_mode(&mut self, enabled: bool, app: &mut AppState) -> anyhow::Result<()> {
        let changed = enabled != self.edit_mode;
        self.edit_mode = enabled;

        if changed && let Some(watch) = self.mut_by_id(self.watch_id) {
            watch
                .config
                .active_state
                .iter_mut()
                .for_each(|f| f.grabbable = enabled);
            watch
                .config
                .backend
                .notify(app, OverlayEventData::EditModeChanged(enabled))?;
        }

        if !enabled {
            for o in self.overlays.values_mut() {
                self.wrappers.unwrap_edit_mode(&mut o.config, app)?;
            }

            if changed {
                self.persist_layout(app);
                if let Err(e) = save_state(&app.session.config) {
                    log::error!("Could not save state: {e:?}");
                }
            }
        }
        Ok(())
    }

    pub fn edit_overlay(&mut self, id: OverlayID, enabled: bool, app: &mut AppState) {
        if !self.edit_mode {
            return;
        }

        let Some(overlay) = self.overlays.get_mut(id) else {
            return;
        };

        if matches!(
            overlay.config.category,
            OverlayCategory::Internal | OverlayCategory::Dashboard
        ) {
            // watch, anchor, toast, dashboard
            return;
        }

        if enabled {
            self.wrappers
                .wrap_edit_mode(id, &mut overlay.config, app)
                .inspect_err(|e| log::error!("{e:?}"))
                .unwrap();
        } else {
            self.wrappers
                .unwrap_edit_mode(&mut overlay.config, app)
                .inspect_err(|e| log::error!("{e:?}"))
                .unwrap();
        }
    }

    pub fn id_by_selector(&self, selector: &OverlaySelector) -> Option<OverlayID> {
        match selector {
            OverlaySelector::Id(id) => Some(*id),
            OverlaySelector::Name(name) => self.lookup(name),
            _ => None,
        }
    }

    pub fn mut_by_selector(
        &mut self,
        selector: &OverlaySelector,
    ) -> Option<&mut OverlayWindowData<T>> {
        self.id_by_selector(selector)
            .and_then(|id| self.mut_by_id(id))
    }

    fn remove_by_selector(
        &mut self,
        selector: &OverlaySelector,
        app: &mut AppState,
    ) -> Option<OverlayWindowData<T>> {
        let id = match selector {
            OverlaySelector::Id(id) => *id,
            OverlaySelector::Name(name) => self.lookup(name)?,
            _ => return None,
        };

        let ret_val = self.overlays.remove(id);
        let internal = ret_val.as_ref().is_some_and(|o| {
            matches!(
                o.config.category,
                OverlayCategory::Internal | OverlayCategory::Keyboard | OverlayCategory::Dashboard
            )
        });

        if !internal && let Err(e) = self.overlays_changed(app) {
            log::error!("Error while removing overlay: {e:?}");
        }

        ret_val
    }

    pub fn mut_by_id(&mut self, id: OverlayID) -> Option<&mut OverlayWindowData<T>> {
        self.overlays.get_mut(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (OverlayID, &'_ OverlayWindowData<T>)> {
        self.overlays.iter()
    }

    #[allow(dead_code)]
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (OverlayID, &'_ mut OverlayWindowData<T>)> {
        self.overlays.iter_mut()
    }

    pub fn values(&self) -> impl Iterator<Item = &'_ OverlayWindowData<T>> {
        self.overlays.values()
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &'_ mut OverlayWindowData<T>> {
        self.overlays.values_mut()
    }

    pub fn tick(&mut self, app: &mut AppState) {
        let mut expired = Vec::new();
        for (id, overlay) in &mut self.overlays {
            if overlay.config.tick(app) {
                expired.push(id);
            }
        }

        for id in expired {
            app.tasks
                .enqueue(TaskType::Overlay(OverlayTask::DropExpired(id)));
        }
    }

    pub fn lookup(&self, name: &str) -> Option<OverlayID> {
        self.overlays
            .iter()
            .find(|(_, v)| v.config.name.as_ref() == name)
            .map(|(k, _)| k)
    }

    pub fn add(&mut self, overlay: OverlayWindowData<T>, app: &mut AppState) -> OverlayID {
        self.add_with_spawn_pos(overlay, app, SpawnPos::Fixed)
    }

    fn add_with_spawn_pos(
        &mut self,
        mut overlay: OverlayWindowData<T>,
        app: &mut AppState,
        spawn_pos: SpawnPos,
    ) -> OverlayID {
        while self.lookup(&overlay.config.name).is_some() {
            log::error!(
                "An overlay with name {} already exists. Deduplicating, but things may break!",
                overlay.config.name
            );
            overlay.config.name = format!("{}_2", overlay.config.name).into();
            if overlay.config.category == OverlayCategory::WayVR {
                overlay.config.persistent = false;
            }
        }

        let name = overlay.config.name.clone();
        let restore = overlay.config.can_persist() && overlay.config.restore_on_spawn;
        let global = overlay.config.global;
        let internal = matches!(overlay.config.category, OverlayCategory::Internal);
        let show_on_spawn = overlay.config.show_on_spawn;

        if show_on_spawn && !global {
            self.activate_first_set_if_hidden(app);
        }

        let oid = self.overlays.insert(overlay);
        let mut shown = false;

        if !global {
            for (i, set) in self.sets.iter_mut().enumerate() {
                if !restore {
                    // Explicitly new session window: replace any old slot instead of
                    // accidentally restoring it on a later relaunch.
                    if self.overlays[oid].config.can_persist() {
                        set.inactive_overlays.arc_rm(&name);
                    }
                    continue;
                }
                let Some(state) = set.inactive_overlays.arc_rm(&name) else {
                    continue;
                };
                if self.current_set == Some(i) {
                    let o = &mut self.overlays[oid];
                    o.config.active_state = Some(state);
                    o.config.reset(app, false);
                    shown = true;
                    log::debug!("loaded state for {name} to active set!");
                } else {
                    set.overlays.insert(oid, state);
                    log::debug!("loaded state for {name} to set {i}");
                }
            }
        } else if restore && let Some(state) = self.global_set.inactive_overlays.arc_rm(&name) {
            let o = &mut self.overlays[oid];
            o.config.active_state = Some(state);
            o.config.reset(app, false);
            shown = true;
            log::debug!("loaded state for {name} from global_set!");
        }

        let saved_attribs = if restore {
            app.session.config.attribs.arc_get(&name).cloned()
        } else {
            None
        };
        if let Some(attribs) = saved_attribs {
            for value in attribs {
                self.overlays[oid].config.backend.set_attrib(app, value);
            }
        }

        self.overlays[oid]
            .config
            .backend
            .notify(app, OverlayEventData::IdAssigned(oid))
            .unwrap(); // IdAssigned not expected to fail

        if !shown && show_on_spawn {
            log::debug!("activating {name} due to show_on_spawn");
            self.overlays[oid]
                .config
                .activate(app, !spawn_pos.is_fixed_no_realign());
            self.apply_spawn_pos(app, oid, spawn_pos);
        }
        if !internal && let Err(e) = self.overlays_changed(app) {
            log::error!("Error while adding overlay: {e:?}");
        }
        if !internal && let Err(e) = self.visible_overlays_changed(app) {
            log::error!("Error while adding overlay: {e:?}");
        }
        oid
    }

    fn apply_spawn_pos(&mut self, app: &mut AppState, oid: OverlayID, spawn_pos: SpawnPos) {
        match spawn_pos {
            SpawnPos::Fixed | SpawnPos::FixedNoRealign => {}
            SpawnPos::Spread => {
                let Some(parent_id) = self.spread_parent_for(oid) else {
                    return;
                };
                let parent = OverlaySelector::Id(parent_id);
                let _ = self.offset_spawn_from_parent(app, oid, &parent, false);
            }
            SpawnPos::Parent(parent) => {
                let _ = self.offset_spawn_from_parent(app, oid, &parent, true);
            }
            SpawnPos::WlDefault(window, fallback_pid) => {
                let Some((parent, has_app_id)) = app.wvr_server.as_ref().and_then(|wvr| {
                    wvr.wm.windows.get(window).map(|w| {
                        (
                            w.parent.and_then(|p| wvr.get_overlay_id(p)),
                            w.app_id.is_some(),
                        )
                    })
                }) else {
                    return;
                };

                let parent_id = parent.or_else(|| {
                    if has_app_id {
                        None
                    } else {
                        // legacy pid-based matching
                        fallback_pid.filter(|candidate| *candidate != oid)
                    }
                });
                if let Some(parent_id) = parent_id
                    && self
                        .offset_spawn_from_parent(app, oid, &OverlaySelector::Id(parent_id), false)
                        .is_some()
                {
                    return;
                }
                if let Some(parent_id) = self.spread_parent_for(oid) {
                    let parent = OverlaySelector::Id(parent_id);
                    let _ = self.offset_spawn_from_parent(app, oid, &parent, false);
                }
            }
        }
    }

    // TODO: this just uses the last spawned overlay as parent, can probably do better?
    fn spread_parent_for(&self, oid: OverlayID) -> Option<OverlayID> {
        self.overlays
            .iter()
            .filter(|(id, overlay)| {
                *id != oid
                    && overlay.config.active_state.is_some()
                    && matches!(
                        overlay.config.category,
                        OverlayCategory::Panel | OverlayCategory::WayVR | OverlayCategory::Screen
                    )
            })
            .max_by_key(|(_, overlay)| overlay.birthframe)
            .map(|(id, _)| id)
    }

    fn offset_spawn_from_parent(
        &mut self,
        app: &mut AppState,
        oid: OverlayID,
        parent: &OverlaySelector,
        inherit_scale: bool,
    ) -> Option<()> {
        let parent_id = self.id_by_selector(parent)?;

        if parent_id == oid {
            return None;
        }

        let parent_transform = self
            .overlays
            .get(parent_id)?
            .config
            .active_state
            .as_ref()?
            .transform;

        let overlay = self.overlays.get_mut(oid)?;
        let state = overlay.config.active_state.as_mut()?;

        state.transform =
            spawn_transform_from_parent(&parent_transform, &app.input_state.hmd, inherit_scale);

        save_transform(state, app);
        overlay.config.dirty = true;

        Some(())
    }

    fn save_active_states(&mut self) {
        let Some(current_set) = self.current_set else {
            return;
        };

        let ws = &mut self.sets[current_set];
        for (id, data) in self.overlays.iter_mut().filter(|(_, d)| !d.config.global) {
            if let Some(state) = data.config.active_state.take() {
                log::debug!("{}: active_state → ws{}", data.config.name, current_set);
                ws.overlays.insert(id, state);
            }
        }
    }

    pub fn switch_or_toggle_set(&mut self, app: &mut AppState, set: usize) {
        let new_set = if self.current_set.iter().any(|cur| *cur == set) {
            None
        } else {
            Some(set)
        };

        self.switch_to_set(app, new_set, false);
    }

    pub fn switch_to_set(
        &mut self,
        app: &mut AppState,
        new_set: Option<usize>,
        keep_transforms: bool,
    ) {
        if new_set == self.current_set || new_set.is_some_and(|x| x >= self.sets.len()) {
            return;
        }

        self.save_active_states();

        if let Some(new_set) = new_set {
            if self.initialized && app.anchor == Affine3A::IDENTITY {
                self.reinit_anchor(app);
            }

            let mut num_overlays = 0;
            let ws = &mut self.sets[new_set];
            for (id, data) in self.overlays.iter_mut().filter(|(_, d)| !d.config.global) {
                if let Some(state) = ws.overlays.remove(id) {
                    log::debug!("{}: ws{} → active_state", data.config.name, new_set);
                    data.config.active_state = Some(state);
                    if !keep_transforms {
                        data.config.reset(app, false);
                    }
                    if !matches!(
                        data.config.category,
                        OverlayCategory::Internal
                            | OverlayCategory::Keyboard
                            | OverlayCategory::Dashboard
                    ) {
                        num_overlays += 1;
                    }
                }
            }
            ws.overlays.clear();
            self.restore_set = new_set;

            if !self.edit_mode && self.initialized && num_overlays < 1 {
                Toast::new(
                    ToastTopic::System,
                    Some(Translation::from_translation_key("TOAST.EMPTY_SET")),
                    Translation::from_translation_key("TOAST.LETS_ADD_OVERLAYS"),
                )
                .with_timeout(3.)
                .submit(app);
            }
        }
        self.current_set = new_set;

        if new_set.is_some() && self.initialized && !keep_transforms && !self.autostart_launched {
            self.autostart_launched = true;
            launch_autostart_apps(app);
        }

        for id in [self.watch_id, self.keyboard_id] {
            let _ = self.mut_by_id(id).context("Missing overlay").and_then(|o| {
                o.config
                    .backend
                    .notify(app, OverlayEventData::ActiveSetChanged(new_set))
            });

            let _ = self
                .visible_overlays_changed(app)
                .inspect_err(|e| log::error!("VisibleOverlaysChanged: {e:?}"));
        }
    }

    fn activate_first_set_if_hidden(&mut self, app: &mut AppState) -> bool {
        if self.current_set.is_some() || !self.initialized || self.sets.is_empty() {
            return false;
        }

        self.switch_to_set(app, Some(0), false);
        Toast::new(
            ToastTopic::System,
            None,
            Translation::from_translation_key("TOAST.NO_ACTIVE_SET"),
        )
        .with_timeout(5.)
        .submit(app);
        true
    }

    fn reinit_anchor(&self, app: &mut AppState) {
        let hmd = app.input_state.hmd;
        let scale = scalar_scale(&hmd);
        let mut z_axis = hmd.z_axis;
        z_axis.y = 0.0;
        let z_axis = if z_axis.length_squared() > f32::EPSILON {
            z_axis.normalize()
        } else {
            Vec3A::Z
        };
        let x_axis = Vec3A::Y.cross(z_axis).normalize();

        // with this transform, snap_upright will always take its snapping path
        let upright_hmd = snap_upright(
            Affine3A::from_cols(
                x_axis * scale,
                Vec3A::Y * scale,
                z_axis * scale,
                hmd.translation,
            ),
            Vec3A::Y,
        );

        app.anchor = upright_hmd * self.anchor_local;
        app.anchor.translation.y = hmd.translation.y;
    }

    pub fn show_hide(&mut self, app: &mut AppState) {
        if self.current_set.is_none() {
            let hmd = snap_upright(app.input_state.hmd, Vec3A::Y);
            app.anchor = hmd * self.anchor_local;

            self.switch_to_set(app, Some(self.restore_set), false);
        } else {
            self.switch_to_set(app, None, false);
        }

        let _ = self
            .visible_overlays_changed(app)
            .inspect_err(|e| log::error!("VisibleOverlaysChanged: {e:?}"));
    }

    #[allow(clippy::unnecessary_wraps)]
    fn overlays_changed(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        let mut meta = Vec::with_capacity(self.overlays.len());
        for (id, data) in &self.overlays {
            if matches!(data.config.category, OverlayCategory::Internal) {
                continue;
            }
            let icon = if let Some(BackendAttribValue::Icon(icon)) =
                data.config.backend.get_attrib(BackendAttrib::Icon)
            {
                Some(icon)
            } else {
                None
            };

            meta.push(OverlayMeta {
                id,
                name: data.config.name.clone(),
                title: data.config.title.clone(),
                category: data.config.category,
                visible: data.config.is_active(),
                icon,
            });
        }

        let meta: Rc<[OverlayMeta]> = meta.into();
        for id in [self.watch_id, self.keyboard_id] {
            let _ = self.mut_by_id(id).context("Missing overlay").and_then(|o| {
                o.config
                    .backend
                    .notify(app, OverlayEventData::OverlaysChanged(meta.clone()))
            });
        }

        Ok(())
    }

    #[allow(clippy::unnecessary_wraps)]
    fn visible_overlays_changed(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        let mut vis = Vec::with_capacity(self.overlays.len());

        for (id, data) in &self.overlays {
            if data.config.active_state.is_none()
                || matches!(data.config.category, OverlayCategory::Internal)
            {
                continue;
            }
            vis.push(id);
        }

        let vis: Rc<[OverlayID]> = vis.into();
        for id in [self.watch_id, self.keyboard_id] {
            let _ = self.mut_by_id(id).context("Missing overlay").and_then(|o| {
                o.config
                    .backend
                    .notify(app, OverlayEventData::VisibleOverlaysChanged(vis.clone()))
            });
        }

        Ok(())
    }

    fn sets_changed(&mut self, app: &mut AppState) {
        let len = self.sets.len();
        for id in [self.watch_id, self.keyboard_id] {
            if let Some(o) = self.mut_by_id(id) {
                let _ = o
                    .config
                    .backend
                    .notify(app, OverlayEventData::NumSetsChanged(len))
                    .log_err("Could not notify NumSetsChanged");
            }
        }
    }

    #[allow(clippy::unnecessary_wraps)]
    pub fn devices_changed(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        if let Some(watch) = self.mut_by_id(self.watch_id) {
            let _ = watch
                .config
                .backend
                .notify(app, OverlayEventData::DevicesChanged);
        }

        Ok(())
    }
}
