//! 字符串模板引用解析（发布时物化）：`{field}` / `{group/field}`。
//!
//! 设计要点（见 dev_docs/field-interpolation/final-plan.md）：
//! - 激活式词法：字符串内没有合法候选引用 token → 整串按字面量，不处理转义、不报错；
//!   至少有一个候选 token → 整串严格解析（`{{` / `}}` 转义，非法花括号报语法错误）。
//! - 名字解析顺序：`{group/key}` 精确项目槽位；`{key}` 当前组优先 → 跨组唯一 →
//!   多候选歧义（不回落共享）→ 已发布共享库同名 key（直接共享引用）→ 未定义。
//! - secret 永远不可被引用；解析器只做字符串求值，不接触加密/解密。
//! - 纯函数、BTree 确定性排序；不读墙钟/请求/IO。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::limits::MAX_VALUE_BYTES;
use crate::model::{SharedItem, SnapshotMap, Structure, TemplateLayer, Value, ValueType};
use crate::validator::valid_key_name;

/// 最大引用链深度。
pub const MAX_REF_DEPTH: usize = 16;
/// 单条字符串模板中的最大引用 token 数。
pub const MAX_REFS_PER_VALUE: usize = 256;
/// 单分支展开结果总字节预算（防指数膨胀）。
pub const MAX_EXPANSION_TOTAL_BYTES: usize = 4 * 1024 * 1024;

/// 结构化诊断（publish_blocked detail.diagnostics / preview 输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpDiagnostic {
    pub code: String,
    pub group: String,
    pub key: String,
    pub offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub message: String,
}

impl InterpDiagnostic {
    /// 不可被 Warn 降级的硬错误：语法错误、secret 引用、环/自引用。
    pub fn is_hard(&self) -> bool {
        matches!(self.code.as_str(), "syntax-error" | "secret-ref" | "cycle")
    }

    pub fn to_error_string(&self) -> String {
        match &self.reference {
            Some(r) => format!(
                "{}/{}: {} (offset {}): {} [ref={}]",
                self.group, self.key, self.code, self.offset, self.message, r
            ),
            None => format!(
                "{}/{}: {} (offset {}): {}",
                self.group, self.key, self.code, self.offset, self.message
            ),
        }
    }
}

/// 解析结果 + 诊断（调用方按 PublishPolicy 决定拒绝/告警）。
#[derive(Debug, Clone)]
pub struct ResolveOutcome {
    pub values: SnapshotMap,
    pub layer: TemplateLayer,
    pub diagnostics: Vec<InterpDiagnostic>,
}

impl ResolveOutcome {
    pub fn hard_failed(&self) -> bool {
        self.diagnostics.iter().any(InterpDiagnostic::is_hard)
    }

    pub fn error_strings(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .map(InterpDiagnostic::to_error_string)
            .collect()
    }

    pub fn warning_strings(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|d| !d.is_hard())
            .map(InterpDiagnostic::to_error_string)
            .collect()
    }
}

/// 判断字符串是否含合法候选引用 token（激活式词法）。
pub fn contains_reference(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            // 兼容 ${var} 这类外部模板/脚本字面量：不作为引用 token
            if let Some(rel) = s[i + 2..].find('}') {
                i = i + 2 + rel + 1;
                continue;
            }
        }
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            if let Some(rel) = s[i + 1..].find('}') {
                let end = i + 1 + rel;
                if valid_ref_token(&s[i + 1..end]) {
                    return true;
                }
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

fn valid_ref_token(content: &str) -> bool {
    if content.is_empty() {
        return false;
    }
    if let Some((g, k)) = content.split_once('/') {
        !g.is_empty() && !k.is_empty() && !k.contains('/') && valid_key_name(g) && valid_key_name(k)
    } else {
        valid_key_name(content)
    }
}

enum Segment {
    Literal(String),
    Ref { token: String, offset: usize },
}

struct SyntaxErr {
    offset: usize,
    message: String,
}

fn parse_template(raw: &str) -> Result<Vec<Segment>, SyntaxErr> {
    let bytes = raw.as_bytes();
    let mut segments = Vec::new();
    let mut lit = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            // 兼容 ${var}：作为字面量原样保留（不解析内部）
            if let Some(rel) = raw[i + 2..].find('}') {
                let end = i + 2 + rel;
                lit.push_str(&raw[i..=end]);
                i = end + 1;
                continue;
            }
        }
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                lit.push('{');
                i += 2;
                continue;
            }
            let Some(rel) = raw[i + 1..].find('}') else {
                return Err(SyntaxErr {
                    offset: i,
                    message: "未闭合的引用（缺少 }）".into(),
                });
            };
            let end = i + 1 + rel;
            let content = &raw[i + 1..end];
            if !valid_ref_token(content) {
                return Err(SyntaxErr {
                    offset: i,
                    message: format!("非法引用语法 {{{content}}}"),
                });
            }
            if !lit.is_empty() {
                segments.push(Segment::Literal(std::mem::take(&mut lit)));
            }
            segments.push(Segment::Ref {
                token: content.to_string(),
                offset: i,
            });
            i = end + 1;
        } else if bytes[i] == b'}' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                lit.push('}');
                i += 2;
            } else {
                lit.push('}');
                i += 1;
            }
        } else {
            let ch = raw[i..].chars().next().expect("char boundary");
            lit.push(ch);
            i += ch.len_utf8();
        }
    }
    if !lit.is_empty() {
        segments.push(Segment::Literal(lit));
    }
    Ok(segments)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NodeKey {
    Proj(String, String),
    Shared(String),
}

impl NodeKey {
    fn label(&self) -> (String, String) {
        match self {
            NodeKey::Proj(g, k) => (g.clone(), k.clone()),
            NodeKey::Shared(k) => ("shared".to_string(), k.clone()),
        }
    }
}

struct SlotInfo {
    ty: ValueType,
    secret: bool,
    value: Option<Value>,
    raw: Option<String>,
}

#[derive(Clone)]
struct NodeEval {
    value: String,
    failed: bool,
}

enum LookupErr {
    Undefined,
    Ambiguous(Vec<String>),
}

struct Resolver<'a> {
    slots: BTreeMap<(String, String), SlotInfo>,
    by_key: BTreeMap<String, Vec<String>>,
    shared: &'a BTreeMap<String, SharedItem>,
    visiting: BTreeSet<NodeKey>,
    cache: BTreeMap<NodeKey, NodeEval>,
    diags: Vec<InterpDiagnostic>,
    shared_refs: BTreeSet<String>,
    total_bytes: usize,
    budget_reported: bool,
}

impl<'a> Resolver<'a> {
    fn diag(
        &mut self,
        code: &str,
        group: &str,
        key: &str,
        offset: usize,
        reference: Option<&str>,
        message: impl Into<String>,
    ) {
        self.diags.push(InterpDiagnostic {
            code: code.to_string(),
            group: group.to_string(),
            key: key.to_string(),
            offset,
            reference: reference.map(str::to_string),
            message: message.into(),
        });
    }

    fn node_is_secret(&self, node: &NodeKey) -> bool {
        match node {
            NodeKey::Proj(g, k) => self
                .slots
                .get(&(g.clone(), k.clone()))
                .map(|s| s.secret || s.ty == ValueType::Secret)
                .unwrap_or(false),
            NodeKey::Shared(k) => self
                .shared
                .get(k)
                .map(|s| s.secret || s.ty == ValueType::Secret)
                .unwrap_or(false),
        }
    }

    fn lookup(&self, current_group: &str, token: &str) -> Result<NodeKey, LookupErr> {
        if let Some((g, k)) = token.split_once('/') {
            if !valid_key_name(g) || !valid_key_name(k) {
                return Err(LookupErr::Undefined);
            }
            let key = (g.to_string(), k.to_string());
            if self.slots.contains_key(&key) {
                Ok(NodeKey::Proj(g.to_string(), k.to_string()))
            } else {
                Err(LookupErr::Undefined)
            }
        } else {
            if !valid_key_name(token) {
                return Err(LookupErr::Undefined);
            }
            if !current_group.is_empty()
                && self
                    .slots
                    .contains_key(&(current_group.to_string(), token.to_string()))
            {
                return Ok(NodeKey::Proj(current_group.to_string(), token.to_string()));
            }
            if let Some(groups) = self.by_key.get(token) {
                if groups.len() == 1 {
                    return Ok(NodeKey::Proj(groups[0].clone(), token.to_string()));
                }
                if groups.len() > 1 {
                    return Err(LookupErr::Ambiguous(groups.clone()));
                }
            }
            if self.shared.contains_key(token) {
                return Ok(NodeKey::Shared(token.to_string()));
            }
            Err(LookupErr::Undefined)
        }
    }

    fn convert_value(&mut self, group: &str, key: &str, value: &Value) -> Result<String, ()> {
        match value {
            Value::String(s) => Ok(s.clone()),
            Value::Int(i) => Ok(i.to_string()),
            Value::Float(f) => match serde_json::Number::from_f64(*f) {
                Some(n) => Ok(n.to_string()),
                None => {
                    self.diag("invalid-float", group, key, 0, None, "非有限浮点不可引用");
                    Err(())
                }
            },
            Value::Bool(b) => Ok(b.to_string()),
            Value::Json(s) => Ok(serde_json::from_str::<serde_json::Value>(s)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| s.clone())),
            Value::Array(items) => Ok(items.join(",")),
            Value::Secret(_) => {
                self.diag("secret-ref", group, key, 0, None, "禁止引用 secret 字段");
                Err(())
            }
        }
    }

    fn eval_segments(
        &mut self,
        group: &str,
        key: &str,
        raw: &str,
        segments: &[Segment],
        depth: usize,
    ) -> NodeEval {
        let mut out = String::new();
        let mut failed = false;
        let mut refs = 0usize;
        for seg in segments {
            match seg {
                Segment::Literal(s) => out.push_str(s),
                Segment::Ref { token, offset } => {
                    refs += 1;
                    if refs > MAX_REFS_PER_VALUE {
                        self.diag(
                            "too-many-refs",
                            group,
                            key,
                            *offset,
                            Some(token),
                            format!("单条字符串引用数超过上限 {MAX_REFS_PER_VALUE}"),
                        );
                        failed = true;
                        break;
                    }
                    match self.lookup(group, token) {
                        Ok(target) => {
                            if let NodeKey::Shared(sk) = &target {
                                if !self.node_is_secret(&target) {
                                    self.shared_refs.insert(sk.clone());
                                }
                            }
                            if self.node_is_secret(&target) {
                                self.diag(
                                    "secret-ref",
                                    group,
                                    key,
                                    *offset,
                                    Some(token),
                                    "禁止引用 secret 字段/共享项",
                                );
                                failed = true;
                                continue;
                            }
                            let ev = self.resolve_node(&target, depth + 1);
                            if ev.failed {
                                failed = true;
                            } else {
                                out.push_str(&ev.value);
                            }
                        }
                        Err(LookupErr::Undefined) => {
                            self.diag(
                                "undefined-ref",
                                group,
                                key,
                                *offset,
                                Some(token),
                                "引用目标不存在或未设值",
                            );
                            failed = true;
                        }
                        Err(LookupErr::Ambiguous(groups)) => {
                            let hint = groups
                                .iter()
                                .map(|g| format!("{{{g}/{token}}}"))
                                .collect::<Vec<_>>()
                                .join(" / ");
                            self.diag(
                                "ambiguous-ref",
                                group,
                                key,
                                *offset,
                                Some(token),
                                format!("跨组同名引用有歧义，请写限定名：{hint}"),
                            );
                            failed = true;
                        }
                    }
                }
            }
        }
        if out.len() > MAX_VALUE_BYTES {
            self.diag(
                "expanded-too-large",
                group,
                key,
                0,
                None,
                format!("解析结果超过单值上限 {MAX_VALUE_BYTES} 字节"),
            );
            failed = true;
        }
        self.total_bytes = self.total_bytes.saturating_add(out.len());
        if self.total_bytes > MAX_EXPANSION_TOTAL_BYTES {
            if !self.budget_reported {
                self.budget_reported = true;
                self.diag(
                    "expansion-budget-exceeded",
                    group,
                    key,
                    0,
                    None,
                    format!("分支展开总字节超过预算 {MAX_EXPANSION_TOTAL_BYTES}"),
                );
            }
            failed = true;
        }
        let _ = raw;
        NodeEval { value: out, failed }
    }

    fn resolve_node(&mut self, node: &NodeKey, depth: usize) -> NodeEval {
        if let Some(v) = self.cache.get(node) {
            return NodeEval {
                value: v.value.clone(),
                failed: v.failed,
            };
        }
        let (group, key) = node.label();
        if depth > MAX_REF_DEPTH {
            self.diag(
                "too-deep",
                &group,
                &key,
                0,
                None,
                format!("引用链深度超过上限 {MAX_REF_DEPTH}"),
            );
            let ev = NodeEval {
                value: String::new(),
                failed: true,
            };
            self.cache.insert(node.clone(), ev.clone());
            return ev;
        }
        if self.visiting.contains(node) {
            self.diag("cycle", &group, &key, 0, None, "检测到循环引用/自引用");
            let ev = NodeEval {
                value: String::new(),
                failed: true,
            };
            self.cache.insert(node.clone(), ev.clone());
            return ev;
        }
        self.visiting.insert(node.clone());
        let result = match node {
            NodeKey::Proj(g, k) => {
                let Some(slot) = self.slots.get(&(g.clone(), k.clone())) else {
                    self.diag("undefined-ref", g, k, 0, None, "引用目标不存在");
                    let ev = NodeEval {
                        value: String::new(),
                        failed: true,
                    };
                    self.visiting.remove(node);
                    self.cache.insert(node.clone(), ev.clone());
                    return ev;
                };
                let secret = slot.secret || slot.ty == ValueType::Secret;
                let raw = slot.raw.clone();
                let value = slot.value.clone();
                if secret {
                    self.diag("secret-ref", g, k, 0, None, "禁止解析 secret 字段");
                    NodeEval {
                        value: String::new(),
                        failed: true,
                    }
                } else if let Some(raw) = raw {
                    match parse_template(&raw) {
                        Ok(segments) => {
                            let ev = self.eval_segments(g, k, &raw, &segments, depth);
                            if ev.failed {
                                NodeEval {
                                    value: raw,
                                    failed: true,
                                }
                            } else {
                                ev
                            }
                        }
                        Err(e) => {
                            self.diag("syntax-error", g, k, e.offset, None, e.message);
                            NodeEval {
                                value: raw,
                                failed: true,
                            }
                        }
                    }
                } else if let Some(v) = value {
                    match self.convert_value(g, k, &v) {
                        Ok(value) => NodeEval {
                            value,
                            failed: false,
                        },
                        Err(()) => NodeEval {
                            value: String::new(),
                            failed: true,
                        },
                    }
                } else {
                    self.diag("undefined-ref", g, k, 0, None, "引用目标未设值");
                    NodeEval {
                        value: String::new(),
                        failed: true,
                    }
                }
            }
            NodeKey::Shared(sk) => {
                let Some(item) = self.shared.get(sk) else {
                    self.diag("undefined-ref", "shared", sk, 0, None, "共享项不存在");
                    let ev = NodeEval {
                        value: String::new(),
                        failed: true,
                    };
                    self.visiting.remove(node);
                    self.cache.insert(node.clone(), ev.clone());
                    return ev;
                };
                if item.secret || item.ty == ValueType::Secret {
                    self.diag(
                        "secret-ref",
                        "shared",
                        sk,
                        0,
                        None,
                        "禁止引用 secret 共享项",
                    );
                    NodeEval {
                        value: String::new(),
                        failed: true,
                    }
                } else if item.ty == ValueType::String {
                    if let Value::String(s) = &item.value {
                        if contains_reference(s) {
                            let raw = s.clone();
                            match parse_template(&raw) {
                                Ok(segments) => {
                                    let ev = self.eval_segments("", sk, &raw, &segments, depth);
                                    if ev.failed {
                                        NodeEval {
                                            value: raw,
                                            failed: true,
                                        }
                                    } else {
                                        ev
                                    }
                                }
                                Err(e) => {
                                    self.diag(
                                        "syntax-error",
                                        "shared",
                                        sk,
                                        e.offset,
                                        None,
                                        e.message,
                                    );
                                    NodeEval {
                                        value: raw,
                                        failed: true,
                                    }
                                }
                            }
                        } else {
                            NodeEval {
                                value: s.clone(),
                                failed: false,
                            }
                        }
                    } else {
                        match self.convert_value("shared", sk, &item.value) {
                            Ok(value) => NodeEval {
                                value,
                                failed: false,
                            },
                            Err(()) => NodeEval {
                                value: String::new(),
                                failed: true,
                            },
                        }
                    }
                } else {
                    match self.convert_value("shared", sk, &item.value) {
                        Ok(value) => NodeEval {
                            value,
                            failed: false,
                        },
                        Err(()) => NodeEval {
                            value: String::new(),
                            failed: true,
                        },
                    }
                }
            }
        };
        self.visiting.remove(node);
        self.cache.insert(node.clone(), result.clone());
        result
    }
}

/// 对分支生效值做模板解析，返回解析后值 + 更新后的稀疏模板层 + 诊断。
/// 模板层只保留当前结构中存在且为 string 非 secret、且激活为模板的条目的 raw 原文。
pub fn resolve_snapshot(
    structure: &Structure,
    values: &SnapshotMap,
    layer: &TemplateLayer,
    shared: &BTreeMap<String, SharedItem>,
) -> ResolveOutcome {
    // 过滤模板层：只保留当前结构中合法 string 槽位且含候选引用的 raw。
    let mut filtered = TemplateLayer::default();
    for (g, items) in &layer.templates {
        for (k, raw) in items {
            let matching = structure
                .groups
                .iter()
                .find(|gd| &gd.name == g)
                .and_then(|gd| gd.items.iter().find(|it| &it.key == k));
            let Some(item) = matching else { continue };
            if item.ty == ValueType::String && !item.secret && contains_reference(raw) {
                filtered
                    .templates
                    .entry(g.clone())
                    .or_default()
                    .insert(k.clone(), raw.clone());
            }
        }
    }

    let mut slots = BTreeMap::new();
    let mut by_key: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for g in &structure.groups {
        for item in &g.items {
            let value = values.get(&g.name).and_then(|m| m.get(&item.key)).cloned();
            let raw = filtered
                .templates
                .get(&g.name)
                .and_then(|m| m.get(&item.key))
                .cloned();
            slots.insert(
                (g.name.clone(), item.key.clone()),
                SlotInfo {
                    ty: item.ty,
                    secret: item.secret || item.ty == ValueType::Secret,
                    value,
                    raw,
                },
            );
            by_key
                .entry(item.key.clone())
                .or_default()
                .push(g.name.clone());
        }
    }
    for groups in by_key.values_mut() {
        groups.sort();
        groups.dedup();
    }

    let mut resolver = Resolver {
        slots,
        by_key,
        shared,
        visiting: BTreeSet::new(),
        cache: BTreeMap::new(),
        diags: Vec::new(),
        shared_refs: BTreeSet::new(),
        total_bytes: 0,
        budget_reported: false,
    };

    let mut out_values = values.clone();
    let roots: Vec<(String, String)> = filtered
        .templates
        .iter()
        .flat_map(|(g, m)| m.keys().map(move |k| (g.clone(), k.clone())))
        .collect();
    for (g, k) in roots {
        let raw = filtered
            .templates
            .get(&g)
            .and_then(|m| m.get(&k))
            .cloned()
            .unwrap_or_default();
        let ev = resolver.resolve_node(&NodeKey::Proj(g.clone(), k.clone()), 0);
        if ev.failed {
            // Warn 兜底：错误项保留 raw 原文（硬错误调用方仍会拒绝发布）。
            out_values
                .entry(g)
                .or_default()
                .insert(k, Value::String(raw));
        } else {
            out_values
                .entry(g)
                .or_default()
                .insert(k, Value::String(ev.value));
        }
    }

    filtered.refs_shared = resolver.shared_refs.clone();
    let mut diagnostics = resolver.diags;
    diagnostics.sort_by(|a, b| {
        (&a.group, &a.key, a.offset, &a.code, &a.reference).cmp(&(
            &b.group,
            &b.key,
            b.offset,
            &b.code,
            &b.reference,
        ))
    });
    diagnostics.dedup();

    let _ = layer;
    ResolveOutcome {
        values: out_values,
        layer: filtered,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{GroupDef, ItemDef, SharedItem};

    fn item(key: &str, ty: ValueType) -> ItemDef {
        ItemDef {
            key: key.into(),
            ty,
            required: false,
            secret: false,
            validate: None,
            description: None,
            shared: false,
        }
    }

    fn structure(groups: &[(&str, Vec<ItemDef>)]) -> Structure {
        Structure {
            version: 1,
            groups: groups
                .iter()
                .map(|(name, items)| GroupDef {
                    name: (*name).into(),
                    items: items.clone(),
                })
                .collect(),
        }
    }

    fn s(v: &str) -> Value {
        Value::String(v.into())
    }

    fn layer(g: &str, k: &str, raw: &str) -> TemplateLayer {
        let mut layer = TemplateLayer::default();
        layer
            .templates
            .entry(g.into())
            .or_default()
            .insert(k.into(), raw.into());
        layer
    }

    fn snap(groups: &[(&str, &[(&str, Value)])]) -> SnapshotMap {
        groups
            .iter()
            .map(|(g, items)| {
                (
                    (*g).to_string(),
                    items
                        .iter()
                        .map(|(k, v)| ((*k).to_string(), v.clone()))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn activation_keeps_legacy_literals() {
        for literal in [
            "{\"a\":1}",
            "${var}",
            "{{literal}}",
            "{{}}",
            "{}",
            "{unclosed",
            "plain",
        ] {
            assert!(!contains_reference(literal), "{literal:?}");
        }
        assert!(contains_reference("http://{host}:{port}/{path}"));
        assert!(contains_reference("{{literal}} {port}"));
        assert!(contains_reference("{group/key}"));
    }

    #[test]
    fn resolve_basic_with_types() {
        let st = structure(&[(
            "app",
            vec![
                item("url", ValueType::String),
                item("host", ValueType::String),
                item("port", ValueType::Int),
                item("tls", ValueType::Bool),
                item("tags", ValueType::Array),
            ],
        )]);
        let base = snap(&[(
            "app",
            &[
                ("url", s("http://{host}:{port}/{PATH}")),
                ("host", s("example.com")),
                ("port", Value::Int(8080)),
                ("tls", Value::Bool(true)),
                ("tags", Value::Array(vec!["a".into(), "b".into()])),
                ("PATH", s("api/v1")),
            ],
        )]);
        let l = layer("app", "url", "http://{host}:{port}/{PATH}");
        let shared = BTreeMap::new();
        // PATH 不在结构中：应 undefined（确保目标必须存在）
        let out = resolve_snapshot(&st, &base, &l, &shared);
        assert!(out.diagnostics.iter().any(|d| d.code == "undefined-ref"));
    }

    #[test]
    fn resolve_escapes_and_nested() {
        let st = structure(&[(
            "g",
            vec![
                item("a", ValueType::String),
                item("b", ValueType::String),
                item("out", ValueType::String),
            ],
        )]);
        let base = snap(&[(
            "g",
            &[
                ("a", s("hello")),
                ("b", s("[{a}]")),
                ("out", s("{{lit}}-{b}-}}")),
            ],
        )]);
        let l = layer("g", "b", "[{a}]");
        let mut l2 = l;
        l2.templates
            .get_mut("g")
            .unwrap()
            .insert("out".into(), "{{lit}}-{b}-}}".into());
        let out = resolve_snapshot(&st, &base, &l2, &BTreeMap::new());
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
        assert_eq!(out.values["g"]["b"], s("[hello]"));
        assert_eq!(out.values["g"]["out"], s("{lit}-[hello]-}"));
    }

    #[test]
    fn same_group_priority_and_qualified_and_ambiguous() {
        let st = structure(&[
            (
                "a",
                vec![
                    item("host", ValueType::String),
                    item("out", ValueType::String),
                ],
            ),
            ("b", vec![item("host", ValueType::String)]),
            ("c", vec![item("out", ValueType::String)]),
        ]);
        let base = snap(&[
            ("a", &[("host", s("a-host")), ("out", s("{host}|{b/host}"))]),
            ("b", &[("host", s("b-host"))]),
            ("c", &[("out", s("{host}"))]),
        ]);
        let l = TemplateLayer {
            templates: BTreeMap::from([
                (
                    "a".to_string(),
                    BTreeMap::from([("out".to_string(), "{host}|{b/host}".to_string())]),
                ),
                (
                    "c".to_string(),
                    BTreeMap::from([("out".to_string(), "{host}".to_string())]),
                ),
            ]),
            refs_shared: BTreeSet::new(),
        };
        let out = resolve_snapshot(&st, &base, &l, &BTreeMap::new());
        assert_eq!(out.values["a"]["out"], s("a-host|b-host"));
        assert!(out
            .diagnostics
            .iter()
            .any(|d| d.code == "ambiguous-ref" && d.group == "c"));
    }

    #[test]
    fn shared_direct_and_bound_and_shared_template() {
        let mut sh = BTreeMap::new();
        sh.insert(
            "BASE_URL".to_string(),
            SharedItem {
                key: "BASE_URL".into(),
                ty: ValueType::String,
                secret: false,
                required: false,
                value: s("https://{host}"),
                version: 1,
                description: None,
            },
        );
        sh.insert(
            "PORT".to_string(),
            SharedItem {
                key: "PORT".into(),
                ty: ValueType::Int,
                secret: false,
                required: false,
                value: Value::Int(9000),
                version: 1,
                description: None,
            },
        );
        let st = structure(&[(
            "app",
            vec![
                item("url", ValueType::String),
                item("host", ValueType::String),
                item("path", ValueType::String),
            ],
        )]);
        let base = snap(&[(
            "app",
            &[
                ("url", s("{BASE_URL}:{PORT}/{path}")),
                ("host", s("example.org")),
                ("path", s("v1")),
            ],
        )]);
        let l = layer("app", "url", "{BASE_URL}:{PORT}/{path}");
        let out = resolve_snapshot(&st, &base, &l, &sh);
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
        assert_eq!(out.values["app"]["url"], s("https://example.org:9000/v1"));
        assert!(out.layer.refs_shared.contains("BASE_URL"));
        assert!(out.layer.refs_shared.contains("PORT"));
    }

    #[test]
    fn secret_ref_is_hard_error() {
        let mut sh = BTreeMap::new();
        sh.insert(
            "PASS".to_string(),
            SharedItem {
                key: "PASS".into(),
                ty: ValueType::Secret,
                secret: true,
                required: false,
                value: Value::String("plain".into()),
                version: 1,
                description: None,
            },
        );
        let st = structure(&[("app", vec![item("out", ValueType::String)])]);
        let base = snap(&[("app", &[("out", s("{PASS}"))])]);
        let l = layer("app", "out", "{PASS}");
        let out = resolve_snapshot(&st, &base, &l, &sh);
        assert!(out.hard_failed());
        assert!(out.diagnostics.iter().any(|d| d.code == "secret-ref"));
    }

    #[test]
    fn cycle_is_hard_error() {
        let st = structure(&[(
            "app",
            vec![item("a", ValueType::String), item("b", ValueType::String)],
        )]);
        let base = snap(&[("app", &[("a", s("{b}")), ("b", s("{a}"))])]);
        let l = TemplateLayer {
            templates: BTreeMap::from([(
                "app".to_string(),
                BTreeMap::from([
                    ("a".to_string(), "{b}".to_string()),
                    ("b".to_string(), "{a}".to_string()),
                ]),
            )]),
            refs_shared: BTreeSet::new(),
        };
        let out = resolve_snapshot(&st, &base, &l, &BTreeMap::new());
        assert!(out.hard_failed());
        assert!(out.diagnostics.iter().any(|d| d.code == "cycle"));
    }

    #[test]
    fn syntax_error_active_string_is_hard() {
        let st = structure(&[("app", vec![item("out", ValueType::String)])]);
        let base = snap(&[("app", &[("out", s("{host"))])]);
        let l = layer("app", "out", "{host");
        // 单独未闭合没有合法候选 token：激活式词法下不激活（字面量）
        let out = resolve_snapshot(&st, &base, &l, &BTreeMap::new());
        assert!(!out.hard_failed());
        // 有合法 token 时整串严格解析，未闭合报语法错
        let base2 = snap(&[("app", &[("out", s("x {out"))])]);
        let l2 = layer("app", "out", "x {out");
        let out = resolve_snapshot(&st, &base2, &l2, &BTreeMap::new());
        assert!(!out.hard_failed(), "未闭合本身不是合法候选，不激活");
        let base3 = snap(&[("app", &[("host", s("h")), ("out", s("{host} {bad"))])]);
        let st3 = structure(&[(
            "app",
            vec![
                item("host", ValueType::String),
                item("out", ValueType::String),
            ],
        )]);
        let l3 = layer("app", "out", "{host} {bad");
        let out = resolve_snapshot(&st3, &base3, &l3, &BTreeMap::new());
        assert!(out.hard_failed());
        assert!(out.diagnostics.iter().any(|d| d.code == "syntax-error"));
    }
}
