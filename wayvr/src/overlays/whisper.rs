use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use glam::Affine3A;
use wgui::{
    animation::{Animation, AnimationDuration, AnimationEasing},
    color::WguiColor,
    components::button::{ButtonClickEvent, ComponentButton},
    drawing::Color,
    event::{CallbackDataCommon, EventCallback, StyleSetRequest},
    i18n::Translation,
    layout::{LayoutTask, WidgetID},
    log::LogErr,
    parser::{AttribPair, Fetchable},
    taffy,
    widget::{EventResult, label::WidgetLabel, rectangle::WidgetRectangle},
    windowing::context_menu::{self, Blueprint, OpenParams},
};
use wlx_common::{
    config::SttProviderKind,
    overlays::{BackendAttrib, BackendAttribValue, ToastTopic},
    windowing::OverlayWindowState,
};

#[cfg(any(feature = "wayland", feature = "x11"))]
use crate::subsystem::clipboard;
use crate::{
    backend::task::{OverlayTask, TaskType, ToggleMode},
    gui::{
        panel::{
            GuiPanel, NewGuiPanelParams, OnCustomAttribFunc,
            button::{BUTTON_EVENT_SUFFIX, BUTTON_EVENTS},
        },
        timer::GuiTimer,
    },
    overlays::toast::Toast,
    state::AppState,
    subsystem::{
        clipboard::ClipboardProvider,
        hid::VirtualKey,
        input::InputFocus,
        stt::{PttProgress, SttSession, WHISPER_LANGUAGES},
        web_api_stt::WebApiStt,
    },
    windowing::{
        OverlaySelector,
        window::{OverlayCategory, OverlayWindowConfig},
    },
};
#[cfg(any(feature = "wayland", feature = "x11"))]
use wlx_common::DesktopBackend;
#[cfg(feature = "whisper")]
use {crate::subsystem::whisper_stt::WhisperStt, wlx_common::data_dir};

const WHISPER_NAME: &str = "whisper";
const MAX_RECENT_LANGUAGES: usize = 4;

struct LanguageMenuState {
    current: Rc<str>,
    recent: Vec<Rc<str>>,
}

impl LanguageMenuState {
    fn new(recent: Vec<Rc<str>>) -> Self {
        let current = recent.first().cloned().unwrap_or_default();
        Self { current, recent }
    }

    fn language(&self) -> Option<String> {
        (!self.current.is_empty()).then(|| self.current.to_string())
    }

    fn set(&mut self, code: Rc<str>) -> Vec<Arc<str>> {
        self.current = code.clone();

        self.recent.retain(|c| c != &code);
        self.recent.insert(0, code);
        self.recent.truncate(MAX_RECENT_LANGUAGES);

        self.recent.iter().map(|c| Arc::from(c.as_ref())).collect()
    }
}

fn whisper_language_translation(code: &str) -> Translation {
    if code.is_empty() {
        Translation::from_translation_key("WHISPER.AUTO")
    } else {
        let name = WHISPER_LANGUAGES
            .iter()
            .find(|(c, _)| *c == code)
            .map_or(code, |(_, name)| *name);

        Translation::from_raw_text(name.to_string())
    }
}

fn whisper_language_code_translation(code: &str) -> Translation {
    if code.is_empty() {
        Translation::from_translation_key("WHISPER.AUTO")
    } else {
        Translation::from_raw_text(code.to_uppercase())
    }
}

fn whisper_language_cell(code: &str) -> context_menu::Cell {
    context_menu::Cell::Button(context_menu::Button {
        title: whisper_language_translation(code),
        attribs: vec![AttribPair {
            attrib: Rc::from("_release"),
            value: Rc::from(format!("::WhisperSetLanguage {code}")),
        }],
        ..Default::default()
    })
}

fn whisper_language_cells(lang: &LanguageMenuState) -> Vec<context_menu::Cell> {
    let mut cells = vec![whisper_language_cell("")];

    let recents: Vec<&str> = lang
        .recent
        .iter()
        .map(AsRef::as_ref)
        .filter(|code| !code.is_empty())
        .collect();

    for code in &recents {
        cells.push(whisper_language_cell(code));
    }

    if !recents.is_empty() {
        cells.push(context_menu::Cell::Separator);
    }

    let mut rest: Vec<&(&str, &str)> = WHISPER_LANGUAGES
        .iter()
        .filter(|(code, _)| !recents.contains(code))
        .collect();

    rest.sort_by(|a, b| a.1.cmp(b.1));

    for (code, _) in rest {
        cells.push(whisper_language_cell(code));
    }

    cells
}

struct WhisperState {
    clipboard_provider: Option<Box<dyn ClipboardProvider>>,
    last_transcription: Option<Rc<str>>,
    id_rect_vu_meter: WidgetID,
    id_label_progress: WidgetID,
    btn_language: Option<Rc<ComponentButton>>,
    lang_state: Rc<RefCell<LanguageMenuState>>,
}

impl WhisperState {
    fn set_clipboard_text(&mut self, app: &mut AppState) -> bool {
        let Some(text) = self.last_transcription.as_ref() else {
            return false;
        };

        match app.hid_provider.get_input_focus() {
            InputFocus::WayVR => {
                if let Some(wvr) = app.wvr_server.as_mut() {
                    wvr.set_clipboard(text);
                    return true;
                }
            }
            InputFocus::PhysicalScreen => {
                if let Some(clip) = self.clipboard_provider.as_mut() {
                    clip.set_clipboard_utf8(text);
                    return true;
                }
            }
        }
        false
    }

    fn set_language(&mut self, common: &mut CallbackDataCommon, app: &mut AppState, code: Rc<str>) {
        app.session.config.whisper_recent_languages =
            self.lang_state.borrow_mut().set(code.clone());

        app.session.config_dirty = true;

        if let Some(stt) = app.stt.as_mut() {
            stt.set_language((!code.is_empty()).then(|| code.to_string()));
        }

        if let Some(button) = self.btn_language.as_ref() {
            button.set_text(common, whisper_language_code_translation(&code));
        }
    }
}

fn start_progress_state(
    common: &mut CallbackDataCommon,
    state: &WhisperState,
    progress_rx: std::sync::mpsc::Receiver<PttProgress>,
) {
    struct S {
        sent_samples: u32,
        processed_samples: u32,
    }

    // TODO: animation user data?
    let st = Rc::new(RefCell::new(S {
        sent_samples: 0,
        processed_samples: 0,
    }));

    let id_rect_vu_meter = state.id_rect_vu_meter;
    let id_label_progress = state.id_label_progress;

    Animation::new_ex(
        id_rect_vu_meter, /* any tbh */
        0,
        AnimationDuration::SecondsFixed(120.0),
        AnimationEasing::Linear,
        Box::new(move |common, data| {
            let rect_vu_meter = data.obj.cast_mut::<WidgetRectangle>().unwrap();
            let mut st = st.borrow_mut();
            let mut update_text = false;

            common.alterables.mark_redraw();

            while let Ok(msg) = progress_rx.try_recv() {
                match msg {
                    PttProgress::VuVolume(volume) => {
                        common.alterables.set_widget_visible(id_rect_vu_meter, true);
                        let color = if volume < 0.90 {
                            Color::new(0.0, 1.0, 0.0, 1.0) // ok (green)
                        } else if volume < 0.98 {
                            Color::new(1.0, 1.0, 0.0, 1.0) // almost clipping (yellow)
                        } else {
                            Color::new(1.0, 0.0, 0.0, 1.0) // clipping (red)
                        };

                        rect_vu_meter.set_color(common, WguiColor::Raw(color));

                        common.alterables.set_style(
                            id_rect_vu_meter,
                            StyleSetRequest::Width(taffy::prelude::percent(volume.sqrt())),
                        );
                    }
                    PttProgress::SentSamples(count) => {
                        st.sent_samples = count;
                        update_text = true;
                    }
                    PttProgress::ProcessedSamples(count) => {
                        st.processed_samples = count;
                        update_text = true;
                    }
                }
            }

            if update_text
                && let Some(mut label) = common
                    .state
                    .widgets
                    .get_as::<WidgetLabel>(id_label_progress)
            {
                common
                    .alterables
                    .set_widget_visible(id_label_progress, true);
                label.set_text(
                    common,
                    Translation::from_raw_text(format!(
                        "{}%",
                        ((st.processed_samples as f32 / st.sent_samples as f32) * 100.0).round()
                            as i32
                    )),
                );
            }
        }),
    )
    .submit(common.alterables);
}

fn reset_progress_state(common: &mut CallbackDataCommon, state: &WhisperState) {
    common
        .alterables
        .set_widget_visible(state.id_rect_vu_meter, false);
    common
        .alterables
        .set_widget_visible(state.id_label_progress, false);

    common
        .alterables
        .tasks
        .push(LayoutTask::StopAnimation(state.id_rect_vu_meter, 0));
}

pub fn create_whisper(app: &mut AppState) -> anyhow::Result<OverlayWindowConfig> {
    let clipboard_provider: Option<Box<dyn ClipboardProvider>> = match app.feats.desktop_backend {
        #[cfg(feature = "wayland")]
        DesktopBackend::Wayland => clipboard::wl::Provider::new()
            .log_err("Could not create Wayland clipboard provider")
            .ok()
            .map(|p| Box::new(p) as Box<dyn ClipboardProvider>),
        #[cfg(feature = "x11")]
        DesktopBackend::X11 => clipboard::x11::Provider::new()
            .log_err("Could not create X11 clipboard provider")
            .ok()
            .map(|p| Box::new(p) as Box<dyn ClipboardProvider>),
        _ => None,
    };

    let state = WhisperState {
        clipboard_provider,
        last_transcription: None,
        id_rect_vu_meter: Default::default(),
        id_label_progress: Default::default(),
        btn_language: None,
        lang_state: Rc::new(RefCell::new(LanguageMenuState::new(
            app.session
                .config
                .whisper_recent_languages
                .iter()
                .map(|s| Rc::from(s.as_ref()))
                .collect(),
        ))),
    };
    let xml = "gui/whisper.xml";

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

                let callback: EventCallback<AppState, WhisperState> = match command {
                    "::WhisperTranscribeStart" => Box::new(move |common, data, app, state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        if app.stt.is_none() {
                            let language = state.lang_state.borrow().language();
                            let config = &app.session.config;
                            let result = match config.stt_provider {
                                SttProviderKind::WebApiStt => config
                                    .stt_provider_url
                                    .as_deref()
                                    .filter(|url| !url.is_empty())
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("No STT API endpoint configured")
                                    })
                                    .and_then(|url| {
                                        WebApiStt::new(
                                            url,
                                            config.stt_provider_key.as_deref(),
                                            config
                                                .stt_provider_model
                                                .as_deref()
                                                .unwrap_or("whisper-1"),
                                        )
                                        .map(|backend| SttSession::new(backend, language))
                                    }),
                                SttProviderKind::WhisperStt => {
                                    #[cfg(feature = "whisper")]
                                    {
                                        let model_path = data_dir::get_path("whisper")
                                            .join(config.whisper_model.as_ref());
                                        if !model_path.is_file() {
                                            Toast::new(
                                                ToastTopic::System,
                                                Some(Translation::from_translation_key(
                                                    "WHISPER.MODEL_NOT_DOWNLOADED",
                                                )),
                                                Translation::from_translation_key(
                                                    "WHISPER.DOWNLOAD_GUIDANCE",
                                                ),
                                            )
                                            .with_timeout(5.)
                                            .with_sound(true)
                                            .submit(app);
                                            return Ok(EventResult::Consumed);
                                        }
                                        WhisperStt::new(model_path, config.whisper_gpu)
                                            .map(|backend| SttSession::new(backend, language))
                                    }
                                    #[cfg(not(feature = "whisper"))]
                                    {
                                        Err(anyhow::anyhow!("Whisper support is not compiled in"))
                                    }
                                }
                            };

                            match result.log_err("Error while starting STT engine") {
                                Ok(stt) => app.stt = Some(stt),
                                Err(e) => {
                                    Toast::new(
                                        ToastTopic::System,
                                        Some(Translation::from_translation_key(
                                            "WHISPER.INIT_ERROR",
                                        )),
                                        Translation::from_raw_text(e.to_string()),
                                    )
                                    .with_timeout(5.)
                                    .with_sound(true)
                                    .submit(app);
                                    return Ok(EventResult::Consumed);
                                }
                            }
                        }

                        match app.stt.as_mut().unwrap().ptt_start() {
                            Ok(progress_rx) => {
                                start_progress_state(common, state, progress_rx);
                            }
                            Err(e) => {
                                log::error!("Could not start STT: {e}");
                                Toast::new(
                                    ToastTopic::System,
                                    None,
                                    Translation::from_raw_text(e.to_string()),
                                )
                                .with_timeout(5.)
                                .with_sound(true)
                                .submit(app);
                            }
                        }

                        Ok(EventResult::Consumed)
                    }),
                    "::WhisperTranscribeStop" => Box::new(move |_common, data, app, _state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        if let Some(stt) = app.stt.as_mut() {
                            let _ = stt.ptt_end().log_err("Could not stop STT");
                        }

                        Ok(EventResult::Consumed)
                    }),
                    "::WhisperPaste" => Box::new(move |_common, data, app, state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        state.set_clipboard_text(app);

                        Ok(EventResult::Consumed)
                    }),
                    "::WhisperPasteAndGo" => Box::new(move |_common, data, app, state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        if state.set_clipboard_text(app) {
                            // send ctrl-v
                            app.hid_provider.send_key_routed(
                                app.wvr_server.as_mut(),
                                VirtualKey::RCtrl,
                                true,
                            );
                            app.hid_provider.send_key_routed(
                                app.wvr_server.as_mut(),
                                VirtualKey::V,
                                true,
                            );
                            app.hid_provider.send_key_routed(
                                app.wvr_server.as_mut(),
                                VirtualKey::V,
                                false,
                            );
                            app.hid_provider.send_key_routed(
                                app.wvr_server.as_mut(),
                                VirtualKey::RCtrl,
                                false,
                            );
                        }

                        Ok(EventResult::Consumed)
                    }),
                    #[cfg(feature = "osc")]
                    "::WhisperSendOSC" => Box::new(move |_common, data, app, state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        if let Some(text) = state.last_transcription.as_ref()
                            && let Some(osc) = app.osc_sender.as_mut()
                        {
                            use rosc::OscType;

                            let _ = osc
                                .send_message(
                                    "/chatbox/input".into(),
                                    vec![OscType::String(text.to_string()), OscType::Bool(true)],
                                )
                                .log_err("Could not send OSC message");
                        }

                        Ok(EventResult::Consumed)
                    }),
                    "::WhisperSetLanguage" => {
                        let code: Rc<str> = args.next().unwrap_or_default().into();
                        Box::new(move |common, data, app, state| {
                            if !test_button(data) || !test_duration(&button, app) {
                                return Ok(EventResult::Pass);
                            }

                            state.set_language(common, app, code.clone());

                            Ok(EventResult::Consumed)
                        })
                    }
                    "::WhisperUnloadAndClose" => Box::new(move |_common, data, app, _state| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.stt = None;
                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                                OverlaySelector::Name(WHISPER_NAME.into()),
                                ToggleMode::EnsureOff,
                            )));

                        Ok(EventResult::Consumed)
                    }),
                    _ => return,
                };

                let id = layout.add_event_listener(attribs.widget_id, *kind, callback);
                log::debug!("Registered {action} on {:?} as {id:?}", attribs.widget_id);
            }
        }
    });

    let params = NewGuiPanelParams {
        on_custom_attrib: Some(on_custom_attrib),
        ..Default::default()
    };

    let mut panel = GuiPanel::new_from_template(app, xml, state, params)?;
    panel.extra_attribs.insert(
        BackendAttrib::Icon,
        BackendAttribValue::Icon("@/icons/mic.svg".into()),
    );
    let id_label_transcription = panel.parser_state.get_widget_id("transcription")?;
    panel.state.id_label_progress = panel.parser_state.get_widget_id("label_progress")?;
    panel.state.id_rect_vu_meter = panel.parser_state.get_widget_id("rect_vu_meter")?;

    let btn_language = panel
        .parser_state
        .fetch_component_as::<ComponentButton>("btn_language")?;
    panel.state.btn_language = Some(btn_language.clone());

    let default_language = panel.state.lang_state.borrow().current.clone();
    if !default_language.is_empty() {
        let mut common = CallbackDataCommon {
            state: &panel.layout.state,
            alterables: &mut panel.layout.alterables,
        };
        btn_language.set_text(
            &mut common,
            whisper_language_code_translation(&default_language),
        );
    }

    let context_menu = panel.context_menu_handle();
    let context_menu_custom_attribs = panel.context_menu_custom_attribs();
    let lang_state = panel.state.lang_state.clone();

    btn_language.on_click(Rc::new(move |_common, e: ButtonClickEvent| {
        let cells = whisper_language_cells(&lang_state.borrow());
        context_menu.borrow_mut().open(OpenParams {
            on_custom_attribs: Some(context_menu_custom_attribs.clone()),
            blueprint: Blueprint::Cells(cells.into()),
            position: context_menu::Position::Absolute(e.boundary.pos),
        });

        Ok(())
    }));

    #[cfg(not(feature = "osc"))]
    {
        use wgui::event::{CallbackDataCommon, StyleSetRequest};
        let osc_button = panel
            .parser_state
            .fetch_component_as::<ComponentButton>("btn_osc_send")?;
        let common = CallbackDataCommon {
            state: &panel.layout.state,
            alterables: &mut panel.layout.alterables,
        };
        common.alterables.set_style(
            osc_button.get_rect(),
            StyleSetRequest::Display(wgui::taffy::Display::None),
        );
    }

    panel
        .timers
        .push(GuiTimer::new(Duration::from_millis(100), 0));

    let on_label_tick: EventCallback<AppState, WhisperState> =
        Box::new(move |common, data, app, state| {
            if let Some(stt) = app.stt.as_mut()
                && let Some(result) = stt.take_transcription()
            {
                reset_progress_state(common, state);

                match result {
                    Ok(text) if !text.is_empty() => {
                        let text: Rc<str> = text.into();
                        state.last_transcription = Some(text.clone());
                        let label = data.obj.get_as_mut::<WidgetLabel>().unwrap();
                        label.set_text(common, Translation::from_raw_text(text));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        log::error!("STT failed: {e}");
                        Toast::new(
                            ToastTopic::System,
                            None,
                            Translation::from_raw_text(e.to_string()),
                        )
                        .with_timeout(5.)
                        .with_sound(true)
                        .submit(app);
                    }
                }
            }
            Ok(EventResult::Pass)
        });

    panel.layout.add_event_listener(
        id_label_transcription,
        wgui::event::EventListenerKind::InternalStateChange,
        on_label_tick,
    );

    panel.update_layout(app)?;

    #[allow(clippy::unreadable_literal)]
    let transform = Affine3A::from_cols_array_2d(&[
        [0.49993715, -0.00020921684, -0.008030709],
        [-0.0021463279, 0.47818363, -0.14607349],
        [0.007741399, 0.1460891, 0.478121],
        [-0.021562248, -0.40786624, -0.3346647],
    ]);

    Ok(OverlayWindowConfig {
        name: WHISPER_NAME.into(),
        default_state: OverlayWindowState {
            interactable: true,
            grabbable: true,
            transform,
            positioning: app.session.config.default_positioning.into(),
            alpha: app.session.config.default_opacity,
            ..OverlayWindowState::default()
        },
        category: OverlayCategory::BuiltInPanel,
        ..OverlayWindowConfig::from_backend(Box::new(panel))
    })
}
