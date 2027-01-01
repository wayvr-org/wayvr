use wgui::layout::{Layout, WidgetID};

use crate::{config::GeneralConfig, plugman::manager::PlugmanCommon};

pub struct MountTrayParams<'a> {
	pub layout: &'a mut Layout,
	pub parent: WidgetID,
	pub com: &'a PlugmanCommon<'a>,
	pub config: &'a GeneralConfig,
}

pub struct MountPopupParams<'a> {
	pub layout: &'a mut Layout,
	pub parent: WidgetID,
	pub com: &'a PlugmanCommon<'a>,
}

pub trait PluginTrait {
	fn load(&mut self) -> anyhow::Result<()>;
	fn unload(&mut self) -> anyhow::Result<()>;
	fn config_changed(&mut self, _config: &GeneralConfig) {}

	fn mount_tray(&mut self, _par: MountTrayParams) -> anyhow::Result<Option<()> /* nothing YET */> {
		Ok(None)
	}

	fn mount_popup(&mut self, _par: MountPopupParams) -> anyhow::Result<Option<()> /* nothing YET */> {
		Ok(None)
	}
}
