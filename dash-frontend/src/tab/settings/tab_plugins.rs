use wgui::{
	components::checkbox::ComponentCheckbox,
	parser::{Fetchable, TemplateParams},
	task::Tasks,
};
use wlx_common::plugman::manager::{PLUGIN_LIST, PluginName};

use crate::{
	frontend::{FrontendTask, FrontendTasks},
	tab::settings::{
		SettingsMountParams, SettingsTab, UpdateExtra, horiz_cell,
		macros::{MacroParams, options_category},
	},
	views::ViewUpdateParams,
};

#[derive(Clone, Copy)]
enum LocalTask {
	PluginSetEnabled(PluginName, bool),
}

pub struct State {
	frontend_tasks: FrontendTasks,
	tasks: Tasks<LocalTask>,
}

impl SettingsTab for State {
	fn update(&mut self, _par: &mut ViewUpdateParams, _extra: &UpdateExtra) -> anyhow::Result<()> {
		for task in self.tasks.drain() {
			match task {
				LocalTask::PluginSetEnabled(name, enabled) => {
					self.frontend_tasks.push(FrontendTask::PluginSetEnabled(name, enabled))
				}
			}
		}
		Ok(())
	}
}

impl State {
	pub fn mount(par: SettingsMountParams) -> anyhow::Result<State> {
		let tasks = Tasks::new();
		let frontend_tasks = par.frontend_tasks.clone();
		let c = options_category(
			par.mp,
			par.id_parent,
			"APP_SETTINGS.PLUGINS",
			"@/dashboard/extension.svg",
		)?;

		for &name in PLUGIN_LIST {
			let checked = par.mp.config.enabled_plugins.contains(&name);
			mount_plugin(par.mp, c, tasks.clone(), name, checked)?;
		}

		Ok(State { frontend_tasks, tasks })
	}
}

fn mount_plugin(
	mp: &mut MacroParams,
	parent: wgui::layout::WidgetID,
	tasks: Tasks<LocalTask>,
	name: PluginName,
	checked: bool,
) -> anyhow::Result<()> {
	let id = mp.gen_id();
	let mut params = TemplateParams::new();
	params.insert("id", id.clone());
	params.insert("name", name.display_name());
	params.insert("checked", if checked { "1" } else { "0" });

	let id_cell = horiz_cell(mp.layout, parent)?;
	mp.parser_state
		.instantiate_template(mp.doc_params, "CheckboxPlugin", mp.layout, id_cell, params)?;

	let checkbox = mp.parser_state.fetch_component_as::<ComponentCheckbox>(&id)?;
	checkbox.on_toggle(Box::new(move |_common, evt| {
		tasks.push(LocalTask::PluginSetEnabled(name, evt.checked));
		Ok(())
	}));

	Ok(())
}
