use wgui::{
	assets::AssetPathRef, globals::WguiGlobals, i18n::Translation, layout::WidgetID, log::LogErr, parser::Fetchable,
	task::Tasks, widget::label::WidgetLabel, windowing::context_menu,
};
use wlx_common::{async_executor::AsyncExecutor, config::GeneralConfig, dash_interface::ConfigChangeKind};

use crate::{
	frontend::FrontendTasks,
	tab::settings::{
		SettingType, SettingsMountParams, SettingsTab, TabNameEnum, Task, UpdateExtra, horiz_cell,
		macros::{DropdownAction, MacroParams, options_category, options_checkbox, options_dropdown},
	},
	util::{
		popup_manager::PopupHolder,
		wgui_simple::{self, DropdownOpenEvent},
		whisper::{
			WHISPER_MODELS, WhisperModel, whisper_any_models_downloaded, whisper_delete_all_models, whisper_model_from_name,
			whisper_model_path,
		},
	},
	views::{self, ViewUpdateParams},
};

#[derive(Clone)]
enum LocalTask {
	WhisperDownloadClosed,
	WhisperRemoveUnused,
	WhisperDownload(&'static WhisperModel),
	WhisperDownloadDone,
	CloseDialog,
	ReloadTab,
}

pub struct State {
	tasks: Tasks<LocalTask>,
	parent_tasks: Tasks<Task>,
	globals: WguiGlobals,
	frontend_tasks: FrontendTasks,
	popup_download: PopupHolder<views::download_file::View>,
	popup_dialog: PopupHolder<views::dialog_box::View>,
	pending_download: Option<&'static WhisperModel>,
}

impl SettingsTab for State {
	fn update(&mut self, par: &mut ViewUpdateParams, _extra: &UpdateExtra) -> anyhow::Result<()> {
		self.popup_download.update(par)?;
		self.popup_dialog.update(par)?;

		for task in self.tasks.drain() {
			match task {
				LocalTask::WhisperDownloadClosed => {
					if let Some(model) = self.pending_download.take()
						&& !whisper_model_path(model.file_name).exists()
					{
						// download failed, set to selection to none
						par.general_config.whisper_model = "".into();
						par.config_change_kind.replace(ConfigChangeKind::Other);
						self.tasks.push(LocalTask::ReloadTab);
					}
				}
				LocalTask::WhisperRemoveUnused => {
					let _ = whisper_delete_all_models().log_err("could not remove whisper models");
				}
				LocalTask::WhisperDownload(model) => {
					self.pending_download = Some(model);
					self.show_whisper_download_dialog(model, par.executor.clone());
				}
				LocalTask::WhisperDownloadDone => {
					if let Some(model) = self.pending_download.take() {
						par.general_config.whisper_model = model.file_name.into();
						par.config_change_kind.replace(ConfigChangeKind::Other);
						self.tasks.push(LocalTask::ReloadTab);
					}
				}
				LocalTask::CloseDialog => {
					let close_dialog = self.popup_dialog.get_close_callback(par.layout);
					close_dialog();
				}
				LocalTask::ReloadTab => {
					self.parent_tasks.push(Task::SetTab(TabNameEnum::General));
				}
			}
		}

		Ok(())
	}

	fn context_menu_custom(
		&mut self,
		action: &DropdownAction,
		config: &mut GeneralConfig,
		change_kind: &mut Option<ConfigChangeKind>,
		layout: &mut wgui::layout::Layout,
		state: &mut wgui::parser::ParserState,
	) -> anyhow::Result<()> {
		match action {
			DropdownAction::WhisperModels { id_label, file_name } => {
				if let Some(file_name) = &file_name
					&& let Some(model) = whisper_model_from_name(file_name)
				{
					let mut common = layout.common();
					let mut label = state.fetch_widget_as::<WidgetLabel>(common.state, id_label)?;
					label.set_text(&mut common, Translation::from_raw_text(model.display_name));

					config.whisper_model = model.file_name.into();
					if !whisper_model_path(model.file_name).exists() {
						self.show_whisper_model_dialog_box_download(model)?;
					} else {
						change_kind.replace(ConfigChangeKind::Other);
					}
				} else {
					config.whisper_model = "".into();
					change_kind.replace(ConfigChangeKind::Other);
					// re-init the whole tab
					if whisper_any_models_downloaded().unwrap_or_default() {
						self.show_whisper_model_dialog_box_cleanup()?;
					} else {
						self.tasks.push(LocalTask::ReloadTab);
						self.tasks.push(LocalTask::ReloadTab);
					}
				}
			}
			DropdownAction::WhisperGpu { id_label, idx } => {
				let mut common = layout.common();
				let mut label = state.fetch_widget_as::<WidgetLabel>(common.state, id_label)?;
				config.whisper_gpu = *idx as u32;
				label.set_text(&mut common, Translation::from_raw_text(config.whisper_gpu.to_string()));
				change_kind.replace(ConfigChangeKind::Other);
			}
			_ => {}
		}
		Ok(())
	}
}

impl State {
	pub fn mount(par: SettingsMountParams, vulkan_devices: Vec<String>) -> anyhow::Result<State> {
		let tasks = Tasks::<LocalTask>::new();
		let popup_download = PopupHolder::<views::download_file::View>::default();
		let popup_dialog = PopupHolder::<views::dialog_box::View>::default();
		let c = options_category(par.mp, par.id_parent, "GENERAL_SETTINGS", "@/dashboard/settings.svg", 0)?;

		options_dropdown::<wlx_common::locale::Language>(par.mp, c, &SettingType::Language)?;
		options_checkbox(par.mp, c, SettingType::Clock12h)?;
		options_checkbox(par.mp, c, SettingType::NotificationsEnabled)?;

		if par.feats.whisper {
			let c = options_category(par.mp, c, "APP_SETTINGS.SPEECH_TO_TEXT", "@/dashboard/stt.svg", 1)?;
			options_dropdown::<wlx_common::config::SttProviderKind>(par.mp, c, &SettingType::SttProvider)?;
			whisper_models_dropdown(par.mp, c)?;
			whisper_gpu_select_dropdown(par.mp, c, vulkan_devices)?;
		}

		// "Sound" category
		{
			let c = options_category(par.mp, c, "APP_SETTINGS.SOUND", "@/dashboard/volume.svg", 1)?;
			options_checkbox(par.mp, c, SettingType::NotificationsSoundEnabled)?;
			options_checkbox(par.mp, c, SettingType::KeyboardSoundEnabled)?;
		}

		Ok(State {
			tasks,
			parent_tasks: par.mp.tasks.clone(),
			frontend_tasks: par.frontend_tasks.clone(),
			globals: par.mp.layout.state.globals.clone(),
			popup_download,
			popup_dialog,
			pending_download: None,
		})
	}

	fn show_whisper_download_dialog(&mut self, model: &WhisperModel, executor: AsyncExecutor) {
		views::download_file::mount_popup(
			self.popup_download.clone(),
			self.frontend_tasks.clone(),
			self.tasks.make_callback_box(LocalTask::WhisperDownloadClosed),
			views::download_file::Params {
				globals: self.globals.clone(),
				executor,
				target_path: whisper_model_path(model.file_name),
				url: model.url.into(),
				on_downloaded: self.tasks.make_callback_box(LocalTask::WhisperDownloadDone),
			},
		);
	}

	fn show_whisper_model_dialog_box_download(&mut self, model: &'static WhisperModel) -> anyhow::Result<()> {
		const ACTION_DOWNLOAD: &str = "download";
		const ACTION_CANCEL: &str = "cancel";

		self.pending_download = Some(model);

		let tasks = self.tasks.clone();
		views::dialog_box::mount_popup(
			self.popup_dialog.clone(),
			self.frontend_tasks.clone(),
			views::dialog_box::Params {
				message: Translation::from_translation_key("APP_SETTINGS.WHISPER.NEED_TO_DOWNLOAD_MODEL"),
				entries: vec![
					views::dialog_box::ButtonEntry {
						content: Translation::from_translation_key("APP_SETTINGS.CANCEL"),
						icon: "@/dashboard/close.svg",
						action: ACTION_CANCEL,
					},
					views::dialog_box::ButtonEntry {
						content: Translation::from_translation_key("DOWNLOAD"),
						icon: "@/dashboard/download.svg",
						action: ACTION_DOWNLOAD,
					},
				],
				on_action_click: Box::new(move |action| match action {
					ACTION_DOWNLOAD => {
						tasks.push(LocalTask::WhisperDownload(model));
					}
					ACTION_CANCEL => {
						tasks.push(LocalTask::CloseDialog);
						// treat as failed download
						tasks.push(LocalTask::WhisperDownloadClosed);
					}
					_ => unreachable!(),
				}),
			},
		);

		Ok(())
	}

	fn show_whisper_model_dialog_box_cleanup(&mut self) -> anyhow::Result<()> {
		const ACTION_REMOVE: &str = "remove";
		const ACTION_CANCEL: &str = "cancel";

		let tasks = self.tasks.clone();

		views::dialog_box::mount_popup(
			self.popup_dialog.clone(),
			self.frontend_tasks.clone(),
			views::dialog_box::Params {
				message: Translation::from_translation_key("APP_SETTINGS.WHISPER.REMOVE_UNUSED_MODELS"),
				entries: vec![
					views::dialog_box::ButtonEntry {
						content: Translation::from_translation_key("APP_SETTINGS.CANCEL"),
						icon: "@/dashboard/close.svg",
						action: ACTION_CANCEL,
					},
					views::dialog_box::ButtonEntry {
						content: Translation::from_translation_key("REMOVE"),
						icon: "@/dashboard/trash.svg",
						action: ACTION_REMOVE,
					},
				],
				on_action_click: Box::new(move |action| match action {
					ACTION_REMOVE => {
						tasks.push(LocalTask::WhisperRemoveUnused);
						tasks.push(LocalTask::CloseDialog);
						tasks.push(LocalTask::ReloadTab);
					}
					ACTION_CANCEL => {
						tasks.push(LocalTask::CloseDialog);
						tasks.push(LocalTask::ReloadTab);
					}
					_ => unreachable!(),
				}),
			},
		);

		Ok(())
	}
}

fn whisper_models_dropdown(mp: &mut MacroParams, parent: WidgetID) -> anyhow::Result<()> {
	let id_label = mp.gen_id();
	let parent = horiz_cell(mp.layout, parent)?;

	let mut downloaded_models = vec![];
	for (idx, m) in WHISPER_MODELS.iter().enumerate() {
		if whisper_model_path(m.file_name).exists() {
			downloaded_models.push(idx);
		}
	}

	let current_file = mp.config.whisper_model.as_ref();
	let current_translation = whisper_model_from_name(current_file)
		.map_or(Translation::from_translation_key("APP_SETTINGS.OPTION.NONE"), |x| {
			Translation::from_raw_text(x.display_name)
		});

	let mut cells = WHISPER_MODELS
		.iter()
		.enumerate()
		.map(|(idx, item)| {
			let action = DropdownAction::WhisperModels {
				id_label: id_label.clone(),
				file_name: Some(item.file_name),
			}
			.into_cell();

			if downloaded_models.contains(&idx) {
				context_menu::Cell::Button(context_menu::Button {
					action,
					title: Translation::from_raw_text(item.display_name),
					sprite_src_builtin: Some("@/dashboard/check.svg".into()),
					..Default::default()
				})
			} else {
				context_menu::Cell::Button(context_menu::Button {
					action,
					title: Translation::from_raw_text(item.display_name),
					..Default::default()
				})
			}
		})
		.collect::<Vec<_>>();

	cells.insert(
		0,
		context_menu::Cell::Button(context_menu::Button {
			action: DropdownAction::WhisperModels {
				id_label: id_label.clone(),
				file_name: None,
			}
			.into_cell(),
			title: Translation::from_translation_key("APP_SETTINGS.OPTION.NONE"),
			..Default::default()
		}),
	);

	let tasks = mp.tasks.clone();
	wgui_simple::mount_dropdown(wgui_simple::MountDropdownParams {
		layout: mp.layout,
		parser_state: mp.parser_state,
		doc_params: mp.doc_params,
		parent,
		current_text: current_translation,
		cells,
		id_label: &id_label,
		translation: Some("APP_SETTINGS.WHISPER_MODEL"),
		tooltip: Some("APP_SETTINGS.WHISPER_MODEL_HELP"),
		text: None,
		min_width: None,
		on_open: Box::new(move |evt| tasks.push(Task::OpenDropdown(evt))),
		sprite_src: Some(AssetPathRef::BuiltIn("dashboard/stt.svg")),
	})
}

fn whisper_gpu_select_dropdown(
	mp: &mut MacroParams,
	parent: WidgetID,
	vulkan_devices: Vec<String>,
) -> anyhow::Result<()> {
	let id_label = mp.gen_id();
	let parent = horiz_cell(mp.layout, parent)?;

	let current_text = Translation::from_raw_text(mp.config.whisper_gpu.to_string());

	let cells = vulkan_devices
		.iter()
		.enumerate()
		.filter(|(_, name)| !name.contains("llvmpipe"))
		.map(|(idx, name)| {
			context_menu::Cell::Button(context_menu::Button {
				action: DropdownAction::WhisperGpu {
					id_label: id_label.clone(),
					idx,
				}
				.into_cell(),
				title: Translation::from_raw_text(name.to_string()),
				..Default::default()
			})
		})
		.collect();

	let tasks = mp.tasks.clone();
	wgui_simple::mount_dropdown(wgui_simple::MountDropdownParams {
		layout: mp.layout,
		parser_state: mp.parser_state,
		doc_params: mp.doc_params,
		parent,
		current_text,
		id_label: &id_label,
		translation: Some("APP_SETTINGS.WHISPER_GPU_SELECT"),
		cells,
		on_open: Box::new(move |evt| {
			tasks.push(Task::OpenDropdown(DropdownOpenEvent {
				widget: evt.widget,
				cells: evt.cells,
			}))
		}),
		sprite_src: Some(AssetPathRef::BuiltIn("dashboard/gpu.svg")),
		text: None,
		tooltip: None,
		min_width: None,
	})
}
