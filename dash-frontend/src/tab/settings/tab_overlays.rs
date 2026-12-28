use chrono_tz;
use std::{collections::HashSet, rc::Rc, sync::Arc};
use wgui::{
	assets::AssetPathRef,
	components::{checkbox::ComponentCheckbox, list},
	i18n::Translation,
	layout::WidgetID,
	parser::{Fetchable, TemplateParams},
	task::Tasks,
};
use wlx_common::{astr_containers::AStrSetExt, config_io::get_gui_root, dash_interface::ConfigChangeKind};

use crate::{
	frontend::{FrontendTask, FrontendTasks},
	tab::settings::{
		self, SettingType, SettingsMountParams, SettingsTab, Task, horiz_cell,
		macros::{
			MacroParams, options_category, options_checkbox, options_dropdown, options_range_f32, options_slider,
			options_split_horiz2,
		},
	},
	util::{popup_manager::PopupHolder, wgui_simple},
	views::{keyboard_layout_editor, list_selector},
};

#[derive(Clone)]
enum LocalTask {
	OpenCustomizationGuide,
	OpenKeyboardLayoutEditor,
	OpenTimezoneSelectorRegion { idx: u8 },
	OpenTimezoneSelectorCity { idx: u8, region: Rc<str> },
	SetTimezone { idx: u8, region: Rc<str>, city: Rc<str> },
}

pub struct State {
	tasks: Tasks<LocalTask>,
	settings_tasks: Tasks<settings::Task>,
	frontend_tasks: FrontendTasks,
	popup_keyboard_layout_editor: PopupHolder<keyboard_layout_editor::View>,
	popup_select_timezone: PopupHolder<list_selector::View>,
}

impl SettingsTab for State {
	fn update(&mut self, par: &mut crate::views::ViewUpdateParams, _extra: &super::UpdateExtra) -> anyhow::Result<()> {
		self.popup_keyboard_layout_editor.update(par)?;
		self.popup_select_timezone.update(par)?;

		for task in self.tasks.drain() {
			match task {
				LocalTask::OpenCustomizationGuide => {
					self.frontend_tasks.push(FrontendTask::OpenURL(Rc::from(
						"https://wayvr.org/docs/basics/customization/",
					)));
				}
				LocalTask::OpenKeyboardLayoutEditor => {
					self.open_keyboard_layout_editor();
				}
				LocalTask::OpenTimezoneSelectorRegion { idx } => {
					self.open_timezone_selector_region(idx);
				}
				LocalTask::OpenTimezoneSelectorCity { idx, region } => {
					self.open_timezone_selector_city(idx, region);
				}
				LocalTask::SetTimezone { idx, region, city } => {
					let idx = idx as usize;
					if idx >= par.general_config.timezones.len() {
						par.general_config.timezones.resize(idx + 1, Default::default());
					}
					par.general_config.timezones[idx] = format!("{}/{}", region, city);
					*par.config_change_kind = Some(ConfigChangeKind::WatchContents);
					self.settings_tasks.push(settings::Task::RefreshTab);
				}
			}
		}

		Ok(())
	}
}

fn get_regions() -> Vec<list::Cell> {
	// dedup
	let mut regions = HashSet::<&'static str>::new();

	for v in chrono_tz::TZ_VARIANTS {
		let Some((region, _)) = v.name().split_once("/") else {
			continue;
		};
		regions.insert(region);
	}

	regions
		.into_iter()
		.map(|r| list::Cell {
			id: r.into(),
			text: Translation::from_raw_text(r),
			sprite_src: None,
		})
		.collect()
}

fn get_cities(region: &str) -> Vec<list::Cell> {
	chrono_tz::TZ_VARIANTS
		.iter()
		.filter_map(|v| {
			let (it_region, city) = v.name().split_once("/")?;
			if region != it_region {
				return None;
			}
			Some(city)
		})
		.map(|c| list::Cell {
			id: c.into(),
			text: Translation::from_raw_text(c),
			sprite_src: None,
		})
		.collect()
}

impl State {
	pub fn mount(par: SettingsMountParams) -> anyhow::Result<State> {
		let c = options_category(
			par.mp,
			par.id_parent,
			"APP_SETTINGS.OVERLAYS",
			"@/dashboard/window.svg",
			0,
		)?;

		let tasks = Tasks::new();

		// Keyboard
		{
			let c = options_category(par.mp, c, "DEFINITIONS.KEYBOARD", "@/dashboard/keyboard.svg", 1)?;
			options_dropdown::<wlx_common::config::AltModifier>(par.mp, c, &SettingType::KeyboardMiddleClick)?;
			options_dropdown::<wlx_common::keyboard::KeyboardModel>(par.mp, c, &SettingType::KeyboardModel)?;

			wgui_simple::create_button(wgui_simple::CreateButtonParams {
				id_parent: c,
				layout: par.mp.layout,
				content: Translation::from_translation_key("APP_SETTINGS.KEYBOARD_LAYOUT"),
				icon_builtin: AssetPathRef::BuiltIn("dashboard/keys.svg"),
				on_click: tasks.get_button_click_callback(LocalTask::OpenKeyboardLayoutEditor),
			})?;
		}

		// Watch
		{
			let c = options_category(par.mp, c, "APP_SETTINGS.WATCH", "@/dashboard/watch.svg", 1)?;
			options_checkbox(par.mp, c, SettingType::EnableWatch)?;
			options_checkbox(par.mp, c, SettingType::SetsOnWatch)?;
			options_range_f32(
				par.mp,
				c,
				SettingType::WatchViewAngleMin,
				SettingType::WatchViewAngleMax,
				0.1,
				1.0,
				0.1,
			)?;

			wgui_simple::create_label(
				par.mp.layout,
				c,
				Translation::from_translation_key("APP_SETTINGS.SELECT_TIMEZONE"),
			)?;

			let row = wgui_simple::create_flex_right(par.mp.layout, c)?;

			// Timezone selection buttons
			let mut tz = |parent: WidgetID, idx: u8| -> anyhow::Result<()> {
				wgui_simple::create_button(wgui_simple::CreateButtonParams {
					id_parent: parent,
					layout: par.mp.layout,
					content: Translation::from_raw_text(par.mp.config.timezones.get(idx as usize).map_or("---", |v| v)),
					icon_builtin: AssetPathRef::BuiltIn("dashboard/globe.svg"),
					on_click: tasks.get_button_click_callback(LocalTask::OpenTimezoneSelectorRegion { idx }),
				})?;
				Ok(())
			};

			tz(row, 0)?;
			tz(row, 1)?;
		}

		// Custom overlays
		{
			let c = options_category(
				par.mp,
				c,
				"APP_SETTINGS.CUSTOM_OVERLAYS",
				"@/dashboard/magic_wand.svg",
				1,
			)?;

			wgui_simple::create_button(wgui_simple::CreateButtonParams {
				id_parent: c,
				layout: par.mp.layout,
				content: Translation::from_translation_key("APP_SETTINGS.OPEN_CUSTOMIZATION_GUIDE"),
				icon_builtin: AssetPathRef::BuiltIn("dashboard/help.svg"),
				on_click: tasks.get_button_click_callback(LocalTask::OpenCustomizationGuide),
			})?;

			let mut panels = find_custom_panels();
			panels.sort();
			panels.dedup();

			for panel in panels {
				options_custom_panel_checkbox(par.mp, c, &panel)?;
			}
		}

		// Misc
		{
			let c = options_category(par.mp, c, "APP_SETTINGS.MISC", "@/dashboard/settings.svg", 1)?;
			options_slider(par.mp, c, SettingType::DefaultCurvature, 0.0, 0.5, 0.05, None, None)?; // min, max, step
			options_slider(
				par.mp,
				c,
				SettingType::DefaultOpacity,
				0.05,
				1.0,
				0.05,
				Some("%"),
				Some(100.0),
			)?; // min, max, step
			options_slider(
				par.mp,
				c,
				SettingType::DefaultOverlayScale,
				0.7,
				1.5,
				0.05,
				Some("x"),
				None,
			)?; // min, max, step
			options_dropdown::<wlx_common::config::DefaultPositioning>(par.mp, c, &SettingType::DefaultPositioning)?;

			{
				let (id1, id2) = options_split_horiz2(par.mp, c)?;
				options_checkbox(par.mp, id1, SettingType::InvertScrollDirectionX)?;
				options_checkbox(par.mp, id2, SettingType::InvertScrollDirectionY)?;
			}

			options_slider(par.mp, c, SettingType::ScrollSpeed, 0.1, 5.0, 0.1, Some("x"), None)?;
			options_slider(
				par.mp,
				c,
				SettingType::LongPressDuration,
				0.1,
				2.0,
				0.1,
				Some("s"),
				None,
			)?;
			options_slider(
				par.mp,
				c,
				SettingType::ClickFreezeTimeMs,
				0,
				500,
				50,
				Some("s"),
				Some(0.001),
			)?;
		}

		Ok(State {
			tasks,
			settings_tasks: par.mp.tasks.clone(),
			frontend_tasks: par.frontend_tasks.clone(),
			popup_keyboard_layout_editor: Default::default(),
			popup_select_timezone: Default::default(),
		})
	}

	fn open_keyboard_layout_editor(&mut self) {
		keyboard_layout_editor::mount_popup(self.popup_keyboard_layout_editor.clone(), self.frontend_tasks.clone());
	}

	fn mount_timezone_selector(&mut self, cells: Vec<list::Cell>, on_finish: list_selector::OnFinishCallback) {
		list_selector::mount_popup(
			self.popup_select_timezone.clone(),
			self.frontend_tasks.clone(),
			Translation::from_translation_key("APP_SETTINGS.SELECT_TIMEZONE"),
			cells,
			on_finish,
		);
	}

	fn open_timezone_selector_region(&mut self, idx: u8) {
		let tasks = self.tasks.clone();

		self.mount_timezone_selector(
			get_regions(),
			Box::new(move |e| {
				tasks.push(LocalTask::OpenTimezoneSelectorCity {
					idx,
					region: e.cell.clone(),
				})
			}),
		);
	}

	fn open_timezone_selector_city(&mut self, idx: u8, region: Rc<str>) {
		let tasks = self.tasks.clone();

		self.mount_timezone_selector(
			get_cities(&region),
			Box::new(move |e| {
				tasks.push(LocalTask::SetTimezone {
					idx,
					region,
					city: e.cell.clone(),
				})
			}),
		);
	}
}

fn find_custom_panels() -> Vec<Arc<str>> {
	let mut panels = Vec::new();

	let Ok(entries) = std::fs::read_dir(get_gui_root()) else {
		return panels;
	};

	for entry in entries.flatten() {
		let path = entry.path();

		let name = if path.is_file() && path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("xml")) {
			path.file_stem()
		} else if path.is_dir() && path.join("panel.xml").is_file() {
			path.file_name()
		} else {
			continue;
		};

		if let Some(name) = name.and_then(|n| n.to_str()).filter(|n| !n.starts_with('.')) {
			panels.push(name.into());
		}
	}

	panels
}

fn options_custom_panel_checkbox(mp: &mut MacroParams, parent: WidgetID, panel: &str) -> anyhow::Result<()> {
	let id = mp.gen_id();

	let mut params = TemplateParams::new();
	params.insert("id", id.clone());
	params.insert("text", panel);
	params.insert(
		"checked",
		if mp.config.custom_panels.arc_get(panel) {
			"1"
		} else {
			"0"
		},
	);

	let id_cell = horiz_cell(mp.layout, parent)?;

	mp.parser_state
		.instantiate_template(mp.doc_params, "CheckBoxSetting", mp.layout, id_cell, params)?;

	let checkbox = mp.parser_state.fetch_component_as::<ComponentCheckbox>(&id)?;
	checkbox.on_toggle(Box::new({
		let tasks = mp.tasks.clone();
		let panel: Arc<str> = panel.into();
		move |_common, e| {
			tasks.push(Task::ToggleCustomPanel(panel.clone(), e.checked));
			Ok(())
		}
	}));

	Ok(())
}
