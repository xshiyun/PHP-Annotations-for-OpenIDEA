//! PHP Annotations：仿 PhpStorm「PHP Annotations」插件的注解支持。
//!
//! 插件索引项目里所有注解类（docblock 带 `@Annotation`，或类上标了 `#[Attribute]`），
//! 然后在 docblock 里提供：
//!
//! - 输入 `@` 后补全注解类（含 `use` 导入，接受后立即生效）；
//! - 注解名跳转到注解类定义（Ctrl/Cmd + 点击）；
//! - 悬停显示注解类的完全限定名与文档摘要；
//! - 解析不到的注解标成警告，并给「Import annotation」quick fix；
//! - `PHP Annotations: Reindex Project` 命令手动重建索引。
//!
//! 索引按项目根目录缓存，60 秒过期；provider 有 50ms 预算，所以索引只在第一次
//! 请求时构建，其余请求都走内存。

mod php;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use openidea_plugin::diagnostics::DiagnosticsProvider;
use openidea_plugin::hover::{Hover, HoverProvider};
use openidea_plugin::providers::{CodeAction, CompletionItem, CompletionKind, Document, Providers};
use openidea_plugin::text::{offset, position};
use openidea_plugin::{
    Diagnostic, Error, Invocation, Location, NotificationLevel, Plugin, Position, Project, Range,
    Severity, TextEdit, host, register_plugin,
};

/// 建索引时每个 glob 最多扫描多少 PHP 文件。
///
/// 注解类几乎都放在 `Annotation/` 目录或文件名含 `Annotation` / `Attribute`，
/// 只扫这些位置能把索引压到几十个文件内——provider 只有 50ms 软预算、500ms 硬中断，
/// 原来全量扫 `**/*.php`（Hyperf 项目 5000+ 文件）会在首次请求时被直接掐断，
/// 表现就是「注解点了没反应」。
const MAX_FILES: u32 = 3000;

/// 建索引时依次扫描的位置。
const INDEX_GLOBS: [&str; 4] = [
    "**/Annotation/*.php",
    "**/Annotation/**/*.php",
    "**/*Annotation*.php",
    "**/*Attribute*.php",
];

/// 索引多久算过期（没有保存事件时也会自愈）。
const INDEX_TTL: Duration = Duration::from_secs(60);

/// 一个注解类。
struct AnnotationClass {
    fqn: String,
    short: String,
    path: String,
    /// 类名在 `path` 里的范围。
    range: Range,
    /// docblock 首段。
    doc: String,
}

#[derive(Default)]
struct Index {
    root: String,
    items: Vec<AnnotationClass>,
    /// 小写短名 → `items` 下标（短名可能重复）。
    by_short: BTreeMap<String, Vec<usize>>,
    /// 小写全限定名 → `items` 下标。
    by_fqn: BTreeMap<String, usize>,
    files: usize,
    capped: bool,
    built: Option<Instant>,
}

impl Index {
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn by_fqn(&self, fqn: &str) -> Option<&AnnotationClass> {
        self.by_fqn.get(&fqn.to_ascii_lowercase()).map(|at| &self.items[*at])
    }

    /// 短名唯一命中时才返回，避免猜错。
    fn by_short(&self, short: &str) -> Option<&AnnotationClass> {
        match self.by_short.get(&short.to_ascii_lowercase())?.as_slice() {
            [only] => Some(&self.items[*only]),
            _ => None,
        }
    }

    /// 先按全限定名找，找不到再按唯一短名兜底（`use` 写法不规范时）。
    fn find(&self, fqn: &str) -> Option<&AnnotationClass> {
        self.by_fqn(fqn).or_else(|| self.by_short(php::short_name(fqn)))
    }
}

#[derive(Default)]
struct PhpAnnotations {
    index: Index,
}

impl PhpAnnotations {
    /// 索引过期或换了项目就重建。
    fn ensure_index(&mut self, path: &str) {
        let Some(project) = host::project_of(path) else { return };
        let root = project.root().unwrap_or_default();
        let stale = self.index.built.is_none_or(|at| at.elapsed() > INDEX_TTL);
        if stale || self.index.root != root {
            self.index = build_index(&project);
        }
    }

    /// 注解参数值指向的定义：`callback="exec"` → 方法，`Foo::class` → 类。
    fn arg_target(&mut self, doc: &Document, file: &php::PhpFile, arg: &php::DocArg) -> Option<Location> {
        let value = arg.value.trim();
        if value.is_empty() {
            return None;
        }
        let project = host::project_of(&doc.path);

        // `enable={App\Task\Foo::class,"isEnable"}` 这种常量表达式写法。
        if value.starts_with('{') {
            let inner = value.trim_start_matches('{').trim_end_matches('}');
            let mut target_class: Option<String> = None;
            let mut method: Option<String> = None;
            for part in inner.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some(head) = part.strip_suffix("::class") {
                    target_class = Some(head.trim().to_string());
                } else if let Some(name) = php::unquote(part) {
                    method = Some(name);
                } else if !part.contains("::") {
                    method = Some(part.to_string());
                }
            }
            if let Some(class_name) = target_class {
                let fqn = php::resolve(&class_name, file)?;
                if let Some(name) = method.as_deref() {
                    if let Some(location) = self.method_location(project.as_ref(), &fqn, name) {
                        return Some(location);
                    }
                }
                return self.class_location(project.as_ref(), &fqn);
            }
            return self.method_in_document(doc, method.as_deref()?);
        }

        // `Foo::class`
        if let Some(head) = value.strip_suffix("::class") {
            let fqn = php::resolve(head.trim(), file)?;
            return self.class_location(project.as_ref(), &fqn);
        }
        // 带命名空间的字符串直接按类名处理。
        if value.contains('\\') {
            let fqn = php::resolve(value, file)?;
            if let Some(location) = self.class_location(project.as_ref(), &fqn) {
                return Some(location);
            }
        }
        // 裸词 / 字符串：先当方法名，再当类名。
        let name = php::unquote(value).unwrap_or_else(|| value.to_string());
        if let Some(location) = self.method_in_document(doc, &name) {
            return Some(location);
        }
        let fqn = php::resolve(&name, file)?;
        self.class_location(project.as_ref(), &fqn)
    }

    /// 当前文件里的方法定义；找不到再试父类（`exec` 常写在基类）。
    fn method_in_document(&mut self, doc: &Document, name: &str) -> Option<Location> {
        if let Some(at) = php::function_at(&doc.text, name) {
            return Some(Location { path: doc.path.clone(), range: range_at(&doc.text, at, at + name.len()) });
        }
        let file = php::parse(&doc.text);
        let parent = file.extends.clone()?;
        let fqn = php::resolve(&parent, &file)?;
        let project = host::project_of(&doc.path)?;
        self.method_location(Some(&project), &fqn, name)
    }

    /// 指定类里的方法定义。
    fn method_location(&mut self, project: Option<&Project>, fqn: &str, name: &str) -> Option<Location> {
        let (path, text) = self.read_class(project, fqn)?;
        let at = php::function_at(&text, name)?;
        Some(Location { path, range: range_at(&text, at, at + name.len()) })
    }

    /// 类定义位置：先查索引，再按 PSR-4 猜路径。
    fn class_location(&mut self, project: Option<&Project>, fqn: &str) -> Option<Location> {
        if let Some(class) = self.index.find(fqn) {
            return Some(Location { path: class.path.clone(), range: class.range });
        }
        let (path, text) = self.read_class(project, fqn)?;
        let short = php::short_name(fqn).to_string();
        let at = php::class_at(&text, &short)?;
        Some(Location { path, range: range_at(&text, at, at + short.len()) })
    }

    /// 读出类所在文件：先索引命中的路径，再按 `app/` `src/` 根猜。
    fn read_class(&mut self, project: Option<&Project>, fqn: &str) -> Option<(String, String)> {
        let project = project?;
        if let Some(class) = self.index.find(fqn) {
            let path = class.path.clone();
            if let Ok(text) = project.read_file(&path) {
                return Some((path, text));
            }
        }
        let root = project.root().unwrap_or_default();
        let rel = fqn.trim_start_matches('\\').replace('\\', "/");
        for prefix in ["app/", "src/", ""] {
            let path = format!("{root}/{prefix}{rel}.php");
            if let Ok(text) = project.read_file(&path) {
                return Some((path, text));
            }
        }
        // vendor 布局：Hyperf\Crontab\Annotation\Crontab → vendor/hyperf/crontab/src/Annotation/Crontab.php
        let mut segs = rel.split('/');
        if let (Some(vendor), Some(pkg)) = (segs.next(), segs.next()) {
            let rest = segs.collect::<Vec<_>>().join("/");
            if !rest.is_empty() {
                let base = format!(
                    "{root}/vendor/{}/{}",
                    vendor.to_ascii_lowercase(),
                    pkg.to_ascii_lowercase()
                );
                for path in [format!("{base}/src/{rest}.php"), format!("{base}/{rest}.php")] {
                    if let Ok(text) = project.read_file(&path) {
                        return Some((path, text));
                    }
                }
            }
        }
        None
    }
}

fn build_index(project: &Project) -> Index {
    let mut index = Index {
        root: project.root().unwrap_or_default(),
        built: Some(Instant::now()),
        ..Index::default()
    };
    let mut seen = std::collections::BTreeSet::new();
    for glob in INDEX_GLOBS {
        let Ok(paths) = project.find_files(glob, MAX_FILES) else { continue };
        if paths.len() >= MAX_FILES as usize {
            index.capped = true;
        }
        for path in paths {
            if !seen.insert(path.clone()) || path.contains("/node_modules/") {
                continue;
            }
            let Ok(text) = project.read_file(&path) else { continue };
            index.files += 1;
            let file = php::parse(&text);
            for class in file.classes.iter().filter(|class| class.is_annotation) {
                let fqn = match file.namespace.as_deref() {
                    Some(ns) if !ns.is_empty() => format!("{ns}\\{}", class.name),
                    _ => class.name.clone(),
                };
                let at = index.items.len();
                index.items.push(AnnotationClass {
                    fqn: fqn.clone(),
                    short: class.name.clone(),
                    path: path.clone(),
                    range: Range {
                        start: position(&text, class.name_at),
                        end: position(&text, class.name_at + class.name.len()),
                    },
                    doc: php::summary(&class.doc),
                });
                index.by_short.entry(class.name.to_ascii_lowercase()).or_default().push(at);
                index.by_fqn.entry(fqn.to_ascii_lowercase()).or_insert(at);
            }
        }
    }
    index
}

/// 一条 `use` 文本编辑，插在已有导入之后。调用方已确认没导入过，且语句本身不撞名。
fn import_edit(text: &str, file: &php::PhpFile, statement: &str) -> TextEdit {
    let at = file.import_at.min(text.len());
    let pos = position(text, at);
    TextEdit { range: Range { start: pos, end: pos }, text: format!("\n{statement}") }
}

/// 这个名字还需要补 `use` 吗？写了全名、已导入、或就在当前命名空间下的不算。
fn needs_import(file: &php::PhpFile, name: &str, fqn: &str) -> bool {
    if php::is_imported(file, fqn) || name.starts_with('\\') {
        return false;
    }
    if !name.contains('\\') {
        match file.namespace.as_deref() {
            Some(ns) if !ns.is_empty() => {
                if format!("{ns}\\{name}").eq_ignore_ascii_case(fqn) {
                    return false;
                }
            }
            _ => {
                if name.eq_ignore_ascii_case(fqn) {
                    return false;
                }
            }
        }
    }
    true
}

/// 「导入注解」quick fix 的编辑：需要时补一条完整的 `use`；短名被占用、
/// 或该类已以别名导入时，把注解名一起改成别名的写法，否则改完还是解析不到。
fn quickfix_edits(
    text: &str,
    file: &php::PhpFile,
    annotation: &php::DocAnnotation,
    fqn: &str,
) -> Vec<TextEdit> {
    let plan = php::plan_import(file, fqn);
    let mut edits = Vec::new();
    if needs_import(file, &annotation.name, fqn) {
        if let Some(statement) = plan.statement {
            edits.push(import_edit(text, file, &statement));
        }
    }
    if !plan.insert_text.eq_ignore_ascii_case(&annotation.name) {
        edits.push(TextEdit {
            range: range_at(text, annotation.start, annotation.end),
            text: plan.insert_text,
        });
    }
    edits
}

fn range_at(text: &str, start: usize, end: usize) -> Range {
    Range { start: position(text, start), end: position(text, end) }
}

fn before(a: Position, b: Position) -> bool {
    a.line < b.line || (a.line == b.line && a.character <= b.character)
}

/// 选区和 `outer` 是否有交集（纯光标也算落在里面）。
fn touches(outer: Range, inner: Range) -> bool {
    before(inner.start, outer.end) && before(outer.start, inner.end)
}

impl Providers for PhpAnnotations {
    fn completion(
        &mut self,
        doc: &Document,
        at: Position,
        _trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        let Some(cursor) = offset(&doc.text, at) else { return Vec::new() };
        let Some((_insert_at, typed)) = php::annotation_prefix(&doc.text, cursor) else {
            return Vec::new();
        };
        self.ensure_index(&doc.path);
        if self.index.is_empty() {
            return Vec::new();
        }
        let file = php::parse(&doc.text);
        let mut items = Vec::new();
        for class in &self.index.items {
            if !php::name_matches(&class.short, &class.fqn, &typed, &file) {
                continue;
            }
            let mut item = CompletionItem::new(&class.short, CompletionKind::Class);
            item.detail = Some(class.fqn.clone());
            item.insert_text = class.short.clone();
            item.filter_text = Some(class.short.clone());
            item.sort_text =
                Some(format!("{}{}", if typed.eq_ignore_ascii_case(&class.short) { 0 } else { 1 }, class.short));
            if !class.doc.is_empty() {
                item.documentation = Some(class.doc.clone());
            }
            if typed.starts_with('\\') {
                // 用户写的就是全限定名，补全成同样可解析的全限定名。
                item.insert_text = format!("\\{}", class.fqn);
            } else {
                // 插入的名字要避开文件里已有的短名/别名，否则接受补全后 `use` 会撞名；
                // 已导入但换了别名时，要复用那个别名。
                let plan = php::plan_import(&file, &class.fqn);
                item.insert_text = plan.insert_text;
                if needs_import(&file, &typed, &class.fqn) {
                    if let Some(statement) = plan.statement {
                        item.additional_edits.push(import_edit(&doc.text, &file, &statement));
                    }
                }
            }
            items.push(item);
            if items.len() >= 200 {
                break;
            }
        }
        items
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        let Some(cursor) = offset(&doc.text, at) else { return Vec::new() };
        let file = php::parse(&doc.text);
        let Some((annotation, arg)) = php::annotation_and_arg_at(&doc.text, cursor) else {
            return Vec::new();
        };
        self.ensure_index(&doc.path);

        // 光标落在参数值上：`callback="exec"` 跳方法，`Foo::class` 跳类。
        if let Some(arg) = arg {
            return match self.arg_target(doc, &file, &arg) {
                Some(location) => vec![location],
                None => Vec::new(),
            };
        }

        // 光标落在注解名上：跳到注解类（索引没收录时按 PSR-4 / vendor 布局兜底）。
        let Some(fqn) = php::resolve(&annotation.name, &file) else { return Vec::new() };
        let project = host::project_of(&doc.path);
        match self.class_location(project.as_ref(), &fqn) {
            Some(location) => vec![location],
            None => Vec::new(),
        }
    }

    fn code_actions(&mut self, doc: &Document, selection: Range) -> Vec<CodeAction> {
        let file = php::parse(&doc.text);
        self.ensure_index(&doc.path);
        if self.index.is_empty() {
            return Vec::new();
        }
        let mut actions = Vec::new();
        for annotation in php::all_doc_annotations(&doc.text) {
            let inner = range_at(&doc.text, annotation.start, annotation.end);
            if !touches(selection, inner) {
                continue;
            }
            let Some(fqn) = php::resolve(&annotation.name, &file) else { continue };
            let Some(class) = self.index.find(&fqn) else { continue };
            // 这个名字已经指向索引里的注解类，不需要修。
            if fqn.eq_ignore_ascii_case(&class.fqn) {
                continue;
            }
            let edits = quickfix_edits(&doc.text, &file, &annotation, &class.fqn);
            if edits.is_empty() {
                continue;
            }
            actions.push(CodeAction {
                title: format!("Import annotation '{}'", class.fqn),
                kind: Some("quickfix".to_string()),
                preferred: true,
                edits: vec![(doc.path.clone(), edits)],
                data: None,
            });
        }
        actions
    }
}

impl HoverProvider for PhpAnnotations {
    fn hover(&mut self, doc: &Document, at: Position) -> Option<Hover> {
        let cursor = offset(&doc.text, at)?;
        let file = php::parse(&doc.text);
        let (annotation, arg) = php::annotation_and_arg_at(&doc.text, cursor)?;
        self.ensure_index(&doc.path);

        // 参数值：显示它指向的方法 / 类。
        if let Some(arg) = arg {
            let key = arg.key.clone().unwrap_or_else(|| "argument".to_string());
            let mut markdown =
                format!("**PHP annotation** `@{}` — argument `{}` = `{}`", annotation.name, key, arg.value);
            match self.arg_target(&doc, &file, &arg) {
                Some(location) => markdown.push_str(&format!("\n\n→ `{}`", location.path)),
                None => markdown.push_str("\n\nNo definition found for this value."),
            }
            return Some(Hover::new(markdown));
        }

        let fqn = php::resolve(&annotation.name, &file)?;
        let Some(class) = self.index.find(&fqn) else {
            return Some(Hover::new(format!(
                "`@{fqn}`\n\nPHP annotation — no class with this name is indexed in the project."
            )));
        };
        let mut markdown = format!("**PHP annotation** `{}`\n\n{}", class.fqn, class.path);
        if !class.doc.is_empty() {
            markdown.push_str("\n\n---\n\n");
            markdown.push_str(&class.doc);
        }
        Some(Hover::new(markdown))
    }
}

impl DiagnosticsProvider for PhpAnnotations {
    fn diagnostics(&mut self, doc: &Document) -> Vec<Diagnostic> {
        let file = php::parse(&doc.text);
        self.ensure_index(&doc.path);
        // 项目里一个注解类都没有，说明不用注解，别刷警告。
        if self.index.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for annotation in php::all_doc_annotations(&doc.text) {
            let Some(fqn) = php::resolve(&annotation.name, &file) else { continue };
            if self.index.find(&fqn).is_some() {
                continue;
            }
            // 索引不收 vendor（IDE 的 find-files 会跳过忽略/排除文件），
            // 但 `read-file` 能读到，能定位到类就不该报未知注解。
            let project = host::project_of(&doc.path);
            if self.class_location(project.as_ref(), &fqn).is_some() {
                continue;
            }
            out.push(
                Diagnostic::new(
                    range_at(&doc.text, annotation.start, annotation.end),
                    Severity::Warning,
                    format!("Cannot resolve annotation `{}`", annotation.name),
                )
                .code("unknown-annotation"),
            );
        }
        out
    }
}

impl Plugin for PhpAnnotations {
    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "reindex" => {
                let editor = ctx.editor().ok_or("open a PHP file first")?;
                let path = editor.path();
                let project = host::project_of(&path).ok_or("the file is not in a project")?;
                self.index = build_index(&project);
                let message = format!(
                    "{} annotation classes in {} PHP files{}",
                    self.index.items.len(),
                    self.index.files,
                    if self.index.capped { " (file limit reached)" } else { "" }
                );
                host::notify(NotificationLevel::Info, "PHP Annotations", &message);
                Ok(Some(message))
            }
            other => Err(Error::NotFound(format!("command {other}"))),
        }
    }
}

register_plugin!(PhpAnnotations, providers, hover, diagnostics);

#[cfg(test)]
mod tests {
    use super::*;

    /// 复刻 `completion` 里的规则：选插入名字、决定是否附带 `use` 编辑，
    /// 然后按编辑器的顺序应用，得到「接受补全后」的文件文本。
    fn accept(text: &str, typed: &str, fqn: &str, typed_at: usize) -> String {
        let file = php::parse(text);
        let (insert_text, edit) = if typed.starts_with('\\') {
            (format!("\\{fqn}"), None)
        } else {
            let plan = php::plan_import(&file, fqn);
            let edit = if needs_import(&file, typed, fqn) {
                plan.statement.as_deref().map(|stmt| import_edit(text, &file, stmt))
            } else {
                None
            };
            (plan.insert_text, edit)
        };
        let mut out = text.to_string();
        if let Some(edit) = edit {
            let start = offset(&out, edit.range.start).expect("use 编辑起点");
            let end = offset(&out, edit.range.end).expect("use 编辑终点");
            out.replace_range(start..end, &edit.text);
        }
        // 导入区在 docblock 之前，先把偏移补上再替换已输入的名字。
        let shift = out.len() as isize - text.len() as isize;
        let start = (typed_at as isize + shift) as usize;
        out.replace_range(start..start + typed.len(), &insert_text);
        out
    }

    /// 按编辑器的顺序应用一批编辑：从后往前替换，前一处编辑不会打乱后一处的偏移。
    fn apply_edits(text: &str, mut edits: Vec<TextEdit>) -> String {
        let mut spans: Vec<(usize, usize, String)> = edits
            .drain(..)
            .map(|edit| {
                let start = offset(text, edit.range.start).expect("编辑起点");
                let end = offset(text, edit.range.end).expect("编辑终点");
                (start, end, edit.text)
            })
            .collect();
        spans.sort_by_key(|(start, _end, _text)| *start);
        let mut out = text.to_string();
        for (start, end, new_text) in spans.into_iter().rev() {
            out.replace_range(start..end, &new_text);
        }
        out
    }

    fn typed_at_of(text: &str, typed: &str) -> usize {
        text.find(&format!("@{typed}")).expect("docblock 里有待补全的注解") + 1
    }

    #[test]
    fn accepted_completion_avoids_duplicate_short_name() {
        let text = "<?php\n\ndeclare(strict_types=1);\n\nnamespace App\\Http;\n\nuse Vendor\\Http\\Route;\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(
            accepted.contains("use App\\Annotation\\Route as Route2;"),
            "短名 Route 已被占用，应生成不冲突的别名：\n{accepted}"
        );
        assert!(accepted.contains("/** @Route2 */"), "补全应写入别名：\n{accepted}");

        let uses = php::parse(&accepted).uses;
        let mut names: Vec<String> = uses.iter().map(|d| d.alias.to_ascii_lowercase()).collect();
        let total = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), total, "重复短名会让 PHP 报 name is already in use：\n{accepted}");
        assert_eq!(
            uses.iter().find(|d| d.alias == "Route2").map(|d| d.fqn.as_str()),
            Some("App\\Annotation\\Route")
        );
        assert_eq!(
            uses.iter().find(|d| d.alias == "Route").map(|d| d.fqn.as_str()),
            Some("Vendor\\Http\\Route"),
            "原有的 use 不能被改写：\n{accepted}"
        );
    }

    #[test]
    fn accepted_completion_reuses_existing_alias() {
        let text = "<?php\n\ndeclare(strict_types=1);\n\nnamespace App\\Http;\n\nuse App\\Annotation\\Route as AnnotationRoute;\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(accepted.contains("/** @AnnotationRoute */"), "应复用已有别名：\n{accepted}");
        assert_eq!(
            accepted.matches("App\\Annotation\\Route").count(),
            1,
            "已导入时不应再追加 use：\n{accepted}"
        );
    }

    #[test]
    fn accepted_completion_avoids_class_declared_in_same_file() {
        let text = "<?php\n\nnamespace App\\Http;\n\n/** @Ro */\nfinal class Route\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(accepted.contains("/** @Route2 */"), "本文件的 Route 类也算占用短名：\n{accepted}");
        assert!(accepted.contains("use App\\Annotation\\Route as Route2;"), "\n{accepted}");
    }

    #[test]
    fn accepted_completion_keeps_declare_first() {
        let text = "<?php\ndeclare(strict_types=1);\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(
            accepted.starts_with("<?php\ndeclare(strict_types=1);\nuse App\\Annotation\\Route;"),
            "declare 必须是脚本的第一条语句：\n{accepted}"
        );
        assert!(accepted.contains("/** @Route */"), "\n{accepted}");
    }

    #[test]
    fn accepted_completion_keeps_declare_first_behind_comment() {
        let text = "<?php\n// entry point\n\ndeclare(strict_types=1);\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(
            accepted.contains("declare(strict_types=1);\nuse App\\Annotation\\Route;"),
            "use 必须排在 declare 之后：\n{accepted}"
        );
        assert!(!accepted.contains("use App\\Annotation\\Route;\n// entry point"), "\n{accepted}");
    }

    #[test]
    fn accepted_completion_keeps_declare_first_when_it_spans_lines() {
        let text = "<?php\ndeclare(\n    strict_types = 1\n);\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(
            accepted.contains("declare(\n    strict_types = 1\n);\nuse App\\Annotation\\Route;"),
            "多行 declare 后面才允许出现 use：\n{accepted}"
        );
    }

    #[test]
    fn accepted_completion_keeps_declare_first_case_insensitively() {
        let text = "<?php\nDECLARE(strict_types=1);\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(
            accepted.contains("DECLARE(strict_types=1);\nuse App\\Annotation\\Route;"),
            "PHP 关键字不区分大小写，declare 仍要先写：\n{accepted}"
        );
    }

    #[test]
    fn accepted_completion_keeps_declare_first_with_tricky_value() {
        let text = "<?php\ndeclare(encoding = 'ISO-8859-1) gorilla');\n\n/** @Ro */\nfinal class Controller\n{\n}\n";
        let accepted = accept(text, "Ro", "App\\Annotation\\Route", typed_at_of(text, "Ro"));

        assert!(
            accepted.contains("'ISO-8859-1) gorilla');\nuse App\\Annotation\\Route;"),
            "括号扫描不能把字符串里的 ) 当结束：\n{accepted}"
        );
    }

    #[test]
    fn import_position_survives_every_declare_shape() {
        for text in [
            "<?php\ndeclare(strict_types=1);\n",
            "<?php\r\ndeclare(strict_types=1);\r\n",
            "<?php\n/* head */\ndeclare(strict_types=1);\n",
            "<?php\n# hash comment\ndeclare(strict_types=1);\n",
            "<?php\ndeclare(strict_types=1);\ndeclare(ticks=1);\n",
            "<?php\ndeclare(\n  strict_types = 1\n);\n",
            "<?php\nDeclare(strict_types=1);\n",
        ] {
            let file = php::parse(text);
            let head = text[..file.import_at.min(text.len())].trim_end();
            assert!(
                !head.to_ascii_lowercase().contains("declare") || head.ends_with(';'),
                "导入位置不能落在 declare 语句中间（{text:?} → {head:?}）"
            );
            assert!(
                head.matches('(').count() == head.matches(')').count(),
                "导入位置不能落在未闭合的 declare 括号里（{text:?} → {head:?}）"
            );
        }
    }

    #[test]
    fn method_docblock_does_not_mark_next_class_as_annotation() {
        let text = "<?php\n\nclass Base\n{\n    /** @Annotation */\n    public function boot()\n    {\n    }\n}\n\nclass Plain\n{\n}\n";
        let file = php::parse(text);
        let plain = file.classes.iter().find(|class| class.name == "Plain").expect("Plain 类");
        assert!(
            !plain.is_annotation,
            "方法上的 docblock 不能污染后面的类，否则索引里会多出假注解类"
        );
    }

    #[test]
    fn quickfix_writes_use_statement() {
        let text = "<?php\n\nnamespace App\\Http;\n\n/** @Route */\nfinal class Controller\n{\n}\n";
        let file = php::parse(text);
        let annotation = php::all_doc_annotations(text).pop().expect("注解");
        let edits = quickfix_edits(text, &file, &annotation, "App\\Annotation\\Route");
        let applied = apply_edits(text, edits);
        assert!(
            applied.contains("use App\\Annotation\\Route;"),
            "quick fix 必须写出完整 use 语句：\n{applied}"
        );
        assert!(applied.contains("/** @Route */"), "短名没被占用时不必别名：\n{applied}");
    }

    #[test]
    fn quickfix_renames_annotation_when_short_name_taken() {
        let text = "<?php\n\nnamespace App\\Http;\n\nuse Vendor\\Http\\Route;\n\n/** @Route */\nfinal class Controller\n{\n}\n";
        let file = php::parse(text);
        let annotation = php::all_doc_annotations(text).pop().expect("注解");
        let edits = quickfix_edits(text, &file, &annotation, "App\\Annotation\\Route");
        let applied = apply_edits(text, edits);
        assert!(
            applied.contains("use App\\Annotation\\Route as Route2;"),
            "短名被占用时要写别名 use：\n{applied}"
        );
        assert!(applied.contains("/** @Route2 */"), "注解名要跟着改成别名：\n{applied}");
    }

    #[test]
    fn quickfix_skips_same_namespace_annotation() {
        let text = "<?php\n\nnamespace App\\Annotation;\n\n/** @Route */\nfinal class Controller\n{\n}\n";
        let file = php::parse(text);
        let annotation = php::all_doc_annotations(text).pop().expect("注解");
        let edits = quickfix_edits(text, &file, &annotation, "App\\Annotation\\Route");
        assert!(edits.is_empty(), "同命名空间已经能解析，不该再动导入区");
    }
}
