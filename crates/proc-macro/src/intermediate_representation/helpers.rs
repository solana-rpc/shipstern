use crate::intermediate_representation::{
    FieldIr, FieldTypeIr, LabelIr, OptionEncodingIr, OptionPrefixIr, ScalarIr, SchemaIr, TypeIr,
    TypeKindIr,
};

/// Common interface for field-like nodes from Codama (both struct fields and instruction arguments).
/// Used to deduplicate logic
pub trait FieldLikeNode {
    fn name(&self) -> &codama_nodes::CamelCaseString;
    fn r#type(&self) -> &codama_nodes::TypeNode;
    fn default_value_strategy(&self) -> Option<codama_nodes::DefaultValueStrategy>;
}

impl FieldLikeNode for codama_nodes::StructFieldTypeNode {
    fn name(&self) -> &codama_nodes::CamelCaseString { &self.name }

    fn r#type(&self) -> &codama_nodes::TypeNode { &self.r#type }

    fn default_value_strategy(&self) -> Option<codama_nodes::DefaultValueStrategy> {
        self.default_value_strategy
    }
}

impl FieldLikeNode for codama_nodes::InstructionArgumentNode {
    fn name(&self) -> &codama_nodes::CamelCaseString { &self.name }

    fn r#type(&self) -> &codama_nodes::TypeNode { &self.r#type }

    fn default_value_strategy(&self) -> Option<codama_nodes::DefaultValueStrategy> {
        self.default_value_strategy
    }
}

///
/// Build IR fields from any field-like nodes, handling inline tuple and struct
/// definitions by materializing new messages for them.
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
    ir: &mut SchemaIr,
    tuple_msg_kind: TypeKindIr,
) -> Vec<FieldIr> {
    let mut out = Vec::new();
    let mut tag: u32 = 0;
    let mut seen_names: std::collections::HashMap<String, u32> = std::collections::HashMap::new();

    for field in fields {
        if field.default_value_strategy() == Some(codama_nodes::DefaultValueStrategy::Omitted) {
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
        let (label, field_type) = materialize_type(&base_name, field.r#type(), ir, &tuple_msg_kind);

        out.push(FieldIr {
            name: field_name,
            tag,
            label,
            field_type,
        });
    }

    out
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
    use codama_nodes::TypeNode as T;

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

            // After the item, so an unsupported item fails with its own message.
            let outer_label = match &*array.count {
                codama_nodes::CountNode::Fixed(fixed) => {
                    LabelIr::FixedArray(crate::utils::as_index(fixed.value))
                },
                codama_nodes::CountNode::Prefixed(prefixed) => {
                    counted_list_label(base_name, prefixed, &array.item, ir)
                },
                codama_nodes::CountNode::Remainder(_) => panic!(
                    "list `{base_name}`: remainderCountNode is not supported; generated parsers \
                     read a u32 LE count"
                ),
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

        other => ir.resolve_field(LabelIr::Singular, map_type(other)),
    }
}

/// The label of a list with a count prefix. Generated parsers read the count as a u32 LE, and
/// an item that can read no input must be zero-sized in Rust, so that borsh rejects the list.
fn counted_list_label(
    base_name: &str,
    prefixed: &codama_nodes::PrefixedCountNode,
    item: &codama_nodes::TypeNode,
    ir: &SchemaIr,
) -> LabelIr {
    use codama_nodes::{Endianness, NestedTypeNodeTrait, NumberFormat};

    let prefix = prefixed.prefix.get_nested_type_node();

    assert!(
        prefix.format == NumberFormat::U32 && prefix.endian == Endianness::Le,
        "list `{base_name}`: unsupported count prefix {:?} {:?}; generated parsers read a u32 LE \
         count",
        prefix.format,
        prefix.endian
    );

    assert!(
        ir.min_wire_size(item) > 0 || ir.is_zero_sized_rust_type(item),
        "list `{base_name}`: items that can read 0 bytes are not supported; the count would not \
         be bounded by the input"
    );

    LabelIr::Repeated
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
    let fields = build_fields_ir(struct_msg_name, &struct_type.fields, ir, type_kind.clone());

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
        AmountTypeNode, ArrayTypeNode, BytesTypeNode, DefinedTypeLinkNode, FixedSizeTypeNode,
        NumberTypeNode, OptionTypeNode, StringTypeNode, StructFieldTypeNode, StructTypeNode,
        TypeNode, U32, U64, U8,
    };

    use super::*;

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
    #[should_panic(expected = "list `Items`: unsupported count prefix U64 Le")]
    fn a_u64_count_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(bytes(32), NumberTypeNode::le(U64)));
    }

    #[test]
    #[should_panic(expected = "list `Items`: unsupported count prefix U32 Be")]
    fn a_big_endian_count_fails_the_build() {
        list_label(ArrayTypeNode::prefixed(bytes(32), NumberTypeNode::be(U32)));
    }

    #[test]
    #[should_panic(expected = "list `Items`: remainderCountNode is not supported")]
    fn a_remainder_count_fails_the_build() { list_label(ArrayTypeNode::remainder(bytes(32))); }

    #[test]
    #[should_panic(expected = "list `Items`: items that can read 0 bytes are not supported")]
    fn zero_size_bytes_fail_the_build() {
        list_label(ArrayTypeNode::prefixed(bytes(0), NumberTypeNode::le(U32)));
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

        assert!(matches!(label, LabelIr::Repeated));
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

            assert!(matches!(label, LabelIr::Repeated));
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
}
