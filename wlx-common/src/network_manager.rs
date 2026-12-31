#[derive(Debug)]
pub enum DeviceStatus {
	Connected,
	Unavailable,
	Disconnected,
	Other,
}

#[derive(Debug)]
pub enum DeviceVariant {
	Wifi,
	Wireguard,
	Ethernet,
	Loopback,
	Other,
}

#[derive(Debug)]
pub struct Device {
	pub name: String,
	pub variant: DeviceVariant,
	pub status: DeviceStatus,
}

async fn run_command(process_name: &str, args: &[&str]) -> anyhow::Result<String> {
	let output = smol::process::Command::new(process_name).args(args).output().await?;

	if !output.status.success() {
		anyhow::bail!(
			"Failed to run process {}: {}",
			process_name,
			output.status.code().unwrap_or(-1)
		);
	}

	Ok(String::from_utf8(output.stdout)?)
}

fn parse_dev_status(s: &str) -> DeviceStatus {
	if s.contains("connected") {
		return DeviceStatus::Connected;
	}

	if s.contains("unavailable") {
		return DeviceStatus::Unavailable;
	}

	if s.contains("disconnected") {
		return DeviceStatus::Disconnected;
	}

	DeviceStatus::Other
}

fn parse_dev_variant(v: &str) -> DeviceVariant {
	if v.contains("wifi") {
		return DeviceVariant::Wifi;
	}
	if v.contains("wireguard") {
		return DeviceVariant::Wireguard;
	}
	if v.contains("ethernet") {
		return DeviceVariant::Ethernet;
	}
	if v.contains("loopback") {
		return DeviceVariant::Loopback;
	}

	DeviceVariant::Other
}

pub async fn device_list() -> anyhow::Result<Vec<Device>> {
	let output = run_command("nmcli", &["--terse", "device"]).await?;

	let mut devs = Vec::new();

	for line in output.lines() {
		log::info!("{}", line);

		let parts: Vec<&str> = line.split(":").collect();
		let [dev_name, dev_variant, dev_status, ..] = parts.as_slice() else {
			log::error!("failed to parse line \"{line}\"");
			continue;
		};

		devs.push(Device {
			name: String::from(*dev_name),
			variant: parse_dev_variant(dev_variant),
			status: parse_dev_status(dev_status),
		})
	}

	Ok(devs)
}
