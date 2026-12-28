use super::image_cache;
use crate::jobs;

byond_fn!(fn iconforge_check(id) {
	Some(jobs::check(id))
});

byond_fn!(
	fn iconforge_cleanup() {
		if image_cache::try_clear_caches() {
			Some("Ok")
		} else {
			Some("Skipped, cache in use")
		}
	}
);

/// byond_fn bindings and panic handling
#[cfg(feature = "gags")]
pub mod byond_gags;
/// byond_fn bindings and panic handling
#[cfg(feature = "spritesheet")]
pub mod byond_spritesheet;
