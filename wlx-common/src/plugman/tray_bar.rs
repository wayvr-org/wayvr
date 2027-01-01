use wgui::{
	layout::{Layout, WidgetID},
	widget::div::WidgetDiv,
};

use crate::{
	config::GeneralConfig,
	plugman::{
		self,
		manager::{PluginHandle, PlugmanCommon},
		plugin,
	},
};

struct TrayBarSlot {
	plugin_handle: PluginHandle,
	id_cell: WidgetID,
}

pub struct TrayBar {
	slots: Vec<TrayBarSlot>,
}

impl TrayBarSlot {
	fn new(layout: &mut Layout, tray_bar_parent: WidgetID, plugin_handle: PluginHandle) -> anyhow::Result<TrayBarSlot> {
		let id_cell = layout
			.add_child(tray_bar_parent, WidgetDiv::create(), Default::default())?
			.0
			.id;

		Ok(TrayBarSlot { plugin_handle, id_cell })
	}
}

pub struct TrayBarParams<'a> {
	pub config: &'a GeneralConfig,
	pub plugins: &'a mut plugman::manager::Plugins,
	pub com: &'a PlugmanCommon<'a>,
	pub layout: &'a mut Layout,
	pub tray_bar_parent: WidgetID,
}

impl TrayBar {
	pub fn new(par: TrayBarParams) -> anyhow::Result<TrayBar> {
		let mut tray_bar = Self { slots: Vec::new() };
		let plugin_handles = par.plugins.iter().map(|(handle, _)| handle).collect::<Vec<_>>();

		for plugin_handle in plugin_handles {
			tray_bar.on_register(
				par.layout,
				par.tray_bar_parent,
				plugin_handle,
				par.plugins,
				par.com,
				par.config,
			)?;
		}

		Ok(tray_bar)
	}

	pub fn on_register(
		&mut self,
		layout: &mut Layout,
		tray_bar_parent: WidgetID,
		plugin_handle: PluginHandle,
		plugins: &mut plugman::manager::Plugins,
		com: &PlugmanCommon<'_>,
		config: &GeneralConfig,
	) -> anyhow::Result<()> {
		let slot = TrayBarSlot::new(layout, tray_bar_parent, plugin_handle)?;
		let Some(plugin) = plugins.get_mut(plugin_handle) else {
			layout.remove_widget(slot.id_cell);
			anyhow::bail!("Plugin handle not found");
		};

		if let Err(err) = plugin.mount_tray(plugin::MountTrayParams {
			layout,
			parent: slot.id_cell,
			com,
			config,
		}) {
			layout.remove_widget(slot.id_cell);
			return Err(err);
		}

		self.slots.push(slot);
		Ok(())
	}

	pub fn on_unregister(&mut self, layout: &mut Layout, plugin_handle: PluginHandle) {
		self.slots.retain_mut(|slot| {
			if slot.plugin_handle != plugin_handle {
				return true;
			}

			layout.remove_widget(slot.id_cell);

			false
		});
	}
}
