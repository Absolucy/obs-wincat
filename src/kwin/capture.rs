// SPDX-License-Identifier: MPL-2.0
use super::WindowId;
use crate::GraphicsContext;
use libobs::{
	GS_DYNAMIC, gs_blend_function, gs_blend_state_pop, gs_blend_state_push,
	gs_blend_type_GS_BLEND_INVSRCALPHA, gs_blend_type_GS_BLEND_ONE, gs_color_format,
	gs_color_format_GS_BGRA, gs_color_format_GS_BGRX, gs_color_space, gs_color_space_GS_CS_SRGB,
	gs_draw_sprite, gs_effect_get_param_by_name, gs_effect_get_technique,
	gs_effect_set_texture_srgb, gs_enable_framebuffer_srgb, gs_framebuffer_srgb_enabled,
	gs_technique_begin, gs_technique_begin_pass, gs_technique_end, gs_technique_end_pass,
	gs_texture_create, gs_texture_destroy, gs_texture_set_image, gs_texture_t,
	obs_base_effect_OBS_EFFECT_DEFAULT, obs_get_base_effect,
};
use parking_lot::Mutex;
use pipewire::{
	channel,
	context::ContextRc,
	keys,
	main_loop::MainLoopRc,
	properties::properties,
	spa::{
		self,
		param::{
			ParamType,
			format::{FormatProperties, MediaSubtype, MediaType},
			video::{VideoFormat, VideoInfoRaw},
		},
		pod::{Pod, Value, serialize::PodSerializer},
		utils::{Direction, Fraction, Rectangle, SpaTypes},
	},
	stream::{StreamBox, StreamFlags, StreamState},
};
use std::{
	io::Cursor,
	ptr,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
		mpsc,
	},
	thread,
	time::Duration,
};
use wayland_client::{
	Connection, Dispatch, QueueHandle,
	globals::{GlobalListContents, registry_queue_init},
	protocol::wl_registry::{self, WlRegistry},
};
use wayland_protocols_plasma::screencast::v1::client::{
	zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
	zkde_screencast_unstable_v1::{self, Pointer, ZkdeScreencastUnstableV1},
};

// new() runs on the obs graphics thread, so a kwin that never answers can
// only stall rendering this long
const START_TIMEOUT: Duration = Duration::from_millis(500);

/// One KWin screencast of one window, fed through PipeWire into an OBS
/// texture.
pub struct Capture {
	frame: Arc<Mutex<Frame>>,
	dead: Arc<AtomicBool>,
	quit: channel::Sender<()>,
	texture: *mut gs_texture_t,
	texture_size: (u32, u32),
	texture_format: gs_color_format,
}

// debt: every frame is copied out of pipewire's memfd and uploaded again, about
// 8 MB per 1080p frame. fine for one window; if it ever shows up in a profile,
// negotiate dmabuf and import it with gs_texture_create_from_dmabuf instead
#[derive(Default)]
struct Frame {
	fresh: bool,
	width: u32,
	height: u32,
	stride: u32,
	format: gs_color_format,
	data: Vec<u8>,
}

impl Capture {
	pub fn new(window: &WindowId, cursor: bool, _client_area: bool) -> Result<Self, String> {
		let frame = Arc::new(Mutex::new(Frame::default()));
		let dead = Arc::new(AtomicBool::new(false));
		let (started_tx, started_rx) = mpsc::channel();
		let uuid = window.clone();
		let worker_frame = Arc::clone(&frame);
		let worker_dead = Arc::clone(&dead);
		thread::spawn(move || run_stream(&uuid, cursor, &worker_frame, &worker_dead, &started_tx));
		let quit = started_rx
			.recv_timeout(START_TIMEOUT)
			.map_err(|_| "kwin didn't start the screencast in time".to_owned())??;
		Ok(Self {
			frame,
			dead,
			quit,
			texture: ptr::null_mut(),
			texture_size: (0, 0),
			texture_format: gs_color_format_GS_BGRA,
		})
	}

	/// Uploads the newest frame into the texture. Returns false if this capture
	/// needs rebuilding.
	pub fn poll(&mut self) -> bool {
		if self.dead.load(Ordering::Acquire) {
			return false;
		}
		let _graphics = GraphicsContext::enter();
		let frame = Arc::clone(&self.frame);
		let mut frame = frame.lock();
		if !frame.fresh {
			return true;
		}
		frame.fresh = false;
		self.ensure_texture((frame.width, frame.height), frame.format);
		unsafe { gs_texture_set_image(self.texture, frame.data.as_ptr(), frame.stride, false) };
		true
	}

	fn ensure_texture(&mut self, size: (u32, u32), format: gs_color_format) {
		if !self.texture.is_null() && self.texture_size == size && self.texture_format == format {
			return;
		}
		unsafe {
			if !self.texture.is_null() {
				gs_texture_destroy(self.texture);
			}
			self.texture =
				gs_texture_create(size.0, size.1, format, 1, ptr::null_mut(), GS_DYNAMIC);
		}
		self.texture_size = size;
		self.texture_format = format;
	}

	pub fn size(&self) -> (u32, u32) {
		self.texture_size
	}

	pub fn color_space(&self) -> gs_color_space {
		gs_color_space_GS_CS_SRGB
	}

	/// Draws the last uploaded frame. Must be called inside the graphics
	/// context (i.e. from video_render).
	pub fn render(&self) {
		if self.texture.is_null() {
			return;
		}
		unsafe {
			let effect = obs_get_base_effect(obs_base_effect_OBS_EFFECT_DEFAULT);
			let technique = gs_effect_get_technique(effect, c"Draw".as_ptr());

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
		self.quit.send(()).ok();
		let _graphics = GraphicsContext::enter();
		if !self.texture.is_null() {
			unsafe { gs_texture_destroy(self.texture) };
		}
	}
}

type Started = Result<channel::Sender<()>, String>;

fn run_stream(
	uuid: &str,
	cursor: bool,
	frame: &Arc<Mutex<Frame>>,
	dead: &Arc<AtomicBool>,
	started: &mpsc::Sender<Started>,
) {
	if let Err(err) = stream_until_quit(uuid, cursor, frame, dead, started) {
		dead.store(true, Ordering::Release);
		started.send(Err(err)).ok();
	}
}

fn stream_until_quit(
	uuid: &str,
	cursor: bool,
	frame: &Arc<Mutex<Frame>>,
	dead: &Arc<AtomicBool>,
	started: &mpsc::Sender<Started>,
) -> Result<(), String> {
	// the wayland side has to stay connected for as long as we read the node,
	// kwin ends the stream when this connection goes away
	let (_connection, node) = start_screencast(uuid, cursor)?;

	pipewire::init();
	let main_loop = MainLoopRc::new(None).map_err(|err| err.to_string())?;
	let context = ContextRc::new(&main_loop, None).map_err(|err| err.to_string())?;
	let core = context.connect_rc(None).map_err(|err| err.to_string())?;
	let stream = StreamBox::new(&core, "obs-wincat", properties! {
		*keys::MEDIA_TYPE => "Video",
		*keys::MEDIA_CATEGORY => "Capture",
		*keys::MEDIA_ROLE => "Screen",
	})
	.map_err(|err| err.to_string())?;

	let state_dead = Arc::clone(dead);
	let process_frame = Arc::clone(frame);
	let _listener = stream
		.add_local_listener_with_user_data(VideoInfoRaw::default())
		.state_changed(move |_, _, _, new| match new {
			StreamState::Unconnected | StreamState::Error(_) => {
				state_dead.store(true, Ordering::Release);
			}
			StreamState::Connecting | StreamState::Paused | StreamState::Streaming => {}
		})
		.param_changed(|_, info, id, param| {
			let Some(param) = param else {
				return;
			};
			if id == ParamType::Format.as_raw() {
				info.parse(param).ok();
			}
		})
		.process(move |stream, info| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			copy_frame(&mut buffer, info, &process_frame);
		})
		.register()
		.map_err(|err| err.to_string())?;

	let format = format_pod()?;
	let mut params = [Pod::from_bytes(&format).ok_or("format pod didn't parse")?];
	stream
		.connect(
			Direction::Input,
			Some(node),
			StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.map_err(|err| err.to_string())?;

	let (quit_tx, quit_rx) = channel::channel();
	let quit_loop = main_loop.clone();
	let _quit = quit_rx.attach(main_loop.loop_(), move |()| quit_loop.quit());
	// new() already gave up waiting, nobody would ever tell this loop to quit
	if started.send(Ok(quit_tx)).is_err() {
		return Ok(());
	}
	main_loop.run();
	stream.disconnect().ok();
	Ok(())
}

fn copy_frame(
	buffer: &mut pipewire::buffer::Buffer<'_>,
	info: &VideoInfoRaw,
	frame: &Mutex<Frame>,
) {
	let format = match info.format() {
		VideoFormat::BGRA => gs_color_format_GS_BGRA,
		VideoFormat::BGRx => gs_color_format_GS_BGRX,
		// format hasn't been negotiated yet
		_ => return,
	};
	let Some(data) = buffer.datas_mut().first_mut() else {
		return;
	};
	let chunk = data.chunk();
	let (offset, size, stride) = (
		chunk.offset() as usize,
		chunk.size() as usize,
		chunk.stride(),
	);
	let (width, height) = (info.size().width, info.size().height);
	// gs_texture_set_image reads stride * height bytes no matter what we hand
	// it, and the chunk can briefly disagree with the format mid-resize
	let Ok(stride) = u32::try_from(stride) else {
		return;
	};
	if width == 0
		|| height == 0
		|| stride < width * 4
		|| (stride as usize) * (height as usize) > size
	{
		return;
	}
	let Some(pixels) = data.data().and_then(|data| data.get(offset..offset + size)) else {
		return;
	};
	let mut frame = frame.lock();
	frame.fresh = true;
	frame.width = width;
	frame.height = height;
	frame.stride = stride;
	frame.format = format;
	frame.data.clear();
	frame.data.extend_from_slice(pixels);
}

fn format_pod() -> Result<Vec<u8>, String> {
	let format = spa::pod::object!(
		SpaTypes::ObjectParamFormat,
		ParamType::EnumFormat,
		spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
		spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
		spa::pod::property!(
			FormatProperties::VideoFormat,
			Choice,
			Enum,
			Id,
			VideoFormat::BGRA,
			VideoFormat::BGRA,
			VideoFormat::BGRx
		),
		spa::pod::property!(
			FormatProperties::VideoSize,
			Choice,
			Range,
			Rectangle,
			Rectangle {
				width: 1920,
				height: 1080
			},
			Rectangle {
				width: 1,
				height: 1
			},
			Rectangle {
				width: 8192,
				height: 8192
			}
		),
		spa::pod::property!(
			FormatProperties::VideoFramerate,
			Choice,
			Range,
			Fraction,
			Fraction { num: 60, denom: 1 },
			Fraction { num: 0, denom: 1 },
			Fraction {
				num: 1000,
				denom: 1
			}
		),
	);
	PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(format))
		.map(|(bytes, _)| bytes.into_inner())
		.map_err(|err| err.to_string())
}

#[derive(Default)]
struct Screencast {
	node: Option<Result<u32, String>>,
}

fn start_screencast(uuid: &str, cursor: bool) -> Result<(Connection, u32), String> {
	let connection = Connection::connect_to_env().map_err(|err| err.to_string())?;
	let (globals, mut queue) =
		registry_queue_init::<Screencast>(&connection).map_err(|err| err.to_string())?;
	let handle = queue.handle();
	let screencast: ZkdeScreencastUnstableV1 = globals
		.bind(&handle, 1..=4, ())
		.map_err(|err| err.to_string())?;
	let pointer = match cursor {
		true => Pointer::Embedded,
		false => Pointer::Hidden,
	};
	let _stream = screencast.stream_window(uuid.to_owned(), pointer as u32, &handle, ());
	let mut state = Screencast::default();
	while state.node.is_none() {
		queue
			.blocking_dispatch(&mut state)
			.map_err(|err| err.to_string())?;
	}
	let node = state.node.expect("loop only exits once node is set")?;
	Ok((connection, node))
}

impl Dispatch<WlRegistry, GlobalListContents> for Screencast {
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

impl Dispatch<ZkdeScreencastUnstableV1, ()> for Screencast {
	fn event(
		_state: &mut Self,
		_screencast: &ZkdeScreencastUnstableV1,
		_event: zkde_screencast_unstable_v1::Event,
		_data: &(),
		_connection: &Connection,
		_handle: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for Screencast {
	fn event(
		state: &mut Self,
		_stream: &ZkdeScreencastStreamUnstableV1,
		event: zkde_screencast_stream_unstable_v1::Event,
		_data: &(),
		_connection: &Connection,
		_handle: &QueueHandle<Self>,
	) {
		state.node = match event {
			zkde_screencast_stream_unstable_v1::Event::Created { node } => Some(Ok(node)),
			zkde_screencast_stream_unstable_v1::Event::Failed { error } => Some(Err(error)),
			zkde_screencast_stream_unstable_v1::Event::Closed => {
				Some(Err("kwin closed the screencast".to_owned()))
			}
			_ => return,
		};
	}
}
