use chrono::Timelike;
use pure_rust_locales::Locale;
use std::{cell::RefCell, rc::Rc, time::Duration};
use wgui::{
	components::button::ComponentButton,
	i18n::Translation,
	layout::{LayoutTask, LayoutTasks, WidgetID},
	parser::{Fetchable, ParseDocumentParams},
};

use crate::{
	config::GeneralConfig,
	plugman::{
		manager::RegisterPluginParams,
		plugin::{MountTrayParams, PluginTrait},
	},
};

#[derive(Default)]
struct TrayState {
	clock_12h: bool,
	id_label_time: WidgetID,
	id_label_date: WidgetID,
	locale: Locale,
}

fn update_label(state: &TrayState, l_tasks: &LayoutTasks) {
	let now = chrono::Local::now();
	let hours = now.hour();
	let minutes = now.minute();

	let text_time = if state.clock_12h {
		let hours_am_pm = (hours + 11) % 12 + 1;
		let suffix = if hours >= 12 { "PM" } else { "AM" };
		format!("{hours_am_pm:02}:{minutes:02} {suffix}")
	} else {
		format!("{hours:02}:{minutes:02}")
	};

	let text_date = now.format_localized("%x", state.locale).to_string();

	l_tasks.push(LayoutTask::LabelSetText(
		state.id_label_time,
		Translation::from_raw_text(text_time),
	));

	l_tasks.push(LayoutTask::LabelSetText(
		state.id_label_date,
		Translation::from_raw_text(text_date),
	));
}

async fn ticker(state: Rc<RefCell<TrayState>>, l_tasks: LayoutTasks) {
	loop {
		update_label(&state.borrow(), &l_tasks);

		let now = chrono::Local::now();

		// wait till the next system minute
		smol::Timer::after(
			Duration::from_secs(60 - u64::from(now.second())) - Duration::from_nanos(u64::from(now.nanosecond())),
		)
		.await;
	}
}

pub struct Plugin {
	state: Option<Rc<RefCell<TrayState>>>,
	task_ticker: Option<smol::Task<()>>,
	l_tasks: Option<LayoutTasks>,
}

impl Plugin {
	pub fn new(par: &RegisterPluginParams) -> Plugin {
		Self {
			task_ticker: None,
			l_tasks: None,
			state: None,
		}
	}
}

impl PluginTrait for Plugin {
	fn load(&mut self) -> anyhow::Result<()> {
		log::debug!("Plugin loaded!");

		Ok(())
	}

	fn unload(&mut self) -> anyhow::Result<()> {
		log::debug!("Plugin unloaded!");

		Ok(())
	}

	fn config_changed(&mut self, config: &GeneralConfig) {
		let Some(state) = &self.state else {
			return;
		};

		let mut state = state.borrow_mut();
		if state.clock_12h == config.clock_12h {
			return;
		}

		state.clock_12h = config.clock_12h;

		if let Some(l_tasks) = &self.l_tasks {
			update_label(&state, l_tasks);
		}
	}

	fn mount_tray(&mut self, par: MountTrayParams) -> anyhow::Result<Option<()>> {
		let doc_params = ParseDocumentParams::builtin("plugins/dash_clock/tray.xml");
		let ps = wgui::parser::parse_from_assets(&doc_params, par.layout, par.parent)?;

		let _button = ps.fetch_component_as::<ComponentButton>("button")?;
		let id_label_time = ps.get_widget_id("label_time")?;
		let id_label_date = ps.get_widget_id("label_date")?;

		let locale = {
			let i18n = par.layout.state.globals.i18n();
			Locale::try_from(i18n.get_locale().to_string().as_str()).unwrap_or(Locale::en_US)
		};

		let state = Rc::new(RefCell::new(TrayState {
			clock_12h: par.config.clock_12h,
			locale,
			id_label_time,
			id_label_date,
		}));

		self.state = Some(state.clone());

		let task = ticker(state, par.layout.tasks.clone());
		self.l_tasks = Some(par.layout.tasks.clone());
		self.task_ticker = Some(par.com.executor.spawn(task));

		Ok(Some(()))
	}
}
