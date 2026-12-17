
use haven_common::ast::*;
use haven_common::target::TargetSpec;
use haven_mid::mil::*;
use crate::abi::{self, Abi, Reg, UnionTable};
use crate::debug::{ActiveSubprogram, DebugEmitter, DebugOptions};
use std::borrow::Cow;
use std::collections::HashMap;

use haven_common::defs::DefId;
use crate::layout::{self, TypeTable, TypeInfo, EnumRepr};

/// Quote a symbol when it is not a valid bare LLVM identifier.
/// Package names may begin with a digit, which LLVM would otherwise parse as an
/// unnamed value number.
fn ir_symbol(name: &str) -> Cow<'_, str> {
    fn bare(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '$' | '.' | '_')
    }
    let mut chars = name.chars();
    let ok = match chars.next() {
        Some(c) => !c.is_ascii_digit() && bare(c) && chars.all(bare),
        // an empty symbol is not something we expect to emit, but `%` alone is a
        // parse error where `%""` is merely odd.
        None => false,
    };
    if ok {
        return Cow::Borrowed(name);
    }
    // Inside quotes only `"` and `\` must be escaped, as `\xx` hex pairs. Other
    // bytes - including multi-byte UTF-8 from a filename - pass through as-is,
    // which is why this iterates `chars` rather than `bytes`.
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for ch in name.chars() {
        match ch {
            '"' => out.push_str("\\22"),
            '\\' => out.push_str("\\5C"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Cow::Owned(out)
}

fn emit_value(val: Value) -> String {
    match val {
        Value::Const(Const::Float32(f)) => format!("0x{:016X}", (f as f64).to_bits()),
        Value::Const(Const::Float64(f)) => format!("0x{:016X}", f.to_bits()),
        Value::Const(Const::Bool(b)) => if b { "1".to_string() } else { "0".to_string() },
        _ => format!("{}", val),
    }
}

fn emit_type<'a>(ty: &Type<'a>, types: &TypeTable<'a>, symbols: &HashMap<DefId, &'a str>) -> String {
    use Type::*;

    match ty {
        Path { path, .. } => Type::unresolved(path),
        Opaque => "i8".to_string(),
        Bool => "i1".to_string(),
        Int8 => "i8".to_string(),
        Int16 => "i16".to_string(),
        Int32 => "i32".to_string(),
        Int64 => "i64".to_string(),
        // LLVM just use one width for unsigned integers and rely on the
        // instructions (or us) to interpret them correctly
        Uint8 => "i8".to_string(),
        Uint16 => "i16".to_string(),
        Uint32 => "i32".to_string(),
        Uint64 => "i64".to_string(),
        Float32 => "float".to_string(),
        Float64 => "double".to_string(),
        // a pointer to a trait object is fat: { data, vtable }
        Pointer(inner) if inner.is_any() => "{ ptr, ptr }".to_string(),
        Pointer(_) => "ptr".to_string(),

        // an array is contiguous inline storage - `[N x %Name]`, what
        // `size_of`/`alloc` lay out and `Index` strides by - never `[N x ptr]`
        // handles, wherever it appears. so the element goes through
        // `emit_field_type`, not a recursion here that would render a struct as
        // the `ptr` a struct value is.
        //
        // `[N x ptr]` is not a cosmetic mismatch: a whole-array `load`/`store`
        // then copies `N*8` bytes between inline objects, overrunning both when
        // the element is under 8 bytes and dropping the tail when it is over.
        Array(t, n) => format!("[{} x {}]", n.expect_lit(), emit_field_type(t, types, symbols)),
        Tuple(fields) => format!("{{ {} }}", fields.iter().map(|t| emit_field_type(t, types, symbols)).collect::<Vec<_>>().join(", ")),
        Slice(_) => "{ ptr, i64 }".to_string(), // struct { ptr, len: u64 }
        // `str` is a raw NUL-terminated `*const u8` (a C string), so a bare `ptr`
        Str => "ptr".to_string(),
        // a field-less enum lowers to its integer discriminant repr; a data
        // enum, like a struct, is an aggregate referenced by opaque pointer.
        // Struct values are always referenced via pointer in our codegen (see
        // `lower_function` and `lower_expr` for `ExprNode::Struct`); the named
        // LLVM type `%Name` is only used by `AllocaStruct` and `FieldPtr`, which
        // emit it directly rather than going through here.
        Named { def, .. } => match types.get(def) {
            Some(TypeInfo { enum_: Some(EnumRepr { repr, has_payload: false }), .. }) =>
                emit_type(repr, types, symbols),
            _ => "ptr".to_string(),
        },
        // <size x element_type>
        Simd(ty, size) => format!("<{} x {}>", size.expect_lit(), emit_field_type(ty, types, symbols)),
        // a function pointer is a plain opaque pointer
        Function { .. } => "ptr".to_string(),
        // generic functions are skipped during MIL lowering, so a type param
        // should never reach codegen.
        Param(name) => unreachable!("generic type parameter `{name}` survived to LLVM codegen"),
        Projection { base, assoc, .. } => unreachable!(
            "associated type projection `{base}::{assoc}` reached LLVM codegen"),
        // `abort()` is the only source of `!`, and it lowers to a call + an
        // `unreachable` terminator, never to a value or a slot - so no live value
        // ever has this type at codegen.
        Never => unreachable!("the bottom type `!` reached LLVM codegen - it has no values"),
        Var(_) => unreachable!("an inference variable reached LLVM codegen"),
        // only ever behind a pointer, which is handled above
        Any(_) | AnyPath { .. } => unreachable!("an unsized trait object type reached LLVM codegen"),
    }
}

/// Layout type for a field *inside* a struct definition. Differs from
/// `emit_type` only for structs because a struct value is normally a `ptr`
/// handle, but as a field it is inlined as the named type `%Name`.
fn emit_field_type<'a>(ty: &Type<'a>, types: &TypeTable<'a>, symbols: &HashMap<DefId, &'a str>) -> String {
    match ty {
        // an aggregate inlined as a field is its named type `%Name`; a
        // field-less enum is just its scalar repr (falls through to emit_type).
        Type::Named { def, .. } if !matches!(
            types.get(def),
            Some(TypeInfo { enum_: Some(EnumRepr { has_payload: false, .. }), .. }),
        ) => format!("%{}", ir_symbol(symbols[def])),
        // sequences agree with `emit_type` (which defers to this for its
        // element), so they could equally fall through; kept explicit because
        // this is the definition the other one refers to.
        Type::Array(t, n) => format!("[{} x {}]", n.expect_lit(), emit_field_type(t, types, symbols)),
        Type::Simd(t, n) => format!("<{} x {}>", n.expect_lit(), emit_field_type(t, types, symbols)),
        _ => emit_type(ty, types, symbols),
    }
}

/// The set of LLVM fast-math flags a `@fastmath(...)` function's float
/// instructions carry. One bit per flag, so `@fastmath(reassoc, nsz)` keeps both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FastMathFlags(u8);

impl FastMathFlags {
    /// Every individual flag, in the order LLVM itself prints them. `afn` only
    /// matters on a call to a math intrinsic, which is where it is emitted.
    const NAMES: [&'static str; 7] = ["nnan", "ninf", "nsz", "arcp", "contract", "afn", "reassoc"];
    const ALL: Self = Self((1 << Self::NAMES.len()) - 1);

    fn from_name(s: &str) -> Option<Self> {
        if s == "fast" {
            return Some(Self::ALL);
        }
        Self::NAMES.iter().position(|n| *n == s).map(|i| Self(1 << i))
    }

    fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The flags as instruction text with a leading space (`" reassoc nsz"`), or
    /// nothing at all for an empty set. All of them together print as `fast`,
    /// LLVM's own shorthand.
    fn to_ir(self) -> String {
        if self == Self::ALL {
            return " fast".to_string();
        }
        Self::NAMES.iter().enumerate()
            .filter(|(i, _)| self.0 & (1 << i) != 0)
            .map(|(_, n)| format!(" {n}"))
            .collect()
    }
}

struct EmitCtx<'a, 'f, 's> {
    buf: String,
    target: TargetSpec,
    current_fast_math_flags: FastMathFlags,
    /// Named-type layouts, for on-the-fly C ABI classification of by-value
    /// aggregates.
    types: TypeTable<'a>,
    /// Emitted symbol per definition. This is the only thing codegen needs from
    /// the definition table: everything else about a type is in `types`.
    symbols: HashMap<DefId, &'a str>,
    /// Data-enum aggregate -> its variant payload structs, so a by-value enum
    /// crossing an FFI boundary classifies its payload as a real union (see
    /// `abi::classify_into`) instead of raw bytes.
    unions: UnionTable,
    /// Fresh-name counter for ABI coercion temporaries (`%abi.N`), kept separate
    /// from MIL's `%tN` registers so the two never collide.
    abi_ctr: usize,
    /// Scratch allocas hoisted to the current function's entry block (used for
    /// AAPCS64 `Indirect` caller copies and padded register pack/unpack slots so
    /// loops never grow the stack dynamically).
    entry_allocas: Vec<String>,
    /// Intrinsics used on the fly that `PREPEND` does not declare (the vector
    /// saturating casts and `llvm.memcpy`), declared once at the end of the module.
    extra_decls: std::collections::BTreeSet<String>,
    /// Symbols already declared or defined in this module (from `module.externs`
    /// and `module.functions`), so `extra_decls` never emits a duplicate `declare`.
    declared_syms: std::collections::HashSet<String>,
    /// Variadic C externs: name -> `(fixed_source_param_count, "(fixed_llvm_types, ...)")`.
    /// Calls to these emit the explicit variadic LLVM function signature and apply
    /// C default argument promotions (`f32 -> f64`, narrow ints -> `i32`).
    variadic_externs: HashMap<String, (usize, String)>,
    /// When the function currently being emitted returns a struct in registers
    /// (Direct class), this holds the local slot the body writes the result
    /// into, its coerced register pieces, and the struct's exact byte size - so
    /// `ret void` becomes a load-and-return of the coerced value.
    sret_direct: Option<(Register, Vec<Reg>, usize)>,
    /// Debug-info metadata builder, present only when `-g` is enabled.
    debug: Option<DebugEmitter<'f, 's>>,
    /// Active `!DISubprogram` while emitting a function body.
    current_subprogram: Option<ActiveSubprogram>,
    /// Active `!DILocation` metadata id appended to emitted instructions.
    /// `None` outside function bodies or when debug info is disabled.
    current_dbg_loc: Option<usize>,
}

impl<'a, 'f, 's> EmitCtx<'a, 'f, 's> {
    fn emit(&mut self, str: String) {
        self.buf.push_str(&str);
    }

    /// A fresh `%abi.N` temporary name for coercion glue.
    fn abi_tmp(&mut self) -> String {
        let name = format!("%abi.{}", self.abi_ctr);
        self.abi_ctr += 1;
        name
    }

    /// Reserve a scratch `alloca` in the current function's entry block.
    fn add_entry_alloca(&mut self, ty_str: &str, align: Option<usize>) -> String {
        let slot = self.abi_tmp();
        let dbg = self.current_subprogram
            .map(|sp| format!(", !dbg !{}", sp.synthetic_loc))
            .unwrap_or_default();
        self.entry_allocas.push(format!("    {slot} = alloca {ty_str}{}{dbg}", align_suffix(align)));
        slot
    }

    /// Ensure `@llvm.memcpy.p0.p0.i64` is declared in this module.
    fn require_memcpy(&mut self) {
        self.extra_decls.insert(
            "declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)".to_string(),
        );
    }

    /// ABI classification of a by-value aggregate: a struct, a data enum's
    /// tag+payload aggregate, or a fixed-size array.
    fn abi_of(&self, ty: &Type<'a>) -> Abi {
        abi::classify_for(self.target, ty, &self.types, &self.unions)
    }

    /// Byte size of an aggregate.
    fn abi_size(&self, ty: &Type<'a>) -> usize {
        layout::size_of(ty, &self.types)
    }

    /// Byte alignment of an aggregate, for `byval`/`sret`/indirect attributes.
    fn abi_align(&self, ty: &Type<'a>) -> usize {
        layout::align_of(ty, &self.types)
    }

    /// Required LLVM `zeroext`/`signext` attribute for a narrow scalar under
    /// `self.target`'s C ABI, if any.
    fn scalar_ext(&self, ty: &Type<'a>) -> Option<&'static str> {
        abi::scalar_ext(self.target, ty, &self.types)
    }

    /// Whether a value of `ty` crosses a call boundary as an aggregate - held in
    /// memory and classified into registers or `byval`/`sret` - rather than as a
    /// plain scalar.
    ///
    /// This is a question about the *type*, not about a definition: `[T; N]` is
    /// inline storage exactly as a struct is, and has no `DefId` to ask about.
    /// Keying it on one is what left arrays out of the ABI path entirely, so a
    /// by-value array parameter reached LLVM as a raw `[N x T]` value while the
    /// caller passed a pointer to it, and the verifier rejected the mismatch.
    fn is_aggregate_ty(&self, ty: &Type<'a>) -> bool {
        match ty {
            Type::Array(..) => true,
            Type::Tuple(fields) => !fields.is_empty(),
            Type::Named { def, .. } => !matches!(
                self.types.get(def),
                Some(TypeInfo { enum_: Some(EnumRepr { has_payload: false, .. }), .. }),
            ),
            _ => false,
        }
    }

    /// The LLVM type named inside a `byval(..)`/`sret(..)` attribute: the
    /// aggregate's storage layout, `%Name` for a struct and `[N x %Elem]` for an
    /// array. LLVM accepts any type there, not only a named one.
    fn abi_storage_ty(&self, ty: &Type<'a>) -> String {
        emit_field_type(ty, &self.types, &self.symbols)
    }

    /// The symbol an aggregate is declared under: its LLVM `%Name`, quoted if the
    /// mangled name is not a bare LLVM identifier. Every `%` reference to a named
    /// type goes through here, so it stays consistent with the `= type` line.
    fn sym(&self, def: DefId) -> Cow<'a, str> {
        ir_symbol(self.symbols[&def])
    }
}

/// The LLVM type a Direct-class struct is passed/returned as: a single register
/// type for one eightbyte, or an anonymous `{ .. }` aggregate for two.
fn coerced_aggregate_ty(regs: &[Reg]) -> String {
    if regs.len() == 1 {
        regs[0].to_llvm().into_owned()
    } else {
        let body = regs.iter().map(|r| r.to_llvm()).collect::<Vec<_>>().join(", ");
        format!("{{ {body} }}")
    }
}

macro_rules! emitln {
    ($cx:expr, $($arg:tt)*) => {{
        $cx.emit(format!($($arg)*));
        if let Some(loc) = $cx.current_dbg_loc {
            $cx.emit(format!(", !dbg !{loc}"));
        }
        $cx.emit("\n".to_string())
    }};
}

macro_rules! emit_raw_ln {
    ($cx:expr, $($arg:tt)*) => {{
        $cx.emit(format!($($arg)*));
        $cx.emit("\n".to_string())
    }};
}

fn emit_inst<'a>(cx: &mut EmitCtx<'a, '_, '_>, inst: Inst<'a>) {
    use Inst::*;

    match inst {
        Comment(s) => emit_raw_ln!(cx, "    ; {}", s),
        // Negation. Floats (scalar or SIMD lanes) use `fneg`; integers, signed or
        // unsigned, use `0 - x` (a vector zero is `zeroinitializer`). Signedness
        // is irrelevant: two's-complement negation is the same bit pattern.
        Unary { dst, op: UnaryOp::Neg, val, ty } => {
            let inner = match &ty {
                Type::Simd(inner, _) => inner.as_ref(),
                _ => &ty,
            };
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            if matches!(inner, Type::Float32 | Type::Float64) {
                let flags = cx.current_fast_math_flags.to_ir();
                emitln!(cx, "    {dst} = fneg{flags} {ty_str} {}", emit_value(val));
            } else {
                let zero = if matches!(ty, Type::Simd(_, _)) { "zeroinitializer" } else { "0" };
                emitln!(cx, "    {dst} = sub {ty_str} {zero}, {}", emit_value(val));
            }
        }
        // `!` on a mask flips every lane
        Unary { dst, op: UnaryOp::Not, val, ty: Type::Simd(_, n) } => {
            let n = n.expect_lit();
            let ones = vec!["i1 1"; n].join(", ");
            emitln!(cx, "    {dst} = xor <{n} x i1> {}, <{ones}>", emit_value(val));
        }
        Unary { dst, op, val, ty: _ } =>
            emitln!(cx, "    {dst} = {}, {}", match op {
                UnaryOp::Neg => unreachable!("handled above"),
                // typecheck admits `!` on `bool` alone, so this is always i1
                UnaryOp::Not => "xor i1 1",
                // this should've be mapped to different instructions (mil.rs)
                UnaryOp::Deref | UnaryOp::AddrOf => unreachable!(),
            }, emit_value(val)),
        Binary { dst, op, lhs, rhs, ty } => {
            use BinaryOp::*;

            // extract SIMD inner type for instruction selection
            let inner = match &ty {
                Type::Simd(inner, _) => inner.as_ref(),
                _ => &ty,
            };

            let is_float = matches!(inner, Type::Float32 | Type::Float64);
            let is_signed_int = matches!(inner, Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64);
            let is_unsigned_int = matches!(inner, Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64);

            let flags_str = if is_float {
                cx.current_fast_math_flags.to_ir()
            } else {
                String::new()
            };

            let inst = match op {
                Add if is_signed_int || is_unsigned_int => "add",
                Add if is_float => "fadd",
                Add => unreachable!("{}", ty),

                Sub if is_signed_int || is_unsigned_int => "sub",
                Sub if is_float => "fsub",
                Sub => unreachable!("{}", ty),

                Mul if is_signed_int || is_unsigned_int => "mul",
                Mul if is_float => "fmul",
                Mul => unreachable!("{}", ty),

                Div if is_signed_int => "sdiv",
                Div if is_unsigned_int => "udiv",
                Div if is_float => "fdiv",
                Div => unreachable!("{}", ty),

                Mod if is_signed_int => "srem",
                Mod if is_unsigned_int => "urem",
                Mod if is_float => "frem",
                Mod => unreachable!("{}", ty),

                // `!=` is the one *unordered* predicate: IEEE 754 says `x != y`
                // holds when either side is NaN, which is what makes `x != x` a
                // NaN test. `one` would be false for every NaN operand.
                Eq if is_float => "fcmp oeq",
                Ne if is_float => "fcmp une",
                Lt if is_float => "fcmp olt",
                Le if is_float => "fcmp ole",
                Gt if is_float => "fcmp ogt",
                Ge if is_float => "fcmp oge",
                Eq => "icmp eq",
                Ne => "icmp ne",

                Lt if is_signed_int => "icmp slt",
                Le if is_signed_int => "icmp sle",
                Gt if is_signed_int => "icmp sgt",
                Ge if is_signed_int => "icmp sge",

                Lt if is_unsigned_int => "icmp ult",
                Le if is_unsigned_int => "icmp ule",
                Gt if is_unsigned_int => "icmp ugt",
                Ge if is_unsigned_int => "icmp uge",

                Lt | Le | Gt | Ge => unreachable!("{}", ty),

                // logical and/or reach here only via the non-short-circuit
                // fallback path; on i1 the bitwise ops are the logical ops.
                And => "and",
                Or => "or",

                BitAnd => "and",
                BitOr => "or",
                BitXor => "xor",
                Shl => "shl",
                // arithmetic shift for signed, logical for unsigned
                Shr if is_signed_int => "ashr",
                Shr if is_unsigned_int => "lshr",
                Shr => unreachable!("{}", ty),
            };
            // fast-math flags follow the opcode, which for `fcmp` comes before
            // its predicate: `fcmp nsz olt`, never `fcmp olt nsz` (rejected by
            // LLVM, so any float comparison in a `@fastmath` function used to
            // fail to compile).
            let inst = match inst.split_once(' ') {
                Some((opcode, predicate)) => format!("{opcode}{flags_str} {predicate}"),
                None => format!("{inst}{flags_str}"),
            };
            emitln!(cx, "    {dst} = {inst} {} {}, {}",
                emit_type(&ty, &cx.types, &cx.symbols), emit_value(lhs), emit_value(rhs));
        }
        Call { dst, callee, args, return_type, sret } => {
            // %result = call <return_type> <callee>(<arg_type> <arg_val>, ...)
            // where <callee> is either a function symbol @name or a fn-pointer %reg
            let is_llvm_intrinsic = matches!(&callee, Callee::Direct(name) if name.starts_with("llvm."));
            let variadic = match &callee {
                Callee::Direct(name) => cx.variadic_externs.get(*name).cloned(),
                Callee::Indirect(_) => None,
            };
            let callee_str = match &callee {
                Callee::Direct(name) => format!("@{}", ir_symbol(name)),
                Callee::Indirect(val) => emit_value(val.clone()),
            };
            // Expand arguments, coercing Direct-class by-value structs into their
            // registers (the loads land before the call, above).
            let mut arg_frags: Vec<String> = Vec::new();
            for (arg_idx, (val, ty)) in args.into_iter().enumerate() {
                let is_vararg = variadic.as_ref().is_some_and(|(fixed, _)| arg_idx >= *fixed);
                match &ty {
                    _ if cx.is_aggregate_ty(&ty) => match cx.abi_of(&ty) {
                        Abi::Direct(regs) => {
                            let ptr = emit_value(val);
                            let size = cx.abi_size(&ty);
                            for (t, v) in emit_struct_to_regs(cx, &ptr, &regs, size) {
                                arg_frags.push(format!("{t} {v}"));
                            }
                        }
                        // Memory aggregate: pass a `byval` pointer. The backend
                        // copies our storage into the callee's frame, so the
                        // callee owns its copy (matches the x86-64 C ABI).
                        Abi::Memory => arg_frags.push(format!(
                            "ptr byval({}) align {} {}",
                            cx.abi_storage_ty(&ty), cx.abi_align(&ty), emit_value(val))),
                        // AAPCS64 indirect aggregate: caller allocates a copy
                        // and passes a plain `ptr` (no `byval`).
                        Abi::Indirect => {
                            let storage = cx.abi_storage_ty(&ty);
                            let align = cx.abi_align(&ty);
                            let size = cx.abi_size(&ty);
                            let copy = cx.add_entry_alloca(&storage, Some(align));
                            cx.require_memcpy();
                            emitln!(cx, "    call void @llvm.memcpy.p0.p0.i64(ptr align {align} {copy}, ptr align {align} {}, i64 {size}, i1 false)",
                                emit_value(val));
                            arg_frags.push(format!("ptr align {align} {copy}"));
                        }
                    },
                    // C default argument promotions for variadic arguments:
                    // `f32 -> f64` and integers narrower than `i32` -> `i32`.
                    Type::Float32 if is_vararg => {
                        let promoted = cx.abi_tmp();
                        emitln!(cx, "    {promoted} = fpext float {} to double", emit_value(val));
                        arg_frags.push(format!("double {promoted}"));
                    }
                    Type::Bool | Type::Uint8 | Type::Uint16 if is_vararg => {
                        let promoted = cx.abi_tmp();
                        let from = emit_type(&ty, &cx.types, &cx.symbols);
                        emitln!(cx, "    {promoted} = zext {from} {} to i32", emit_value(val));
                        arg_frags.push(format!("i32 {promoted}"));
                    }
                    Type::Int8 | Type::Int16 if is_vararg => {
                        let promoted = cx.abi_tmp();
                        let from = emit_type(&ty, &cx.types, &cx.symbols);
                        emitln!(cx, "    {promoted} = sext {from} {} to i32", emit_value(val));
                        arg_frags.push(format!("i32 {promoted}"));
                    }
                    _ => {
                        let ext = if is_llvm_intrinsic { None } else { cx.scalar_ext(&ty) };
                        let ext_s = ext_suffix(ext);
                        arg_frags.push(format!("{}{ext_s} {}", emit_type(&ty, &cx.types, &cx.symbols), emit_value(val)));
                    }
                }
            }
            let args_str = arg_frags.join(", ");
            let varargs_sig = variadic.as_ref().map(|(_, sig)| format!(" {sig}")).unwrap_or_default();
            match sret {
                Some((slot, ret_ty)) => match cx.abi_of(&ret_ty) {
                    // Direct struct return: the call yields the coerced aggregate;
                    // unpack it into the caller's result slot.
                    Abi::Direct(regs) => {
                        let agg_ty = coerced_aggregate_ty(&regs);
                        let r = cx.abi_tmp();
                        emitln!(cx, "    {r} = call {agg_ty}{varargs_sig} {callee_str}({args_str})");
                        let vals: Vec<String> = if regs.len() == 1 {
                            vec![r]
                        } else {
                            (0..regs.len()).map(|i| {
                                let v = cx.abi_tmp();
                                emitln!(cx, "    {v} = extractvalue {agg_ty} {r}, {i}");
                                v
                            }).collect()
                        };
                        let size = cx.abi_size(&ret_ty);
                        emit_regs_to_struct(cx, &slot.to_string(), &regs, &vals, size);
                    }
                    // Memory / Indirect struct return: void call with a leading sret slot arg.
                    Abi::Memory | Abi::Indirect => {
                        let sret_arg = format!("ptr sret({}) align {} {slot}",
                            cx.abi_storage_ty(&ret_ty), cx.abi_align(&ret_ty));
                        let all_args = if args_str.is_empty() {
                            sret_arg
                        } else {
                            format!("{sret_arg}, {args_str}")
                        };
                        emitln!(cx, "    call void{varargs_sig} {callee_str}({all_args})");
                    }
                },
                None => {
                    let dst_prefix = dst.map(|dst| format!("{dst} = ")).unwrap_or_default();
                    let call_ty = if return_type.is_unit() {
                        "void".to_string()
                    } else {
                        emit_type(&return_type, &cx.types, &cx.symbols)
                    };
                    let ret_ext = if is_llvm_intrinsic { "" } else { ext_prefix(cx.scalar_ext(&return_type)) };
                    // a call to a float-valued intrinsic (`llvm.sqrt`,
                    // `llvm.vector.reduce.fadd`, ...) takes the function's
                    // fast-math flags like any float instruction: `afn` and
                    // `reassoc` mean nothing anywhere else. LLVM rejects flags on
                    // a call that does not return a float, so only those get them.
                    let flags = match &callee {
                        Callee::Direct(name) if name.starts_with("llvm.") && is_float_valued(&return_type) =>
                            cx.current_fast_math_flags.to_ir(),
                        _ => String::new(),
                    };
                    emitln!(cx, "    {dst_prefix}call{flags} {ret_ext}{call_ty}{varargs_sig} {callee_str}({args_str})");
                }
            }
        }
        // %result = getelementptr <PointeeTy>, ptr <BasePtr> {, <IdxTy> <Idx> }*
        // The index type must match the operand's real width (e.g. a u64
        // index emits an i64 operand), not a hardcoded i32.
        //
        // The stride is the element's *storage* type: a sequence of structs is
        // contiguous inline `%Name` records (what `alloc`/`size_of` produce),
        // not an array of `ptr` handles, so an aggregate element strides by its
        // named type. For a scalar element this is identical to `emit_type`.
        Index { dst, slice, index, index_ty, element_ty } => {
            let elem = emit_field_type(&element_ty, &cx.types, &cx.symbols);
            // LLVM widens a narrow gep index to pointer width by *sign*
            // extension, whatever the source language meant by it. An unsigned
            // index therefore addresses backwards once it passes half its range
            // - `buf[i]` with a `u32` `i >= 2^31` reads 2^31 elements the wrong
            // side of `buf` - so widen it here, explicitly and unsigned, rather
            // than let the implicit rule pick. Cheaper as well as correct: the
            // vectorizer has to guard a sign-extended induction variable against
            // overflow before it can use it, and a `zext` needs no such guard.
            match unsigned_narrow_index(&index_ty) {
                Some(bits) => {
                    emitln!(cx, "    {dst}.zx = zext i{bits} {index} to i64");
                    emitln!(cx, "    {dst} = getelementptr {elem}, ptr {slice}, i64 {dst}.zx");
                }
                // Signed, or already pointer-width: the implicit widening is the
                // one that was wanted.
                None => emitln!(cx, "    {dst} = getelementptr {elem}, ptr {slice}, {} {index}", emit_type(&index_ty, &cx.types, &cx.symbols)),
            }
        }
        InsertValue { dst, elem, ty, val, index } =>
            emitln!(cx, "    {dst} = insertvalue {{ ptr, i64 }} {elem}, {} {}, {index}", emit_type(&ty, &cx.types, &cx.symbols), emit_value(val)),
        ExtractValue { dst, val, index } => emitln!(cx, "    {dst} = extractvalue {{ ptr, i64 }} {}, {index}", emit_value(val)),
        MakeAnyPtr { dst, data, vtable } => {
            emitln!(cx, "    {dst}.d = insertvalue {{ ptr, ptr }} undef, ptr {}, 0", emit_value(data));
            emitln!(cx, "    {dst} = insertvalue {{ ptr, ptr }} {dst}.d, ptr {}, 1", emit_value(vtable));
        }
        AnyPtrPart { dst, val, index } => emitln!(cx, "    {dst} = extractvalue {{ ptr, ptr }} {}, {index}", emit_value(val)),

        Alloca { dst, ty, align } =>  emitln!(cx, "    {dst} = alloca {}{}", emit_type(&ty, &cx.types, &cx.symbols), align_suffix(align)),
        Store { ptr, val, ty, align } => emitln!(cx, "    store {} {}, ptr {ptr}{}", emit_type(&ty, &cx.types, &cx.symbols), emit_value(val), align_suffix(align)),
        Load { dst, ptr, ty, align } => emitln!(cx, "    {dst} = load {}, ptr {ptr}{}", emit_type(&ty, &cx.types, &cx.symbols), align_suffix(align)),
        AtomicLoad { dst, ptr, ty, ordering } => {
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            let align = layout::size_of(&ty, &cx.types).max(1);
            emitln!(cx, "    {dst} = load atomic {ty_str}, ptr {ptr} {}, align {align}", ordering.as_llvm());
        }
        AtomicStore { ptr, val, ty, ordering } => {
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            let align = layout::size_of(&ty, &cx.types).max(1);
            emitln!(cx, "    store atomic {ty_str} {}, ptr {ptr} {}, align {align}", emit_value(val), ordering.as_llvm());
        }
        AtomicRmw { dst, op, ptr, val, ty, ordering } => {
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            let align = layout::size_of(&ty, &cx.types).max(1);
            let signed = matches!(ty, Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64);
            emitln!(cx, "    {dst} = atomicrmw {} ptr {ptr}, {ty_str} {} {}, align {align}", op.as_llvm(signed), emit_value(val), ordering.as_llvm());
        }
        AtomicCmpXchg { dst_val, dst_ok, ptr, expected, desired, ty, success, failure, weak } => {
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            let align = layout::size_of(&ty, &cx.types).max(1);
            let weak_kw = if weak { "weak " } else { "" };
            emitln!(cx, "    {dst_ok}.pair = cmpxchg {weak_kw}ptr {ptr}, {ty_str} {}, {ty_str} {} {} {}, align {align}",
                emit_value(expected), emit_value(desired), success.as_llvm(), failure.as_llvm());
            emitln!(cx, "    {dst_val} = extractvalue {{ {ty_str}, i1 }} {dst_ok}.pair, 0");
            emitln!(cx, "    {dst_ok} = extractvalue {{ {ty_str}, i1 }} {dst_ok}.pair, 1");
        }
        AtomicFence { ordering } => {
            emitln!(cx, "    fence {}", ordering.as_llvm());
        }

        // an array's elements are inline storage, so an array of structs is
        // `[N x %Name]` (matching a struct's array *field*, and `size_of`), not
        // `[N x ptr]`. `emit_field_type` is identical to `emit_type` for scalars.
        AllocaArray { dst, ty, length } => emitln!(cx, "    {dst} = alloca [{} x {}]", length, emit_field_type(&ty, &cx.types, &cx.symbols)),
        IndexArray { dst, ty, length, array, index } =>
            emitln!(cx, "    {dst} = getelementptr [{length} x {}], ptr {array}, i32 0, i32 {index}", emit_field_type(&ty, &cx.types, &cx.symbols)),

        AllocaStruct { dst, def, align } =>
            emitln!(cx, "    {dst} = alloca %{}{}", cx.sym(def), align_suffix(align)),
        FieldPtr { dst, struct_def, base, field_index } =>
            emitln!(cx, "    {dst} = getelementptr %{}, ptr {base}, i32 0, i32 {field_index}", cx.sym(struct_def)),
        TupleFieldPtr { dst, tuple_ty, base, field_index } =>
            emitln!(cx, "    {dst} = getelementptr {}, ptr {base}, i32 0, i32 {field_index}", emit_type(&tuple_ty, &cx.types, &cx.symbols)),
        // a zero-offset gep off the global symbol yields its address as a `ptr`
        GlobalPtr { dst, name } =>
            emitln!(cx, "    {dst} = getelementptr i8, ptr @{}, i64 0", ir_symbol(name)),

        Sizeof { dst, ty } => {
            // classic LLVM sizeof: index one element past a null base, then
            // reinterpret the resulting address as an integer. The target data
            // layout decides the stride, so struct padding/alignment is exact.
            let elem = emit_field_type(&ty, &cx.types, &cx.symbols);
            emitln!(cx, "    {dst}.szp = getelementptr {elem}, ptr null, i32 1");
            emitln!(cx, "    {dst} = ptrtoint ptr {dst}.szp to i64");
        }
        Alignof { dst, ty } => {
            // classic LLVM alignof: offset of field 1 in `{ i8, T }` off a null
            // base, so the target data layout decides ABI alignment exactly.
            let elem = emit_field_type(&ty, &cx.types, &cx.symbols);
            emitln!(cx, "    {dst}.alp = getelementptr {{ i8, {elem} }}, ptr null, i32 0, i32 1");
            emitln!(cx, "    {dst} = ptrtoint ptr {dst}.alp to i64");
        }
        PtrToInt { dst, ptr } =>
            emitln!(cx, "    {dst} = ptrtoint ptr {} to i64", emit_value(ptr)),
        // a vector converts lane by lane, with the scalar rules below
        Extend { dst, val, from_ty: Type::Simd(from, n), to_ty: Type::Simd(to, _) } => {
            let n = n.expect_lit();
            let from_s = emit_field_type(&from, &cx.types, &cx.symbols);
            let to_s = emit_field_type(&to, &cx.types, &cx.symbols);
            let (from_v, to_v) = (format!("<{n} x {from_s}>"), format!("<{n} x {to_s}>"));
            let value = emit_value(val);
            match lane_cast(&from, &to) {
                LaneCast::Op(op) => emitln!(cx, "    {dst} = {op} {from_v} {value} to {to_v}"),
                LaneCast::Sat(kind) => {
                    let name = format!("llvm.{kind}.sat.v{n}{}.v{n}{}", lane_suffix(&to), lane_suffix(&from));
                    cx.extra_decls.insert(format!("declare {to_v} @{name}({from_v})"));
                    emitln!(cx, "    {dst} = call {to_v} @{name}({from_v} {value})");
                }
            }
        }
        Extend { dst, val, from_ty, to_ty } => {
            use Type::*;
            let value = emit_value(val);
            // die typkonvertierungstabelle
            match (from_ty, to_ty) {
                // same-type or identity casts (no-op)
                (Int32, Int32) | (Int32, Uint32) | (Uint32, Int32) | (Uint32, Uint32) => emitln!(cx, "    {dst} = bitcast i32 {} to i32", value),
                (Int64, Int64) | (Int64, Uint64) | (Uint64, Int64) | (Uint64, Uint64) => emitln!(cx, "    {dst} = bitcast i64 {} to i64", value),
                (Float32, Float32) => emitln!(cx, "    {dst} = bitcast float {} to float", value),
                (Float64, Float64) => emitln!(cx, "    {dst} = bitcast double {} to double", value),

                // downcasting
                (Int64, Int32) | (Int64, Uint32)   => emitln!(cx, "    {dst} = trunc i64 {} to i32", value),
                (Uint64, Int32) | (Uint64, Uint32) => emitln!(cx, "    {dst} = trunc i64 {} to i32", value),

                // upcasting/extension
                // signed source -> sign extension
                (Int32, Int64) | (Int32, Uint64) => emitln!(cx, "    {dst} = sext i32 {} to i64", value),
                // unsigned source -> zero extension
                (Uint32, Int64) | (Uint32, Uint64) => emitln!(cx, "    {dst} = zext i32 {} to i64", value),

                // float to float
                (Float32, Float64) => emitln!(cx, "    {dst} = fpext float {} to double", value),
                (Float64, Float32) => emitln!(cx, "    {dst} = fptrunc double {} to float", value),

                // integer to float
                (Int32, Float32) => emitln!(cx, "    {dst} = sitofp i32 {} to float", value),
                (Int32, Float64) => emitln!(cx, "    {dst} = sitofp i32 {} to double", value),
                (Int64, Float32) => emitln!(cx, "    {dst} = sitofp i64 {} to float", value),
                (Int64, Float64) => emitln!(cx, "    {dst} = sitofp i64 {} to double", value),

                (Uint32, Float32) => emitln!(cx, "    {dst} = uitofp i32 {} to float", value),
                (Uint32, Float64) => emitln!(cx, "    {dst} = uitofp i32 {} to double", value),
                (Uint64, Float32) => emitln!(cx, "    {dst} = uitofp i64 {} to float", value),
                (Uint64, Float64) => emitln!(cx, "    {dst} = uitofp i64 {} to double", value),

                // float to integer (saturating)
                // this is like Rust where it defaults to saturating casts (`@llvm.fptosi.sat` / `@llvm.fptoui.sat`)
                // to prevent UB if a float overflows the target integer type (i hope)
                (Float32, Int32)  => emitln!(cx, "    {dst} = call i32 @llvm.fptosi.sat.i32.f32(float {value})"),
                (Float32, Uint32) => emitln!(cx, "    {dst} = call i32 @llvm.fptoui.sat.i32.f32(float {value})"),
                (Float32, Int64)  => emitln!(cx, "    {dst} = call i64 @llvm.fptosi.sat.i64.f32(float {value})"),
                (Float32, Uint64) => emitln!(cx, "    {dst} = call i64 @llvm.fptoui.sat.i64.f32(float {value})"),

                (Float64, Int32)  => emitln!(cx, "    {dst} = call i32 @llvm.fptosi.sat.i32.f64(double {value})"),
                (Float64, Uint32) => emitln!(cx, "    {dst} = call i32 @llvm.fptoui.sat.i32.f64(double {value})"),
                (Float64, Int64)  => emitln!(cx, "    {dst} = call i64 @llvm.fptosi.sat.i64.f64(double {value})"),
                (Float64, Uint64) => emitln!(cx, "    {dst} = call i64 @llvm.fptoui.sat.i64.f64(double {value})"),

                // --- 8-bit integer (i8 / u8) conversions ---
                // same 8-bit width: identity bitcast
                (Int8, Int8) | (Int8, Uint8) | (Uint8, Int8) | (Uint8, Uint8) =>
                    emitln!(cx, "    {dst} = bitcast i8 {} to i8", value),

                // widening from 8-bit: signed source sign-extends, unsigned zero-extends
                (Int8, Int32) | (Int8, Uint32)  => emitln!(cx, "    {dst} = sext i8 {} to i32", value),
                (Int8, Int64) | (Int8, Uint64)  => emitln!(cx, "    {dst} = sext i8 {} to i64", value),
                (Uint8, Int32) | (Uint8, Uint32) => emitln!(cx, "    {dst} = zext i8 {} to i32", value),
                (Uint8, Int64) | (Uint8, Uint64) => emitln!(cx, "    {dst} = zext i8 {} to i64", value),

                // narrowing to 8-bit: truncate (signedness of source is irrelevant)
                (Int32, Int8) | (Int32, Uint8) | (Uint32, Int8) | (Uint32, Uint8) =>
                    emitln!(cx, "    {dst} = trunc i32 {} to i8", value),
                (Int64, Int8) | (Int64, Uint8) | (Uint64, Int8) | (Uint64, Uint8) =>
                    emitln!(cx, "    {dst} = trunc i64 {} to i8", value),

                // 8-bit integer to float
                (Int8, Float32)  => emitln!(cx, "    {dst} = sitofp i8 {} to float", value),
                (Int8, Float64)  => emitln!(cx, "    {dst} = sitofp i8 {} to double", value),
                (Uint8, Float32) => emitln!(cx, "    {dst} = uitofp i8 {} to float", value),
                (Uint8, Float64) => emitln!(cx, "    {dst} = uitofp i8 {} to double", value),

                // float to 8-bit integer (saturating, matching the wider widths above)
                (Float32, Int8)  => emitln!(cx, "    {dst} = call i8 @llvm.fptosi.sat.i8.f32(float {value})"),
                (Float32, Uint8) => emitln!(cx, "    {dst} = call i8 @llvm.fptoui.sat.i8.f32(float {value})"),
                (Float64, Int8)  => emitln!(cx, "    {dst} = call i8 @llvm.fptosi.sat.i8.f64(double {value})"),
                (Float64, Uint8) => emitln!(cx, "    {dst} = call i8 @llvm.fptoui.sat.i8.f64(double {value})"),

                // --- 16-bit integer (i16 / u16) conversions ---
                // same 16-bit width: identity bitcast
                (Int16, Int16) | (Int16, Uint16) | (Uint16, Int16) | (Uint16, Uint16) =>
                    emitln!(cx, "    {dst} = bitcast i16 {} to i16", value),

                // widening from 16-bit: signed source sign-extends, unsigned zero-extends
                (Int16, Int32) | (Int16, Uint32)  => emitln!(cx, "    {dst} = sext i16 {} to i32", value),
                (Int16, Int64) | (Int16, Uint64)  => emitln!(cx, "    {dst} = sext i16 {} to i64", value),
                (Uint16, Int32) | (Uint16, Uint32) => emitln!(cx, "    {dst} = zext i16 {} to i32", value),
                (Uint16, Int64) | (Uint16, Uint64) => emitln!(cx, "    {dst} = zext i16 {} to i64", value),

                // widening from 8-bit to 16-bit
                (Int8, Int16) | (Int8, Uint16)  => emitln!(cx, "    {dst} = sext i8 {} to i16", value),
                (Uint8, Int16) | (Uint8, Uint16) => emitln!(cx, "    {dst} = zext i8 {} to i16", value),

                // narrowing to 16-bit: truncate (signedness of source is irrelevant)
                (Int32, Int16) | (Int32, Uint16) | (Uint32, Int16) | (Uint32, Uint16) =>
                    emitln!(cx, "    {dst} = trunc i32 {} to i16", value),
                (Int64, Int16) | (Int64, Uint16) | (Uint64, Int16) | (Uint64, Uint16) =>
                    emitln!(cx, "    {dst} = trunc i64 {} to i16", value),

                // narrowing 16-bit to 8-bit: truncate
                (Int16, Int8) | (Int16, Uint8) | (Uint16, Int8) | (Uint16, Uint8) =>
                    emitln!(cx, "    {dst} = trunc i16 {} to i8", value),

                // 16-bit integer to float
                (Int16, Float32)  => emitln!(cx, "    {dst} = sitofp i16 {} to float", value),
                (Int16, Float64)  => emitln!(cx, "    {dst} = sitofp i16 {} to double", value),
                (Uint16, Float32) => emitln!(cx, "    {dst} = uitofp i16 {} to float", value),
                (Uint16, Float64) => emitln!(cx, "    {dst} = uitofp i16 {} to double", value),

                // float to 16-bit integer (saturating, matching the other widths above)
                (Float32, Int16)  => emitln!(cx, "    {dst} = call i16 @llvm.fptosi.sat.i16.f32(float {value})"),
                (Float32, Uint16) => emitln!(cx, "    {dst} = call i16 @llvm.fptoui.sat.i16.f32(float {value})"),
                (Float64, Int16)  => emitln!(cx, "    {dst} = call i16 @llvm.fptosi.sat.i16.f64(double {value})"),
                (Float64, Uint16) => emitln!(cx, "    {dst} = call i16 @llvm.fptoui.sat.i16.f64(double {value})"),

                (f, t) => unreachable!("unsupported type extension from {f:?} to {t:?}"),
            };
            // emitln!(cx, "    {dst} = {inst} {from_ty_str} {} to {to_ty_str}", emit_value(val));
        }
        Splat { dst, val, ty, size } => {
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            let simd_ty = format!("<{size} x {}>", ty_str);
            emitln!(cx, "    {dst} = insertelement {simd_ty} undef, {ty_str} {}, i32 0", emit_value(val));
        }
        Select { dst, mask, a, b, ty } => {
            let Type::Simd(_, n) = &ty else { unreachable!("select on a non-vector {ty}") };
            let vt = emit_type(&ty, &cx.types, &cx.symbols);
            emitln!(cx, "    {dst} = select <{} x i1> {}, {vt} {}, {vt} {}",
                n.expect_lit(), emit_value(mask), emit_value(a), emit_value(b));
        }
        ExtractLane { dst, vec, index, index_ty, ty, size } => {
            let lane = emit_type(&ty, &cx.types, &cx.symbols);
            let idx = emit_type(&index_ty, &cx.types, &cx.symbols);
            emitln!(cx, "    {dst} = extractelement <{size} x {lane}> {}, {idx} {}", emit_value(vec), emit_value(index));
        }
        InsertLane { dst, vec, val, index, index_ty, ty, size } => {
            let lane = emit_type(&ty, &cx.types, &cx.symbols);
            let idx = emit_type(&index_ty, &cx.types, &cx.symbols);
            emitln!(cx, "    {dst} = insertelement <{size} x {lane}> {}, {lane} {}, {idx} {}",
                emit_value(vec), emit_value(val), emit_value(index));
        }
        Shuffle { dst, value_size, v0, v1, ty, size, mask } => {
            let ty_str = emit_type(&ty, &cx.types, &cx.symbols);
            let simd_ty = format!("<{} x {}>", value_size, ty_str);
            let mask = mask.into_iter().map(|i| format!("i32 {}", i)).collect::<Vec<_>>().join(", ");
            emitln!(cx, "    {dst} = shufflevector {simd_ty} {v0}, {simd_ty} {v1}, <{size} x i32> <{mask}>");
        }
    };
}

/// Whether a value of `ty` is a float or a vector of floats: the only results
/// LLVM allows fast-math flags on.
fn is_float_valued(ty: &Type<'_>) -> bool {
    match ty {
        Type::Float32 | Type::Float64 => true,
        Type::Simd(elem, _) => matches!(elem.as_ref(), Type::Float32 | Type::Float64),
        _ => false,
    }
}

fn emit_terminator<'a>(cx: &mut EmitCtx<'a, '_, '_>, term: Terminator<'a>) {
    use Terminator::*;

    match term {
        Return(None) => match cx.sret_direct.clone() {
            // Direct struct return: the body wrote the result into the slot; pull
            // the coerced registers back out and return them by value.
            Some((slot, regs, struct_size)) => {
                let pairs = emit_struct_to_regs(cx, &slot.to_string(), &regs, struct_size);
                if pairs.len() == 1 {
                    let (ty, v) = &pairs[0];
                    emitln!(cx, "    ret {ty} {v}");
                } else {
                    let agg_ty = coerced_aggregate_ty(&regs);
                    let mut cur = "undef".to_string();
                    for (i, (ty, v)) in pairs.iter().enumerate() {
                        let next = cx.abi_tmp();
                        emitln!(cx, "    {next} = insertvalue {agg_ty} {cur}, {ty} {v}, {i}");
                        cur = next;
                    }
                    emitln!(cx, "    ret {agg_ty} {cur}");
                }
            }
            None => emitln!(cx, "    ret void"),
        },
        Return(Some((value, ty))) => emitln!(cx, "    ret {} {}", emit_type(&ty, &cx.types, &cx.symbols), emit_value(value)),
        Jump(label) => emitln!(cx, "    br label %{label}"),
        Branch { cond, then_block, else_block } =>
            emitln!(cx, "    br i1 {}, label %{then_block}, label %{else_block}", emit_value(cond)),
        Switch { value, value_ty, default, cases } => {
            let ty = emit_type(&value_ty, &cx.types, &cx.symbols);
            let arms = cases.iter()
                .map(|(c, b)| format!("{ty} {}, label %{b}", emit_value(Value::Const(c.clone()))))
                .collect::<Vec<_>>()
                .join(" ");
            emitln!(cx, "    switch {ty} {}, label %{default} [ {arms} ]", emit_value(value));
        }
        Unreachable => emitln!(cx, "    unreachable"),
    }
}

fn emit_block<'a>(cx: &mut EmitCtx<'a, '_, '_>, block: BasicBlock<'a>) {
    emit_raw_ln!(cx, "  {}:", block.id);
    for spanned in block.instructions {
        if let (Some(dbg), Some(sp)) = (cx.debug.as_mut(), cx.current_subprogram) {
            cx.current_dbg_loc = Some(dbg.location(sp, spanned.span));
        }
        emit_inst(cx, spanned.inst);
    }
    if let Some(terminator) = block.terminator {
        if let (Some(dbg), Some(sp)) = (cx.debug.as_mut(), cx.current_subprogram) {
            cx.current_dbg_loc = Some(dbg.location(sp, block.terminator_span));
        }
        emit_terminator(cx, terminator);
    } else {
        panic!("block {} has no terminator", block.id);
    }
    cx.current_dbg_loc = None;
}

/// The bit width of an index type that is unsigned *and* narrower than a
/// pointer - the only case where LLVM's implicit sign-extension of a gep index
/// is the wrong widening. `None` for a signed index (sign-extension is right)
/// and for a 64-bit one (already pointer width, nothing to widen).
fn unsigned_narrow_index(ty: &Type<'_>) -> Option<u32> {
    match ty {
        Type::Uint8 => Some(8),
        Type::Uint16 => Some(16),
        Type::Uint32 => Some(32),
        _ => None,
    }
}

/// The `, align N` suffix for a `load`/`store`/`alloca`, or nothing at all.
///
/// When omitted, LLVM derives alignment from the target data layout. Explicit
/// alignment wins. The ABI pack/unpack helpers keep `align 1` because they may
/// access eightbytes through a less-aligned struct.
fn align_suffix(align: Option<usize>) -> String {
    align.map(|n| format!(", align {n}")).unwrap_or_default()
}

/// Format an optional extension attribute for a parameter (`" zeroext"` / `""`).
fn ext_suffix(ext: Option<&'static str>) -> &'static str {
    match ext {
        Some("zeroext") => " zeroext",
        Some("signext") => " signext",
        _ => "",
    }
}

/// Format an optional extension attribute for a return type (`"zeroext "` / `""`).
fn ext_prefix(ext: Option<&'static str>) -> &'static str {
    match ext {
        Some("zeroext") => "zeroext ",
        Some("signext") => "signext ",
        _ => "",
    }
}

/// Emit loads pulling each coerced piece of a Direct-class struct out of the
/// storage at `struct_ptr`, returning the `(llvm_type, value)` pairs to pass or
/// return. When a coerced piece is wider than the remaining bytes of
/// `struct_size` (e.g. AAPCS64 `i64` / `[2 x i64]` on smaller composites), we
/// copy only the in-bounds bytes into a scratch entry-block `alloca` first.
fn emit_struct_to_regs<'a>(
    cx: &mut EmitCtx<'a, '_, '_>,
    struct_ptr: &str,
    regs: &[Reg],
    struct_size: usize,
) -> Vec<(String, String)> {
    regs.iter().enumerate().map(|(i, r)| {
        let ty = r.to_llvm();
        let piece_size = r.byte_size();
        let offset = i * 8;
        let ptr = gep_byte_offset(cx, struct_ptr, offset);
        let val = cx.abi_tmp();
        if offset + piece_size > struct_size {
            let copy_bytes = struct_size.saturating_sub(offset);
            let scratch = cx.add_entry_alloca(&ty, Some(8));
            if copy_bytes > 0 {
                cx.require_memcpy();
                emitln!(cx, "    call void @llvm.memcpy.p0.p0.i64(ptr align 1 {scratch}, ptr align 1 {ptr}, i64 {copy_bytes}, i1 false)");
            }
            emitln!(cx, "    {val} = load {ty}, ptr {scratch}, align 8");
        } else {
            emitln!(cx, "    {val} = load {ty}, ptr {ptr}, align 1");
        }
        (ty.into_owned(), val)
    }).collect()
}

/// Emit stores writing each coerced `value` into the struct storage at
/// `struct_ptr` - the inverse of `emit_struct_to_regs`. Uses a scratch
/// entry-block `alloca` + exact-size `memcpy` when a coerced piece is wider
/// than the remaining bytes of `struct_size`.
fn emit_regs_to_struct<'a>(
    cx: &mut EmitCtx<'a, '_, '_>,
    struct_ptr: &str,
    regs: &[Reg],
    values: &[String],
    struct_size: usize,
) {
    for (i, (r, v)) in regs.iter().zip(values).enumerate() {
        let ty = r.to_llvm();
        let piece_size = r.byte_size();
        let offset = i * 8;
        let ptr = gep_byte_offset(cx, struct_ptr, offset);
        if offset + piece_size > struct_size {
            let copy_bytes = struct_size.saturating_sub(offset);
            let scratch = cx.add_entry_alloca(&ty, Some(8));
            emitln!(cx, "    store {ty} {v}, ptr {scratch}, align 8");
            if copy_bytes > 0 {
                cx.require_memcpy();
                emitln!(cx, "    call void @llvm.memcpy.p0.p0.i64(ptr align 1 {ptr}, ptr align 1 {scratch}, i64 {copy_bytes}, i1 false)");
            }
        } else {
            emitln!(cx, "    store {ty} {v}, ptr {ptr}, align 1");
        }
    }
}

/// A pointer at byte `offset` within `struct_ptr`. Offset 0 reuses the base
/// pointer directly.
fn gep_byte_offset<'a>(cx: &mut EmitCtx<'a, '_, '_>, struct_ptr: &str, offset: usize) -> String {
    if offset == 0 {
        return struct_ptr.to_string();
    }
    let ptr = cx.abi_tmp();
    emitln!(cx, "    {ptr} = getelementptr i8, ptr {struct_ptr}, i64 {offset}");
    ptr
}

fn emit_function<'a>(cx: &mut EmitCtx<'a, '_, '_>, func: Function<'a>) {
    let mut export = false;
    // `@fastmath` is per function: without this reset the previous function's
    // flags would ride along into every one emitted after it
    cx.current_fast_math_flags = FastMathFlags::default();

    // Emit asynchronous unwind tables on every defined function so native stack
    // walkers (WinDbg, crashpad/minidumper, lldb, gdb, perf) can unwind through
    // Haven frames even under `-O3` with frame pointers omitted.
    let mut attrs: Vec<&str> = vec!["uwtable(async)"];
    for a in &func.attributes {
        match (a.value.name, a.value.scalar()) {
            // a list has no single scalar, so this arm reads every value
            ("fastmath", _) => {
                for flag in a.value.values() {
                    let bits = FastMathFlags::from_name(flag)
                        .unwrap_or_else(|| unreachable!("`@fastmath({flag})` passed attribute validation"));
                    cx.current_fast_math_flags = cx.current_fast_math_flags.union(bits);
                }
            }
            // the value sets below are the ones `ast::KNOWN_ATTRIBUTES` admits;
            // anything else was rejected as a diagnostic long before codegen
            ("inline", Some("always")) => attrs.push("alwaysinline"),
            ("inline", Some("never"))  => attrs.push("noinline"),
            ("inline", v) => unreachable!("`@inline({v:?})` passed attribute validation"),

            ("export", None) => { export = true; }
            ("export", v) => unreachable!("`@export({v:?})` passed attribute validation"),

            _ => {}
        }
    }
    let linkage = if export { "dso_local dllexport" } else { "internal" };
    let attrs_str = format!(" {}", attrs.join(" "));

    // Build the parameter list, coercing by-value Direct structs into their
    // eightbyte registers. Each such struct also needs entry glue that rebuilds
    // it into the `ptr` register the MIL body expects - recorded here, emitted
    // once inside the entry block below.
    let mut sig_params: Vec<String> = Vec::new();
    let mut param_rebuilds: Vec<(Register, Type<'a>, Vec<Reg>, Vec<String>)> = Vec::new();
    for (reg, ty) in &func.params {
        let noalias = if func.noalias_params.contains(reg) { " noalias" } else { "" };
        match ty {
            _ if cx.is_aggregate_ty(ty) => match cx.abi_of(ty) {
                Abi::Direct(regs) => {
                    let names: Vec<String> = regs.iter().map(|_| cx.abi_tmp()).collect();
                    for (r, n) in regs.iter().zip(&names) {
                        sig_params.push(format!("{} {n}", r.to_llvm()));
                    }
                    param_rebuilds.push((*reg, ty.clone(), regs, names));
                }
                // Memory aggregate: received as a `byval` pointer - the caller's
                // copy, which this frame owns. (The MIL body still copies it into
                // a local on entry; harmless, just a second copy.)
                Abi::Memory => sig_params.push(format!(
                    "ptr byval({}) align {} {reg}", cx.abi_storage_ty(ty), cx.abi_align(ty))),
                // AAPCS64 indirect aggregate: received as a plain `ptr` to the
                // caller-allocated copy (no `byval`).
                Abi::Indirect => sig_params.push(format!(
                    "ptr align {} {reg}", cx.abi_align(ty))),
            },
            _ => {
                let ext = ext_suffix(cx.scalar_ext(ty));
                let llvm_ty = emit_type(ty, &cx.types, &cx.symbols);
                // `noalias` is only valid on a plain `ptr`. A fat pointer such
                // as `*any T` lowers to `{ ptr, ptr }` and must not get it.
                let noalias = if llvm_ty == "ptr" { noalias } else { "" };
                sig_params.push(format!("{llvm_ty}{noalias}{ext} {reg}"));
            }
        }
    }

    // Return type: a Direct struct returns its coerced aggregate (no sret param);
    // a Memory/Indirect struct keeps the sret out-pointer; anything else is itself.
    let ret_ty_str = match &func.sret {
        Some((reg, ret_ty)) => match cx.abi_of(ret_ty) {
            Abi::Direct(regs) => {
                // The slot the body writes into is now a local, not a parameter;
                // record it so each `ret` loads and returns the coerced value.
                let size = cx.abi_size(ret_ty);
                cx.sret_direct = Some((*reg, regs.clone(), size));
                coerced_aggregate_ty(&regs)
            }
            Abi::Memory | Abi::Indirect => {
                cx.sret_direct = None;
                sig_params.insert(0, format!("ptr sret({}) align {} {reg}",
                    cx.abi_storage_ty(ret_ty), cx.abi_align(ret_ty)));
                "void".to_string()
            }
        },
        None => {
            cx.sret_direct = None;
            // a `!`-returning proc never returns; LLVM has no bottom type, so its
            // signature return type is `void` (the body ends in `unreachable`).
            match func.return_type {
                Type::Never => "void".to_string(),
                ref ty if ty.is_unit() => "void".to_string(),
                ref ty => format!(
                    "{}{}",
                    ext_prefix(cx.scalar_ext(ty)),
                    emit_type(ty, &cx.types, &cx.symbols),
                ),
            }
        }
    };

    let sp = cx.debug.as_mut().map(|dbg| {
        dbg.create_subprogram(func.name, func.span, !export)
    });
    cx.current_subprogram = sp;
    let dbg_header = sp.map(|s| format!(" !dbg !{}", s.sp_id)).unwrap_or_default();

    let params_str = sig_params.join(", ");
    emit_raw_ln!(cx, "define {linkage} {ret_ty_str} @{}({params_str}){attrs_str}{dbg_header} {{", ir_symbol(func.name));

    // Buffer the preamble and block bodies so any ABI scratch allocas requested
    // during lowering (`Indirect` caller copies, padded register unpack/pack)
    // can be hoisted to the very start of the entry block.
    cx.entry_allocas.clear();
    let first_block = func.blocks.first().map(|b| b.id);

    let saved_buf = std::mem::take(&mut cx.buf);
    cx.current_dbg_loc = sp.map(|s| s.synthetic_loc);
    for (reg, ty, regs, names) in param_rebuilds {
        let size = cx.abi_size(&ty);
        emitln!(cx, "    {reg} = alloca {}", cx.abi_storage_ty(&ty));
        emit_regs_to_struct(cx, &reg.to_string(), &regs, &names, size);
    }
    if let Some((reg, _, _)) = &cx.sret_direct {
        // the slot's type for the alloca comes from func.sret
        let (_, ret_ty) = func.sret.as_ref().unwrap();
        emitln!(cx, "    {reg} = alloca {}", cx.abi_storage_ty(ret_ty));
    }
    cx.current_dbg_loc = None;
    let preamble_buf = std::mem::take(&mut cx.buf);

    func.blocks.into_iter().for_each(|block| emit_block(cx, block));
    let body_buf = std::mem::replace(&mut cx.buf, saved_buf);

    let entry_allocas = std::mem::take(&mut cx.entry_allocas);
    let has_preamble = !entry_allocas.is_empty() || !preamble_buf.is_empty();
    for line in entry_allocas {
        cx.buf.push_str(&line);
        cx.buf.push('\n');
    }
    cx.buf.push_str(&preamble_buf);
    if has_preamble
        && let Some(id) = first_block
    {
        cx.current_dbg_loc = sp.map(|s| s.synthetic_loc);
        emitln!(cx, "    br label %{id}");
        cx.current_dbg_loc = None;
    }
    cx.buf.push_str(&body_buf);
    emit_raw_ln!(cx, "}}");
    cx.sret_direct = None;
    cx.current_subprogram = None;
    cx.current_dbg_loc = None;
}

fn emit_extern<'a>(cx: &mut EmitCtx<'a, '_, '_>, ext: ExternDecl<'a>) {
    let is_llvm_intrinsic = ext.name.starts_with("llvm.");
    let attrs = ext.attributes.iter()
        .filter_map(|a| match (a.value.name, a.value.scalar()) {
            ("inline", Some("always")) => Some("alwaysinline"),
            ("inline", Some("never"))  => Some("noinline"),
            _ => None,
        }).collect::<Vec<_>>()
        .join(" ");
    let attrs_str = if attrs.is_empty() { String::new() } else { format!(" {attrs}") };

    let mut params: Vec<String> = ext.params.iter()
        .flat_map(|ty| abi_param_types(cx, ty, is_llvm_intrinsic))
        .collect();
    // A Memory/Indirect-class struct return uses a hidden leading sret pointer
    // and returns void - the same shape MIL lowers the matching call to.
    let ret_str = match &ext.return_type {
        _ if cx.is_aggregate_ty(&ext.return_type) => match cx.abi_of(&ext.return_type) {
            Abi::Direct(regs) => coerced_aggregate_ty(&regs),
            Abi::Memory | Abi::Indirect => {
                params.insert(0, format!("ptr sret({}) align {}",
                    cx.abi_storage_ty(&ext.return_type), cx.abi_align(&ext.return_type)));
                "void".to_string()
            }
        },
        Type::Never => "void".to_string(),
        ty if ty.is_unit() => "void".to_string(),
        ty => format!(
            "{}{}",
            if is_llvm_intrinsic { "" } else { ext_prefix(cx.scalar_ext(ty)) },
            emit_type(ty, &cx.types, &cx.symbols),
        ),
    };
    let fixed_count = ext.params.len();
    if ext.variadic {
        params.push("...".to_string());
    }
    let params_joined = params.join(", ");
    if ext.variadic {
        cx.variadic_externs.insert(ext.name.to_string(), (fixed_count, format!("({params_joined})")));
    }
    emitln!(cx, "declare {ret_str} @{}({params_joined}){attrs_str}", ir_symbol(ext.name));
}

/// The LLVM parameter type(s) for a single source-level parameter of type `ty`.
/// A by-value Direct struct expands into its coerced registers; a Memory struct
/// is one `byval` pointer; an Indirect struct is one plain `ptr`; anything else
/// is one type with its target-required extension attribute.
fn abi_param_types<'a>(cx: &EmitCtx<'a, '_, '_>, ty: &Type<'a>, is_llvm_intrinsic: bool) -> Vec<String> {
    match ty {
        _ if cx.is_aggregate_ty(ty) => match cx.abi_of(ty) {
            Abi::Direct(regs) => regs.iter().map(|r| r.to_llvm().to_string()).collect(),
            Abi::Memory => vec![format!("ptr byval({}) align {}",
                cx.abi_storage_ty(ty), cx.abi_align(ty))],
            Abi::Indirect => vec![format!("ptr align {}", cx.abi_align(ty))],
        },
        _ => {
            let ext = if is_llvm_intrinsic { "" } else { ext_suffix(cx.scalar_ext(ty)) };
            vec![format!("{}{ext}", emit_type(ty, &cx.types, &cx.symbols))]
        }
    }
}

/// Emit a byte blob as the body of an LLVM `c"..."` string constant.
/// Printable ASCII passes through and everything else is emitted as a `\XX` hex escape.
fn emit_string_blob(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b == b'"' || b == b'\\' || !(0x20..=0x7e).contains(&b) {
            out.push_str(&format!("\\{:02X}", b));
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Render a global's constant initializer as an LLVM constant expression (the
/// text after the type in `@g = constant <ty> <init>`).
///
/// A slice's elements cannot sit inline in its `{ ptr, i64 }` slot, so each
/// `ConstInit::Slice` adds a private constant array to `hoisted` (one full
/// `@.cslice.N = ...` line) and is rendered as that array's address and length.
fn emit_const_init<'a>(
    init: &ConstInit<'a>,
    types: &TypeTable<'a>,
    symbols: &HashMap<DefId, &'a str>,
    hoisted: &mut Vec<String>,
) -> String {
    let elem_list = |elem_ty: &Type<'a>, elems: &[ConstInit<'a>], hoisted: &mut Vec<String>| {
        elems.iter()
            .map(|init| format!("{} {}", emit_field_type(elem_ty, types, symbols), emit_const_init(init, types, symbols, hoisted)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match init {
        ConstInit::Scalar(c) => emit_value(Value::Const(c.clone())),
        // `{ <fty> <finit>, ... }` - the surrounding type (`%Name`) is emitted by
        // the caller, and each field carries its own inline type.
        ConstInit::Struct(fields) => {
            let body = fields.iter()
                .map(|(ty, init)| format!("{} {}", emit_field_type(ty, types, symbols), emit_const_init(init, types, symbols, hoisted)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{ {body} }}")
        }
        // `[ <ety> e0, <ety> e1, ... ]` - the surrounding `[N x <ety>]` type is
        // emitted by the caller (top-level global or enclosing struct field).
        ConstInit::Array(elem_ty, elems) => format!("[{}]", elem_list(elem_ty, elems, hoisted)),
        // `{ ptr @.cslice.N, i64 len }` - the elements go into their own private
        // array first (nested slices hoist theirs before this one).
        ConstInit::Slice(elem_ty, elems) => {
            let body = elem_list(elem_ty, elems, hoisted);
            let name = format!(".cslice.{}", hoisted.len());
            hoisted.push(format!("@{name} = private unnamed_addr constant [{} x {}] [{body}]",
                elems.len(), emit_field_type(elem_ty, types, symbols)));
            format!("{{ ptr @{name}, i64 {} }}", elems.len())
        }
        // a function's address is written as the bare symbol
        ConstInit::FnAddr(name) => format!("@{}", ir_symbol(name)),
    }
}

fn emit_module<'a>(cx: &mut EmitCtx<'a, '_, '_>, module: Module<'a>) {
    // read-only global blobs backing string literals (@.str.N)
    for (i, bytes) in module.strings.iter().enumerate() {
        emitln!(cx, "@.str.{i} = private unnamed_addr constant [{} x i8] c\"{}\"",
            bytes.len(), emit_string_blob(bytes));
    }
    if !module.strings.is_empty() {
        emitln!(cx, "");
    }

    // typecheck rejected unknown field types so there can be no forward reference
    // to a not yet declared struct
    for def in &module.structs {
        let body = module.types[def].fields.iter()
            .map(|(_, ty)| emit_field_type(ty, &module.types, &module.symbols))
            .collect::<Vec<_>>()
            .join(", ");
        emitln!(cx, "%{} = type {{ {body} }}", ir_symbol(module.symbols[def]));
    }
    if !module.structs.is_empty() {
        emitln!(cx, "");
    }

    // module-level constants. `@export` gets external (dllexport) linkage so a
    // host can resolve the symbol; everything else stays `internal`.
    // The element arrays behind const slices follow them; LLVM allows a global
    // to name one defined further down.
    let mut hoisted = Vec::new();
    for g in &module.globals {
        let linkage = if g.export { "dso_local dllexport constant" } else { "internal constant" };
        let init = emit_const_init(&g.init, &module.types, &module.symbols, &mut hoisted);
        emitln!(cx, "@{} = {linkage} {} {init}",
            ir_symbol(g.name), emit_field_type(&g.ty, &module.types, &module.symbols));
    }
    for line in &hoisted {
        emitln!(cx, "{line}");
    }
    if !module.globals.is_empty() {
        emitln!(cx, "");
    }

    // an intrinsic the prelude below already declares (the saturating casts
    // `numerical_cast` uses) must not be declared a second time: LLVM rejects a
    // redefinition even when the two agree.
    // ...nor may an extern that an `@export` fn of this program defines (a
    // core-only program's `rt_abort`): the definition stands in for it.
    let defined: std::collections::HashSet<&str> =
        module.functions.iter().map(|f| f.name).collect();
    cx.declared_syms.extend(defined.iter().map(|s| (*s).to_string()));
    module.externs.into_iter()
        .filter(|ext| !PREPEND.contains(&format!("@{}(", ext.name)))
        .filter(|ext| !defined.contains(ext.name))
        .for_each(|ext| {
            cx.declared_syms.insert(ext.name.to_string());
            emit_extern(cx, ext);
        });
    module.functions.into_iter().for_each(|func| emit_function(cx, func));
}

/// How one lane converts in a vector `numerical_cast`: the same choice the
/// scalar table in `Extend` makes, by width and signedness.
enum LaneCast {
    /// a plain instruction: `bitcast`, `trunc`, `sext`, `zext`, `fpext`, ...
    Op(&'static str),
    /// float to integer, saturating like the scalar cast: `fptosi` / `fptoui`
    Sat(&'static str),
}

fn lane_cast(from: &Type, to: &Type) -> LaneCast {
    use Type::*;
    let int_bits = |t: &Type| match t {
        Int8 | Uint8 => Some(8), Int16 | Uint16 => Some(16),
        Int32 | Uint32 => Some(32), Int64 | Uint64 => Some(64),
        _ => None,
    };
    let signed = |t: &Type| matches!(t, Int8 | Int16 | Int32 | Int64);
    match (from, to) {
        (Bool, t) if int_bits(t).is_some() => LaneCast::Op("sext"),
        (Float32, Float32) | (Float64, Float64) => LaneCast::Op("bitcast"),
        (Float32, Float64) => LaneCast::Op("fpext"),
        (Float64, Float32) => LaneCast::Op("fptrunc"),
        (Float32 | Float64, t) if int_bits(t).is_some() =>
            LaneCast::Sat(if signed(t) { "fptosi" } else { "fptoui" }),
        (f, Float32 | Float64) if int_bits(f).is_some() =>
            LaneCast::Op(if signed(f) { "sitofp" } else { "uitofp" }),
        (f, t) => match (int_bits(f), int_bits(t)) {
            (Some(a), Some(b)) if a == b => LaneCast::Op("bitcast"),
            (Some(a), Some(b)) if a > b => LaneCast::Op("trunc"),
            (Some(_), Some(_)) => LaneCast::Op(if signed(f) { "sext" } else { "zext" }),
            _ => unreachable!("unsupported vector lane cast from {f:?} to {t:?}"),
        },
    }
}

/// The type part of an overloaded intrinsic name for one lane: `i32`, `f32`, ...
fn lane_suffix(t: &Type) -> &'static str {
    use Type::*;
    match t {
        Int8 | Uint8 => "i8", Int16 | Uint16 => "i16", Int32 | Uint32 => "i32", Int64 | Uint64 => "i64",
        Float32 => "f32", Float64 => "f64",
        other => unreachable!("not a vector lane type: {other:?}"),
    }
}

// I hope LLVM will optimize these away if it's not used
const PREPEND: &str = r#"
; casts (for numeric_cast)
declare i32 @llvm.fptosi.sat.i32.f32(float)
declare i32 @llvm.fptoui.sat.i32.f32(float)
declare i64 @llvm.fptosi.sat.i64.f32(float)
declare i64 @llvm.fptoui.sat.i64.f32(float)
declare i32 @llvm.fptosi.sat.i32.f64(double)
declare i32 @llvm.fptoui.sat.i32.f64(double)
declare i64 @llvm.fptosi.sat.i64.f64(double)
declare i64 @llvm.fptoui.sat.i64.f64(double)
declare i16 @llvm.fptosi.sat.i16.f32(float)
declare i16 @llvm.fptoui.sat.i16.f32(float)
declare i16 @llvm.fptosi.sat.i16.f64(double)
declare i16 @llvm.fptoui.sat.i16.f64(double)
declare i8 @llvm.fptosi.sat.i8.f32(float)
declare i8 @llvm.fptoui.sat.i8.f32(float)
declare i8 @llvm.fptosi.sat.i8.f64(double)
declare i8 @llvm.fptoui.sat.i8.f64(double)

"#;

/// Extract the bare symbol name from a `declare ... @name(...)` line.
fn decl_symbol(decl: &str) -> Option<&str> {
    let after_at = decl.split_once('@')?.1;
    Some(after_at.split_once('(')?.0)
}

pub struct EmitOptions<'f, 's> {
    pub target: TargetSpec,
    pub debug: Option<DebugOptions<'f, 's>>,
}

pub fn emit<'a>(module: Module<'a>) -> String {
    emit_for_target(module, abi::host_target())
}

pub fn emit_for_target<'a>(module: Module<'a>, target: TargetSpec) -> String {
    emit_with_options(module, EmitOptions { target, debug: None })
}

pub fn emit_with_options<'a>(module: Module<'a>, options: EmitOptions<'_, '_>) -> String {
    let mut header = "; ModuleID = 'compiled_module'\n".to_string();
    header.push_str(PREPEND.trim_start());

    // Layouts + symbols, for ABI classification and `%Name` references.
    let types = module.types.clone();
    let symbols = module.symbols.clone();
    let unions: UnionTable = module.enum_unions.clone();
    let debug = options.debug.as_ref().map(|d| DebugEmitter::new(options.target, d));

    let mut cx = EmitCtx {
        buf: header,
        target: options.target,
        current_fast_math_flags: FastMathFlags::default(),
        types,
        symbols,
        unions,
        abi_ctr: 0,
        entry_allocas: Vec::new(),
        sret_direct: None,
        extra_decls: std::collections::BTreeSet::new(),
        declared_syms: std::collections::HashSet::new(),
        variadic_externs: HashMap::new(),
        debug,
        current_subprogram: None,
        current_dbg_loc: None,
    };
    emit_module(&mut cx, module);
    for decl in std::mem::take(&mut cx.extra_decls) {
        let already_declared = decl_symbol(&decl)
            .is_some_and(|sym| cx.declared_syms.contains(sym) || PREPEND.contains(&format!("@{sym}(")));
        if !already_declared && !PREPEND.contains(&decl) {
            cx.buf.push_str(&decl);
            cx.buf.push('\n');
        }
    }
    if let Some(dbg) = cx.debug.take() {
        dbg.finish(&mut cx.buf);
    }
    cx.buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn ext<'a>(name: &'a str, params: Vec<Type<'a>>, return_type: Type<'a>) -> ExternDecl<'a> {
        ExternDecl { name, attributes: vec![], params, return_type, variadic: false }
    }

    fn forward_agg<'a>(name: &'a str, callee: &'a str, ty: Type<'a>) -> Function<'a> {
        Function {
            name, span: Span::unknown(), attributes: vec![],
            params: vec![(Register(0), ty.clone())],
            noalias_params: HashSet::new(),
            return_type: Type::unit(),
            sret: Some((Register(1), ty.clone())),
            array_literals: vec![],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                instructions: vec![SpannedInst {
                    inst: Inst::Call {
                        dst: None,
                        callee: Callee::Direct(callee),
                        args: vec![(Value::Reg(Register(0)), ty.clone())],
                        return_type: Type::unit(),
                        sret: Some((Register(1), ty)),
                    },
                    span: Span::unknown(),
                }],
                terminator: Some(Terminator::Return(None)),
                terminator_span: Span::unknown(),
            }],
        }
    }

    fn sample_module<'a>() -> Module<'a> {
        let (stereo_id, big_id, vec4i_id, int3_id) = (DefId(1), DefId(2), DefId(3), DefId(4));
        let types: TypeTable<'a> = HashMap::from([
            (stereo_id, TypeInfo::struct_(vec![("l", Type::Float32), ("r", Type::Float32)])),
            (big_id, TypeInfo::struct_(vec![("a", Type::Int64), ("b", Type::Int64), ("c", Type::Int64)])),
            (vec4i_id, TypeInfo::struct_(vec![("v", Type::Simd(Box::new(Type::Int32), ConstVal::Lit(4)))])),
            (int3_id, TypeInfo::struct_(vec![("a", Type::Int32), ("b", Type::Int32), ("c", Type::Int32)])),
        ]);
        let symbols: HashMap<DefId, &'a str> = HashMap::from([
            (stereo_id, "Stereo"), (big_id, "Big"), (vec4i_id, "Vec4i"), (int3_id, "Int3"),
        ]);
        let (stereo_ty, big_ty, vec4i_ty, int3_ty) =
            (Type::named(stereo_id), Type::named(big_id), Type::named(vec4i_id), Type::named(int3_id));
        let narrow = vec![Type::Bool, Type::Int8, Type::Uint8, Type::Int16, Type::Uint16];

        Module {
            externs: vec![
                ext("c_bool_i8", narrow.clone(), Type::Bool),
                ext("c_stereo", vec![stereo_ty.clone()], stereo_ty),
                ext("c_big", vec![big_ty.clone()], big_ty.clone()),
                ext("c_vec4i", vec![vec4i_ty.clone()], vec4i_ty),
                ext("c_int3", vec![int3_ty.clone()], int3_ty.clone()),
            ],
            functions: vec![
                Function {
                    name: "call_narrow", span: Span::unknown(), attributes: vec![],
                    params: narrow.iter().enumerate().map(|(i, t)| (Register(i), t.clone())).collect(),
                    noalias_params: HashSet::new(),
                    return_type: Type::Bool, sret: None, array_literals: vec![],
                    blocks: vec![BasicBlock {
                        id: BlockId(0),
                        instructions: vec![SpannedInst {
                            inst: Inst::Call {
                                dst: Some(Register(5)), callee: Callee::Direct("c_bool_i8"),
                                args: narrow.iter().enumerate().map(|(i, t)| (Value::Reg(Register(i)), t.clone())).collect(),
                                return_type: Type::Bool, sret: None,
                            },
                            span: Span::unknown(),
                        }],
                        terminator: Some(Terminator::Return(Some((Value::Reg(Register(5)), Type::Bool)))),
                        terminator_span: Span::unknown(),
                    }],
                },
                forward_agg("call_big", "c_big", big_ty),
                forward_agg("call_int3", "c_int3", int3_ty),
            ],
            structs: vec![stereo_id, big_id, vec4i_id, int3_id],
            types, symbols, globals: vec![], strings: vec![], enum_unions: HashMap::new(),
        }
    }

    #[test]
    fn emit_darwin_arm64_abi() {
        let ir = emit_for_target(sample_module(), TargetSpec::from_triple("aarch64-apple-macos").unwrap());
        assert!(ir.contains("declare zeroext i1 @c_bool_i8(i1 zeroext, i8 signext, i8 zeroext, i16 signext, i16 zeroext)"));
        assert!(ir.contains("define internal zeroext i1 @call_narrow(i1 zeroext %t0, i8 signext %t1, i8 zeroext %t2, i16 signext %t3, i16 zeroext %t4)"));
        assert!(ir.contains("call zeroext i1 @c_bool_i8(i1 zeroext %t0, i8 signext %t1, i8 zeroext %t2, i16 signext %t3, i16 zeroext %t4)"));
        assert!(ir.contains("declare [2 x float] @c_stereo([2 x float])"));
        assert!(ir.contains("declare [1 x <2 x i64>] @c_vec4i([1 x <2 x i64>])"));
        assert!(ir.contains("declare void @c_big(ptr sret(%Big) align 8, ptr align 8)"));
        assert!(ir.contains("define internal void @call_big(ptr sret(%Big) align 8 %t1, ptr align 8 %t0)"));
        assert!(!ir.contains("byval(%Big)"));
        assert!(ir.contains("call void @llvm.memcpy.p0.p0.i64(ptr align 8 %abi.0, ptr align 8 %t0, i64 24, i1 false)"));
        assert!(ir.contains("declare [2 x i64] @c_int3([2 x i64])"));
        assert!(ir.contains("i64 12, i1 false"));
    }

    #[test]
    fn emit_linux_arm64_abi_omits_scalar_ext() {
        let ir = emit_for_target(sample_module(), TargetSpec::from_triple("aarch64-unknown-linux-gnu").unwrap());
        assert!(ir.contains("declare i1 @c_bool_i8(i1, i8, i8, i16, i16)"));
        assert!(ir.contains("define internal i1 @call_narrow(i1 %t0, i8 %t1, i8 %t2, i16 %t3, i16 %t4)"));
        assert!(ir.contains("declare [2 x float] @c_stereo([2 x float])"));
        assert!(ir.contains("declare void @c_big(ptr sret(%Big) align 8, ptr align 8)"));
        assert!(!ir.contains("byval(%Big)"));
    }

    #[test]
    fn emit_linux_x64_and_win64_abi() {
        let x64 = emit_for_target(sample_module(), TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap());
        assert!(x64.contains("declare zeroext i1 @c_bool_i8(i1 zeroext, i8 signext, i8 zeroext, i16 signext, i16 zeroext)"));
        assert!(x64.contains("declare <2 x float> @c_stereo(<2 x float>)"));
        assert!(x64.contains("declare <2 x i64> @c_vec4i(<2 x i64>)"));
        assert!(x64.contains("declare void @c_big(ptr sret(%Big) align 8, ptr byval(%Big) align 8)"));

        let win = emit_for_target(sample_module(), TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap());
        assert!(win.contains("declare zeroext i1 @c_bool_i8(i1 zeroext, i8, i8, i16, i16)"));
        assert!(win.contains("declare i64 @c_stereo(i64)"));
        assert!(win.contains("declare void @c_big(ptr sret(%Big) align 8, ptr byval(%Big) align 8)"));
    }

    #[test]
    fn prepend_declares_i16_sat_casts_and_extra_decls_deduplicate_externs() {
        let mut m = sample_module();
        // User extern declaring llvm.memcpy must not be duplicated by extra_decls.
        m.externs.push(ext(
            "llvm.memcpy.p0.p0.i64",
            vec![Type::Pointer(Box::new(Type::Opaque)), Type::Pointer(Box::new(Type::Opaque)), Type::Uint64, Type::Bool],
            Type::unit(),
        ));
        let ir = emit_for_target(m, TargetSpec::from_triple("aarch64-apple-macos").unwrap());
        assert!(ir.contains("declare i16 @llvm.fptosi.sat.i16.f32(float)"));
        assert!(ir.contains("declare i16 @llvm.fptoui.sat.i16.f32(float)"));
        assert!(ir.contains("declare i16 @llvm.fptosi.sat.i16.f64(double)"));
        assert!(ir.contains("declare i16 @llvm.fptoui.sat.i16.f64(double)"));
        assert_eq!(ir.matches("@llvm.memcpy.p0.p0.i64(").filter(|_| true).count()
            - ir.matches("call void @llvm.memcpy.p0.p0.i64(").count(), 1);
    }

    #[test]
    fn emit_debug_info_dwarf_and_codeview() {
        let mut files = haven_common::diag::Files::new();
        let src = "fn call_narrow() {\n    c_bool_i8();\n}\n";
        let fid = files.add("/proj/src/main.hv".to_string(), src);

        let mut m = sample_module();
        m.functions[0].span = Span::new(fid, 0, 16);
        m.functions[0].blocks[0].instructions[0].span = Span::new(fid, 23, 34);
        m.functions[0].blocks[0].terminator_span = Span::new(fid, 23, 34);

        let linux = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        let dwarf_ir = emit_with_options(m.clone(), EmitOptions {
            target: linux,
            debug: Some(DebugOptions {
                files: &files,
                producer: "havenc 0.1.0",
                entry_file: fid,
                optimized: true,
            }),
        });
        assert!(dwarf_ir.contains("!llvm.dbg.cu = !{!1}"));
        assert!(dwarf_ir.contains("!\"Dwarf Version\", i32 4"));
        assert!(dwarf_ir.contains("!\"Debug Info Version\", i32 3"));
        assert!(!dwarf_ir.contains("!\"CodeView\""));
        assert!(dwarf_ir.contains("!DIFile(filename: \"main.hv\", directory: \"/proj/src\")"));
        assert!(dwarf_ir.contains("distinct !DICompileUnit("));
        assert!(dwarf_ir.contains("distinct !DISubprogram(name: \"call_narrow\""));
        assert!(dwarf_ir.contains("!DILocation(line: 2, column: 5, scope:"));
        assert!(dwarf_ir.contains("define internal zeroext i1 @call_narrow(")
            && dwarf_ir.contains(") uwtable(async) !dbg !"));

        let win_msvc = TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap();
        let cv_ir = emit_with_options(m.clone(), EmitOptions {
            target: win_msvc,
            debug: Some(DebugOptions {
                files: &files,
                producer: "havenc 0.1.0",
                entry_file: fid,
                optimized: false,
            }),
        });
        assert!(cv_ir.contains("!\"CodeView\", i32 1"));
        assert!(cv_ir.contains("!\"Debug Info Version\", i32 3"));
        assert!(!cv_ir.contains("!\"Dwarf Version\""));
        assert!(cv_ir.contains("distinct !DISubprogram(name: \"call_narrow\""));

        let no_dbg_ir = emit_for_target(m, linux);
        assert!(!no_dbg_ir.contains("!llvm.dbg.cu"));
        assert!(!no_dbg_ir.contains("!dbg"));
        assert!(no_dbg_ir.contains(") uwtable(async) {"));
    }
}
