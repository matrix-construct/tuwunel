#[cfg(test)]
mod tests;

use std::{
	any::Any,
	convert::Infallible,
	mem::replace,
	sync::{Arc, atomic::Ordering},
	task::{Context, Poll},
	time::Duration,
};

use axum::{
	Extension, Router,
	extract::{DefaultBodyLimit, MatchedPath, Request},
	response::{IntoResponse, Response},
};
use futures::{FutureExt, future::Map};
use http::{
	HeaderValue, Method, StatusCode,
	header::{
		self, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
		CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, HeaderName, IF_MATCH, IF_NONE_MATCH,
		RETRY_AFTER, X_FRAME_OPTIONS,
	},
};
use ipnet::IpNet;
use itertools::Itertools;
#[cfg(feature = "sentry_telemetry")]
use sentry_tower::NewSentryLayer;
use tower::{
	Layer, Service, ServiceBuilder,
	layer::util::Identity,
	util::{Either, MapResponseLayer, option_layer},
};
use tower_http::{
	catch_panic::CatchPanicLayer,
	cors::{AllowOrigin, CorsLayer},
	sensitive_headers::SetSensitiveHeadersLayer,
	set_header::SetResponseHeaderLayer,
	timeout::{RequestBodyTimeoutLayer, ResponseBodyTimeoutLayer, TimeoutLayer},
	trace::{DefaultOnFailure, DefaultOnRequest, DefaultOnResponse, TraceLayer},
};
use tracing::Level;
use tuwunel_api::router::{ConfiguredIpSource, TrustedPeerSubnets, state::Guard};
use tuwunel_core::{
	Result, Server, config::IpSource, debug, error, utils::content_disposition::content_type_is,
};
use tuwunel_service::Services;

use crate::{request, router};

type Convert = fn(Result<Response, StatusCode>) -> Result<Response, Infallible>;

/// Bespoke `axum::middleware::from_fn`: threading the handler's future type
/// through `F` spares the boxes the generic middleware allocates per request.
#[derive(Clone)]
pub(crate) struct HandleLayer<F> {
	pub(crate) services: Arc<Services>,
	pub(crate) handler: F,
}

#[derive(Clone)]
pub(crate) struct Handle<S, F> {
	services: Arc<Services>,
	handler: F,
	inner: S,
}

const ALLOWED_METHODS: [Method; 7] = [
	Method::DELETE,
	Method::GET,
	Method::HEAD,
	Method::OPTIONS,
	Method::PATCH,
	Method::POST,
	Method::PUT,
];

const TUWUNEL_CSP: &[&str] = &[
	"default-src 'none'",
	"script-src 'self'",
	"style-src 'self'",
	"frame-ancestors 'none'",
	"form-action 'self'",
	"base-uri 'none'",
];

pub(crate) fn build(services: &Arc<Services>) -> Result<(Router, Guard)> {
	let server = &services.server;
	let layers = ServiceBuilder::new();

	#[cfg(feature = "sentry_telemetry")]
	let sentry = server
		.config
		.telemetry
		.sentry
		.enable
		.then(NewSentryLayer::<Request>::new_from_top);

	#[cfg(feature = "sentry_telemetry")]
	let layers = layers.option_layer(sentry);

	#[cfg(any(
		feature = "zstd_compression",
		feature = "gzip_compression",
		feature = "brotli_compression"
	))]
	let layers = layers.layer(compression_layer(server));

	let services_ = services.clone();
	let layers = layers
		.layer(SetSensitiveHeadersLayer::new([header::AUTHORIZATION]))
		.layer(
			TraceLayer::new_for_http()
				.make_span_with(tracing_span::<_>)
				.on_failure(DefaultOnFailure::new().level(Level::ERROR))
				.on_request(DefaultOnRequest::new().level(Level::TRACE))
				.on_response(DefaultOnResponse::new().level(Level::DEBUG)),
		)
		// These set headers, so they stay outside every layer that can answer.
		.layer(SetResponseHeaderLayer::if_not_present(
			header::X_CONTENT_TYPE_OPTIONS,
			HeaderValue::from_static("nosniff"),
		))
		.layer(html_layer())
		.layer(cors_layer(server))
		.layer(allowed_layer(ACCESS_CONTROL_ALLOW_METHODS, &ALLOWED_METHODS)?)
		.layer(allowed_layer(ACCESS_CONTROL_ALLOW_HEADERS, &allowed_headers())?)
		.layer(HandleLayer {
			services: Arc::clone(services),
			handler: request::handle,
		})
		.layer(trusted_peer_subnets_layer(&server.config.http.ip_source_trusted_subnets))
		.layer(ip_source_layer(server.config.http.ip_source))
		.layer(ResponseBodyTimeoutLayer::new(Duration::from_secs(
			server.config.http.response_timeout,
		)))
		.layer(RequestBodyTimeoutLayer::new(Duration::from_secs(
			server.config.http.receive_timeout,
		)))
		.layer(TimeoutLayer::with_status_code(
			StatusCode::REQUEST_TIMEOUT,
			Duration::from_secs(server.config.http.request_timeout),
		))
		.layer(body_limit_layer(server))
		.layer(CatchPanicLayer::custom(move |panic| catch_panic(panic, services_.clone())));

	let (router, guard) = router::build(services);
	Ok((router.layer(layers), guard))
}

impl<S, F: Clone> Layer<S> for HandleLayer<F> {
	type Service = Handle<S, F>;

	fn layer(&self, inner: S) -> Self::Service {
		Handle {
			services: self.services.clone(),
			handler: self.handler.clone(),
			inner,
		}
	}
}

impl<S, F, Fut> Service<Request> for Handle<S, F>
where
	S: Service<Request, Error = Infallible> + Clone,
	F: FnMut(Arc<Services>, Request, S) -> Fut,
	Fut: Future<Output = Result<Response, StatusCode>>,
{
	type Error = Infallible;
	type Future = Map<Fut, Convert>;
	type Response = Response;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Request) -> Self::Future {
		let convert: Convert = |result| Ok(result.into_response());
		let unready = self.inner.clone();
		let inner = replace(&mut self.inner, unready);

		(self.handler)(self.services.clone(), req, inner).map(convert)
	}
}

#[cfg(any(
	feature = "zstd_compression",
	feature = "gzip_compression",
	feature = "brotli_compression"
))]
fn compression_layer(server: &Server) -> tower_http::compression::CompressionLayer {
	let mut compression_layer = tower_http::compression::CompressionLayer::new();

	#[cfg(feature = "zstd_compression")]
	{
		compression_layer = if server.config.http.compression.zstd {
			compression_layer.zstd(true)
		} else {
			compression_layer.no_zstd()
		};
	};

	#[cfg(feature = "gzip_compression")]
	{
		compression_layer = if server.config.http.compression.gzip {
			compression_layer.gzip(true)
		} else {
			compression_layer.no_gzip()
		};
	};

	#[cfg(feature = "brotli_compression")]
	{
		compression_layer = if server.config.http.compression.brotli {
			compression_layer.br(true)
		} else {
			compression_layer.no_br()
		};
	};

	compression_layer
}

fn cors_layer(server: &Server) -> CorsLayer {
	let allow_origin_list = server
		.config
		.http
		.access_control_allow_origin
		.iter()
		.map(AsRef::as_ref)
		.map(HeaderValue::from_str)
		.filter_map(Result::ok);

	let allow_origin = if !server
		.config
		.http
		.access_control_allow_origin
		.is_empty()
	{
		AllowOrigin::list(allow_origin_list)
	} else {
		AllowOrigin::any()
	};

	CorsLayer::new()
		.max_age(Duration::from_hours(24))
		.allow_methods(ALLOWED_METHODS)
		.allow_headers(allowed_headers())
		.expose_headers([ETAG, RETRY_AFTER])
		.allow_origin(allow_origin)
}

/// Sets one CORS list on every answer, joined as the CORS layer joins it.
///
/// That layer sends its lists on a preflight alone, which it answers itself,
/// while the specification recommends them on every answer.
fn allowed_layer<Name: AsRef<str>>(
	header: HeaderName,
	allowed: &[Name],
) -> Result<SetResponseHeaderLayer<HeaderValue>> {
	let allowed = allowed.iter().map(AsRef::as_ref).join(",");

	Ok(SetResponseHeaderLayer::overriding(header, allowed.try_into()?))
}

fn allowed_headers() -> [HeaderName; 7] {
	[
		header::ACCEPT,
		header::AUTHORIZATION,
		CONTENT_TYPE,
		IF_MATCH,
		IF_NONE_MATCH,
		header::ORIGIN,
		HeaderName::from_static("x-requested-with"),
	]
}

fn body_limit_layer(server: &Server) -> DefaultBodyLimit {
	DefaultBodyLimit::max(server.config.http.max_request_size)
}

fn trusted_peer_subnets_layer(
	subnets: &[IpNet],
) -> Either<Extension<TrustedPeerSubnets>, Identity> {
	option_layer((!subnets.is_empty()).then(|| Extension(TrustedPeerSubnets(Arc::from(subnets)))))
}

fn ip_source_layer(source: Option<IpSource>) -> Either<Extension<ConfiguredIpSource>, Identity> {
	option_layer(source.map(|source| Extension(ConfiguredIpSource(source))))
}

fn html_layer<T>() -> MapResponseLayer<impl Fn(http::Response<T>) -> http::Response<T> + Clone> {
	MapResponseLayer::new(set_html_headers)
}

/// Denies framing and foreign scripts for a response that is HTML.
///
/// The Content-Type is echoed from whoever uploaded the media, so the media
/// type decides on its own and regardless of case: a parameter that merely
/// mentions HTML leaves a response that is not HTML alone.
fn set_html_headers<T>(mut response: http::Response<T>) -> http::Response<T> {
	let headers = response.headers_mut();

	let content_type = headers
		.get(CONTENT_TYPE)
		.map(HeaderValue::to_str)
		.and_then(Result::ok);

	if content_type_is(content_type, "text/html") {
		headers
			.entry(CONTENT_SECURITY_POLICY)
			.or_insert(HeaderValue::from_static(const_str::join!(TUWUNEL_CSP, ";")));

		headers
			.entry(X_FRAME_OPTIONS)
			.or_insert(HeaderValue::from_static("DENY"));
	}

	response
}

#[tracing::instrument(name = "panic", level = "error", skip_all)]
#[expect(clippy::needless_pass_by_value)]
fn catch_panic(
	err: Box<dyn Any + Send + 'static>,
	services: Arc<Services>,
) -> http::Response<http_body_util::Full<bytes::Bytes>> {
	services
		.server
		.metrics
		.requests_panic
		.fetch_add(1, Ordering::Release);

	let details = err
		.downcast_ref::<String>()
		.map(String::as_str)
		.or_else(|| err.downcast_ref::<&str>().copied())
		.unwrap_or("Unknown internal server error occurred.");

	error!("{details:#}");
	let body = serde_json::json!({
		"errcode": "M_UNKNOWN",
		"error": "M_UNKNOWN: Internal server error occurred",
	});

	http::Response::builder()
		.status(StatusCode::INTERNAL_SERVER_ERROR)
		.header(CONTENT_TYPE, "application/json")
		.body(http_body_util::Full::from(body.to_string()))
		.expect("Failed to create response for our panic catcher?")
}

fn tracing_span<T>(request: &http::Request<T>) -> tracing::Span {
	let path = request
		.extensions()
		.get::<MatchedPath>()
		.map_or_else(|| request_path_str(request), truncated_matched_path);

	tracing::span! {
		parent: None,
		debug::INFO_SPAN_LEVEL,
		"router",
		method = %request.method(),
		%path,
	}
}

fn request_path_str<T>(request: &http::Request<T>) -> &str { request.uri().path() }

fn truncated_matched_path(path: &MatchedPath) -> &str {
	path.as_str()
		.rsplit_once('{')
		.map_or(path.as_str(), |path| path.0.strip_suffix('/').unwrap_or(path.0))
}
