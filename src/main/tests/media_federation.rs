#![cfg(all(test, feature = "direct_tls", feature = "media_thumbnail"))]

//! What a peer is served when it asks us for a thumbnail.
//!
//! The federation thumbnail endpoint is a third handler over the same service
//! as the two client ones, and the only one no plain HTTP call can reach,
//! since a peer's request is signed. The server booted here has its own
//! address as its name so it federates with itself, then asks every case twice,
//! once as a peer and once as a client, putting both answers on adjacent lines.
//!
//! Regenerate deliberately, never to make a red run green:
//! `INSTA_FORCE_UPDATE=1 cargo +nightly test --features direct_tls --test
//! media_federation`.

#[expect(dead_code)]
// Only registration and the readiness probe are used from the client harness.
mod client;
#[expect(dead_code)] // Only `boot_with` is used from the boot fixture.
mod fixture;
mod media;

// clippy's tests_outside_test_module does not see the compound cfg above as a
// test module, so the wrapper is load-bearing rather than ceremony
#[cfg(test)]
mod tests {
	use std::{net::SocketAddr, path::PathBuf, time::Duration};

	use futures::{StreamExt, TryStreamExt};
	use insta::{assert_snapshot, with_settings};
	use tuwunel::Args;
	use tuwunel_core::{
		Err, Error, Result,
		http::StatusCode,
		ruma::{
			Mxc, ServerName, UInt,
			api::{
				error::ErrorKind,
				federation::authenticated_media::{
					FileOrLocation,
					get_content::v1::Request as DownloadRequest,
					get_content_thumbnail::v1::{Request, Response},
				},
			},
			media::Method,
			uint, user_id,
		},
		utils::stream::IterStream,
	};
	use tuwunel_service::Services;

	use super::{
		client::register,
		fixture::{DatabasePath, boot_with},
		media::{Answer, Ask, CORPUS, Source, asks, describe, header, row, thumbnail, upload},
	};

	const TOKEN: &str = "media-federation-harness-access-token";

	const CERTIFICATE: &str = "../../nix/pkgs/complement/certificate.crt";

	const PRIVATE_KEY: &str = "../../nix/pkgs/complement/private_key.key";

	const TIMEOUT: Duration = Duration::from_secs(10);

	const PLAIN_FILE: &str = "application/octet-stream";

	/// Sweeps the corpus over the federation and client thumbnail endpoints.
	///
	/// A peer and a client reach the same service through separate handlers,
	/// and the federation one is where the `animated` parameter has the
	/// furthest to travel, so a row that moves for one surface and not the
	/// other localizes the change to a handler rather than to the service
	/// beneath both.
	#[test]
	fn federation_thumbnail_baseline() -> Result {
		let db_path = DatabasePath(Args::test_database_path("media-federation"));

		let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
		let certificate = manifest.join(CERTIFICATE);
		let private_key = manifest.join(PRIVATE_KEY);

		let configure = |args: Args, address: SocketAddr| {
			args.with_option(format!("server_name=\"{address}\""))
				.with_path_option("tls.certs", &certificate)
				.with_path_option("tls.key", &private_key)
				.with_option("federation.loopback=true")
				.with_option("network.http.ip_range_denylist=[]")
				.with_option("network.http.allow_invalid_tls_certificates=true")
				.with_option("logging.filter=\"error\"")
		};

		let exercise = async |services: &Services, base: &str| {
			let report = sweep(services, base).await?;

			pending_media_is_not_yet_uploaded(services).await?;
			untyped_media_is_a_plain_file(services, base).await?;

			Ok(report)
		};

		let report = boot_with(&db_path.0, &["fresh", "cleanup"], configure, exercise)?;

		with_settings!({
			description => "Federation thumbnail baseline",
			snapshot_suffix => "federation_thumbnail",
			omit_expression => true,
		}, {
			assert_snapshot!(report);
		});

		Ok(())
	}

	/// Runs every case over both surfaces and renders the report.
	///
	/// Each surface gets its own upload of the same picture, so neither can
	/// observe a thumbnail variant the other's request stored, and the two rows
	/// stay a comparison of handlers rather than of cache states.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn sweep(services: &Services, base: &str) -> Result<String> {
		register(services, "mediafederation", TOKEN).await?;

		let dest = services.globals.server_name();
		let cases = CORPUS
			.iter()
			.flat_map(|source| asks().map(move |ask| (source, ask)));

		cases
			.stream()
			.map(Ok)
			.try_fold(String::new(), async |mut report, (source, ask)| {
				let peer = over_federation(services, base, dest, source, &ask).await?;
				let client = over_client(services, base, dest, source, &ask).await?;

				report.push_str(&peer);
				report.push('\n');
				report.push_str(&client);
				report.push('\n');

				Ok(report)
			})
			.await
	}

	/// Uploads one source and asks ourselves for its thumbnail over federation.
	///
	/// Every parameter follows the ask, or the paired rows would not be
	/// comparable.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn over_federation(
		services: &Services,
		base: &str,
		server_name: &ServerName,
		source: &Source,
		ask: &Ask,
	) -> Result<String> {
		let media_id = upload(services, base, TOKEN, source, None).await?;
		let request = Request {
			media_id,
			method: Some(ask.method.into()),
			width: UInt::from(ask.width),
			height: UInt::from(ask.height),
			animated: ask.animated,
			timeout_ms: TIMEOUT,
		};

		let response = services
			.federation
			.execute(server_name, request)
			.await;

		Ok(row("fed", source, ask, &answered(response)))
	}

	/// Uploads one source and asks for its thumbnail over the client endpoint.
	///
	/// The client arm reuses the shared HTTP helper the other media binaries
	/// drive, where the federation arm has to build a ruma request of its own.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn over_client(
		services: &Services,
		base: &str,
		server_name: &ServerName,
		source: &Source,
		ask: &Ask,
	) -> Result<String> {
		let media_id = upload(services, base, TOKEN, source, None).await?;
		let url = format!("{base}/_matrix/client/v1/media/thumbnail/{server_name}/{media_id}");
		let answer = thumbnail(services, &url, Some(TOKEN), None, ask).await?;

		// "v1" must match media_baseline.rs, so the two snapshots read together
		Ok(row("v1", source, ask, &answer))
	}

	/// A peer asking for media that is still uploading learns so after its
	/// wait.
	///
	/// The download answers `404` where the text says `504`, which Synapse takes
	/// for this server being down.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn pending_media_is_not_yet_uploaded(services: &Services) -> Result {
		let dest = services.globals.server_name();
		let media_id = "reservedforafederatedread0000000";
		let mxc = Mxc { server_name: dest, media_id };
		let user = user_id!("@mediafederation:localhost");
		let timeout_ms = Duration::from_millis(10);

		services
			.media
			.create_pending(&mxc, user, u64::MAX)
			.await?;

		let download = DownloadRequest { media_id: media_id.into(), timeout_ms };
		let thumbnail = Request {
			media_id: media_id.into(),
			method: Some(Method::Scale),
			width: uint!(96),
			height: uint!(96),
			animated: None,
			timeout_ms,
		};

		let download = services
			.federation
			.execute(dest, download)
			.await
			.map(drop);

		let thumbnail = services
			.federation
			.execute(dest, thumbnail)
			.await
			.map(drop);

		for (answer, status) in
			[(download, StatusCode::NOT_FOUND), (thumbnail, StatusCode::GATEWAY_TIMEOUT)]
		{
			let error = answer.expect_err("nothing is uploaded");

			assert_eq!(error.kind(), ErrorKind::NotYetUploaded, "{error}");
			assert_eq!(error.status_code(), status, "{error}");
		}

		Ok(())
	}

	/// Media uploaded without a type is served as a plain file.
	///
	/// A peer reads the type in a part of the body and a client in a header, and
	/// each is written by a handler of its own.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn untyped_media_is_a_plain_file(services: &Services, base: &str) -> Result {
		let dest = services.globals.server_name();
		let media_id = "uploadedwithoutatype000000000000";
		let mxc = Mxc { server_name: dest, media_id };

		services
			.media
			.create(&mxc, None, None, Some(""), b"untyped")
			.await?;

		let request = DownloadRequest {
			media_id: media_id.into(),
			timeout_ms: TIMEOUT,
		};

		let answer = services.federation.execute(dest, request).await?;

		let FileOrLocation::File(content) = answer.content else {
			return Err!("the peer was sent elsewhere");
		};

		assert_eq!(content.content_type.as_deref(), Some(PLAIN_FILE));

		let url = format!("{base}/_matrix/client/v1/media/download/{dest}/{media_id}");
		let answer = services
			.client
			.clients
			.default
			.get(url)
			.bearer_auth(TOKEN)
			.send()
			.await?
			.error_for_status()?;

		assert_eq!(header(&answer, "content-type"), Some(PLAIN_FILE));

		Ok(())
	}

	/// Renders a federation response as the answer a peer observed.
	///
	/// A redirect is recorded by its target rather than followed, since what
	/// the endpoint chose to answer with is the thing under test.
	fn answered(result: Result<Response>) -> Answer {
		result.map_or_else(failed, |response| match response.content {
			| FileOrLocation::Location(url) => Answer {
				status: 307,
				content_type: None,
				disposition: None,
				body: format!("redirect {url}"),
			},
			| FileOrLocation::File(content) => Answer {
				status: 200,
				content_type: content.content_type.map(Into::into),
				disposition: content
					.content_disposition
					.as_ref()
					.map(ToString::to_string),
				body: describe(&content.file),
			},
		})
	}

	/// A refusal, or an answer standing for a request that never produced one.
	///
	/// The status is zero when no response carried one, which keeps it distinct
	/// from every real one rather than borrowing a plausible code. A refusal's
	/// text names the port served on, so only its status is kept.
	fn failed(error: Error) -> Answer {
		let (status, body) = match error {
			| Error::Federation(_, refusal) => (refusal.status_code.as_u16(), "-".to_owned()),
			| error => (0, format!("failed: {error}")),
		};

		Answer {
			status,
			content_type: None,
			disposition: None,
			body,
		}
	}
}
