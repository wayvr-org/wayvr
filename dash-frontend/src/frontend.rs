use glam::Vec2;
use std::{path::PathBuf, process::Command, rc::Rc};
use strum::EnumCount;
use wgui::{
	assets::{AssetPathRef, AssetProvider},
	components::{ComponentTrait, button::ComponentButton},
	event::{CallbackDataCommon, StyleSetRequest},
	font_config::WguiFontConfig,
	globals::WguiGlobals,
	i18n::Translation,
	layout::{Layout, LayoutParams, LayoutTask, LayoutUpdateParams, LayoutUpdateResult, WidgetID},
	parser::{Fetchable, ParseDocumentParams, ParserState},
	renderer_vk::text::custom_glyph::CustomGlyphData,
	taffy::{self},
	task::Tasks,
	theme::WguiTheme,
	widget::{label::WidgetLabel, rectangle::WidgetRectangle, sprite::WidgetSprite},
	windowing::{
		context_menu::{self, ContextMenu},
		window::{WguiWindow, WguiWindowParams, WguiWindowParamsExtra, WguiWindowPlacement},
	},
};
use wlx_common::{
	async_executor::AsyncExecutor,
	audio,
	dash_interface::{BoxDashInterface, ConfigChangeKind, DashBackendTask, DashPlayspaceTask},
	locale::WayVRLangProvider,
	palette::load_palette,
	plugman::manager::{PluginName, PlugmanCommon, RegisterPluginParams},
	timestep::{self, Timestep},
};

use crate::{
	assets,
	tab::{
		Tab, TabType, apps::TabApps, donate::TabDonate, games::TabGames, home::TabHome, monado::TabMonado,
		settings::TabSettings, welcome::TabWelcome,
	},
	util::{
		is_exec_installed,
		popup_manager::{MountPopupOnceParams, PopupHolder, PopupManager, PopupManagerParams},
		toast_manager::ToastManager,
	},
	views::{self, ViewUpdateParams},
};

pub struct FrontendWidgets {
	id_rect_content: WidgetID,
	id_sprite_titlebar_icon: WidgetID,
	id_label_titlebar_title: WidgetID,
	id_tray_bar_parent: WidgetID,
}

pub type FrontendTasks = Tasks<FrontendTask>;

pub struct Frontend<T> {
	pub layout: Layout,
	pub globals: WguiGlobals,

	pub interface: BoxDashInterface<T>,

	// single-threaded async runtime executor
	pub executor: AsyncExecutor,

	state: ParserState,

	current_tab: Option<Box<dyn Tab<T>>>,
	side_buttons: Vec<(TabType, Rc<ComponentButton>)>,

	pub tasks: FrontendTasks,

	ticks: u32,

	widgets: FrontendWidgets,
	popup_manager: PopupManager,
	toast_manager: ToastManager,
	timestep: Timestep,
	sounds_to_play: Vec<SoundType>,
	context_menu_power: ContextMenu,

	window_audio_settings: WguiWindow,
	view_audio_settings: Option<views::audio_settings::View>,
	popup_dialog_box: PopupHolder<views::dialog_box::View>,
}

pub struct FrontendUpdateParams<'a, T> {
	pub data: &'a mut T,
	pub width: f32,
	pub height: f32,
	pub timestep_alpha: f32,
}

pub struct FrontendUpdateResult {
	pub layout_result: LayoutUpdateResult,
	pub sounds_to_play: Vec<SoundType>,
}

pub struct InitParams<'a, T> {
	pub interface: BoxDashInterface<T>,
	pub lang_provider: &'a WayVRLangProvider,
	pub show_welcome: bool,
	pub has_monado: bool,
	pub theme: Rc<WguiTheme>,
	pub color_palette: &'a str,
	pub executor: AsyncExecutor,
}

#[derive(Clone)]
pub enum SoundType {
	Startup,
	Launch,
	Save,
}

#[derive(Clone)]
pub enum FrontendTask {
	SetTab(TabType),
	RefreshBackground,
	MountPopupOnce(MountPopupOnceParams),
	RefreshPopupManager,
	ShowAudioSettings,
	ShowPowerSettings(WidgetID /* source widget */),
	UpdateAudioSettingsView,
	RecenterPlayspace,
	ResetSpaceDrag,
	PushToast(Translation),
	PlaySound(SoundType),
	OpenURL(Rc<str>),
	RunCommand(String /* program */, Vec<String> /* args */),
	HideDashboard,
	MarkTutorialGraduated,
	BackendTask(DashBackendTask),
	PluginSetEnabled(PluginName, bool),
}

impl<T: 'static> Frontend<T> {
	pub fn new(mut params: InitParams<T>, data: &mut T) -> anyhow::Result<Frontend<T>> {
		let mut assets = Box::new(assets::Asset {});

		let font_binary_bold = assets.load_from_path_gzip("Quicksand-Bold.ttf.gz")?;
		let font_binary_regular = assets.load_from_path_gzip("Quicksand-Regular.ttf.gz")?;
		let font_binary_light = assets.load_from_path_gzip("Quicksand-Light.ttf.gz")?;

		let palette = load_palette(params.color_palette);

		let globals = WguiGlobals::new(
			assets,
			params.lang_provider,
			&WguiFontConfig {
				binaries: vec![&font_binary_regular, &font_binary_bold, &font_binary_light],
				family_name_sans_serif: "Quicksand",
				family_name_serif: "Quicksand",
				family_name_monospace: "",
			},
			PathBuf::new(), //FIXME: pass from somewhere else
			palette,
		)?;

		let (mut layout, state) = wgui::parser::new_layout_from_assets(
			&globals,
			&ParseDocumentParams::builtin("gui/dashboard.xml"),
			LayoutParams {
				resize_to_parent: true,
				theme: params.theme,
			},
		)?;

		let id_popup_manager = state.get_widget_id("popup_manager")?;

		let popup_manager = PopupManager::new(PopupManagerParams {
			parent_id: id_popup_manager,
		});

		let toast_manager = ToastManager::new();

		let tasks = FrontendTasks::new();

		let init_tab = if params.show_welcome {
			TabType::Welcome
		} else {
			TabType::Home
		};
		tasks.push(FrontendTask::SetTab(init_tab));

		let id_rect_content = state.get_widget_id("rect_content")?;
		let id_sprite_titlebar_icon = state.get_widget_id("sprite_titlebar_icon")?;
		let id_label_titlebar_title = state.get_widget_id("label_titlebar_title")?;
		let id_tray_bar_parent = state.get_widget_id("tray_bar_parent")?;

		let plugman_data = params.interface.plugman(data);
		plugman_data.manager.init_tray_bar(
			plugman_data.config,
			&PlugmanCommon {
				executor: &params.executor,
			},
			&mut layout,
			id_tray_bar_parent,
		)?;

		let timestep = Timestep::new(60.0);

		let mut frontend = Self {
			layout,
			state,
			current_tab: None,
			side_buttons: Vec::with_capacity(TabType::COUNT),
			globals,
			tasks,
			ticks: 0,
			widgets: FrontendWidgets {
				id_rect_content,
				id_sprite_titlebar_icon,
				id_label_titlebar_title,
				id_tray_bar_parent,
			},
			timestep,
			interface: params.interface,
			popup_manager,
			toast_manager,
			window_audio_settings: WguiWindow::default(),
			context_menu_power: Default::default(),
			view_audio_settings: None,
			executor: params.executor,
			sounds_to_play: Vec::new(),
			popup_dialog_box: Default::default(),
		};

		// init some things first
		frontend.tasks.push(FrontendTask::RefreshBackground);

		Frontend::register_widgets(&mut frontend)?;

		Ok(frontend)
	}

	fn queue_play_sound(&mut self, sound_type: SoundType) {
		self.sounds_to_play.push(sound_type);
	}

	fn play_sound(&mut self, audio: &mut Box<dyn audio::AudioProvider>, sound_type: SoundType) -> anyhow::Result<()> {
		let mut assets = self.globals.assets_builtin();

		let path = match sound_type {
			SoundType::Startup => "sound/startup.mp3",
			SoundType::Launch => "sound/app_start.mp3",
			SoundType::Save => "sound/save.mp3",
		};

		// try loading a custom sound; if one doesn't exist (or it failed to load), use the built-in asset
		let sound_bytes = match audio::AudioSample::try_bytes_from_config(path) {
			Ok(bytes) => bytes,
			Err(_) => assets.load_from_path(path)?.into(),
		};

		let sample = audio::AudioSample::from_mp3(&sound_bytes)?;
		audio.play_raw_sample(&sample);
		Ok(())
	}

	pub fn update(&mut self, mut params: FrontendUpdateParams<T>) -> anyhow::Result<FrontendUpdateResult> {
		let mut tasks = self.tasks.drain();

		while let Some(task) = tasks.pop_front() {
			self.process_task(&mut params, task)?;
		}

		let time_ms = timestep::get_micros() / 1000;

		if let Some(mut tab) = self.current_tab.take() {
			tab.update(self, time_ms as u32, params.data)?;

			self.current_tab = Some(tab);
		}

		let res = self.tick(params)?;
		self.ticks += 1;

		Ok(res)
	}

	pub fn process_update(
		&mut self,
		res: FrontendUpdateResult,
		audio: &mut Box<dyn audio::AudioProvider>,
	) -> anyhow::Result<()> {
		for sound_type in res.sounds_to_play {
			self.play_sound(audio, sound_type)?;
		}

		audio.play_wgui_samples(res.layout_result.sounds_to_play);

		Ok(())
	}

	pub fn trigger_config_changed(&mut self, data: &mut T, kind: ConfigChangeKind) {
		self.interface.config_changed(data, kind);
	}

	fn power_action_confirm(&mut self, power_action: PowerAction) {
		let translation_key = match power_action {
			PowerAction::Suspend => "POWER_OPTIONS.SUSPEND_ARE_YOU_SURE",
			PowerAction::Poweroff => "POWER_OPTIONS.SHUTDOWN_ARE_YOU_SURE",
		};

		let tasks = self.tasks.clone();
		views::dialog_box::mount_popup(
			self.popup_dialog_box.clone(),
			self.tasks.clone(),
			views::dialog_box::Params {
				message: Translation::from_translation_key(translation_key),
				entries: views::dialog_box::get_entries_yes_no(),
				on_action_click: Box::new(move |action| {
					if action == "yes" {
						tasks.push(task_for_power_action(power_action));
					}
				}),
			},
		);
	}

	fn process_power_action(&mut self, action: &str, data: &mut T) {
		match action {
			"restart" => {
				self.interface.restart(data);
			}
			"close" => {
				self.interface.close(data);
			}
			"suspend" => {
				self.power_action_confirm(PowerAction::Suspend);
			}
			"shutdown" => {
				self.power_action_confirm(PowerAction::Poweroff);
			}
			_ => {
				unreachable!()
			}
		}
	}

	fn tick(&mut self, params: FrontendUpdateParams<T>) -> anyhow::Result<FrontendUpdateResult> {
		// TODO: refactor: simplify update function (no configs or T are required in most cases)
		let mut config_change_kind = None;
		self.popup_dialog_box.update(&mut ViewUpdateParams {
			layout: &mut self.layout,
			executor: &self.executor,
			general_config: self.interface.general_config(params.data),
			config_change_kind: &mut config_change_kind,
		})?;

		if let context_menu::TickResult::Action(action) = self.context_menu_power.tick(&mut self.layout, &mut self.state)?
			&& let context_menu::Action::Named(action) = action
		{
			self.process_power_action(&action, params.data);
		};

		{
			// always 30 times per second
			while self.timestep.on_tick() {
				self.toast_manager.tick(&mut self.layout)?;
			}
		}

		let layout_result = self.layout.update(&mut LayoutUpdateParams {
			size: Vec2::new(params.width, params.height),
			timestep_alpha: params.timestep_alpha,
		})?;

		Ok(FrontendUpdateResult {
			layout_result,
			sounds_to_play: std::mem::take(&mut self.sounds_to_play),
		})
	}

	fn mount_popup_once(&mut self, params: MountPopupOnceParams, data: &mut T) -> anyhow::Result<()> {
		let config = self.interface.general_config(data);

		self
			.popup_manager
			.mount_popup_once(&self.globals, &mut self.layout, &self.tasks, params, config)?;
		Ok(())
	}

	fn refresh_popup_manager(&mut self) -> anyhow::Result<()> {
		self.popup_manager.refresh(&mut self.layout.alterables);
		Ok(())
	}

	fn update_background(&mut self, data: &mut T) -> anyhow::Result<()> {
		self.layout.mark_redraw();

		let Some(mut rect) = self
			.layout
			.state
			.widgets
			.get_as::<WidgetRectangle>(self.widgets.id_rect_content)
		else {
			anyhow::bail!("");
		};

		let (alpha1, alpha2) = if self.interface.general_config(data).opaque_background {
			(1.0, 1.0)
		} else {
			(0.8666, 0.9333)
		};

		rect.params.color = rect.params.color.with_alpha(alpha1);
		rect.params.color2 = rect.params.color2.with_alpha(alpha2);

		Ok(())
	}

	fn process_task(&mut self, params: &mut FrontendUpdateParams<T>, task: FrontendTask) -> anyhow::Result<()> {
		match task {
			FrontendTask::SetTab(tab_type) => self.set_tab(params.data, tab_type)?,
			FrontendTask::RefreshBackground => self.update_background(params.data)?,
			FrontendTask::MountPopupOnce(popup_params) => self.mount_popup_once(popup_params, params.data)?,
			FrontendTask::RefreshPopupManager => self.refresh_popup_manager()?,
			FrontendTask::ShowAudioSettings => self.action_show_audio_settings()?,
			FrontendTask::ShowPowerSettings(pos) => self.action_show_power_settings(pos)?,
			FrontendTask::UpdateAudioSettingsView => self.action_update_audio_settings()?,
			FrontendTask::RecenterPlayspace => self.action_recenter_playspace(params.data)?,
			FrontendTask::ResetSpaceDrag => self.action_reset_space_drag(params.data)?,
			FrontendTask::PushToast(content) => self.toast_manager.push(content),
			FrontendTask::PlaySound(sound_type) => self.queue_play_sound(sound_type),
			FrontendTask::HideDashboard => self.action_hide_dashboard(params.data),
			FrontendTask::OpenURL(url) => self.action_open_url(url),
			FrontendTask::RunCommand(program, args) => self.action_run_command(program, args),
			FrontendTask::MarkTutorialGraduated => self.action_tutorial_graduated(params.data),
			FrontendTask::BackendTask(task) => self.interface.backend_task(params.data, task)?,
			FrontendTask::PluginSetEnabled(name, enabled) => self.action_set_plugin_enabled(params.data, name, enabled)?,
		};
		Ok(())
	}

	fn set_tab_title(&mut self, translation: &str, icon: &str) -> anyhow::Result<()> {
		let mut common = self.layout.common();

		{
			let mut label = common
				.state
				.widgets
				.cast_as::<WidgetLabel>(self.widgets.id_label_titlebar_title)?;
			label.set_text(&mut common, Translation::from_translation_key(translation));
		}

		{
			let mut sprite = common
				.state
				.widgets
				.cast_as::<WidgetSprite>(self.widgets.id_sprite_titlebar_icon)?;
			sprite.set_content(
				common.alterables,
				Some(CustomGlyphData::from_assets(
					&self.globals,
					AssetPathRef::BuiltIn(icon),
				)?),
			);
		}

		Ok(())
	}

	fn set_tab(&mut self, data: &mut T, tab_type: TabType) -> anyhow::Result<()> {
		log::info!("Setting tab to {tab_type:?}");
		let widget_content = self.state.fetch_widget(&self.layout.state, "content")?;
		self.layout.remove_children(widget_content.id);

		let padding = tab_type.get_preferred_padding();
		self.layout.tasks.push(LayoutTask::SetWidgetStyle(
			widget_content.id,
			StyleSetRequest::Padding(taffy::Rect::length(padding)),
		));

		let (tab_translation, icon_path) = match tab_type {
			TabType::Welcome => ("GETTING_STARTED", "dashboard/welcome.svg"),
			TabType::Home => ("HOME_SCREEN", "dashboard/home.svg"),
			TabType::Apps => ("APPLICATIONS", "dashboard/apps.svg"),
			TabType::Games => ("GAMES", "dashboard/games.svg"),
			TabType::Monado => ("MONADO_RUNTIME", "dashboard/monado.svg"),
			TabType::Settings => ("SETTINGS", "dashboard/settings.svg"),
			TabType::Donate => ("DONATE.SUPPORT_US", "dashboard/opencollective.svg"),
		};

		self.set_tab_title(tab_translation, icon_path)?;

		let tab: Box<dyn Tab<T>> = match tab_type {
			TabType::Welcome => Box::new(TabWelcome::new(self, widget_content.id, data)?),
			TabType::Home => Box::new(TabHome::new(self, widget_content.id, data)?),
			TabType::Apps => Box::new(TabApps::new(self, widget_content.id, data)?),
			TabType::Games => Box::new(TabGames::new(self, widget_content.id)?),
			TabType::Monado => Box::new(TabMonado::new(self, widget_content.id)?),
			TabType::Settings => Box::new(TabSettings::new(self, widget_content.id, data)?),
			TabType::Donate => Box::new(TabDonate::new(self, widget_content.id, data)?),
		};

		self.current_tab = Some(tab);

		let mut common = CallbackDataCommon {
			state: &self.layout.state,
			alterables: &mut self.layout.alterables,
		};

		for (t, btn) in self.side_buttons.iter() {
			btn.set_sticky_state(&mut common, tab_type == *t);
		}

		Ok(())
	}

	fn register_widgets(&mut self) -> anyhow::Result<()> {
		// "X" button
		self.tasks.handle_button(
			&self.state.fetch_component_as::<ComponentButton>("btn_close")?,
			FrontendTask::HideDashboard,
		);

		// ################################
		// SIDE BUTTONS
		// ################################

		// "Home" side button
		let btn = self.state.fetch_component_as::<ComponentButton>("btn_side_home")?;
		self.tasks.handle_button(&btn, FrontendTask::SetTab(TabType::Home));
		self.side_buttons.push((TabType::Home, btn));

		// "Apps" side button
		let btn = self.state.fetch_component_as::<ComponentButton>("btn_side_apps")?;
		self.tasks.handle_button(&btn, FrontendTask::SetTab(TabType::Apps));
		self.side_buttons.push((TabType::Apps, btn));

		// "Games" side button
		let btn = self.state.fetch_component_as::<ComponentButton>("btn_side_games")?;
		self.tasks.handle_button(&btn, FrontendTask::SetTab(TabType::Games));
		self.side_buttons.push((TabType::Games, btn));

		// "Monado side button"
		let btn = self.state.fetch_component_as::<ComponentButton>("btn_side_monado")?;
		self.tasks.handle_button(&btn, FrontendTask::SetTab(TabType::Monado));
		self.side_buttons.push((TabType::Monado, btn));

		// "Settings" side button
		let btn = self.state.fetch_component_as::<ComponentButton>("btn_side_settings")?;
		self.tasks.handle_button(&btn, FrontendTask::SetTab(TabType::Settings));
		self.side_buttons.push((TabType::Settings, btn));

		// ################################
		// BOTTOM BAR BUTTONS
		// ################################

		// "Audio" bottom bar button
		self.tasks.handle_button(
			&self.state.fetch_component_as::<ComponentButton>("btn_audio")?,
			FrontendTask::ShowAudioSettings,
		);

		let btn_power = self.state.fetch_component_as::<ComponentButton>("btn_power")?;
		self
			.tasks
			.handle_button(&btn_power, FrontendTask::ShowPowerSettings(btn_power.base().get_id()));

		// "Recenter playspace" bottom bar button
		self.tasks.handle_button(
			&self.state.fetch_component_as::<ComponentButton>("btn_recenter")?,
			FrontendTask::RecenterPlayspace,
		);
		self.tasks.handle_button(
			&self
				.state
				.fetch_component_as::<ComponentButton>("btn_reset_space_drag")?,
			FrontendTask::ResetSpaceDrag,
		);

		Ok(())
	}

	fn action_show_power_settings(&mut self, source_id: WidgetID) -> anyhow::Result<()> {
		self.context_menu_power.open(context_menu::OpenParams {
			on_custom_attribs: None,
			position: source_id.into(),
			blueprint: context_menu::Blueprint::Template {
				template_name: "context_menu_power_options".into(),
				template_params: Default::default(),
			},
		});
		Ok(())
	}

	fn action_show_audio_settings(&mut self) -> anyhow::Result<()> {
		self.window_audio_settings.open(&mut WguiWindowParams {
			position: Vec2::new(64.0, 64.0),
			layout: &mut self.layout,
			extra: WguiWindowParamsExtra {
				fixed_width: Some(400.0),
				placement: WguiWindowPlacement::BottomLeft,
				close_if_clicked_outside: true,
				title: Some(Translation::from_translation_key("AUDIO.SETTINGS")),
				..Default::default()
			},
		})?;

		let content = self.window_audio_settings.get_content();

		self.view_audio_settings = Some(views::audio_settings::View::new(views::audio_settings::Params {
			globals: self.globals.clone(),
			frontend_tasks: self.tasks.clone(),
			layout: &mut self.layout,
			parent_id: content.id,
			on_update: {
				let tasks = self.tasks.clone();
				Rc::new(move || {
					tasks.push(FrontendTask::UpdateAudioSettingsView);
				})
			},
		})?);
		Ok(())
	}

	fn action_update_audio_settings(&mut self) -> anyhow::Result<()> {
		let Some(view) = &mut self.view_audio_settings else {
			return Ok(());
		};

		view.update(&mut self.layout)?;

		Ok(())
	}

	fn action_recenter_playspace(&mut self, data: &mut T) -> anyhow::Result<()> {
		self.interface.playspace_task(data, DashPlayspaceTask::Recenter)?;
		Ok(())
	}

	fn action_reset_space_drag(&mut self, data: &mut T) -> anyhow::Result<()> {
		self.interface.playspace_task(data, DashPlayspaceTask::Reset)?;
		Ok(())
	}

	fn action_hide_dashboard(&mut self, data: &mut T) {
		self.interface.toggle_dashboard(data);
	}

	fn action_set_plugin_enabled(&mut self, data: &mut T, name: PluginName, enabled: bool) -> anyhow::Result<()> {
		{
			let config = self.interface.general_config(data);
			if enabled {
				if !config.enabled_plugins.contains(&name) {
					config.enabled_plugins.push(name);
				}
			} else {
				config.enabled_plugins.retain(|plugin| plugin != &name);
			}
		}

		{
			let plugman_data = self.interface.plugman(data);
			let com = PlugmanCommon {
				executor: &self.executor,
			};
			plugman_data.manager.set_plugin_enabled(
				name,
				enabled,
				&RegisterPluginParams {
					config: plugman_data.config,
				},
				&com,
				&mut self.layout,
				self.widgets.id_tray_bar_parent,
			)?;
		}

		self.trigger_config_changed(data, ConfigChangeKind::Other);
		Ok(())
	}

	fn action_tutorial_graduated(&mut self, data: &mut T) {
		let config = self.interface.general_config(data);
		config.tutorial_graduated = true;
		self.trigger_config_changed(data, ConfigChangeKind::Other);
	}

	fn action_open_url(&mut self, url: Rc<str>) {
		let _ = std::process::Command::new("xdg-open").arg(url.as_ref()).spawn();
		self
			.tasks
			.push(FrontendTask::PushToast(Translation::from_raw_text(format!(
				"Opened URL: {}",
				url
			))));
	}

	fn action_run_command(&mut self, command: String, args: Vec<String>) {
		if let Err(e) = Command::new(command).args(args).spawn() {
			self
				.tasks
				.push(FrontendTask::PushToast(Translation::from_raw_text(format!(
					"Failed to launch command: {e}"
				))))
		};
	}
}

#[derive(Debug, Clone, Copy)]
pub enum PowerAction {
	Suspend,
	Poweroff,
}

pub fn task_for_power_action(action: PowerAction) -> FrontendTask {
	for cmd in ["systemctl", "loginctl"] {
		if is_exec_installed(cmd) {
			let (command, args) = match action {
				PowerAction::Suspend => (cmd.to_string(), vec!["suspend".to_string()]),
				PowerAction::Poweroff => (cmd.to_string(), vec!["poweroff".to_string()]),
			};
			log::debug!("Command line for {action:?}: {command} {}", args.join(" "));
			return FrontendTask::RunCommand(command, args);
		}
	}
	FrontendTask::PushToast(Translation::from_translation_key("POWER_OPTIONS.NOT_SUPPORTED"))
}
