//! Procedural macro support for the `explainable` crate.
//!
//! This crate is an implementation detail. Use the re-exported
//! `explainable::explainable` attribute macro rather than depending on this
//! crate directly.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{FnArg, ItemTrait, Pat, ReturnType, TraitItem, Type, parse_macro_input};

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Returns `true` when `ty` looks like a `Result`-style type --- either the
/// stdlib `Result<T, E>` or a type alias whose name ends with `"Result"` (e.g.
/// `AudioSampleResult<T>`).
fn looks_like_result(ty: &Type) -> bool {
    match ty {
        Type::Path(tp) => tp
            .path
            .segments
            .last()
            .map(|s| {
                let name = s.ident.to_string();
                name == "Result" || name.ends_with("Result")
            })
            .unwrap_or(false),
        _ => false,
    }
}

// ─── Attribute macro ──────────────────────────────────────────────────────────

/// Annotate an operation trait to generate the full explaining scaffolding for
/// every method in that trait.
///
/// # What is generated
///
/// Given a trait `Foo`, the macro emits three items **in addition to** the
/// original trait (which is left completely unchanged):
///
/// ## 1. `FooExplainText` --- companion text trait
///
/// ```rust,ignore
/// pub trait FooExplainText: explainable::Explainable + Foo {
///     fn explain_text_some_op(before: &Self, after: &Self) -> String;
///     // one method per operation
/// }
/// ```
///
/// Implement this on your domain type to author the pedagogical explanations.
/// Each method receives the state before and after the operation so that real
/// runtime values can be woven into the text.
///
/// ## 2. `FooExt` --- extension trait for `Explaining<T>`
///
/// ```rust,ignore
/// pub trait FooExt {
///     fn some_op(&mut self, /* original params */) -> &mut Self;
///     // one method per operation
/// }
/// ```
///
/// Bring this into scope (`use my_crate::FooExt`) to call operation methods
/// on an `Explaining<T>` chain.
///
/// ## 3. Blanket impl of `FooExt` for `Explaining<T>`
///
/// ```text
/// impl<T: Explainable + Foo + FooExplainText> FooExt for Explaining<T> { ... }
/// ```
///
/// Each generated method:
/// 1. Clones `inner` as `before`.
/// 2. Calls through to the real, unmodified operation (`self.inner.method(...)`).
/// 3. Builds an `Explanation` --- text from `FooExplainText`,
///    visual from `RenderVisual` --- according to the active `ExplainMode`.
/// 4. Pushes the `Explanation` onto `self.explanations`.
/// 5. Returns `&mut Self` for chaining.
///
/// # Return-type convention
///
/// For the state update (`self.inner = …`) to compile generically, the trait
/// methods should return either:
///
/// - `Self` --- the new value directly, or
/// - `Result<Self, E>` / `FooResult<Self>` --- a `Result` whose `Ok` variant is
///   `Self`.
///
/// Methods whose name ends with `"Result"` or is `"Result"` are unwrapped
/// automatically. If your trait uses a different convention, add a `where`
/// clause or a newtype to bridge the gap.
///
/// # Limitations (open problems, see design.md)
///
/// - Methods whose return type changes the wrapper type (e.g. FFT returns a
///   `Spectrogram` rather than the same type) are not yet handled; the
///   generated code will produce a compile error, acting as a clear signal.
/// - Argument patterns other than `name: Type` (e.g. destructuring) are
///   silently skipped.
///
/// # Example
///
/// ```rust,ignore
/// use explainable::{Explainable, ExplainMode, RenderVisual};
///
/// #[explainable]
/// pub trait AudioProcessing {
///     fn normalize(&self) -> Result<Self, AudioError>;
///     fn scale(&self, factor: f64) -> Result<Self, AudioError>;
/// }
///
/// // Implement the companion text trait
/// impl AudioProcessingExplainText for AudioSamples {
///     fn explain_text_normalize(before: &Self, after: &Self) -> String {
///         format!(
///             "Normalization scaled every sample so the peak absolute value \
///              becomes 1.0. Your peak was {:.4}.",
///             before.peak()
///         )
///     }
///     fn explain_text_scale(before: &Self, after: &Self) -> String {
///         format!("Scaled every sample. Peak went from {:.4} to {:.4}.",
///             before.peak(), after.peak())
///     }
/// }
///
/// // One line to opt in
/// impl Explainable for AudioSamples {}
///
/// // User-facing API
/// use AudioProcessingExt; // bring the extension trait into scope
///
/// let (result, _) = audio
///     .explaining(ExplainMode::Both)
///     .normalize()
///     .scale(0.5)
///     .explain();
/// ```
#[proc_macro_attribute]
pub fn explainable(_args: TokenStream, input: TokenStream) -> TokenStream {
    let trait_def = parse_macro_input!(input as ItemTrait);
    let trait_name = &trait_def.ident;
    let explain_text_trait_name = format_ident!("{}ExplainText", trait_name);
    let ext_trait_name = format_ident!("{}Ext", trait_name);
    let vis = &trait_def.vis;

    // Collect only methods that have a `&self` / `&mut self` receiver.
    let self_methods: Vec<_> = trait_def
        .items
        .iter()
        .filter_map(|item| {
            if let TraitItem::Fn(f) = item {
                let has_receiver = f
                    .sig
                    .inputs
                    .first()
                    .map(|a| matches!(a, FnArg::Receiver(_)))
                    .unwrap_or(false);
                if has_receiver { Some(f) } else { None }
            } else {
                None
            }
        })
        .collect();

    // ── Companion ExplainText trait ──────────────────────────────────────────

    let explain_text_methods: Vec<TokenStream2> = self_methods
        .iter()
        .map(|m| {
            let method_name = &m.sig.ident;
            let explain_fn = format_ident!("explain_text_{}", method_name);
            quote! {
                /// Returns the pedagogical text explanation for the
                #[doc = concat!("`", stringify!(#method_name), "`")]
                /// operation.
                ///
                /// `before` is the state of the value before the operation;
                /// `after` is the state following it. Use real runtime values
                /// from both to make the explanation concrete.
                fn #explain_fn(before: &Self, after: &Self) -> String;
            }
        })
        .collect();

    // ── Extension trait --- method signatures ─────────────────────────────────

    let ext_method_sigs: Vec<TokenStream2> = self_methods
        .iter()
        .map(|m| {
            let method_name = &m.sig.ident;
            let non_recv_params: Vec<_> = m
                .sig
                .inputs
                .iter()
                .filter(|a| !matches!(a, FnArg::Receiver(_)))
                .collect();
            quote! {
                fn #method_name(&mut self, #(#non_recv_params),*) -> &mut Self;
            }
        })
        .collect();

    // ── Blanket impl --- method bodies ─────────────────────────────────────────

    let ext_method_impls: Vec<TokenStream2> = self_methods
        .iter()
        .map(|m| {
            let method_name = &m.sig.ident;
            let explain_fn = format_ident!("explain_text_{}", method_name);

            let non_recv_params: Vec<_> = m
                .sig
                .inputs
                .iter()
                .filter(|a| !matches!(a, FnArg::Receiver(_)))
                .collect();

            // Extract simple `ident: Type` argument names for the call site.
            // Patterns other than `name: Type` are silently skipped --- the
            // compiler will catch any mismatch.
            let arg_idents: Vec<_> = non_recv_params
                .iter()
                .filter_map(|a| {
                    if let FnArg::Typed(pt) = a {
                        if let Pat::Ident(pi) = pt.pat.as_ref() {
                            Some(&pi.ident)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect();

            // Decide how to update `self.inner` based on the return type.
            let is_result = match &m.sig.output {
                ReturnType::Type(_, ty) => looks_like_result(ty),
                ReturnType::Default => false,
            };

            let update_inner = if is_result {
                quote! {
                    self.inner = self.inner.#method_name(#(#arg_idents),*).unwrap();
                }
            } else {
                quote! {
                    self.inner = self.inner.#method_name(#(#arg_idents),*);
                }
            };

            quote! {
                fn #method_name(&mut self, #(#non_recv_params),*) -> &mut Self {
                    let before = self.inner.clone();
                    #update_inner
                    let text = match self.mode {
                        ::explainable::ExplainMode::Text
                        | ::explainable::ExplainMode::Both => Some(
                            <T as #explain_text_trait_name>::#explain_fn(
                                &before,
                                &self.inner,
                            ),
                        ),
                        _ => None,
                    };
                    let visual = match self.mode {
                        ::explainable::ExplainMode::Visual
                        | ::explainable::ExplainMode::Both => Some(
                            <T as ::explainable::RenderVisual>::render_visual(
                                &before,
                                &self.inner,
                            ),
                        ),
                        _ => None,
                    };
                    self.explanations.push(::explainable::Explanation::new(
                        self.mode,
                        text,
                        visual,
                    ));
                    self
                }
            }
        })
        .collect();

    // ── Assemble final output ─────────────────────────────────────────────────

    let output = quote! {
        // The original trait is preserved verbatim.
        #trait_def

        /// Companion trait generated by [`#[explainable]`](explainable_macros::explainable).
        ///
        /// Implement one `explain_text_<method>` method per operation to supply
        /// the pedagogical text explanation surfaced (and returned) when that
        /// operation is called inside an [`explainable::Explaining`] chain.
        ///
        /// Each method receives the state of the value `before` and `after` the
        /// operation so that real runtime values can be woven into the text.
        #vis trait #explain_text_trait_name:
            ::explainable::Explainable + #trait_name
        {
            #(#explain_text_methods)*
        }

        /// Extension trait generated by [`#[explainable]`](explainable_macros::explainable).
        ///
        /// Implemented automatically for [`explainable::Explaining<T>`] where
        /// `T: Explainable + Trait + TraitExplainText`. Bring this into scope
        /// to call operation methods on an explaining chain:
        ///
        /// ```rust,ignore
        /// use my_crate::FooExt;
        ///
        /// let (result, _) = value
        ///     .explaining(ExplainMode::Both)
        ///     .some_op()
        ///     .explain();
        /// ```
        #vis trait #ext_trait_name {
            #(#ext_method_sigs)*
        }

        impl<T> #ext_trait_name for ::explainable::Explaining<T>
        where
            T: ::explainable::Explainable + #trait_name + #explain_text_trait_name,
        {
            #(#ext_method_impls)*
        }
    };

    output.into()
}
