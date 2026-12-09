// SPDX-License-Identifier: MPL-2.0
use crate::script::Window;
use std::fs;
use wayland_client::{
	Connection, Dispatch, QueueHandle,
	globals::{GlobalListContents, registry_queue_init},
	protocol::wl_registry::{self, WlRegistry},
};
use wayland_protocols_plasma::plasma_window_management::client::{
	org_kde_plasma_window::{self, OrgKdePlasmaWindow},
	org_kde_plasma_window_management::{self, OrgKdePlasmaWindowManagement, State},
};

// v16 still announces windows with window_with_uuid, v17 swapped that for a
// stacking order request
const WINDOW_MANAGEMENT_VERSION: u32 = 16;

#[derive(Default)]
struct PlasmaWindow {
	uuid: String,
	title: Option<String>,
	app_id: Option<String>,
	pid: u32,
	minimized: bool,
}

#[derive(Default)]
struct Listing {
	windows: Vec<PlasmaWindow>,
}

/// Whether the compositor has the KWin-only protocols the capture needs.
pub fn is_available() -> bool {
	let Ok(connection) = Connection::connect_to_env() else {
		return false;
	};
	let Ok((globals, _queue)) = registry_queue_init::<Listing>(&connection) else {
		return false;
	};
	let globals = globals.contents().clone_list();
	[
		"org_kde_plasma_window_management",
		"zkde_screencast_unstable_v1",
	]
	.iter()
	.all(|wanted| globals.iter().any(|global| global.interface == *wanted))
}

/// Every mapped, non-minimized window KWin knows about.
pub fn list_windows() -> Result<Vec<Window>, String> {
	let connection = Connection::connect_to_env().map_err(|err| err.to_string())?;
	let (globals, mut queue) =
		registry_queue_init::<Listing>(&connection).map_err(|err| err.to_string())?;
	let handle = queue.handle();
	let _management: OrgKdePlasmaWindowManagement = globals
		.bind(
			&handle,
			WINDOW_MANAGEMENT_VERSION..=WINDOW_MANAGEMENT_VERSION,
			(),
		)
		.map_err(|err| err.to_string())?;
	let mut listing = Listing::default();
	// one for the window announcements, one for each window's properties
	for _ in 0..2 {
		queue
			.roundtrip(&mut listing)
			.map_err(|err| err.to_string())?;
	}
	Ok(listing
		.windows
		.into_iter()
		.filter(|window| !window.minimized)
		.map(|window| {
			let path = fs::read_link(format!("/proc/{}/exe", window.pid))
				.ok()
				.map(|path| path.to_string_lossy().into_owned());
			let cmdline = fs::read(format!("/proc/{}/cmdline", window.pid))
				.ok()
				.map(|cmdline| cmdline_to_string(&cmdline));
			Window {
				id: window.uuid,
				title: window.title,
				class: window.app_id,
				path,
				pid: window.pid,
				product: None,
				cmdline,
			}
		})
		.collect())
}

// args are NUL-separated, with a trailing NUL
fn cmdline_to_string(cmdline: &[u8]) -> String {
	String::from_utf8_lossy(cmdline.strip_suffix(b"\0").unwrap_or(cmdline)).replace('\0', " ")
}

impl Dispatch<WlRegistry, GlobalListContents> for Listing {
	fn event(
		_state: &mut Self,
		_registry: &WlRegistry,
		_event: wl_registry::Event,
		_data: &GlobalListContents,
		_connection: &Connection,
		_handle: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for Listing {
	fn event(
		listing: &mut Self,
		management: &OrgKdePlasmaWindowManagement,
		event: org_kde_plasma_window_management::Event,
		_data: &(),
		_connection: &Connection,
		handle: &QueueHandle<Self>,
	) {
		let org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } = event else {
			return;
		};
		let index = listing.windows.len();
		management.get_window_by_uuid(uuid.clone(), handle, index);
		listing.windows.push(PlasmaWindow {
			uuid,
			..PlasmaWindow::default()
		});
	}
}

impl Dispatch<OrgKdePlasmaWindow, usize> for Listing {
	fn event(
		listing: &mut Self,
		_plasma_window: &OrgKdePlasmaWindow,
		event: org_kde_plasma_window::Event,
		index: &usize,
		_connection: &Connection,
		_handle: &QueueHandle<Self>,
	) {
		let window = &mut listing.windows[*index];
		match event {
			org_kde_plasma_window::Event::TitleChanged { title } => window.title = Some(title),
			org_kde_plasma_window::Event::AppIdChanged { app_id } => window.app_id = Some(app_id),
			org_kde_plasma_window::Event::PidChanged { pid } => window.pid = pid,
			org_kde_plasma_window::Event::StateChanged { flags } => {
				window.minimized = flags & State::Minimized as u32 != 0;
			}
			_ => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::cmdline_to_string;

	#[test]
	fn cmdline_args_become_spaces() {
		assert_eq!(
			cmdline_to_string(b"dreamseeker\0-trusted\0game.dmb\0"),
			"dreamseeker -trusted game.dmb"
		);
	}
}
