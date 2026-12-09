// SPDX-License-Identifier: MPL-2.0
use super::{
	WindowId,
	formats::{DRM_FORMAT_MOD_INVALID, DmabufModifiers, PIXEL_FORMATS},
	stream::{self, Command, DmabufFrame, Shared},
};
use crate::{GraphicsContext, LOG_INFO, LOG_WARNING, obs_log};
use libobs::{
	GS_DYNAMIC, bfree, gs_blend_function, gs_blend_state_pop, gs_blend_state_push,
	gs_blend_type_GS_BLEND_INVSRCALPHA, gs_blend_type_GS_BLEND_ONE, gs_color_format,
	gs_color_format_GS_BGRA, gs_color_space, gs_color_space_GS_CS_SRGB,
	gs_dmabuf_flags_GS_DMABUF_FLAG_IMPLICIT_MODIFIERS_SUPPORTED, gs_draw_sprite,
	gs_effect_get_param_by_name, gs_effect_get_technique, gs_effect_set_texture,
	gs_effect_set_texture_srgb, gs_enable_framebuffer_srgb, gs_framebuffer_srgb_enabled,
	gs_query_dmabuf_capabilities, gs_query_dmabuf_modifiers_for_format, gs_technique_begin,
	gs_technique_begin_pass, gs_technique_end, gs_technique_end_pass, gs_texture_create,
	gs_texture_create_from_dmabuf, gs_texture_destroy, gs_texture_set_image, gs_texture_t,
	obs_base_effect_OBS_EFFECT_DEFAULT, obs_get_base_effect,
};
use pipewire::channel;
use std::{
	ffi::c_int,
	os::fd::AsRawFd,
	ptr, slice,
	sync::{Arc, atomic::Ordering},
};

/// One KWin screencast of one window, fed through PipeWire into an OBS
/// texture.
pub struct Capture {
	shared: Arc<Shared>,
	commands: channel::Sender<Command>,
	dmabuf_enabled: bool,
	texture: *mut gs_texture_t,
	texture_size: (u32, u32),
	texture_format: gs_color_format,
	// dmabuf imports can't be written to, so memory frames need a fresh texture
	texture_is_dmabuf: bool,
}

impl Capture {
	pub fn new(window: &WindowId, cursor: bool, _client_area: bool) -> Result<Self, String> {
		let dmabuf = {
			let _graphics = GraphicsContext::enter();
			dmabuf_modifiers()
		};
		let dmabuf_enabled = !dmabuf.is_empty();
		let shared = Arc::new(Shared::default());
		let commands = stream::spawn(window.clone(), cursor, dmabuf, Arc::clone(&shared))?;
		Ok(Self {
			shared,
			commands,
			dmabuf_enabled,
			texture: ptr::null_mut(),
			texture_size: (0, 0),
			texture_format: gs_color_format_GS_BGRA,
			texture_is_dmabuf: false,
		})
	}

	/// Puts the newest frame into the texture. Returns false if this capture
	/// needs rebuilding.
	pub fn poll(&mut self) -> bool {
		if self.shared.dead.load(Ordering::Acquire) {
			return false;
		}
		let _graphics = GraphicsContext::enter();
		let dmabuf = self.shared.dmabuf.lock().take();
		if let Some(frame) = dmabuf {
			self.import_dmabuf(&frame);
		}
		let shared = Arc::clone(&self.shared);
		let mut memory = shared.memory.lock();
		if memory.fresh {
			memory.fresh = false;
			self.ensure_memory_texture((memory.width, memory.height), memory.format);
			unsafe {
				gs_texture_set_image(self.texture, memory.data.as_ptr(), memory.stride, false);
			}
		}
		true
	}

	fn import_dmabuf(&mut self, frame: &DmabufFrame) {
		let fds: Vec<c_int> = frame
			.planes
			.iter()
			.map(|plane| plane.fd.as_raw_fd())
			.collect();
		let strides: Vec<u32> = frame.planes.iter().map(|plane| plane.stride).collect();
		let offsets: Vec<u32> = frame.planes.iter().map(|plane| plane.offset).collect();
		let modifiers = vec![frame.modifier; frame.planes.len()];
		let texture = unsafe {
			gs_texture_create_from_dmabuf(
				frame.width,
				frame.height,
				frame.format.drm,
				frame.format.gs,
				frame.planes.len() as u32,
				fds.as_ptr(),
				strides.as_ptr(),
				offsets.as_ptr(),
				match frame.modifier {
					DRM_FORMAT_MOD_INVALID => ptr::null(),
					_ => modifiers.as_ptr(),
				},
			)
		};
		if texture.is_null() {
			// keeps showing the last good frame until memory frames show up
			if self.dmabuf_enabled {
				obs_log(
					LOG_WARNING,
					"couldn't import a dmabuf frame, falling back to copying frames",
				);
				self.commands.send(Command::DisableDmabuf).ok();
				self.dmabuf_enabled = false;
			}
			return;
		}
		if !self.texture_is_dmabuf {
			obs_log(
				LOG_INFO,
				&format!("receiving dmabuf frames, modifier {:#x}", frame.modifier),
			);
		}
		self.destroy_texture();
		self.texture = texture;
		self.texture_size = (frame.width, frame.height);
		self.texture_format = frame.format.gs;
		self.texture_is_dmabuf = true;
	}

	fn ensure_memory_texture(&mut self, size: (u32, u32), format: gs_color_format) {
		if !self.texture.is_null()
			&& !self.texture_is_dmabuf
			&& self.texture_size == size
			&& self.texture_format == format
		{
			return;
		}
		if self.texture.is_null() || self.texture_is_dmabuf {
			obs_log(LOG_INFO, "receiving frames through memory copies");
		}
		self.destroy_texture();
		self.texture =
			unsafe { gs_texture_create(size.0, size.1, format, 1, ptr::null_mut(), GS_DYNAMIC) };
		self.texture_size = size;
		self.texture_format = format;
		self.texture_is_dmabuf = false;
	}

	/// Must be called inside the graphics context.
	fn destroy_texture(&mut self) {
		if !self.texture.is_null() {
			unsafe { gs_texture_destroy(self.texture) };
			self.texture = ptr::null_mut();
		}
	}

	pub fn size(&self) -> (u32, u32) {
		self.texture_size
	}

	pub fn color_space(&self) -> gs_color_space {
		gs_color_space_GS_CS_SRGB
	}

	/// Draws the last frame. Must be called inside the graphics context (i.e.
	/// from video_render).
	pub fn render(&self) {
		if self.texture.is_null() {
			return;
		}
		unsafe {
			let effect = obs_get_base_effect(obs_base_effect_OBS_EFFECT_DEFAULT);
			let technique = gs_effect_get_technique(effect, c"Draw".as_ptr());

			// a dmabuf import keeps the buffer's own non-srgb gl format, so the
			// sampler can't decode it. skip the encode too and the bytes go
			// through untouched, same as obs's own pipewire capture
			let srgb = !self.texture_is_dmabuf;
			let previous_srgb = gs_framebuffer_srgb_enabled();
			gs_enable_framebuffer_srgb(srgb);
			gs_blend_state_push();
			gs_blend_function(
				gs_blend_type_GS_BLEND_ONE,
				gs_blend_type_GS_BLEND_INVSRCALPHA,
			);

			let image = gs_effect_get_param_by_name(effect, c"image".as_ptr());
			match srgb {
				true => gs_effect_set_texture_srgb(image, self.texture),
				false => gs_effect_set_texture(image, self.texture),
			}
			for pass in 0..gs_technique_begin(technique) {
				if gs_technique_begin_pass(technique, pass) {
					gs_draw_sprite(self.texture, 0, 0, 0);
					gs_technique_end_pass(technique);
				}
			}
			gs_technique_end(technique);

			gs_blend_state_pop();
			gs_enable_framebuffer_srgb(previous_srgb);
		}
	}
}

impl Drop for Capture {
	fn drop(&mut self) {
		// not joined: we're usually under the graphics lock here, and the
		// worker tears down the stream on its own once its loop wakes up
		self.commands.send(Command::Quit).ok();
		let _graphics = GraphicsContext::enter();
		self.destroy_texture();
	}
}

// debt: no explicit sync. kwin can start drawing the next frame into a buffer
// we're still sampling, same as obs's own capture before pipewire 1.2. if
// frames ever tear, negotiate SPA_META_SyncTimeline like obs does
/// Which of our pixel formats libobs can import as dmabufs, and with which
/// modifiers. Must be called inside the graphics context.
fn dmabuf_modifiers() -> Vec<DmabufModifiers> {
	let mut flags = 0;
	let mut drm_formats = ptr::null_mut();
	let mut format_count = 0;
	let queried =
		unsafe { gs_query_dmabuf_capabilities(&mut flags, &mut drm_formats, &mut format_count) };
	let supported = match (queried, format_count) {
		(true, 1..) => unsafe { slice::from_raw_parts(drm_formats, format_count) }.to_vec(),
		_ => Vec::new(),
	};
	unsafe { bfree(drm_formats.cast()) };
	let implicit = flags & gs_dmabuf_flags_GS_DMABUF_FLAG_IMPLICIT_MODIFIERS_SUPPORTED != 0;
	PIXEL_FORMATS
		.iter()
		.filter(|format| supported.contains(&format.drm))
		.map(|format| {
			let mut modifiers = format_modifiers(format.drm);
			if implicit {
				modifiers.push(DRM_FORMAT_MOD_INVALID);
			}
			DmabufModifiers {
				spa: format.spa,
				modifiers,
			}
		})
		.filter(|format| !format.modifiers.is_empty())
		.collect()
}

fn format_modifiers(drm_format: u32) -> Vec<u64> {
	let mut modifiers = ptr::null_mut();
	let mut count = 0;
	let queried =
		unsafe { gs_query_dmabuf_modifiers_for_format(drm_format, &mut modifiers, &mut count) };
	let result = match (queried, count) {
		(true, 1..) => unsafe { slice::from_raw_parts(modifiers, count) }.to_vec(),
		_ => Vec::new(),
	};
	unsafe { bfree(modifiers.cast()) };
	result
}
