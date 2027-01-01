use crate::intermediate_representation::{
    FieldIr, FieldTypeIr, LabelIr, ListCountIr, OptionEncodingIr, OptionPrefixIr, ScalarIr,
    SchemaIr, TypeIr, TypeKindIr,
};

/// Common interface for field-like nodes from Codama (both struct fields and instruction arguments).
/// Used to deduplicate logic
pub trait FieldLikeNode {
    fn name(&self) -> &codama_nodes::CamelCaseString;
    fn r#type(&self) -> &codama_nodes::TypeNode;
    fn default_value_strategy(&self) -> Option<codama_nodes::DefaultValueStrategy>;
    /// The default as wire bytes, `None` unless it is bytes or an unsigned number.
    fn default_bytes(&self) -> Option<Vec<u8>>;

    fn is_omitted(&self) -> bool {
        self.default_value_strategy() == Some(codama_nodes::DefaultValueStrategy::Omitted)
    }
}

impl FieldLikeNode for codama_nodes::StructFieldTypeNode {
    fn name(&self) -> &codama_nodes::CamelCaseString { &self.name }

    fn r#type(&self) -> &codama_nodes::TypeNode { &self.r#type }

    fn default_value_strategy(&self) -> Option<codama_nodes::DefaultValueStrategy> {
        self.default_value_strategy
    }

    fn default_bytes(&self) -> Option<Vec<u8>> {
        value_bytes(&self.r#type, (*self.default_value).as_ref()?)
    }
}

impl FieldLikeNode for codama_nodes::InstructionArgumentNode {
    fn name(&self) -> &codama_nodes::CamelCaseString { &self.name }

    fn r#type(&self) -> &codama_nodes::TypeNode { &self.r#type }

    fn default_value_strategy(&self) -> Option<codama_nodes::DefaultValueStrategy> {
        self.default_value_strategy
    }

    fn default_bytes(&self) -> Option<Vec<u8>> {
        use codama_nodes::InstructionInputValueNode as V;

        match (*self.default_value).as_ref()? {
            V::BytesValue(bytes) => crate::parse::try_decode_bytes(bytes),
            V::NumberValue(number) => number_bytes(&self.r#type, number),
            _ => None,
        }
    }
}

/// Wire bytes of a bytes or unsigned number value of type `ty`.
fn value_bytes(ty: &codama_nodes::TypeNode, value: &codama_nodes::ValueNode) -> Option<Vec<u8>> {
    match value {
        codama_nodes::ValueNode::Bytes(bytes) => crate::parse::try_decode_bytes(bytes),
        codama_nodes::ValueNode::Number(number) => number_bytes(ty, number),
        _ => None,
    }
}

fn number_bytes(
    ty: &codama_nodes::TypeNode,
    number: &codama_nodes::NumberValueNode,
) -> Option<Vec<u8>> {
    let codama_nodes::Number::UnsignedInteger(value) = number.number else {
        return None;
    };

    crate::render::instruction_parser::try_number_discriminator_bytes(ty, value).ok()
}

///
/// Build IR fields from any field-like nodes, handling inline tuple and struct
/// definitions by materializing new messages for them.
///
/// The parser strips the first `prefix_len` fields before it decodes the struct, so the omitted
/// ones among them are left out. Any other omitted field is still on the wire and is kept.
///
/// E.g. for a struct like:
///
/// ```rust, ignore
///   struct MyStruct {
///     field1: u64,
///     field2: (u64, String),
///   }
/// ```
///
/// We materialize:
///
/// ```protobuf
/// message MyStructField2Tuple {
///   uint64 item_0 = 1;
///   string item_1 = 2;
/// }
///
/// message MyStruct {
///   uint64 field1 = 1;
///   MyStructField2Tuple field2 = 2;
/// }
/// ```
///
pub fn build_fields_ir(
    parent_name: &str,
    fields: &[impl FieldLikeNode],
    prefix_len: usize,
    ir: &mut SchemaIr,
    tuple_msg_kind: TypeKindIr,
) -> Vec<FieldIr> {
    assert_reads_to_end_last(parent_name, fields.iter().map(FieldLikeNode::r#type), ir);

    let mut out = Vec::new();
    let mut tag: u32 = 0;
    let mut seen_names: std::collections::HashMap<String, u32> = std::collections::HashMap::new();

    for (index, field) in fields.iter().enumerate() {
        if field.is_omitted() && index < prefix_len {
            continue;
        }

        tag += 1;

        // Handle duplicate field names by appending a suffix (e.g. `field`, `field_2`, `field_3`, etc.)
        let field_name = {
            let base_name = crate::utils::to_snake_case(field.name());

            let count = seen_names.entry(base_name.clone()).or_insert(0);

            *count += 1;

            if *count > 1 {
                format!("{}_{}", base_name, count)
            } else {
                base_name
            }
        };

        let base_name = format!(
            "{}{}",
            parent_name,
            crate::utils::to_pascal_case(&field_name)
        );

        let (label, field_type) = match bare_bytes_len(field) {
            Some(len) => (
                LabelIr::Singular,
                FieldTypeIr::Scalar(ScalarIr::FixedBytes(len)),
            ),
            None => materialize_type(&base_name, field.r#type(), ir, &tuple_msg_kind),
        };

        out.push(FieldIr {
            name: field_name,
            tag,
            label,
            field_type,
        });
    }

    out
}

///
/// How many leading fields the parser strips with the first discriminator, the only one it
/// matches.
///
/// An omitted field discriminator strips up to its field. If it is kept, or a field before it is,
/// the struct holds them all. A constant strips its own bytes, so its carrier is the leading
/// omitted fields that hold them; an omitted field with other bytes is data after the constant. A
/// size strips nothing.
///
/// ```rust, ignore
/// // constant b7 @0, fields [tag = b7 omitted, version = 01 omitted, amount] -> 1
/// // constant b7 @0, fields [version = 01 omitted, amount]                   -> 0
/// ```
///
pub fn discriminator_prefix_len(
    fields: &[impl FieldLikeNode],
    discriminators: &[codama_nodes::DiscriminatorNode],
    ir: &SchemaIr,
) -> usize {
    let node = match discriminators.first() {
        Some(codama_nodes::DiscriminatorNode::Constant(node)) => node,
        Some(codama_nodes::DiscriminatorNode::Field(node)) => {
            return fields
                .iter()
                .take_while(|field| field.is_omitted())
                .position(|field| field.name() == &node.name)
                .map_or(0, |index| index + 1);
        },
        Some(codama_nodes::DiscriminatorNode::Size(_)) | None => return 0,
    };

    let Some(constant) = value_bytes(&node.constant.r#type, &node.constant.value) else {
        return 0;
    };

    let offset = crate::utils::as_index(node.offset);
    let mut start = 0;

    let carrier = fields.iter().take_while(|field| {
        // Bare bytes and a `shortU16` have no fixed size, so the default gives the length.
        let size = ir
            .fixed_size_of_type(field.r#type())
            .or_else(|| field.default_bytes().map(|bytes| bytes.len()));

        let Some(end) = size.map(|size| start + size) else {
            return false;
        };

        let carries = field.is_omitted()
            && end <= offset + constant.len()
            && carries_constant(*field, start..end, offset, &constant);

        start = end;
        carries
    });

    carrier.count()
}

///
/// How many leading fields of an event struct are its discriminators.
///
/// An enveloped payload starts after the last constant. Its struct can hold the envelope too, or
/// start at the event's own discriminator.
///
/// ```rust, ignore
/// // constants e4.. @0, a1.. @8
/// // fields [tag = e4.., disc = a1.., version = 01, amount] -> 2
/// // fields [version = 01, amount]                          -> 0
/// ```
///
pub fn event_prefix_len(
    fields: &[impl FieldLikeNode],
    discriminators: &[codama_nodes::DiscriminatorNode],
    envelope: Option<&crate::parse::CpiEventEnvelope>,
    ir: &SchemaIr,
) -> usize {
    use codama_nodes::DiscriminatorNode as D;

    let mut constants: Vec<_> = discriminators
        .iter()
        .filter_map(|discriminator| match discriminator {
            D::Constant(node) => Some(node.clone()),
            _ => None,
        })
        .collect();

    constants.sort_by_key(|node| node.offset);

    let (Some(envelope), Some(mut last)) = (envelope, constants.pop()) else {
        return discriminator_prefix_len(fields, discriminators, ir);
    };

    let tag = constants.into_iter().next().map(D::Constant);

    if discriminator_prefix_len(fields, tag.as_slice(), ir) == 0 {
        last.offset -= envelope.payload_offset as u64;
    }

    discriminator_prefix_len(fields, &[D::Constant(last)], ir)
}

/// Whether an account matched by the number `constant` is read from byte 0, its tag included.
pub fn struct_holds_tag(
    fields: &[impl FieldLikeNode],
    constant: &codama_nodes::ConstantDiscriminatorNode,
    ir: &SchemaIr,
) -> bool {
    if discriminator_prefix_len(fields, &[constant.clone().into()], ir) == 0 {
        return true;
    }

    // An omitted tag followed by a kept enum of its size with a variant for its value: the IDL
    // declares the one byte twice, and only the enum is in the data.
    let [carrier, next, ..] = fields else {
        return false;
    };

    let tag = value_bytes(&constant.constant.r#type, &constant.constant.value);

    constant.offset == 0
        && !next.is_omitted()
        && carrier.default_bytes() == tag
        && tag.is_some_and(|tag| ir.is_enum_with_tag(next.r#type(), &tag))
}

/// The struct as another type embeds it: without the omitted fields among its first `prefix_len`.
pub fn drop_omitted(
    data: &codama_nodes::StructTypeNode,
    prefix_len: usize,
) -> codama_nodes::StructTypeNode {
    let (prefix, rest) = data.fields.split_at(prefix_len);
    let kept = prefix.iter().filter(|field| !field.is_omitted());

    codama_nodes::StructTypeNode::new(kept.chain(rest).cloned().collect())
}

/// Whether the default of the field at bytes `span` is the constant's bytes where they overlap.
fn carries_constant(
    field: &impl FieldLikeNode,
    span: std::ops::Range<usize>,
    offset: usize,
    constant: &[u8],
) -> bool {
    let mut overlap = span.start.max(offset)..span.end;

    if overlap.is_empty() {
        return true;
    }

    field.default_bytes().is_some_and(|default| {
        default.len() == span.len()
            && overlap.all(|at| default[at - span.start] == constant[at - offset])
    })
}

/// The length of an omitted bare `bytesTypeNode`, which has none of its own: that of its default.
fn bare_bytes_len(field: &impl FieldLikeNode) -> Option<usize> {
    if !field.is_omitted() || !matches!(field.r#type(), codama_nodes::TypeNode::Bytes(_)) {
        return None;
    }

    field.default_bytes().map(|bytes| bytes.len())
}

/// Materialize a Codama type whenever its protobuf form needs a named message,
/// recursing through arrays, maps, sets, tuples and options. Deeper wrappers get
/// suffixes so a name is never reused at another depth.
pub fn materialize_type(
    base_name: &str,
    type_node: &codama_nodes::TypeNode,
    ir: &mut SchemaIr,
    kind: &TypeKindIr,
) -> (LabelIr, FieldTypeIr) {
    use codama_nodes::{Endianness, NestedTypeNodeTrait, NumberFormat, TypeNode as T};

    match type_node {
        T::Struct(struct_type) => {
            let struct_name = materialize_struct_message(base_name, struct_type, ir, kind.clone());
            (LabelIr::Singular, FieldTypeIr::Message(struct_name))
        },

        T::Tuple(tuple) => {
            let tuple_name = format!("{}Tuple", base_name);
            let tuple_name = materialize_tuple_message(&tuple_name, tuple, ir, kind);
            (LabelIr::Singular, FieldTypeIr::Message(tuple_name))
        },

        T::Option(option) => {
            let option_encoding = option_encoding(option, ir, base_name);
            let inner_base = if matches!(&*option.item, T::Struct(_)) {
                base_name.to_string()
            } else {
                format!("{}Value", base_name)
            };
            let (inner_label, inner_type) = materialize_type(&inner_base, &option.item, ir, kind);

            if matches!(inner_label, LabelIr::Singular) {
                return (LabelIr::Optional(option_encoding), inner_type);
            }

            let wrapper_name = ir.push_unique_type(TypeIr {
                name: format!("{}Option", base_name),
                fields: vec![FieldIr {
                    name: "value".to_string(),
                    tag: 1,
                    label: inner_label,
                    field_type: inner_type,
                }],
                kind: kind.clone(),
            });

            (
                LabelIr::Optional(option_encoding),
                FieldTypeIr::Message(wrapper_name),
            )
        },

        T::Array(array) => {
            // Array<struct> can use the field helper directly. More complex
            // items get a distinct name so nested arrays do not collide with
            // their enclosing wrapper.
            let inner_base = if matches!(&*array.item, T::Struct(_)) {
                base_name.to_string()
            } else {
                format!("{}Item", base_name)
            };
            let (inner_label, inner_type) = materialize_type(&inner_base, &array.item, ir, kind);

            assert!(
                !ir.reads_to_end(&array.item),
                "list `{base_name}`: an item reads to the end of the data, so no item can follow \
                 it"
            );

            // After the item, so an unsupported item fails with its own message.
            let outer_label = match &*array.count {
                codama_nodes::CountNode::Fixed(fixed) => {
                    LabelIr::FixedArray(crate::utils::as_index(fixed.value))
                },
                codama_nodes::CountNode::Prefixed(prefixed) => {
                    let prefix = prefixed.prefix.get_nested_type_node();
                    let count = match (prefix.format, prefix.endian) {
                        (NumberFormat::U32, Endianness::Le) => ListCountIr::Borsh,
                        (format, endian) => ListCountIr::Prefixed(format, endian),
                    };

                    counted_list_label(base_name, count, &array.item, ir)
                },
                codama_nodes::CountNode::Remainder(_) => {
                    counted_list_label(base_name, ListCountIr::Remainder, &array.item, ir)
                },
            };

            if matches!(inner_label, LabelIr::Singular) {
                return (outer_label, inner_type);
            }

            let wrapper_name = ir.push_unique_type(TypeIr {
                name: format!("{}Inner", base_name),
                fields: vec![FieldIr {
                    name: "items".to_string(),
                    tag: 1,
                    label: inner_label,
                    field_type: inner_type,
                }],
                kind: kind.clone(),
            });

            (outer_label, FieldTypeIr::Message(wrapper_name))
        },

        // Borsh writes a map as a count then key-value pairs and a set as a count
        // then items, so both decode as arrays of entries or items.
        T::Map(map) => {
            let entry = codama_nodes::StructTypeNode::new(vec![
                codama_nodes::StructFieldTypeNode::new("key", (*map.key).clone()),
                codama_nodes::StructFieldTypeNode::new("value", (*map.value).clone()),
            ]);
            let entries = codama_nodes::ArrayTypeNode::new(entry, (*map.count).clone());

            materialize_type(&format!("{base_name}Entry"), &T::Array(entries), ir, kind)
        },

        T::Set(set) => {
            let items = codama_nodes::ArrayTypeNode::new((*set.item).clone(), (*set.count).clone());

            materialize_type(base_name, &T::Array(items), ir, kind)
        },

        T::Link(link) => {
            let name = crate::utils::to_pascal_case(&link.name);

            if ir.has_type_alias_definition(&name) {
                ir.materialize_type_alias(&name)
            } else {
                ir.resolve_field(LabelIr::Singular, FieldTypeIr::Message(name))
            }
        },

        T::Number(number) => {
            let single_byte = matches!(number.format, NumberFormat::U8 | NumberFormat::I8);

            assert!(
                number.format != NumberFormat::ShortU16
                    && (single_byte || number.endian == Endianness::Le),
                "number `{base_name}`: unsupported format {:?} {:?}; generated parsers read \
                 fixed-width LE numbers",
                number.format,
                number.endian
            );

            (LabelIr::Singular, map_type(type_node))
        },

        other => ir.resolve_field(LabelIr::Singular, map_type(other)),
    }
}

/// A list with no count takes all bytes that are left, so no value can follow it.
pub(super) fn assert_reads_to_end_last<'a>(
    parent_name: &str,
    types: impl DoubleEndedIterator<Item = &'a codama_nodes::TypeNode>,
    ir: &SchemaIr,
) {
    assert!(
        !types.rev().skip(1).any(|ty| ir.reads_to_end(ty)),
        "`{parent_name}`: a list with no count reads to the end of the data, so it must be last"
    );
}

/// A wrapper that ends the struct early also ends its last list, and generated parsers do not read it.
pub(super) fn assert_no_bounded_remainder(
    name: &str,
    data: &codama_nodes::TypeNode,
    ir: &SchemaIr,
) {
    use codama_nodes::TypeNode as T;

    match data {
        T::Struct(_) => {},
        T::HiddenPrefix(w) => assert_no_bounded_remainder(name, &w.r#type, ir),
        _ => assert!(
            !event_struct(data).is_ok_and(|s| ir.reads_to_end(&T::Struct(s.clone()))),
            "`{name}`: a list with no count cannot be inside a fixed size, a size prefix or a \
             suffix"
        ),
    }
}

/// The label of a list with no fixed count. Each item must read at least 1 byte, so that the
/// input bounds the list. An item that is zero-sized in Rust passes with a borsh count, because
/// borsh rejects that list.
fn counted_list_label(
    base_name: &str,
    count: ListCountIr,
    item: &codama_nodes::TypeNode,
    ir: &SchemaIr,
) -> LabelIr {
    assert!(
        ir.min_wire_size(item) > 0
            || (count == ListCountIr::Borsh && ir.is_zero_sized_rust_type(item)),
        "list `{base_name}`: items that can read 0 bytes are not supported; the count would not \
         be bounded by the input"
    );

    LabelIr::Repeated(count)
}

fn option_encoding(
    option: &codama_nodes::OptionTypeNode,
    ir: &SchemaIr,
    base_name: &str,
) -> OptionEncodingIr {
    use codama_nodes::{Endianness, NestedTypeNodeTrait, NumberFormat};

    let prefix_type = option.prefix.get_nested_type_node();
    let prefix = match prefix_type.format {
        NumberFormat::ShortU16 => OptionPrefixIr::ShortU16,
        NumberFormat::U8 | NumberFormat::I8 => OptionPrefixIr::FixedWidth {
            byte_len: 1,
            one_value: 1,
            big_endian: false,
        },
        NumberFormat::U16 | NumberFormat::I16 => OptionPrefixIr::FixedWidth {
            byte_len: 2,
            one_value: 1,
            big_endian: prefix_type.endian == Endianness::Be,
        },
        NumberFormat::U32 | NumberFormat::I32 => OptionPrefixIr::FixedWidth {
            byte_len: 4,
            one_value: 1,
            big_endian: prefix_type.endian == Endianness::Be,
        },
        NumberFormat::U64 | NumberFormat::I64 => OptionPrefixIr::FixedWidth {
            byte_len: 8,
            one_value: 1,
            big_endian: prefix_type.endian == Endianness::Be,
        },
        NumberFormat::U128 | NumberFormat::I128 => OptionPrefixIr::FixedWidth {
            byte_len: 16,
            one_value: 1,
            big_endian: prefix_type.endian == Endianness::Be,
        },
        NumberFormat::F32 => OptionPrefixIr::FixedWidth {
            byte_len: 4,
            one_value: 1.0f32.to_bits() as u128,
            big_endian: prefix_type.endian == Endianness::Be,
        },
        NumberFormat::F64 => OptionPrefixIr::FixedWidth {
            byte_len: 8,
            one_value: 1.0f64.to_bits() as u128,
            big_endian: prefix_type.endian == Endianness::Be,
        },
    };

    let none_padding = option.fixed.unwrap_or(false).then(|| {
        ir.fixed_size_of_type(&option.item)
            .unwrap_or_else(|| panic!("fixed option `{base_name}` has a variable-size item"))
    });

    OptionEncodingIr {
        prefix,
        none_padding,
    }
}

/// Materialize an inline Codama struct as a named helper message.
fn materialize_struct_message(
    struct_msg_name: &str,
    struct_type: &codama_nodes::StructTypeNode,
    ir: &mut SchemaIr,
    type_kind: TypeKindIr,
) -> String {
    let fields = build_fields_ir(
        struct_msg_name,
        &struct_type.fields,
        0,
        ir,
        type_kind.clone(),
    );

    ir.push_unique_type(TypeIr {
        name: struct_msg_name.to_string(),
        fields,
        kind: type_kind,
    })
}

///
/// Recursively materialize a tuple type as a new IR message, registering it in the schema.
///
/// Each tuple item becomes a field named `item_0`, `item_1`, etc.
/// Nested tuples are recursively materialized as their own messages.
///
/// E.g. for a nested tuple `(u64, (bool, String))` with name "MyTuple":
///
/// ```protobuf
/// message MyTupleItem1Tuple {
///   bool item_0 = 1;
///   string item_1 = 2;
/// }
///
/// message MyTuple {
///   uint64 item_0 = 1;
///   MyTupleItem1Tuple item_1 = 2;
/// }
/// ```
///
fn materialize_tuple_message(
    tuple_msg_name: &str,
    tuple: &codama_nodes::TupleTypeNode,
    ir: &mut SchemaIr,
    kind: &TypeKindIr,
) -> String {
    assert_reads_to_end_last(tuple_msg_name, tuple.items.iter(), ir);

    let mut fields = Vec::new();

    for (i, item) in tuple.items.iter().enumerate() {
        let item_name = format!("item_{}", i);
        let tag = (i + 1) as u32;

        let item_base_name = format!(
            "{}{}",
            tuple_msg_name,
            crate::utils::to_pascal_case(&item_name)
        );
        let (label, field_type) = materialize_type(&item_base_name, item, ir, kind);

        fields.push(FieldIr {
            name: item_name,
            tag,
            label,
            field_type,
        });
    }

    ir.push_unique_type(TypeIr {
        name: tuple_msg_name.to_string(),
        fields,
        kind: kind.clone(),
    })
}

/// Map a single Codama type node to its IR scalar/message type.
///
/// Wrappers like Option/Array and Tuple are handled by `materialize_type`.
fn map_type(t: &codama_nodes::TypeNode) -> FieldTypeIr {
    use codama_nodes::{Endianness, NestedTypeNodeTrait, NumberFormat as NF, TypeNode as T};

    match t {
        T::String(_) => FieldTypeIr::Scalar(ScalarIr::String),
        T::SizePrefix(sp) => {
            let prefix = sp.prefix.get_nested_type_node();

            // u32 LE is what borsh writes natively, for both Vec<u8> and String.
            let native = prefix.format == NF::U32 && prefix.endian == Endianness::Le;

            match (sp.r#type.as_ref(), native) {
                (T::Bytes(_), true) => FieldTypeIr::Scalar(ScalarIr::Bytes),
                (T::Bytes(_), false) => FieldTypeIr::Scalar(ScalarIr::SizePrefixedBytes {
                    format: prefix.format,
                    endian: prefix.endian,
                }),
                (_, true) => FieldTypeIr::Scalar(ScalarIr::String),
                (_, false) => FieldTypeIr::Scalar(ScalarIr::SizePrefixedString {
                    format: prefix.format,
                    endian: prefix.endian,
                }),
            }
        },
        T::Bytes(_) => FieldTypeIr::Scalar(ScalarIr::Bytes),
        T::PublicKey(_) => FieldTypeIr::Scalar(ScalarIr::PublicKey),
        T::Boolean(_) => FieldTypeIr::Scalar(ScalarIr::Bool),

        T::Number(n) => match n.format {
            NF::U8 => FieldTypeIr::Scalar(ScalarIr::U8),
            NF::U16 => FieldTypeIr::Scalar(ScalarIr::U16),
            NF::ShortU16 => FieldTypeIr::Scalar(ScalarIr::ShortU16),
            NF::U32 => FieldTypeIr::Scalar(ScalarIr::Uint32),
            NF::U64 => FieldTypeIr::Scalar(ScalarIr::Uint64),
            NF::I8 => FieldTypeIr::Scalar(ScalarIr::I8),
            NF::I16 => FieldTypeIr::Scalar(ScalarIr::I16),
            NF::I32 => FieldTypeIr::Scalar(ScalarIr::Int32),
            NF::I64 => FieldTypeIr::Scalar(ScalarIr::Int64),
            NF::F32 => FieldTypeIr::Scalar(ScalarIr::Float),
            NF::F64 => FieldTypeIr::Scalar(ScalarIr::Double),
            NF::U128 => FieldTypeIr::Scalar(ScalarIr::U128),
            NF::I128 => FieldTypeIr::Scalar(ScalarIr::I128),
        },

        T::Link(link) => FieldTypeIr::Message(crate::utils::to_pascal_case(&link.name)),

        // FixedSize bytes/string => fixed-size bytes (no length prefix on-chain)
        T::FixedSize(node) => match *node.r#type {
            T::Bytes(_) | T::String(_) => FieldTypeIr::Scalar(ScalarIr::FixedBytes(node.size)),

            _ => panic!("map_type not implemented for FixedSize {:?}", node.r#type),
        },

        // Tuple must be handled at call-site via materialize_tuple_message
        T::Tuple(_) => {
            panic!("map_type() called with Tuple; handle tuple via materialize_tuple_message")
        },

        T::Option(o) => map_type(&o.item),
        T::Array(a) => map_type(&a.item),

        other => panic!("map_type not implemented for {:?}", other),
    }
}

/// Unwrap Codama's NestedTypeNode wrappers to get to the underlying StructTypeNode for accounts.
///
/// We expect the account data to always be a struct, but Codama wraps it in various ways (e.g. for fixed-size arrays) so we need to unwrap those.
pub fn unwrap_nested_struct(
    node: &codama_nodes::NestedTypeNode<codama_nodes::StructTypeNode>,
) -> &codama_nodes::StructTypeNode {
    use codama_nodes::NestedTypeNode as N;

    match node {
        N::Value(v) => v,

        N::FixedSize(w) => unwrap_nested_struct(&w.r#type),
        N::HiddenPrefix(w) => unwrap_nested_struct(&w.r#type),
        N::HiddenSuffix(w) => unwrap_nested_struct(&w.r#type),
        N::SizePrefix(w) => unwrap_nested_struct(&w.r#type),

        // If Codama adds more wrappers later, we want to fail loudly.
        other => panic!("Unsupported AccountNode.data wrapper: {:?}", other),
    }
}

/// Unwrap a Codama TypeNode to the underlying StructTypeNode for events.
///
/// Event data is a TypeNode that may be wrapped in a HiddenPrefix (for the discriminator bytes).
pub fn unwrap_event_struct(node: &codama_nodes::TypeNode) -> &codama_nodes::StructTypeNode {
    event_struct(node)
        .unwrap_or_else(|other| panic!("Unsupported EventNode.data wrapper: {:?}", other))
}

/// The struct inside an event's data wrappers, or the node found in its place.
pub fn event_struct(
    node: &codama_nodes::TypeNode,
) -> Result<&codama_nodes::StructTypeNode, &codama_nodes::TypeNode> {
    use codama_nodes::TypeNode as T;

    match node {
        T::Struct(s) => Ok(s),
        T::HiddenPrefix(w) => event_struct(&w.r#type),
        T::HiddenSuffix(w) => event_struct(&w.r#type),
        T::FixedSize(w) => event_struct(&w.r#type),
        T::SizePrefix(w) => event_struct(&w.r#type),
        other => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use codama_nodes::{
        AccountNode, AmountTypeNode, ArrayTypeNode, BytesTypeNode, ConstantDiscriminatorNode,
        ConstantValueNode, DefinedTypeLinkNode, EnumEmptyVariantTypeNode, EnumTypeNode, EventNode,
        FixedSizeTypeNode, HiddenPrefixTypeNode, HiddenSuffixTypeNode, NumberTypeNode,
        NumberValueNode, OptionTypeNode, ShortU16, SizePrefixTypeNode, StringTypeNode,
        StructFieldTypeNode, StructTypeNode, TupleTypeNode, TypeNode, U16, U32, U64, U8,
    };

    use super::*;
    use crate::intermediate_representation::{
        build_accounts::build_accounts, build_events_schema::build_events_schema,
    };

    fn list_label(list: ArrayTypeNode) -> LabelIr {
        let (label, _) = materialize_type(
            "Items",
            &TypeNode::Array(list),
            &mut SchemaIr::default(),
            &TypeKindIr::Helper,
        );

        label
    }

    fn bytes(size: usize) -> FixedSizeTypeNode<TypeNode> {
        FixedSizeTypeNode::new(BytesTypeNode::new(), size)
    }

    /// A fixed count bounds the loop, so zero-size items are safe there.
    #[test]
    fn a_fixed_count_of_zero_size_items_builds() {
        let label = list_label(ArrayTypeNode::fixed(bytes(0), 3));

        assert!(matches!(label, LabelIr::FixedArray(3)));
    }

    #[test]
    #[should_panic(expected = "list `Items`: items that can read 0 bytes are not supported")]
    fn zero_size_bytes_fail_the_build() {
        list_label(ArrayTypeNode::prefixed(bytes(0), NumberTypeNode::le(U32)));
    }

    /// A list with no count takes the bytes of every value after it, also from inside another type.
    #[test]
    fn a_remainder_list_that_is_not_last_fails_the_build() {
        let rest = || ArrayTypeNode::remainder(NumberTypeNode::le(U8));
        let holder = || StructTypeNode::new(vec![StructFieldTypeNode::new("rest", rest())]);
        let build = |ty: TypeNode| {
            std::panic::catch_unwind(|| {
                materialize_type("Data", &ty, &mut SchemaIr::default(), &TypeKindIr::Helper)
            })
        };
        let pair = |first: TypeNode| {
            StructTypeNode::new(vec![
                StructFieldTypeNode::new("first", first),
                StructFieldTypeNode::new("second", NumberTypeNode::le(U8)),
            ])
        };

        for ty in [
            TypeNode::Struct(pair(rest().into())),
            TypeNode::Struct(pair(holder().into())),
            TypeNode::Struct(pair(OptionTypeNode::new(rest()).into())),
            TypeNode::Tuple(TupleTypeNode::new(vec![
                rest().into(),
                NumberTypeNode::le(U8).into(),
            ])),
            TypeNode::Array(ArrayTypeNode::prefixed(
                StructTypeNode::new(vec![
                    StructFieldTypeNode::new("tag", NumberTypeNode::le(U8)),
                    StructFieldTypeNode::new("rest", rest()),
                ]),
                NumberTypeNode::le(U8),
            )),
        ] {
            let message = *build(ty).unwrap_err().downcast::<String>().unwrap();

            assert!(message.contains("reads to the end"), "{message}");
        }

        assert!(build(holder().into()).is_ok());
    }

    #[test]
    #[should_panic(expected = "number `ItemsItem`: unsupported format U64 Be")]
    fn a_big_endian_number_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(
            NumberTypeNode::be(U64),
            NumberTypeNode::le(U32),
        ));
    }

    #[test]
    #[should_panic(expected = "number `ItemsItem`: unsupported format ShortU16 Le")]
    fn a_short_u16_number_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(
            NumberTypeNode::le(ShortU16),
            NumberTypeNode::le(U32),
        ));
    }

    /// Only a kept enum of the tag's size, right after the tag and with a variant for it, is the
    /// tag declared a second time.
    #[test]
    fn a_tag_is_declared_twice_only_by_an_enum_that_can_hold_it() {
        let tag = |omitted_after: bool, r#enum: EnumTypeNode, offset| {
            let omitted = |name: &'static str, value: u32| StructFieldTypeNode {
                default_value_strategy: Some(codama_nodes::DefaultValueStrategy::Omitted),
                default_value: Box::new(Some(NumberValueNode::new(value).into())),
                ..StructFieldTypeNode::new(name, NumberTypeNode::le(U8))
            };

            let mut fields = vec![omitted("tag", 2)];
            fields.extend(omitted_after.then(|| omitted("version", 1)));
            fields.push(StructFieldTypeNode::new("kind", r#enum));

            let constant =
                ConstantValueNode::new(NumberTypeNode::le(U8), NumberValueNode::new(2u32));
            let constant = ConstantDiscriminatorNode::new(constant, offset);

            struct_holds_tag(&fields, &constant, &SchemaIr::default())
        };
        let variants = |count| {
            let variant = |_| EnumEmptyVariantTypeNode::new("v").into();

            EnumTypeNode::new((0..count).map(variant).collect())
        };
        let wide = EnumTypeNode {
            size: NumberTypeNode::le(U16).into(),
            ..variants(3)
        };
        let numbered = |discriminator| {
            EnumTypeNode::new(vec![EnumEmptyVariantTypeNode {
                discriminator: Some(discriminator),
                ..EnumEmptyVariantTypeNode::new("v")
            }
            .into()])
        };

        assert!(tag(false, variants(3), 0));
        assert!(tag(false, numbered(2), 0));

        assert!(!tag(false, variants(2), 0));
        assert!(!tag(false, numbered(3), 0));
        assert!(!tag(false, wide, 0));
        assert!(!tag(true, variants(3), 0));
        assert!(!tag(false, variants(3), 1));
    }

    /// The enum is data of its own when it is omitted too, or when the field before it holds only
    /// the low byte of the tag.
    #[test]
    fn an_enum_after_the_tag_can_be_data_of_its_own() {
        let omitted = |field| StructFieldTypeNode {
            default_value_strategy: Some(codama_nodes::DefaultValueStrategy::Omitted),
            default_value: Box::new(Some(NumberValueNode::new(1u32).into())),
            ..field
        };
        let kind = |size| {
            let variants = vec![EnumEmptyVariantTypeNode::new("v").into(); 2];

            StructFieldTypeNode::new("kind", EnumTypeNode {
                size: NumberTypeNode::le(size).into(),
                ..EnumTypeNode::new(variants)
            })
        };
        let holds = |next, size| {
            let tag = omitted(StructFieldTypeNode::new("tag", NumberTypeNode::le(U8)));
            let constant =
                ConstantValueNode::new(NumberTypeNode::le(size), NumberValueNode::new(1u32));

            struct_holds_tag(
                &[tag, next],
                &ConstantDiscriminatorNode::new(constant, 0),
                &SchemaIr::default(),
            )
        };

        assert!(holds(kind(U8), U8));
        assert!(!holds(omitted(kind(U8)), U8));
        assert!(!holds(kind(U16), U16));
    }

    /// An unsupported item must not be reported as an item that reads 0 bytes.
    #[test]
    #[should_panic(expected = "map_type not implemented for Amount")]
    fn a_list_of_an_unsupported_item_names_the_item() {
        list_label(ArrayTypeNode::prefixed(
            AmountTypeNode::new(NumberTypeNode::le(U64), 2, None),
            NumberTypeNode::le(U32),
        ));
    }

    /// An empty struct is zero-sized in Rust, and borsh's `Vec<T>` rejects it at run time.
    #[test]
    fn an_empty_struct_item_builds() {
        let label = list_label(ArrayTypeNode::prefixed(
            StructTypeNode::new(vec![]),
            NumberTypeNode::le(U32),
        ));

        assert!(matches!(label, LabelIr::Repeated(ListCountIr::Borsh)));
    }

    /// Borsh does not read this list, so nothing rejects the zero-sized items at run time.
    #[test]
    #[should_panic(expected = "list `Items`: items that can read 0 bytes are not supported")]
    fn an_empty_struct_item_with_a_u64_count_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(
            StructTypeNode::new(vec![]),
            NumberTypeNode::le(U64),
        ));
    }

    /// The `Vec<u8>` field makes the struct non-zero-sized, so borsh would loop on the count.
    #[test]
    #[should_panic(expected = "list `Items`: items that can read 0 bytes are not supported")]
    fn a_struct_of_zero_size_bytes_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(
            StructTypeNode::new(vec![StructFieldTypeNode::new("pad", bytes(0))]),
            NumberTypeNode::le(U32),
        ));
    }

    /// An omitted field is in the struct too, so it counts as a `Vec<u8>` field.
    #[test]
    #[should_panic(expected = "list `Items`: items that can read 0 bytes are not supported")]
    fn a_struct_of_omitted_zero_size_bytes_fails_the_build() {
        let pad = StructFieldTypeNode {
            default_value_strategy: Some(codama_nodes::DefaultValueStrategy::Omitted),
            ..StructFieldTypeNode::new("pad", bytes(0))
        };

        list_label(ArrayTypeNode::prefixed(
            StructTypeNode::new(vec![pad]),
            NumberTypeNode::le(U32),
        ));
    }

    /// Each `Vec<String>` item reads 0 bytes, so a 4-byte input would push `u32::MAX` items.
    #[test]
    #[should_panic(expected = "list `Items`: items that can read 0 bytes are not supported")]
    fn a_zero_count_array_of_variable_size_items_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(
            ArrayTypeNode::fixed(StringTypeNode::utf8(), 0),
            NumberTypeNode::le(U32),
        ));
    }

    #[test]
    fn variable_size_items_with_a_prefix_build() {
        for item in [
            TypeNode::String(StringTypeNode::utf8()),
            TypeNode::Option(OptionTypeNode::new(StringTypeNode::utf8())),
            TypeNode::Array(ArrayTypeNode::prefixed(
                StringTypeNode::utf8(),
                NumberTypeNode::le(U32),
            )),
        ] {
            let label = list_label(ArrayTypeNode::prefixed(item, NumberTypeNode::le(U32)));

            assert!(matches!(label, LabelIr::Repeated(ListCountIr::Borsh)));
        }
    }

    /// A fixed count of 0 measures its item, so a type that holds itself must stop the recursion.
    #[test]
    fn a_type_that_holds_itself_stops_the_recursion() {
        let mut ir = SchemaIr::default();
        ir.register_defined_type(
            "Node".to_string(),
            TypeNode::Struct(StructTypeNode::new(vec![
                StructFieldTypeNode::new("tag", NumberTypeNode::le(U8)),
                StructFieldTypeNode::new(
                    "children",
                    ArrayTypeNode::fixed(DefinedTypeLinkNode::new("node"), 0),
                ),
            ])),
        );

        assert_eq!(
            ir.min_wire_size(&TypeNode::Link(DefinedTypeLinkNode::new("node"))),
            1
        );
    }

    /// The suffix or the size ends the list, but the generated parser would read past it.
    #[test]
    fn a_remainder_list_inside_a_bounded_struct_fails_the_build() {
        let list = || {
            StructTypeNode::new(vec![StructFieldTypeNode::new(
                "rest",
                ArrayTypeNode::remainder(NumberTypeNode::le(U8)),
            )])
        };
        let fails = |data: TypeNode| {
            let account = data
                .clone()
                .try_into()
                .map(|data| AccountNode {
                    data,
                    ..AccountNode::new("a", list())
                })
                .unwrap();
            let event = EventNode::new("e", data);

            let account = std::panic::catch_unwind(|| {
                build_accounts(&[account], &mut SchemaIr::default());
            });
            let event = std::panic::catch_unwind(|| {
                build_events_schema(&[event], None, &mut SchemaIr::default());
            });

            (account.is_err(), event.is_err())
        };

        for data in [
            TypeNode::FixedSize(FixedSizeTypeNode::new(list(), 4)),
            TypeNode::HiddenSuffix(HiddenSuffixTypeNode::new(list(), vec![])),
            TypeNode::SizePrefix(SizePrefixTypeNode::new(list(), NumberTypeNode::le(U32))),
            TypeNode::HiddenPrefix(HiddenPrefixTypeNode::new(
                TypeNode::FixedSize(FixedSizeTypeNode::new(list(), 4)),
                vec![],
            )),
        ] {
            assert_eq!(fails(data), (true, true));
        }

        for data in [
            TypeNode::Struct(list()),
            TypeNode::HiddenPrefix(HiddenPrefixTypeNode::new(list(), vec![])),
        ] {
            assert_eq!(fails(data), (false, false));
        }
    }
}
