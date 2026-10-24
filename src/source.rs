// SPDX-License-Identifier: MPL-2.0
use crate::{
	GraphicsContext,
	capture::Capture,
	obs_log,
	script::{self, DEFAULT_SCRIPT, Selector},
};
use libobs::{
	LOG_WARNING, OBS_SOURCE_CUSTOM_DRAW, OBS_SOURCE_SRGB, OBS_SOURCE_VIDEO, gs_color_space,
	gs_color_space_GS_CS_SRGB, gs_effect_t, obs_data_get_bool, obs_data_get_string,
	obs_data_set_default_bool, obs_data_set_default_string, obs_data_t,
	obs_icon_type_OBS_ICON_TYPE_WINDOW_CAPTURE, obs_properties_add_bool, obs_properties_add_text,
	obs_properties_create, obs_properties_t, obs_property_text_set_info_type,
	obs_register_source_s, obs_source_info, obs_source_showing, obs_source_t,
	obs_source_type_OBS_SOURCE_TYPE_INPUT, obs_text_info_type_OBS_TEXT_INFO_ERROR,
	obs_text_type_OBS_TEXT_INFO, obs_text_type_OBS_TEXT_MULTILINE,
};
use libobs_window_helper::{WindowSearchMode, get_all_windows};
use parking_lot::Mutex;
use std::{
	ffi::{CStr, CString, c_char, c_void},
	slice,
	sync::{
		Arc,
		atomic::{AtomicU32, Ordering},
	},
	thread::{self, JoinHandle},
	time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;

const SEARCH_INTERVAL: Duration = Duration::from_secs(1);

pub fn register() {
	// every field is a nullable pointer or a plain integer, so all-zero is a
	// valid "unset"
	let mut info: obs_source_info = unsafe { std::mem::zeroed() };
	info.id = c"wincat_capture".as_ptr();
	info.type_ = obs_source_type_OBS_SOURCE_TYPE_INPUT;
	info.output_flags = OBS_SOURCE_VIDEO | OBS_SOURCE_CUSTOM_DRAW | OBS_SOURCE_SRGB;
	info.icon_type = obs_icon_type_OBS_ICON_TYPE_WINDOW_CAPTURE;
	info.get_name = Some(get_name);
	info.create = Some(create);
	info.destroy = Some(destroy);
	info.get_width = Some(get_width);
	info.get_height = Some(get_height);
	info.get_defaults = Some(get_defaults);
	info.get_properties = Some(get_properties);
	info.update = Some(update);
	info.hide = Some(hide);
	info.video_tick = Some(video_tick);
	info.video_render = Some(video_render);
	info.video_get_color_space = Some(video_get_color_space);
	unsafe { obs_register_source_s(&info, size_of::<obs_source_info>()) };
}

// get_width/get_height/get_properties come in from the ui thread while tick
// runs on the graphics thread, so every callback only ever gets a shared
// reference
struct Source {
	source: *mut obs_source_t,
	width: AtomicU32,
	height: AtomicU32,
	script_error: Mutex<Option<String>>,
	state: Mutex<State>,
}

struct State {
	// None while the script is broken, until it gets edited
	selector: Option<Arc<Selector>>,
	search: Option<JoinHandle<SearchResult>>,
	cursor: bool,
	client_area: bool,
	capture: Option<Capture>,
	// a window WGC refused once, so the search doesn't retry (and log) it every
	// second
	failed_window: Option<HWND>,
	next_search: Instant,
}

impl Source {
	fn update(&self, settings: *mut obs_data_t) {
		let script = unsafe { CStr::from_ptr(obs_data_get_string(settings, c"script".as_ptr())) }
			.to_string_lossy();
		// compiled outside the lock so a slow script can't hold up a render on
		// another thread
		let selector = match script::compile(&script) {
			Ok(selector) => {
				*self.script_error.lock() = None;
				Some(Arc::new(selector))
			}
			Err(err) => {
				self.report_script_error(&err);
				None
			}
		};
		let mut state = self.state.lock();
		state.cursor = unsafe { obs_data_get_bool(settings, c"cursor".as_ptr()) };
		state.client_area = unsafe { obs_data_get_bool(settings, c"client_area".as_ptr()) };
		state.failed_window = None;
		state.next_search = Instant::now();
		// detach any search still running the old script, its answer is stale
		state.search = None;
		state.selector = selector;
		let old_capture = state.capture.take();
		drop(state);
		// dropping a capture enters the graphics context, which must never
		// happen under the state lock
		drop(old_capture);
		self.store_size((0, 0));
	}

	fn tick(&self) {
		if !unsafe { obs_source_showing(self.source) } {
			return;
		}
		// lock order is always graphics context, then state. render arrives
		// already holding the graphics context (sometimes on another thread,
		// e.g. obs-websocket screenshots) and then locks state, so
		// locking state first here could deadlock. the capture's own nested
		// enters are fine, it's reentrant.
		let _graphics = GraphicsContext::enter();
		let mut state = self.state.lock();
		if let Some(capture) = &mut state.capture
			&& !(capture.window_visible() && capture.poll())
		{
			state.capture = None;
		}
		if state.capture.is_none() {
			self.search(&mut state);
		}
		let size = state.capture.as_ref().map_or((0, 0), Capture::size);
		drop(state);
		self.store_size(size);
	}

	fn search(&self, state: &mut State) {
		if let Some(search) = state.search.take_if(|search| search.is_finished()) {
			self.finish_search(state, search.join());
		}
		let now = Instant::now();
		if state.capture.is_some() || state.search.is_some() || now < state.next_search {
			return;
		}
		state.next_search = now + SEARCH_INTERVAL;
		let Some(selector) = state.selector.clone() else {
			return;
		};
		state.search = Some(thread::spawn(move || find_window(&selector)));
	}

	fn finish_search(&self, state: &mut State, result: thread::Result<SearchResult>) {
		match result {
			Ok(Ok(Some(hwnd))) => {
				let hwnd = HWND(hwnd as _);
				if state.failed_window == Some(hwnd) {
					return;
				}
				match Capture::new(hwnd, state.cursor, state.client_area) {
					Ok(capture) => state.capture = Some(capture),
					Err(err) => {
						obs_log(
							LOG_WARNING,
							&format!("could not capture the picked window: {err}"),
						);
						state.failed_window = Some(hwnd);
					}
				}
			}
			Ok(Ok(None)) => {}
			Ok(Err(SearchError::List(err))) => {
				obs_log(LOG_WARNING, &format!("listing windows failed: {err}"));
			}
			Ok(Err(SearchError::Script(err))) => {
				self.report_script_error(&err);
				state.selector = None;
			}
			Err(_) => obs_log(LOG_WARNING, "window search thread panicked"),
		}
	}

	fn report_script_error(&self, err: &mlua::Error) {
		let message = err.to_string();
		obs_log(LOG_WARNING, &format!("script error: {message}"));
		*self.script_error.lock() = Some(message);
	}

	fn store_size(&self, (width, height): (u32, u32)) {
		self.width.store(width, Ordering::Relaxed);
		self.height.store(height, Ordering::Relaxed);
	}
}

enum SearchError {
	List(String),
	Script(mlua::Error),
}

// HWND isn't Send, so the window comes back as a plain integer
type SearchResult = Result<Option<usize>, SearchError>;

// runs on its own thread: listing reads every process's command line and exe
// version info, which measured ~10 ms for 27 windows and would stall rendering
// once a second
fn find_window(selector: &Selector) -> SearchResult {
	let windows = get_all_windows(WindowSearchMode::ExcludeMinimized)
		.map_err(|err| SearchError::List(err.to_string()))?;
	let target = selector
		.find_target(&windows)
		.map_err(SearchError::Script)?;
	Ok(target.map(|hwnd| hwnd.0 as usize))
}

unsafe fn source<'a>(data: *mut c_void) -> &'a Source {
	unsafe { &*data.cast::<Source>() }
}

unsafe extern "C" fn get_name(_type_data: *mut c_void) -> *const c_char {
	c"Scripted Window Capture".as_ptr()
}

unsafe extern "C" fn create(
	settings: *mut obs_data_t,
	obs_source: *mut obs_source_t,
) -> *mut c_void {
	let source = Box::new(Source {
		source: obs_source,
		width: AtomicU32::new(0),
		height: AtomicU32::new(0),
		script_error: Mutex::new(None),
		state: Mutex::new(State {
			selector: None,
			search: None,
			cursor: true,
			client_area: false,
			capture: None,
			failed_window: None,
			next_search: Instant::now(),
		}),
	});
	source.update(settings);
	Box::into_raw(source).cast()
}

unsafe extern "C" fn destroy(data: *mut c_void) {
	drop(unsafe { Box::from_raw(data.cast::<Source>()) });
}

unsafe extern "C" fn get_width(data: *mut c_void) -> u32 {
	unsafe { source(data) }.width.load(Ordering::Relaxed)
}

unsafe extern "C" fn get_height(data: *mut c_void) -> u32 {
	unsafe { source(data) }.height.load(Ordering::Relaxed)
}

unsafe extern "C" fn get_defaults(settings: *mut obs_data_t) {
	let script = CString::new(DEFAULT_SCRIPT).expect("default script has no nul bytes");
	unsafe {
		obs_data_set_default_string(settings, c"script".as_ptr(), script.as_ptr());
		obs_data_set_default_bool(settings, c"cursor".as_ptr(), true);
		obs_data_set_default_bool(settings, c"client_area".as_ptr(), false);
	}
}

unsafe extern "C" fn get_properties(data: *mut c_void) -> *mut obs_properties_t {
	unsafe {
		let props = obs_properties_create();
		obs_properties_add_text(
			props,
			c"script".as_ptr(),
			c"Script".as_ptr(),
			obs_text_type_OBS_TEXT_MULTILINE,
		);
		obs_properties_add_bool(props, c"cursor".as_ptr(), c"Capture Cursor".as_ptr());
		obs_properties_add_bool(props, c"client_area".as_ptr(), c"Client Area".as_ptr());
		// data is null when obs asks for the properties of the source type
		// rather than a source
		if let Some(error) = data
			.cast::<Source>()
			.as_ref()
			.and_then(|source| source.script_error.lock().clone())
		{
			let error = CString::new(error.replace('\0', "")).unwrap_or_default();
			let property = obs_properties_add_text(
				props,
				c"script_error".as_ptr(),
				error.as_ptr(),
				obs_text_type_OBS_TEXT_INFO,
			);
			obs_property_text_set_info_type(property, obs_text_info_type_OBS_TEXT_INFO_ERROR);
		}
		props
	}
}

unsafe extern "C" fn update(data: *mut c_void, settings: *mut obs_data_t) {
	unsafe { source(data) }.update(settings);
}

unsafe extern "C" fn hide(data: *mut c_void) {
	let source = unsafe { source(data) };
	// take it out first, the drop enters the graphics context and can't happen
	// under the state lock
	let capture = source.state.lock().capture.take();
	drop(capture);
	source.store_size((0, 0));
}

unsafe extern "C" fn video_tick(data: *mut c_void, _seconds: f32) {
	unsafe { source(data) }.tick();
}

unsafe extern "C" fn video_render(data: *mut c_void, _effect: *mut gs_effect_t) {
	if let Some(capture) = &unsafe { source(data) }.state.lock().capture {
		capture.render();
	}
}

// same pick as window capture: our space if obs wants it, otherwise obs's last
// preference
unsafe extern "C" fn video_get_color_space(
	data: *mut c_void,
	count: usize,
	preferred_spaces: *const gs_color_space,
) -> gs_color_space {
	let capture_space = unsafe { source(data) }
		.state
		.lock()
		.capture
		.as_ref()
		.map_or(gs_color_space_GS_CS_SRGB, Capture::color_space);
	let preferred = match count {
		0 => &[],
		_ => unsafe { slice::from_raw_parts(preferred_spaces, count) },
	};
	match preferred.contains(&capture_space) {
		true => capture_space,
		false => preferred.last().copied().unwrap_or(capture_space),
	}
}
