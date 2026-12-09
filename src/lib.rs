// SPDX-License-Identifier: MPL-2.0
mod script;
mod source;

cfg_select! {
	windows => {
		mod win32;
		use libobs::GS_DEVICE_DIRECT3D_11 as EXPECTED_DEVICE;
		use win32 as platform;
	}
	target_os = "linux" => {
		mod kwin;
		use kwin as platform;
		use libobs::GS_DEVICE_OPENGL as EXPECTED_DEVICE;
	}
}

use libobs::{
	LIBOBS_API_MAJOR_VER, LIBOBS_API_MINOR_VER, LIBOBS_API_PATCH_VER, blog, gs_get_device_type,
	obs_enter_graphics, obs_leave_graphics, obs_module_t,
};
use std::ffi::{CString, c_int};

#[allow(
	clippy::unnecessary_cast,
	reason = "u32 in the linux bindgen output, i32 in the bundled windows bindings"
)]
pub(crate) const LOG_WARNING: c_int = libobs::LOG_WARNING as c_int;
#[cfg(target_os = "linux")]
#[allow(
	clippy::unnecessary_cast,
	reason = "u32 in the linux bindgen output, i32 in the bundled windows bindings"
)]
pub(crate) const LOG_INFO: c_int = libobs::LOG_INFO as c_int;

// libobs insists on handing us this, but nothing here needs it (no locale
// lookups)
#[unsafe(no_mangle)]
pub extern "C" fn obs_module_set_pointer(_module: *mut obs_module_t) {}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_ver() -> u32 {
	(LIBOBS_API_MAJOR_VER << 24) | (LIBOBS_API_MINOR_VER << 16) | LIBOBS_API_PATCH_VER
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_load() -> bool {
	let device_type = {
		let _graphics = GraphicsContext::enter();
		unsafe { gs_get_device_type() }
	};
	// the windows capture treats the device as an ID3D11Device, which would go
	// very badly on opengl
	if device_type != EXPECTED_DEVICE as i32 {
		obs_log(
			LOG_WARNING,
			"unexpected graphics backend, scripted window capture is disabled",
		);
		return true;
	}
	// otherwise every search would fail and log once a second forever
	#[cfg(target_os = "linux")]
	if !kwin::is_available() {
		obs_log(
			LOG_WARNING,
			"not running under KWin, scripted window capture is disabled",
		);
		return true;
	}
	source::register();
	true
}

pub(crate) fn obs_log(level: i32, message: &str) {
	let message = CString::new(format!("[obs-wincat] {message}")).unwrap_or_default();
	unsafe { blog(level, c"%s".as_ptr(), message.as_ptr()) }
}

/// Holds the OBS graphics context until dropped.
pub(crate) struct GraphicsContext;

impl GraphicsContext {
	pub(crate) fn enter() -> Self {
		unsafe { obs_enter_graphics() };
		Self
	}
}

impl Drop for GraphicsContext {
	fn drop(&mut self) {
		unsafe { obs_leave_graphics() };
	}
}
