use std::mem::take;

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use syn::{
	Error, FnArg, GenericParam, Generics, ItemFn, Lifetime, Meta, ParenthesizedGenericArguments,
	Receiver, ReturnType, Signature, TypeBareFn, TypeImplTrait, TypeReference, WherePredicate,
	parse_quote,
	visit_mut::{VisitMut, visit_type_impl_trait_mut, visit_type_reference_mut},
};

use crate::Result;

struct Elided<'a> {
	declared: &'a Generics,
	generated: Generics,
	bound: Lifetime,
	next: usize,
}

/// Split an `async fn` into an `#[inline(never)]` wrapper returning a boxed
/// future and a private `async` body carrying the real work.
///
/// The wrapper erases the future's type so its codegen stays in the defining
/// crate. The future is `Send` and can live as long as all its inputs allow.
///
/// Doc comments stay on the wrapper. Other attributes below this one ride
/// the body, so a `tracing` span still sees the parameter bindings it names.
/// Give that span an explicit `name`, since the body is the hidden inner fn.
pub(super) fn boxed(item: ItemFn, _args: &[Meta]) -> Result<TokenStream> {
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

	let (sig, bound) = infer(sig);
	let name = &sig.ident;
	let (generics, _, predicates) = sig.generics.split_for_impl();
	let output = match &sig.output {
		| ReturnType::Default => quote!(()),
		| ReturnType::Type(_, ty) => quote!(#ty),
	};

	let (wrapper_inputs, call_args): (Vec<_>, Vec<Option<_>>) = sig
		.inputs
		.iter()
		.enumerate()
		.map(|(i, arg)| match arg {
			| FnArg::Receiver(receiver) => (quote!(#receiver), None),
			| FnArg::Typed(arg) => {
				let binding = format_ident!("__arg{}", i);
				let ty = &arg.ty;

				(quote!(#binding: #ty), Some(quote!(#binding)))
			},
		})
		.unzip();

	let call_args = call_args.into_iter().flatten();
	let self_prefix = sig.receiver().map(|_| quote!(self.));
	let call = quote!(#self_prefix #inner_name(#(#call_args),*));
	let out = quote! {
		#(#doc_attrs)*
		#[inline(never)]
		#[must_use]
		#vis fn #name #generics (#(#wrapper_inputs),*)
			-> ::std::pin::Pin<::std::boxed::Box<
				dyn ::std::future::Future<Output = #output> + Send + #bound
			>>
		#predicates
		{
			::std::boxed::Box::pin(#call)
		}

		#inner
	};

	Ok(out.into())
}

fn infer(mut sig: Signature) -> (Signature, Lifetime) {
	let mut elided = Elided {
		declared: &sig.generics,
		generated: Generics::default(),
		bound: parse_quote!('__boxed),
		next: 0,
	};

	if elided
		.declared
		.lifetimes()
		.any(|p| p.lifetime == elided.bound)
	{
		elided.bound = elided.fresh();
	}

	sig.inputs
		.iter_mut()
		.for_each(|arg| elided.visit_fn_arg_mut(arg));

	let Elided { bound, mut generated, .. } = elided;
	let receiver = sig.receiver().is_some();
	let generics = &mut sig.generics;
	let params = take(&mut generics.params);

	generated.params.extend(params);
	let clause = generics.make_where_clause();
	clause.predicates.extend(
		generated
			.params
			.iter()
			.filter_map(|p| outlives(p, &bound)),
	);

	if receiver {
		clause.predicates.push(parse_quote!(Self: #bound));
	}

	generated.params.insert(0, parse_quote!(#bound));
	generics.params = generated.params;

	(sig, bound)
}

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

impl Elided<'_> {
	fn fresh(&mut self) -> Lifetime {
		loop {
			let name = format!("'__boxed{}", self.next);
			self.next = self.next.saturating_add(1);
			let lifetime = Lifetime::new(&name, Span::call_site());

			if !self
				.declared
				.lifetimes()
				.any(|p| p.lifetime == lifetime)
			{
				return lifetime;
			}
		}
	}

	fn name(&mut self) -> Lifetime {
		let lifetime = self.fresh();
		self.generated
			.params
			.push(parse_quote!(#lifetime));

		lifetime
	}
}

impl VisitMut for Elided<'_> {
	fn visit_receiver_mut(&mut self, receiver: &mut Receiver) {
		if let Some((_, lt)) = &mut receiver.reference {
			self.visit_lifetime_mut(lt.get_or_insert_with(|| parse_quote!('_)));
		} else {
			self.visit_type_mut(&mut receiver.ty);
		}
	}

	fn visit_type_reference_mut(&mut self, ty: &mut TypeReference) {
		ty.lifetime.get_or_insert_with(|| self.name());
		visit_type_reference_mut(self, ty);
	}

	fn visit_lifetime_mut(&mut self, lt: &mut Lifetime) {
		if lt.ident == "_" {
			*lt = self.name();
		}
	}

	fn visit_type_impl_trait_mut(&mut self, ty: &mut TypeImplTrait) {
		visit_type_impl_trait_mut(self, ty);
		let bound = &self.bound;

		ty.bounds.push(parse_quote!(#bound));
	}

	fn visit_type_bare_fn_mut(&mut self, _: &mut TypeBareFn) {}

	fn visit_parenthesized_generic_arguments_mut(
		&mut self,
		_: &mut ParenthesizedGenericArguments,
	) {
	}
}
