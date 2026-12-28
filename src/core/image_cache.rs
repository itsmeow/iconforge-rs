use super::universal_icon::{RenderedUniversalIcon, UniversalIcon};
use dashmap::DashMap;
use dmi::{
	dirs::{ALL_DIRS, CARDINAL_DIRS, Dirs},
	icon::{Icon, IconState, dir_to_dmi_index},
};
use image::RgbaImage;
use once_cell::sync::{Lazy, OnceCell};
use std::{
	fs::File,
	hash::BuildHasherDefault,
	io::BufReader,
	path::PathBuf,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
};
use tracy_full::zone;
use twox_hash::XxHash64;

pub static CACHE_ACTIVE: AtomicUsize = AtomicUsize::new(0);

// Starting a sheet and checking for idle caches must be mutually exclusive.
static CLEANUP: Mutex<()> = Mutex::new(());

pub(super) struct CacheGuard;

impl CacheGuard {
	#[cfg(feature = "spritesheet")]
	pub(super) fn for_sheet() -> Self {
		let _lock = CLEANUP.lock().unwrap();
		Self::new()
	}

	fn new() -> Self {
		CACHE_ACTIVE.fetch_add(1, Ordering::SeqCst);
		CacheGuard
	}
}

impl Drop for CacheGuard {
	fn drop(&mut self) {
		CACHE_ACTIVE.fetch_sub(1, Ordering::SeqCst);
	}
}

/// A cache of UniversalIcon to RenderedUniversalIcon. In order for something to
/// exist in this cache, it must have had any transforms applied to the images.
static ICON_STATES: Lazy<
	DashMap<UniversalIcon, Arc<RenderedUniversalIcon>, BuildHasherDefault<XxHash64>>,
> = Lazy::new(|| DashMap::with_hasher(BuildHasherDefault::<XxHash64>::default()));

static ICON_STATES_FLAT: Lazy<
	DashMap<UniversalIcon, Arc<RenderedUniversalIcon>, BuildHasherDefault<XxHash64>>,
> = Lazy::new(|| DashMap::with_hasher(BuildHasherDefault::<XxHash64>::default()));

pub fn image_cache_contains(icon: &UniversalIcon, flatten: bool) -> bool {
	let _guard = CacheGuard::new();
	if flatten {
		ICON_STATES_FLAT.contains_key(icon)
	} else {
		ICON_STATES.contains_key(icon)
	}
}

fn clear_if_idle(clear: impl FnOnce()) -> bool {
	let _lock = CLEANUP.lock().unwrap();
	if CACHE_ACTIVE.load(Ordering::SeqCst) != 0 {
		return false;
	}
	clear();
	true
}

fn clear_images() {
	ICON_STATES.clear();
	ICON_STATES_FLAT.clear();
}

/// Clear both caches unless a spritesheet is still using them.
pub fn try_clear_caches() -> bool {
	clear_if_idle(|| {
		ICON_FILES.clear();
		clear_images();
	})
}

pub fn image_cache_clear() {
	clear_if_idle(clear_images);
}

impl UniversalIcon {
	/// Gets this icon's associated DMI, then picks out a
	/// [`RenderedUniversalIcon`] for the IconState, using a cache where
	/// possible. If `flatten` is true, will output only one dir and frame
	/// (defaulting to SOUTH/1 if unscoped) regardless of the input. Returns
	/// with True if the [`RenderedUniversalIcon`] is pre-cached (and shouldn't
	/// have new transforms applied)
	///
	/// `sprite_name` is only used for debug purposes. Will emit an error if
	/// `must_be_cached` is true and the image is not in the cache. If `cached`
	/// is false, the cache will not be checked as an optimization.
	pub fn get_image_data(
		&self,
		sprite_name: &String,
		cached: bool,
		must_be_cached: bool,
		flatten: bool,
	) -> Result<(Arc<RenderedUniversalIcon>, bool), String> {
		zone!("universal_icon_to_image_data");
		let _guard = CacheGuard::new();
		if cached {
			zone!("check_image_cache");
			if let Some(entry) = if flatten {
				ICON_STATES_FLAT.get(self)
			} else {
				ICON_STATES.get(self)
			} {
				return Ok((entry.value().to_owned(), true));
			}
			if must_be_cached {
				return Err(format!(
					"Image was requested but does not exist in the cache. It's likely that the \
					 icon state doesn't exist: {self} - while generating '{sprite_name}'"
				));
			}
		}
		let dmi = filepath_to_dmi(&self.icon_file)?;
		let mut matched_state: Option<&IconState> = None;
		{
			zone!("match_icon_state");
			for icon_state in &dmi.states {
				if icon_state.name == self.icon_state {
					matched_state = Some(icon_state);
					break;
				}
			}
		}
		let state = matched_state.ok_or_else(|| {
			format!(
				"Could not find associated icon state {} for {sprite_name}",
				self.icon_state
			)
		})?;

		let mut dirs = state.dirs as usize;
		let mut dir_index = 0;

		if let Some(dir_bits) = self.dir {
			// Consider 0 to be "unscoped"
			if dir_bits > 0 {
				dirs = 1;
				dir_index = match Dirs::from_bits(dir_bits) {
					Some(dir) => {
						if (state.dirs == 1 && dir != Dirs::SOUTH)
							|| (state.dirs == 4 && !CARDINAL_DIRS.contains(&dir))
							|| (state.dirs == 8 && !ALL_DIRS.contains(&dir))
						{
							return Err(format!(
								"Dir specified {dir} is not in the set of valid dirs ({} dirs) \
								 for icon_state \"{}\" for {sprite_name}",
								state.dirs, state.name
							));
						}
						dir_to_dmi_index(&dir).ok_or_else(|| {
							format!("Invalid dir in dir ordering {dir} for {sprite_name}")
						})?
					}
					None => {
						return Err(format!("Invalid dir number {dir_bits} for {sprite_name}"));
					}
				};
			} else if flatten {
				dirs = 1;
				dir_index = 0;
			}
		} else if flatten {
			dirs = 1;
			dir_index = 0;
		}

		let mut frames = state.frames as usize;
		let mut frame_offset: usize = 0;

		if let Some(frame) = self.frame {
			// Consider 0 to be "unscoped"
			// Also no underflow please
			if frame > 0 {
				frames = 1;
				frame_offset = frame as usize - 1;
				if state.frames < frame {
					return Err(format!(
						"Specified frame \"{frame}\" is larger than the number of frames ({}) for \
						 icon_state \"{}\" in sprite \"{sprite_name}\"",
						state.frames, state.name
					));
				}
			} else if flatten {
				frames = 1;
				frame_offset = 0;
			}
		} else if flatten {
			frames = 1;
			frame_offset = 0;
		}

		let mut images: Vec<RgbaImage> = Vec::with_capacity(frames * dirs);

		for frame_index in frame_offset..(frame_offset + frames) {
			for dir_offset in dir_index..(dir_index + dirs) {
				let image = state
					.images
					.get((frame_index * state.dirs as usize) + dir_offset)
					.ok_or_else(|| {
						format!(
							"Somehow got out of bounds image for dir {dir_index} and frame \
							 {frame_offset} on {sprite_name}!"
						)
					})?;
				images.push(image.clone());
			}
		}

		let result = Arc::new(RenderedUniversalIcon {
			images,
			frames: frames as u32,
			dirs: dirs as u8,
			delay: if frames > 1 {
				state.delay.to_owned()
			} else {
				None
			},
			loop_flag: state.loop_flag,
			rewind: state.rewind,
		});

		// Don't insert into the cache here, because the cache should only contain
		// transformed images.
		Ok((result, false))
	}
}

pub fn cache_transformed_images(
	uni_icon: &UniversalIcon,
	image_data: Arc<RenderedUniversalIcon>,
	flatten: bool,
) {
	zone!("cache_transformed_images");
	let _guard = CacheGuard::new();
	if flatten {
		ICON_STATES_FLAT.insert(uni_icon.to_owned(), image_data.to_owned());
	} else {
		ICON_STATES.insert(uni_icon.to_owned(), image_data.to_owned());
	}
}

/* ---- DMI CACHING ---- */
type IconMap = DashMap<String, OnceCell<Arc<Icon>>, BuildHasherDefault<XxHash64>>;

/// A cache of DMI filepath -> Icon objects.
static ICON_FILES: Lazy<IconMap> =
	Lazy::new(|| DashMap::with_hasher(BuildHasherDefault::<XxHash64>::default()));

pub fn icon_cache_clear() {
	clear_if_idle(|| ICON_FILES.clear());
}

pub static ICON_ROOT: Lazy<PathBuf> = Lazy::new(|| std::env::current_dir().unwrap());

/// Given a DMI filepath, returns a DMI Icon structure and caches it.
pub fn filepath_to_dmi(icon_path: &str) -> Result<Arc<Icon>, String> {
	zone!("filepath_to_dmi");

	let full_path = ICON_ROOT.join(icon_path);

	let cell = ICON_FILES.entry(icon_path.to_owned()).or_default();

	cell.get_or_try_init(|| {
		zone!("open_dmi_file");
		let icon_file = File::open(&full_path).map(BufReader::new).map_err(|err| {
			format!(
				"Failed to open DMI '{}' (resolved to '{}') - {}",
				icon_path,
				full_path.display(),
				err
			)
		})?;

		zone!("parse_dmi");
		Icon::load(icon_file)
			.map(Arc::new)
			.map_err(|err| format!("DMI '{icon_path}' failed to parse - {err}"))
	})
	.cloned()
}

#[cfg(all(test, feature = "spritesheet"))]
#[test]
fn cleanup_keeps_images_until_the_sheet_finishes() {
	let icon: UniversalIcon = serde_json::from_str(
		r#"{"icon_file":"tests/dm/rsc/iconforge_tests.dmi","icon_state":"dirs_1_frames_1","transform":[]}"#,
	)
	.unwrap();
	let sprite = String::from("one");
	{
		let _sheet = CacheGuard::for_sheet();
		let (image, _) = icon.get_image_data(&sprite, false, false, true).unwrap();
		cache_transformed_images(&icon, image, true);
		assert!(!try_clear_caches());
		image_cache_clear();
		icon.get_image_data(&sprite, true, true, true).unwrap();
	}
	assert!(try_clear_caches());
	assert!(!image_cache_contains(&icon, true));
}
