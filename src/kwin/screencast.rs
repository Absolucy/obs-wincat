// SPDX-License-Identifier: MPL-2.0
use wayland_client::{
	Connection, Dispatch, QueueHandle,
	globals::{GlobalListContents, registry_queue_init},
	protocol::wl_registry::{self, WlRegistry},
};
use wayland_protocols_plasma::screencast::v1::client::{
	zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
	zkde_screencast_unstable_v1::{self, Pointer, ZkdeScreencastUnstableV1},
};

#[derive(Default)]
struct Screencast {
	node: Option<Result<u32, String>>,
}

/// Asks KWin to stream one window, and returns the PipeWire node it lands on.
/// The connection has to stay alive for as long as the node is read, KWin
/// ends the stream when it goes away.
pub fn start(uuid: &str, cursor: bool) -> Result<(Connection, u32), String> {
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
