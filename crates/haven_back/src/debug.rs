//! LLVM debug-info metadata builder (`!DICompileUnit`, `!DIFile`,
//! `!DISubprogram`, `!DILocation`) for DWARF and CodeView targets.
//!
//! Emits `LineTablesOnly` metadata so profilers (`perf`, Instruments, Tracy,
//! VTune) and native debuggers (`gdb`, `lldb`, WinDbg, Visual Studio, DAW
//! hosts) get function names, source file/line/column mappings, and inlined
//! call stacks without requiring full local-variable or type graphs.

use std::collections::HashMap;
use std::path::Path;

use haven_common::ast::{FileId, Span};
use haven_common::diag::Files;
use haven_common::target::{Environment, OperatingSystem, TargetSpec};

/// Options that enable debug-info emission in [`crate::llvm::emit_with_options`].
pub struct DebugOptions<'f, 's> {
    pub files: &'f Files<'s>,
    /// Producer string recorded in `!DICompileUnit` (e.g. `"havenc 0.1.0"`).
    pub producer: &'f str,
    /// Primary entry file for `!DICompileUnit(file: ...)`.
    pub entry_file: FileId,
    /// Recorded in `!DICompileUnit(isOptimized: ...)`.
    pub optimized: bool,
}

/// Which debug-info format LLVM should emit for `target`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugFormat {
    Dwarf,
    CodeView,
}

impl DebugFormat {
    /// Windows MSVC targets emit CodeView (linked into a `.pdb` by `lld-link` /
    /// `link.exe`); Linux, macOS, and Windows GNU/MinGW emit DWARF.
    pub fn for_target(target: TargetSpec) -> Self {
        if target.operating_system == OperatingSystem::Windows
            && target.environment == Environment::Msvc
        {
            Self::CodeView
        } else {
            Self::Dwarf
        }
    }
}

/// Fast byte-offset to 1-based `(line, column)` index for one source file.
struct LineIndex {
    line_starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    fn new(src: &str) -> Self {
        let mut line_starts = vec![0];
        for (i, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Self {
            line_starts,
            len: src.len(),
        }
    }

    /// 1-based `(line, column)` for a byte offset.
    fn line_col(&self, byte: usize) -> (u32, u32) {
        let byte = byte.min(self.len);
        let idx = self.line_starts.partition_point(|&s| s <= byte).saturating_sub(1);
        let line = (idx + 1) as u32;
        let col = (byte - self.line_starts[idx] + 1) as u32;
        (line, col)
    }
}

/// Escape a string for an LLVM IR metadata string literal (`"..."`).
/// Printable ASCII except `"` and `\` passes through; everything else is
/// `\XX`-escaped so Windows paths, quotes, and UTF-8 bytes are always valid IR.
fn escape_md_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b == b'"' || b == b'\\' || !(0x20..=0x7e).contains(&b) {
            out.push_str(&format!("\\{:02X}", b));
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Split a registered file key into `(filename, directory)` for `!DIFile`.
/// Strips Windows' `\\?\` verbatim prefix that `fs::canonicalize` produces so
/// debuggers and PDB consumers see normal paths.
fn split_file_path(raw: &str) -> (&str, &str) {
    let cleaned = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\"))
        .unwrap_or(raw);
    let path = Path::new(cleaned);
    match (path.file_name().and_then(|n| n.to_str()), path.parent().and_then(|p| p.to_str())) {
        (Some(name), Some(dir)) if !dir.is_empty() => (name, dir),
        _ => (cleaned, "."),
    }
}

/// Active subprogram state while emitting one function body.
#[derive(Clone, Copy, Debug)]
pub struct ActiveSubprogram {
    pub sp_id: usize,
    pub file_id: FileId,
    /// `!DILocation(line: 0, scope: !sp)` used for compiler-generated glue
    /// (ABI preamble, hoisted scratch allocas) and unknown spans so every
    /// instruction in a `!dbg` function can carry a verifier-valid location.
    pub synthetic_loc: usize,
}

/// Accumulates LLVM debug metadata nodes during module emission and renders
/// the trailing `!llvm.dbg.cu`, `!llvm.module.flags`, and `!N = ...` section.
pub struct DebugEmitter<'f, 's> {
    files: &'f Files<'s>,
    format: DebugFormat,
    entry_file: FileId,
    cu_id: usize,
    subroutine_ty_id: usize,
    /// Ordered metadata node definitions: index `i` is emitted as `!{i} = ...`.
    nodes: Vec<String>,
    /// `FileId` -> `!DIFile` metadata id.
    file_nodes: HashMap<FileId, usize>,
    /// `FileId` -> precomputed line index (built lazily on first lookup).
    line_indices: HashMap<FileId, LineIndex>,
    /// `(sp_id, FileId)` -> `!DILexicalBlockFile` metadata id for cross-file spans.
    lexical_files: HashMap<(usize, FileId), usize>,
    /// `(line, col, scope_id)` -> `!DILocation` metadata id.
    loc_cache: HashMap<(u32, u32, usize), usize>,
}

impl<'f, 's> DebugEmitter<'f, 's> {
    pub fn new(target: TargetSpec, opts: &DebugOptions<'f, 's>) -> Self {
        let format = DebugFormat::for_target(target);
        let mut emitter = Self {
            files: opts.files,
            format,
            entry_file: opts.entry_file,
            cu_id: 0,
            subroutine_ty_id: 0,
            nodes: Vec::new(),
            file_nodes: HashMap::new(),
            line_indices: HashMap::new(),
            lexical_files: HashMap::new(),
            loc_cache: HashMap::new(),
        };

        let cu_file = emitter.di_file(opts.entry_file);
        let is_opt = if opts.optimized { "true" } else { "false" };
        let producer = escape_md_str(opts.producer);
        // FullDebug emits DW_TAG_subprogram / DW_TAG_inlined_subroutine (DWARF)
        // and S_GPROC32 / S_INLINESITE (CodeView) alongside full line/column
        // tables, so profilers and debuggers see both non-inlined and inlined
        // frames cleanly.
        emitter.cu_id = emitter.alloc(format!(
            "distinct !DICompileUnit(language: DW_LANG_C99, file: !{cu_file}, \
             producer: \"{producer}\", isOptimized: {is_opt}, runtimeVersion: 0, \
             emissionKind: FullDebug)"
        ));
        let empty_types = emitter.alloc("!{}".to_string());
        emitter.subroutine_ty_id = emitter.alloc(format!(
            "!DISubroutineType(types: !{empty_types})"
        ));
        emitter
    }

    fn alloc(&mut self, rhs: String) -> usize {
        let id = self.nodes.len();
        self.nodes.push(rhs);
        id
    }

    fn di_file(&mut self, file_id: FileId) -> usize {
        if let Some(&id) = self.file_nodes.get(&file_id) {
            return id;
        }
        let raw = self.files.key(file_id).unwrap_or_else(|| self.files.path(file_id));
        let (filename, directory) = split_file_path(raw);
        let id = self.alloc(format!(
            "!DIFile(filename: \"{}\", directory: \"{}\")",
            escape_md_str(filename),
            escape_md_str(directory),
        ));
        self.file_nodes.insert(file_id, id);
        id
    }

    fn line_col(&mut self, file_id: FileId, byte: usize) -> Option<(u32, u32)> {
        if !self.line_indices.contains_key(&file_id) {
            let src = self.files.src(file_id)?;
            self.line_indices.insert(file_id, LineIndex::new(src));
        }
        Some(self.line_indices[&file_id].line_col(byte))
    }

    /// Create a `!DISubprogram` for a defined function and its synthetic
    /// (`line: 0`) fallback location.
    pub fn create_subprogram(
        &mut self,
        name: &str,
        span: Span,
        is_local: bool,
    ) -> ActiveSubprogram {
        let (file_id, line) = if !span.is_unknown()
            && let Some((line, _)) = self.line_col(span.file, span.start)
        {
            (span.file, line)
        } else {
            (self.entry_file, 1)
        };
        let file_node = self.di_file(file_id);
        let escaped_name = escape_md_str(name);
        let sp_flags = if is_local {
            "DISPFlagLocalToUnit | DISPFlagDefinition"
        } else {
            "DISPFlagDefinition"
        };
        let sp_id = self.alloc(format!(
            "distinct !DISubprogram(name: \"{escaped_name}\", scope: !{file_node}, \
             file: !{file_node}, line: {line}, type: !{}, scopeLine: {line}, \
             spFlags: {sp_flags}, unit: !{})",
            self.subroutine_ty_id, self.cu_id,
        ));
        let synthetic_loc = self.di_location(0, 0, sp_id);
        ActiveSubprogram {
            sp_id,
            file_id,
            synthetic_loc,
        }
    }

    /// Resolve a `Span` inside `sp` to a deduplicated `!DILocation` metadata id.
    /// Falls back to `sp.synthetic_loc` (`line: 0`) when the span is unknown.
    pub fn location(&mut self, sp: ActiveSubprogram, span: Span) -> usize {
        if span.is_unknown() {
            return sp.synthetic_loc;
        }
        let Some((line, col)) = self.line_col(span.file, span.start) else {
            return sp.synthetic_loc;
        };
        let scope = if span.file == sp.file_id {
            sp.sp_id
        } else {
            self.lexical_block_file(sp.sp_id, span.file)
        };
        self.di_location(line, col, scope)
    }

    fn lexical_block_file(&mut self, sp_id: usize, file_id: FileId) -> usize {
        if let Some(&id) = self.lexical_files.get(&(sp_id, file_id)) {
            return id;
        }
        let file_node = self.di_file(file_id);
        let id = self.alloc(format!(
            "!DILexicalBlockFile(scope: !{sp_id}, file: !{file_node}, discriminator: 0)"
        ));
        self.lexical_files.insert((sp_id, file_id), id);
        id
    }

    fn di_location(&mut self, line: u32, col: u32, scope: usize) -> usize {
        if let Some(&id) = self.loc_cache.get(&(line, col, scope)) {
            return id;
        }
        let id = self.alloc(format!(
            "!DILocation(line: {line}, column: {col}, scope: !{scope})"
        ));
        self.loc_cache.insert((line, col, scope), id);
        id
    }

    /// Append `!llvm.dbg.cu`, `!llvm.module.flags`, and every allocated `!N`
    /// node to `out`.
    pub fn finish(mut self, out: &mut String) {
        let format_flag = match self.format {
            DebugFormat::Dwarf => {
                // DWARF 4 is universally supported by perf, gdb, lldb,
                // Instruments/dsymutil, Tracy, and VTune.
                self.alloc("!{i32 7, !\"Dwarf Version\", i32 4}".to_string())
            }
            DebugFormat::CodeView => {
                self.alloc("!{i32 2, !\"CodeView\", i32 1}".to_string())
            }
        };
        let di_ver_flag = self.alloc("!{i32 2, !\"Debug Info Version\", i32 3}".to_string());

        out.push('\n');
        out.push_str(&format!("!llvm.dbg.cu = !{{!{}}}\n", self.cu_id));
        out.push_str(&format!("!llvm.module.flags = !{{!{format_flag}, !{di_ver_flag}}}\n"));
        for (i, rhs) in self.nodes.iter().enumerate() {
            out.push_str(&format!("!{i} = {rhs}\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_index_computes_one_based_line_and_column() {
        let src = "fn main() {\n    let x = 1;\n}\n";
        let idx = LineIndex::new(src);
        assert_eq!(idx.line_col(0), (1, 1));
        assert_eq!(idx.line_col(3), (1, 4));
        // start of line 2 ("    let x = 1;")
        assert_eq!(idx.line_col(12), (2, 1));
        assert_eq!(idx.line_col(16), (2, 5));
        // line 3 ("}")
        assert_eq!(idx.line_col(27), (3, 1));
    }

    #[test]
    fn split_file_path_strips_windows_verbatim_prefix() {
        assert_eq!(
            split_file_path("/home/azur/proj/src/main.hv"),
            ("main.hv", "/home/azur/proj/src"),
        );
        assert_eq!(
            split_file_path("std/src/lib.hv"),
            ("lib.hv", "std/src"),
        );
        assert_eq!(
            split_file_path("main.hv"),
            ("main.hv", "."),
        );
    }

    #[test]
    fn debug_format_selects_codeview_only_for_windows_msvc() {
        let win_msvc = TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap();
        let win_gnu = TargetSpec::from_triple("x86_64-pc-windows-gnu").unwrap();
        let linux = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        let macos = TargetSpec::from_triple("aarch64-apple-macos").unwrap();
        assert_eq!(DebugFormat::for_target(win_msvc), DebugFormat::CodeView);
        assert_eq!(DebugFormat::for_target(win_gnu), DebugFormat::Dwarf);
        assert_eq!(DebugFormat::for_target(linux), DebugFormat::Dwarf);
        assert_eq!(DebugFormat::for_target(macos), DebugFormat::Dwarf);
    }
}
