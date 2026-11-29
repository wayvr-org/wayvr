use crate::util::networking::{self, http_client};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use wlx_common::config_io;

pub type PanelUuid = uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PanelCatalogEntry {
	// folder name in get_gui_root()/{name}/ (for example ~/.config/wayvr/theme/gui/{name}/)
	// example "my_panel"
	pub name: String,

	// example: "My panel"
	pub display_name: String,
	pub created_at: String,
	pub modified_at: String,
	pub version: u32,
	pub description: String,
	pub author: String,
}

pub enum PanelEntry {
	CatalogEntry(PanelCatalogEntry),
	SingleXmlFile {
		// gui/theme/{name}.xml
		name: String,
	},
}

impl PanelEntry {
	pub fn get_name(&self) -> &String {
		match self {
			PanelEntry::CatalogEntry(entry) => &entry.name,
			PanelEntry::SingleXmlFile { name } => name,
		}
	}
}

impl PanelCatalogEntry {
	pub fn get_destination_dir(&self) -> PathBuf {
		config_io::get_gui_root().join(&self.name)
	}

	pub fn get_metadata_path(&self) -> PathBuf {
		config_io::get_gui_root().join("metadata.json")
	}

	pub fn is_installed(&self) -> anyhow::Result<bool> {
		Ok(std::fs::exists(self.get_destination_dir())?)
	}

	pub fn save_metadata(&self) -> anyhow::Result<()> {
		let json = serde_json::to_string_pretty(self)?;
		std::fs::write(self.get_metadata_path(), json)?;
		Ok(())
	}

	pub fn remove(&self) {
		let dir = self.get_destination_dir();
		let _dont_care = std::fs::remove_dir_all(dir);
	}
}

#[derive(Clone, Debug, Deserialize)]
pub struct PanelCatalog {
	pub version: u32,
	pub r#type: String,
	pub entries: Vec<PanelCatalogEntry>,
}

impl PanelCatalog {
	fn validate(&self) -> anyhow::Result<()> {
		if self.version != 1 {
			anyhow::bail!("Unsupported version");
		}

		if self.r#type != "wayvr_panels" {
			anyhow::bail!("Unsupported type");
		}
		Ok(())
	}
}

pub async fn request_catalog() -> anyhow::Result<PanelCatalog> {
	log::info!("Fetching panel list");

	let res = http_client::get_simple(&format!("{}/catalog.json", networking::WAYVR_URL_PANELS_ROOT)).await?;
	let catalog = res.into_json::<PanelCatalog>()?;
	catalog.validate()?;

	Ok(catalog)
}

fn read_entry(path_metadata: &PathBuf) -> anyhow::Result<PanelCatalogEntry> {
	let json = std::fs::read_to_string(path_metadata)?;
	let entry = serde_json::from_str::<PanelCatalogEntry>(&json)?;
	Ok(entry)
}

pub fn get_entries_from_disk() -> Vec<PanelEntry> {
	let mut entries = Vec::new();

	let Ok(dir_entries) = std::fs::read_dir(config_io::get_gui_root()) else {
		return Vec::new();
	};

	for entry in dir_entries.flatten() {
		let path = entry.path();
		let is_file = path.is_file();
		let is_dir = path.is_dir();
		let is_xml = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("xml"));
		let Some(name) = path
			.file_stem()
			.and_then(|name| name.to_str())
			.filter(|name| !name.starts_with('.'))
		else {
			continue;
		};

		let mut entry: Option<PanelEntry> = None;

		if is_file && is_xml {
			// single-file panel, nothing fancy
			// example: ~/.config/wayvr/theme/gui/my_panel.xml
			entry = Some(PanelEntry::SingleXmlFile { name: name.into() })
		}

		// TODO: do we need to support this??
		/*
		let dir_has_panel_xml = path.join("panel.xml").is_file();
		if is_dir && dir_has_panel_xml {
			entry = Some(PanelEntry::DirPanelXml { name: name.into() })
		}
		*/

		if is_dir {
			let path_metadata = path.join("metadata.json");
			if path_metadata.exists() {
				match read_entry(&path_metadata) {
					Ok(ok) => entry = Some(PanelEntry::CatalogEntry(ok)),
					Err(e) => {
						log::error!("Failed to read entry: {:?}", e);
					}
				}
			}
		}

		if let Some(entry) = entry {
			entries.push(entry);
		}
	}

	entries.sort_by(|a, b| a.get_name().cmp(b.get_name()));

	// TODO: do we need this?
	entries.dedup_by(|a, b| a.get_name() == b.get_name());

	entries
}
