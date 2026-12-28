use super::{
	hash::{fixed_twox_file, fixed_twox_string},
	icon_operations::apply_all_transforms,
	image_cache,
	universal_icon::{RenderedUniversalIcon, Transform, UniversalIcon},
};
use crate::{
	core::image_cache::{ICON_ROOT, cache_transformed_images},
	error::Error,
};
use dashmap::{DashMap, DashSet};
use dmi::icon::{DmiVersion, Icon, IconState};
use image::RgbaImage;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use rayon::iter::{IntoParallelIterator, IntoParallelRefIterator, ParallelIterator};
use serde::{Deserialize, Serialize};
use std::{
	collections::{HashMap, HashSet, hash_map::Entry},
	fs::File,
	hash::{BuildHasherDefault, Hash, Hasher},
	path::PathBuf,
	sync::{Arc, Mutex, RwLock},
};
use tracy_full::zone;
use twox_hash::XxHash64;

type SpriteJsonMap =
	HashMap<String, Arc<IndexMap<String, UniversalIcon>>, BuildHasherDefault<XxHash64>>;
/// This is used to save time decoding 'sprites' a second time between the cache
/// step and the generate step.
static SPRITES_TO_JSON: Lazy<Mutex<SpriteJsonMap>> = Lazy::new(Mutex::default);

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug, Hash)]
pub struct SpritesheetResult {
	pub file_path: Option<String>,
	pub width: Option<u32>,
	pub height: Option<u32>,
	pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct MultisizeSpritesheetResult {
	pub sizes: Vec<String>,
	pub sprites: HashMap<String, SpritesheetEntry>,
	pub dmi_hashes: HashMap<String, String>,
	pub sprites_hash: String,
	pub error: String,
}

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct MultisizeSpritesheetGameMetadata {
	/// list of sizes generated
	pub sizes: Vec<String>,
	/// map of sprite name / icon state name -> output size and position by x
	/// offset
	pub sprites: HashMap<String, SpritesheetEntry>,
}

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct MultisizeSpritesheetCacheMetadata {
	/// map of file path -> xx64 hash
	pub dmi_hashes: Option<HashMap<String, String>>,
	/// xx64 hash of "sprites" input
	pub sprites_hash: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MultisizeSpritesheet {
	/// map of size ID (e.g. 32x32) -> a single spritesheet image containing the
	/// result
	pub images: HashMap<String, SpritesheetImage>,
	/// metadata about the generated sprites
	pub game_meta: Option<MultisizeSpritesheetGameMetadata>,
	/// metadata used for cache validation
	pub cache_meta: Option<MultisizeSpritesheetCacheMetadata>,
}

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug, Hash)]
pub struct SpritesheetEntry {
	pub size_id: String,
	pub position: u32,
}

/// Controls the output mode of a spritesheet generator function. Flattening
/// will force all the output to use a single defined dir or frame from the base
/// [`UniversalIcon`], defaulting to `SOUTH` / frame 1 if none is defined.
#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug, Hash)]
pub enum SpritesheetGenerationMode {
	Png,
	Dmi { flatten: bool },
}

/// Stores the in-memory result of a spritesheet generator function such as
/// [`spritesheet_from_universal_icons`] or
/// [`spritesheet_multisize_from_universal_icons`], as well as the base width
/// and height of the contents of the spritesheet (rather than the overall
/// height of the output image)
#[derive(Clone, PartialEq, Debug)]
pub enum SpritesheetImage {
	Png {
		image: image::ImageBuffer<image::Rgba<u8>, Vec<u8>>,
		width: u32,
		height: u32,
	},
	Dmi {
		icon: Icon,
		width: u32,
		height: u32,
	},
}

fn join_errors(error: String, errors: Option<&Vec<String>>) -> String {
	let mut errors_out = error;
	if let Some(error) = errors
		&& !error.is_empty()
	{
		errors_out = format!("{errors_out} \nAdditional errors: \n{}", error.join("\n"))
	}
	errors_out
}

fn spritesheet_result_error(
	file_path: &str,
	error: String,
	errors: Option<&Vec<String>>,
) -> SpritesheetResult {
	SpritesheetResult {
		file_path: None,
		width: None,
		height: None,
		error: Some(format!(
			"headless generation for file '{file_path}': {}",
			join_errors(error, errors)
		)),
	}
}

pub fn spritesheet_from_universal_icons_str(
	file_path: &str,
	sprites: &str,
	flatten: &str,
) -> SpritesheetResult {
	zone!("generate_headless_str");

	if file_path.is_empty() {
		return spritesheet_result_error(
			file_path,
			"Invalid file path: empty paths are not allowed".to_string(),
			None,
		);
	}

	if file_path.starts_with('/') || file_path.starts_with('\\') || file_path.contains(':') {
		return spritesheet_result_error(
			file_path,
			format!("Invalid file path: absolute paths are not allowed. Received: '{file_path}'"),
			None,
		);
	}

	if file_path.contains("../") || file_path.contains("..\\") {
		return spritesheet_result_error(
			file_path,
			format!(
				"Invalid file path: parent directory traversal is not allowed. Received: \
				 '{file_path}'"
			),
			None,
		);
	}

	let generate_dmi: bool = file_path.ends_with(".dmi");
	if !generate_dmi && !file_path.ends_with(".png") {
		return spritesheet_result_error(
			file_path,
			format!(
				"Invalid file extension for headless icon. Must be '.dmi' or '.png'. Received: \
				 '{file_path}'"
			),
			None,
		);
	}
	// PNGs cannot be non-flat
	let flatten: bool = !generate_dmi || flatten == "1";

	let mode: SpritesheetGenerationMode = if generate_dmi {
		SpritesheetGenerationMode::Dmi { flatten }
	} else {
		SpritesheetGenerationMode::Png
	};

	let error = Arc::new(Mutex::new(Vec::<String>::new()));

	let sprites_map = match serde_json::from_str::<IndexMap<String, UniversalIcon>>(sprites) {
		Ok(data) => data,
		Err(err) => {
			return spritesheet_result_error(
				file_path,
				format!(
					"Unable to parse headless sprite data provided for generation of \
					 '{file_path}': {err}"
				),
				None,
			);
		}
	};

	let result = match spritesheet_from_universal_icons(sprites_map, mode) {
		Ok(result) => result,
		Err(err) => return spritesheet_result_error(file_path, err, Some(&error.lock().unwrap())),
	};

	let path = std::path::Path::new(&file_path);
	if let Err(err) = std::fs::create_dir_all(path.parent().unwrap()) {
		return spritesheet_result_error(
			file_path,
			format!(
				"Error creating output file directories for path '{file_path}' during headless \
				 generation: {err}"
			),
			Some(&error.lock().unwrap()),
		);
	};
	let mut output_file = match File::create(path) {
		Ok(file) => file,
		Err(err) => {
			return spritesheet_result_error(
				file_path,
				format!(
					"Error creating output file path '{file_path}' during headless generation: \
					 {err}"
				),
				Some(&error.lock().unwrap()),
			);
		}
	};

	let icon_width;
	let icon_height;
	match result {
		SpritesheetImage::Dmi {
			icon,
			width,
			height,
		} => {
			icon_width = width;
			icon_height = height;
			zone!("headless_write_dmi");
			{
				{
					zone!("headless_save_dmi");
					if let Err(err) = icon.save(&mut output_file) {
						return spritesheet_result_error(
							file_path,
							format!(
								"Error saving DMI for file path '{file_path}' during headless \
								 generation: {err}"
							),
							Some(&error.lock().unwrap()),
						);
					}
				}
			}
		}
		SpritesheetImage::Png {
			image,
			width,
			height,
		} => {
			icon_width = width;
			icon_height = height;
			zone!("write_headless_png");
			if let Err(err) = image.save(path) {
				return spritesheet_result_error(
					file_path,
					format!(
						"Error saving PNG for file path '{file_path}' during headless generation: \
						 {err}"
					),
					Some(&error.lock().unwrap()),
				);
			}
		}
	}

	SpritesheetResult {
		file_path: Some(file_path.to_owned()),
		width: Some(icon_width),
		height: Some(icon_height),
		error: {
			let errors = error.lock().unwrap();
			if errors.is_empty() {
				None
			} else {
				Some(errors.join("\n"))
			}
		},
	}
}

/// Given an ordered map of icon_state names to [`UniversalIcon`],
/// produces a spritesheet or icon containing all the defined states in
/// parallel.
///
/// `mode` controls the output format, wherein a PNG will
/// discard the state names and any associated metadata and flatten all icons to
/// the defined dir and frame.
pub fn spritesheet_from_universal_icons(
	icon_states: IndexMap<String, UniversalIcon>,
	mode: SpritesheetGenerationMode,
) -> Result<SpritesheetImage, String> {
	zone!("generate_headless");

	// PNGs cannot be non-flat
	let flatten: bool = match mode {
		SpritesheetGenerationMode::Dmi { flatten } => flatten,
		SpritesheetGenerationMode::Png => true,
	};
	let error = Arc::new(Mutex::new(Vec::<String>::new()));

	// Pre-load all the DMIs now.
	// This is much faster than doing it as we go (tested!), because sometimes
	// multiple parallel iterators need the DMI.
	icon_states.par_iter().for_each(|(_, icon)| {
		zone!("headless_preload_dmis");

		icon.get_nested_icons(true)
			.into_par_iter()
			.for_each(|icon| {
				if let Err(err) = image_cache::filepath_to_dmi(&icon.icon_file) {
					error.lock().unwrap().push(err)
				}
			});
	});

	let expected_size: (u32, u32);
	{
		zone!("headless_get_size");
		expected_size = match icon_states.first() {
			Some((sprite_name, icon)) => {
				match icon.get_image_data(sprite_name, true, false, flatten) {
					Ok((image_data, cached)) => {
						let mut image_data = image_data;
						if !cached {
							image_data =
								match apply_all_transforms(image_data, &icon.transform, flatten) {
									Ok(data) => data,
									Err(err) => {
										return Err(join_errors(
											format!(
												"state {sprite_name} had errors during \
												 transformation: {err}"
											),
											Some(&error.lock().unwrap()),
										));
									}
								};
							cache_transformed_images(icon, image_data.clone(), flatten);
						}
						match image_data.images.first() {
							Some(image) => image.dimensions(),
							None => {
								return Err(join_errors(
									format!("state {sprite_name} has no images!"),
									Some(&error.lock().unwrap()),
								));
							}
						}
					}
					Err(err) => {
						return Err(join_errors(
							format!("state {sprite_name} had errors during parsing: {err}"),
							Some(&error.lock().unwrap()),
						));
					}
				}
			}
			None => {
				return Err(join_errors(
					String::from("did not contain any sprites!"),
					Some(&error.lock().unwrap()),
				));
			}
		};
	}

	// Generate all states in parallel
	let mut sprites_data: Vec<(
		String,
		&UniversalIcon,
		Arc<RenderedUniversalIcon>,
		Option<IconState>,
	)>;
	{
		zone!("headless_generate_all_states");
		sprites_data = icon_states
			.par_iter()
			.filter_map(|(sprite_name, icon)| {
				zone!("headless_generate_state");
				let image_data = match icon.get_image_data(sprite_name, true, false, flatten) {
					Ok((image_data, cached)) => {
						let mut image_data = image_data;
						if !cached {
							zone!("headless_apply_transforms");
							image_data =
								match apply_all_transforms(image_data, &icon.transform, flatten) {
									Ok(data) => data,
									Err(err) => {
										error.lock().unwrap().push(format!(
											"state {sprite_name} had errors during \
											 transformation, skipping this state: {err}"
										));
										return None;
									}
								};
							cache_transformed_images(icon, image_data.clone(), flatten);
						}
						let first_image_size = match image_data.images.first() {
							Some(image) => image.dimensions(),
							None => {
								error.lock().unwrap().push(format!(
									"state {sprite_name} has no images, skipping this state!"
								));
								return None;
							}
						};
						if first_image_size != expected_size {
							error.lock().unwrap().push(format!(
								"state {sprite_name} does not match expected size of {}x{} (got \
								 {}x{}), skipping this state",
								expected_size.0,
								expected_size.1,
								first_image_size.0,
								first_image_size.1
							));
							return None;
						}
						if flatten && image_data.images.len() > 1 {
							error.lock().unwrap().push(format!(
								"More than one image (non-flattened) state {sprite_name} in \
								 headless spritesheet, skipping this state! This shouldn't \
								 happen. Please report this bug to IconForge."
							));
							return None;
						}
						image_data
					}
					Err(err) => {
						error.lock().unwrap().push(format!(
							"state {sprite_name} had errors during parsing, skipping this state: \
							 {err}"
						));
						return None;
					}
				};

				Some((
					sprite_name.to_owned(),
					icon,
					image_data.clone(),
					if matches!(mode, SpritesheetGenerationMode::Dmi { flatten: _ }) {
						Some(image_data.to_iconstate(sprite_name))
					} else {
						None
					},
				))
			})
			.collect()
	};

	{
		zone!("headless_sort_sprites");
		sprites_data.sort_unstable_by_key(|(sprite_name, _, _, _)| {
			icon_states.get_index_of(sprite_name).unwrap_or(1000)
		});
	}

	Ok(match mode {
		SpritesheetGenerationMode::Dmi { flatten: _ } => SpritesheetImage::Dmi {
			icon: Icon {
				version: DmiVersion::default(),
				width: expected_size.0,
				height: expected_size.1,
				states: sprites_data
					.into_iter()
					.map(|(_, _, _, state)| state.unwrap())
					.collect::<Vec<IconState>>(),
			},
			width: expected_size.0,
			height: expected_size.1,
		},
		SpritesheetGenerationMode::Png => {
			let mut final_image: image::ImageBuffer<image::Rgba<u8>, Vec<u8>> =
				RgbaImage::new(expected_size.0 * sprites_data.len() as u32, expected_size.1);
			for (idx, (_, _, image_data, _)) in sprites_data.into_iter().enumerate() {
				zone!("headless_join_sprite_png");
				let image: &RgbaImage = image_data.images.first().unwrap();
				let base_x: u32 = expected_size.0 * idx as u32;
				for x in 0..image.width() {
					for y in 0..image.height() {
						final_image.put_pixel(base_x + x, y, *image.get_pixel(x, y))
					}
				}
			}
			SpritesheetImage::Png {
				image: final_image,
				width: expected_size.0,
				height: expected_size.1,
			}
		}
	})
}

static CREATED_DIRS: Lazy<DashSet<PathBuf>> = Lazy::new(DashSet::new);

fn ensure_dir_exists(path: PathBuf, error: &Arc<Mutex<Vec<String>>>) {
	if CREATED_DIRS.insert(path.clone())
		&& let Err(err) = std::fs::create_dir_all(&path)
	{
		error.lock().unwrap().push(format!(
			"Failed to create directory '{}': {}",
			path.display(),
			err
		));
	}
}

pub fn spritesheet_multisize_from_universal_icons_str(
	file_path: &str,
	spritesheet_name: &str,
	sprites: &str,
	hash_icons: &str,
	generate_dmi: &str,
	flatten: &str,
) -> std::result::Result<String, Error> {
	let base_path = ICON_ROOT.join(file_path);

	let hash_icons: bool = hash_icons == "1";
	let generate_dmi: bool = generate_dmi == "1";

	// PNGs cannot be non-flat
	let flatten: bool = !generate_dmi || flatten == "1";

	let mode: SpritesheetGenerationMode = if generate_dmi {
		SpritesheetGenerationMode::Dmi { flatten }
	} else {
		SpritesheetGenerationMode::Png
	};

	let sprites_hash;
	{
		zone!("compute_sprites_hash");
		sprites_hash = fixed_twox_string(sprites);
	}
	let cached = SPRITES_TO_JSON.lock().unwrap().get(&sprites_hash).cloned();
	let sprites_map = match cached {
		Some(sprites) => sprites.as_ref().clone(),
		None => {
			zone!("from_json_sprites"); // byondapi, save us
			serde_json::from_str::<IndexMap<String, UniversalIcon>>(sprites)?
		}
	};

	let result = spritesheet_multisize_from_universal_icons(
		sprites_map,
		mode,
		true,
		true,
		hash_icons,
		false,
	)?;

	let game_meta = match result.game_meta {
		Some(meta) => meta,
		None => {
			return Err(Error::IconForge(String::from(
				"Did not receive game metadata from generate_multisize_spritesheet",
			)));
		}
	};

	let error = Arc::new(Mutex::new(Vec::<String>::new()));

	{
		zone!("precreate_dirs");
		let mut parent_dirs =
			std::collections::HashSet::<std::path::PathBuf>::with_capacity(result.images.len());

		for size_id in result.images.keys() {
			let output_path = base_path.join(format!(
				"{}_{}.{}",
				spritesheet_name,
				size_id,
				if generate_dmi { "dmi" } else { "png" }
			));
			if let Some(parent) = output_path.parent() {
				parent_dirs.insert(parent.to_path_buf());
			}
		}

		for dir in parent_dirs {
			ensure_dir_exists(dir, &error);
		}
	}

	result.images.par_iter().for_each(|(size_id, image)| {
		zone!("write_spritesheet");
		let file_path = base_path.join(format!(
			"{}_{}.{}",
			spritesheet_name,
			size_id,
			if generate_dmi { "dmi" } else { "png" }
		));

		match image {
			SpritesheetImage::Dmi {
				icon,
				width: _,
				height: _,
			} => {
				zone!("write_spritesheet_dmi");
				{
					zone!("create_file");
					let mut output_file = match File::create(&file_path) {
						Ok(f) => f,
						Err(err) => {
							error.lock().unwrap().push(format!(
								"Failed to create DMI file '{}': {}",
								file_path.display(),
								err
							));
							return;
						}
					};
					{
						zone!("save_dmi");

						if let Err(err) = icon.save(&mut output_file) {
							error.lock().unwrap().push(err.to_string());
						}
					}
				}
			}
			SpritesheetImage::Png {
				image,
				width: _,
				height: _,
			} => {
				zone!("write_spritesheet_png");
				if let Err(err) = image.save(&file_path) {
					error.lock().unwrap().push(format!(
						"Failed to save PNG file '{}': {}",
						file_path.display(),
						err
					));
				}
			}
		}
	});

	// Collect the game metadata and any errors.
	let returned = MultisizeSpritesheetResult {
		sizes: game_meta.sizes,
		sprites: game_meta.sprites,
		dmi_hashes: if let Some(cache) = result.cache_meta {
			cache.dmi_hashes.unwrap_or_default()
		} else {
			HashMap::new()
		},
		sprites_hash,
		error: error.lock().unwrap().join("\n"),
	};
	Ok(serde_json::to_string::<MultisizeSpritesheetResult>(
		&returned,
	)?)
}

static TREE_GEN_NOTICE: Lazy<String> = Lazy::new(|| String::from("N/A, in tree generation stage"));

/// Given an ordered map of icon_state names to [`UniversalIcon`],
/// produces multiple spritesheets or icons containing all the defined states in
/// parallel. Sprites of different base width and heights will be
/// mapped to different size_ids within [`MultisizeSpritesheet`]
///
/// `mode` controls the output format, wherein a PNG will
/// discard the state names and any associated metadata and flatten all icons to
/// the defined dir and frame.
///
/// `generate_` parameters control the type of metadata provided, and can be
/// disabled separately for performance reasons.
pub fn spritesheet_multisize_from_universal_icons(
	sprites: IndexMap<String, UniversalIcon>,
	mode: SpritesheetGenerationMode,
	generate_game_meta: bool,
	generate_cache_meta: bool,
	generate_cache_icons_hash: bool,
	generate_cache_sprites_hash: bool,
) -> std::result::Result<MultisizeSpritesheet, Error> {
	zone!("generate_spritesheet");

	let flatten: bool = match mode {
		SpritesheetGenerationMode::Dmi { flatten } => flatten,
		SpritesheetGenerationMode::Png => true,
	};
	let error = Arc::new(Mutex::new(Vec::<String>::new()));
	let dmi_hashes = DashMap::<String, String>::new();

	let size_to_icon_objects = Arc::new(Mutex::new(HashMap::<
		String,
		Vec<(&String, &UniversalIcon)>,
	>::new()));
	let sprites_objects =
		DashMap::<String, SpritesheetEntry, BuildHasherDefault<XxHash64>>::with_hasher(
			BuildHasherDefault::<XxHash64>::default(),
		);

	let tree_bases = Arc::new(Mutex::new(HashMap::<
		UniversalIcon,
		Vec<(&String, &UniversalIcon)>,
		BuildHasherDefault<XxHash64>,
	>::with_hasher(
		BuildHasherDefault::<XxHash64>::default()
	)));

	// Pre-load all the DMIs now.
	// This is much faster than doing it as we go (tested!), because sometimes
	// multiple parallel iterators need the DMI.
	sprites.par_iter().for_each(|(sprite_name, icon)| {
		zone!("sprite_to_icons");

		icon.get_nested_icons(true)
			.into_par_iter()
			.for_each(|icon| match image_cache::filepath_to_dmi(&icon.icon_file) {
				Ok(_) => {
					if generate_cache_meta
						&& generate_cache_icons_hash
						&& !dmi_hashes.contains_key(&icon.icon_file)
					{
						zone!("hash_dmi");
						match fixed_twox_file(&icon.icon_file) {
							Ok(hash) => {
								zone!("insert_dmi_hash");
								dmi_hashes.insert(icon.icon_file.clone(), hash);
							}
							Err(err) => {
								error.lock().unwrap().push(err.to_string());
							}
						};
					}
				}
				Err(err) => error.lock().unwrap().push(err),
			});

		{
			zone!("map_to_base");
			let base = icon.to_base();
			tree_bases
				.lock()
				.unwrap()
				.entry(base)
				.or_default()
				.push((sprite_name, icon));
		}
	});

	{
		// Map duplicate transform sets into a tree.
		// This is beneficial in the case where we have the same base image, and the
		// same set of transforms, but change 1 or 2 things at the end. We can greatly
		// reduce the amount of RgbaImages created by first finding these.
		let tree_vec: Vec<Vec<(&String, &UniversalIcon)>> = {
			let guard = tree_bases.lock().unwrap();
			guard.values().cloned().collect()
		};

		tree_vec.par_iter().for_each(|icons| {
			zone!("transform_trees");
			let first_icon = match icons.first() {
				Some((_, icon)) => icon,
				None => {
					error
						.lock()
						.unwrap()
						.push(String::from("Somehow found no icon for a tree."));
					return;
				}
			};
			let (base_icon_data, _) =
				match first_icon.get_image_data(&TREE_GEN_NOTICE, false, false, flatten) {
					Ok(icon_data) => icon_data,
					Err(err) => {
						error.lock().unwrap().push(err);
						return;
					}
				};
			let mut no_transforms = Option::<&UniversalIcon>::None;
			let unique_icons = DashSet::<&UniversalIcon>::with_capacity(icons.len());
			{
				zone!("map_unique");
				icons.iter().for_each(|(_, icon)| {
					// This will ensure we only map unique transform sets. This also means each
					// UniversalIcon is guaranteed a unique icon_hash Since all icons share the
					// same 'base'. Also check to see if the icon is already cached. If so, we
					// can ignore this transform chain.
					if !image_cache::image_cache_contains(icon, flatten) {
						unique_icons.insert(icon);
					}
					if icon.transform.is_empty() {
						no_transforms = Some(icon);
					}
				});
			}
			if let Some(entry) = no_transforms {
				image_cache::cache_transformed_images(entry, base_icon_data.clone(), flatten);
			}
			{
				zone!("transform_all_leaves");
				if let Err(err) = transform_leaves(
					&unique_icons.into_iter().collect(),
					base_icon_data.clone(),
					0,
					flatten,
				) {
					error.lock().unwrap().push(err);
				}
			}
		});
	}

	// Pick the specific icon states out of the DMI, also generating their
	// transforms, build the spritesheet metadata.
	sprites.par_iter().for_each(|sprite_entry| {
		zone!("map_sprite");
		let (sprite_name, icon) = sprite_entry;

		// get RgbaImage, it should already be transformed, so it must be cached.
		let (image_data, _) = match icon.get_image_data(sprite_name, true, true, flatten) {
			Ok(image) => image,
			Err(err) => {
				error.lock().unwrap().push(err);
				return;
			}
		};

		let first = match image_data.images.first() {
			Some(first) => first,
			None => {
				error.lock().unwrap().push(format!(
					"No images contained in output data for \"{sprite_name}\"! This shouldn't \
					 happen..."
				));
				return;
			}
		};

		if generate_game_meta {
			zone!("create_game_metadata");
			// Generate the metadata used by the game
			let size_id = format!("{}x{}", first.width(), first.height());
			let icon_position;
			{
				zone!("insert_into_size_map");
				// This scope releases the lock on size_to_icon_objects
				let mut size_map = size_to_icon_objects.lock().unwrap();
				let vec = (*size_map).entry(size_id.to_owned()).or_default();
				icon_position = vec.len() as u32;
				vec.push(sprite_entry);
			}

			{
				zone!("insert_into_sprite_objects");
				sprites_objects.insert(
					sprite_name.to_owned(),
					SpritesheetEntry {
						size_id: size_id.to_owned(),
						position: icon_position,
					},
				);
			}
		}
	});

	// all images have been returned now, so continue...
	// Get all the sprites and spew them onto a spritesheet.
	let size_entries: Vec<(String, Vec<(&String, &UniversalIcon)>)> = {
		let guard = size_to_icon_objects.lock().unwrap();
		guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
	};
	let (final_images, errors_to_log) = size_entries
		.par_iter()
		.map(|(size_id, sprite_entries)| {
			let process = || -> Result<(String, SpritesheetImage), String> {
				zone!("join_sprites");
				let (w_str, h_str) = size_id
					.split_once('x')
					.ok_or_else(|| format!("Invalid size format: {}", size_id))?;

				let base_width = w_str
					.parse::<u32>()
					.map_err(|_| format!("Invalid width: {}", w_str))?;
				let base_height = h_str
					.parse::<u32>()
					.map_err(|_| format!("Invalid height: {}", h_str))?;

				let image = match mode {
					SpritesheetGenerationMode::Dmi { .. } => {
						let output_states =
							create_dmi_output_states(sprite_entries, &sprites, flatten)?;
						SpritesheetImage::Dmi {
							icon: Icon {
								version: DmiVersion::default(),
								width: base_width,
								height: base_height,
								states: output_states.lock().unwrap().to_owned(),
							},
							width: base_width,
							height: base_height,
						}
					}
					SpritesheetGenerationMode::Png => SpritesheetImage::Png {
						image: create_png_image(base_width, base_height, sprite_entries)?,
						width: base_width,
						height: base_height,
					},
				};
				Ok((size_id.to_owned(), image))
			};

			process()
		})
		.fold(
			|| (HashMap::new(), Vec::new()),
			|(mut map, mut errs), result| {
				match result {
					Ok((id, img)) => {
						map.insert(id, img);
					}
					Err(e) => errs.push(e),
				}
				(map, errs)
			},
		)
		.reduce(
			|| (HashMap::new(), Vec::new()),
			|(mut map1, mut errs1), (map2, errs2)| {
				map1.extend(map2);
				errs1.extend(errs2);
				(map1, errs1)
			},
		);

	error.lock().unwrap().extend(errors_to_log);

	Ok(MultisizeSpritesheet {
		game_meta: if generate_game_meta {
			Some(MultisizeSpritesheetGameMetadata {
				sizes: final_images.keys().cloned().collect(),
				sprites: sprites_objects.into_iter().collect(),
			})
		} else {
			None
		},
		cache_meta: if generate_cache_meta {
			Some(MultisizeSpritesheetCacheMetadata {
				dmi_hashes: if generate_cache_icons_hash {
					Some(dmi_hashes.into_iter().collect())
				} else {
					None
				},
				sprites_hash: if generate_cache_sprites_hash {
					let mut hasher = XxHash64::default();
					sprites.len().hash(&mut hasher);
					for (key, value) in sprites {
						key.hash(&mut hasher);
						value.hash(&mut hasher);
					}
					Some(format!("{:x}", hasher.finish()))
				} else {
					None
				},
			})
		} else {
			None
		},
		images: final_images,
	})
}

fn create_png_image(
	base_width: u32,
	base_height: u32,
	sprite_entries: &Vec<(&String, &UniversalIcon)>,
) -> Result<RgbaImage, String> {
	zone!("create_png_image");
	let mut final_image = RgbaImage::new(base_width * sprite_entries.len() as u32, base_height);
	for (idx, sprite_entry) in sprite_entries.iter().enumerate() {
		zone!("join_sprite_png");
		let (sprite_name, icon) = *sprite_entry;
		let image_data = match icon.get_image_data(sprite_name, true, true, true) {
			Ok((image, _)) => image,
			Err(err) => {
				return Err(err);
			}
		};
		if image_data.images.len() > 1 {
			return Err(format!(
				"More than one image (non-flattened) sprite {sprite_name} in PNG spritesheet for \
				 icon {icon}!"
			));
		}
		let image = image_data.images.first().unwrap();
		let base_x: u32 = base_width * idx as u32;
		for x in 0..image.width() {
			for y in 0..image.height() {
				final_image.put_pixel(base_x + x, y, *image.get_pixel(x, y))
			}
		}
	}
	Ok(final_image)
}

fn create_dmi_output_states(
	sprite_entries: &Vec<(&String, &UniversalIcon)>,
	sprites_map: &IndexMap<String, UniversalIcon>,
	flatten: bool,
) -> Result<Arc<Mutex<Vec<IconState>>>, String> {
	zone!("create_dmi_output_states");
	let output_states = Arc::new(Mutex::new(Vec::<IconState>::with_capacity(
		sprite_entries.len(),
	)));
	let errors = Mutex::new(Vec::<String>::new());
	sprite_entries.par_iter().for_each(|sprite_entry| {
		zone!("create_output_state_dmi");
		let (sprite_name, icon) = *sprite_entry;
		let image_data = match icon.get_image_data(sprite_name, true, true, flatten) {
			Ok((image, _)) => image,
			Err(err) => {
				errors.lock().unwrap().push(err);
				return;
			}
		};
		output_states
			.lock()
			.unwrap()
			.push(image_data.to_iconstate(sprite_name));
	});
	if !errors.lock().unwrap().is_empty() {
		return Err(errors.lock().unwrap().join("\n"));
	}
	// Sort the output states in the relative order of their existence in the input
	// sprites object. This is important for consistency with DM behavior, and it
	// allows the outputted DMI to be used in IconForge's own cache - they will
	// output in the same order between runs. PNGs don't need these because they're
	// only usable in the UI, but these DMI icons are potentially persistent (they
	// may be used at compile time!!)
	output_states
		.lock()
		.unwrap()
		.sort_unstable_by_key(|state| sprites_map.get_index_of(&state.name).unwrap_or(1000));
	Ok(output_states)
}

/// Given an array of 'transform arrays' onto from a shared UniversalIcon base,
/// recursively applies transforms in a tree structure. Maximum transform depth
/// is 128.
fn transform_leaves(
	icons: &Vec<&UniversalIcon>,
	image_data: Arc<RenderedUniversalIcon>,
	depth: u8,
	flatten: bool,
) -> Result<(), String> {
	zone!("transform_leaf");
	if depth > 128 {
		return Err(String::from(
			"Transform depth exceeded 128. https://www.youtube.com/watch?v=CUjrySBwi5Q",
		));
	}
	let next_transforms = DashMap::<Transform, Vec<&UniversalIcon>>::with_capacity(icons.len());
	let errors = Mutex::new(Vec::<String>::new());

	{
		zone!("get_next_transforms");
		icons.par_iter().for_each(|icon| {
			zone!("collect_icon_transforms");
			if let Some(transform) = icon.transform.get(depth as usize) {
				next_transforms
					.entry(transform.clone())
					.or_default()
					.push(icon);
			}
		});
	}

	{
		zone!("do_next_transforms");
		next_transforms
			.into_par_iter()
			.for_each(|(transform, associated_icons)| {
				let altered_image_data = match transform.apply(image_data.clone(), flatten) {
					Ok(data) => Arc::new(data),
					Err(err) => {
						errors.lock().unwrap().push(err);
						return;
					}
				};
				zone!("filter_associated_icons");
				let (finished, remaining): (Vec<_>, Vec<_>) =
					associated_icons.into_iter().partition(|icon| {
						icon.transform.len() as u8 == depth + 1
							&& *icon.transform.last().unwrap() == transform
					});

				for icon in finished {
					image_cache::cache_transformed_images(
						icon,
						altered_image_data.clone(),
						flatten,
					);
				}

				if let Err(err) =
					transform_leaves(&remaining, altered_image_data.clone(), depth + 1, flatten)
				{
					errors.lock().unwrap().push(err);
				}
			});
	}

	if !errors.lock().unwrap().is_empty() {
		return Err(errors.lock().unwrap().join("\n"));
	}
	Ok(())
}

#[derive(Serialize)]
struct CacheResult {
	result: String,
	fail_reason: String,
}

/// Compares JSON-encoded `sprites_in` (an [`IndexMap<String, UniversalIcon>`])
/// and its contained [`UniversalIcon`]s with a cached hash of `sprites`
/// (`input_hash`) and a JSON-encoded map of source DMI file hashes
/// (`dmi_hashes_in`) to determine if any constituent components have changed
/// and the spritesheet should be regenerated.
pub fn cache_valid(
	input_hash: &str,
	dmi_hashes_in: &str,
	sprites_in: &str,
) -> Result<String, Error> {
	zone!("cache_valid");
	let sprites_hash = fixed_twox_string(sprites_in);
	if sprites_hash != input_hash {
		return Ok(serde_json::to_string::<CacheResult>(&CacheResult {
			result: String::from("0"),
			fail_reason: String::from("Input hash did not match."),
		})?);
	}
	let dmi_hashes: DashMap<String, String>;
	{
		zone!("from_json_hashes");
		dmi_hashes = serde_json::from_str::<DashMap<String, String>>(dmi_hashes_in)?;
	}
	// Rayon may start another cache check on this worker while collecting DMIs.
	let sprites = {
		let mut cache = SPRITES_TO_JSON.lock().unwrap();
		match cache.entry(sprites_hash) {
			Entry::Occupied(entry) => Arc::clone(entry.get()),
			Entry::Vacant(entry) => {
				zone!("from_json_sprites");
				Arc::clone(entry.insert(Arc::new(serde_json::from_str(sprites_in)?)))
			}
		}
	};

	let dmis: HashSet<String>;

	{
		zone!("collect_dmis");
		dmis = sprites
			.par_iter()
			.flat_map(|(_, icon)| {
				icon.get_nested_icons(true)
					.into_iter()
					.map(|icon| icon.icon_file.clone())
					.collect::<HashSet<String>>()
			})
			.collect();
	}

	if dmis.len() > dmi_hashes.len() {
		return Ok(serde_json::to_string::<CacheResult>(&CacheResult {
			result: String::from("0"),
			fail_reason: format!(
				"Input hash matched, but more DMIs exist than DMI hashes provided ({} DMIs, {} \
				 DMI hashes).",
				dmis.len(),
				dmi_hashes.len()
			),
		})?);
	}

	let fail_reason: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
	{
		zone!("check_dmis");
		dmis.into_par_iter().for_each(|dmi_path| {
			zone!("check_dmi");
			if fail_reason.read().unwrap().is_some() {
				return;
			}
			match dmi_hashes.get(&dmi_path) {
				Some(hash) => {
					zone!("hash_dmi");
					match fixed_twox_file(&dmi_path) {
						Ok(new_hash) => {
							zone!("check_match");
							if new_hash != *hash {
								if fail_reason.read().unwrap().is_some() {
									return;
								}
								*fail_reason.write().unwrap() = Some(format!(
									"Input hash matched, but dmi_hash was invalid DMI: dmi_path \
									 (stored hash: {}, new hash: {new_hash})",
									hash.clone()
								));
							}
						}
						Err(err) => {
							if fail_reason.read().unwrap().is_some() {
								return;
							}
							*fail_reason.write().unwrap() = Some(format!(
								"ERROR: Error while hashing dmi_path '{dmi_path}': {err}"
							));
						}
					}
				}
				None => {
					if fail_reason.read().unwrap().is_some() {
						return;
					}
					*fail_reason.write().unwrap() = Some(format!(
						"Input hash matched, but no dmi_hash existed for DMI: '{dmi_path}'"
					));
				}
			}
		});
	}
	if let Some(err) = fail_reason.read().unwrap().clone() {
		return Ok(serde_json::to_string::<CacheResult>(&CacheResult {
			result: String::from("0"),
			fail_reason: err,
		})?);
	}
	Ok(serde_json::to_string::<CacheResult>(&CacheResult {
		result: String::from("1"),
		fail_reason: String::default(),
	})?)
}

#[test]
fn concurrent_cache_checks_finish_in_the_same_rayon_pool() {
	use std::{sync::mpsc, time::Duration};

	let pool = rayon::ThreadPoolBuilder::new()
		.num_threads(4)
		.build()
		.unwrap();
	let path = "tests/dm/rsc/iconforge_tests.dmi";
	let sprites: Vec<_> = (0..2000)
		.map(|i| format!(r#""{i}":{{"icon_file":"{path}","icon_state":"","transform":[]}}"#))
		.collect();
	let sprites = Arc::new(format!("{{{}}}", sprites.join(",")));
	let hash = fixed_twox_string(sprites.as_str());
	let hashes = serde_json::json!({path: fixed_twox_file(path).unwrap()}).to_string();
	let (tx, rx) = mpsc::channel();
	for _ in 0..16 {
		let sprites = sprites.clone();
		let (hash, hashes, tx) = (hash.clone(), hashes.clone(), tx.clone());
		pool.spawn(move || {
			let _ = tx.send(cache_valid(&hash, &hashes, &sprites));
		});
	}
	for _ in 0..16 {
		let json = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
		let result: serde_json::Value = serde_json::from_str(&json).unwrap();
		assert_eq!(result["result"], "1", "{json}");
	}
}
