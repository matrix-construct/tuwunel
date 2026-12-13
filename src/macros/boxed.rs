use std::{collections::BTreeSet, mem::take};

use proc_macro::TokenStream;
use proc_macro2::{Ident, Span};
use quote::{format_ident, quote};
use syn::{
	Error, FnArg, GenericParam, Generics, ItemFn, Lifetime, Meta, ParenthesizedGenericArguments,
	Receiver, ReturnType, Signature, Token, TypeBareFn, TypeImplTrait, TypeReference,
	WherePredicate, parse_quote,
	punctuated::Punctuated,
	visit_mut::{VisitMut, visit_type_impl_trait_mut, visit_type_reference_mut},
};

use crate::Result;

/// The future type the wrapper returns.
///
/// Both `dyn` kinds bound the box by an inferred lifetime, and only the default
/// adds `Send`. A concrete future keeps its own auto traits and captures every
/// lifetime in scope, so it needs neither.
#[derive(Default, PartialEq, Eq)]
enum Kind {
	/// A `dyn Future + Send`, the default.
	#[default]
	Send,

	/// A `dyn Future` without `Send`, for a body holding a non-`Send` value
	/// across an await.
	Local,

	/// The body's own future behind `impl Future`: boxed for size, its type
	/// not erased.
	Concrete,
}

/// The attribute's arguments.
///
/// The future kind and debug-only boxing are independent choices.
#[derive(Default)]
struct Options {
	/// The future type the wrapper returns.
	kind: Kind,

	/// Box only when debug assertions are enabled.
	debug: bool,
}

/// The named lifetimes the signature already writes, other than `'_` and
/// `'static`.
///
/// Generated names avoid these, so a fresh lifetime never collides with one
/// the signature writes, including a higher-ranked one inside a fn-pointer
/// type. An enclosing `impl`'s lifetimes are not visible here.
#[derive(Default)]
struct Reserved(BTreeSet<Ident>);

/// Names the elided lifetimes the wrapper's inputs capture.
///
/// An elision inside a fn-pointer type or `Fn*(..)` arguments stays
/// higher-ranked and unnamed.
struct Elided {
	/// Names a generated lifetime must avoid.
	reserved: Reserved,

	/// Lifetime parameters declared for the named elisions.
	generated: Generics,

	/// The lifetime bounding the boxed future.
	bound: Lifetime,

	/// Suffix of the next generated name.
	next: usize,
}

/// Split an `async fn` into an `#[inline(never)]` wrapper returning a boxed
/// future and a private `async` body carrying the real work.
///
/// By default the wrapper returns a boxed `dyn Future + Send` so codegen
/// stays in the defining crate. `#[boxed(local)]` drops the `Send` bound.
/// Both infer a lifetime that every captured borrow and type outlives.
///
/// `#[boxed(concrete)]` boxes the concrete future without erasing its type,
/// preserving its auto traits. Add `debug` to any form to box only with
/// debug assertions enabled. Other builds keep the original function.
///
/// Doc comments stay on the wrapper. Other attributes below this one ride
/// the body, so a `tracing` span still sees the parameter bindings it names.
/// Give that span an explicit `name`, since the body is the hidden inner fn.
pub(super) fn boxed(item: ItemFn, args: &[Meta]) -> Result<TokenStream> {
	let Options { kind, debug } = args.iter().try_fold(Options::default(), parse)?;
	let gate = debug.then(|| quote!(#[cfg(debug_assertions)]));
	let original = debug.then(|| quote!(#[cfg(not(debug_assertions))] #item));
	let ItemFn { attrs, vis, sig, block } = item;

	if sig.asyncness.is_none() {
		return Err(Error::new(sig.ident.span(), "#[boxed] expects an async fn"));
	}

	let (doc_attrs, body_attrs): (Vec<_>, Vec<_>) = attrs
		.iter()
		.partition(|attr| attr.path().is_ident("doc"));

	let inner_name = format_ident!("__{}", sig.ident);
	let inner = {
		let (generics, _, predicates) = sig.generics.split_for_impl();
		let inputs = &sig.inputs;
		let output = &sig.output;

		quote! {
			#(#body_attrs)*
			async fn #inner_name #generics (#inputs) #output
			#predicates
			#block
		}
	};

	let output = match &sig.output {
		| ReturnType::Default => quote!(()),
		| ReturnType::Type(_, ty) => quote!(#ty),
	};

	let future = quote!(::std::future::Future<Output = #output>);
	let (sig, future) = match kind {
		| Kind::Concrete => (sig, quote!(impl #future)),
		| Kind::Send | Kind::Local => {
			let (sig, bound) = infer(sig);
			let send = matches!(kind, Kind::Send).then(|| quote!(+ Send));

			(sig, quote!(dyn #future #send + #bound))
		},
	};

	let name = &sig.ident;
	let (generics, _, predicates) = sig.generics.split_for_impl();
	let args: Vec<_> = sig
		.inputs
		.iter()
		.enumerate()
		.filter_map(|(i, arg)| match arg {
			| FnArg::Receiver(_) => None,
			| FnArg::Typed(arg) => Some((format_ident!("__arg{}", i), &arg.ty)),
		})
		.collect();

	let receiver = sig.receiver();
	let self_prefix = receiver.map(|_| quote!(self.));
	let receiver = receiver.map(|arg| quote!(#arg,));
	let wrapper_inputs = args.iter().map(|(name, ty)| quote!(#name: #ty));
	let call_args = args.iter().map(|(name, _)| name);
	let call = quote!(#self_prefix #inner_name(#(#call_args),*));
	let out = quote! {
		#gate
		#(#doc_attrs)*
		#[inline(never)]
		#[must_use]
		#vis fn #name #generics (#receiver #(#wrapper_inputs),*)
			-> ::std::pin::Pin<::std::boxed::Box<#future>>
		#predicates
		{
			::std::boxed::Box::pin(#call)
		}

		#gate
		#inner

		#original
	};

	Ok(out.into())
}

/// Fold one attribute argument into the options.
///
/// Rejects an unknown or repeated argument, and `local` with `concrete`.
fn parse(options: Options, arg: &Meta) -> Result<Options> {
	let Meta::Path(path) = arg else {
		return Err(Error::new_spanned(arg, "expected a bare boxed argument"));
	};

	let duplicate = || Error::new_spanned(path, "duplicate boxed argument");
	let kind = match path {
		| _ if path.is_ident("debug") && options.debug => return Err(duplicate()),
		| _ if path.is_ident("debug") => return Ok(Options { debug: true, ..options }),
		| _ if path.is_ident("local") => Kind::Local,
		| _ if path.is_ident("concrete") => Kind::Concrete,
		| _ => return Err(Error::new_spanned(path, "expected debug, local or concrete")),
	};

	match options.kind {
		| Kind::Send => Ok(Options { kind, ..options }),
		| previous if previous == kind => Err(duplicate()),
		| _ => Err(Error::new_spanned(path, "local and concrete are mutually exclusive")),
	}
}

/// Rewrite the wrapper's signature so every capture outlives one bound.
///
/// Returns the signature with its captured elided lifetimes named and the
/// outlives predicates added, and the bound for the boxed future.
fn infer(mut sig: Signature) -> (Signature, Lifetime) {
	let (bound, generated) = name_inputs(&mut sig);
	let receiver = sig.receiver().is_some();

	merge(&mut sig.generics, generated, &bound, receiver);

	(sig, bound)
}

/// Name the captured elided lifetimes in the inputs and pick a bound no name
/// in the signature collides with.
///
/// Returns the bound and the lifetime parameters generated for the elisions.
fn name_inputs(sig: &mut Signature) -> (Lifetime, Generics) {
	let mut elided = Elided {
		reserved: reserved(sig),
		generated: Generics::default(),
		bound: parse_quote!('__boxed),
		next: 0,
	};

	if elided.reserved.0.contains(&elided.bound.ident) {
		elided.bound = elided.fresh();
	}

	for arg in &mut sig.inputs {
		elided.visit_fn_arg_mut(arg);
	}

	(elided.bound, elided.generated)
}

/// Collect the named lifetimes the signature writes.
///
/// A generated name equal to one of them would be declared twice or shadow
/// the caller's own.
fn reserved(sig: &mut Signature) -> Reserved {
	let mut names = Reserved::default();

	names.visit_signature_mut(sig);

	names
}

impl VisitMut for Reserved {
	/// Reserve every named lifetime but `'_` and `'static`.
	///
	/// Neither can be declared as a parameter, so no generated name can collide
	/// with them.
	fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
		if lifetime.ident != "_" && lifetime.ident != "static" {
			self.0.insert(lifetime.ident.clone());
		}
	}
}

/// Declare the bound and the generated lifetimes, and require every lifetime
/// and type parameter to outlive the bound.
///
/// The bound comes first, then the generated lifetimes, then the declared
/// parameters. A receiver also requires `Self` to outlive the bound.
fn merge(generics: &mut Generics, generated: Generics, bound: &Lifetime, receiver: bool) {
	let params = combine(generated, generics);
	let clause = generics.make_where_clause();

	clause
		.predicates
		.extend(params.iter().filter_map(|p| outlives(p, bound)));

	if receiver {
		clause.predicates.push(parse_quote!(Self: #bound));
	}

	generics.params = params;
	generics.params.insert(0, parse_quote!(#bound));
}

/// Append the declared parameters to the generated lifetimes.
///
/// Lifetime parameters must precede type and const parameters.
fn combine(
	mut generated: Generics,
	declared: &mut Generics,
) -> Punctuated<GenericParam, Token![,]> {
	generated
		.params
		.extend(take(&mut declared.params));

	generated.params
}

/// Build the predicate requiring a lifetime or type parameter to outlive the
/// bound.
///
/// A const parameter needs none.
fn outlives(param: &GenericParam, bound: &Lifetime) -> Option<WherePredicate> {
	match param {
		| GenericParam::Const(_) => None,
		| GenericParam::Lifetime(p) => {
			let lt = &p.lifetime;

			Some(parse_quote!(#lt: #bound))
		},
		| GenericParam::Type(p) => {
			let ty = &p.ident;

			Some(parse_quote!(#ty: #bound))
		},
	}
}

impl Elided {
	/// Generate the next unreserved lifetime name.
	///
	/// Names count up from `'__boxed0`, skipping any the signature already
	/// writes.
	fn fresh(&mut self) -> Lifetime {
		loop {
			let name = format!("'__boxed{}", self.next);

			self.next = self.next.saturating_add(1);
			let lifetime = Lifetime::new(&name, Span::call_site());

			if !self.reserved.0.contains(&lifetime.ident) {
				return lifetime;
			}
		}
	}
}

impl VisitMut for Elided {
	/// Name an elided `&self` lifetime.
	///
	/// A typed receiver such as `self: Arc<Self>` is visited for elisions
	/// instead.
	fn visit_receiver_mut(&mut self, receiver: &mut Receiver) {
		if let Some((_, lt)) = &mut receiver.reference {
			self.visit_lifetime_mut(lt.get_or_insert_with(|| parse_quote!('_)));
		} else {
			self.visit_type_mut(&mut receiver.ty);
		}
	}

	/// Name the lifetime of an elided reference.
	///
	/// An explicitly named lifetime is kept, and the referent is visited for
	/// further elisions.
	fn visit_type_reference_mut(&mut self, ty: &mut TypeReference) {
		ty.lifetime.get_or_insert_with(|| name(self));
		visit_type_reference_mut(self, ty);
	}

	/// Name a `'_` lifetime.
	///
	/// Explicit names are kept.
	fn visit_lifetime_mut(&mut self, lt: &mut Lifetime) {
		if lt.ident == "_" {
			*lt = name(self);
		}
	}

	/// Require an argument-position `impl Trait` to outlive the bound.
	///
	/// The future captures its hidden type like any other argument.
	fn visit_type_impl_trait_mut(&mut self, ty: &mut TypeImplTrait) {
		visit_type_impl_trait_mut(self, ty);
		let bound = &self.bound;

		ty.bounds.push(parse_quote!(#bound));
	}

	/// Leave a fn-pointer type alone.
	///
	/// Its elided lifetimes are higher-ranked, bound by the pointer type rather
	/// than by the wrapper.
	fn visit_type_bare_fn_mut(&mut self, _: &mut TypeBareFn) {}

	/// Leave `Fn*(..)` arguments alone.
	///
	/// Their elided lifetimes are higher-ranked, bound by the trait rather
	/// than by the wrapper.
	fn visit_parenthesized_generic_arguments_mut(
		&mut self,
		_: &mut ParenthesizedGenericArguments,
	) {
	}
}

/// Generate a fresh lifetime and declare it among the generated parameters.
///
/// Every name generated for an input elision is declared here, so the
/// wrapper's generics list each one.
fn name(elided: &mut Elided) -> Lifetime {
	let lifetime = elided.fresh();

	elided
		.generated
		.params
		.push(parse_quote!(#lifetime));

	lifetime
}
