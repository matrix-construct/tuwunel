use super::{check_with_captured_logs, config_from_toml, reload};

const WARNING: &str = "The `version` of these registration_terms must be";

/// A version outside the grammar is corrected on the wire, never refused.
#[test]
fn a_terms_version_is_published_as_an_opaque_id() {
	for (version, published) in [("1.2", "1.2"), ("2026/01/02", "2026-01-02"), ("", "-")] {
		let toml = format!(
			"[global.registration_terms.privacy]\nversion = \"{version}\"\n\
			 [global.registration_terms.privacy.translations.en]\nname = \"Privacy\"\nurl = \
			 \"https://example.com/privacy\"\n"
		);

		let config = config_from_toml(&toml).expect("the terms load");
		let (result, logs) = check_with_captured_logs(&config);

		result.expect("any version is accepted");
		reload(&config, &config).expect("any version is accepted by a reload");
		assert_eq!(logs.contains(WARNING), version != published, "{version}: {logs}");
		assert_eq!(
			logs.contains(&format!("published={published}")),
			version != published,
			"{logs}"
		);

		let terms = config
			.login_terms_params()
			.expect("configured terms");

		assert_eq!(terms.policies["privacy"].version, published, "{version}");
	}
}
