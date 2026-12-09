// SPDX-License-Identifier: MPL-2.0
mod capture;
mod formats;
mod screencast;
mod stream;
mod windows;

pub use capture::Capture;
pub use windows::{is_available, list_windows};

/// KWin's internal window uuid.
pub type WindowId = String;
