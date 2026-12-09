// SPDX-License-Identifier: MPL-2.0
use crate::platform::WindowId;
use mlua::{Error, Function, Lua, Result, Value, VmState};
use parking_lot::Mutex;
use std::{
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};

/// What a script gets to see about a window, filled in by the platform's
/// window list.
pub struct Window {
	pub id: WindowId,
	pub title: Option<String>,
	pub class: Option<String>,
	pub path: Option<String>,
	pub pid: u32,
	pub product: Option<String>,
	pub cmdline: Option<String>,
}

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
	/// Calls `pick` on each window in order and returns the index of the first
	/// one it says yes to.
	pub fn find_target(&self, windows: &[Window]) -> Result<Option<usize>> {
		*self.deadline.lock() = Instant::now() + TIME_LIMIT;
		for (index, window) in windows.iter().enumerate() {
			let exe = window
				.path
				.as_deref()
				.and_then(|path| Path::new(path).file_name())
				.map(|name| name.to_string_lossy());
			let table = self.lua.create_table()?;
			table.set("title", window.title.as_deref())?;
			table.set("class", window.class.as_deref())?;
			table.set("exe", exe.as_deref())?;
			table.set("path", window.path.as_deref())?;
			table.set("pid", window.pid)?;
			table.set("product", window.product.as_deref())?;
			table.set("cmdline", window.cmdline.as_deref())?;
			match self.pick.call::<Value>(table)? {
				Value::Nil | Value::Boolean(false) => {}
				_ => return Ok(Some(index)),
			}
		}
		Ok(None)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn window(exe: &str, title: &str) -> Window {
		Window {
			id: WindowId::default(),
			title: Some(title.to_owned()),
			class: None,
			path: Some(format!("/apps/{exe}")),
			pid: 1,
			product: None,
			cmdline: None,
		}
	}

	#[test]
	fn picks_first_match() {
		let selector = compile(r#"function pick(w) return w.exe == "a.exe" end"#).unwrap();
		let windows = [
			window("b.exe", "x"),
			window("a.exe", "y"),
			window("a.exe", "z"),
		];
		assert_eq!(selector.find_target(&windows).unwrap(), Some(1));
	}

	#[test]
	fn no_match_is_none() {
		let selector = compile(r#"function pick(w) return w.title == "nope" end"#).unwrap();
		assert_eq!(selector.find_target(&[window("a.exe", "x")]).unwrap(), None);
	}

	#[test]
	fn infinite_loop_times_out() {
		let selector = compile("function pick(w) while true do end end").unwrap();
		assert!(selector.find_target(&[window("a.exe", "x")]).is_err());
	}

	#[test]
	fn missing_pick_is_rejected() {
		assert!(compile("function choose(w) return true end").is_err());
	}
}
