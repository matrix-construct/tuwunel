use super::{COMPATIBLE, Class, Marker};

#[test]
fn class_bytes_are_pinned() {
	let pinned = [
		(COMPATIBLE, 1),
		(Class::Compatible { reap: true }, 2),
		(Class::ReadOnly, 3),
		(Class::Incompatible, 4),
	];

	for (class, byte) in pinned {
		assert_eq!(u8::from(class), byte, "{class:?} encodes as {byte}");
		assert_eq!(Class::try_from(byte), Ok(class), "{byte} decodes as {class:?}");
	}
}

#[test]
fn unknown_class_bytes_refuse() {
	for byte in [0, 5, 9, 255] {
		assert_eq!(Class::try_from(byte), Err(byte), "{byte} is no class");
	}
}

#[test]
fn marker_displays_its_name() {
	let marker = Marker::new("x_step", COMPATIBLE);

	assert_eq!(marker.to_string(), "x_step");
	assert_eq!(marker.name, "x_step");
	assert_eq!(marker.class, COMPATIBLE);
}
