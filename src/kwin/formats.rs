// SPDX-License-Identifier: MPL-2.0
use libobs::{gs_color_format, gs_color_format_GS_BGRA, gs_color_format_GS_BGRX};
use pipewire::spa::{
	buffer::DataType,
	param::{
		ParamType,
		format::{FormatProperties, MediaSubtype, MediaType},
		video::VideoFormat,
	},
	pod::{ChoiceValue, Object, Property, PropertyFlags, Value, serialize::PodSerializer},
	sys::SPA_PARAM_BUFFERS_dataType,
	utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes},
};
use std::io::Cursor;

/// "Let the driver figure out the layout", for exporters that don't do
/// explicit modifiers.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// One pixel layout, as pipewire, the kernel and libobs each spell it.
pub struct PixelFormat {
	pub spa: VideoFormat,
	pub drm: u32,
	pub gs: gs_color_format,
}

pub const PIXEL_FORMATS: [PixelFormat; 2] = [
	PixelFormat {
		spa: VideoFormat::BGRA,
		drm: u32::from_le_bytes(*b"AR24"),
		gs: gs_color_format_GS_BGRA,
	},
	PixelFormat {
		spa: VideoFormat::BGRx,
		drm: u32::from_le_bytes(*b"XR24"),
		gs: gs_color_format_GS_BGRX,
	},
];

pub fn pixel_format(spa: VideoFormat) -> Option<&'static PixelFormat> {
	PIXEL_FORMATS.iter().find(|format| format.spa == spa)
}

/// The modifiers libobs can import one pixel format's dmabufs with.
pub struct DmabufModifiers {
	pub spa: VideoFormat,
	pub modifiers: Vec<u64>,
}

/// EnumFormat params, dmabuf ones first since pipewire goes with the earliest
/// match, then plain memory as the fallback.
pub fn format_params(dmabuf: &[DmabufModifiers]) -> Result<Vec<Vec<u8>>, String> {
	let memory = format_object(
		Value::Choice(ChoiceValue::Id(Choice(
			ChoiceFlags::empty(),
			ChoiceEnum::Enum {
				default: Id(VideoFormat::BGRA.as_raw()),
				alternatives: PIXEL_FORMATS
					.iter()
					.map(|format| Id(format.spa.as_raw()))
					.collect(),
			},
		))),
		None,
	);
	dmabuf
		.iter()
		.map(|format| format_object(Value::Id(Id(format.spa.as_raw())), Some(&format.modifiers)))
		.chain([memory])
		.map(serialize)
		.collect()
}

fn format_object(video_format: Value, modifiers: Option<&[u64]>) -> Object {
	let mut properties = vec![
		property(
			FormatProperties::MediaType,
			Value::Id(Id(MediaType::Video.as_raw())),
		),
		property(
			FormatProperties::MediaSubtype,
			Value::Id(Id(MediaSubtype::Raw.as_raw())),
		),
		property(FormatProperties::VideoFormat, video_format),
		property(
			FormatProperties::VideoSize,
			Value::Choice(ChoiceValue::Rectangle(Choice(
				ChoiceFlags::empty(),
				ChoiceEnum::Range {
					default: Rectangle {
						width: 1920,
						height: 1080,
					},
					min: Rectangle {
						width: 1,
						height: 1,
					},
					max: Rectangle {
						width: 8192,
						height: 8192,
					},
				},
			))),
		),
		property(
			FormatProperties::VideoFramerate,
			Value::Choice(ChoiceValue::Fraction(Choice(
				ChoiceFlags::empty(),
				ChoiceEnum::Range {
					default: Fraction { num: 60, denom: 1 },
					min: Fraction { num: 0, denom: 1 },
					max: Fraction {
						num: 1000,
						denom: 1,
					},
				},
			))),
		),
	];
	if let Some(modifiers) = modifiers {
		// modifiers go over the wire as signed longs, the bits are what matter
		let modifiers: Vec<i64> = modifiers.iter().map(|&modifier| modifier as i64).collect();
		properties.push(Property {
			key: FormatProperties::VideoModifier.as_raw(),
			// mandatory so kwin can't pick memory for this entry, don't-fixate
			// so it picks the modifier rather than us
			flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
			value: Value::Choice(ChoiceValue::Long(Choice(
				ChoiceFlags::empty(),
				ChoiceEnum::Enum {
					default: modifiers[0],
					alternatives: modifiers,
				},
			))),
		});
	}
	Object {
		type_: SpaTypes::ObjectParamFormat.as_raw(),
		id: ParamType::EnumFormat.as_raw(),
		properties,
	}
}

/// The Buffers param that tells kwin what kind of memory to hand us for the
/// format it just picked.
pub fn buffers_param(dmabuf: bool) -> Result<Vec<u8>, String> {
	let data_types = match dmabuf {
		true => 1 << DataType::DmaBuf.as_raw(),
		false => (1 << DataType::MemFd.as_raw()) | (1 << DataType::MemPtr.as_raw()),
	};
	serialize(Object {
		type_: SpaTypes::ObjectParamBuffers.as_raw(),
		id: ParamType::Buffers.as_raw(),
		properties: vec![Property {
			key: SPA_PARAM_BUFFERS_dataType,
			flags: PropertyFlags::empty(),
			value: Value::Int(data_types),
		}],
	})
}

fn property(key: FormatProperties, value: Value) -> Property {
	Property {
		key: key.as_raw(),
		flags: PropertyFlags::empty(),
		value,
	}
}

fn serialize(object: Object) -> Result<Vec<u8>, String> {
	PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
		.map(|(bytes, _)| bytes.into_inner())
		.map_err(|err| err.to_string())
}
