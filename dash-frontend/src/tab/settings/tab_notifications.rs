use glam::Vec2;
use wlx_common::config::SettingType;

use crate::tab::settings::{
	SettingsMountParams, SettingsTab,
	macros::{options_category, options_checkbox, options_slider, options_value_xy},
};

pub struct State {}

impl SettingsTab for State {
	fn update(&mut self, _par: &mut crate::views::ViewUpdateParams, _extra: &super::UpdateExtra) -> anyhow::Result<()> {
		Ok(())
	}
}

impl State {
	pub fn mount(par: SettingsMountParams) -> anyhow::Result<State> {
		let c = options_category(
			par.mp,
			par.id_parent,
			"APP_SETTINGS.NOTIFICATIONS",
			"@/dashboard/notification.svg",
			0,
		)?;

		options_checkbox(par.mp, c, SettingType::NotificationsEnabled)?;
		options_checkbox(par.mp, c, SettingType::NotificationsSoundEnabled)?;

		options_slider(
			par.mp,
			c,
			SettingType::NotificationsDistance,
			0.3,
			2.0,
			0.1,
			Some("m"),
			None,
		)?;

		options_slider(
			par.mp,
			c,
			SettingType::NotificationsScale,
			0.2,
			2.5,
			0.1,
			Some("%"),
			Some(100.0),
		)?;

		options_slider(
			par.mp,
			c,
			SettingType::NotificationsTextScale,
			0.5,
			2.0,
			0.25,
			Some("%"),
			Some(100.0),
		)?;
		options_value_xy(
			par.mp,
			c,
			SettingType::NotificationsShift,
			Vec2::splat(0.0),
			Vec2::splat(1.0),
			Vec2::splat(0.25),
		)?;

		Ok(State {})
	}
}
