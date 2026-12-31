use super::run_dm_tests;
use dmi::{
	error::DmiError,
	icon::{Icon, IconState},
};
use image::RgbaImage;
use rayon::iter::{
	IndexedParallelIterator, IntoParallelRefIterator, ParallelExtend, ParallelIterator,
};
use std::{
	fs::{File, read_dir},
	io::BufReader,
	path::Path,
};

const SHEET_SIZES: &str = "iconforge_sizes.txt";

#[test]
#[cfg(feature = "ffi")]
fn iconforge() {
	let tmp = Path::new("tests/dm/tmp");
	tmp_cleanup(tmp);
	run_dm_tests("iconforge", false);
	let sizes =
		std::fs::read_to_string(tmp.join(SHEET_SIZES)).expect("missing IconForge sheet sizes");
	assert!(
		!sizes.trim().is_empty(),
		"no IconForge sheet sizes requested"
	);

	let mut differences = Vec::new();
	let mut compare = |reference: &Path, output: &Path| {
		if let Some(diff) = compare_dmis(reference, output) {
			differences.push(format!(
				"icon {} differs from {}:\n{diff}",
				output.display(),
				reference.display()
			));
		}
	};

	for size in sizes.lines() {
		let dm = tmp.join(format!("iconforge_dm_{size}.dmi"));
		let rust = tmp.join(format!("iconforge_rust_{size}.dmi"));
		let headless = tmp.join(format!("headless_iconforge_rust_{size}.dmi"));
		compare(&dm, &rust);
		compare(&rust, &headless);
	}
	compare(
		&tmp.join("iconforge_valid_headless_copied.dmi"),
		&tmp.join("iconforge_valid_headless.dmi"),
	);
	let gags = Path::new("tests/dm/rsc/iconforge_gags_dm.dmi");
	compare(gags, &tmp.join("iconforge_gags_rust.dmi"));

	if !differences.is_empty() {
		panic!(
			"icons were found to differ:\n\n---\n{}",
			differences.join("\n\n---\n")
		)
	} else {
		println!("no icons differ!");
		tmp_cleanup(tmp);
	}
}

fn tmp_cleanup(tmp: &Path) {
	std::fs::create_dir_all(tmp).unwrap();
	for entry in read_dir(tmp).unwrap() {
		let entry = entry.unwrap();
		let name = entry.file_name();
		let Some(name) = name.to_str() else { continue };
		// Windows can open a stale sheet even if its filename differs in case.
		#[cfg(windows)]
		let name = name.to_ascii_lowercase();
		if name == SHEET_SIZES
			|| (name.ends_with(".dmi")
				&& (name.starts_with("iconforge_") || name.starts_with("headless_iconforge_")))
		{
			std::fs::remove_file(entry.path()).unwrap();
		}
	}
}

fn compare_dmis(dm_path: &Path, rust_path: &Path) -> Option<String> {
	println!(
		"Comparing {} and {}",
		dm_path.display(),
		rust_path.display()
	);
	let dm = dmi_from_path(dm_path).unwrap();
	let rust = dmi_from_path(rust_path).unwrap();
	compare_icons(&dm, &rust)
}

fn compare_icons(dm: &Icon, rust: &Icon) -> Option<String> {
	if (dm.width, dm.height) != (rust.width, rust.height) {
		return Some(format!(
			"DMI dimensions differ: dm {}x{}, Rust {}x{}",
			dm.width, dm.height, rust.width, rust.height
		));
	}
	let same_order = dm
		.states
		.iter()
		.map(|s| &s.name)
		.eq(rust.states.iter().map(|s| &s.name));
	let mut differences: Vec<_> = dm
		.states
		.par_iter()
		.enumerate()
		.filter_map(|(index, state)| {
			let other = if same_order {
				&rust.states[index]
			} else if let Some(other) = matching_state(dm, index, rust) {
				other
			} else {
				return Some(format!(
					"icon state {} (index {index}):\ndoes not exist in rust",
					state.name
				));
			};
			compare_states(state, other)
				.map(|diff| format!("icon state {} (index {index}):\n{diff}\n", state.name))
		})
		.collect();

	if dm.version != rust.version {
		differences.push(format!(
			"DMI version differs: dm {:?}, Rust {:?}",
			dm.version, rust.version
		));
	}
	if !same_order {
		differences.push(String::from("icon state order differs\n"));
		for (index, state) in rust.states.iter().enumerate() {
			if matching_state(rust, index, dm).is_none() {
				differences.push(format!(
					"icon state {} (index {index}):\ndoes not exist in dm",
					state.name
				));
			}
		}
	}
	(!differences.is_empty()).then(|| differences.join("\n"))
}

// A standing state and its movement variant can share a name.
fn matching_state<'a>(icon: &Icon, index: usize, other: &'a Icon) -> Option<&'a IconState> {
	let name = &icon.states[index].name;
	let occurrence = icon.states[..index]
		.iter()
		.filter(|s| &s.name == name)
		.count();
	other
		.states
		.iter()
		.filter(|s| &s.name == name)
		.nth(occurrence)
}

fn compare_states(dm: &IconState, rust: &IconState) -> Option<String> {
	let mut differences = Vec::new();
	macro_rules! compare {
		($field:ident, $label:literal) => {
			if dm.$field != rust.$field {
				differences.push(format!(
					"{}: dm: {:?} - rust: {:?}",
					$label, dm.$field, rust.$field
				));
			}
		};
	}
	compare!(dirs, "DIRS");
	compare!(frames, "FRAMES");
	compare!(movement, "MOVEMENT FLAG");
	compare!(rewind, "REWIND FLAG");
	compare!(loop_flag, "LOOP FLAG");
	compare!(delay, "DELAYS");
	compare!(hotspot, "HOTSPOT");
	compare!(unknown_settings, "UNKNOWN SETTINGS");

	if dm.images.len() != rust.images.len() {
		differences.push(format!(
			"IMAGE COUNT: dm: {} - rust: {}",
			dm.images.len(),
			rust.images.len()
		));
	} else {
		differences.par_extend(
			dm.images
				.par_iter()
				.zip(&rust.images)
				.enumerate()
				.filter_map(|(index, (a, b))| {
					compare_image(a, b).map(|pixels| {
						format!(
							"{} at pixels: {pixels}",
							image_name_from_index(index, dm.dirs)
						)
					})
				}),
		);
	}
	(!differences.is_empty()).then(|| differences.join("\n"))
}

fn compare_image(dm: &RgbaImage, rust: &RgbaImage) -> Option<String> {
	let mut pixels = Vec::new();
	'pixels: for x in 0..dm.width() {
		for y in 0..dm.height() {
			let a = dm.get_pixel(x, y);
			let b = rust.get_pixel(x, y);
			if a[3] == 0 && b[3] == 0 {
				continue;
			}
			// BYOND and Rust can differ by up to two channel levels.
			let differs = |i: usize| a[i].abs_diff(b[i]) > 2;
			if !(0..4).any(differs) {
				continue;
			}
			if pixels.len() == 7 {
				pixels.push("...".to_owned());
				break 'pixels;
			}
			let channels: String = ['R', 'G', 'B', 'A']
				.into_iter()
				.enumerate()
				.map(|(i, channel)| if differs(i) { channel } else { '#' })
				.collect();
			pixels.push(format!("({x},{y}:{channels})"));
		}
	}
	(!pixels.is_empty()).then(|| pixels.join(";"))
}

fn image_name_from_index(index: usize, dirs: u8) -> String {
	let frame = index / dirs as usize + 1;
	let dir_order = index % dirs as usize;
	let dir = dmi::icon::DIR_ORDERING[dir_order];
	format!("dir={dir} frame={frame}")
}

fn dmi_from_path(path: &Path) -> Result<Icon, DmiError> {
	let icon_file =
		File::open(path).unwrap_or_else(|err| panic!("could not open {}: {err}", path.display()));
	let reader = BufReader::new(icon_file);
	Icon::load(reader)
}

#[test]
fn compare_repeated_state_names() {
	let mut reference = Icon {
		states: vec![IconState::default(); 2],
		..Icon::default()
	};
	reference.states[1].movement = true;
	assert_eq!(compare_icons(&reference, &reference), None);

	let mut output = reference.clone();
	output.states[1].hotspot = Some(dmi::icon::Hotspot { x: 1, y: 1 });
	assert!(
		compare_icons(&reference, &output)
			.unwrap()
			.contains("HOTSPOT")
	);
	output.states.pop();
	assert!(
		compare_icons(&output, &reference)
			.unwrap()
			.contains("does not exist in dm")
	);
	assert!(
		compare_icons(&reference, &output)
			.unwrap()
			.contains("does not exist in rust")
	);
}
