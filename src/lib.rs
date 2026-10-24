// SPDX-License-Identifier: MPL-2.0
mod capture;
mod script;
mod source;

use libobs::{
	GS_DEVICE_DIRECT3D_11, LIBOBS_API_MAJOR_VER, LIBOBS_API_MINOR_VER, LIBOBS_API_PATCH_VER,
	LOG_WARNING, blog, gs_get_device_type, obs_enter_graphics, obs_leave_graphics, obs_module_t,
};
use std::ffi::CString;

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
	// the capture code treats the device as an ID3D11Device, which would go
	// very badly on opengl
	if device_type != GS_DEVICE_DIRECT3D_11 as i32 {
		obs_log(
			LOG_WARNING,
			"not running on Direct3D 11, scripted window capture is disabled",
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
