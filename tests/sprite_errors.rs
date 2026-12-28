#![cfg(feature = "spritesheet")]

use iconforge::core::spritesheet::{
	MultisizeSpritesheetResult, SpritesheetGenerationMode,
	spritesheet_multisize_from_universal_icons, spritesheet_multisize_from_universal_icons_str,
};

#[test]
fn reports_missing_icon_state() {
	let sprites = r#"{
		"broken": {
			"icon_file": "tests/dm/rsc/iconforge_tests.dmi",
			"icon_state": "missing_state", "transform": []
		}
	}"#;
	let json =
		spritesheet_multisize_from_universal_icons_str("", "test", sprites, "0", "0", "1").unwrap();
	let result: MultisizeSpritesheetResult = serde_json::from_str(&json).unwrap();
	assert!(result.error.contains("missing_state"), "{result:?}");

	let icons = serde_json::from_str(sprites).unwrap();
	let err = spritesheet_multisize_from_universal_icons(
		icons,
		SpritesheetGenerationMode::Png,
		true,
		true,
		false,
		false,
	)
	.unwrap_err();
	assert!(err.to_string().contains("missing_state"));
}
