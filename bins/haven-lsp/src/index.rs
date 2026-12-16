//! What the editor can ask about a position: the hover to show there, and
//! where the name there was defined.
//!
//! A check's [`Program`] borrows from the arena the check ran in, so it cannot
//! outlive that check. Instead, right after each check, [`build`] walks the
//! program once and records - for every name and expression in the files being
//! edited - the span it covers, the markdown to show for it, and for a name the
//! place it was defined. A request is then a lookup: the narrowest recorded span
//! under the cursor wins, so a name inside a larger expression answers for the
//! name, not the expression.
//!
//! A definition in a dependency points into the dependency's source on disk:
//! beside an installed artifact (`~/.vestry/std.hvmeta` has its sources in
//! `~/.vestry/src/std/`), or in the package an artifact was built from. See
//! [`Sources`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use haven_check::Program;
use haven_common::ast::{
    Binding, Expr, ExprNode, GenericParam, NameRef, Pattern, PatternNode, Span, Stmt, StmtNode,
    TopLevel, TopLevelNode, Type,
};
use haven_common::defs::DefId;
use haven_common::diag::{self, Files};
use lsp_types::{Position, Range, Url};

use crate::check::path_to_uri;

/// One recorded span: bytes `start..end` of a source file, what to show when
/// hovering it, and where the name there was defined.
#[derive(Debug, Clone)]
pub struct Entry {
    pub start: usize,
    pub end: usize,
    pub markdown: String,
    pub target: Option<Target>,
}

/// A place in a file on disk: a definition's name.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    pub range: Range,
}

/// Every recorded span of a check, by the canonical path of its file.
pub type Index = HashMap<PathBuf, Vec<Entry>>;

/// The entry for byte `offset` of `entries`' file: the narrowest one whose span
/// contains it and that `wanted` accepts. Of two equally narrow spans the
/// later-recorded wins, which is the more specific one (a name is recorded
/// after the expression around it).
fn narrowest(entries: &[Entry], offset: usize, wanted: impl Fn(&Entry) -> bool) -> Option<&Entry> {
    // `min_by_key` keeps the first of equal keys, so search newest first.
    entries.iter().rev()
        .filter(|e| wanted(e) && e.start <= offset && offset < e.end)
        .min_by_key(|e| e.end - e.start)
        .or_else(|| {
            // the cursor just past the last character of a name still means
            // that name, as it does everywhere else in an editor.
            entries.iter().rev()
                .filter(|e| wanted(e) && e.end == offset && e.start < offset)
                .min_by_key(|e| e.end - e.start)
        })
}

/// The hover at byte `offset`.
pub fn hover_at(entries: &[Entry], offset: usize) -> Option<&Entry> {
    narrowest(entries, offset, |_| true)
}

/// The definition of the name at byte `offset`.
pub fn definition_at(entries: &[Entry], offset: usize) -> Option<&Target> {
    narrowest(entries, offset, |e| e.target.is_some())?.target.as_ref()
}

/// Where the sources of the dependencies live on disk, found from where each
/// artifact was read.
pub struct Sources {
    /// Each dependency's artifact, by package name.
    artifacts: HashMap<String, PathBuf>,
}

impl Sources {
    pub fn new(artifacts: HashMap<String, PathBuf>) -> Self {
        Sources { artifacts }
    }

    /// The file on disk holding dependency module `key` (`std/vec.hv`), if
    /// there is one whose text is exactly `src` - the text the check saw, so
    /// every position in it is right. Looks beside the artifact first
    /// (`<dir>/src/<package>/<path>`, how `install.py` lays out std and core),
    /// then in the package an artifact under `<root>/.vestry/target/` was built
    /// from (`<root>/src/<path>`).
    pub fn locate(&self, key: &str, src: &str) -> Option<PathBuf> {
        let (package, rel) = key.split_once('/')?;
        let artifact = self.artifacts.get(package)?;
        let dir = artifact.parent()?;
        let mut candidates = vec![dir.join("src").join(package).join(rel)];
        if dir.file_name().is_some_and(|n| n == "target")
            && let Some(vestry) = dir.parent().filter(|d| d.file_name().is_some_and(|n| n == ".vestry"))
            && let Some(root) = vestry.parent()
        {
            candidates.push(root.join("src").join(rel));
        }
        let same = |text: &str| text.replace("\r\n", "\n") == src.replace("\r\n", "\n");
        candidates.into_iter()
            .find(|c| std::fs::read_to_string(c).is_ok_and(|text| same(&text)))
            .and_then(|c| std::fs::canonicalize(c).ok())
    }

    /// The directories holding installed library sources (`<dir>/src` beside
    /// an artifact). A file there is library code shown for reading, not a
    /// package being worked on.
    pub fn library_roots(&self) -> Vec<PathBuf> {
        self.artifacts.values()
            .filter_map(|a| std::fs::canonicalize(a.parent()?.join("src")).ok())
            .collect()
    }
}

/// Record the spans of every file of `program` that is a file on disk (the
/// package's own modules, not the dependencies' embedded sources).
pub fn build(program: &Program<'_>, files: &Files<'_>, sources: &Sources) -> Index {
    let mut b = Builder::new(program, files, sources);
    for item in &program.ast {
        b.top_level(item);
    }
    b.type_refs();
    b.out
}

struct Builder<'c, 'a> {
    p: &'c Program<'a>,
    files: &'c Files<'a>,
    sources: &'c Sources,
    /// Each file's place on disk, once looked up: dependency files are found
    /// by reading candidates, which is worth doing once per check.
    disk: RefCell<HashMap<u32, Option<PathBuf>>>,
    /// Top-level item by the symbol it is emitted under (`main$add`), which is
    /// how a global name and a method call refer to their target.
    by_symbol: HashMap<&'a str, &'c TopLevel<'a>>,
    by_def: HashMap<DefId, &'c TopLevel<'a>>,
    /// The type of each local binding (a `let`, or a match-arm binding) as its
    /// uses saw it, keyed by binding identity: a match-arm binding has no type
    /// recorded anywhere else.
    local_types: HashMap<usize, Type<'a>>,
    /// Where each local binding was declared, by binding identity.
    local_decls: HashMap<usize, Target>,
    /// The function being walked, for its parameters (`Binding::Param`).
    current_fn: Option<&'c TopLevel<'a>>,
    out: Index,
}

impl<'c, 'a> Builder<'c, 'a> {
    fn new(p: &'c Program<'a>, files: &'c Files<'a>, sources: &'c Sources) -> Self {
        let mut by_symbol = HashMap::new();
        let mut by_def = HashMap::new();
        for item in &p.ast {
            if let Some((name, def)) = item_name_def(&item.value) {
                by_symbol.insert(name, item);
                by_def.insert(def, item);
            }
        }
        let mut local_types = HashMap::new();
        for (node, binding) in &p.cx.resolved {
            if let (Binding::Local(id), Some(ty)) = (binding, p.cx.node_types.get(node)) {
                local_types.entry(*id).or_insert_with(|| ty.clone());
            }
        }
        Builder {
            p, files, sources, disk: RefCell::new(HashMap::new()),
            by_symbol, by_def, local_types,
            local_decls: HashMap::new(), current_fn: None, out: Index::new(),
        }
    }

    // ---- recording -------------------------------------------------------

    /// The file a span belongs to, if it is one of the package's files on disk.
    fn file_of(&self, span: &Span) -> Option<(PathBuf, &'a str)> {
        let key = self.files.key(span.file)?;
        if !Path::new(key).is_absolute() {
            return None;
        }
        Some((PathBuf::from(key), self.files.src(span.file)?))
    }

    fn source(&self, span: &Span) -> Option<&'a str> {
        self.files.src(span.file)
    }

    fn record(&mut self, span: Span, start: usize, end: usize, markdown: String) {
        self.record_to(span, start, end, markdown, None);
    }

    /// Record a span, with where the name there was defined.
    fn record_to(&mut self, span: Span, start: usize, end: usize, markdown: String,
        target: Option<Target>)
    {
        if start >= end {
            return;
        }
        let Some((path, src)) = self.file_of(&span) else { return };
        if end > src.len() {
            return;
        }
        self.out.entry(path).or_default().push(Entry { start, end, markdown, target });
    }

    fn record_span(&mut self, span: Span, markdown: String) {
        self.record(span, span.start, span.end, markdown);
    }

    // ---- definitions -----------------------------------------------------

    /// Where the file `span` is in lives on disk: the package's own file, or a
    /// dependency's source found through [`Sources`].
    fn disk_path(&self, span: &Span) -> Option<PathBuf> {
        if let Some(cached) = self.disk.borrow().get(&span.file.0) {
            return cached.clone();
        }
        let key = self.files.key(span.file)?;
        let found = if Path::new(key).is_absolute() {
            Some(PathBuf::from(key))
        } else {
            self.sources.locate(key, self.source(span)?)
        };
        self.disk.borrow_mut().insert(span.file.0, found.clone());
        found
    }

    /// The target for bytes `start..end` of `span`'s file.
    fn target(&self, span: &Span, start: usize, end: usize) -> Option<Target> {
        let src = self.source(span)?;
        let position = |byte: usize| {
            let (line, character) = diag::line_col(src, byte);
            Position { line: line as u32, character: character as u32 }
        };
        Some(Target {
            path: self.disk_path(span)?,
            range: Range { start: position(start), end: position(end) },
        })
    }

    /// Where definition `def` is named at its declaration.
    fn def_target(&self, def: DefId) -> Option<Target> {
        // an alias is not in the program any more (resolution expanded every
        // use and dropped it), but its definition still says where it was.
        let span = match self.by_def.get(&def) {
            Some(item) => item.span,
            None => self.p.defs.get(def).span,
        };
        let name = self.declared_name(def);
        let at = find_word(self.source(&span)?, span.start, span.end, name)?;
        self.target(&span, at, at + name.len())
    }

    /// Where struct field or enum variant `member` of `owner` is declared.
    fn member_target(&self, owner: DefId, member: &str) -> Option<Target> {
        let (span, at) = self.member_pos(owner, member)?;
        self.target(&span, at, at + member.len())
    }

    /// Where parameter `param` of the function being walked is declared.
    fn param_target(&self, param: &str) -> Option<Target> {
        let item = self.current_fn?;
        let TopLevelNode::Function { def, .. } = &item.value else { return None };
        let src = self.source(&item.span)?;
        let name_at = find_word(src, item.span.start, item.span.end, self.declared_name(*def))?;
        let open = src[name_at..item.span.end.min(src.len())].find('(')? + name_at;
        let at = find_word(src, open, item.span.end, param)?;
        self.target(&item.span, at, at + param.len())
    }

    /// "Go to" links to the definitions of the named types in `ty`, as a final
    /// markdown section, or nothing when it names none this program declares.
    fn type_links(&self, ty: &Type<'a>) -> String {
        let mut defs = Vec::new();
        named_defs(ty, &mut defs);
        let links: Vec<String> = defs.into_iter()
            .filter_map(|def| {
                let target = self.def_target(def)?;
                let mut uri: Url = path_to_uri(&target.path)?;
                // VS Code and others select `#L<line>,<column>` (1-based) on open.
                uri.set_fragment(Some(&format!("L{},{}",
                    target.range.start.line + 1, target.range.start.character + 1)));
                Some(format!("[{}]({})", self.p.defs.short_name(def), uri))
            })
            .collect();
        if links.is_empty() {
            String::new()
        } else {
            format!("\n\n---\n\nGo to {}", links.join(" | "))
        }
    }

    /// What closes the hover of a value of type `ty`: the facts about the type,
    /// then the links to where its named types are declared.
    fn value_footer(&self, ty: &Type<'a>) -> String {
        self.type_facts(ty) + &self.type_links(ty)
    }

    /// The notable traits `ty` implements and its size, alignment and whether
    /// it runs a destructor, as markdown sections. Facts that hang on a type
    /// parameter are left out: until it is bound there is nothing true to say.
    fn type_facts(&self, ty: &Type<'a>) -> String {
        let cx = &self.p.cx;
        let mut md = String::new();

        let traits = if mentions_param(ty) { Vec::new() } else { self.notable_traits(ty) };
        if !traits.is_empty() {
            md.push_str("\n\n---\n\nImplements ");
            md.push_str(&traits.iter().map(|t| format!("`{t}`")).collect::<Vec<_>>().join(", "));
        }

        let mut layout = Vec::new();
        if let Some((size, align)) = cx.layout_of(ty) {
            layout.push(if size < 10 { format!("size = {size}") } else { format!("size = {size} ({size:#x})") });
            layout.push(format!("align = {align:#x}"));
        }
        match cx.needs_drop(ty) {
            Some(true) => layout.push("needs Delete".to_string()),
            Some(false) => layout.push("no Delete".to_string()),
            None => {}
        }
        if !layout.is_empty() {
            md.push_str("\n\n---\n\n`");
            md.push_str(&layout.join(", "));
            md.push('`');
        }
        md
    }

    /// The traits worth naming on a hover, the way rust-analyzer names
    /// `Iterator`: the ones with associated types, which say what the value
    /// gives you (`Iterator<Item = char>`), not that it can be printed.
    fn notable_traits(&self, ty: &Type<'a>) -> Vec<String> {
        let cx = &self.p.cx;
        let mut found: Vec<String> = cx.traits.iter()
            .filter(|(def, t)| !t.assoc_types.is_empty() && cx.implements(ty, **def))
            .filter_map(|(def, t)| {
                let bound: Vec<(&str, Type<'a>)> = t.assoc_types.iter().map(|decl| {
                    let projection = Type::Projection {
                        base: Box::new(ty.clone()),
                        trait_: Some(*def),
                        assoc: decl.name,
                    };
                    (decl.name, cx.normalize_type(&projection).unwrap_or(projection))
                }).collect();
                // a conversion to the value's own type, like every iterator's
                // `IntoIterator<IntoIter = Self>`, tells the reader nothing.
                if bound.iter().all(|(_, b)| b == ty) {
                    return None;
                }
                let bindings = bound.iter()
                    .map(|(name, b)| format!("{} = {}", name, self.show(b)))
                    .collect::<Vec<_>>().join(", ");
                Some(format!("{}<{}>", self.p.defs.short_name(*def), bindings))
            })
            .collect();
        found.sort();
        found
    }

    /// Record `markdown` on the first whole-word occurrence of `word` in
    /// `span`'s text at or after byte `from`.
    fn record_word(&mut self, span: Span, from: usize, word: &str, markdown: String) {
        let Some(src) = self.source(&span) else { return };
        if let Some(at) = find_word(src, from, span.end, word) {
            self.record(span, at, at + word.len(), markdown);
        }
    }

    // ---- items -----------------------------------------------------------

    fn top_level(&mut self, item: &'c TopLevel<'a>) {
        // only the package's own files get hovers.
        if self.file_of(&item.span).is_none() {
            return;
        }
        match &item.value {
            TopLevelNode::Function { def, body, .. } => {
                self.record_word(item.span, item.span.start, self.declared_name(*def),
                    self.item_markdown(item));
                self.current_fn = Some(item);
                for s in body {
                    self.stmt(s);
                }
                self.current_fn = None;
            }
            TopLevelNode::Global { def, value, .. } => {
                self.record_word(item.span, item.span.start, self.declared_name(*def),
                    self.item_markdown(item));
                self.expr(value);
            }
            TopLevelNode::Extern { def, .. }
            | TopLevelNode::Struct { def, .. }
            | TopLevelNode::Enum { def, .. }
            | TopLevelNode::Alias { def, .. }
            | TopLevelNode::Trait { def, .. } => {
                self.record_word(item.span, item.span.start, self.declared_name(*def),
                    self.item_markdown(item));
            }
            TopLevelNode::Extend { .. } => {}
        }
    }

    /// Every type name written in the package's files - `String` in
    /// `x: String`, each of `Result` and `String` in `-> Result<f64, String>` -
    /// hovers as the type's declaration and goes to it.
    fn type_refs(&mut self) {
        for &(span, def) in self.p.defs.type_refs() {
            // `record_to` keeps only the package's own files.
            let markdown = match self.by_def.get(&def).copied() {
                Some(item) => self.item_markdown(item),
                // an alias, dropped from the program: show it as written.
                None => match self.source(&self.p.defs.get(def).span) {
                    Some(src) => {
                        let at = self.p.defs.get(def).span;
                        code(src.get(at.start..at.end).unwrap_or("").trim())
                    }
                    None => continue,
                },
            };
            let target = self.def_target(def);
            self.record_to(span, span.start, span.end, markdown, target);
        }
    }

    /// The name a definition is written with at its declaration: `get` for the
    /// method `P::get`, `add` for `add`.
    fn declared_name(&self, def: DefId) -> &'c str {
        let short = self.p.defs.short_name(def);
        short.rsplit("::").next().unwrap_or(short)
    }

    // ---- statements and expressions --------------------------------------

    fn stmt(&mut self, s: &Stmt<'a>) {
        match &s.value {
            StmtNode::Expr(e) => self.expr(e),
            StmtNode::Block(stmts) => stmts.iter().for_each(|s| self.stmt(s)),
            StmtNode::Declare { name, ty, value } => {
                let shown = ty.clone()
                    .or_else(|| self.p.cx.node_types.get(&value.id).cloned())
                    .or_else(|| self.local_types.get(&s.id).cloned());
                // the name sits between `let` and the value.
                let limit = value.span.start.min(s.span.end);
                let at = self.source(&s.span)
                    .and_then(|src| find_word(src, s.span.start + 3, limit, name));
                if let Some(at) = at
                    && let Some(target) = self.target(&s.span, at, at + name.len())
                {
                    self.local_decls.insert(s.id, target);
                }
                if let (Some(shown), Some(at)) = (shown, at) {
                    let md = code(&format!("let {}: {}", name, self.show(&shown)))
                        + &self.value_footer(&shown);
                    self.record(s.span, at, at + name.len(), md);
                }
                self.expr(value);
            }
            StmtNode::DeclarePat { pat, value, .. } => {
                self.pattern(pat, None);
                self.expr(value);
            }
            StmtNode::Assign { left, value } => {
                self.expr(left);
                self.expr(value);
            }
            StmtNode::If { condition, then_branch, else_branch } => {
                self.expr(condition);
                self.stmt(then_branch);
                if let Some(e) = else_branch {
                    self.stmt(e);
                }
            }
            StmtNode::While { condition, body } => {
                self.expr(condition);
                self.stmt(body);
            }
            StmtNode::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                // a `.Variant` pattern names a variant of the scrutinee's enum;
                // the typechecker records that only for expressions.
                let scrutinee_enum = self.p.cx.node_types.get(&scrutinee.id)
                    .and_then(|t| t.def())
                    .filter(|d| self.p.cx.enums.contains_key(d));
                for (pattern, body) in arms {
                    self.pattern(pattern, scrutinee_enum);
                    self.stmt(body);
                }
            }
            StmtNode::Return(Some(e)) => self.expr(e),
            StmtNode::Return(None) | StmtNode::Continue | StmtNode::Break => {}
        }
    }

    fn pattern(&mut self, p: &Pattern<'a>, scrutinee_enum: Option<DefId>) {
        match &p.value {
            PatternNode::Bind(name) => {
                if let Some(target) = self.target(&p.span, p.span.start, p.span.end) {
                    self.local_decls.insert(p.id, target);
                }
                if let Some(ty) = self.local_types.get(&p.id).or_else(|| self.p.cx.node_types.get(&p.id)) {
                    let md = code(&format!("let {}: {}", name, self.show(ty))) + &self.value_footer(ty);
                    self.record_span(p.span, md);
                }
            }
            PatternNode::Path(path) => self.variant_pattern(p, path, scrutinee_enum),
            PatternNode::Variant { path, fields } => {
                self.variant_pattern(p, path, scrutinee_enum);
                fields.iter().for_each(|f| self.pattern(f, None));
            }
            PatternNode::StructVariant { path, fields } => {
                self.variant_pattern(p, path, scrutinee_enum);
                fields.iter().for_each(|(_, f)| self.pattern(f, None));
            }
            PatternNode::Tuple(fields) => fields.iter().for_each(|f| self.pattern(f, None)),
            PatternNode::Wildcard | PatternNode::Int(_) => {}
        }
    }

    fn variant_pattern(&mut self, p: &Pattern<'a>, path: &NameRef<'a>, scrutinee_enum: Option<DefId>) {
        if let Some(enum_def) = self.enum_of(p.id, path).or(scrutinee_enum) {
            self.record_variant(p.span, enum_def, path.variant());
        }
    }

    fn expr(&mut self, e: &Expr<'a>) {
        match &e.value {
            ExprNode::Var(name) => self.var(e, name),
            ExprNode::Path(path) => self.path_expr(e, path),
            ExprNode::FnRef { name, .. } => self.path_expr(e, name),
            ExprNode::Access { base, field } => {
                self.expr(base);
                self.field(e, base, field);
            }
            ExprNode::Call { func, args, .. } => {
                self.type_of(e);
                match (&func.value, self.p.cx.method_calls.get(&e.id)) {
                    (ExprNode::Access { base, field }, Some(call)) => {
                        self.expr(base);
                        if let Some(item) = self.by_symbol.get(call.target).copied() {
                            let md = self.item_markdown(item);
                            let target = item_name_def(&item.value)
                                .and_then(|(_, def)| self.def_target(def));
                            self.record_field_name(func.span, field, md, target);
                        }
                    }
                    _ => self.expr(func),
                }
                args.iter().for_each(|a| self.expr(a));
            }
            ExprNode::Struct { name, fields, .. } => {
                self.type_of(e);
                if let Some(item) = self.by_def.get(&name.def).copied() {
                    let md = self.item_markdown(item);
                    let len = leading_path_len(self.source(&e.span).unwrap_or(""), e.span.start);
                    let target = self.def_target(name.def);
                    self.record_to(e.span, e.span.start, e.span.start + len, md, target);
                }
                fields.iter().for_each(|(_, v)| self.expr(v));
            }
            ExprNode::Slice(items) | ExprNode::Tuple(items) => {
                self.type_of(e);
                items.iter().for_each(|i| self.expr(i));
            }
            ExprNode::Repeat { value, .. } => {
                self.type_of(e);
                self.expr(value);
            }
            ExprNode::Index { slice, index } => {
                self.type_of(e);
                self.expr(slice);
                self.expr(index);
            }
            ExprNode::Unary { operand, .. } => {
                self.type_of(e);
                self.expr(operand);
            }
            ExprNode::Binary { left, right, .. } => {
                self.type_of(e);
                self.expr(left);
                self.expr(right);
            }
            ExprNode::Else { expr, binding, stmts, fallback, .. } => {
                self.type_of(e);
                self.expr(expr);
                if let Some(b) = binding {
                    if let Some(ty) = self.p.cx.node_types.get(&b.id) {
                        let md = code(&format!("{}: {}", b.value, self.show(ty)));
                        self.record_span(b.span, md);
                    }
                }
                for s in stmts { self.stmt(s); }
                if let Some(fb) = fallback { self.expr(fb); }
            }
            ExprNode::Bool(_) | ExprNode::Str(_)
            | ExprNode::Int8(_) | ExprNode::Int16(_) | ExprNode::Int32(_) | ExprNode::Int64(_)
            | ExprNode::Uint8(_) | ExprNode::Uint16(_) | ExprNode::Uint32(_) | ExprNode::Uint64(_)
            | ExprNode::Float32(_) | ExprNode::Float64(_)
            | ExprNode::IntLit(_) | ExprNode::FloatLit(_) => self.type_of(e),
        }
    }

    /// The type of an expression, shown when nothing more specific covers the
    /// cursor (an operator, a literal, the parentheses of a call).
    fn type_of(&mut self, e: &Expr<'a>) {
        if let Some(ty) = self.p.cx.node_types.get(&e.id) {
            let md = code(&self.show(ty));
            self.record_span(e.span, md);
        }
    }

    fn var(&mut self, e: &Expr<'a>, name: &'a str) {
        // compiler-made names (`$for_iter`) are not anything the user wrote.
        if !name.starts_with(|c: char| c.is_alphabetic() || c == '_') {
            return;
        }
        let (md, target) = match self.p.cx.resolved.get(&e.id) {
            Some(Binding::Local(id)) => (
                self.p.cx.node_types.get(&e.id).map(|ty|
                    code(&format!("let {}: {}", name, self.show(ty))) + &self.value_footer(ty)),
                self.local_decls.get(id).cloned(),
            ),
            Some(Binding::Param(param)) => {
                let declared = self.current_fn.and_then(|f| match &f.value {
                    TopLevelNode::Function { params, .. } =>
                        params.iter().find(|(n, _)| n == param).map(|(_, t)| t.clone()),
                    _ => None,
                });
                let ty = declared.or_else(|| self.p.cx.node_types.get(&e.id).cloned());
                (ty.map(|ty| code(&format!("{}: {}", param, self.show(&ty))) + &self.value_footer(&ty)),
                 self.param_target(param))
            }
            None => match self.by_symbol.get(name).copied() {
                Some(item) => {
                    let md = self.item_markdown(item);
                    let Some((_, def)) = item_name_def(&item.value) else { return };
                    let target = self.def_target(def);
                    // a type-qualified call (`Vec::<i32>::new(..)`) gives its
                    // callee the whole call's span: narrow it to the name.
                    let declared = self.declared_name(def);
                    if e.span.end - e.span.start > declared.len()
                        && let Some(src) = self.source(&e.span)
                        && let Some(at) = find_word(src, e.span.start, e.span.end, declared)
                    {
                        self.record_to(e.span, at, at + declared.len(), md, target);
                        // and the type it is called through, written first.
                        if let Some(owner) = self.owner_of(item)
                            && let Some((_, owner_def)) = item_name_def(&owner.value)
                        {
                            let owner_name = self.declared_name(owner_def);
                            if find_word(src, e.span.start, at, owner_name) == Some(e.span.start) {
                                let md = self.item_markdown(owner);
                                let target = self.def_target(owner_def);
                                self.record_to(e.span, e.span.start, e.span.start + owner_name.len(),
                                    md, target);
                            }
                        }
                        return;
                    }
                    (Some(md), target)
                }
                None => (self.p.cx.node_types.get(&e.id).map(|ty| code(&self.show(ty))), None),
            },
        };
        if let Some(md) = md {
            self.record_to(e.span, e.span.start, e.span.end, md, target);
        }
    }

    /// A path in expression position: an enum variant (`Shape::Circle`,
    /// `.Circle`), a global, or a generic function taken by value.
    fn path_expr(&mut self, e: &Expr<'a>, path: &NameRef<'a>) {
        if self.enum_of(e.id, path).is_some() {
            self.variant_ref(e.span, e.id, path);
        } else if let Some(item) = self.by_def.get(&path.def).copied() {
            let md = self.item_markdown(item);
            let target = self.def_target(path.def);
            self.record_to(e.span, e.span.start, e.span.end, md, target);
        } else {
            self.type_of(e);
        }
    }

    /// The enum a variant reference names: resolved, or - for the `.Variant`
    /// shorthand - inferred and recorded by the typechecker.
    fn enum_of(&self, id: usize, path: &NameRef<'a>) -> Option<DefId> {
        if let Some(def) = self.p.cx.variant_enums.get(&id) {
            return Some(*def);
        }
        (path.def.is_resolved() && self.p.cx.enums.contains_key(&path.def)).then_some(path.def)
    }

    fn variant_ref(&mut self, span: Span, id: usize, path: &NameRef<'a>) {
        if let Some(enum_def) = self.enum_of(id, path) {
            self.record_variant(span, enum_def, path.variant());
        }
    }

    /// Record the hover for variant `variant` of `enum_def` on the path written
    /// at the start of `span`.
    fn record_variant(&mut self, span: Span, enum_def: DefId, variant: &str) {
        let Some(src) = self.source(&span) else { return };
        let md = self.variant_markdown(enum_def, variant);
        let len = leading_path_len(src, span.start);
        let target = self.member_target(enum_def, variant);
        self.record_to(span, span.start, span.start + len, md, target);
    }

    /// A field read, `base.field`: hover on the field name.
    fn field(&mut self, e: &Expr<'a>, base: &Expr<'a>, field: &str) {
        let Some(ty) = self.p.cx.node_types.get(&e.id).cloned() else { return };
        let owner = self.p.cx.node_types.get(&base.id).and_then(|t| strip_pointers(t).def());
        let mut md = String::new();
        if let Some(owner) = owner {
            md.push_str(&code(self.p.defs.short_name(owner)));
            md.push('\n');
        }
        md.push_str(&code(&format!("{}: {}", field, self.show(&ty))));
        md.push_str(&self.type_facts(&ty));
        if let Some(docs) = owner.and_then(|o| self.member_docs(o, field)) {
            md.push_str("\n\n---\n\n");
            md.push_str(&docs);
        }
        md.push_str(&self.type_links(&ty));
        let target = owner.and_then(|o| self.member_target(o, field));
        self.record_field_name(e.span, field, md, target);
    }

    /// Record `md` on the trailing `field` of an access expression's span.
    fn record_field_name(&mut self, span: Span, field: &str, md: String, target: Option<Target>) {
        if span.end >= field.len() {
            self.record_to(span, span.end - field.len(), span.end, md, target);
        }
    }

    // ---- rendering -------------------------------------------------------

    /// A type as a reader writes it: `Vec<i32>`, `*Point`.
    fn show(&self, ty: &Type<'a>) -> String {
        match ty {
            Type::Named { def, args } => {
                let name = self.p.defs.short_name(*def);
                if args.is_empty() {
                    name.to_string()
                } else {
                    let args = args.iter().map(|a| match a {
                        haven_common::ast::GenericArg::Type(t) => self.show(t),
                        haven_common::ast::GenericArg::Const(c) => c.to_string(),
                    }).collect::<Vec<_>>().join(", ");
                    format!("{name}<{args}>")
                }
            }
            Type::Pointer(i) => format!("*{}", self.show(i)),
            Type::Slice(i) => format!("[{}]", self.show(i)),
            Type::Array(i, n) => format!("[{}; {}]", self.show(i), n),
            Type::Tuple(fields) =>
                format!("({})", fields.iter().map(|t| self.show(t)).collect::<Vec<_>>().join(", ")),
            Type::Simd(i, n) => format!("simd<{}, {}>", self.show(i), n),
            Type::Function { params, return_type, effects } => {
                let ps = params.iter().map(|p| self.show(p)).collect::<Vec<_>>().join(", ");
                let base = match &**return_type {
                    t if t.is_unit() => format!("fn({ps})"),
                    _ => format!("fn({ps}) -> {}", self.show(return_type)),
                };
                match effects {
                    Some(clause) => format!("{base} {clause}"),
                    None => base,
                }
            }
            Type::Projection { base, assoc, .. } => format!("{}::{}", self.show(base), assoc),
            other => other.to_string(),
        }
    }

    /// The hover for a top-level item: where it lives, its signature, its docs.
    fn item_markdown(&self, item: &TopLevel<'a>) -> String {
        let Some((_, def)) = item_name_def(&item.value) else { return String::new() };
        let mut md = String::new();
        md.push_str(&code(&self.qualifier(item, def)));
        md.push('\n');
        md.push_str(&code(&self.signature(item, def)));
        // a type's own hover measures it too, when it is not generic.
        if matches!(item.value, TopLevelNode::Struct { .. } | TopLevelNode::Enum { .. }) {
            md.push_str(&self.type_facts(&Type::Named { def, args: Vec::new() }));
        }
        if let Some(docs) = self.source(&item.span).and_then(|src| docs_above(src, item.span.start)) {
            md.push_str("\n\n---\n\n");
            md.push_str(&docs);
        }
        md
    }

    /// The line above a signature saying where the item lives: the type a
    /// method belongs to, else its module (`std/vec`), else the package.
    fn qualifier(&self, item: &TopLevel<'a>, def: DefId) -> String {
        let short = self.p.defs.short_name(def);
        if let Some((owner, _)) = short.rsplit_once("::") {
            return match self.owner_generics(item) {
                Some(params) if !params.is_empty() => format!("{owner}<{}>", params.join(", ")),
                _ => owner.to_string(),
            };
        }
        let key = &self.p.defs.module(self.p.defs.get(def).module).key;
        if Path::new(key).is_absolute() {
            self.p.package_name.clone()
        } else {
            let key = key.strip_suffix(".hv").unwrap_or(key);
            key.strip_suffix("/lib").unwrap_or(key).to_string()
        }
    }

    /// The generic parameter names of the type a method was declared on
    /// (`["T"]` for a method of `Vec<T>`), or `None` for anything that is not a
    /// method of a type this program declares. A method's own generics list
    /// starts with these, inherited from its `extend` block.
    fn owner_generics(&self, item: &TopLevel<'a>) -> Option<Vec<&'a str>> {
        let generics = match &self.owner_of(item)?.value {
            TopLevelNode::Struct { generics, .. } | TopLevelNode::Enum { generics, .. } => generics,
            _ => return None,
        };
        Some(generics.iter().map(|g| match g {
            GenericParam::Type { name, .. } | GenericParam::Const(name, _) => *name,
        }).collect())
    }

    /// The struct or enum a method was declared on, when this program declares
    /// it: a method is emitted as `<owner symbol>$<method>`.
    fn owner_of(&self, item: &TopLevel<'a>) -> Option<&'c TopLevel<'a>> {
        let TopLevelNode::Function { name, .. } = &item.value else { return None };
        let (owner_symbol, _) = name.rsplit_once('$')?;
        let owner = self.by_symbol.get(owner_symbol).copied()?;
        matches!(owner.value, TopLevelNode::Struct { .. } | TopLevelNode::Enum { .. }).then_some(owner)
    }

    fn signature(&self, item: &TopLevel<'a>, def: DefId) -> String {
        let name = self.declared_name(def);
        match &item.value {
            TopLevelNode::Function {
                is_pub, effect_clause, generics, where_bounds, params, return_type, ..
            } => {
                // the owner's parameters are shown on the line above.
                let inherited = self.owner_generics(item).unwrap_or_default();
                let own: Vec<GenericParam<'a>> = generics.iter()
                    .filter(|g| !matches!(g,
                        GenericParam::Type { name, .. } | GenericParam::Const(name, _)
                            if inherited.contains(name)))
                    .cloned()
                    .collect();
                let mut s = format!("{}fn {}{}({}){}",
                    pub_(*is_pub), name, self.generics(&own),
                    self.params(params), self.ret(return_type));
                if let Some(effects) = effect_clause {
                    s.push_str(&format!(" {}", effects.value));
                }
                if !where_bounds.is_empty() {
                    s.push_str(&format!("\nwhere {}", self.generic_list(where_bounds)));
                }
                s
            }
            TopLevelNode::Extern { is_pub, effect_clause, generics, params, return_type, .. } => {
                let mut s = format!("{}extern {}{}({}){}",
                    pub_(*is_pub), name, self.generics(generics),
                    self.params(params), self.ret(return_type));
                if let Some(effects) = effect_clause {
                    s.push_str(&format!(" {}", effects.value));
                }
                s
            }
            TopLevelNode::Struct { is_pub, generics, fields, .. } => {
                let mut s = format!("{}struct {}{}", pub_(*is_pub), name, self.generics(generics));
                if fields.is_empty() {
                    s.push_str(" {}");
                } else {
                    s.push_str(" {\n");
                    for (field, ty) in fields {
                        s.push_str(&format!("    {}: {},\n", field, self.show(ty)));
                    }
                    s.push('}');
                }
                s
            }
            TopLevelNode::Enum { is_pub, generics, variants, .. } => {
                let mut s = format!("{}enum {}{}", pub_(*is_pub), name, self.generics(generics));
                if variants.is_empty() {
                    s.push_str(" {}");
                } else {
                    s.push_str(" {\n");
                    for (variant, value, payload) in variants {
                        s.push_str(&format!("    {},\n", self.variant(variant, *value, payload)));
                    }
                    s.push('}');
                }
                s
            }
            TopLevelNode::Global { is_pub, ty, .. } =>
                format!("{}const {}: {}", pub_(*is_pub), name, self.show(ty)),
            TopLevelNode::Alias { is_pub, generics, ty, .. } =>
                format!("{}type {}{} = {}", pub_(*is_pub), name, self.generics(generics), self.show(ty)),
            TopLevelNode::Trait { is_pub, .. } => format!("{}trait {}", pub_(*is_pub), name),
            TopLevelNode::Extend { .. } => String::new(),
        }
    }

    fn variant(&self, name: &str, value: Option<i64>, payload: &[(&str, Type<'a>)]) -> String {
        // a tuple-like payload's fields are named by position (`0`, `1`, ...).
        let tuple_like = payload.iter().all(|(n, _)| n.parse::<usize>().is_ok());
        let mut s = name.to_string();
        if !payload.is_empty() {
            if tuple_like {
                let tys = payload.iter().map(|(_, t)| self.show(t)).collect::<Vec<_>>().join(", ");
                s.push_str(&format!("({tys})"));
            } else {
                let fs = payload.iter().map(|(n, t)| format!("{}: {}", n, self.show(t)))
                    .collect::<Vec<_>>().join(", ");
                s.push_str(&format!(" {{ {fs} }}"));
            }
        }
        if let Some(v) = value {
            s.push_str(&format!(" = {v}"));
        }
        s
    }

    fn variant_markdown(&self, enum_def: DefId, variant: &str) -> String {
        let enum_name = self.p.defs.short_name(enum_def);
        let mut md = code(enum_name);
        md.push('\n');
        let shown = match self.by_def.get(&enum_def).map(|i| &i.value) {
            Some(TopLevelNode::Enum { variants, .. }) => variants.iter()
                .find(|(n, ..)| *n == variant)
                .map(|(n, v, p)| self.variant(n, *v, p)),
            _ => None,
        };
        md.push_str(&code(&shown.unwrap_or_else(|| variant.to_string())));
        if let Some(docs) = self.member_docs(enum_def, variant) {
            md.push_str("\n\n---\n\n");
            md.push_str(&docs);
        }
        md
    }

    /// The `///` docs above a struct field or enum variant named `member`,
    /// found by reading the declaration's source.
    fn member_docs(&self, owner: DefId, member: &str) -> Option<String> {
        let (span, at) = self.member_pos(owner, member)?;
        docs_above(self.source(&span)?, at)
    }

    /// Where struct field or enum variant `member` is named in `owner`'s
    /// declaration: the declaration's span, and the byte the name starts at.
    fn member_pos(&self, owner: DefId, member: &str) -> Option<(Span, usize)> {
        let item = self.by_def.get(&owner)?;
        let src = self.source(&item.span)?;
        let body = src[item.span.start..item.span.end.min(src.len())].find('{')? + item.span.start;
        // the member's own line, not a mention of it in a comment.
        let mut from = body;
        loop {
            let at = find_word(src, from, item.span.end, member)?;
            let line_start = src[..at].rfind('\n').map_or(0, |i| i + 1);
            if !src[line_start..at].trim_start().starts_with("//") {
                return Some((item.span, at));
            }
            from = at + member.len();
        }
    }

    fn params(&self, params: &[(&str, Type<'a>)]) -> String {
        params.iter().map(|(name, ty)| match (*name, ty) {
            ("self", Type::Pointer(_)) => "*self".to_string(),
            ("self", _) => "self".to_string(),
            _ => format!("{}: {}", name, self.show(ty)),
        }).collect::<Vec<_>>().join(", ")
    }

    fn ret(&self, ty: &Type<'a>) -> String {
        match ty {
            t if t.is_unit() => String::new(),
            other => format!(" -> {}", self.show(other)),
        }
    }

    fn generics(&self, generics: &[GenericParam<'a>]) -> String {
        if generics.is_empty() {
            String::new()
        } else {
            format!("<{}>", self.generic_list(generics))
        }
    }

    fn generic_list(&self, generics: &[GenericParam<'a>]) -> String {
        generics.iter().map(|g| match g {
            GenericParam::Type { name, bounds } if bounds.is_empty() => name.to_string(),
            GenericParam::Type { name, bounds } => {
                let bs = bounds.iter().map(|b| self.bound(b)).collect::<Vec<_>>().join(" + ");
                format!("{name}: {bs}")
            }
            GenericParam::Const(name, ty) => format!("const {}: {}", name, self.show(ty)),
        }).collect::<Vec<_>>().join(", ")
    }

    fn bound(&self, bound: &NameRef<'a>) -> String {
        if bound.def.is_resolved() {
            self.p.defs.short_name(bound.def).to_string()
        } else {
            bound.path.to_string()
        }
    }
}

/// The emitted name and definition of a top-level item that has one.
fn item_name_def<'a>(item: &TopLevelNode<'a>) -> Option<(&'a str, DefId)> {
    match item {
        TopLevelNode::Function { name, def, .. }
        | TopLevelNode::Extern { name, def, .. }
        | TopLevelNode::Struct { name, def, .. }
        | TopLevelNode::Enum { name, def, .. }
        | TopLevelNode::Global { name, def, .. }
        | TopLevelNode::Alias { name, def, .. }
        | TopLevelNode::Trait { name, def, .. } => Some((name, *def)),
        TopLevelNode::Extend { .. } => None,
    }
}

/// Every named type in `ty`, outermost first, each once: `Vec<Point>` gives
/// `Vec` then `Point`.
fn named_defs(ty: &Type<'_>, out: &mut Vec<DefId>) {
    match ty {
        Type::Named { def, args } => {
            if !out.contains(def) {
                out.push(*def);
            }
            for arg in args {
                if let haven_common::ast::GenericArg::Type(t) = arg {
                    named_defs(t, out);
                }
            }
        }
        Type::Pointer(i) | Type::Slice(i) | Type::Array(i, _) | Type::Simd(i, _) => named_defs(i, out),
        Type::Tuple(items) => items.iter().for_each(|t| named_defs(t, out)),
        Type::Function { params, return_type, .. } => {
            params.iter().for_each(|t| named_defs(t, out));
            named_defs(return_type, out);
        }
        _ => {}
    }
}

/// Whether a type parameter appears anywhere in `ty`.
fn mentions_param(ty: &Type<'_>) -> bool {
    match ty {
        Type::Param(_) | Type::Projection { .. } => true,
        Type::Named { args, .. } => args.iter().any(|a| match a {
            haven_common::ast::GenericArg::Type(t) => mentions_param(t),
            haven_common::ast::GenericArg::Const(c) => matches!(c, haven_common::ast::ConstVal::Param(_)),
        }),
        Type::Pointer(i) | Type::Slice(i) | Type::Array(i, _) | Type::Simd(i, _) => mentions_param(i),
        Type::Tuple(items) => items.iter().any(mentions_param),
        Type::Function { params, return_type, .. } =>
            params.iter().any(mentions_param) || mentions_param(return_type),
        _ => false,
    }
}

fn strip_pointers<'t, 'a>(mut ty: &'t Type<'a>) -> &'t Type<'a> {
    while let Type::Pointer(inner) = ty {
        ty = inner;
    }
    ty
}

fn pub_(is_pub: bool) -> &'static str {
    if is_pub { "pub " } else { "" }
}

/// A fenced haven code block.
fn code(text: &str) -> String {
    format!("```haven\n{text}\n```")
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The first whole-word occurrence of `word` in `src[from..to]`.
fn find_word(src: &str, from: usize, to: usize, word: &str) -> Option<usize> {
    let to = to.min(src.len());
    if word.is_empty() || from >= to || !src.is_char_boundary(from) || !src.is_char_boundary(to) {
        return None;
    }
    let hay = &src[from..to];
    let mut search = 0;
    while let Some(i) = hay[search..].find(word) {
        let at = search + i;
        let before = hay[..at].chars().next_back();
        let after = hay[at + word.len()..].chars().next();
        if !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char) {
            return Some(from + at);
        }
        search = at + word.len();
    }
    None
}

/// The length of the path written at `start`: `Shape::Circle`, `.Circle`,
/// `geo::Point`. Stops at the first character that cannot be part of one.
fn leading_path_len(src: &str, start: usize) -> usize {
    let Some(rest) = src.get(start..) else { return 0 };
    let mut len = 0;
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if is_ident_char(c) || (c == '.' && i == 0) {
            len = i + c.len_utf8();
        } else if c == ':' && rest[i..].starts_with("::") {
            chars.next();
        } else {
            break;
        }
    }
    len
}

/// The `///` doc comment directly above the line holding byte `at`, with the
/// markers stripped. Attribute lines (`@inline`) between the comment and the
/// item are skipped over.
pub fn docs_above(src: &str, at: usize) -> Option<String> {
    let at = at.min(src.len());
    let line_start = src[..at].rfind('\n').map_or(0, |i| i + 1);
    let mut lines = Vec::new();
    for line in src[..line_start].lines().rev() {
        let t = line.trim_start();
        if let Some(doc) = t.strip_prefix("///").filter(|_| !t.starts_with("////")) {
            lines.push(doc.strip_prefix(' ').unwrap_or(doc).trim_end());
        } else if t.starts_with('@') && lines.is_empty() {
            continue;
        } else {
            break;
        }
    }
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use bumpalo::Bump;
    use haven_check::CheckInput;
    use haven_common::target::TargetSpec;
    use haven_front::module::{self, PreludeSource};

    const PROGRAM: &str = r#"/// A point.
struct P {
    /// The x coordinate.
    x: i32,
}

extend P {
    /// Get x.
    fn get(*self) -> i32 = self.x
}

enum Shape {
    /// Round.
    Circle(i32),
    Square,
}

/// Adds two numbers.
///
/// Wraps on overflow.
fn add(a: i32, b: i32) -> i32 = a + b

fn area(s: Shape) -> i32 {
    match s {
        .Circle(radius) -> { return radius * 3; }
        .Square -> { return 1; }
    }
}

struct B<T> { v: T }

extend B<T> {
    fn make(v: T) -> B<T> = B::<T> { v }
    fn pick<U>(*self, other: U) -> U = other
}

fn main() -> i32 {
    let b = B::<i32>::make(5);
    let small = b.pick::<u8>(7u8);
    let p = P { x: 1 };
    let total = add(p.get(), p.x);
    let s = Shape::Circle(2);
    return total + area(s);
}
"#;

    /// Check `PROGRAM` freestanding and return its entries, with the path the
    /// program was checked at.
    fn entries() -> (Vec<Entry>, PathBuf) {
        entries_of(PROGRAM, false)
    }

    /// The index of `program`'s one file, checked with no prelude, or as the
    /// package that provides its own (so it may declare lang items).
    fn entries_of(program: &str, own_prelude: bool) -> (Vec<Entry>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("main.hv");
        std::fs::write(&entry, program).unwrap();
        let entry = std::fs::canonicalize(&entry).unwrap();
        let arena = Bump::new();
        let target = TargetSpec::host().unwrap();
        let (deps, direct) = (HashMap::new(), HashSet::new());
        let checked = haven_check::check(&CheckInput {
            entry: &entry,
            package: own_prelude.then_some("main"),
            prelude: if own_prelude { PreludeSource::Package("main") } else { PreludeSource::None },
            deps: &deps,
            direct_deps: &direct,
            default_std: None,
            target: &target,
            read: &module::read_from_disk,
        }, &arena);
        assert!(checked.diags.is_empty(), "{:?}",
            checked.diags.iter().map(|d| &d.msg).collect::<Vec<_>>());
        let sources = Sources::new(HashMap::new());
        let mut index = build(checked.program.as_ref().unwrap(), &checked.files, &sources);
        (index.remove(&entry).expect("the entry file has entries"), entry)
    }

    /// The byte offset of the `nth` occurrence of `needle` in `PROGRAM`, plus `skip`.
    fn offset(needle: &str, nth: usize, skip: usize) -> usize {
        PROGRAM.match_indices(needle).nth(nth)
            .unwrap_or_else(|| panic!("no occurrence {nth} of {needle:?}")).0 + skip
    }

    /// The hover at the `nth` occurrence of `needle`, `skip` bytes into it.
    fn hover(entries: &[Entry], needle: &str, nth: usize, skip: usize) -> String {
        hover_at(entries, offset(needle, nth, skip)).map(|e| e.markdown.clone())
            .unwrap_or_else(|| panic!("no hover at {needle:?}"))
    }

    /// The definition range for the name at `needle`, as `(needle, nth)` of
    /// where it starts and its length in bytes, for comparing.
    fn definition(entries: &[Entry], needle: &str, nth: usize, skip: usize) -> Range {
        definition_at(entries, offset(needle, nth, skip))
            .unwrap_or_else(|| panic!("no definition at {needle:?}")).range
    }

    /// The range of `len` bytes at the `nth` occurrence of `needle`.
    fn range_of(needle: &str, nth: usize, len: usize) -> Range {
        let start = offset(needle, nth, 0);
        let position = |byte| {
            let (line, character) = diag::line_col(PROGRAM, byte);
            Position { line: line as u32, character: character as u32 }
        };
        Range { start: position(start), end: position(start + len) }
    }

    /// The facts line of an `i32`, and of anything else that is 4 plain bytes.
    const I32: &str = "\n\n---\n\n`size = 4, align = 0x4, no Delete`";

    #[test]
    fn hovers_show_types_signatures_and_docs() {
        let (e, _) = entries();

        // a local, at its declaration and at a use.
        assert_eq!(hover(&e, "total", 0, 1), code("let total: i32") + I32);
        assert_eq!(hover(&e, "total", 1, 1), code("let total: i32") + I32);
        // a named type links to its definition.
        let p = hover(&e, "p = P", 0, 0);
        assert!(p.starts_with(&format!("{}{I32}\n\n---\n\nGo to [P](file:///", code("let p: P"))), "{p}");
        assert!(p.ends_with("main.hv#L2,8)"), "{p}");
        // a parameter.
        assert_eq!(hover(&e, "a + b", 0, 0), code("a: i32") + I32);

        // a function: where it is, its signature, then its docs.
        let add = hover(&e, "add(p", 0, 1);
        assert!(add.starts_with(&format!("{}
{}", code("main"),
            code("fn add(a: i32, b: i32) -> i32"))), "{add}");
        assert!(add.ends_with("---

Adds two numbers.

Wraps on overflow."), "{add}");
        // the same at its declaration.
        assert_eq!(hover(&e, "fn add", 0, 4), add);

        // a method call names the type it belongs to.
        let get = hover(&e, "get()", 0, 1);
        assert_eq!(get, format!("{}
{}

---

Get x.", code("P"), code("fn get(*self) -> i32")));

        // a field read, with the field's own docs.
        let x = hover(&e, "p.x", 0, 2);
        assert_eq!(x, format!("{}
{}{I32}

---

The x coordinate.", code("P"), code("x: i32")));

        // a struct literal's name shows the struct.
        let p = hover(&e, "P { x: 1 }", 0, 0);
        assert!(p.contains("struct P {
    x: i32,
}"), "{p}");
        assert!(p.ends_with("---

A point."), "{p}");

        // enum variants, spelled out and as `.Variant`, in expressions and patterns.
        let circle = format!("{}
{}

---

Round.", code("Shape"), code("Circle(i32)"));
        assert_eq!(hover(&e, "Shape::Circle(2)", 0, 8), circle);
        assert_eq!(hover(&e, ".Circle(radius)", 0, 2), circle);
        assert_eq!(hover(&e, ".Square", 0, 2), format!("{}
{}", code("Shape"), code("Square")));

        // a binding made by a match arm.
        assert_eq!(hover(&e, "radius * 3", 0, 0), code("let radius: i32") + I32);

        // a generic type's method: the owner's parameters go on the first line,
        // and an associated call names the method, not the whole call.
        assert_eq!(hover(&e, "make(5)", 0, 1),
            format!("{}\n{}", code("B<T>"), code("fn make(v: T) -> B<T>")));
        assert_eq!(hover(&e, "pick::<u8>", 0, 1),
            format!("{}\n{}", code("B<T>"), code("fn pick<U>(*self, other: U) -> U")));

        // anything else shows its type: a literal, an operator.
        assert_eq!(hover(&e, "radius * 3", 0, 9), code("i32"));
        assert_eq!(hover(&e, "total + area", 0, 6), code("i32"));
    }

    /// A body whose inference fails still gets an index: the types it left
    /// undecided are unknown to the hover's layout queries, not a panic that
    /// would replace the real error in the editor.
    #[test]
    fn a_failed_inference_still_indexes() {
        const SRC: &str = "enum Either<T, U> { Left(T), Right(U) }
                           fn main() -> i32 {
    let x = Either::Left(42)
    return 0
}
";
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("main.hv");
        std::fs::write(&entry, SRC).unwrap();
        let entry = std::fs::canonicalize(&entry).unwrap();
        let arena = Bump::new();
        let target = TargetSpec::host().unwrap();
        let (deps, direct) = (HashMap::new(), HashSet::new());
        let checked = haven_check::check(&CheckInput {
            entry: &entry,
            package: None,
            prelude: PreludeSource::None,
            deps: &deps,
            direct_deps: &direct,
            default_std: None,
            target: &target,
            read: &module::read_from_disk,
        }, &arena);
        assert!(checked.diags.iter().any(|d| d.msg.contains("cannot infer type argument `U`")),
            "{:?}", checked.diags.iter().map(|d| &d.msg).collect::<Vec<_>>());
        let sources = Sources::new(HashMap::new());
        let mut index = build(checked.program.as_ref().unwrap(), &checked.files, &sources);
        let entries = index.remove(&entry).expect("the entry file has entries");
        let at = SRC.find("x = ").unwrap();
        let x = hover_at(&entries, at).map(|e| e.markdown.clone()).expect("a hover on `x`");
        assert!(x.contains("Either<i32, _>"), "{x}");
    }

    #[test]
    fn docs_are_the_comment_block_directly_above() {
        let src = "// not docs\n\n/// First line.\n///   indented\n@inline\nfn f() {}\n";
        let at = src.find("fn f").unwrap();
        assert_eq!(docs_above(src, at).as_deref(), Some("First line.\n  indented"));
        let src = "/// Detached.\n\nfn g() {}\n";
        assert_eq!(docs_above(src, src.find("fn g").unwrap()), None);
    }

    #[test]
    fn words_match_whole_identifiers_only() {
        let src = "let counter = count;";
        assert_eq!(find_word(src, 0, src.len(), "count"), Some(14));
        assert_eq!(find_word(src, 0, src.len(), "counter"), Some(4));
    }

    #[test]
    fn a_leading_path_stops_at_the_payload() {
        let src = "x = Shape::Circle(1.0)";
        assert_eq!(leading_path_len(src, 4), "Shape::Circle".len());
        let src = ".Some(3)";
        assert_eq!(leading_path_len(src, 0), ".Some".len());
    }

    /// Size, alignment, destructors and notable traits, generic types included
    /// once their arguments are known.
    #[test]
    fn hovers_measure_types_and_name_their_traits() {
        const FACTS: &str = r#"@!prelude

@lang(delete)
trait Delete {
    fn delete(*self);
}

enum Opt<T> {
    Some(T),
    None,
}

trait Iterator {
    type Item;
    fn next(*self) -> Opt<Self::Item>;
}

struct Res {
    fd: i32,
}

extend Res: Delete {
    fn delete(*self) {}
}

struct Pair<T> {
    a: T,
    b: u8,
}

struct Count {
    n: i64,
}

extend Count: Iterator {
    type Item = i64;
    fn next(*self) -> Opt<i64> = Opt::None
}

fn main() -> i32 {
    let r = Res { fd: 1 };
    let pair = Pair::<i64> { a: 1, b: 2 };
    let held = Pair::<Res> { a: Res { fd: 2 }, b: 3 };
    let o: Opt<i64> = Opt::Some(5);
    let c = Count { n: 0 };
    return 0;
}
"#;
        let (e, _) = entries_of(FACTS, true);
        let at = |needle: &str| {
            let offset = FACTS.find(needle).unwrap_or_else(|| panic!("no {needle:?}")) + 4;
            let md = hover_at(&e, offset).unwrap_or_else(|| panic!("no hover at {needle:?}")).markdown.clone();
            // the facts sit between the type and the links.
            md.split("\n\n---\n\nGo to").next().unwrap().to_string()
        };

        assert_eq!(at("let r ="), code("let r: Res") + "\n\n---\n\n`size = 4, align = 0x4, needs Delete`");
        assert_eq!(at("let pair ="),
            code("let pair: Pair<i64>") + "\n\n---\n\n`size = 16 (0x10), align = 0x8, no Delete`");
        // a destructor is needed by whatever holds a value that has one.
        assert_eq!(at("let held ="),
            code("let held: Pair<Res>") + "\n\n---\n\n`size = 8, align = 0x4, needs Delete`");
        // an `i32` tag, then the payload aligned for its `i64`.
        assert_eq!(at("let o:"),
            code("let o: Opt<i64>") + "\n\n---\n\n`size = 16 (0x10), align = 0x8, no Delete`");
        assert_eq!(at("let c ="), code("let c: Count")
            + "\n\n---\n\nImplements `Iterator<Item = i64>`\n\n---\n\n`size = 8, align = 0x8, no Delete`");

        // a type's own hover measures it, unless it is generic.
        assert!(at("ct Res").ends_with("\n\n---\n\n`size = 4, align = 0x4, needs Delete`"), "{}", at("ct Res"));
        assert!(!at("ct Pair").contains("size ="), "{}", at("ct Pair"));
    }

    #[test]
    fn the_narrowest_span_wins() {
        let entries = vec![
            Entry { start: 0, end: 10, markdown: "outer".into(), target: None },
            Entry { start: 2, end: 5, markdown: "inner".into(), target: None },
        ];
        assert_eq!(hover_at(&entries, 3).unwrap().markdown, "inner");
        assert_eq!(hover_at(&entries, 7).unwrap().markdown, "outer");
        assert_eq!(hover_at(&entries, 10).unwrap().markdown, "outer");
        assert!(hover_at(&entries, 11).is_none());
    }

    #[test]
    fn definitions_point_at_where_each_name_is_declared() {
        let (e, path) = entries();
        let target = definition_at(&e, offset("add(p", 0, 1)).unwrap();
        assert_eq!(target.path, path);

        // a local, a parameter, a match-arm binding.
        assert_eq!(definition(&e, "total + area", 0, 1), range_of("total =", 0, 5));
        assert_eq!(definition(&e, "a + b", 0, 0), range_of("a: i32, b", 0, 1));
        assert_eq!(definition(&e, "radius * 3", 0, 0), range_of("radius) ->", 0, 6));
        // a function, a method, a type-qualified associated call.
        assert_eq!(definition(&e, "add(p", 0, 1), range_of("add(a:", 0, 3));
        assert_eq!(definition(&e, "get()", 0, 1), range_of("get(*self)", 0, 3));
        assert_eq!(definition(&e, "make(5)", 0, 1), range_of("make(v:", 0, 4));
        // ...and the type it is called through.
        assert_eq!(definition(&e, "B::<i32>::make", 0, 0), range_of("B<T> { v: T }", 0, 1));
        assert!(hover(&e, "B::<i32>::make", 0, 0).contains("struct B<T> {"));
        // a field, a struct, enum variants spelled out and as `.Variant`.
        assert_eq!(definition(&e, "p.x", 0, 2), range_of("x: i32,", 0, 1));
        assert_eq!(definition(&e, "P { x: 1 }", 0, 0), range_of("P {\n", 0, 1));
        assert_eq!(definition(&e, "Shape::Circle(2)", 0, 8), range_of("Circle(i32)", 0, 6));
        assert_eq!(definition(&e, ".Square ->", 0, 2), range_of("Square,", 0, 6));

        // an operator or a literal has nothing to go to, even inside a call.
        assert!(definition_at(&e, offset("radius * 3", 0, 7)).is_none());
    }

    /// A type name written in a type - a parameter's, a return type, a nested
    /// generic argument, a `let` annotation, a field, an alias's body - goes to
    /// the type's declaration and hovers as it.
    #[test]
    fn type_names_in_annotations_go_to_their_declarations() {
        const TYPES: &str = "struct P { x: i32 }

enum E<T> { A(T), B }

type Ps = E<P>

struct Holder { p: P, e: E<P> }

fn take(p: P, e: E<P>) -> E<P> { return e }

fn alias(v: Ps) -> Ps { return v }

fn main() -> i32 {
    let q: P = P { x: 1 }
    let h: Holder = Holder { p: q, e: E::B }
    return 0
}
";
        let (e, _) = entries_of(TYPES, false);
        let at = |needle: &str, nth: usize| TYPES.match_indices(needle).nth(nth)
            .unwrap_or_else(|| panic!("no occurrence {nth} of {needle:?}")).0;
        let goes_to = |needle: &str, nth: usize, skip: usize| definition_at(&e, at(needle, nth) + skip)
            .unwrap_or_else(|| panic!("no definition at {needle:?} #{nth}")).range.start;
        let decl = |needle: &str, skip: usize| {
            let b = at(needle, 0) + skip;
            let (line, character) = diag::line_col(TYPES, b);
            Position { line: line as u32, character: character as u32 }
        };
        let p = decl("struct P", 7);
        let en = decl("enum E", 5);

        // a parameter's type, and both halves of a generic one.
        assert_eq!(goes_to("p: P,", 0, 3), p);
        assert_eq!(goes_to("e: E<P>)", 0, 3), en);
        assert_eq!(goes_to("e: E<P>)", 0, 5), p);
        // the return type.
        assert_eq!(goes_to("-> E<P>", 0, 3), en);
        assert_eq!(goes_to("-> E<P>", 0, 5), p);
        // a field's type, and an alias's body.
        assert_eq!(goes_to("p: P, e", 0, 3), p);
        assert_eq!(goes_to("type Ps = E<P>", 0, 10), en);
        // an alias goes to the alias, not to what it expands to.
        assert_eq!(goes_to("v: Ps", 0, 3), decl("type Ps", 5));
        // a `let` annotation.
        assert_eq!(goes_to("q: P", 0, 3), p);
        assert_eq!(goes_to("h: Holder", 0, 3), decl("struct Holder", 7));

        // the hover is the type's own.
        let md = hover_at(&e, at("q: P", 0) + 3).unwrap().markdown.clone();
        assert!(md.contains("struct P {"), "{md}");
        // a scalar names no declaration.
        assert!(definition_at(&e, at("x: i32", 0) + 3).is_none());
    }

    #[test]
    fn dependency_sources_are_found_beside_the_artifact_or_in_its_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // installed: `<dir>/std.hvmeta` with `<dir>/src/std/...`.
        std::fs::create_dir_all(root.join("sysroot/src/std")).unwrap();
        std::fs::write(root.join("sysroot/src/std/vec.hv"), "fn v() {}\n").unwrap();
        // a vestry package: `<pkg>/.vestry/target/geo.hvmeta` with `<pkg>/src/...`.
        std::fs::create_dir_all(root.join("geo/.vestry/target")).unwrap();
        std::fs::create_dir_all(root.join("geo/src")).unwrap();
        std::fs::write(root.join("geo/src/point.hv"), "struct Point {}\r\n").unwrap();

        let sources = Sources::new(HashMap::from([
            ("std".to_string(), root.join("sysroot/std.hvmeta")),
            ("geo".to_string(), root.join("geo/.vestry/target/geo.hvmeta")),
        ]));
        let canon = |p: &str| std::fs::canonicalize(root.join(p)).unwrap();
        assert_eq!(sources.locate("std/vec.hv", "fn v() {}\n"), Some(canon("sysroot/src/std/vec.hv")));
        // line endings may differ; nothing else may.
        assert_eq!(sources.locate("geo/point.hv", "struct Point {}\n"), Some(canon("geo/src/point.hv")));
        assert_eq!(sources.locate("std/vec.hv", "fn changed() {}\n"), None);
        assert_eq!(sources.locate("std/missing.hv", ""), None);
        assert_eq!(sources.locate("other/x.hv", ""), None);
        assert_eq!(sources.library_roots(), vec![canon("sysroot/src")]);
    }
}

