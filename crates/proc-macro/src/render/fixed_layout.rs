//! Constant-offset decode for accounts whose Borsh encoding has a fixed size.
//!
//! The reads walk the same `FieldIr` list that `render_field` gives to the
//! Borsh derive, so both decoders see one layout. A generated read returns
//! `None` for any byte that Borsh rejects, and the caller then runs Borsh.

use std::collections::{HashMap, HashSet};

use proc_macro2::TokenStream;
use quote::{format_ident, quote};

use crate::{
    intermediate_representation::{
        EnumTagIr, FieldIr, FieldTypeIr, LabelIr, OneofIr, OneofKindIr, OptionPrefixIr, ScalarIr,
        SchemaIr, TypeIr,
    },
    utils::unsuffixed,
};

enum Shape<'a> {
    Struct(&'a TypeIr),
    Enum(&'a OneofIr, EnumTagIr),
}

pub struct FixedLayouts<'a> {
    ir: &'a SchemaIr,
    account_names: HashSet<&'a str>,
    sizes: HashMap<String, Option<usize>>,
    visiting: HashSet<String>,
    emitted: HashSet<String>,
    items: TokenStream,
}

impl<'a> FixedLayouts<'a> {
    pub fn new(ir: &'a SchemaIr) -> Self {
        Self {
            ir,
            account_names: super::rust_types_from_ir::account_names(ir),
            sizes: HashMap::new(),
            visiting: HashSet::new(),
            emitted: HashSet::new(),
            items: TokenStream::new(),
        }
    }

    /// Emit the fast path for an account and return its body size, or `None`
    /// when a field has no fixed Borsh size.
    pub fn account(&mut self, name: &str) -> Option<usize> {
        if !self.account_names.contains(name) {
            return None;
        }

        // Size the whole tree first, so emission below never stops halfway.
        let size = self.type_size(name)?;
        self.emit_type(name)?;

        Some(size)
    }

    /// The `__layout_read` fns, plus the bounds-checked slice helper they share.
    pub fn into_items(self) -> TokenStream {
        if self.emitted.is_empty() {
            return TokenStream::new();
        }

        let items = self.items;

        quote! {
            #[inline]
            fn __layout_chunk<const N: usize>(
                b: &[u8],
                at: usize,
            ) -> ::core::option::Option<&[u8; N]> {
                b.get(at..)?.first_chunk::<N>()
            }

            #items
        }
    }

    /// The rendered type for `name`: an enum oneof parent wins, else the one
    /// struct that `rust_types_from_ir` renders under this name.
    fn shape(&self, name: &str) -> Option<Shape<'a>> {
        let ir = self.ir;
        let mut oneofs = ir.oneofs.iter().filter(|o| o.parent_message == name);

        if let Some(oneof) = oneofs.next() {
            return match (&oneof.kind, oneofs.next()) {
                (OneofKindIr::Enum(tag), None) => Some(Shape::Enum(oneof, *tag)),
                _ => None,
            };
        }

        let mut rendered = ir.types.iter().filter(|t| {
            t.name == name && super::rust_types_from_ir::is_top_level_struct(t, &self.account_names)
        });

        let found = rendered.next()?;

        rendered.next().is_none().then_some(Shape::Struct(found))
    }

    fn type_size(&mut self, name: &str) -> Option<usize> {
        if let Some(size) = self.sizes.get(name) {
            return *size;
        }

        if !self.visiting.insert(name.to_string()) {
            return None;
        }

        let size = match self.shape(name) {
            Some(Shape::Struct(t)) => t.fields.iter().try_fold(0usize, |size, field| {
                size.checked_add(self.field_size(field)?)
            }),
            Some(Shape::Enum(oneof, tag)) => self.enum_size(oneof, &tag),
            None => None,
        };

        self.visiting.remove(name);
        self.sizes.insert(name.to_string(), size);

        size
    }

    /// Tag plus payload, when every variant payload has the same fixed size.
    fn enum_size(&mut self, oneof: &OneofIr, tag: &EnumTagIr) -> Option<usize> {
        let mut payload = None;

        for variant in &oneof.variants {
            let size = self.type_size(&variant.message_type)?;

            if *payload.get_or_insert(size) != size {
                return None;
            }
        }

        let (_, width) = super::rust_types_from_ir::enum_tag_type(
            tag,
            &oneof.parent_message,
            oneof.variants.len(),
        );

        width.checked_add(payload?)
    }

    fn field_size(&mut self, field: &FieldIr) -> Option<usize> {
        let item = self.item_size(&field.field_type)?;

        match &field.label {
            LabelIr::Singular => Some(item),
            LabelIr::FixedArray(count) => item.checked_mul(*count),
            // Borsh reads the padding only for `None`, so it must equal the item size.
            LabelIr::Optional(encoding) if encoding.none_padding == Some(item) => {
                prefix_width(&encoding.prefix).checked_add(item)
            },
            LabelIr::Optional(_) | LabelIr::Repeated => None,
        }
    }

    fn item_size(&mut self, field_type: &FieldTypeIr) -> Option<usize> {
        match field_type {
            FieldTypeIr::Scalar(scalar) => scalar_size(scalar),
            FieldTypeIr::Message(name) => self.type_size(name),
        }
    }

    fn emit_type(&mut self, name: &str) -> Option<()> {
        if self.emitted.contains(name) {
            return Some(());
        }

        let size = self.type_size(name)?;
        let ident = format_ident!("{}", name);

        let shape = self.shape(name)?;
        let no_fields = matches!(&shape, Shape::Struct(t) if t.fields.is_empty());

        let body = match shape {
            Shape::Struct(t) => {
                let mut at = 0usize;
                let mut inits = Vec::with_capacity(t.fields.len());

                for field in &t.fields {
                    let field_ident = format_ident!("{}", field.name);
                    let read = self.read_field(field, at)?;

                    inits.push(quote! { #field_ident: #read });
                    at = at.checked_add(self.field_size(field)?)?;
                }

                quote! { ::core::option::Option::Some(Self { #(#inits),* }) }
            },
            Shape::Enum(oneof, tag) => self.read_enum(oneof, &tag)?,
        };

        // A struct with no fields never reads its buffer.
        let param = if no_fields {
            quote! { _ }
        } else {
            quote! { b }
        };
        let size = unsuffixed(size as u64);

        self.items.extend(quote! {
            impl #ident {
                #[inline]
                fn __layout_read(#param: &[u8; #size]) -> ::core::option::Option<Self> {
                    #body
                }
            }
        });
        self.emitted.insert(name.to_string());

        Some(())
    }

    /// Matches the `BorshDeserialize` impl in `render_enum_oneof`: the tag is
    /// the variant position, read in the tag's width and byte order.
    fn read_enum(&mut self, oneof: &OneofIr, tag: &EnumTagIr) -> Option<TokenStream> {
        let (tag_type, width) = super::rust_types_from_ir::enum_tag_type(
            tag,
            &oneof.parent_message,
            oneof.variants.len(),
        );
        let width_lit = unsuffixed(width as u64);
        let from_bytes = if tag.endian == codama_nodes::Endianness::Be {
            quote! { from_be_bytes }
        } else {
            quote! { from_le_bytes }
        };

        let mod_ident = format_ident!("{}", crate::utils::to_snake_case(&oneof.parent_message));
        let field_ident = format_ident!("{}", oneof.field_name);

        let mut arms = Vec::with_capacity(oneof.variants.len());

        for (index, variant) in oneof.variants.iter().enumerate() {
            let disc = unsuffixed(index as u64);
            let variant_ident = format_ident!("{}", variant.variant_name);
            let read = self.read_item(
                &FieldTypeIr::Message(variant.message_type.clone()),
                quote!(#width_lit),
            )?;

            arms.push(quote! { #disc => #mod_ident::Kind::#variant_ident(#read) });
        }

        Some(quote! {
            let tag = #tag_type::#from_bytes(*__layout_chunk::<#width_lit>(b, 0)?);
            let #field_ident = match tag {
                #(#arms,)*
                _ => return ::core::option::Option::None,
            };

            ::core::option::Option::Some(Self { #field_ident })
        })
    }

    fn read_field(&mut self, field: &FieldIr, at: usize) -> Option<TokenStream> {
        let at_lit = unsuffixed(at as u64);

        match &field.label {
            LabelIr::Singular => self.read_item(&field.field_type, quote! { #at_lit }),
            LabelIr::FixedArray(count) => {
                let count = unsuffixed(*count as u64);
                let item_size = unsuffixed(self.item_size(&field.field_type)? as u64);
                let read =
                    self.read_item(&field.field_type, quote! { #at_lit + i * #item_size })?;

                Some(quote! {{
                    let mut items = ::std::vec::Vec::with_capacity(#count);

                    // A count of 0 makes an empty range, which clippy denies.
                    #[allow(clippy::reversed_empty_ranges)]
                    for i in 0..#count {
                        items.push(#read);
                    }

                    items
                }})
            },
            LabelIr::Optional(encoding) => {
                let width = prefix_width(&encoding.prefix);
                let is_some = read_option_prefix(&encoding.prefix, &at_lit);
                let item_at = unsuffixed(at.checked_add(width)? as u64);
                let read = self.read_item(&field.field_type, quote! { #item_at })?;

                Some(quote! {
                    if #is_some {
                        ::core::option::Option::Some(#read)
                    } else {
                        ::core::option::Option::None
                    }
                })
            },
            LabelIr::Repeated => None,
        }
    }

    fn read_item(&mut self, field_type: &FieldTypeIr, at: TokenStream) -> Option<TokenStream> {
        let scalar = match field_type {
            FieldTypeIr::Scalar(scalar) => scalar,
            FieldTypeIr::Message(name) => {
                let size = unsuffixed(self.type_size(name)? as u64);
                let ident = format_ident!("{}", name);

                self.emit_type(name)?;

                return Some(quote! { #ident::__layout_read(__layout_chunk::<#size>(b, #at)?)? });
            },
        };

        // `scalar_size` is the one width table for both the sizer and the reads.
        let width = unsuffixed(scalar_size(scalar)? as u64);
        let chunk = quote! { __layout_chunk::<#width>(b, #at)? };
        let number = |ty: TokenStream| quote! { #ty::from_le_bytes(*#chunk) };

        Some(match scalar {
            ScalarIr::Bool => quote! {
                match #chunk[0] {
                    0 => false,
                    1 => true,
                    _ => return ::core::option::Option::None,
                }
            },
            ScalarIr::U8 => number(quote!(u8)),
            ScalarIr::I8 => number(quote!(i8)),
            ScalarIr::U16 => number(quote!(u16)),
            ScalarIr::I16 => number(quote!(i16)),
            ScalarIr::Uint32 => number(quote!(u32)),
            ScalarIr::Int32 => number(quote!(i32)),
            ScalarIr::Uint64 => number(quote!(u64)),
            ScalarIr::Int64 => number(quote!(i64)),
            ScalarIr::U128 => number(quote!(u128)),
            ScalarIr::I128 => number(quote!(i128)),
            // The generated Borsh hooks read floats permissively, so NaN is accepted.
            ScalarIr::Float => number(quote!(f32)),
            ScalarIr::Double => number(quote!(f64)),
            ScalarIr::PublicKey => quote! { Pubkey::from(*#chunk) },
            ScalarIr::FixedBytes(_) => quote! { #chunk.to_vec() },
            ScalarIr::ShortU16
            | ScalarIr::String
            | ScalarIr::Bytes
            | ScalarIr::SizePrefixedBytes { .. }
            | ScalarIr::SizePrefixedString { .. } => return None,
        })
    }
}

fn scalar_size(scalar: &ScalarIr) -> Option<usize> {
    match scalar {
        ScalarIr::Bool | ScalarIr::U8 | ScalarIr::I8 => Some(1),
        ScalarIr::U16 | ScalarIr::I16 => Some(2),
        ScalarIr::Uint32 | ScalarIr::Int32 | ScalarIr::Float => Some(4),
        ScalarIr::Uint64 | ScalarIr::Int64 | ScalarIr::Double => Some(8),
        ScalarIr::U128 | ScalarIr::I128 => Some(16),
        ScalarIr::PublicKey => Some(32),
        ScalarIr::FixedBytes(size) => Some(*size),
        ScalarIr::ShortU16
        | ScalarIr::String
        | ScalarIr::Bytes
        | ScalarIr::SizePrefixedBytes { .. }
        | ScalarIr::SizePrefixedString { .. } => None,
    }
}

/// Byte width of an option prefix. A `short_u16` prefix is read as one byte, 0 or 1.
fn prefix_width(prefix: &OptionPrefixIr) -> usize {
    match prefix {
        OptionPrefixIr::FixedWidth { byte_len, .. } => *byte_len,
        OptionPrefixIr::ShortU16 => 1,
    }
}

/// A `bool` expression that returns `None` from the read for a prefix other
/// than 0 or 1 in the prefix format, the values `borsh_deserialize_option_prefix` accepts.
fn read_option_prefix(prefix: &OptionPrefixIr, at: &proc_macro2::Literal) -> TokenStream {
    let (width, one, big_endian) = match prefix {
        OptionPrefixIr::FixedWidth {
            byte_len,
            one_value,
            big_endian,
        } => (*byte_len, *one_value, *big_endian),
        OptionPrefixIr::ShortU16 => (1, 1, false),
    };

    let int = format_ident!("u{}", width * 8);
    let width = unsuffixed(width as u64);
    let one = proc_macro2::Literal::u128_unsuffixed(one);
    let from_bytes = if big_endian {
        quote! { from_be_bytes }
    } else {
        quote! { from_le_bytes }
    };

    quote! {
        match #int::#from_bytes(*__layout_chunk::<#width>(b, #at)?) {
            0 => false,
            #one => true,
            _ => return ::core::option::Option::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layouts(idl: &str) -> SchemaIr {
        let path = format!("{}/../../tests/idls/{idl}", env!("CARGO_MANIFEST_DIR"));
        let (root, events) = crate::parse::load_idl(path).expect("test IDL loads");

        crate::intermediate_representation::build_schema_ir(&root, &events, None)
    }

    #[test]
    fn sizes_match_the_idl_account_size() {
        let perpetuals = layouts("perpetuals.json");
        let mut fixed = FixedLayouts::new(&perpetuals);

        assert_eq!(fixed.account("Custody"), Some(1117 - 8));
        assert_eq!(fixed.account("Pool"), None);

        let curve = layouts("dynamic_bonding_curve.json");
        let mut fixed = FixedLayouts::new(&curve);

        assert_eq!(fixed.account("PoolConfig"), Some(1048 - 8));

        // The read side relies on this: a Vec never gets a size.
        let variable = layouts("fixed_layout.json");
        let mut fixed = FixedLayouts::new(&variable);

        assert_eq!(fixed.type_size("VecRead"), None);
    }
}
