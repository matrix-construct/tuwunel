use std::{any::Any, fmt::Debug};

use axum::{
	Router,
	body::Body,
	extract::{FromRequest, FromRequestParts},
	handler::Handler,
	response::{IntoResponse, Response},
	routing::{MethodFilter, on},
};
use futures::FutureExt;
use http::{Method, Request};
use ruma::api::{IncomingRequest, path_builder::PathBuilder};
use tuwunel_core::Result;

use super::{Ruma, RumaResponse, State, auth::AuthDispatch};

/// Registers Matrix request handlers with a router.
///
/// Implementations convert incoming requests and dispatch them to endpoint handlers.
pub trait RumaHandler<T> {
	/// Registers every path declared by the request type.
	///
	/// Each path dispatches requests to this handler.
	fn add_routes(&'static self, router: Router<State>) -> Router<State>;

	/// Registers the handler at one endpoint path.
	///
	/// The returned router dispatches matching requests to this handler.
	fn add_route(&'static self, router: Router<State>, path: &str) -> Router<State>;

	/// Dispatches an incoming request to the endpoint handler.
	///
	/// The returned future resolves to the HTTP response.
	fn call_route(
		handler: RouteHandler,
		state: State,
		request: Request<Body>,
	) -> impl Future<Output = Response> + Send + 'static;
}

/// Extends routers with Matrix endpoint registration.
///
/// Each handler registers the paths declared by its request type.
pub trait RouterExt {
	/// Registers a Matrix endpoint handler with this router.
	///
	/// The handler supplies the paths declared by its request type.
	#[must_use]
	fn ruma_route<H: RumaHandler<T>, T>(self, handler: &'static H) -> Self;
}

/// Selects how a route hands its request future to axum.
///
/// Boxed routes share one routing stack; the others keep their concrete future,
/// and with it a stack of their own, when debug assertions are disabled.
pub struct Boxed<const BOXED: bool>;

/// Converts a route's request future into the future axum polls.
///
/// Implemented once per `Boxed` value, so the extractor's const parameter picks
/// the future type axum's routing stack is built over.
pub(super) trait RouteFuture {
	/// Erases the future's type, or keeps it, for axum's routing stack.
	///
	/// A future kept concrete is still boxed while debug assertions are enabled,
	/// which bounds the per-route stacks those builds compile.
	fn route_future<Fut>(future: Fut) -> impl Future<Output = Response> + Send + 'static
	where
		Fut: Future<Output = Response> + Send + 'static;
}

struct Route<Fut> {
	call: RouteCall<Fut>,
	handler: RouteHandler,
}

type RouteCall<Fut> = fn(RouteHandler, State, Request<Body>) -> Fut;

type RouteHandler = &'static (dyn Any + Send + Sync);

impl<Fut> Copy for Route<Fut> {}

impl<Fut> Clone for Route<Fut> {
	fn clone(&self) -> Self { *self }
}

impl RouterExt for Router<State> {
	fn ruma_route<H: RumaHandler<T>, T>(self, handler: &'static H) -> Self {
		handler.add_routes(self)
	}
}

impl<Fut> Handler<(), State> for Route<Fut>
where
	Fut: Future<Output = Response> + Send + 'static,
{
	type Future = Fut;

	fn call(self, request: Request<Body>, state: State) -> Self::Future {
		(self.call)(self.handler, state, request)
	}
}

impl RouteFuture for Boxed<true> {
	fn route_future<Fut>(future: Fut) -> impl Future<Output = Response> + Send + 'static
	where
		Fut: Future<Output = Response> + Send + 'static,
	{
		future.boxed() // type-erasure boundary: one routing stack for every boxed route
	}
}

impl RouteFuture for Boxed<false> {
	fn route_future<Fut>(future: Fut) -> impl Future<Output = Response> + Send + 'static
	where
		Fut: Future<Output = Response> + Send + 'static,
	{
		#[cfg(debug_assertions)]
		let future = future.boxed(); // compile-time firewall per route

		future
	}
}

macro_rules! ruma_handler {
	( $($tx:ident),* $(,)? ) => {
		#[allow(clippy::allow_attributes, non_snake_case)]
		impl<Err, Req, Fut, Fun, const ADMIN: bool, const BOXED: bool, $($tx,)*> RumaHandler<($($tx,)* Ruma<Req, ADMIN, BOXED>,)> for Fun
		where
			Fun: Fn($($tx,)* Ruma<Req, ADMIN, BOXED>,) -> Fut + Send + Sync + 'static,
			Fut: Future<Output = Result<Req::OutgoingResponse, Err>> + Send + 'static,
			Req: IncomingRequest + Debug + Send + Sync + 'static,
			Req::Authentication: AuthDispatch,
			Err: IntoResponse + Send,
			<Req as IncomingRequest>::OutgoingResponse: Send,
			$( $tx: FromRequestParts<State> + Send + Sync + 'static, )*
			Boxed<BOXED>: RouteFuture,
		{
			fn add_routes(&'static self, router: Router<State>) -> Router<State> {
				Req::PATH_BUILDER
					.all_paths()
					.fold(router, |router, path| self.add_route(router, path))
			}

			fn add_route(&'static self, router: Router<State>, path: &str) -> Router<State> {
				let route = Route { handler: self, call: Self::call_route };

				router.route(path, on(method_to_filter(&Req::METHOD), route))
			}

			fn call_route(
				handler: RouteHandler,
				state: State,
				request: Request<Body>,
			) -> impl Future<Output = Response> + Send + 'static {
				let handler: &'static Fun = handler
					.downcast_ref()
					.expect("route handler matches the type it registered with");

				let response = async move {
					#[allow(unused_mut)]
					let (mut parts, body) = request.into_parts();
					$(
						let $tx = match $tx::from_request_parts(&mut parts, &state).await {
							| Err(error) => return error.into_response(),
							| Ok(value) => value,
						};
					)*

					let request = Request::from_parts(parts, body);
					let args = match Ruma::<Req, ADMIN, BOXED>::from_request(request, &state).await {
						| Err(error) => return error.into_response(),
						| Ok(args) => args,
					};

					match handler($($tx,)* args).await {
						| Err(error) => error.into_response(),
						| Ok(response) => RumaResponse(response).into_response(),
					}
				};

				Boxed::<BOXED>::route_future(response)
			}
		}
	}
}
ruma_handler!();
ruma_handler!(T1);
ruma_handler!(T1, T2);
ruma_handler!(T1, T2, T3);
ruma_handler!(T1, T2, T3, T4);

fn method_to_filter(method: &Method) -> MethodFilter {
	match method {
		| &Method::DELETE => MethodFilter::DELETE,
		| &Method::GET => MethodFilter::GET,
		| &Method::HEAD => MethodFilter::HEAD,
		| &Method::OPTIONS => MethodFilter::OPTIONS,
		| &Method::PATCH => MethodFilter::PATCH,
		| &Method::POST => MethodFilter::POST,
		| &Method::PUT => MethodFilter::PUT,
		| &Method::TRACE => MethodFilter::TRACE,
		| _ => panic!("Unsupported HTTP method"),
	}
}
