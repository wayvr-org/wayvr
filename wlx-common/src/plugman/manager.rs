use serde::{Deserialize, Serialize};
use slotmap::DenseSlotMap;
use std::collections::HashMap;
use wgui::{
	layout::{Layout, WidgetID},
	task::Tasks,
};

use crate::{
	async_executor::AsyncExecutor,
	config::GeneralConfig,
	plugins,
	plugman::{plugin, tray_bar},
};

slotmap::new_key_type! {
	pub struct PluginHandle;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginName {
	Clock,
}

pub static PLUGIN_LIST: &[PluginName] = &[PluginName::Clock];

impl PluginName {
	pub fn display_name(self) -> &'static str {
		match self {
			Self::Clock => "Clock",
		}
	}
}

pub struct PlugmanCommon<'a> {
	pub executor: &'a AsyncExecutor,
}

pub enum PlugmanTask {
	RequestMountPopup { plugin: PluginHandle },
}

pub type Plugins = DenseSlotMap<PluginHandle, Box<dyn plugin::PluginTrait>>;

pub struct Manager {
	pub plugins: Plugins,
	pub tasks: Tasks<PlugmanTask>,
	plugin_handles: HashMap<PluginName, PluginHandle>,

	tray_bar: Option<tray_bar::TrayBar>,
}

pub struct RegisterPluginParams<'a> {
	pub config: &'a GeneralConfig,
}

impl Manager {
	pub fn new() -> anyhow::Result<Manager> {
		Ok(Self {
			plugins: Default::default(),
			plugin_handles: Default::default(),
			tray_bar: None,
			tasks: Tasks::new(),
		})
	}

	pub fn trigger_config_changed(&mut self, config: &GeneralConfig) {
		for (_, plugin) in &mut self.plugins {
			plugin.config_changed(config);
		}
	}

	pub fn init_tray_bar(
		&mut self,
		config: &GeneralConfig,
		com: &PlugmanCommon,
		layout: &mut Layout,
		tray_bar_parent: WidgetID,
	) -> anyhow::Result<()> {
		let tray_bar = tray_bar::TrayBar::new(tray_bar::TrayBarParams {
			plugins: &mut self.plugins,
			com,
			layout,
			tray_bar_parent,
			config,
		})?;

		self.tray_bar = Some(tray_bar);
		Ok(())
	}

	pub fn register_plugin(&mut self, name: PluginName, par: &RegisterPluginParams) -> anyhow::Result<PluginHandle> {
		if let Some(handle) = self.plugin_handles.get(&name) {
			return Ok(*handle);
		}

		let mut plugin: Box<dyn plugin::PluginTrait> = match name {
			PluginName::Clock => Box::new(plugins::dash_clock::Plugin::new(par)),
		};

		plugin.load()?;
		let plugin_handle = self.plugins.insert(plugin);

		self.plugin_handles.insert(name, plugin_handle);
		Ok(plugin_handle)
	}

	pub fn unregister_plugin(&mut self, name: PluginName, layout: &mut Layout) -> anyhow::Result<()> {
		if let Some(handle) = self.plugin_handles.remove(&name) {
			if let Some(mut plugin) = self.plugins.remove(handle) {
				plugin.unload()?;
			}

			if let Some(tray_bar) = &mut self.tray_bar {
				tray_bar.on_unregister(layout, handle);
			}
		}
		Ok(())
	}

	pub fn set_plugin_enabled(
		&mut self,
		name: PluginName,
		enabled: bool,
		par: &RegisterPluginParams,
		com: &PlugmanCommon,
		layout: &mut Layout,
		tray_bar_parent: WidgetID,
	) -> anyhow::Result<()> {
		if !enabled {
			return self.unregister_plugin(name, layout);
		}

		let was_registered = self.plugin_handles.contains_key(&name);
		let handle = self.register_plugin(name, par)?;

		if !was_registered && let Some(tray_bar) = &mut self.tray_bar {
			tray_bar.on_register(layout, tray_bar_parent, handle, &mut self.plugins, com, par.config)?;
		}

		Ok(())
	}

	pub fn register_all_plugins(&mut self, par: &RegisterPluginParams) -> anyhow::Result<()> {
		for &name in PLUGIN_LIST {
			if par.config.enabled_plugins.contains(&name) {
				self.register_plugin(name, par)?;
			}
		}

		Ok(())
	}
}
