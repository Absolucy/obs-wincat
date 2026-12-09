// SPDX-License-Identifier: MPL-2.0
use super::{
	formats::{DmabufModifiers, PixelFormat, buffers_param, format_params, pixel_format},
	screencast,
};
use libobs::gs_color_format;
use parking_lot::Mutex;
use pipewire::{
	buffer::Buffer,
	channel,
	context::ContextRc,
	keys,
	main_loop::MainLoopRc,
	properties::properties,
	spa::{
		buffer::{ChunkFlags, Data, DataType},
		param::{
			ParamType,
			video::{VideoFlags, VideoInfoRaw},
		},
		pod::Pod,
		utils::Direction,
	},
	stream::{StreamFlags, StreamRc, StreamState},
};
use std::{
	os::fd::{BorrowedFd, OwnedFd},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
		mpsc,
	},
	thread,
	time::Duration,
};

// the caller is the obs graphics thread, so a kwin that never answers can only
// stall rendering this long
const START_TIMEOUT: Duration = Duration::from_millis(500);

/// What the PipeWire thread hands over to the capture. The thread only ever
/// takes these locks, never the graphics context.
#[derive(Default)]
pub struct Shared {
	pub memory: Mutex<MemoryFrame>,
	pub dmabuf: Mutex<Option<DmabufFrame>>,
	pub dead: AtomicBool,
}

// the vec is kept around between frames so a steady stream doesn't allocate
#[derive(Default)]
pub struct MemoryFrame {
	pub fresh: bool,
	pub width: u32,
	pub height: u32,
	pub stride: u32,
	pub format: gs_color_format,
	pub data: Vec<u8>,
}

pub struct DmabufFrame {
	pub width: u32,
	pub height: u32,
	pub format: &'static PixelFormat,
	pub modifier: u64,
	pub planes: Vec<Plane>,
}

pub struct Plane {
	pub fd: OwnedFd,
	pub stride: u32,
	pub offset: u32,
}

pub enum Command {
	Quit,
	// libobs couldn't import a dmabuf, so renegotiate down to memory
	DisableDmabuf,
}

/// Starts streaming the window on its own thread, and waits until KWin has
/// either started the stream or refused.
pub fn spawn(
	uuid: String,
	cursor: bool,
	dmabuf: Vec<DmabufModifiers>,
	shared: Arc<Shared>,
) -> Result<channel::Sender<Command>, String> {
	let (started_tx, started_rx) = mpsc::channel();
	thread::spawn(move || {
		if let Err(err) = stream_until_quit(&uuid, cursor, &dmabuf, &shared, &started_tx) {
			shared.dead.store(true, Ordering::Release);
			started_tx.send(Err(err)).ok();
		}
	});
	started_rx
		.recv_timeout(START_TIMEOUT)
		.map_err(|_| "kwin didn't start the screencast in time".to_owned())?
}

fn stream_until_quit(
	uuid: &str,
	cursor: bool,
	dmabuf: &[DmabufModifiers],
	shared: &Arc<Shared>,
	started: &mpsc::Sender<Result<channel::Sender<Command>, String>>,
) -> Result<(), String> {
	let (_connection, node) = screencast::start(uuid, cursor)?;

	pipewire::init();
	let main_loop = MainLoopRc::new(None).map_err(|err| err.to_string())?;
	let context = ContextRc::new(&main_loop, None).map_err(|err| err.to_string())?;
	let core = context.connect_rc(None).map_err(|err| err.to_string())?;
	let stream = StreamRc::new(core, "obs-wincat", properties! {
		*keys::MEDIA_TYPE => "Video",
		*keys::MEDIA_CATEGORY => "Capture",
		*keys::MEDIA_ROLE => "Screen",
	})
	.map_err(|err| err.to_string())?;

	let state_shared = Arc::clone(shared);
	let process_shared = Arc::clone(shared);
	let _listener = stream
		.add_local_listener_with_user_data(VideoInfoRaw::default())
		.state_changed(move |_, _, _, new| match new {
			StreamState::Unconnected | StreamState::Error(_) => {
				state_shared.dead.store(true, Ordering::Release);
			}
			StreamState::Connecting | StreamState::Paused | StreamState::Streaming => {}
		})
		.param_changed(|stream, info, id, param| {
			let Some(param) = param else {
				return;
			};
			if id != ParamType::Format.as_raw() || info.parse(param).is_err() {
				return;
			}
			// kwin decides memory or dmabuf per format, and only says which by
			// whether the format it picked carries a modifier
			let Ok(buffers) = buffers_param(info.flags().contains(VideoFlags::MODIFIER)) else {
				return;
			};
			if let Some(buffers) = Pod::from_bytes(&buffers) {
				stream.update_params(&mut [buffers]).ok();
			}
		})
		.process(move |stream, info| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			hand_over(&mut buffer, info, &process_shared);
		})
		.register()
		.map_err(|err| err.to_string())?;

	let formats = format_params(dmabuf)?;
	stream
		.connect(
			Direction::Input,
			Some(node),
			StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
			&mut pods(&formats)?,
		)
		.map_err(|err| err.to_string())?;

	let (commands_tx, commands_rx) = channel::channel();
	let command_loop = main_loop.clone();
	let command_stream = stream.clone();
	let _commands = commands_rx.attach(main_loop.loop_(), move |command| match command {
		Command::Quit => command_loop.quit(),
		Command::DisableDmabuf => {
			if let Ok(formats) = format_params(&[])
				&& let Ok(mut params) = pods(&formats)
			{
				command_stream.update_params(&mut params).ok();
			}
		}
	});
	// spawn() already gave up waiting, nobody would ever tell this loop to quit
	if started.send(Ok(commands_tx)).is_err() {
		return Ok(());
	}
	main_loop.run();
	stream.disconnect().ok();
	Ok(())
}

fn pods(params: &[Vec<u8>]) -> Result<Vec<&Pod>, String> {
	params
		.iter()
		.map(|bytes| Pod::from_bytes(bytes).ok_or_else(|| "a format pod didn't parse".to_owned()))
		.collect()
}

fn hand_over(buffer: &mut Buffer<'_>, info: &VideoInfoRaw, shared: &Shared) {
	// format hasn't been negotiated yet
	let Some(format) = pixel_format(info.format()) else {
		return;
	};
	let (width, height) = (info.size().width, info.size().height);
	let datas = buffer.datas_mut();
	let Some(first) = datas.first() else {
		return;
	};
	if width == 0
		|| height == 0
		|| first.chunk().size() == 0
		|| first.chunk().flags().contains(ChunkFlags::CORRUPTED)
	{
		return;
	}
	if first.type_() == DataType::DmaBuf {
		let Some(planes) = dmabuf_planes(datas) else {
			return;
		};
		*shared.dmabuf.lock() = Some(DmabufFrame {
			width,
			height,
			format,
			modifier: info.modifier(),
			planes,
		});
	} else {
		copy_memory(&mut datas[0], width, height, format, shared);
	}
}

// the fds get duplicated because the buffer goes straight back to kwin once
// this callback returns, and the import only happens on the next obs tick
fn dmabuf_planes(datas: &[Data]) -> Option<Vec<Plane>> {
	datas
		.iter()
		.filter(|data| data.type_() == DataType::DmaBuf)
		.map(|data| {
			// SAFETY: the fd belongs to a buffer we have dequeued, so pipewire
			// keeps it open until we hand the buffer back
			let fd = unsafe { BorrowedFd::borrow_raw(data.fd()) }
				.try_clone_to_owned()
				.ok()?;
			Some(Plane {
				fd,
				stride: u32::try_from(data.chunk().stride()).ok()?,
				offset: data.chunk().offset(),
			})
		})
		.collect()
}

fn copy_memory(data: &mut Data, width: u32, height: u32, format: &PixelFormat, shared: &Shared) {
	let chunk = data.chunk();
	let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
	// gs_texture_set_image reads stride * height bytes no matter what we hand
	// it, and the chunk can briefly disagree with the format mid-resize
	let Ok(stride) = u32::try_from(chunk.stride()) else {
		return;
	};
	if stride < width * 4 || (stride as usize) * (height as usize) > size {
		return;
	}
	let Some(pixels) = data.data().and_then(|data| data.get(offset..offset + size)) else {
		return;
	};
	let mut frame = shared.memory.lock();
	frame.fresh = true;
	frame.width = width;
	frame.height = height;
	frame.stride = stride;
	frame.format = format.gs;
	frame.data.clear();
	frame.data.extend_from_slice(pixels);
}
