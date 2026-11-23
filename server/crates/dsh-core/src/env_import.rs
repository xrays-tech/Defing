//! `.env` 文件解析（新建项目导入专用）：纯函数、无 IO、无墙钟。
//! 设计：dev_docs/design/project-env-import.md §4.1。
//!
//! 规则摘要：
//! - `KEY=VALUE`；整行注释（行首 `#`）、可选 `export` 前缀；
//! - 单/双引号（可跨行）；双引号内 `\\ \" \n \r \t` 转义，其余 `\x` 原样；
//! - 未加引号值两端 trim，`#` 按字面保留（不做内联注释/`$` 插值）；
//! - 重复键后值覆盖 + warning；大小写撞名 warning（导出会合并）；
//! - 行级错误严格；未闭合引号终止扫描；错误/项数上限有界；限额一律 Validation（422）。

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::error::Error;
use crate::limits::{MAX_ITEMS_PER_PROJECT, MAX_VALUE_BYTES};
use crate::model::{GroupDef, ItemDef, Structure, Value, ValueType};
use crate::validator::{valid_key_name, validate_structure, validate_value};

/// 导入结构固定落在单组（`.env` 无分组信息）。
pub const ENV_GROUP: &str = "default";
/// 上传文件大小上限（JSON 转义后仍 < axum 默认 2MB body 限制）。
pub const MAX_ENV_BYTES: usize = 256 * 1024;
/// 单次解析最多收集的行级错误数（达到后停止扫描）。
pub const MAX_ENV_ERRORS: usize = 50;
/// 响应中最多保留的 warning 数（总数另计）。
pub const MAX_WARNINGS: usize = 50;
/// 错误文案回显键名时的截断长度。
const MAX_ECHO_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvIssue {
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedEnv {
    /// 恒为单组 `default`；item 顺序 = 键首次出现顺序。
    pub groups: Vec<GroupDef>,
    /// group → key → Value::String。
    pub values: BTreeMap<String, BTreeMap<String, Value>>,
    pub item_count: usize,
    /// 不影响导入的提示（重复键覆盖、大小写撞名；最多 50 条）。
    pub warnings: Vec<EnvIssue>,
    /// warning 总数（可能 > warnings.len()）。
    pub warning_count: usize,
}

/// 解析 `.env` 文本。失败返回 `ErrorKind::Validation`（HTTP 422），
/// `detail = {"errors":[{line,message}...], "warnings":[...]}`。
pub fn parse_env(content: &str) -> Result<ParsedEnv, Error> {
    if content.len() > MAX_ENV_BYTES {
        return Err(Error::validation(format!(
            "env 文件超过上限 {} KiB",
            MAX_ENV_BYTES / 1024
        )));
    }
    // UTF-8 BOM（仅文件开头）
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();

    let mut i = 0usize;
    let mut line = 1usize;
    let mut errors: Vec<EnvIssue> = Vec::new();
    let mut warnings: Vec<EnvIssue> = Vec::new();
    let mut warning_count = 0usize;
    let mut capped = false;

    let mut order: Vec<String> = Vec::new();
    let mut parsed: BTreeMap<String, String> = BTreeMap::new();
    let mut first_line: BTreeMap<String, usize> = BTreeMap::new();
    let mut upper_first: BTreeMap<String, String> = BTreeMap::new();

    'scan: while i < len {
        // 行首空白（ASCII 空格/Tab；不含换行）
        while i < len && is_hspace(chars[i]) {
            i += 1;
        }
        if i >= len {
            break;
        }
        // 空行
        if is_eol(chars[i]) {
            consume_eol(&chars, &mut i, &mut line);
            continue;
        }
        // 整行注释
        if chars[i] == '#' {
            skip_line(&chars, &mut i, &mut line);
            continue;
        }

        let start_line = line;

        // 可选 export 前缀：export + 至少一个空格/Tab
        if starts_with(chars.as_slice(), i, "export") {
            let mut j = i + "export".len();
            if j < len && is_hspace(chars[j]) {
                while j < len && is_hspace(chars[j]) {
                    j += 1;
                }
                i = j;
            }
        }

        // key 到第一个 '='（引号外；key 不允许引号）
        let key_start = i;
        while i < len && chars[i] != '=' && !is_eol(chars[i]) {
            i += 1;
        }
        if i >= len || chars[i] != '=' {
            if push_error(&mut errors, start_line, "缺少 '='") {
                capped = true;
                break 'scan;
            }
            skip_line(&chars, &mut i, &mut line);
            continue;
        }
        let key_raw: String = chars[key_start..i].iter().collect();
        let key = trim_hspace(&key_raw).to_string();
        i += 1; // 跳过 '='

        let value_line = line;
        let value = match parse_value(
            &chars,
            &mut i,
            &mut line,
            &mut errors,
            &mut capped,
            value_line,
        ) {
            Some(v) => v,
            None => {
                if capped || errors.len() >= MAX_ENV_ERRORS {
                    capped = errors.len() >= MAX_ENV_ERRORS;
                    break 'scan;
                }
                continue;
            }
        };

        // key 校验（错误文案不回显整行/值；键名截断并剔除危险字符）
        if !valid_key_name(&key) {
            let shown = sanitize_echo(&key);
            if push_error(
                &mut errors,
                value_line,
                format!("非法键名 {shown:?}（仅允许字母、数字、. _ -，长度 1-128）"),
            ) {
                capped = true;
                break 'scan;
            }
            continue;
        }
        if value.len() > MAX_VALUE_BYTES {
            if push_error(
                &mut errors,
                value_line,
                format!("值超过 {} KiB 上限", MAX_VALUE_BYTES / 1024),
            ) {
                capped = true;
                break 'scan;
            }
            continue;
        }

        if let Some(prev) = parsed.get(&key) {
            // 重复键：后值覆盖（保持首次出现位置）
            let _ = prev;
            let first = first_line.get(&key).copied().unwrap_or(value_line);
            push_warning(
                &mut warnings,
                &mut warning_count,
                value_line,
                format!("重复键 {key}（首次出现于第 {first} 行），已采用后值"),
            );
            parsed.insert(key, value);
            continue;
        }

        // 项数上限：解析期即拒绝（优先于已收集的行错误）
        if order.len() >= MAX_ITEMS_PER_PROJECT {
            return Err(Error::validation(format!(
                "env 项数超过上限 {MAX_ITEMS_PER_PROJECT}"
            )));
        }

        // 大小写撞名提示（导出时 renderer 统一转大写，会合并为一行）
        let upper = key.to_uppercase();
        if let Some(other) = upper_first.get(&upper) {
            if other != &key {
                push_warning(
                    &mut warnings,
                    &mut warning_count,
                    value_line,
                    format!("键大小写冲突：{other} / {key}，Defing env 导出会合并为一行"),
                );
            }
        } else {
            upper_first.insert(upper, key.clone());
        }

        order.push(key.clone());
        first_line.insert(key.clone(), value_line);
        parsed.insert(key, value);
    }

    if !errors.is_empty() {
        let parts = errors
            .iter()
            .take(3)
            .map(|e| format!("第 {} 行 {}", e.line, e.message))
            .collect::<Vec<_>>()
            .join("；");
        let count = if capped {
            format!("≥{}", errors.len())
        } else {
            errors.len().to_string()
        };
        return Err(
            Error::validation(format!("env 解析失败：{parts}（共 {count} 处）")).with_detail(
                serde_json::json!({
                    "errors": errors,
                    "warnings": warnings,
                }),
            ),
        );
    }

    if order.is_empty() {
        return Err(Error::validation("env 文件中没有可导入的键值对"));
    }

    let items = order
        .iter()
        .map(|k| ItemDef {
            key: k.clone(),
            ty: ValueType::String,
            required: false,
            secret: false,
            validate: None,
            description: None,
            shared: false,
        })
        .collect::<Vec<_>>();
    let mut values: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    let group_values = parsed
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect::<BTreeMap<_, _>>();
    values.insert(ENV_GROUP.to_string(), group_values);

    Ok(ParsedEnv {
        groups: vec![GroupDef {
            name: ENV_GROUP.to_string(),
            items,
        }],
        values,
        item_count: order.len(),
        warnings,
        warning_count,
    })
}

/// apply 侧防御校验：groups 非空、结构合法、仅 string/非 shared、values 恰好覆盖。
pub fn validate_import_payload(
    groups: &[GroupDef],
    values: &BTreeMap<String, BTreeMap<String, Value>>,
) -> Vec<String> {
    let mut errs = Vec::new();
    if groups.is_empty() {
        errs.push("env import requires at least one item".into());
        return errs;
    }
    let structure = Structure {
        version: 1,
        groups: groups.to_vec(),
    };
    errs.extend(validate_structure(&structure));

    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for g in groups {
        for item in &g.items {
            if item.shared {
                errs.push(format!("{}/{}: env 导入不支持共享引用项", g.name, item.key));
            }
            if item.ty != ValueType::String {
                errs.push(format!(
                    "{}/{}: env 导入项类型必须为 string",
                    g.name, item.key
                ));
            }
            let ident = (g.name.clone(), item.key.clone());
            if !seen.insert(ident) {
                continue;
            }
            match values.get(&g.name).and_then(|m| m.get(&item.key)) {
                Some(v) => {
                    if v.value_type() != ValueType::String {
                        errs.push(format!(
                            "{}/{}: env 导入值类型必须为 string",
                            g.name, item.key
                        ));
                    }
                    errs.extend(validate_value(item, v));
                }
                None => errs.push(format!("{}/{}: 缺少导入值", g.name, item.key)),
            }
        }
    }
    for (g, items) in values {
        for k in items.keys() {
            if !seen.contains(&(g.clone(), k.clone())) {
                errs.push(format!("{}/{}: 导入值没有对应结构项", g, k));
            }
        }
    }
    errs
}

// ---------------- 扫描辅助 ----------------

fn is_hspace(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn is_eol(c: char) -> bool {
    c == '\n' || c == '\r'
}

fn trim_hspace(s: &str) -> &str {
    s.trim_matches(is_hspace)
}

fn starts_with(chars: &[char], at: usize, word: &str) -> bool {
    let end = at + word.chars().count();
    end <= chars.len() && chars[at..end].iter().copied().eq(word.chars())
}

/// 消费一个行终止符（`\r\n` 算一次；`\n` / 单独 `\r` 各一次）。
fn consume_eol(chars: &[char], i: &mut usize, line: &mut usize) {
    if *i >= chars.len() {
        return;
    }
    if chars[*i] == '\r' {
        *i += 1;
        if *i < chars.len() && chars[*i] == '\n' {
            *i += 1;
        }
        *line += 1;
    } else if chars[*i] == '\n' {
        *i += 1;
        *line += 1;
    }
}

fn skip_line(chars: &[char], i: &mut usize, line: &mut usize) {
    while *i < chars.len() && !is_eol(chars[*i]) {
        *i += 1;
    }
    consume_eol(chars, i, line);
}

/// 解析右侧值；返回 None 表示已记录行错误（调用方决定是否继续）。
fn parse_value(
    chars: &[char],
    i: &mut usize,
    line: &mut usize,
    errors: &mut Vec<EnvIssue>,
    capped: &mut bool,
    value_line: usize,
) -> Option<String> {
    let len = chars.len();
    if *i >= len {
        return Some(String::new());
    }
    // 引号前允许空白（`KEY = "v"`）
    while *i < len && is_hspace(chars[*i]) {
        *i += 1;
    }
    if *i >= len {
        return Some(String::new());
    }

    let quote = chars[*i];
    if quote == '"' || quote == '\'' {
        *i += 1;
        let mut out = String::new();
        let mut closed = false;
        while *i < len {
            let c = chars[*i];
            if quote == '"' && c == '\\' {
                *i += 1;
                if *i >= len {
                    break;
                }
                let esc = chars[*i];
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    other => {
                        // 反斜杠后是字面换行：值原样保留（\\ + 换行），但行号必须前进，
                        // 否则多行值之后的错误行号会偏移（CRLF 的 LF 由下一轮普通分支计数）。
                        let crlf_lf = other == '\r' && *i + 1 < len && chars[*i + 1] == '\n';
                        if other == '\n' || (other == '\r' && !crlf_lf) {
                            *line += 1;
                        }
                        out.push('\\');
                        out.push(other);
                    }
                }
                *i += 1;
                continue;
            }
            if c == quote {
                *i += 1;
                closed = true;
                break;
            }
            if c == '\n' {
                *line += 1;
                out.push(c);
                *i += 1;
                continue;
            }
            if c == '\r' {
                if *i + 1 < len && chars[*i + 1] == '\n' {
                    *line += 1;
                    out.push('\r');
                    out.push('\n');
                    *i += 2;
                } else {
                    *line += 1;
                    out.push('\r');
                    *i += 1;
                }
                continue;
            }
            out.push(c);
            *i += 1;
        }
        if !closed {
            if push_error(errors, value_line, "引号未闭合") {
                *capped = true;
            }
            // 未闭合无法可靠重同步：终止扫描（调用方据 errors/capped 退出）
            *i = len;
            return None;
        }
        // 闭合后：允许空白；允许「空白 + # 注释」；否则行错误
        let after = *i;
        let mut j = *i;
        while j < len && is_hspace(chars[j]) {
            j += 1;
        }
        let had_ws = j > after;
        if j >= len {
            *i = j;
            return Some(out);
        }
        if had_ws && chars[j] == '#' {
            *i = j;
            skip_line(chars, i, line);
            return Some(out);
        }
        if is_eol(chars[j]) {
            *i = j;
            consume_eol(chars, i, line);
            return Some(out);
        }
        if push_error(errors, value_line, "引号闭合后存在多余字符") {
            *capped = true;
        }
        skip_line(chars, i, line);
        return None;
    }

    // 未加引号：到行尾，两端 trim；`#` 字面保留
    let start = *i;
    while *i < len && !is_eol(chars[*i]) {
        *i += 1;
    }
    let raw: String = chars[start..*i].iter().collect();
    let v = trim_hspace(&raw).to_string();
    consume_eol(chars, i, line);
    Some(v)
}

fn push_error(errors: &mut Vec<EnvIssue>, line: usize, message: impl Into<String>) -> bool {
    if errors.len() >= MAX_ENV_ERRORS {
        return true;
    }
    errors.push(EnvIssue {
        line,
        message: message.into(),
    });
    errors.len() >= MAX_ENV_ERRORS
}

fn push_warning(
    warnings: &mut Vec<EnvIssue>,
    count: &mut usize,
    line: usize,
    message: impl Into<String>,
) {
    *count += 1;
    if warnings.len() < MAX_WARNINGS {
        warnings.push(EnvIssue {
            line,
            message: message.into(),
        });
    }
}

fn sanitize_echo(s: &str) -> String {
    let filtered: String = s
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '&' | '"' | '\''))
        .take(MAX_ECHO_CHARS)
        .collect();
    if filtered.is_empty() {
        "<空>".to_string()
    } else {
        filtered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values_of(p: &ParsedEnv) -> BTreeMap<String, String> {
        p.values[ENV_GROUP]
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => (k.clone(), s.clone()),
                other => panic!("unexpected value {other:?}"),
            })
            .collect()
    }

    fn keys_of(p: &ParsedEnv) -> Vec<String> {
        p.groups[0].items.iter().map(|i| i.key.clone()).collect()
    }

    fn err_detail(e: &Error) -> serde_json::Value {
        e.detail.clone().expect("detail")
    }

    #[test]
    fn basic_comments_export_blank_and_order() {
        let p =
            parse_env("\u{feff}# comment\n\n  export FOO=1\nBAR =  two words  \nBAZ=\n# tail\n")
                .unwrap();
        assert_eq!(keys_of(&p), vec!["FOO", "BAR", "BAZ"]);
        let v = values_of(&p);
        assert_eq!(v["FOO"], "1");
        assert_eq!(v["BAR"], "two words");
        assert_eq!(v["BAZ"], "");
        assert_eq!(p.item_count, 3);
        assert_eq!(p.warnings.len(), 0);
        assert_eq!(p.groups[0].name, ENV_GROUP);
        assert_eq!(p.groups[0].items[0].ty, ValueType::String);
        assert!(!p.groups[0].items[0].required);
        assert!(!p.groups[0].items[0].secret);
    }

    #[test]
    fn quotes_and_literals() {
        let p = parse_env(
            "A='single quoted'\nB=\"double \\\"q\\\" \\\\ \\n \\t end\"\nC=a#b\nD=\"\"\nE=\" spaced \"\n",
        )
        .unwrap();
        let v = values_of(&p);
        assert_eq!(v["A"], "single quoted");
        assert_eq!(v["B"], "double \"q\" \\ \n \t end");
        assert_eq!(v["C"], "a#b");
        assert_eq!(v["D"], "");
        assert_eq!(v["E"], " spaced ");
    }

    #[test]
    fn quoted_trailing_comment_and_junk() {
        let p = parse_env("A=\"x\" # note\nB='y'  # note2\n").unwrap();
        let v = values_of(&p);
        assert_eq!(v["A"], "x");
        assert_eq!(v["B"], "y");

        let e = parse_env("A=\"x\"junk\n").unwrap_err();
        assert!(e.message.contains("第 1 行"));
        assert!(e.message.contains("多余字符"));
        assert_eq!(e.kind, crate::ErrorKind::Validation);
    }

    #[test]
    fn multiline_and_line_numbers() {
        let p = parse_env("PEM=\"line1\nline2\nline3\"\nOK=1\n").unwrap();
        assert_eq!(values_of(&p)["PEM"], "line1\nline2\nline3");
        // 多行值之后的错误行号不偏移（PEM 占 1..3 行，BAD 在第 4 行）
        let e = parse_env("PEM=\"a\nb\nc\"\nBAD\n").unwrap_err();
        assert!(e.message.contains("第 4 行"), "{}", e.message);
    }

    #[test]
    fn escaped_literal_newline_counts_lines() {
        // 反斜杠 + 字面 LF（值内保留两字符），后续 BAD 在第 3 行
        let e = parse_env("A=\"x\\\ny\"\nBAD\n").unwrap_err();
        assert!(e.message.contains("第 3 行"), "{}", e.message);
        // 反斜杠 + 单独 CR（非 CRLF）：同样计数一次
        let e = parse_env("A=\"x\\\ry\"\nBAD\n").unwrap_err();
        assert!(e.message.contains("第 3 行"), "{}", e.message);
        // 值本身保持反斜杠 + 换行两字符
        let p = parse_env("A=\"x\\\ny\"\n").unwrap();
        assert_eq!(values_of(&p)["A"], "x\\\ny");
    }

    #[test]
    fn crlf_and_lone_cr_do_not_shift_lines() {
        let p = parse_env("A=1\r\nB=2\r\n").unwrap();
        assert_eq!(keys_of(&p), vec!["A", "B"]);
        let e = parse_env("A=1\r\nB=2\r\nBAD\r\n").unwrap_err();
        assert!(e.message.contains("第 3 行"), "{}", e.message);

        let p = parse_env("A=1\rB=2\r").unwrap();
        assert_eq!(values_of(&p)["B"], "2");
        let e = parse_env("A=1\rBAD\r").unwrap_err();
        assert!(e.message.contains("第 2 行"), "{}", e.message);
    }

    #[test]
    fn cr_inside_quotes_is_preserved() {
        let p = parse_env("A=\"x\ry\"\nB=2\n").unwrap();
        assert_eq!(values_of(&p)["A"], "x\ry");
        let p = parse_env("A=\"x\r\ny\"\nB=2\n").unwrap();
        assert_eq!(values_of(&p)["A"], "x\r\ny");
    }

    #[test]
    fn duplicate_last_wins_and_warning_count() {
        let p = parse_env("A=1\nB=2\nA=3\n").unwrap();
        let v = values_of(&p);
        assert_eq!(v["A"], "3");
        assert_eq!(keys_of(&p), vec!["A", "B"]);
        assert_eq!(p.warning_count, 1);
        assert_eq!(p.warnings.len(), 1);
        assert!(p.warnings[0].message.contains("第 1 行"));
    }

    #[test]
    fn warning_cap_keeps_total_count() {
        let mut s = String::from("A=0\n");
        for n in 1..=60 {
            s.push_str(&format!("A={n}\n"));
        }
        let p = parse_env(&s).unwrap();
        assert_eq!(p.warning_count, 60);
        assert_eq!(p.warnings.len(), MAX_WARNINGS);
        assert_eq!(values_of(&p)["A"], "60");
    }

    #[test]
    fn case_collision_warning() {
        let p = parse_env("foo=1\nFOO=2\n").unwrap();
        assert_eq!(p.warning_count, 1);
        assert!(p.warnings[0].message.contains("大小写冲突"));
        assert_eq!(values_of(&p)["foo"], "1");
        assert_eq!(values_of(&p)["FOO"], "2");
    }

    #[test]
    fn export_prefix_variants() {
        let p = parse_env("export=1\nexport export=2\nexport\tTAB=3\n").unwrap();
        // export=1 → key "export"；export export=2 → key "export"（后值覆盖）；
        // export<TAB>TAB=3 → key "TAB"
        let v = values_of(&p);
        assert_eq!(v["export"], "2");
        assert_eq!(v["TAB"], "3");
    }

    #[test]
    fn invalid_keys_and_missing_equals_report_lines() {
        let e = parse_env("A=1\nMY KEY=2\n").unwrap_err();
        assert!(e.message.contains("第 2 行"));
        assert!(e.message.contains("非法键名"));
        let d = err_detail(&e);
        assert_eq!(d["errors"][0]["line"], 2);

        let e = parse_env("A=1\nNOEQ\n").unwrap_err();
        assert!(e.message.contains("第 2 行"));
        assert!(e.message.contains("缺少 '='"));
    }

    #[test]
    fn error_cap_stops_scan() {
        let mut s = String::new();
        for _ in 0..60 {
            s.push_str("BAD LINE\n");
        }
        let e = parse_env(&s).unwrap_err();
        let d = err_detail(&e);
        assert_eq!(d["errors"].as_array().unwrap().len(), MAX_ENV_ERRORS);
        assert!(e.message.contains("≥50"), "{}", e.message);
    }

    #[test]
    fn unterminated_quote_is_terminal_and_single_error() {
        let e = parse_env("A=\"x\nB=1\nC=2\n").unwrap_err();
        let d = err_detail(&e);
        assert_eq!(d["errors"].as_array().unwrap().len(), 1);
        assert!(e.message.contains("引号未闭合"));
        assert!(e.message.contains("第 1 行"));
    }

    #[test]
    fn empty_or_comment_only_rejected() {
        assert!(parse_env("").is_err());
        assert!(parse_env("# only\n\n   \n").is_err());
    }

    #[test]
    fn oversized_file_and_value_and_key() {
        let big = "A=".to_string() + &"x".repeat(MAX_ENV_BYTES);
        assert!(parse_env(&big)
            .unwrap_err()
            .message
            .contains("文件超过上限"));

        let v = "A=".to_string() + &"x".repeat(MAX_VALUE_BYTES);
        assert_eq!(
            values_of(&parse_env(&v).unwrap())["A"].len(),
            MAX_VALUE_BYTES
        );
        let v2 = "A=".to_string() + &"x".repeat(MAX_VALUE_BYTES + 1);
        assert!(parse_env(&v2).unwrap_err().message.contains("值超过"));

        let k128 = "k".repeat(128);
        assert!(parse_env(&format!("{k128}=1\n")).is_ok());
        let k129 = "k".repeat(129);
        assert!(parse_env(&format!("{k129}=1\n")).is_err());
    }

    #[test]
    fn item_limit_rejected_at_parse() {
        let mut s = String::new();
        for n in 0..=MAX_ITEMS_PER_PROJECT {
            s.push_str(&format!("K{n}=1\n"));
        }
        let e = parse_env(&s).unwrap_err();
        assert!(e.message.contains("项数超过上限"), "{}", e.message);
        assert_eq!(e.kind, crate::ErrorKind::Validation);
    }

    #[test]
    fn key_value_whitespace_and_leading_comment() {
        let p = parse_env("   # leading comment\n  A   =   \"v\"\nB= \t x \t \n").unwrap();
        let v = values_of(&p);
        assert_eq!(v["A"], "v");
        assert_eq!(v["B"], "x");
    }

    #[test]
    fn unknown_escape_is_preserved_as_backslash_pair() {
        let p = parse_env("A=\"a\\qb\"\n").unwrap();
        assert_eq!(values_of(&p)["A"], "a\\qb");
    }

    #[test]
    fn nbsp_is_preserved_inside_quotes() {
        let p = parse_env("A=\" \u{00a0}a \"\n").unwrap();
        assert_eq!(values_of(&p)["A"], " \u{00a0}a ");
    }

    #[test]
    fn url_and_password_hash_not_truncated() {
        let p = parse_env("URL=https://x/#frag\nPASS=p@ss #1\n").unwrap();
        let v = values_of(&p);
        assert_eq!(v["URL"], "https://x/#frag");
        assert_eq!(v["PASS"], "p@ss #1");
    }

    #[test]
    fn validate_payload_coverage_and_types() {
        let p = parse_env("A=1\nB=2\n").unwrap();
        assert!(validate_import_payload(&p.groups, &p.values).is_empty());

        // 多余值
        let mut vals = p.values.clone();
        vals.get_mut(ENV_GROUP)
            .unwrap()
            .insert("C".into(), Value::String("3".into()));
        let errs = validate_import_payload(&p.groups, &vals);
        assert!(
            errs.iter().any(|e| e.contains("没有对应结构项")),
            "{errs:?}"
        );

        // 缺值
        let mut vals = p.values.clone();
        vals.get_mut(ENV_GROUP).unwrap().remove("B");
        let errs = validate_import_payload(&p.groups, &vals);
        assert!(errs.iter().any(|e| e.contains("缺少导入值")), "{errs:?}");

        // 类型不符
        let mut vals = p.values.clone();
        vals.get_mut(ENV_GROUP)
            .unwrap()
            .insert("A".into(), Value::Int(1));
        let errs = validate_import_payload(&p.groups, &vals);
        assert!(
            errs.iter().any(|e| e.contains("类型必须为 string")),
            "{errs:?}"
        );

        // 空 groups
        assert!(!validate_import_payload(&[], &BTreeMap::new()).is_empty());
    }
}
