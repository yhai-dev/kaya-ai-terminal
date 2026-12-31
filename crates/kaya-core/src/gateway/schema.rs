//! 请求与响应共用的 JSON Schema 结构分类。

use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;

/// 只在声明过的格式/工具 Schema 位置启用。结构名与引用必须和未改写的
/// 对象键一致;注解及 enum/const/default/examples 内仍是普通业务数据。
#[derive(Clone, Copy)]
pub(super) enum SchemaContext {
    Unknown,
    Business,
    Node,
    Map,
    Properties,
    List,
    Items,
    Dependency,
    DependencyMap,
    Names,
    NamesMap,
    Name,
    Reference,
    Type,
    Text,
}

#[derive(Default)]
pub(super) struct SchemaLinks {
    property_names: HashSet<String>,
    local_references: HashSet<String>,
}

impl SchemaLinks {
    /// 预先收集可核对的结构链接。外部 URI、无匹配定义的引用和未声明名称
    /// 不享受元数据处理。
    pub(super) fn collect(root: &Value) -> Self {
        let mut links = Self::default();
        links.visit(root, root, SchemaContext::Node);
        links
    }

    pub(super) fn contains(&self, context: SchemaContext, text: &str) -> bool {
        match context {
            SchemaContext::Name => self.property_names.contains(text),
            SchemaContext::Reference => self.local_references.contains(text),
            _ => false,
        }
    }

    fn visit(&mut self, root: &Value, value: &Value, context: SchemaContext) {
        match (context, value) {
            (SchemaContext::Unknown | SchemaContext::Business, _) => {}
            (SchemaContext::Reference, Value::String(text)) => {
                if let Some(pointer) = text.strip_prefix('#').and_then(decode_fragment_pointer) {
                    if root
                        .pointer(&pointer)
                        .is_some_and(|target| target.is_object() || target.is_boolean())
                    {
                        self.local_references.insert(text.clone());
                    }
                }
            }
            (_, Value::Object(map)) => {
                if matches!(context, SchemaContext::Properties) {
                    self.property_names.extend(map.keys().cloned());
                }
                for (key, child) in map {
                    self.visit(root, child, context.child(key));
                }
            }
            (_, Value::Array(items)) => {
                for item in items {
                    self.visit(root, item, context.element());
                }
            }
            _ => {}
        }
    }
}

/// URI fragment 中的 JSON Pointer 必须先百分号解码；非法转义或非 UTF-8
/// 不作为可核对的结构引用。普通未编码引用无需分配；serde_json 的
/// pointer 不校验非法的 `~` 转义，因此在调用前自行校验。
fn decode_fragment_pointer(fragment: &str) -> Option<Cow<'_, str>> {
    let pointer = if fragment.contains('%') {
        let bytes = fragment.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let high = char::from(*bytes.get(index + 1)?).to_digit(16)?;
                let low = char::from(*bytes.get(index + 2)?).to_digit(16)?;
                decoded.push((high * 16 + low) as u8);
                index += 3;
            } else {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
        Cow::Owned(String::from_utf8(decoded).ok()?)
    } else {
        Cow::Borrowed(fragment)
    };
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return None;
    }
    let mut bytes = pointer.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return None;
        }
    }
    Some(pointer)
}

impl SchemaContext {
    pub(super) fn element(self) -> Self {
        match self {
            Self::List | Self::Items => Self::Node,
            Self::Names | Self::Dependency => Self::Name,
            Self::Type => Self::Text,
            _ => Self::Unknown,
        }
    }

    pub(super) fn child(self, key: &str) -> Self {
        match self {
            Self::Map | Self::Properties => Self::Node,
            Self::NamesMap => Self::Names,
            Self::DependencyMap => Self::Dependency,
            Self::Node | Self::Items | Self::Dependency => match key {
                "properties" => Self::Properties,
                "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => Self::Map,
                "allOf" | "anyOf" | "oneOf" | "prefixItems" => Self::List,
                "items" => Self::Items,
                "additionalItems"
                | "contains"
                | "additionalProperties"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema" => Self::Node,
                "type" => Self::Type,
                "required" => Self::Names,
                "dependentRequired" => Self::NamesMap,
                "dependencies" => Self::DependencyMap,
                "$ref" | "$dynamicRef" | "$recursiveRef" => Self::Reference,
                "$id" | "id" | "$schema" | "$anchor" | "$dynamicAnchor" | "format" | "pattern"
                | "contentEncoding" | "contentMediaType" => Self::Text,
                "enum" | "const" | "default" | "examples" | "description" | "title"
                | "$comment" => Self::Business,
                _ => Self::Unknown,
            },
            _ => Self::Unknown,
        }
    }

    pub(super) fn is_structural_string(self) -> bool {
        matches!(self, Self::Name | Self::Reference | Self::Type | Self::Text)
    }
}
