//! Borsh codecs for lists whose Codama count is not a u32 LE prefix. A field points
//! `deserialize_with` and `serialize_with` at helpers emitted once per program module by
//! [`helpers`].
use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::LitStr;

use super::size_prefixed_bytes::{prefix_of, prefix_type};
use crate::intermediate_representation::{
    FieldIr, FieldTypeIr, LabelIr, ListCountIr, ScalarIr, SchemaIr,
};

/// The count of a list that borsh's `Vec<T>` cannot read, `None` for every other field.
fn custom_count(field: &FieldIr) -> Option<&ListCountIr> {
    match &field.label {
        LabelIr::Repeated(count) if *count != ListCountIr::Borsh => Some(count),
        _ => None,
    }
}

///
/// Borsh attrs for a list with a custom count. Empty for every other field.
///
/// Example output:
///
/// ```rust, ignore
/// #[borsh(
///     deserialize_with = "borsh_deserialize_prefixed_list::<ShipsternNumberSizePrefix<1, false>, ShipsternBorshItem, _, _>",
///     serialize_with = "borsh_serialize_prefixed_list::<ShipsternNumberSizePrefix<1, false>, ShipsternBorshItem, _, _>"
/// )]
/// ```
///
pub fn attrs(field: &FieldIr, path_prefix: &str) -> TokenStream {
    let Some(count) = custom_count(field) else {
        return quote! {};
    };

    let item = match &field.field_type {
        FieldTypeIr::Scalar(ScalarIr::FixedBytes(size)) => {
            format!("{path_prefix}ShipsternFixedBytesItem<{size}>")
        },
        FieldTypeIr::Scalar(ScalarIr::Float | ScalarIr::Double) => {
            format!("{path_prefix}ShipsternFloatItem")
        },
        other => match prefix_of(other) {
            Some((format, endian)) => {
                let prefix = prefix_type(format, endian, path_prefix, &field.name);

                format!("{path_prefix}ShipsternSizePrefixedItem<{prefix}>")
            },
            None => format!("{path_prefix}ShipsternBorshItem"),
        },
    };

    let (kind, args) = match count {
        ListCountIr::Prefixed(format, endian) => {
            let prefix = prefix_type(*format, *endian, path_prefix, &field.name);

            ("prefixed", format!("{prefix}, {item}, _, _"))
        },
        ListCountIr::Remainder => ("remainder", format!("{item}, _, _")),
        ListCountIr::Borsh => unreachable!("custom_count returns None"),
    };

    let path = |verb: &str| {
        LitStr::new(
            &format!("{path_prefix}borsh_{verb}_{kind}_list::<{args}>"),
            Span::call_site(),
        )
    };
    let (deserialize, serialize) = (path("deserialize"), path("serialize"));

    quote! {
        #[borsh(
            deserialize_with = #deserialize,
            serialize_with = #serialize
        )]
    }
}

/// The list codecs the field attrs point at. Emits only what the schema reaches; an unused
/// helper is a dead_code warning downstream.
pub fn helpers(schema_ir: &SchemaIr) -> TokenStream {
    let lists: Vec<(&FieldIr, &ListCountIr)> = schema_ir
        .types
        .iter()
        .flat_map(|type_ir| &type_ir.fields)
        .filter_map(|field| Some((field, custom_count(field)?)))
        .collect();

    if lists.is_empty() {
        return quote! {};
    }

    let has_item =
        |predicate: fn(&FieldTypeIr) -> bool| lists.iter().any(|(f, _)| predicate(&f.field_type));
    let is_fixed_bytes =
        |t: &FieldTypeIr| matches!(t, FieldTypeIr::Scalar(ScalarIr::FixedBytes(_)));
    let is_float =
        |t: &FieldTypeIr| matches!(t, FieldTypeIr::Scalar(ScalarIr::Float | ScalarIr::Double));

    let fixed_bytes = has_item(is_fixed_bytes).then(fixed_bytes_item);
    let float = has_item(is_float).then(float_item);
    let size_prefixed = has_item(|t| prefix_of(t).is_some()).then(size_prefixed_item);
    let borsh = lists
        .iter()
        .any(|(f, _)| {
            let t = &f.field_type;

            !is_fixed_bytes(t) && !is_float(t) && prefix_of(t).is_none()
        })
        .then(borsh_item);

    let is_remainder = |count: &ListCountIr| *count == ListCountIr::Remainder;
    let prefixed = lists
        .iter()
        .any(|(_, count)| !is_remainder(count))
        .then(prefixed_list);
    let remainder = lists
        .iter()
        .any(|(_, count)| is_remainder(count))
        .then(remainder_list);

    quote! {
        /// How one list item is read and written.
        trait ShipsternListItem<T> {
            fn read<R: ::borsh::io::Read>(
                reader: &mut R,
            ) -> ::core::result::Result<T, ::borsh::io::Error>;

            fn write<W: ::borsh::io::Write>(
                item: &T,
                writer: &mut W,
            ) -> ::core::result::Result<(), ::borsh::io::Error>;
        }

        #borsh
        #fixed_bytes
        #float
        #size_prefixed
        #prefixed
        #remainder
    }
}

fn borsh_item() -> TokenStream {
    quote! {
        struct ShipsternBorshItem;

        impl<T: ::borsh::BorshDeserialize + ::borsh::BorshSerialize> ShipsternListItem<T>
            for ShipsternBorshItem
        {
            fn read<R: ::borsh::io::Read>(
                reader: &mut R,
            ) -> ::core::result::Result<T, ::borsh::io::Error> {
                T::deserialize_reader(reader)
            }

            fn write<W: ::borsh::io::Write>(
                item: &T,
                writer: &mut W,
            ) -> ::core::result::Result<(), ::borsh::io::Error> {
                item.serialize(writer)
            }
        }
    }
}

fn fixed_bytes_item() -> TokenStream {
    quote! {
        struct ShipsternFixedBytesItem<const N: usize>;

        impl<const N: usize> ShipsternListItem<Vec<u8>> for ShipsternFixedBytesItem<N> {
            fn read<R: ::borsh::io::Read>(
                reader: &mut R,
            ) -> ::core::result::Result<Vec<u8>, ::borsh::io::Error> {
                borsh_deserialize_fixed_bytes::<N, _>(reader)
            }

            fn write<W: ::borsh::io::Write>(
                item: &Vec<u8>,
                writer: &mut W,
            ) -> ::core::result::Result<(), ::borsh::io::Error> {
                borsh_serialize_fixed_bytes::<N, _>(item, writer)
            }
        }
    }
}

fn float_item() -> TokenStream {
    let impls = [
        (
            quote!(f32),
            quote!(borsh_deserialize_f32_permissive),
            quote!(borsh_serialize_f32_permissive),
        ),
        (
            quote!(f64),
            quote!(borsh_deserialize_f64_permissive),
            quote!(borsh_serialize_f64_permissive),
        ),
    ]
    .map(|(float, read, write)| {
        quote! {
            impl ShipsternListItem<#float> for ShipsternFloatItem {
                fn read<R: ::borsh::io::Read>(
                    reader: &mut R,
                ) -> ::core::result::Result<#float, ::borsh::io::Error> {
                    #read(reader)
                }

                fn write<W: ::borsh::io::Write>(
                    item: &#float,
                    writer: &mut W,
                ) -> ::core::result::Result<(), ::borsh::io::Error> {
                    #write(item, writer)
                }
            }
        }
    });

    quote! {
        struct ShipsternFloatItem;

        #(#impls)*
    }
}

fn size_prefixed_item() -> TokenStream {
    quote! {
        struct ShipsternSizePrefixedItem<P>(::core::marker::PhantomData<P>);

        impl<P: ShipsternSizePrefix, T: ShipsternSizePrefixed> ShipsternListItem<T>
            for ShipsternSizePrefixedItem<P>
        {
            fn read<R: ::borsh::io::Read>(
                reader: &mut R,
            ) -> ::core::result::Result<T, ::borsh::io::Error> {
                borsh_deserialize_size_prefixed::<P, T, _>(reader)
            }

            fn write<W: ::borsh::io::Write>(
                item: &T,
                writer: &mut W,
            ) -> ::core::result::Result<(), ::borsh::io::Error> {
                borsh_serialize_size_prefixed::<P, T, _>(item, writer)
            }
        }
    }
}

fn prefixed_list() -> TokenStream {
    quote! {
        fn borsh_deserialize_prefixed_list<
            P: ShipsternSizePrefix,
            I: ShipsternListItem<T>,
            T,
            R: ::borsh::io::Read,
        >(
            reader: &mut R,
        ) -> ::core::result::Result<Vec<T>, ::borsh::io::Error> {
            let len = P::read_length(reader)?;

            borsh_deserialize_items(len, reader, I::read::<R>)
        }

        fn borsh_serialize_prefixed_list<
            P: ShipsternSizePrefix,
            I: ShipsternListItem<T>,
            T,
            W: ::borsh::io::Write,
        >(
            items: &[T],
            writer: &mut W,
        ) -> ::core::result::Result<(), ::borsh::io::Error> {
            P::write_length(items.len(), writer)?;

            items.iter().try_for_each(|item| I::write(item, writer))
        }
    }
}

fn remainder_list() -> TokenStream {
    quote! {
        /// Reads items until the input ends. A partial last item is an error. Each item reads at
        /// least 1 byte (`counted_list_label` checks it), so the loop ends.
        fn borsh_deserialize_remainder_list<
            I: ShipsternListItem<T>,
            T,
            R: ::borsh::io::Read,
        >(
            reader: &mut R,
        ) -> ::core::result::Result<Vec<T>, ::borsh::io::Error> {
            let mut bytes = Vec::new();
            ::borsh::io::Read::read_to_end(reader, &mut bytes)?;

            let mut rest = bytes.as_slice();
            let mut items = Vec::new();

            while !rest.is_empty() {
                items.push(I::read(&mut rest)?);
            }

            ::core::result::Result::Ok(items)
        }

        fn borsh_serialize_remainder_list<
            I: ShipsternListItem<T>,
            T,
            W: ::borsh::io::Write,
        >(
            items: &[T],
            writer: &mut W,
        ) -> ::core::result::Result<(), ::borsh::io::Error> {
            items.iter().try_for_each(|item| I::write(item, writer))
        }
    }
}
