// SPDX-License-Identifier: MPL-2.0
use super::WindowId;
use crate::{GraphicsContext, LOG_WARNING, obs_log};
use libobs::{
	gs_blend_function, gs_blend_state_pop, gs_blend_state_push, gs_blend_type_GS_BLEND_INVSRCALPHA,
	gs_blend_type_GS_BLEND_ONE, gs_color_format_GS_BGRA, gs_color_format_GS_RGBA16F,
	gs_color_space, gs_color_space_GS_CS_709_EXTENDED, gs_color_space_GS_CS_709_SCRGB,
	gs_color_space_GS_CS_SRGB, gs_color_space_GS_CS_SRGB_16F, gs_device_loss, gs_draw_sprite,
	gs_effect_get_param_by_name, gs_effect_get_technique, gs_effect_set_float,
	gs_effect_set_texture_srgb, gs_enable_framebuffer_srgb, gs_framebuffer_srgb_enabled,
	gs_get_color_space, gs_get_device_obj, gs_is_monitor_hdr, gs_register_loss_callbacks,
	gs_technique_begin, gs_technique_begin_pass, gs_technique_end, gs_technique_end_pass,
	gs_texture_create, gs_texture_destroy, gs_texture_get_obj, gs_texture_t,
	gs_unregister_loss_callbacks, obs_base_effect_OBS_EFFECT_DEFAULT, obs_get_base_effect,
	obs_get_video_sdr_white_level,
};
use std::{
	ffi::c_void,
	ptr,
	sync::{
		Once, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	thread,
};
use windows::{
	Foundation::Metadata::ApiInformation,
	Graphics::{
		Capture::{
			Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
			GraphicsCaptureItem, GraphicsCaptureSession,
		},
		DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
		SizeInt32,
	},
	Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
	Win32::{
		Foundation::{HWND, POINT, RECT},
		Graphics::{
			Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
			Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
			Dxgi::{
				Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT},
				IDXGIDevice,
			},
			Gdi::{ClientToScreen, MONITOR_DEFAULTTONEAREST, MonitorFromWindow},
		},
		System::WinRT::{
			Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
			Graphics::Capture::IGraphicsCaptureItemInterop,
		},
		UI::WindowsAndMessaging::{GetClientRect, IsIconic, IsWindowVisible},
	},
	core::{HSTRING, Interface, Result, factory, h},
};

/// One Windows Graphics Capture session for one window, drawing into an OBS
/// texture.
pub struct Capture {
	hwnd: HWND,
	client_area: bool,
	format: DXGI_FORMAT,
	device: IDirect3DDevice,
	_item: GraphicsCaptureItem,
	pool: Direct3D11CaptureFramePool,
	session: GraphicsCaptureSession,
	pool_size: SizeInt32,
	texture: *mut gs_texture_t,
	texture_size: (u32, u32),
	// boxed so its address can be the device-loss callback key
	device_lost: Box<AtomicBool>,
}

impl Capture {
	pub fn new(window: &WindowId, cursor: bool, client_area: bool) -> Result<Self> {
		let hwnd = HWND(*window as _);
		let _graphics = GraphicsContext::enter();
		let d3d = obs_d3d_device();
		let device =
			unsafe { CreateDirect3D11DeviceFromDXGIDevice(&d3d.cast::<IDXGIDevice>()?)? }.cast()?;

		let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
		let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };

		let format = pixel_format(hwnd);
		let pool_size = item.Size()?;
		let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
			&device,
			DirectXPixelFormat(format.0),
			2,
			pool_size,
		)?;
		let session = pool.CreateCaptureSession(&item)?;

		if has_session_property(h!("IsBorderRequired")) && borderless_allowed() {
			session.SetIsBorderRequired(false)?;
		}
		if has_session_property(h!("IsCursorCaptureEnabled")) {
			session.SetIsCursorCaptureEnabled(cursor)?;
		}
		if has_session_property(h!("IncludeSecondaryWindows")) {
			session.SetIncludeSecondaryWindows(true)?;
		} else {
			static WARNED: Once = Once::new();
			WARNED.call_once(|| {
				obs_log(
					LOG_WARNING,
					"popups need Windows 11 24H2 or newer, capturing without them",
				);
			});
		}
		session.StartCapture()?;

		let device_lost = Box::new(AtomicBool::new(false));
		let callbacks = gs_device_loss {
			device_loss_release: Some(on_device_loss),
			device_loss_rebuild: Some(on_device_rebuild),
			data: ptr::from_ref::<AtomicBool>(&device_lost).cast_mut().cast(),
		};
		unsafe { gs_register_loss_callbacks(&callbacks) };

		Ok(Self {
			hwnd,
			client_area,
			format,
			device,
			_item: item,
			pool,
			session,
			pool_size,
			texture: ptr::null_mut(),
			texture_size: (0, 0),
			device_lost,
		})
	}

	/// Copies the newest frame into the texture. Returns false if this capture
	/// needs rebuilding.
	pub fn poll(&mut self) -> bool {
		if self.device_lost.load(Ordering::Acquire) {
			return false;
		}
		// hidden counts as gone: byond's "your game is starting" splash gets
		// hidden rather than destroyed when the game opens, and capturing it
		// would freeze on the splash forever
		if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
			return false;
		}
		let _graphics = GraphicsContext::enter();
		// the format is picked per monitor at creation, so moving to/from an
		// hdr monitor needs a fresh session
		if pixel_format(self.hwnd) != self.format {
			return false;
		}
		match self.copy_newest_frame() {
			Ok(()) => true,
			Err(err) => {
				obs_log(LOG_WARNING, &format!("capture failed: {err}"));
				false
			}
		}
	}

	fn copy_newest_frame(&mut self) -> Result<()> {
		let mut newest = None;
		while let Ok(frame) = self.pool.TryGetNextFrame() {
			newest = Some(frame);
		}
		let Some(frame) = newest else {
			return Ok(());
		};

		let content_size = frame.ContentSize()?;
		if content_size != self.pool_size {
			// this frame still has the old buffer size, drop it and wait for a
			// correctly sized one
			drop(frame);
			self.pool.Recreate(
				&self.device,
				DirectXPixelFormat(self.format.0),
				2,
				content_size,
			)?;
			self.pool_size = content_size;
			return Ok(());
		}

		let surface: ID3D11Texture2D = unsafe {
			frame
				.Surface()?
				.cast::<IDirect3DDxgiInterfaceAccess>()?
				.GetInterface()?
		};
		let mut desc = D3D11_TEXTURE2D_DESC::default();
		unsafe { surface.GetDesc(&mut desc) };

		let client_box = match self.client_area {
			true => match client_box(self.hwnd, desc.Width, desc.Height) {
				Some(client_box) => Some(client_box),
				// minimized or mid-resize, keep showing the last frame
				None => return Ok(()),
			},
			false => None,
		};
		let size = client_box.map_or((desc.Width, desc.Height), |b| {
			(b.right - b.left, b.bottom - b.top)
		});
		self.ensure_texture(size);

		let target = unsafe { gs_texture_get_obj(self.texture) };
		let target = unsafe { ID3D11Texture2D::from_raw_borrowed(&target) }
			.expect("gs texture has no d3d11 texture");
		let context = unsafe { obs_d3d_device().GetImmediateContext()? };
		match client_box {
			Some(client_box) => unsafe {
				context.CopySubresourceRegion(target, 0, 0, 0, 0, &surface, 0, Some(&client_box));
			},
			None => unsafe { context.CopyResource(target, &surface) },
		}
		Ok(())
	}

	fn ensure_texture(&mut self, size: (u32, u32)) {
		if !self.texture.is_null() && self.texture_size == size {
			return;
		}
		unsafe {
			if !self.texture.is_null() {
				gs_texture_destroy(self.texture);
			}
			let color_format = match self.format {
				DXGI_FORMAT_R16G16B16A16_FLOAT => gs_color_format_GS_RGBA16F,
				_ => gs_color_format_GS_BGRA,
			};
			self.texture = gs_texture_create(size.0, size.1, color_format, 1, ptr::null_mut(), 0);
		}
		self.texture_size = size;
	}

	pub fn size(&self) -> (u32, u32) {
		self.texture_size
	}

	pub fn color_space(&self) -> gs_color_space {
		match self.format {
			DXGI_FORMAT_R16G16B16A16_FLOAT => gs_color_space_GS_CS_709_EXTENDED,
			_ => gs_color_space_GS_CS_SRGB,
		}
	}

	/// Draws the last copied frame. Must be called inside the graphics context
	/// (i.e. from video_render).
	#[allow(non_upper_case_globals, reason = "bindgen's constant names")]
	pub fn render(&self) {
		if self.texture.is_null() {
			return;
		}
		let hdr = self.format == DXGI_FORMAT_R16G16B16A16_FLOAT;
		let (technique, multiplier) = unsafe {
			match (hdr, gs_get_color_space()) {
				(true, gs_color_space_GS_CS_SRGB | gs_color_space_GS_CS_SRGB_16F) => (
					c"DrawMultiplyTonemap",
					80.0 / obs_get_video_sdr_white_level(),
				),
				(true, gs_color_space_GS_CS_709_EXTENDED) => {
					(c"DrawMultiply", 80.0 / obs_get_video_sdr_white_level())
				}
				(false, gs_color_space_GS_CS_709_SCRGB) => {
					(c"DrawMultiply", obs_get_video_sdr_white_level() / 80.0)
				}
				_ => (c"Draw", 1.0),
			}
		};

		unsafe {
			let effect = obs_get_base_effect(obs_base_effect_OBS_EFFECT_DEFAULT);
			let technique = gs_effect_get_technique(effect, technique.as_ptr());

			let previous_srgb = gs_framebuffer_srgb_enabled();
			gs_enable_framebuffer_srgb(true);
			gs_blend_state_push();
			gs_blend_function(
				gs_blend_type_GS_BLEND_ONE,
				gs_blend_type_GS_BLEND_INVSRCALPHA,
			);

			gs_effect_set_texture_srgb(
				gs_effect_get_param_by_name(effect, c"image".as_ptr()),
				self.texture,
			);
			gs_effect_set_float(
				gs_effect_get_param_by_name(effect, c"multiplier".as_ptr()),
				multiplier,
			);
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
		// Close is an rpc to the capture service, and when dreamseeker exits it
		// can just never come back. we're usually under the graphics lock here,
		// so it gets a throwaway thread instead of freezing all of obs
		let session = self.session.clone();
		let pool = self.pool.clone();
		thread::spawn(move || {
			session.Close().ok();
			pool.Close().ok();
		});
		let _graphics = GraphicsContext::enter();
		unsafe {
			gs_unregister_loss_callbacks(
				ptr::from_ref::<AtomicBool>(&self.device_lost)
					.cast_mut()
					.cast(),
			);
			if !self.texture.is_null() {
				gs_texture_destroy(self.texture);
			}
		}
	}
}

// can fire in the middle of any gs call, even while poll() holds &mut Capture,
// so it only flips a flag. the old device's WGC objects get dropped on the next
// tick when the capture is rebuilt.
unsafe extern "C" fn on_device_loss(data: *mut c_void) {
	unsafe { (*data.cast::<AtomicBool>()).store(true, Ordering::Release) };
}

// libobs calls both callbacks unconditionally, rebuilding happens in tick
// instead
unsafe extern "C" fn on_device_rebuild(_device: *mut c_void, _data: *mut c_void) {}

/// Must be called inside the graphics context.
fn obs_d3d_device() -> ID3D11Device {
	let device = unsafe { gs_get_device_obj() };
	unsafe { ID3D11Device::from_raw_borrowed(&device) }
		.expect("obs has no d3d11 device")
		.clone()
}

/// Must be called inside the graphics context.
fn pixel_format(hwnd: HWND) -> DXGI_FORMAT {
	let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
	match unsafe { gs_is_monitor_hdr(monitor.0) } {
		true => DXGI_FORMAT_R16G16B16A16_FLOAT,
		false => DXGI_FORMAT_B8G8R8A8_UNORM,
	}
}

fn has_session_property(name: &HSTRING) -> bool {
	ApiInformation::IsPropertyPresent(h!("Windows.Graphics.Capture.GraphicsCaptureSession"), name)
		.unwrap_or(false)
}

fn borderless_allowed() -> bool {
	static ALLOWED: OnceLock<bool> = OnceLock::new();
	*ALLOWED.get_or_init(|| {
		GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
			.and_then(|request| request.join())
			.is_ok_and(|status| status == AppCapabilityAccessStatus::Allowed)
	})
}

/// Where the client area sits inside the captured frame, ported from
/// libobs-winrt's `get_client_box`.
fn client_box(hwnd: HWND, width: u32, height: u32) -> Option<D3D11_BOX> {
	let mut client = RECT::default();
	let mut frame = RECT::default();
	let mut upper_left = POINT::default();
	unsafe {
		// iconic is checked twice since the window can minimize between the
		// calls
		if IsIconic(hwnd).as_bool()
			|| GetClientRect(hwnd, &mut client).is_err()
			|| IsIconic(hwnd).as_bool()
		{
			return None;
		}
		if client.right <= 0 || client.bottom <= 0 {
			return None;
		}
		DwmGetWindowAttribute(
			hwnd,
			DWMWA_EXTENDED_FRAME_BOUNDS,
			ptr::from_mut(&mut frame).cast(),
			size_of::<RECT>() as u32,
		)
		.ok()?;
		if !ClientToScreen(hwnd, &mut upper_left).as_bool() {
			return None;
		}
	}

	let left = (upper_left.x - frame.left).max(0) as u32;
	let top = (upper_left.y - frame.top).max(0) as u32;
	let box_width = if width > left {
		(width - left).min(client.right as u32)
	} else {
		1
	};
	let box_height = if height > top {
		(height - top).min(client.bottom as u32)
	} else {
		1
	};
	let client_box = D3D11_BOX {
		left,
		top,
		front: 0,
		right: left + box_width,
		bottom: top + box_height,
		back: 1,
	};
	(client_box.right <= width && client_box.bottom <= height).then_some(client_box)
}
