// SPDX-License-Identifier: MPL-2.0
use libobs_window_helper::WindowInfo;
use mlua::{Error, Function, Lua, Result, Value, VmState};
use parking_lot::Mutex;
use std::{
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;

pub const DEFAULT_SCRIPT: &str = r#"function pick(w)
	return w.exe == "notepad.exe"
end
"#;

// runs on the obs render thread, so a `while true do end` would freeze obs
// (again on every launch)
const TIME_LIMIT: Duration = Duration::from_millis(100);

pub struct Selector {
	lua: Lua,
	pick: Function,
	deadline: Arc<Mutex<Instant>>,
}

pub fn compile(source: &str) -> Result<Selector> {
	let lua = Lua::new();
	lua.sandbox(true)?;

	let deadline = Arc::new(Mutex::new(Instant::now() + TIME_LIMIT));
	let interrupt_deadline = Arc::clone(&deadline);
	lua.set_interrupt(move |_| {
		if Instant::now() > *interrupt_deadline.lock() {
			return Err(Error::runtime("script took longer than 100 ms"));
		}
		Ok(VmState::Continue)
	});

	lua.load(source).set_name("=script").exec()?;
	// `select` would've been nicer, but it's a luau builtin and would always
	// "exist"
	let pick = lua
		.globals()
		.get::<Option<Function>>("pick")?
		.ok_or_else(|| Error::runtime("script must define a `pick(w)` function"))?;
	Ok(Selector {
		lua,
		pick,
		deadline,
	})
}

impl Selector {
	/// Calls `pick` on each window in order and returns the first one it says
	/// yes to.
	pub fn find_target(&self, windows: &[WindowInfo]) -> Result<Option<HWND>> {
		*self.deadline.lock() = Instant::now() + TIME_LIMIT;
		for window in windows {
			let exe = Path::new(&window.full_exe)
				.file_name()
				.map(|name| name.to_string_lossy());
			let table = self.lua.create_table()?;
			table.set("title", window.title.as_deref())?;
			table.set("class", window.class.as_deref())?;
			table.set("exe", exe.as_deref())?;
			table.set("path", window.full_exe.as_str())?;
			table.set("pid", window.pid)?;
			table.set("product", window.product_name.as_deref())?;
			table.set("cmdline", window.cmd_line.as_deref())?;
			match self.pick.call::<Value>(table)? {
				Value::Nil | Value::Boolean(false) => {}
				_ => return Ok(Some(window.handle)),
			}
		}
		Ok(None)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn window(handle: usize, exe: &str, title: &str) -> WindowInfo {
		WindowInfo {
			full_exe: format!(r"C:\Apps\{exe}"),
			obs_id: String::new(),
			handle: HWND(handle as _),
			pid: 1,
			title: Some(title.to_owned()),
			class: None,
			product_name: None,
			monitor: None,
			intersects: None,
			cmd_line: None,
			is_game: false,
		}
	}

	#[test]
	fn picks_first_match() {
		let selector = compile(r#"function pick(w) return w.exe == "a.exe" end"#).unwrap();
		let windows = [
			window(1, "b.exe", "x"),
			window(2, "a.exe", "y"),
			window(3, "a.exe", "z"),
		];
		assert_eq!(selector.find_target(&windows).unwrap(), Some(HWND(2 as _)));
	}

	#[test]
	fn no_match_is_none() {
		let selector = compile(r#"function pick(w) return w.title == "nope" end"#).unwrap();
		assert_eq!(
			selector.find_target(&[window(1, "a.exe", "x")]).unwrap(),
			None
		);
	}

	#[test]
	fn infinite_loop_times_out() {
		let selector = compile("function pick(w) while true do end end").unwrap();
		assert!(selector.find_target(&[window(1, "a.exe", "x")]).is_err());
	}

	#[test]
	fn missing_pick_is_rejected() {
		assert!(compile("function choose(w) return true end").is_err());
	}
}
