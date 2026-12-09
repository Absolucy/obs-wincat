// SPDX-License-Identifier: MPL-2.0
mod capture;

pub use capture::Capture;

use crate::script::Window;
use libobs_window_helper::{WindowSearchMode, get_all_windows};

// HWND isn't Send, and the id has to cross from the search thread, so it
// travels as a plain integer
pub type WindowId = usize;

// reads every process's command line and exe version info, which measured
// ~10 ms for 27 windows, so it only ever runs on the search thread
pub fn list_windows() -> Result<Vec<Window>, String> {
	let windows =
		get_all_windows(WindowSearchMode::ExcludeMinimized).map_err(|err| err.to_string())?;
	Ok(windows
		.into_iter()
		.map(|window| Window {
			id: window.handle.0 as usize,
			title: window.title,
			class: window.class,
			path: Some(window.full_exe),
			pid: window.pid,
			product: window.product_name,
			cmdline: window.cmd_line,
		})
		.collect())
}
