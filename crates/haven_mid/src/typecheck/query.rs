//! Questions about a type that tools ask after checking, before any code is
//! generated: how big it is, and whether it owns anything that must be
//! destroyed. The compiler answers both for itself later, on monomorphized
//! types; these answer them on the checked program, where a generic type is
//! still its template plus arguments.

use std::collections::HashMap;

use haven_common::ast::{ConstVal, GenericArg, GenericParam, Type};
use haven_common::defs::{deinstance, DefId};
use haven_common::layout;

use super::context::Context;
use super::enums::payload_blob_type;
use super::generics::subst_param_type;

/// How deep a type may nest before we give up. A type that contains itself by
/// value is rejected by the checker, but these queries must not hang on one.
const MAX_DEPTH: usize = 64;

impl<'a> Context<'a> {
    /// The size and alignment in bytes of a value of `ty`, or `None` when it has
    /// no layout yet: a type parameter, an unresolved projection, `!`, a type
    /// a failed check left undecided, or a length still waiting for a const
    /// argument.
    pub fn layout_of(&self, ty: &Type<'a>) -> Option<(usize, usize)> {
        let closed = self.layout_closed(ty, 0)?;
        Some((layout::size_of(&closed, &self.types), layout::align_of(&closed, &self.types)))
    }

    /// Whether dropping a value of `ty` runs any destructor: it implements
    /// `Delete`, or something it holds inline does. `None` when that depends on
    /// a type parameter. Pointers own nothing, as in the ownership checker.
    pub fn needs_drop(&self, ty: &Type<'a>) -> Option<bool> {
        self.needs_drop_at(ty, 0)
    }

    fn needs_drop_at(&self, ty: &Type<'a>, depth: usize) -> Option<bool> {
        if depth > MAX_DEPTH {
            return None;
        }
        let ty = &deinstance(&self.instances, ty);
        let any = |tys: &mut dyn Iterator<Item = Type<'a>>| -> Option<bool> {
            let mut unknown = false;
            for t in tys {
                match self.needs_drop_at(&t, depth + 1) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => unknown = true,
                }
            }
            if unknown { None } else { Some(false) }
        };
        match ty {
            // a variable is left only by a check that failed: unknown.
            Type::Param(_) | Type::Path { .. } | Type::Var(_) => None,
            Type::Projection { .. } => match self.normalize_type(ty) {
                Ok(t) if !matches!(t, Type::Projection { .. }) => self.needs_drop_at(&t, depth + 1),
                _ => None,
            },
            Type::Array(inner, _) => self.needs_drop_at(inner, depth + 1),
            Type::Tuple(fields) => any(&mut fields.iter().cloned()),
            Type::Named { def, .. } => {
                if self.delete_trait.is_some_and(|d| self.implements(ty, d)) {
                    return Some(true);
                }
                let (types, consts) = self.bindings(ty);
                let sub = |t: &Type<'a>| subst_param_type(self, &types, &consts, t);
                if let Some(e) = self.enums.get(def) {
                    return any(&mut e.payloads.values().flatten().map(|(_, t)| sub(t)));
                }
                let info = self.types.get(def)?;
                any(&mut info.fields.iter().map(|(_, t)| sub(t)))
            }
            _ => Some(false),
        }
    }

    /// `ty` rewritten so that `layout` can measure it without the per-instance
    /// type table monomorphization would build: every generic struct becomes
    /// the tuple of its substituted fields, which lays out the same way, and
    /// every data enum the `{ tag, payload blob }` pair it is stored as.
    fn layout_closed(&self, ty: &Type<'a>, depth: usize) -> Option<Type<'a>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let ty = &deinstance(&self.instances, ty);
        let go = |t: &Type<'a>| self.layout_closed(t, depth + 1);
        Some(match ty {
            // a variable is left only by a check that failed: unknown.
            Type::Param(_) | Type::Path { .. } | Type::Never | Type::Var(_) => return None,
            Type::Projection { .. } => match self.normalize_type(ty) {
                Ok(t) if !matches!(t, Type::Projection { .. }) => return go(&t),
                _ => return None,
            },
            Type::Array(inner, n @ ConstVal::Lit(_)) => Type::Array(Box::new(go(inner)?), n.clone()),
            Type::Simd(inner, n @ ConstVal::Lit(_)) => Type::Simd(Box::new(go(inner)?), n.clone()),
            Type::Array(..) | Type::Simd(..) => return None,
            Type::Tuple(fields) => Type::Tuple(fields.iter().map(go).collect::<Option<_>>()?),
            Type::Named { def, .. } => {
                let (types, consts) = self.bindings(ty);
                let field = |t: &Type<'a>| go(&subst_param_type(self, &types, &consts, t));
                if let Some(e) = self.enums.get(def) {
                    if !e.has_payload {
                        return Some(e.repr.clone());
                    }
                    let (mut size, mut align) = (0, 1);
                    for fields in e.payloads.values() {
                        let payload = Type::Tuple(fields.iter().map(|(_, t)| field(t)).collect::<Option<_>>()?);
                        size = size.max(layout::size_of(&payload, &self.types));
                        align = align.max(layout::align_of(&payload, &self.types));
                    }
                    Type::Tuple(vec![e.repr.clone(), payload_blob_type(size, align)])
                } else {
                    let info = self.types.get(def)?;
                    Type::Tuple(info.fields.iter().map(|(_, t)| field(t)).collect::<Option<_>>()?)
                }
            }
            // scalars, pointers, functions, slices and `str` measure as they are:
            // what a pointer points at does not change its size.
            other => other.clone(),
        })
    }

    /// What each generic parameter of a named type's template is bound to by
    /// the arguments `ty` gives it.
    #[allow(clippy::type_complexity)]
    fn bindings(&self, ty: &Type<'a>) -> (HashMap<&'a str, Type<'a>>, HashMap<&'a str, ConstVal<'a>>) {
        let (mut types, mut consts) = (HashMap::new(), HashMap::new());
        let Type::Named { def, args } = ty else { return (types, consts) };
        let params = self.generic_params_of(*def);
        for (param, arg) in params.iter().zip(args) {
            match (param, arg) {
                (GenericParam::Type { name, .. }, GenericArg::Type(t)) => { types.insert(*name, t.clone()); }
                (GenericParam::Const(name, _), GenericArg::Const(cv)) => { consts.insert(*name, cv.clone()); }
                _ => {}
            }
        }
        (types, consts)
    }

    fn generic_params_of(&self, def: DefId) -> &[GenericParam<'a>] {
        self.generic_structs.get(&def)
            .or_else(|| self.generic_enums.get(&def))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}
