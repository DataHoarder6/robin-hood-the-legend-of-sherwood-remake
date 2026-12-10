//! `#[derive(StateHash)]` — proc-macro that emits a `StateHash` impl.
//!
//! Why a custom trait instead of `std::hash::Hash`? Floats. `f32` and
//! `f64` don't implement `Hash` because of NaN equality. We want a
//! deterministic byte-identical hash of the engine state that includes
//! float fields, so we define a separate `StateHash` trait whose float
//! impls go through `to_bits()`.
//!
//! Every field is hashed in declaration order, calling its
//! `StateHash::state_hash`. Enum discriminants are deliberately hashed by
//! declaration index: reordering variants changes persisted replay hashes
//! and is a hash-schema compatibility change. Moving code or changing
//! documentation must preserve field and variant order.
//!
//! A field excluded from serialization by `#[serde(skip)]`,
//! `#[serde(skip_serializing)]` or `#[serde(skip_deserializing)]` must carry
//! an explicit StateHash choice: `#[state_hash(skip)]` writes a skipped-field
//! marker instead of the value, and `#[state_hash(include)]` hashes the
//! runtime-only value because it steers a decision. `#[state_hash(skip)]` on
//! a serialized field is also legal. `#[state_hash(include)]` on an ordinary
//! field is a no-op. There is no implicit classification: a serde exclusion
//! without a `state_hash` choice is a compile error.
//!
//! Changing a classification changes the hash byte stream, including
//! skipped-field markers, and requires a replay schema decision. Save
//! layout, replay layout/hash schema, and executable build identity are
//! separate contracts; changing one does not automatically version the
//! others.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    Attribute, Data, DataEnum, DeriveInput, Field, Fields, Index, Meta, Token, parse_macro_input,
    punctuated::Punctuated, spanned::Spanned,
};

mod legacy_read;

/// See [`legacy_read`] for the generated reads and supported attributes.
#[proc_macro_derive(LegacyRead, attributes(legacy))]
pub fn derive_legacy_read(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match legacy_read::expand(&input) {
        Ok(expanded) => TokenStream::from(expanded),
        Err(error) => error.to_compile_error().into(),
    }
}

/// Derive a `StateHash` impl.
///
/// # Example (must compile)
///
/// ```
/// # use robin_state_hash_derive::StateHash;
/// # #[derive(StateHash)]
/// struct DecisionInput {
///     #[state_hash(include)]
///     sorting_key: f32,
/// }
/// ```
///
/// # Example (a serde skip needs an explicit `state_hash` choice)
///
/// ```compile_fail
/// # use robin_state_hash_derive::StateHash;
/// # #[derive(StateHash)]
/// struct MissingChoice {
///     #[serde(skip)]
///     scratch: u32,
/// }
/// ```
#[proc_macro_derive(StateHash, attributes(state_hash))]
pub fn derive_state_hash(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_state_hash(&input) {
        Ok(expanded) => TokenStream::from(expanded),
        Err(error) => error.to_compile_error().into(),
    }
}

const UNSUPPORTED_STATE_HASH_META: &str = "unsupported StateHash field attribute; expected \
    #[state_hash(skip)] or #[state_hash(include)]";
const CONFLICTING_STATE_HASH_CHOICES: &str = "conflicting StateHash field choices";
const MISSING_STATE_HASH_CHOICE: &str = "field is excluded from serde but has no explicit \
    StateHash choice; add #[state_hash(skip)] with a documented reason or \
    #[state_hash(include)] to hash it";
const CONTAINER_STATE_HASH: &str = "state_hash attributes belong on fields";

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldHash {
    Include,
    Skip,
}

/// Remember whether a field was seen with each choice, plus the first span
/// that carried a choice, so a conflict can name the later conflicting meta.
#[derive(Default)]
struct FieldHashChoice {
    include: Option<proc_macro2::Span>,
    skip: Option<proc_macro2::Span>,
    serde_exclusion: Option<Attribute>,
}

impl FieldHashChoice {
    fn resolve(self) -> syn::Result<FieldHash> {
        match (self.include, self.skip) {
            (Some(_), Some(_)) => Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                CONFLICTING_STATE_HASH_CHOICES,
            )),
            (Some(_), None) => Ok(FieldHash::Include),
            (None, Some(_)) => Ok(FieldHash::Skip),
            (None, None) => match self.serde_exclusion {
                Some(attr) => Err(syn::Error::new_spanned(attr, MISSING_STATE_HASH_CHOICE)),
                None => Ok(FieldHash::Include),
            },
        }
    }
}

/// Classify one field's hashing.
///
/// A serde exclusion (`skip`, `skip_serializing`, `skip_deserializing`)
/// demands an explicit `#[state_hash(skip)]` or `#[state_hash(include)]`;
/// without one this is an error naming the serde attribute. `skip_serializing_if`
/// is not an exclusion (the field is still persisted sometimes) and does not
/// trigger the rule. Bare `#[state_hash]`, `#[state_hash()]` and any meta
/// other than `skip`/`include` are errors naming both accepted forms. A
/// serde-excluded field that carries both choices is a conflict error.
fn field_hash_choice(field: &Field) -> syn::Result<FieldHash> {
    let mut choice = FieldHashChoice::default();
    for attr in &field.attrs {
        record_field_attrs(&mut choice, attr)?;
    }
    choice.resolve()
}

fn record_field_attrs(choice: &mut FieldHashChoice, attr: &Attribute) -> syn::Result<()> {
    if attr.path().is_ident("serde") {
        record_serde_attr(choice, attr)
    } else if attr.path().is_ident("state_hash") {
        record_state_hash_attr(choice, attr)
    } else {
        Ok(())
    }
}

fn record_serde_attr(choice: &mut FieldHashChoice, attr: &Attribute) -> syn::Result<()> {
    if choice.serde_exclusion.is_some() {
        return Ok(());
    }
    let metas = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    if metas.iter().any(|meta| {
        meta.path().is_ident("skip")
            || meta.path().is_ident("skip_serializing")
            || meta.path().is_ident("skip_deserializing")
    }) {
        choice.serde_exclusion = Some(attr.clone());
    }
    Ok(())
}

fn record_state_hash_attr(choice: &mut FieldHashChoice, attr: &Attribute) -> syn::Result<()> {
    let metas = match &attr.meta {
        Meta::Path(_) => {
            return Err(syn::Error::new_spanned(attr, UNSUPPORTED_STATE_HASH_META));
        }
        Meta::List(list) => {
            list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?
        }
        Meta::NameValue(_) => {
            return Err(syn::Error::new_spanned(attr, UNSUPPORTED_STATE_HASH_META));
        }
    };
    if metas.is_empty() {
        return Err(syn::Error::new_spanned(attr, UNSUPPORTED_STATE_HASH_META));
    }
    for meta in &metas {
        match meta {
            Meta::Path(path) if path.is_ident("skip") => {
                if choice.skip.is_none() {
                    choice.skip = Some(path.span());
                }
            }
            Meta::Path(path) if path.is_ident("include") => {
                if choice.include.is_none() {
                    choice.include = Some(path.span());
                }
            }
            other => {
                return Err(syn::Error::new_spanned(other, UNSUPPORTED_STATE_HASH_META));
            }
        }
    }
    Ok(())
}

fn reject_container_state_hash(attrs: &[Attribute]) -> syn::Result<()> {
    for attr in attrs {
        if attr.path().is_ident("state_hash") {
            return Err(syn::Error::new_spanned(attr, CONTAINER_STATE_HASH));
        }
    }
    Ok(())
}

fn expand_state_hash(input: &DeriveInput) -> syn::Result<TokenStream2> {
    reject_container_state_hash(&input.attrs)?;
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let body = match &input.data {
        Data::Struct(data) => struct_body(&data.fields)?,
        Data::Enum(data) => enum_body(data)?,
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                ident,
                "StateHash cannot be derived for unions",
            ));
        }
    };

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics ::robin_util::state_hash::StateHash for #ident #ty_generics #where_clause {
            fn state_hash<__H: ::core::hash::Hasher>(&self, state: &mut __H) {
                #body
            }
        }
    })
}

fn enum_body(data: &DataEnum) -> syn::Result<TokenStream2> {
    let mut arms = Vec::with_capacity(data.variants.len());
    for (disc, variant) in data.variants.iter().enumerate() {
        let variant_ident = &variant.ident;
        let disc = disc as u64;
        let arm = match &variant.fields {
            Fields::Unit => quote! {
                Self::#variant_ident => {
                    ::core::hash::Hasher::write_u64(state, #disc);
                }
            },
            Fields::Named(fields) => {
                let mut patterns = Vec::with_capacity(fields.named.len());
                let mut calls = Vec::with_capacity(fields.named.len());
                for field in &fields.named {
                    let id = field
                        .ident
                        .as_ref()
                        .expect("named field must have an identifier");
                    if field_hash_choice(field)? == FieldHash::Skip {
                        patterns.push(quote! { #id: _ });
                        calls.push(skipped_hash_call());
                    } else {
                        // Rename bindings so a field named e.g. `state` cannot
                        // shadow the generated hasher parameter `state`.
                        let binding = syn::Ident::new(&format!("__f_{id}"), id.span());
                        patterns.push(quote! { #id: #binding });
                        // Matching the borrowed enum already borrows its fields.
                        // Borrowing again would route through the blanket
                        // `StateHash for &T` implementation unnecessarily.
                        calls.push(hash_call(quote! { #binding }));
                    }
                }
                quote! {
                    Self::#variant_ident { #(#patterns),* } => {
                        ::core::hash::Hasher::write_u64(state, #disc);
                        #(#calls)*
                    }
                }
            }
            Fields::Unnamed(fields) => {
                let mut patterns = Vec::with_capacity(fields.unnamed.len());
                let mut calls = Vec::with_capacity(fields.unnamed.len());
                for (index, field) in fields.unnamed.iter().enumerate() {
                    if field_hash_choice(field)? == FieldHash::Skip {
                        patterns.push(quote! { _ });
                        calls.push(skipped_hash_call());
                    } else {
                        let binding = syn::Ident::new(&format!("__f{index}"), field.span());
                        patterns.push(quote! { #binding });
                        calls.push(hash_call(quote! { #binding }));
                    }
                }
                quote! {
                    Self::#variant_ident( #(#patterns),* ) => {
                        ::core::hash::Hasher::write_u64(state, #disc);
                        #(#calls)*
                    }
                }
            }
        };
        arms.push(arm);
    }

    Ok(quote! {
        match self {
            #(#arms)*
        }
    })
}

fn struct_body(fields: &Fields) -> syn::Result<TokenStream2> {
    let mut calls = Vec::with_capacity(fields.len());
    match fields {
        Fields::Named(fields) => {
            for field in &fields.named {
                if field_hash_choice(field)? == FieldHash::Skip {
                    calls.push(skipped_hash_call());
                } else {
                    let id = field
                        .ident
                        .as_ref()
                        .expect("named field must have an identifier");
                    calls.push(hash_call(quote! { &self.#id }));
                }
            }
        }
        Fields::Unnamed(fields) => {
            for (index, field) in fields.unnamed.iter().enumerate() {
                if field_hash_choice(field)? == FieldHash::Skip {
                    calls.push(skipped_hash_call());
                } else {
                    let index = Index {
                        index: index as u32,
                        span: field.span(),
                    };
                    calls.push(hash_call(quote! { &self.#index }));
                }
            }
        }
        Fields::Unit => {}
    }
    Ok(quote! { #(#calls)* })
}

fn hash_call(accessor: TokenStream2) -> TokenStream2 {
    quote! {
        ::robin_util::state_hash::StateHash::state_hash(#accessor, state);
    }
}

fn skipped_hash_call() -> TokenStream2 {
    quote! {
        ::robin_util::state_hash::hash_skipped_field(state);
    }
}

#[cfg(test)]
mod grammar_tests {
    use super::*;
    use syn::parse_quote;

    fn expand_error(input: TokenStream2) -> String {
        match expand_state_hash(&parse_quote! { #input }) {
            Ok(_) => panic!("expected a StateHash grammar error"),
            Err(error) => error.to_string(),
        }
    }

    fn expansion(input: TokenStream2) -> String {
        expand_state_hash(&parse_quote! { #input })
            .expect("grammar should expand")
            .to_string()
    }

    #[test]
    fn serde_skip_without_a_state_hash_choice_is_rejected() {
        let error = expand_error(quote! {
            struct S {
                #[serde(skip)]
                scratch: u32,
            }
        });
        assert!(
            error.contains("explicit StateHash choice"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn serde_deserializing_skip_without_a_state_hash_choice_is_rejected() {
        let error = expand_error(quote! {
            struct S {
                #[serde(skip_deserializing)]
                scratch: u32,
            }
        });
        assert!(
            error.contains("explicit StateHash choice"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn conflicting_state_hash_choices_are_rejected() {
        let error = expand_error(quote! {
            struct S {
                #[state_hash(skip)]
                #[state_hash(include)]
                scratch: u32,
            }
        });
        assert!(
            error.contains("conflicting StateHash field choices"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn unsupported_state_hash_meta_is_rejected() {
        let error = expand_error(quote! {
            struct S {
                #[state_hash(hash)]
                scratch: u32,
            }
        });
        assert!(
            error.contains("unsupported StateHash field attribute"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn empty_state_hash_attr_is_rejected() {
        let error = expand_error(quote! {
            struct S {
                #[state_hash()]
                scratch: u32,
            }
        });
        assert!(
            error.contains("unsupported StateHash field attribute"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn container_state_hash_attr_is_rejected() {
        let error = expand_error(quote! {
            #[state_hash(skip)]
            struct S {
                scratch: u32,
            }
        });
        assert!(
            error.contains("belong on fields"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn serde_skip_with_each_explicit_choice_expands() {
        let skipped = expansion(quote! {
            struct S {
                #[serde(skip)]
                #[state_hash(skip)]
                scratch: u32,
            }
        });
        assert!(
            skipped.contains("hash_skipped_field"),
            "skip expansion: {skipped}"
        );
        let included = expansion(quote! {
            struct S {
                #[serde(skip)]
                #[state_hash(include)]
                scratch: u32,
            }
        });
        assert!(
            !included.contains("hash_skipped_field"),
            "include expansion: {included}"
        );
    }

    #[test]
    fn serde_skip_serializing_if_does_not_demand_a_choice() {
        let expanded = expansion(quote! {
            struct S {
                #[serde(skip_serializing_if = "Option::is_none")]
                scratch: Option<u32>,
            }
        });
        assert!(!expanded.contains("hash_skipped_field"), "{expanded}");
    }
}
