//! PHP 源码的最小解析：命名空间、`use` 导入、类声明，以及 docblock 里的注解。
//!
//! 只做这个插件需要的事：找出注解类（docblock 里有 `@Annotation`，或类上带
//! `#[Attribute]`）、每个类的文档注释，以及一段 docblock 里出现的注解名引用。
//! 不是完整的 PHP 解析器：字符串、注释、heredoc 会被跳过，因此里面的关键字不会
//! 被误认；其余结构按词法扫描处理。

/// PHPDoc 与静态分析工具的标准标签：`@` 后面跟着它们时不是注解类引用。
pub const STANDARD_TAGS: &[&str] = &[
    "after",
    "afterclass",
    "api",
    "author",
    "before",
    "beforeclass",
    "category",
    "codecoverageignore",
    "copyright",
    "covers",
    "coversdefaultclass",
    "coversnothing",
    "dataprovider",
    "deprecated",
    "depends",
    "example",
    "expectsexception",
    "extends",
    "filesource",
    "final",
    "formatter",
    "global",
    "group",
    "ignore",
    "implements",
    "inheritdoc",
    "internal",
    "license",
    "link",
    "method",
    "mixin",
    "noinspection",
    "package",
    "param",
    "phpcs",
    "phpstan",
    "phpstancacheable",
    "property",
    "property-read",
    "property-write",
    "psalm",
    "pure",
    "readonly",
    "require",
    "return",
    "runinseparateprocess",
    "see",
    "since",
    "source",
    "subpackage",
    "suppresswarnings",
    "template",
    "test",
    "testdox",
    "throws",
    "todo",
    "uses",
    "var",
    "version",
];

/// docblock 里一个 `@Name` 引用（`name` 保留前导 `\`，`start`/`end` 是字节偏移）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocAnnotation {
    pub name: String,
    pub start: usize,
    pub end: usize,
}

/// 一条 `use` 导入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseDecl {
    pub alias: String,
    pub fqn: String,
}

/// 一个类声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassDecl {
    pub name: String,
    /// 类名首字节在文件里的偏移。
    pub name_at: usize,
    /// 紧挨着的 docblock 原文（没有则为空）。
    pub doc: String,
    /// docblock 里有 `@Annotation`，或类上有 `#[Attribute]`。
    pub is_annotation: bool,
}

/// 一个 PHP 文件里插件关心的部分。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PhpFile {
    pub namespace: Option<String>,
    pub uses: Vec<UseDecl>,
    /// 新的 `use` 该插到哪里（`<?php`、`namespace` 或最后一条 `use` 的分号之后）。
    pub import_at: usize,
    pub classes: Vec<ClassDecl>,
    /// 文件里第一个类的父类名（`extends Foo`），用于方法定义的一层兜底跳转。
    pub extends: Option<String>,
}

/// 解析一份 PHP 源码。
pub fn parse(text: &str) -> PhpFile {
    let b = text.as_bytes();
    let mut file = PhpFile { import_at: after_open_tag(text), ..PhpFile::default() };
    let mut doc: Option<(usize, usize)> = None;
    let mut attrs: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            i = line_end(b, i);
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = block_end(b, i);
            if b.get(i + 2) == Some(&b'*') && b.get(i + 3) != Some(&b'/') {
                doc = Some((i, end));
            }
            i = end;
            continue;
        }
        if c == b'#' {
            if b.get(i + 1) == Some(&b'[') {
                let end = bracket_end(b, i + 1);
                attrs.push((i, end));
                i = end;
            } else {
                // 旧式行注释
                i = line_end(b, i);
            }
            continue;
        }
        if c == b'\'' || c == b'"' {
            i = string_end(b, i, c);
            continue;
        }
        if c == b'<' && b[i..].starts_with(b"<<<") {
            i = heredoc_end(text, i);
            continue;
        }
        match c {
            b'{' => {
                depth += 1;
                i += 1;
                continue;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                // 类体 / 函数体结束，紧挨着的 docblock 只属于刚结束的成员，
                // 不能再跟着去标记下一个类（否则方法上的 `@Annotation` 会把后面的类变成假注解类）。
                if depth == 0 {
                    doc = None;
                    attrs.clear();
                }
                i += 1;
                continue;
            }
            b';' => {
                if depth == 0 {
                    doc = None;
                    attrs.clear();
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        if depth == 0 {
            if kw(b, i, "namespace") {
                let mut j = i + "namespace".len();
                skip_ws(b, &mut j);
                let start = j;
                while j < b.len() && (is_ident(b[j]) || b[j] == b'\\') {
                    j += 1;
                }
                if j > start {
                    let name = text[start..j].trim_end_matches('\\');
                    if !name.is_empty() {
                        file.namespace = Some(name.to_string());
                    }
                    let after = semicolon_after(b, j);
                    if after > 0 {
                        file.import_at = after;
                    }
                }
                i = j.max(i + 1);
                continue;
            }
            if kw(b, i, "use") {
                let (decls, end) = parse_use(text, b, i + "use".len());
                if !decls.is_empty() {
                    file.uses.extend(decls);
                    if end > 0 {
                        file.import_at = end;
                    }
                }
                i = end.max(i + 1);
                continue;
            }
            if let Some(word) = class_keyword(b, i) {
                let mut j = i + word.len();
                skip_ws(b, &mut j);
                let start = j;
                while j < b.len() && is_ident(b[j]) {
                    j += 1;
                }
                if j > start {
                    let doc_text = doc.map(|(s, e)| text[s..e].to_string()).unwrap_or_default();
                    let attr_text: String =
                        attrs.iter().map(|(s, e)| &text[*s..*e]).collect::<Vec<_>>().join(" ");
                    let is_annotation = is_annotation_marker(&doc_text) || attr_text.contains("Attribute");
                    file.classes.push(ClassDecl {
                        name: text[start..j].to_string(),
                        name_at: start,
                        doc: doc_text,
                        is_annotation,
                    });
                    // 记录第一个类的 `extends X`，供方法定义兜底跳转用。
                    if file.extends.is_none() {
                        let mut k = j;
                        while k < b.len() && b[k] != b'{' && b[k] != b';' {
                            if kw(b, k, "extends") {
                                let mut p = k + "extends".len();
                                skip_ws(b, &mut p);
                                let ps = p;
                                while p < b.len() && (is_ident(b[p]) || b[p] == b'\\') {
                                    p += 1;
                                }
                                if p > ps {
                                    file.extends = Some(text[ps..p].to_string());
                                }
                                break;
                            }
                            k += 1;
                        }
                    }
                }
                doc = None;
                attrs.clear();
                i = j.max(i + 1);
                continue;
            }
        }
        i += 1;
    }
    file
}

/// 所有 docblock 的字节区间。
pub fn docblocks(text: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 2 < b.len() {
        if b[i] == b'/' && b[i + 1] == b'*' && b[i + 2] == b'*' && b.get(i + 3) != Some(&b'/') {
            let end = block_end(b, i);
            out.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// 光标是否落在某个 docblock 里。
pub fn in_docblock(text: &str, at: usize) -> bool {
    docblocks(text).iter().any(|(s, e)| *s <= at && at <= *e)
}

/// 一份文件里所有 docblock 的注解引用。
pub fn all_doc_annotations(text: &str) -> Vec<DocAnnotation> {
    docblocks(text).into_iter().flat_map(|(s, e)| doc_annotations(text, s, e)).collect()
}

/// `[start, end)` 区间（一个 docblock）里的注解引用。
pub fn doc_annotations(text: &str, start: usize, end: usize) -> Vec<DocAnnotation> {
    let b = text.as_bytes();
    let end = end.min(b.len());
    let mut out = Vec::new();
    let mut i = start;
    while i < end {
        if b[i] != b'@' {
            i += 1;
            continue;
        }
        // `a@b.com` 里的 `@` 不是注解
        if i > start && is_ident(b[i - 1]) {
            i += 1;
            continue;
        }
        let name_start = i + 1;
        let mut k = name_start;
        let mut name = String::new();
        if b.get(k) == Some(&b'\\') {
            name.push('\\');
            k += 1;
        }
        let ident_start = k;
        while k < end && (is_ident(b[k]) || b[k] == b'\\') {
            k += 1;
        }
        if k == ident_start {
            i += 1;
            continue;
        }
        name.push_str(&text[ident_start..k]);
        let name = name.trim_end_matches('\\').to_string();
        if !name.is_empty() && !is_tag(&name) {
            out.push(DocAnnotation { end: name_start + name.len(), name, start: name_start });
        }
        i = k;
    }
    out
}

/// 光标前正在输入的注解名：`(名字首字节, 已输入的前缀)`。
pub fn annotation_prefix(text: &str, cursor: usize) -> Option<(usize, String)> {
    let b = text.as_bytes();
    let cursor = cursor.min(b.len());
    if !in_docblock(text, cursor) {
        return None;
    }
    let mut start = cursor;
    while start > 0 && (is_ident(b[start - 1]) || b[start - 1] == b'\\') {
        start -= 1;
    }
    if start == 0 || b[start - 1] != b'@' {
        return None;
    }
    if start >= 2 {
        let prev = b[start - 2];
        let ok = matches!(prev, b' ' | b'\t' | b'*' | b'{' | b'(' | b'[' | b'/' | b'\n' | b'\r');
        if !ok {
            return None;
        }
    }
    let typed = &text[start..cursor];
    if is_tag(typed) {
        return None;
    }
    Some((start, typed.to_string()))
}

/// 光标所在的注解引用。
#[allow(dead_code)]
pub fn annotation_at(text: &str, cursor: usize) -> Option<DocAnnotation> {
    all_doc_annotations(text).into_iter().find(|a| a.start <= cursor && cursor <= a.end)
}

/// 注解里的一个参数，例如 `callback="exec"` 中的 `callback` 与 `exec`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocArg {
    /// 参数名（命名参数才有）。
    pub key: Option<String>,
    pub key_start: usize,
    pub key_end: usize,
    /// 值原文：字符串去掉引号，`{...}` 保留花括号整段，裸词原样。
    pub value: String,
    pub value_start: usize,
    pub value_end: usize,
    /// 值是否为 `"..."` 字符串字面量。
    pub quoted: bool,
}

/// 注解名后面的参数列表，例如 `@Crontab(name="x", callback="exec")`。
///
/// 只在 `ann.end` 后紧跟 `(` 时解析；引号、花括号与 `\/` 转义都按字面处理，
/// 因此 cron 表达式 `"40 *\/1 * * *"` 不会被误判成 docblock 结束。
pub fn args_of(text: &str, ann: &DocAnnotation) -> Vec<DocArg> {
    let b = text.as_bytes();
    let mut i = ann.end;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if b.get(i) != Some(&b'(') {
        return Vec::new();
    }
    let open = i;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut parens = 0usize;
    let mut close = b.len();
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b'(' => parens += 1,
            b')' => {
                parens -= 1;
                if parens == 0 {
                    close = i;
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let _ = depth;
    if close <= open + 1 {
        return Vec::new();
    }
    split_args(text, open + 1, close)
}

/// 按顶层逗号切分参数列表。
fn split_args(text: &str, start: usize, end: usize) -> Vec<DocArg> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut seg = start;
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut braces = 0usize;
    let mut parens = 0usize;
    while i <= end {
        let at_end = i == end;
        let c = if at_end { b',' } else { b[i] };
        if let Some(q) = quote {
            if c == b'\\' && !at_end {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'{' => braces += 1,
            b'}' => braces = braces.saturating_sub(1),
            b'(' => parens += 1,
            b')' => parens = parens.saturating_sub(1),
            b',' if braces == 0 && parens == 0 => {
                if let Some(arg) = parse_arg(text, seg, i) {
                    out.push(arg);
                }
                seg = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// 解析单个 `key = value` 片段。
fn parse_arg(text: &str, start: usize, end: usize) -> Option<DocArg> {
    let b = text.as_bytes();
    let mut i = start;
    while i < end && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= end {
        return None;
    }
    let seg_start = i;
    // 找顶层 `=`。
    let mut eq = None;
    let mut j = i;
    let mut quote: Option<u8> = None;
    while j < end {
        let c = b[j];
        if let Some(q) = quote {
            if c == b'\\' {
                j += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            j += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'=' => {
                eq = Some(j);
                break;
            }
            _ => {}
        }
        j += 1;
    }
    let (key, key_start, key_end, vstart) = match eq {
        Some(j) => {
            let key = text[seg_start..j].trim();
            let key_end = seg_start + text[seg_start..j].trim_end().len();
            let mut v = j + 1;
            while v < end && b[v].is_ascii_whitespace() {
                v += 1;
            }
            (Some(key.to_string()), seg_start, key_end, v)
        }
        None => (None, seg_start, seg_start, seg_start),
    };
    let mut vend = end;
    while vend > vstart && b[vend - 1].is_ascii_whitespace() {
        vend -= 1;
    }
    if vstart >= vend {
        return None;
    }
    let quoted = matches!(b[vstart], b'"' | b'\'') && vend - vstart >= 2;
    let value = if quoted {
        text[vstart + 1..vend - 1].to_string()
    } else {
        text[vstart..vend].to_string()
    };
    Some(DocArg { key, key_start, key_end, value, value_start: vstart, value_end: vend, quoted })
}

/// 光标所在的注解参数（光标在注解名上时返回 `None` 参数）。
pub fn annotation_and_arg_at(text: &str, cursor: usize) -> Option<(DocAnnotation, Option<DocArg>)> {
    let ann = all_doc_annotations(text).into_iter().find(|a| {
        if a.start <= cursor && cursor <= a.end {
            return true;
        }
        args_of(text, a).iter().any(|arg| (arg.value_start <= cursor && cursor <= arg.value_end)
            || (arg.key_start <= cursor && cursor <= arg.key_end))
    })?;
    let arg = args_of(text, &ann)
        .into_iter()
        .find(|arg| (arg.value_start <= cursor && cursor <= arg.value_end)
            || (arg.key_start <= cursor && cursor <= arg.key_end));
    Some((ann, arg))
}

/// 文件里同名函数的名字偏移（`function foo(` / `fn foo(` 不算，只认 `function`）。
pub fn function_at(text: &str, name: &str) -> Option<usize> {
    let b = text.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if kw(b, i, "function") {
            let mut j = i + "function".len();
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let start = j;
            while j < b.len() && is_ident(b[j]) {
                j += 1;
            }
            if j > start && text[start..j].eq_ignore_ascii_case(name) {
                return Some(start);
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }
    None
}

/// 去掉一层引号（`"exec"` → `exec`）。
pub fn unquote(s: &str) -> Option<String> {
    let t = s.trim();
    let b = t.as_bytes();
    if b.len() >= 2 {
        let q = b[0];
        if (q == b'"' || q == b'\'') && b[b.len() - 1] == q {
            return Some(t[1..t.len() - 1].to_string());
        }
    }
    None
}

/// 文件里类声明名字的偏移。
pub fn class_at(text: &str, name: &str) -> Option<usize> {
    parse(text)
        .classes
        .into_iter()
        .find(|class| class.name.eq_ignore_ascii_case(name))
        .map(|class| class.name_at)
}

/// 把注解名按当前文件的 `namespace` / `use` 展开成完全限定名。
pub fn resolve(name: &str, file: &PhpFile) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('\\') {
        return Some(trimmed.trim_start_matches('\\').to_string());
    }
    let (head, rest) = match trimmed.find('\\') {
        Some(i) => (&trimmed[..i], &trimmed[i..]),
        None => (trimmed, ""),
    };
    for decl in &file.uses {
        if decl.alias.eq_ignore_ascii_case(head) {
            return Some(format!("{}{}", decl.fqn, rest));
        }
    }
    match file.namespace.as_deref() {
        Some(ns) if !ns.is_empty() => Some(format!("{ns}\\{trimmed}")),
        _ => Some(trimmed.to_string()),
    }
}

/// 这个名字是否已经被 `use` 进来了。
pub fn is_imported(file: &PhpFile, fqn: &str) -> bool {
    file.uses.iter().any(|d| d.fqn.eq_ignore_ascii_case(fqn))
}

/// 生成不冲突别名时最多尝试的数字后缀数量。
const MAX_ALIAS_SUFFIX: u32 = 20;

/// 接受补全后，代码里应当用什么名字引用这个注解类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportPlan {
    /// 写进代码的名字：短名、别名，或全限定名。
    pub insert_text: String,
    /// 需要新增的 `use` 语句；`None` 表示无需改动导入区。
    pub statement: Option<String>,
}

/// 依据文件现有的 `use` / 别名与已声明类名，决定补全要插入的名字。
///
/// 直接写短名可能与已有 `use` 撞名，PHP 会报
/// `Cannot use App\Annotation\Route as Route because the name is already in use`。
/// 依次尝试：复用同 FQN 的已有别名 → 短名 → 数字后缀别名 → 退化为全限定名。
pub fn plan_import(file: &PhpFile, fqn: &str) -> ImportPlan {
    let short = short_name(fqn).to_string();
    if let Some(decl) = file.uses.iter().find(|d| d.fqn.eq_ignore_ascii_case(fqn)) {
        return ImportPlan { insert_text: decl.alias.clone(), statement: None };
    }
    if !name_taken(file, &short) {
        return ImportPlan { insert_text: short, statement: Some(format!("use {fqn};")) };
    }
    for n in 2..=MAX_ALIAS_SUFFIX {
        let alias = format!("{short}{n}");
        if !name_taken(file, &alias) {
            return ImportPlan {
                insert_text: alias.clone(),
                statement: Some(format!("use {fqn} as {alias};")),
            };
        }
    }
    ImportPlan { insert_text: format!("\\{fqn}"), statement: None }
}

/// 这个名字在当前文件里是否已经指向别的东西（`use` 别名或本文件声明的类）。
fn name_taken(file: &PhpFile, name: &str) -> bool {
    file.uses.iter().any(|d| d.alias.eq_ignore_ascii_case(name))
        || file.classes.iter().any(|c| c.name.eq_ignore_ascii_case(name))
}

/// `App\Annotation\Route` → `Route`。
pub fn short_name(fqn: &str) -> &str {
    fqn.rsplit('\\').next().unwrap_or(fqn)
}

/// 补全时，已输入的前缀是否匹配这个注解类。
pub fn name_matches(short: &str, fqn: &str, typed: &str, file: &PhpFile) -> bool {
    let typed = typed.trim_start_matches('\\').to_ascii_lowercase();
    if typed.is_empty() {
        return true;
    }
    if !typed.contains('\\') {
        return short.to_ascii_lowercase().starts_with(&typed);
    }
    if let Some(head) = typed.split('\\').next() {
        for decl in &file.uses {
            if decl.alias.eq_ignore_ascii_case(head) {
                let prefix = format!("{}\\", decl.fqn.to_ascii_lowercase());
                if fqn.to_ascii_lowercase().starts_with(&prefix) {
                    return true;
                }
            }
        }
    }
    fqn.to_ascii_lowercase().contains(&typed)
}

/// docblock 的首段文字，用作补全与悬停的说明。
pub fn summary(doc: &str) -> String {
    let body = doc.trim_start();
    let body = body.strip_prefix("/**").unwrap_or(body);
    let body = body.strip_suffix("*/").unwrap_or(body);
    let mut lines: Vec<&str> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_start_matches('*').trim();
        if line.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        if line.starts_with('@') {
            break;
        }
        lines.push(line);
    }
    let text = lines.join(" ");
    let mut chars: String = text.chars().take(300).collect();
    if chars.chars().count() < text.chars().count() {
        chars.push('…');
    }
    chars
}

fn is_annotation_marker(doc: &str) -> bool {
    doc_annotations(doc, 0, doc.len()).iter().any(|a| {
        let name = a.name.trim_start_matches('\\').to_ascii_lowercase();
        name == "annotation" || name.ends_with("\\annotation")
    })
}

fn is_tag(name: &str) -> bool {
    let name = name.trim_start_matches('\\');
    let head = name.split('\\').next().unwrap_or(name).to_ascii_lowercase();
    if head.starts_with("psalm-") || head.starts_with("phpstan-") || head.starts_with("phpcs-") {
        return true;
    }
    STANDARD_TAGS.contains(&head.as_str())
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

fn kw(b: &[u8], at: usize, word: &str) -> bool {
    let w = word.as_bytes();
    b[at..].starts_with(w)
        && b.get(at + w.len()).is_none_or(|c| !is_ident(*c))
        && (at == 0 || !is_ident(b[at - 1]))
}

fn class_keyword(b: &[u8], at: usize) -> Option<&'static str> {
    for word in ["class", "interface", "trait", "enum"] {
        if kw(b, at, word) {
            // `Foo::class` 不是声明
            if at > 0 && b[at - 1] == b':' {
                return None;
            }
            return Some(word);
        }
    }
    None
}

fn skip_ws(b: &[u8], j: &mut usize) {
    while *j < b.len() && matches!(b[*j], b' ' | b'\t' | b'\r' | b'\n') {
        *j += 1;
    }
}

fn line_end(b: &[u8], from: usize) -> usize {
    match b[from.min(b.len())..].iter().position(|c| *c == b'\n') {
        Some(i) => from + i,
        None => b.len(),
    }
}

fn block_end(b: &[u8], from: usize) -> usize {
    let mut i = from + 2;
    while i + 1 < b.len() {
        if b[i] == b'*' && b[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    b.len()
}

fn string_end(b: &[u8], from: usize, quote: u8) -> usize {
    let mut i = from + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

/// `[` 之后配对的 `]` 之后（attribute 里可以嵌套）。
fn bracket_end(b: &[u8], from: usize) -> usize {
    let mut depth = 0usize;
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            b'\'' | b'"' => {
                i = string_end(b, i, b[i]);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                i = line_end(b, i);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

fn heredoc_end(text: &str, at: usize) -> usize {
    let b = text.as_bytes();
    let mut j = at + 3;
    skip_ws(b, &mut j);
    let quote = match b.get(j) {
        Some(&q) if q == b'\'' || q == b'"' => {
            j += 1;
            Some(q)
        }
        _ => None,
    };
    let start = j;
    while j < b.len() && is_ident(b[j]) {
        j += 1;
    }
    if j == start {
        return at + 3;
    }
    let label = &text[start..j];
    if let Some(q) = quote {
        if b.get(j) == Some(&q) {
            j += 1;
        }
    }
    let needle = format!("\n{label}");
    match text[j..].find(&needle) {
        Some(p) => line_end(b, j + p + needle.len()),
        None => b.len(),
    }
}

fn after_open_tag(text: &str) -> usize {
    let b = text.as_bytes();
    let start = match text.find("<?php") {
        Some(i) => line_end(b, i + 5),
        None => return 0,
    };
    // `declare(strict_types=1);` 必须是脚本的第一条语句，`use` 只能写在它后面。
    after_declares(text, b, start)
}

/// 跳过文件开头的 `declare(...)` 声明（连同其间的空白与注释），返回可插入 `use` 的位置。
fn after_declares(text: &str, b: &[u8], from: usize) -> usize {
    let mut at = from;
    loop {
        let mut j = at;
        loop {
            skip_ws(b, &mut j);
            if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'/' {
                j = line_end(b, j);
                continue;
            }
            if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'*' {
                match text[j + 2..].find("*/") {
                    Some(p) => {
                        j = j + 2 + p + 2;
                        continue;
                    }
                    None => break,
                }
            }
            // `#` 注释；`#[` 是 attribute，不算注释。
            if j < b.len() && b[j] == b'#' && !(j + 1 < b.len() && b[j + 1] == b'[') {
                j = line_end(b, j);
                continue;
            }
            break;
        }
        if j >= b.len() {
            return at;
        }
        match skip_declare(text, b, j) {
            Some(end) => at = end,
            None => return at,
        }
    }
}

/// 跨过一条 `declare (...) ;`。`declare` 是关键字，大小写不敏感；
/// 括号里的内容可能跨行、含注释或字符串，所以要真正做括号配对。
fn skip_declare(text: &str, b: &[u8], at: usize) -> Option<usize> {
    if !kw_ci(b, at, "declare") {
        return None;
    }
    let mut j = at + "declare".len();
    skip_ws(b, &mut j);
    if b.get(j) != Some(&b'(') {
        return None;
    }
    let close = matching_paren(text, b, j)?;
    let mut k = close;
    skip_ws(b, &mut k);
    // `declare(strict_types=1):` / `enddeclare` 之类的替代语法不在这里处理。
    if b.get(k) == Some(&b';') { Some(k + 1) } else { None }
}

/// 从 `open` 处的 `(` 起找到配对的 `)`，返回它之后的位置。跳过字符串与注释。
fn matching_paren(text: &str, b: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = open;
    while j < b.len() {
        match b[j] {
            b'(' => {
                depth += 1;
                j += 1;
            }
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(j + 1);
                }
                j += 1;
            }
            b'\'' | b'"' => j = string_end(b, j, b[j]),
            b'/' if b.get(j + 1) == Some(&b'/') => j = line_end(b, j),
            b'/' if b.get(j + 1) == Some(&b'*') => j = block_end(b, j),
            b'#' if b.get(j + 1) != Some(&b'[') => j = line_end(b, j),
            _ => j += 1,
        }
    }
    let _ = text;
    None
}

/// 大小写不敏感的整词匹配，用于 PHP 关键字（`Declare` 与 `declare` 等价）。
fn kw_ci(b: &[u8], at: usize, word: &str) -> bool {
    let w = word.as_bytes();
    at + w.len() <= b.len()
        && b[at..at + w.len()].eq_ignore_ascii_case(w)
        && b.get(at + w.len()).is_none_or(|c| !is_ident(*c))
        && (at == 0 || !is_ident(b[at - 1]))
}

fn semicolon_after(b: &[u8], from: usize) -> usize {
    let mut j = from;
    while j < b.len() {
        match b[j] {
            b';' => return j + 1,
            // `namespace X { … }`
            b'{' => return j + 1,
            b'}' | b'\n' => return 0,
            _ => j += 1,
        }
    }
    0
}

fn find_semicolon(b: &[u8], from: usize) -> usize {
    let mut j = from;
    while j < b.len() {
        match b[j] {
            b';' => return j,
            b'\'' | b'"' => {
                j = string_end(b, j, b[j]);
                continue;
            }
            _ => j += 1,
        }
    }
    b.len()
}

fn parse_use(text: &str, b: &[u8], start: usize) -> (Vec<UseDecl>, usize) {
    let mut j = start;
    skip_ws(b, &mut j);
    // 闭包：`function () use ($x) {`
    if b.get(j) == Some(&b'(') {
        return (Vec::new(), j);
    }
    let mut skip = false;
    if kw(b, j, "function") {
        skip = true;
        j += "function".len();
    } else if kw(b, j, "const") {
        skip = true;
        j += "const".len();
    }
    if skip {
        skip_ws(b, &mut j);
    }
    let end = find_semicolon(b, j);
    let after = if end < b.len() { end + 1 } else { end };
    if skip {
        return (Vec::new(), after);
    }
    (use_decls(&text[j..end]), after)
}

fn use_decls(stmt: &str) -> Vec<UseDecl> {
    let stmt = stmt.trim();
    if let Some(open) = stmt.find('{') {
        let close = stmt.rfind('}').unwrap_or(stmt.len());
        let prefix = stmt[..open].trim_end().trim_end_matches('\\').to_string();
        return stmt[open + 1..close]
            .split(',')
            .filter_map(|part| single_decl(part))
            .map(|decl| UseDecl { alias: decl.alias, fqn: format!("{prefix}\\{}", decl.fqn) })
            .collect();
    }
    stmt.split(',').filter_map(single_decl).collect()
}

fn single_decl(part: &str) -> Option<UseDecl> {
    let part = part.trim().trim_end_matches(';').trim();
    if part.is_empty() {
        return None;
    }
    let lower = part.to_ascii_lowercase();
    let (path, alias) = match lower.rfind(" as ") {
        Some(i) => (part[..i].trim(), Some(part[i + 4..].trim())),
        None => (part, None),
    };
    let fqn = path.trim().trim_start_matches('\\').trim_end_matches('\\').to_string();
    if fqn.is_empty() {
        return None;
    }
    let alias = alias
        .filter(|a| !a.is_empty())
        .map(|a| a.to_string())
        .unwrap_or_else(|| short_name(&fqn).to_string());
    Some(UseDecl { alias, fqn })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"<?php
declare(strict_types=1);

namespace App\Http\Controller;

use App\Annotation\Route;
use App\Annotation as A;
use Vendor\{Marker, Other\Thing as Alt};

/**
 * 用户列表。
 *
 * @Route("/users")
 * @A\Middleware(auth=true)
 * @return array<int, string>
 */
final class UserController
{
    /** @var string 用户名 */
    private string $name = '@not-an-annotation';
}
"#;

    #[test]
    fn reads_namespace_and_imports() {
        let file = parse(FILE);
        assert_eq!(file.namespace.as_deref(), Some("App\\Http\\Controller"));
        let aliases: Vec<(&str, &str)> =
            file.uses.iter().map(|d| (d.alias.as_str(), d.fqn.as_str())).collect();
        assert_eq!(
            aliases,
            vec![
                ("Route", "App\\Annotation\\Route"),
                ("A", "App\\Annotation"),
                ("Marker", "Vendor\\Marker"),
                ("Alt", "Vendor\\Other\\Thing"),
            ]
        );
    }

    #[test]
    fn finds_annotations_and_skips_tags() {
        let names: Vec<String> = all_doc_annotations(FILE).into_iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["Route".to_string(), "A\\Middleware".to_string()]);
    }

    #[test]
    fn resolves_aliases() {
        let file = parse(FILE);
        assert_eq!(resolve("Route", &file).as_deref(), Some("App\\Annotation\\Route"));
        assert_eq!(resolve("A\\Middleware", &file).as_deref(), Some("App\\Annotation\\Middleware"));
        assert_eq!(resolve("\\Global\\Tag", &file).as_deref(), Some("Global\\Tag"));
        assert_eq!(resolve("Local", &file).as_deref(), Some("App\\Http\\Controller\\Local"));
    }

    #[test]
    fn detects_annotation_classes() {
        let text = r#"<?php
namespace App\Annotation;

/**
 * @Annotation
 * @Target({"METHOD"})
 */
final class Route
{
}

#[Attribute(Attribute::TARGET_CLASS)]
class Marker
{
}

/** Plain doc. */
class Service
{
}
"#;
        let file = parse(text);
        let found: Vec<(&str, bool)> =
            file.classes.iter().map(|c| (c.name.as_str(), c.is_annotation)).collect();
        assert_eq!(found, vec![("Route", true), ("Marker", true), ("Service", false)]);
        assert_eq!(file.classes[0].name_at, text.find("class Route").unwrap() + 6);
    }

    #[test]
    fn ignores_closure_use_and_class_const() {
        let text = r#"<?php
$f = function () use ($x) { return $x::class; };
namespace App;
"#;
        let file = parse(text);
        assert!(file.uses.is_empty());
        assert_eq!(file.namespace.as_deref(), Some("App"));
    }

    #[test]
    fn reports_typed_prefix_position() {
        let text = "/**\n * @Rou\n */\nclass A {}";
        let cursor = text.find("@Rou").unwrap() + 4;
        let (start, typed) = annotation_prefix(text, cursor).unwrap();
        assert_eq!(typed, "Rou");
        assert_eq!(start, text.find("Rou").unwrap());
        assert!(annotation_prefix(text, text.find("@Rou").unwrap()).is_none(), "光标在 @ 上");
        let tag = "/**\n * @param string $a\n */";
        assert!(annotation_prefix(tag, tag.find("param").unwrap() + 5).is_none());
    }

    #[test]
    fn summarises_docblocks() {
        assert_eq!(summary("/**\n * 路由注解。\n *\n * @Target({\"METHOD\"})\n */"), "路由注解。");
        // 只有标签、没有正文的 docblock 不产出摘要
        assert_eq!(summary("/** @Annotation */"), "");
        assert_eq!(summary("/**\n * 分成两行\n * 的说明。\n * @Annotation\n */"), "分成两行 的说明。");
    }

    #[test]
    fn parses_annotation_arguments() {
        // 用户真实写法：rule 里有 `*\/` 转义，参数间有空格。
        let text = "/**\n * @Crontab(name=\"task-appraise-daily-rollup\", rule=\"40 *\\/1 * * *\", singleton=true, callback=\"exec\", enable=\"isEnable\")\n */\nclass T {}";
        let ann = all_doc_annotations(text).into_iter().find(|a| a.name == "Crontab").unwrap();
        let args = args_of(text, &ann);
        assert_eq!(args.len(), 5);
        assert_eq!(args[1].key.as_deref(), Some("rule"));
        assert_eq!(args[1].value, "40 *\\/1 * * *");
        assert!(args[1].quoted);
        assert_eq!(args[3].key.as_deref(), Some("callback"));
        assert_eq!(args[3].value, "exec");
        // 光标落在 `exec` 上能定位到参数
        let cursor = text.find("exec").unwrap() + 2;
        let (_, arg) = annotation_and_arg_at(text, cursor).unwrap();
        assert_eq!(arg.unwrap().value, "exec");
    }

    #[test]
    fn parses_const_expression_argument() {
        // `enable={App\Task\Foo::class,"isEnable"}`：值整体作为一段，内部再切。
        let text = "/**\n * @Crontab(name=\"task-appraise-filter\", rule=\"0 2 * * *\", singleton=true, callback=\"exec\", enable={App\\Task\\AppraiseFilterTask::class,\"isEnable\"})\n */\nclass T {}";
        let ann = all_doc_annotations(text).into_iter().next().unwrap();
        let args = args_of(text, &ann);
        assert_eq!(args.len(), 5);
        assert_eq!(args[4].value, "{App\\Task\\AppraiseFilterTask::class,\"isEnable\"}");
        let cursor = text.find("isEnable").unwrap() + 3;
        let (_, arg) = annotation_and_arg_at(text, cursor).unwrap();
        assert!(arg.unwrap().value.starts_with('{'));
    }

    #[test]
    fn finds_method_definitions() {
        let text = "<?php\nclass T extends Base {\n    public function exec() {}\n    public function isEnable(): bool { return true; }\n}";
        let at = function_at(text, "exec").unwrap();
        assert_eq!(&text[at..at + 4], "exec");
        assert!(function_at(text, "missing").is_none());
        assert_eq!(parse(text).extends.as_deref(), Some("Base"));
    }
}
