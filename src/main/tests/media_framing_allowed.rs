#![cfg(all(test, feature = "media_thumbnail"))]

//! Media responses with optional CSP restrictions enabled.
//!
//! Each non-default combination boots sequentially with logging disabled.
//! The baseline separately covers the default policy.

#[expect(dead_code)]
// Only registration and the readiness probe are used from the client harness.
mod client;
mod fixture;
#[expect(dead_code)] // This probe uses the shared fixtures without the thumbnail sweep.
mod media;
#[path = "media/policy.rs"]
mod policy;

#[cfg(test)]
mod tests {
	use tuwunel_core::Result;

	use super::{
		client::register,
		fixture::boot,
		policy::{TOKEN, check},
	};

	const FRAMING: &str = concat!(
		"sandbox;default-src 'none';script-src 'none';font-src 'none';",
		"frame-ancestors 'none';form-action 'none';base-uri 'none';style-src 'unsafe-inline'",
	);

	const INLINE_STYLES: &str = concat!(
		"sandbox;default-src 'none';script-src 'none';font-src 'none';",
		"form-action 'none';base-uri 'none'",
	);

	const BOTH: &str = concat!(
		"sandbox;default-src 'none';script-src 'none';font-src 'none';",
		"frame-ancestors 'none';form-action 'none';base-uri 'none'",
	);

	#[test]
	fn restrictions_can_be_enabled_independently() -> Result {
		exercise(true, false, FRAMING)?;
		exercise(false, true, INLINE_STYLES)?;
		exercise(true, true, BOTH)
	}

	fn exercise(deny_framing: bool, deny_inline_styles: bool, policy: &str) -> Result {
		let framing = format!("media.deny_framing={deny_framing}");
		let inline_styles = format!("media.deny_inline_styles={deny_inline_styles}");
		let name = format!("media-framing-{deny_framing}-{deny_inline_styles}");
		let options = [
			"media.allow_legacy=true",
			framing.as_str(),
			inline_styles.as_str(),
			"logging.enable=false",
		];

		boot(&name, options, async |services, base| {
			assert_eq!(services.server.config.media.deny_framing, deny_framing);
			assert_eq!(services.server.config.media.deny_inline_styles, deny_inline_styles);

			register(services, "mediaframing", TOKEN).await?;
			check(services, base, policy).await
		})
	}
}
