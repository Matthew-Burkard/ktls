//! Expression-level name resolution and approximate type inference.
//!
//! This is deliberately conservative: when a type cannot be determined with
//! reasonable confidence the result is `None` rather than a guess, so
//! navigation never jumps to an unrelated declaration.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::analysis::diagnostics::{LocalsCache, scope_at};
use crate::analysis::resolve::{Classifier, Resolved, Resolver, TypeScope, KOTLIN_DEFAULT_IMPORTS};
use crate::analysis::source::lower_type;
use crate::analysis::{FileData, Snapshot};
use crate::symbols::{Modifiers, Origin, Symbol, SymbolKind, TypeArg, TypeRef, Variance};
use crate::syntax::ast::{self, AstNode};
use crate::syntax::{SyntaxKind, SyntaxNode, SyntaxToken, TextRange};

pub type Subst = HashMap<String, TypeRef>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalKind {
    Val,
    Var,
    Parameter,
    LambdaParameter,
    /// The implicit `it` of a lambda.
    It,
    Function,
    Class,
}

/// A declaration that is not part of the project index (local to a body).
#[derive(Clone, Debug)]
pub struct LocalDef {
    pub name: String,
    pub kind: LocalKind,
    /// Where the name is declared (for `it`: the lambda's opening brace).
    pub name_range: TextRange,
    pub ty: Option<TypeRef>,
}

#[derive(Clone, Debug)]
pub enum Def {
    Symbol { sym: Symbol, subst: Subst },
    Local(LocalDef),
    Package(String),
}

impl Def {
    pub fn symbol(sym: Symbol) -> Def {
        Def::Symbol { sym, subst: Subst::new() }
    }
}

/// What the left side of a `.` denotes.
pub enum Qualifier {
    Value(TypeRef),
    Static(Classifier),
    Package(String),
    Unknown,
}

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// RAII recursion guard shared by all engines on this thread.
struct Guard;

impl Guard {
    fn enter() -> Option<Guard> {
        let d = DEPTH.get();
        if d > 48 {
            return None;
        }
        DEPTH.set(d + 1);
        Some(Guard)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        DEPTH.set(DEPTH.get() - 1);
    }
}

// ------------------------------------------------------------ type helpers

/// A library declaration marked `@LowPriorityInOverloadResolution`.
fn low_priority(d: &Def) -> bool {
    matches!(d, Def::Symbol { sym, .. } if sym.modifiers.has(Modifiers::LOW_PRIORITY))
}

pub fn strip(t: &TypeRef) -> &TypeRef {
    match t {
        TypeRef::Platform(inner) => strip(inner),
        other => other,
    }
}

pub fn fq_of(t: &TypeRef) -> Option<&str> {
    match strip(t) {
        TypeRef::Named { fq: Some(fq), .. } => Some(fq),
        TypeRef::Function { .. } => None,
        _ => None,
    }
}

fn args_of(t: &TypeRef) -> &[TypeArg] {
    match strip(t) {
        TypeRef::Named { args, .. } => args,
        _ => &[],
    }
}

pub fn non_null(t: TypeRef) -> TypeRef {
    match t {
        TypeRef::Named { name, fq, args, .. } => TypeRef::Named { name, fq, args, nullable: false },
        TypeRef::Function { receiver, params, ret, suspend, .. } => TypeRef::Function { receiver, params, ret, suspend, nullable: false },
        TypeRef::TypeParam { name, .. } => TypeRef::TypeParam { name, nullable: false },
        TypeRef::Platform(inner) => non_null(*inner),
        other => other,
    }
}

fn arg_type(a: &TypeArg) -> TypeRef {
    match a {
        TypeArg::Type { ty, .. } => ty.clone(),
        TypeArg::Star => TypeRef::named("kotlin.Any").nullable(true),
    }
}

pub fn substitute(t: &TypeRef, s: &Subst) -> TypeRef {
    if s.is_empty() {
        return t.clone();
    }
    match t {
        TypeRef::TypeParam { name, nullable } => match s.get(name) {
            Some(r) => r.clone().nullable(*nullable),
            None => t.clone(),
        },
        TypeRef::Named { name, fq, args, nullable } => TypeRef::Named {
            name: name.clone(),
            fq: fq.clone(),
            args: args
                .iter()
                .map(|a| match a {
                    TypeArg::Star => TypeArg::Star,
                    TypeArg::Type { variance, ty } => TypeArg::Type { variance: *variance, ty: substitute(ty, s) },
                })
                .collect(),
            nullable: *nullable,
        },
        TypeRef::Function { receiver, params, ret, suspend, nullable } => TypeRef::Function {
            receiver: receiver.as_ref().map(|r| Box::new(substitute(r, s))),
            params: params.iter().map(|p| substitute(p, s)).collect(),
            ret: Box::new(substitute(ret, s)),
            suspend: *suspend,
            nullable: *nullable,
        },
        TypeRef::Platform(inner) => TypeRef::Platform(Box::new(substitute(inner, s))),
        other => other.clone(),
    }
}

pub fn class_type(sym: &Symbol) -> TypeRef {
    TypeRef::Named {
        name: sym.fq_name.clone(),
        fq: Some(sym.fq_name.as_str().into()),
        args: sym
            .type_params
            .iter()
            .map(|tp| TypeArg::Type { variance: Variance::Invariant, ty: TypeRef::TypeParam { name: tp.name.clone(), nullable: false } })
            .collect(),
        nullable: false,
    }
}

/// Kotlin `FunctionN` / function types as (receiver, params, return).
fn function_parts(t: &TypeRef) -> Option<(Option<TypeRef>, Vec<TypeRef>, TypeRef)> {
    match strip(t) {
        TypeRef::Function { receiver, params, ret, .. } => Some((receiver.as_deref().cloned(), params.clone(), (**ret).clone())),
        TypeRef::Named { fq: Some(fq), args, .. } if fq.starts_with("kotlin.Function") && !args.is_empty() => {
            let mut tys: Vec<TypeRef> = args.iter().map(arg_type).collect();
            let ret = tys.pop().unwrap();
            Some((None, tys, ret))
        }
        _ => None,
    }
}

/// Same member signature for override purposes (name, kind, arity).
fn same_member(a: &Symbol, b: &Symbol) -> bool {
    a.name == b.name
        && a.params.len() == b.params.len()
        && matches!(
            (a.kind, b.kind),
            (SymbolKind::Function, SymbolKind::Function) | (SymbolKind::Property | SymbolKind::Field, SymbolKind::Property | SymbolKind::Field)
        )
}

/// Do two resolved parameter types denote the same type? Type parameters match each
/// other; `None` when either side is not resolved.
fn same_type(a: &TypeRef, b: &TypeRef) -> Option<bool> {
    match (strip(a), strip(b)) {
        (TypeRef::Error, _) | (_, TypeRef::Error) | (TypeRef::Named { fq: None, .. }, _) | (_, TypeRef::Named { fq: None, .. }) => None,
        (TypeRef::TypeParam { nullable: x, .. }, TypeRef::TypeParam { nullable: y, .. }) => Some(x == y),
        (TypeRef::Named { fq: Some(f), args: xa, nullable: x, .. }, TypeRef::Named { fq: Some(g), args: ya, nullable: y, .. }) => {
            if f != g || x != y || xa.len() != ya.len() {
                return Some(false);
            }
            for (p, q) in xa.iter().zip(ya) {
                match (p, q) {
                    (TypeArg::Star, TypeArg::Star) => {}
                    (TypeArg::Type { ty: p, .. }, TypeArg::Type { ty: q, .. }) => {
                        if !same_type(p, q)? {
                            return Some(false);
                        }
                    }
                    _ => return Some(false),
                }
            }
            Some(true)
        }
        (TypeRef::Function { params: xp, ret: xr, receiver: xv, nullable: x, .. }, TypeRef::Function { params: yp, ret: yr, receiver: yv, nullable: y, .. }) => {
            if x != y || xp.len() != yp.len() || xv.is_some() != yv.is_some() {
                return Some(false);
            }
            for (p, q) in xp.iter().chain(xv.as_deref()).chain(std::iter::once(xr.as_ref())).zip(yp.iter().chain(yv.as_deref()).chain(std::iter::once(yr.as_ref()))) {
                if !same_type(p, q)? {
                    return Some(false);
                }
            }
            Some(true)
        }
        (TypeRef::Dynamic, TypeRef::Dynamic) => Some(true),
        // A type parameter against a concrete type, or different kinds.
        _ => Some(false),
    }
}

/// Bind type parameters in `pattern` (those in `vars`) by matching against `actual`.
fn unify(pattern: &TypeRef, actual: &TypeRef, vars: &HashSet<String>, s: &mut Subst, engine: &Engine) {
    let pattern = strip(pattern);
    let actual_s = strip(actual);
    match pattern {
        TypeRef::TypeParam { name, nullable } if vars.contains(name) => {
            if !s.contains_key(name) {
                let v = if *nullable { non_null(actual_s.clone()) } else { actual_s.clone() };
                if !matches!(v, TypeRef::Error) {
                    s.insert(name.clone(), v);
                }
            }
        }
        TypeRef::Named { fq: Some(pfq), args: pargs, .. } => {
            if pargs.is_empty() {
                return;
            }
            let aargs: Vec<TypeArg> = if fq_of(actual_s) == Some(&**pfq) {
                args_of(actual_s).to_vec()
            } else {
                match engine.supertype_with(actual_s, pfq) {
                    Some(st) => args_of(&st).to_vec(),
                    None => return,
                }
            };
            for (p, a) in pargs.iter().zip(aargs.iter()) {
                if let (TypeArg::Type { ty: pt, .. }, TypeArg::Type { ty: at, .. }) = (p, a) {
                    unify(pt, at, vars, s, engine);
                }
            }
        }
        TypeRef::Function { receiver, params, ret, .. } => {
            if let Some((ar, ap, aret)) = function_parts(actual_s) {
                if let (Some(r), Some(a)) = (receiver, ar.as_ref()) {
                    unify(r, a, vars, s, engine);
                }
                for (p, a) in params.iter().zip(ap.iter()) {
                    unify(p, a, vars, s, engine);
                }
                unify(ret, &aret, vars, s, engine);
            }
        }
        _ => {}
    }
}

fn token_at(node: &SyntaxNode, kind: SyntaxKind) -> Option<SyntaxToken> {
    ast::token(node, kind)
}

fn first_expr_child(n: &SyntaxNode) -> Option<SyntaxNode> {
    n.children().next()
}

/// Number of arguments of a call (value arguments + trailing lambdas).
fn call_arity(call: &SyntaxNode) -> usize {
    let args = call.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_LIST).map(|l| l.children().filter(|a| a.kind() == SyntaxKind::VALUE_ARGUMENT).count()).unwrap_or(0);
    args + call.children().filter(|c| c.kind() == SyntaxKind::LAMBDA_ARGUMENT).count()
}

fn arity_fits(sym: &Symbol, n: usize) -> bool {
    let total = sym.params.len();
    let required = sym.params.iter().filter(|p| !p.has_default && !p.vararg).count();
    let vararg = sym.params.iter().any(|p| p.vararg);
    n >= required && (n <= total || vararg)
}

// ----------------------------------------------------------------- engine

pub struct Engine<'s> {
    pub snap: &'s Snapshot,
    pub path: PathBuf,
    pub file: Arc<FileData>,
    pub res: Rc<Resolver<'s>>,
    pub root: SyntaxNode,
    resolvers: RefCell<HashMap<PathBuf, Rc<Resolver<'s>>>>,
    types: RefCell<HashMap<TextRange, Option<TypeRef>>>,
    locals_cache: RefCell<LocalsCache>,
    /// Anonymous object types of this file: synthetic FQ name → `OBJECT_LITERAL` range.
    anon: RefCell<HashMap<String, TextRange>>,
    /// Memoized supertype closures (member lookup recomputes them constantly).
    closures: RefCell<HashMap<TypeRef, Rc<Vec<TypeRef>>>>,
    /// Memoized members of classifiers, by FQ name.
    source_members: RefCell<HashMap<String, Rc<Vec<Symbol>>>>,
    /// Memoized explicitly imported callables, by imported name.
    imported: RefCell<HashMap<String, Vec<Symbol>>>,
    /// Memoized lambda signatures, by lambda range.
    lambdas: RefCell<HashMap<TextRange, Option<(Option<TypeRef>, Vec<TypeRef>)>>>,
    /// Per local (by name range): its scope contains checks that may smart cast it.
    narrowable: RefCell<HashMap<TextRange, bool>>,
    /// Resolutions of NAME_REF nodes, by range.
    names: RefCell<HashMap<TextRange, Vec<Def>>>,
    call_targets: RefCell<HashMap<(TextRange, bool), Option<(Symbol, Subst)>>>,
    candidates: RefCell<HashMap<TextRange, Option<Vec<(Symbol, Subst)>>>>,
}

impl<'s> Engine<'s> {
    pub fn new(snap: &'s Snapshot, path: &Path) -> Option<Engine<'s>> {
        let file = snap.file(path)?.clone();
        let res = Rc::new(Resolver::new(snap, path));
        let root = file.parse().syntax();
        Some(Engine {
            snap,
            path: path.to_path_buf(),
            file,
            res,
            root,
            resolvers: RefCell::new(HashMap::new()),
            types: RefCell::new(HashMap::new()),
            locals_cache: RefCell::new(LocalsCache::default()),
            anon: RefCell::new(HashMap::new()),
            closures: RefCell::new(HashMap::new()),
            source_members: RefCell::new(HashMap::new()),
            imported: RefCell::new(HashMap::new()),
            lambdas: RefCell::new(HashMap::new()),
            narrowable: RefCell::new(HashMap::new()),
            names: RefCell::new(HashMap::new()),
            call_targets: RefCell::new(HashMap::new()),
            candidates: RefCell::new(HashMap::new()),
        })
    }

    pub fn package(&self) -> String {
        self.res.summary().map(|s| s.package.clone()).unwrap_or_default()
    }

    fn resolver_for(&self, path: &Path) -> Rc<Resolver<'s>> {
        if path == self.path {
            return self.res.clone();
        }
        self.resolvers.borrow_mut().entry(path.to_path_buf()).or_insert_with(|| Rc::new(Resolver::new(self.snap, path))).clone()
    }

    // ---------------------------------------------------- declared types

    /// Scope used to resolve the declared types of a source symbol.
    fn symbol_scope(&self, sym: &Symbol, r: &Resolver) -> TypeScope {
        let package = r.summary().map(|s| s.package.clone()).unwrap_or_default();
        let rest = sym.fq_name.strip_prefix(&package).map(|s| s.trim_start_matches('.')).unwrap_or(&sym.fq_name);
        let mut enclosing = Vec::new();
        let mut fq = package.clone();
        let parts: Vec<&str> = rest.split('.').collect();
        let n = if sym.kind.is_classifier() { parts.len() } else { parts.len().saturating_sub(1) };
        for p in &parts[..n] {
            fq = if fq.is_empty() { p.to_string() } else { format!("{fq}.{p}") };
            enclosing.push(fq.clone());
        }
        TypeScope { type_params: sym.type_params.iter().map(|t| t.name.clone()).collect(), enclosing, ..Default::default() }
    }

    /// Resolve the names in a type declared by `sym` (no-op for library types).
    pub fn resolve_declared(&self, sym: &Symbol, t: &TypeRef) -> TypeRef {
        let Origin::Source { file, .. } = &sym.origin else { return t.clone() };
        let r = self.resolver_for(file);
        let scope = self.symbol_scope(sym, &r);
        resolve_names(t, &r, &scope)
    }

    /// Resolve a syntactic type at its position in the current file.
    pub fn resolve_syntax_type(&self, t: &ast::TypeRef) -> TypeRef {
        let scope = scope_at(t.syntax(), &self.package(), &mut self.locals_cache.borrow_mut());
        let lowered = lower_type(t, &scope.type_params);
        resolve_names(&lowered, &self.res, &scope)
    }

    /// The classifier a dotted type name (`Map.Entry`, `java.util.UUID`) means at `at`.
    pub fn classifier_named(&self, at: &SyntaxNode, segments: &[&str]) -> Option<String> {
        let scope = scope_at(at, &self.package(), &mut self.locals_cache.borrow_mut());
        match self.res.resolve_type_name(segments, &scope) {
            Ok(Resolved::Classifier(c)) => Some(c.fq_name().to_string()),
            _ => None,
        }
    }

    /// The type of a declaration's value (property type / function return type).
    pub fn symbol_type(&self, sym: &Symbol) -> Option<TypeRef> {
        let _g = Guard::enter()?;
        match sym.kind {
            SymbolKind::Object | SymbolKind::Class | SymbolKind::Enum | SymbolKind::Interface => return Some(class_type(sym)),
            _ => {}
        }
        if let Some(t) = &sym.ty {
            return Some(self.resolve_declared(sym, t));
        }
        // Not declared: infer from the initializer / expression body in its file.
        let Origin::Source { file, name_range, .. } = &sym.origin else { return None };
        let engine;
        let e: &Engine = if *file == self.path {
            self
        } else {
            engine = Engine::new(self.snap, file)?;
            &engine
        };
        let tok = e.root.token_at_offset(name_range.start()).right_biased()?;
        let decl = tok.parent()?;
        e.initializer_type(&decl)
    }

    /// Type of `val x = <expr>` / `fun f() = <expr>`.
    pub fn initializer_type(&self, decl: &SyntaxNode) -> Option<TypeRef> {
        // `val x by delegate`: the delegate's value type.
        let Some(eq) = token_at(decl, SyntaxKind::EQ) else { return self.delegate_type(decl) };
        let expr = decl.children().find(|c| c.text_range().start() >= eq.text_range().end())?;
        self.type_of(&expr)
    }

    // ---------------------------------------------------- class members

    // ------------------------------------------------- anonymous objects

    /// The synthetic type of an `object : T { ... }` expression in this file.
    pub fn anon_type(&self, literal: &SyntaxNode) -> TypeRef {
        let fq = format!("anon_{}_{}", crate::util::short_hash(&self.path.display().to_string()), u32::from(literal.text_range().start()));
        self.anon.borrow_mut().insert(fq.clone(), literal.text_range());
        TypeRef::named(&fq)
    }

    fn anon_node(&self, fq: &str) -> Option<SyntaxNode> {
        let range = *self.anon.borrow().get(fq)?;
        let el = crate::syntax::covering(&self.root, range)?;
        let node = match el {
            rowan::NodeOrToken::Node(n) => n,
            rowan::NodeOrToken::Token(t) => t.parent()?,
        };
        node.ancestors().find(|n| n.kind() == SyntaxKind::OBJECT_LITERAL && n.text_range() == range)
    }

    fn anon_supertypes(&self, fq: &str) -> Option<Vec<TypeRef>> {
        let node = self.anon_node(fq)?;
        let list = node.children().find(|c| c.kind() == SyntaxKind::SUPER_TYPE_LIST);
        let mut out: Vec<TypeRef> = list.into_iter().flat_map(|l| l.children().collect::<Vec<_>>()).filter_map(|e| ast::child::<ast::TypeRef>(&e)).map(|t| self.resolve_syntax_type(&t)).collect();
        if out.is_empty() {
            out.push(TypeRef::named("kotlin.Any"));
        }
        Some(out)
    }

    fn anon_members(&self, fq: &str) -> Option<Vec<Symbol>> {
        let node = self.anon_node(fq)?;
        let body = ast::child::<ast::ClassBody>(&node)?;
        Some(crate::analysis::source::lower_body_members(&self.path, &body, fq).into_iter().map(|d| d.symbol).collect())
    }

    /// The anonymous-object member declared at `name_range` (if any).
    pub fn anon_member_at(&self, decl: &SyntaxNode, name_range: TextRange) -> Option<Symbol> {
        let literal = decl.parent().filter(|p| p.kind() == SyntaxKind::CLASS_BODY)?.parent().filter(|p| p.kind() == SyntaxKind::OBJECT_LITERAL)?;
        let fq = fq_of(&self.anon_type(&literal))?.to_string();
        self.anon_members(&fq)?.into_iter().find(|m| matches!(&m.origin, Origin::Source { name_range: r, .. } if *r == name_range))
    }

    /// Members declared in the classifier `fq` itself (not inherited).
    pub fn declared_members(&self, fq: &str) -> Vec<Symbol> {
        self.classifier(fq).map(|c| self.members_of(&c)).unwrap_or_default()
    }

    fn members_of(&self, c: &Classifier) -> Vec<Symbol> {
        self.members_ref(c).to_vec()
    }

    /// Members of a classifier (shared, computed once per classifier).
    fn members_ref(&self, c: &Classifier) -> Rc<Vec<Symbol>> {
        let fq = &c.symbol().fq_name;
        if let Some(m) = self.source_members.borrow().get(fq) {
            return m.clone();
        }
        let m = match c {
            Classifier::Library(lc) => {
                let mut m = lc.members.clone();
                if lc.is_kotlin && lc.symbol.kind == SymbolKind::Enum {
                    m.extend(enum_statics(&lc.symbol, &m));
                }
                m
            }
            Classifier::Source(s) => {
                let Origin::Source { file, .. } = &s.origin else { return Rc::new(Vec::new()) };
                let mut m = self.resolver_for(file).source_members(s);
                m.extend(synthesized_members(s, &m));
                m
            }
            Classifier::LibraryAlias(_) => Vec::new(),
        };
        let m = Rc::new(m);
        self.source_members.borrow_mut().insert(fq.clone(), m.clone());
        m
    }

    /// The topmost declaration (among project sources) that `sym` overrides, and the FQ
    /// name of its declaring class. Library supertypes are not followed, so overriding
    /// `toString()` does not make every `toString` call a reference.
    pub fn override_root(&self, sym: &Symbol) -> Option<(Symbol, String)> {
        let overridable = matches!(sym.kind, SymbolKind::Function | SymbolKind::Property)
            && matches!(sym.origin, Origin::Source { .. })
            && sym.visibility != crate::symbols::Visibility::Private;
        if !overridable {
            return None;
        }
        let container = sym.fq_name.rsplit_once('.')?.0.to_string();
        let mut top = (sym.clone(), container.clone());
        if sym.modifiers.has(Modifiers::OVERRIDE) {
            for st in self.supertype_closure(&TypeRef::named(&container)).into_iter().skip(1) {
                let Some(fq) = fq_of(&st) else { continue };
                let Some((c @ Classifier::Source(_), _)) = self.classifier_for(fq) else { continue };
                if let Some(m) = self.members_of(&c).into_iter().find(|m| same_member(m, sym)) {
                    top = (m, fq.to_string());
                }
            }
        }
        Some(top)
    }

    /// Does `sym` override `root` (declared in class `root_class`), as seen from this file?
    pub fn overrides(&self, sym: &Symbol, root: &Symbol, root_class: &str) -> bool {
        if !sym.modifiers.has(Modifiers::OVERRIDE) || !same_member(sym, root) {
            return false;
        }
        let Some((container, _)) = sym.fq_name.rsplit_once('.') else { return false };
        self.supertype_closure(&TypeRef::named(container)).iter().skip(1).any(|st| fq_of(st) == Some(root_class))
    }

    /// Follow type aliases to a class.
    fn classifier_for(&self, fq: &str) -> Option<(Classifier, Vec<TypeArg>)> {
        let c = self.res.find_classifier(fq)?;
        match &c {
            Classifier::LibraryAlias(a) | Classifier::Source(a) if a.kind == SymbolKind::TypeAlias => {
                let target = self.resolve_declared(a, a.ty.as_ref()?);
                let tfq = fq_of(&target)?.to_string();
                let cls = self.res.find_classifier(&tfq)?;
                Some((cls, args_of(&target).to_vec()))
            }
            _ => Some((c, Vec::new())),
        }
    }

    /// `t` with type aliases followed until it is not one (`Cb` for `typealias Cb = (Int) -> Unit`
    /// is the function type). Nullability carries over; type arguments of the alias are not
    /// substituted.
    pub fn expand_aliases(&self, t: &TypeRef) -> TypeRef {
        let mut t = t.clone();
        for _ in 0..8 {
            let TypeRef::Named { fq: Some(fq), nullable, .. } = strip(&t) else { break };
            match self.res.find_classifier(fq) {
                Some(Classifier::LibraryAlias(a)) | Some(Classifier::Source(a)) if a.kind == SymbolKind::TypeAlias => {
                    let Some(target) = a.ty.as_ref() else { break };
                    let nullable = *nullable;
                    t = self.resolve_declared(&a, target).nullable(nullable);
                }
                _ => break,
            }
        }
        t
    }

    /// The class a type alias stands for (`fq` itself otherwise).
    fn expand_alias(&self, fq: &str) -> String {
        match self.res.find_classifier(fq) {
            Some(Classifier::LibraryAlias(a)) | Some(Classifier::Source(a)) if a.kind == SymbolKind::TypeAlias => {
                a.ty.as_ref().map(|t| self.resolve_declared(&a, t)).and_then(|t| fq_of(&t).map(str::to_string)).unwrap_or_else(|| fq.to_string())
            }
            _ => fq.to_string(),
        }
    }

    fn type_subst(&self, c: &Classifier, args: &[TypeArg]) -> Subst {
        c.symbol().type_params.iter().zip(args.iter()).map(|(tp, a)| (tp.name.clone(), arg_type(a))).collect()
    }

    fn supertypes_of(&self, c: &Classifier, s: &Subst) -> Vec<TypeRef> {
        let sym = c.symbol();
        let mut out: Vec<TypeRef> = sym.supertypes.iter().map(|t| substitute(&self.resolve_declared(sym, t), s)).collect();
        // Enums extend `Enum<E>` even when they implement interfaces.
        if sym.kind == SymbolKind::Enum && !out.iter().any(|t| fq_of(t) == Some("kotlin.Enum")) {
            out.insert(0, TypeRef::with_args("kotlin.Enum", vec![TypeArg::Type { variance: crate::symbols::Variance::Invariant, ty: class_type(sym) }]));
        }
        // Annotation classes implement `Annotation`.
        if sym.kind == SymbolKind::Annotation && !out.iter().any(|t| fq_of(t) == Some("kotlin.Annotation")) {
            out.insert(0, TypeRef::named("kotlin.Annotation"));
        }
        if out.is_empty() && sym.fq_name != "kotlin.Any" {
            out.push(TypeRef::named("kotlin.Any"));
        }
        out
    }

    /// `t` and all its supertypes (with type arguments substituted), nearest first.
    pub fn supertype_closure(&self, t: &TypeRef) -> Vec<TypeRef> {
        if let Some(c) = self.closures.borrow().get(t) {
            return c.to_vec();
        }
        let out = self.compute_supertype_closure(t);
        self.closures.borrow_mut().insert(t.clone(), Rc::new(out.clone()));
        out
    }

    fn compute_supertype_closure(&self, t: &TypeRef) -> Vec<TypeRef> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue: VecDeque<TypeRef> = VecDeque::from([non_null(strip(t).clone())]);
        while let Some(t) = queue.pop_front() {
            let Some(fq) = fq_of(&t).map(str::to_string) else { continue };
            if !seen.insert(fq.clone()) || out.len() > 64 {
                continue;
            }
            if let Some(sts) = self.anon_supertypes(&fq) {
                queue.extend(sts);
            } else if let Some((c, alias_args)) = self.classifier_for(&fq) {
                let args = if alias_args.is_empty() { args_of(&t).to_vec() } else { alias_args };
                let s = self.type_subst(&c, &args);
                for st in self.supertypes_of(&c, &s) {
                    queue.push_back(st);
                }
            }
            out.push(t);
        }
        out
    }

    fn supertype_with(&self, t: &TypeRef, fq: &str) -> Option<TypeRef> {
        self.supertype_closure(t).into_iter().find(|s| fq_of(s) == Some(fq))
    }

    /// Instance members named `name` of type `t` (nearest declaration first).
    pub fn members_named(&self, t: &TypeRef, name: &str) -> Vec<(Symbol, Subst)> {
        self.members_where(t, name, &|_| true)
    }

    /// Members that can be called: functions first anywhere in the hierarchy, and only
    /// then properties (which would need an `invoke`).
    pub fn callable_members(&self, t: &TypeRef, name: &str) -> Vec<(Symbol, Subst)> {
        let funs = self.members_where(t, name, &|m| m.kind == SymbolKind::Function);
        if funs.is_empty() { self.members_named(t, name) } else { funs }
    }

    fn members_where(&self, t: &TypeRef, name: &str, keep: &dyn Fn(&Symbol) -> bool) -> Vec<(Symbol, Subst)> {
        for st in self.supertype_closure(t) {
            let Some(fq) = fq_of(&st) else { continue };
            if let Some(members) = self.anon_members(fq) {
                let found: Vec<(Symbol, Subst)> = members.into_iter().filter(|m| m.name == name && keep(m)).map(|m| (m, Subst::new())).collect();
                if !found.is_empty() {
                    return found;
                }
                continue;
            }
            let Some((c, alias_args)) = self.classifier_for(fq) else { continue };
            let args = if alias_args.is_empty() { args_of(&st).to_vec() } else { alias_args };
            let s = self.type_subst(&c, &args);
            let found: Vec<(Symbol, Subst)> = self
                .members_ref(&c)
                .iter()
                .filter(|m| m.name == name && m.kind != SymbolKind::Constructor && !m.modifiers.has(Modifiers::STATIC) && keep(m))
                .map(|m| (m.clone(), s.clone()))
                .collect();
            let java = match &c {
                Classifier::Library(lc) => !lc.is_kotlin,
                Classifier::Source(sym) => matches!(&sym.origin, Origin::Source { file, .. } if file.extension().is_some_and(|x| x == "java")),
                Classifier::LibraryAlias(_) => false,
            };
            // A private Java field gives way to the getter of the same property name.
            let private_fields = found.iter().all(|(m, _)| matches!(m.kind, SymbolKind::Field | SymbolKind::Property) && m.visibility == crate::symbols::Visibility::Private);
            if !found.is_empty() && !(java && private_fields) {
                return found;
            }
            // Java getters as Kotlin properties: `name` → getName()/isName().
            if java && name.chars().next().is_some_and(|c| c.is_lowercase()) {
                let getters: Vec<(Symbol, Subst)> = self
                    .members_ref(&c)
                    .iter()
                    .filter(|m| m.kind == SymbolKind::Function && m.params.is_empty() && !m.modifiers.has(Modifiers::STATIC) && java_property_name(&m.name).as_deref() == Some(name))
                    .map(|m| (m.clone(), s.clone()))
                    .collect();
                if !getters.is_empty() {
                    return getters;
                }
            }
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// Members accessible through a classifier name: nested classes, enum entries,
    /// object members, Java statics and companion members.
    pub fn static_members(&self, c: &Classifier, name: &str) -> Vec<Def> {
        let sym = c.symbol();
        if let Some(n) = self.res.find_classifier(&format!("{}.{name}", sym.fq_name)) {
            return vec![Def::symbol(n.symbol().clone())];
        }
        let own: Vec<Def> = self
            .members_ref(c)
            .iter()
            .filter(|m| m.name == name)
            .filter(|m| sym.kind == SymbolKind::Object || m.kind == SymbolKind::EnumEntry || m.modifiers.has(Modifiers::STATIC))
            .cloned()
            .map(Def::symbol)
            .collect();
        if !own.is_empty() {
            return own;
        }
        if sym.kind == SymbolKind::Object {
            return self.members_named(&class_type(sym), name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
        }
        if let Some(comp) = self.companion_type(c) {
            return self.members_named(&comp, name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
        }
        Vec::new()
    }

    /// The type of `c`'s companion object, if it has one.
    fn companion_type(&self, c: &Classifier) -> Option<TypeRef> {
        let companion = match c {
            Classifier::Library(lc) => lc.companion.clone(),
            _ => None,
        }
        .unwrap_or_else(|| "Companion".into());
        let comp = self.res.find_classifier(&format!("{}.{companion}", c.symbol().fq_name))?;
        Some(class_type(comp.symbol()))
    }

    // -------------------------------------------------------- extensions

    /// Packages searched for top-level callables, in Kotlin's priority order.
    fn callable_packages(&self) -> Vec<String> {
        let mut out = vec![self.package()];
        if let Some(s) = self.res.summary() {
            out.extend(s.imports.iter().filter(|i| i.star).map(|i| i.path()));
        }
        out.extend(KOTLIN_DEFAULT_IMPORTS.iter().map(|s| s.to_string()));
        out
    }

    /// Callables imported explicitly under `name`.
    fn imported_callables(&self, name: &str) -> Vec<Symbol> {
        if let Some(hit) = self.imported.borrow().get(name) {
            return hit.clone();
        }
        let Some(s) = self.res.summary() else { return Vec::new() };
        let mut out = Vec::new();
        for imp in &s.imports {
            if imp.imported_name() == Some(name)
                && let Ok(Resolved::Callables(c)) = self.res.resolve_import(imp) {
                    out.extend(c);
                }
        }
        self.imported.borrow_mut().insert(name.to_string(), out.clone());
        out
    }

    /// Top-level callables `name` of package `pkg`.
    pub fn top_level_in(&self, pkg: &str, name: &str) -> Vec<Symbol> {
        self.res.top_level_callables(pkg, name)
    }

    /// Resolve `name` as if written as an expression at `at` (KDoc links).
    pub fn resolve_name_text(&self, at: &SyntaxNode, name: &str) -> Vec<Def> {
        self.resolve_simple(at, name, None)
    }

    /// Top-level callables `name` in scope (imported, same package, default imports).
    pub fn top_level_named(&self, name: &str) -> Vec<Symbol> {
        let mut out = self.imported_callables(name);
        if !out.is_empty() {
            return out;
        }
        for pkg in self.callable_packages() {
            out.extend(self.res.top_level_callables(&pkg, name));
            if !out.is_empty() {
                return out;
            }
        }
        out
    }

    /// Extension callables `name` applicable to a receiver of type `t`.
    pub fn extensions(&self, t: &TypeRef, name: &str) -> Vec<(Symbol, Subst)> {
        let candidates: Vec<(Symbol, Subst)> = {
            let mut c = self.imported_callables(name);
            for pkg in self.callable_packages() {
                c.extend(self.res.top_level_callables(&pkg, name));
            }
            c.into_iter().filter(|s| s.receiver.is_some()).map(|s| (s, Subst::new())).collect()
        };
        self.applicable_extensions(candidates, t)
    }

    /// Member extensions: extension functions declared inside a class (e.g. Exposed's
    /// `Column<N>.autoIncrement()` in `Table`), usable where that class is an implicit receiver.
    pub fn member_extensions(&self, at: &SyntaxNode, t: &TypeRef, name: &str) -> Vec<(Symbol, Subst)> {
        let mut candidates = Vec::new();
        for (r, _) in self.implicit_receivers(at) {
            candidates.extend(self.members_named(&r, name).into_iter().filter(|(m, _)| m.receiver.is_some()));
            if !candidates.is_empty() {
                break;
            }
        }
        self.applicable_extensions(candidates, t)
    }

    /// The extensions among `candidates` that apply to a receiver of type `t`.
    pub fn applicable(&self, candidates: Vec<Symbol>, t: &TypeRef) -> Vec<(Symbol, Subst)> {
        self.applicable_extensions(candidates.into_iter().filter(|s| s.receiver.is_some()).map(|s| (s, Subst::new())).collect(), t)
    }

    /// Keep extension candidates whose receiver accepts `t`, most specific first.
    fn applicable_extensions(&self, candidates: Vec<(Symbol, Subst)>, t: &TypeRef) -> Vec<(Symbol, Subst)> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let closure = self.supertype_closure(t);
        let mut out = Vec::new();
        for (sym, mut s) in candidates {
            let recv = substitute(&self.resolve_declared(&sym, sym.receiver.as_ref().unwrap()), &s);
            let vars: HashSet<String> = sym.type_params.iter().map(|t| t.name.clone()).collect();
            let ok = match strip(&recv) {
                TypeRef::TypeParam { name, .. } if vars.contains(name) => {
                    // `fun <T : Appendable> T.f()` needs a receiver within the bound (checked
                    // when the receiver's hierarchy is fully known).
                    let bounds: Vec<TypeRef> = sym.type_params.iter().filter(|tp| &tp.name == name).flat_map(|tp| tp.bounds.iter().map(|b| self.resolve_declared(&sym, b))).collect();
                    let within = |b: &TypeRef| match fq_of(b) {
                        Some(bfq) => bfq == "kotlin.Any" || closure.iter().any(|c| fq_of(c) == Some(bfq)) || self.known_supertypes(t).is_none(),
                        None => true,
                    };
                    s.insert(name.clone(), non_null(strip(t).clone()));
                    bounds.iter().all(within)
                }
                TypeRef::Named { fq: Some(fq), .. } => {
                    // Receivers declared through a type alias (`kotlin.text.StringBuilder`).
                    let target = self.expand_alias(fq);
                    let fq: &str = fq;
                    fq == "kotlin.Any" || closure.iter().any(|c| fq_of(c) == Some(fq) || fq_of(c) == Some(target.as_str()))
                }
                _ => false,
            };
            if ok {
                unify(&recv, t, &vars, &mut s, self);
                // Distance of the receiver in the supertype closure: Kotlin picks the most specific.
                let rank = match fq_of(&recv) {
                    Some(fq) => closure.iter().position(|c| fq_of(c) == Some(fq)).unwrap_or(closure.len()),
                    None => closure.len() + 1,
                };
                out.push((rank, sym, s));
            }
        }
        out.sort_by_key(|(rank, _, _)| *rank);
        out.into_iter().map(|(_, sym, s)| (sym, s)).collect()
    }

    // ------------------------------------------------------------ locals

    fn local_in_block(&self, block: &SyntaxNode, name: &str, before: crate::syntax::TextSize) -> Option<LocalDef> {
        let stmts: Vec<SyntaxNode> = block.children().filter(|s| s.text_range().end() <= before).collect();
        for st in stmts.iter().rev() {
            match st.kind() {
                SyntaxKind::PROPERTY => {
                    if let Some(tok) = token_at(st, SyntaxKind::IDENT)
                        && ast::ident_text(&tok) == name {
                            let declared = ast::child::<ast::TypeRef>(st).map(|t| self.resolve_syntax_type(&t));
                            let kind = if token_at(st, SyntaxKind::VAR_KW).is_some() { LocalKind::Var } else { LocalKind::Val };
                            let ty = declared.or_else(|| self.initializer_type(st)).or_else(|| self.delegate_type(st));
                            return Some(LocalDef { name: name.into(), kind, name_range: tok.text_range(), ty });
                        }
                    if let Some(d) = st.children().find(|c| c.kind() == SyntaxKind::DESTRUCTURING_DECLARATION) {
                        for (i, e) in d.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_ENTRY).enumerate() {
                            if let Some(tok) = token_at(&e, SyntaxKind::IDENT)
                                && ast::ident_text(&tok) == name {
                                    let declared = ast::child::<ast::TypeRef>(&e).map(|t| self.resolve_syntax_type(&t));
                                    let ty = declared.or_else(|| {
                                        let init = self.initializer_type(st)?;
                                        self.component_type(&init, i)
                                    });
                                    return Some(LocalDef { name: name.into(), kind: LocalKind::Val, name_range: tok.text_range(), ty });
                                }
                        }
                    }
                }
                SyntaxKind::FUN => {
                    if let Some(tok) = token_at(st, SyntaxKind::IDENT)
                        && ast::ident_text(&tok) == name {
                            let ty = ast::FunDecl::cast(st.clone()).and_then(|f| f.return_type()).map(|t| self.resolve_syntax_type(&t));
                            return Some(LocalDef { name: name.into(), kind: LocalKind::Function, name_range: tok.text_range(), ty });
                        }
                }
                SyntaxKind::CLASS | SyntaxKind::OBJECT_DECLARATION => {
                    if let Some(tok) = token_at(st, SyntaxKind::IDENT)
                        && ast::ident_text(&tok) == name {
                            return Some(LocalDef { name: name.into(), kind: LocalKind::Class, name_range: tok.text_range(), ty: None });
                        }
                }
                _ => {}
            }
        }
        None
    }

    fn delegate_type(&self, prop: &SyntaxNode) -> Option<TypeRef> {
        // `val x by lazy { ... }` → the lambda's result type (approximated by `getValue`'s type).
        let d = prop.children().find(|c| c.kind() == SyntaxKind::PROPERTY_DELEGATE)?;
        let t = self.type_of(&first_expr_child(&d)?)?;
        if fq_of(&t) == Some("kotlin.Lazy") {
            return args_of(&t).first().map(arg_type);
        }
        // Otherwise what its `getValue` operator returns (member, then extension).
        let (sym, s) = self.members_named(&t, "getValue").into_iter().chain(self.extensions(&t, "getValue")).find(|(m, _)| m.kind == SymbolKind::Function)?;
        Some(substitute(&self.symbol_type(&sym)?, &s))
    }

    /// `componentN()` of a type (for destructuring).
    fn component_type(&self, t: &TypeRef, i: usize) -> Option<TypeRef> {
        let name = format!("component{}", i + 1);
        if let Some((sym, s)) = self.members_named(t, &name).into_iter().next().or_else(|| self.extensions(t, &name).into_iter().next()) {
            return Some(substitute(&self.symbol_type(&sym)?, &s));
        }
        // Source data classes: componentN are synthesized from the primary constructor.
        let (c, _) = self.classifier_for(fq_of(t)?)?;
        let s = self.type_subst(&c, args_of(t));
        let prop = self.data_component_property(t, i)?;
        Some(substitute(&self.symbol_type(&prop)?, &s))
    }

    fn param_def(&self, p: &SyntaxNode, name: &str, kind: LocalKind) -> Option<LocalDef> {
        let tok = token_at(p, SyntaxKind::IDENT)?;
        if ast::ident_text(&tok) != name {
            return None;
        }
        let mut ty = ast::child::<ast::TypeRef>(p).map(|t| self.resolve_syntax_type(&t));
        // `vararg xs: T` is an `Array<out T>` (or a primitive array) inside the function.
        if ast::ValueParameter::cast(p.clone()).is_some_and(|vp| vp.is_vararg()) {
            ty = ty.map(vararg_array);
        }
        Some(LocalDef { name: name.into(), kind, name_range: tok.text_range(), ty })
    }

    /// Local declarations visible at `at` (innermost first).
    pub fn find_local(&self, at: &SyntaxNode, name: &str) -> Option<LocalDef> {
        let before = at.text_range().start();
        for anc in at.ancestors().skip(1) {
            match anc.kind() {
                SyntaxKind::BLOCK => {
                    if let Some(d) = self.local_in_block(&anc, name, before) {
                        return Some(d);
                    }
                }
                SyntaxKind::LAMBDA_EXPR => {
                    let params = anc.children().find(|c| c.kind() == SyntaxKind::LAMBDA_PARAMETER_LIST);
                    let sig = || self.lambda_signature(&anc);
                    match params {
                        Some(list) => {
                            for (i, p) in list.children().filter(|c| c.kind() == SyntaxKind::VALUE_PARAMETER).enumerate() {
                                if let Some(mut d) = self.param_def(&p, name, LocalKind::LambdaParameter) {
                                    if d.ty.is_none() {
                                        d.ty = sig().and_then(|(_, ps)| ps.get(i).cloned());
                                    }
                                    return Some(d);
                                }
                                if let Some(dd) = p.children().find(|c| c.kind() == SyntaxKind::DESTRUCTURING_DECLARATION) {
                                    for (j, e) in dd.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_ENTRY).enumerate() {
                                        if let Some(tok) = token_at(&e, SyntaxKind::IDENT)
                                            && ast::ident_text(&tok) == name {
                                                let ty = sig().and_then(|(_, ps)| ps.get(i).cloned()).and_then(|t| self.component_type(&t, j));
                                                return Some(LocalDef { name: name.into(), kind: LocalKind::LambdaParameter, name_range: tok.text_range(), ty });
                                            }
                                    }
                                }
                            }
                        }
                        None if name == "it" => {
                            let ty = sig().and_then(|(_, ps)| ps.first().cloned());
                            let brace = anc.first_token().map(|t| t.text_range()).unwrap_or(anc.text_range());
                            return Some(LocalDef { name: "it".into(), kind: LocalKind::It, name_range: brace, ty });
                        }
                        None => {}
                    }
                }
                SyntaxKind::FUN | SyntaxKind::SECONDARY_CONSTRUCTOR | SyntaxKind::ANONYMOUS_FUNCTION | SyntaxKind::PROPERTY_ACCESSOR => {
                    if let Some(list) = anc.children().find(|c| c.kind() == SyntaxKind::VALUE_PARAMETER_LIST) {
                        for p in list.children() {
                            if let Some(d) = self.param_def(&p, name, LocalKind::Parameter) {
                                return Some(d);
                            }
                        }
                    }
                    if anc.kind() == SyntaxKind::PROPERTY_ACCESSOR && name == "field" {
                        let prop = anc.parent()?;
                        let ty = ast::child::<ast::TypeRef>(&prop).map(|t| self.resolve_syntax_type(&t));
                        let tok = token_at(&prop, SyntaxKind::IDENT)?;
                        return Some(LocalDef { name: "field".into(), kind: LocalKind::Var, name_range: tok.text_range(), ty });
                    }
                }
                SyntaxKind::FOR_EXPR => {
                    let in_body = anc.children().find(|c| c.kind() == SyntaxKind::BODY).is_some_and(|b| b.text_range().contains_range(at.text_range()));
                    if in_body
                        && let Some(p) = anc.children().find(|c| c.kind() == SyntaxKind::VALUE_PARAMETER) {
                            let elem = || {
                                let range = anc.children().find(|c| c.kind() == SyntaxKind::LOOP_RANGE)?.children().next()?;
                                let rt = self.type_of(&range)?;
                                self.element_type(&rt)
                            };
                            if let Some(mut d) = self.param_def(&p, name, LocalKind::Val) {
                                if d.ty.is_none() {
                                    d.ty = elem();
                                }
                                return Some(d);
                            }
                            if let Some(dd) = p.children().find(|c| c.kind() == SyntaxKind::DESTRUCTURING_DECLARATION) {
                                for (j, e) in dd.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_ENTRY).enumerate() {
                                    if let Some(tok) = token_at(&e, SyntaxKind::IDENT)
                                        && ast::ident_text(&tok) == name {
                                            let ty = elem().and_then(|t| self.component_type(&t, j));
                                            return Some(LocalDef { name: name.into(), kind: LocalKind::Val, name_range: tok.text_range(), ty });
                                        }
                                }
                            }
                        }
                }
                SyntaxKind::CATCH_CLAUSE => {
                    if let Some(list) = anc.children().find(|c| c.kind() == SyntaxKind::VALUE_PARAMETER_LIST) {
                        for p in list.children() {
                            if let Some(d) = self.param_def(&p, name, LocalKind::Val) {
                                return Some(d);
                            }
                        }
                    }
                }
                SyntaxKind::WHEN_EXPR => {
                    if let Some(prop) = anc.children().find(|c| c.kind() == SyntaxKind::WHEN_SUBJECT).and_then(|s| s.children().find(|c| c.kind() == SyntaxKind::PROPERTY))
                        && let Some(tok) = token_at(&prop, SyntaxKind::IDENT)
                            && ast::ident_text(&tok) == name && !prop.text_range().contains_range(at.text_range()) {
                                let ty = ast::child::<ast::TypeRef>(&prop).map(|t| self.resolve_syntax_type(&t)).or_else(|| self.initializer_type(&prop));
                                return Some(LocalDef { name: name.into(), kind: LocalKind::Val, name_range: tok.text_range(), ty });
                            }
                }
                SyntaxKind::CLASS => {
                    // Plain constructor parameters are visible in initializers: `init` blocks,
                    // property initializers (not accessors), supertype arguments and default
                    // values; not in member functions or nested classes.
                    if let Some(pc) = anc.children().find(|c| c.kind() == SyntaxKind::PRIMARY_CONSTRUCTOR)
                        && ctor_params_visible(at, &anc)
                        && let Some(list) = pc.children().find(|c| c.kind() == SyntaxKind::VALUE_PARAMETER_LIST) {
                            for p in list.children().filter(|p| token_at(p, SyntaxKind::VAL_KW).is_none() && token_at(p, SyntaxKind::VAR_KW).is_none()) {
                                if let Some(d) = self.param_def(&p, name, LocalKind::Parameter) {
                                    return Some(d);
                                }
                            }
                        }
                }
                _ => {}
            }
        }
        None
    }

    /// Element type of an iterable/array/range (`iterator().next()`).
    fn element_type(&self, t: &TypeRef) -> Option<TypeRef> {
        let (it, s) = self.members_named(t, "iterator").into_iter().next().or_else(|| self.extensions(t, "iterator").into_iter().next())?;
        let it_ty = substitute(&self.symbol_type(&it)?, &s);
        let (next, s2) = self.members_named(&it_ty, "next").into_iter().next()?;
        Some(substitute(&self.symbol_type(&next)?, &s2))
    }

    // ----------------------------------------------------------- lambdas

    /// The expected (receiver, parameter types) of a lambda from its call site.
    pub fn lambda_signature(&self, lambda: &SyntaxNode) -> Option<(Option<TypeRef>, Vec<TypeRef>)> {
        let key = lambda.text_range();
        if let Some(hit) = self.lambdas.borrow().get(&key) {
            return hit.clone();
        }
        // Results cut short by the recursion guard are not cached.
        let complete = DEPTH.get() < 40;
        let r = self.compute_lambda_signature(lambda);
        if complete {
            self.lambdas.borrow_mut().insert(key, r.clone());
        }
        r
    }

    fn compute_lambda_signature(&self, lambda: &SyntaxNode) -> Option<(Option<TypeRef>, Vec<TypeRef>)> {
        let _g = Guard::enter()?;
        let (expected, _) = self.lambda_expected(lambda)?;
        let (recv, params, _) = function_parts(&expected)?;
        Some((recv, params))
    }

    /// The function type of a lambda that is not an argument and has no expected type
    /// (`val f = { a: A -> a }`): its declared parameter types and its last expression's
    /// type. `None` when a parameter has no declared type.
    fn standalone_lambda_type(&self, lambda: &SyntaxNode) -> Option<TypeRef> {
        let mut parent = lambda.parent()?;
        if parent.kind() == SyntaxKind::LABELED_EXPR {
            parent = parent.parent()?;
        }
        if matches!(parent.kind(), SyntaxKind::LAMBDA_ARGUMENT | SyntaxKind::VALUE_ARGUMENT) || parent.kind() == SyntaxKind::PROPERTY && ast::child::<ast::TypeRef>(&parent).is_some() {
            return None;
        }
        let params: Option<Vec<TypeRef>> = lambda
            .children()
            .filter(|c| c.kind() == SyntaxKind::LAMBDA_PARAMETER_LIST)
            .flat_map(|l| l.children().filter(|p| p.kind() == SyntaxKind::VALUE_PARAMETER).collect::<Vec<_>>())
            .map(|p| ast::child::<ast::TypeRef>(&p).map(|t| self.resolve_syntax_type(&t)))
            .collect();
        let body = lambda.children().find(|c| c.kind() == SyntaxKind::BLOCK);
        let ret = match body.and_then(|b| b.children().last()) {
            None => TypeRef::named("kotlin.Unit"),
            Some(last) if super::DECLARATIONS.contains(&last.kind()) => TypeRef::named("kotlin.Unit"),
            Some(last) => self.type_of(&last)?,
        };
        Some(TypeRef::Function { receiver: None, params: params?, ret: Box::new(ret), suspend: false, nullable: false })
    }

    /// The single abstract method of the interface `fq`, when it is a Kotlin `fun
    /// interface` or a Java interface with exactly one.
    pub fn sam_method(&self, fq: &str) -> Option<Symbol> {
        let c = self.classifier(fq)?;
        if c.symbol().kind != SymbolKind::Interface {
            return None;
        }
        let java = matches!(self.res.find_classifier(fq), Some(Classifier::Library(lc)) if !lc.is_kotlin);
        if !java && !c.symbol().modifiers.has(Modifiers::FUN_INTERFACE) {
            return None;
        }
        let fns: Vec<Symbol> = self.declared_members(fq).into_iter().filter(|m| m.kind == SymbolKind::Function && !m.modifiers.has(Modifiers::STATIC)).collect();
        let abstract_fns: Vec<Symbol> = fns.iter().filter(|m| m.modifiers.has(Modifiers::ABSTRACT)).cloned().collect();
        let candidates = if abstract_fns.is_empty() { fns } else { abstract_fns };
        match candidates.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        }
    }

    /// The function type a SAM constructor call `F { … }` expects for its lambda.
    fn sam_function_type(&self, iface: &Symbol, s: &Subst) -> Option<TypeRef> {
        let m = self.sam_method(&iface.fq_name)?;
        let params = m.params.iter().map(|p| substitute(&self.resolve_declared(&m, &p.ty), s)).collect();
        let ret = m.ty.as_ref().map(|t| substitute(&self.resolve_declared(&m, t), s)).unwrap_or_else(|| TypeRef::named("kotlin.Unit"));
        Some(TypeRef::Function { receiver: None, params, ret: Box::new(ret), suspend: m.modifiers.has(Modifiers::SUSPEND), nullable: false })
    }

    /// The return type a lambda is expected to have (from the function it is passed to).
    pub fn lambda_return(&self, lambda: &SyntaxNode) -> Option<TypeRef> {
        let (expected, _) = self.lambda_expected(lambda)?;
        function_parts(&expected).map(|(_, _, r)| r)
    }

    /// How a lambda runs: (`suspend` function type expected, passed to an `inline`
    /// function). `None` when its expected type is unknown.
    pub fn lambda_kind(&self, lambda: &SyntaxNode) -> Option<(bool, bool)> {
        let (expected, called) = self.lambda_expected(lambda)?;
        let suspend = match strip(&expected) {
            TypeRef::Function { suspend, .. } => *suspend,
            TypeRef::Named { fq: Some(fq), .. } if fq.starts_with("kotlin.coroutines.SuspendFunction") => true,
            TypeRef::Named { fq: Some(fq), .. } if fq.starts_with("kotlin.Function") => false,
            // SAM conversion: the interface method may be `suspend` (`FlowCollector`).
            _ => return None,
        };
        Some((suspend, called.is_some_and(|c| c.modifiers.has(Modifiers::INLINE))))
    }

    /// The function type a lambda is expected to have, and the function it is passed to.
    fn lambda_expected(&self, lambda: &SyntaxNode) -> Option<(TypeRef, Option<Symbol>)> {
        let mut parent = lambda.parent()?;
        if parent.kind() == SyntaxKind::LABELED_EXPR {
            parent = parent.parent()?;
        }
        match parent.kind() {
            SyntaxKind::LAMBDA_ARGUMENT => {
                let call = parent.parent()?;
                let (sym, s) = self.resolve_call_target(&call, false)?;
                // SAM constructor: `Runnable { … }`, `F { … }`.
                if sym.kind == SymbolKind::Interface {
                    return Some((self.sam_function_type(&sym, &s)?, None));
                }
                let p = sym.params.last()?;
                Some((substitute(&self.resolve_declared(&sym, &p.ty), &s), Some(sym)))
            }
            SyntaxKind::VALUE_ARGUMENT => {
                let list = parent.parent()?;
                let call = list.parent()?;
                let (sym, s) = self.resolve_call_target(&call, false)?;
                let index = list.children().filter(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT).position(|a| a == parent)?;
                let named = parent.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_NAME).and_then(|n| token_at(&n, SyntaxKind::IDENT)).map(|t| ast::ident_text(&t));
                let p = match named {
                    Some(n) => sym.params.iter().find(|p| p.name == n)?,
                    None => sym.params.get(index)?,
                };
                Some((substitute(&self.resolve_declared(&sym, &p.ty), &s), Some(sym)))
            }
            SyntaxKind::PROPERTY => Some((ast::child::<ast::TypeRef>(&parent).map(|t| self.resolve_syntax_type(&t))?, None)),
            _ => None,
        }
    }

    /// The function a lambda (or anonymous function) is an argument of, and the index of
    /// the parameter it is passed to.
    pub fn lambda_parameter(&self, lambda: &SyntaxNode) -> Option<(Symbol, usize)> {
        let mut parent = lambda.parent()?;
        if parent.kind() == SyntaxKind::LABELED_EXPR {
            parent = parent.parent()?;
        }
        match parent.kind() {
            SyntaxKind::LAMBDA_ARGUMENT => {
                let (sym, _) = self.resolve_call_target(&parent.parent()?, false)?;
                let last = sym.params.len().checked_sub(1)?;
                Some((sym, last))
            }
            SyntaxKind::VALUE_ARGUMENT => {
                let list = parent.parent()?;
                let (sym, _) = self.resolve_call_target(&list.parent()?, false)?;
                let named = parent.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_NAME).and_then(|n| token_at(&n, SyntaxKind::IDENT)).map(|t| ast::ident_text(&t));
                let index = match named {
                    Some(n) => sym.params.iter().position(|p| p.name == n)?,
                    None => list.children().filter(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT).position(|a| a == parent).filter(|i| *i < sym.params.len())?,
                };
                Some((sym, index))
            }
            _ => None,
        }
    }

    // ------------------------------------------------------ resolution

    /// Implicit receivers at `at`: lambda receivers and enclosing classes, innermost first.
    /// The FQ name of a class or object declaration (`None` for local ones).
    pub fn declared_fq(&self, decl: &SyntaxNode) -> Option<String> {
        scope_at(decl, &self.package(), &mut self.locals_cache.borrow_mut()).enclosing.last().cloned()
    }

    pub fn implicit_receivers(&self, at: &SyntaxNode) -> Vec<(TypeRef, Option<Classifier>)> {
        let package = self.package();
        let mut out = Vec::new();
        for anc in at.ancestors().skip(1) {
            if let Some((t, c)) = self.receiver_of(&anc, &package) {
                self.push_receiver(at, &anc, t, c, &mut out);
            }
        }
        out
    }

    /// Add the receiver `anc` introduces, preceded by its smart-cast type at `at` when an
    /// `is` check on `this` narrows it there (`if (this is A) foo()`).
    fn push_receiver(&self, at: &SyntaxNode, anc: &SyntaxNode, t: TypeRef, c: Option<Classifier>, out: &mut Vec<(TypeRef, Option<Classifier>)>) {
        let narrowed = self.smart_cast(at, &receiver_local(anc), t.clone());
        if narrowed != t {
            out.push((narrowed, None));
        }
        out.push((t, c));
    }

    /// The declaration or lambda whose receiver `this_expr` denotes.
    fn this_owner(&self, this_expr: &SyntaxNode) -> Option<SyntaxNode> {
        let label = this_label(this_expr);
        let package = self.package();
        this_expr
            .ancestors()
            .skip(1)
            .find(|anc| label.as_ref().is_none_or(|l| receiver_label(anc).as_ref() == Some(l)) && self.receiver_of(anc, &package).is_some())
    }

    /// The receivers `this` may denote at `this_expr`: the one its `@label` names, or
    /// every implicit receiver (innermost first) when it has none.
    pub fn this_receivers(&self, this_expr: &SyntaxNode) -> Vec<(TypeRef, Option<Classifier>)> {
        if this_label(this_expr).is_none() {
            return self.implicit_receivers(this_expr);
        }
        let mut out = Vec::new();
        if let Some(anc) = self.this_owner(this_expr)
            && let Some((t, c)) = self.receiver_of(&anc, &self.package())
        {
            self.push_receiver(this_expr, &anc, t, c, &mut out);
        }
        out
    }

    /// The implicit receiver `anc` introduces, if any.
    fn receiver_of(&self, anc: &SyntaxNode, package: &str) -> Option<(TypeRef, Option<Classifier>)> {
        match anc.kind() {
            SyntaxKind::LAMBDA_EXPR => match self.lambda_signature(anc) {
                Some((Some(r), _)) => Some((r, None)),
                _ => None,
            },
            SyntaxKind::CLASS | SyntaxKind::OBJECT_DECLARATION => {
                // `scope_at` on the class node includes the class itself as innermost
                // enclosing class (local classes have no FQ name and are skipped).
                let scope = scope_at(anc, package, &mut self.locals_cache.borrow_mut());
                let c = self.res.find_classifier(scope.enclosing.last()?)?;
                Some((class_type(c.symbol()), Some(c)))
            }
            SyntaxKind::OBJECT_LITERAL => Some((self.anon_type(anc), None)),
            SyntaxKind::FUN | SyntaxKind::PROPERTY => {
                // Extension receivers: `fun String.foo() { length }`
                let r = anc.children().find(|c| c.kind() == SyntaxKind::RECEIVER_TYPE).and_then(|r| ast::child::<ast::TypeRef>(&r))?;
                let t = self.resolve_syntax_type(&r);
                // `fun <T : A> T.f()`: members come from the bound.
                let t = match strip(&t) {
                    TypeRef::TypeParam { name, .. } => self.type_param_bounds(anc, name).into_iter().next().unwrap_or(t),
                    _ => t,
                };
                Some((t, None))
            }
            _ => None,
        }
    }

    /// The declared upper bounds of the type parameter `name` in scope at `at` (its
    /// `T : Bound` and `where T : Bound` clauses); `kotlin.Any` when it has none.
    pub fn type_param_bounds(&self, at: &SyntaxNode, name: &str) -> Vec<TypeRef> {
        for anc in at.ancestors() {
            let Some(tp) = anc
                .children()
                .filter(|c| c.kind() == SyntaxKind::TYPE_PARAMETER_LIST)
                .flat_map(|l| l.children().filter(|c| c.kind() == SyntaxKind::TYPE_PARAMETER).collect::<Vec<_>>())
                .find(|tp| ast::token(tp, SyntaxKind::IDENT).is_some_and(|t| ast::ident_text(&t) == name))
            else {
                continue;
            };
            let constraints = anc
                .children()
                .filter(|c| c.kind() == SyntaxKind::TYPE_CONSTRAINT_LIST)
                .flat_map(|l| l.children().filter(|c| c.kind() == SyntaxKind::TYPE_CONSTRAINT).collect::<Vec<_>>())
                .filter(|c| ast::token(c, SyntaxKind::IDENT).is_some_and(|t| ast::ident_text(&t) == name));
            let mut out: Vec<TypeRef> = std::iter::once(tp)
                .chain(constraints)
                .filter_map(|n| ast::child::<ast::TypeRef>(&n))
                .map(|t| self.resolve_syntax_type(&t))
                // A bound naming another type parameter (`U : T`) is not followed.
                .filter(|t| !matches!(strip(t), TypeRef::TypeParam { .. }))
                .collect();
            if out.is_empty() {
                out.push(TypeRef::named("kotlin.Any"));
            }
            return out;
        }
        Vec::new()
    }

    /// Resolve a simple (unqualified) name used as an expression.
    fn resolve_simple(&self, at: &SyntaxNode, name: &str, call: Option<&SyntaxNode>) -> Vec<Def> {
        if let Some(l) = self.find_local(at, name) {
            return vec![Def::Local(l)];
        }
        for (recv, cls) in self.implicit_receivers(at) {
            let members = if call.is_some() { self.callable_members(&recv, name) } else { self.members_named(&recv, name) };
            let mut found: Vec<Def> = members.into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
            if found.is_empty()
                && let Some(c) = &cls {
                    found = self.static_members(c, name);
                    // Statics, nested classes and companion members of supertypes are in
                    // scope bare in a class body (`MIN_PRIORITY` in a `Thread` subclass).
                    if found.is_empty() {
                        found = self
                            .supertype_closure(&class_type(c.symbol()))
                            .iter()
                            .skip(1)
                            .filter_map(|st| fq_of(st).and_then(|fq| self.classifier(fq)))
                            .map(|sc| self.static_members(&sc, name))
                            .find(|f| !f.is_empty())
                            .unwrap_or_default();
                    }
                }
            if found.is_empty() {
                found = self.extensions(&recv, name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
            }
            if !found.is_empty() {
                return self.filter_call(found, call);
            }
        }
        let callables: Vec<Def> = self.top_level_named(name).into_iter().filter(|s| s.receiver.is_none()).map(Def::symbol).collect();
        let callables = self.filter_call(callables, call);
        let scope = scope_at(at, &self.package(), &mut self.locals_cache.borrow_mut());
        // Low-priority functions lose to a class's constructors.
        if call.is_some() && !callables.is_empty() && callables.iter().all(low_priority)
            && let Ok(Resolved::Classifier(c)) = self.res.resolve_type_name(&[name], &scope)
        {
            return vec![Def::symbol(c.symbol().clone())];
        }
        if !callables.is_empty() && (call.is_some() || callables.iter().any(|d| matches!(d, Def::Symbol { sym, .. } if sym.kind != SymbolKind::Function))) {
            return callables;
        }
        match self.res.resolve_type_name(&[name], &scope) {
            Ok(Resolved::Classifier(c)) => vec![Def::symbol(c.symbol().clone())],
            Ok(Resolved::Package(p)) => vec![Def::Package(p)],
            // In expressions a package name may start a qualified reference (`java.util.List`).
            _ if callables.is_empty() && self.res.package_exists(name) => vec![Def::Package(name.to_string())],
            _ => callables,
        }
    }

    /// Prefer overloads whose arity fits the call, and normal ones over low-priority ones;
    /// hidden declarations are never candidates.
    fn filter_call(&self, defs: Vec<Def>, call: Option<&SyntaxNode>) -> Vec<Def> {
        let defs: Vec<Def> = defs.into_iter().filter(|d| !matches!(d, Def::Symbol { sym, .. } if sym.modifiers.has(Modifiers::HIDDEN))).collect();
        let Some(call) = call else { return defs };
        let n = call_arity(call);
        let fitting: Vec<Def> = defs
            .iter()
            .filter(|d| match d {
                Def::Symbol { sym, .. } if sym.kind == SymbolKind::Function || sym.kind == SymbolKind::Constructor => arity_fits(sym, n),
                _ => true,
            })
            .cloned()
            .collect();
        let mut out = if fitting.is_empty() { defs } else { fitting };
        if out.iter().any(|d| !low_priority(d)) {
            out.retain(|d| !low_priority(d));
        }
        // Overloads of functions only: argument types choose among them.
        let functions: Option<Vec<(&Symbol, &Subst)>> = out
            .iter()
            .map(|d| match d {
                Def::Symbol { sym, subst } if matches!(sym.kind, SymbolKind::Function | SymbolKind::Constructor) => Some((sym, subst)),
                _ => None,
            })
            .collect();
        if let Some(keep) = functions.and_then(|f| self.overload_keep(&f, call)) {
            let mut keep = keep.into_iter();
            out.retain(|_| keep.next().unwrap_or(true));
        }
        out
    }

    /// Narrow overloads `cands` of `call` by argument types: drop those an argument of
    /// known class type cannot be passed to, then keep the most specific (parameter types
    /// that are subtypes of the others', non-generic before generic, non-vararg before
    /// vararg; only a candidate every argument certainly fits wins that way). `None`: keep all (one candidate, nothing to tell them apart, none fits).
    pub fn overload_keep(&self, cands: &[(&Symbol, &Subst)], call: &SyntaxNode) -> Option<Vec<bool>> {
        if cands.len() < 2 {
            return None;
        }
        // Explicit type arguments rule out overloads with another count or violated bounds.
        let explicit = call.children().find(|c| c.kind() == SyntaxKind::TYPE_ARGUMENT_LIST).map(|l| l.children().filter(|c| c.kind() == SyntaxKind::TYPE_PROJECTION).map(|p| p.children().find_map(ast::TypeRef::cast).map(|t| self.resolve_syntax_type(&t))).collect::<Vec<_>>());
        if let Some(targs) = &explicit {
            let ok: Vec<bool> = cands.iter().map(|(sym, _)| sym.kind != SymbolKind::Function || self.type_arguments_fit(sym, targs)).collect();
            if ok.iter().any(|k| !k) && ok.iter().any(|k| *k) {
                let rest: Vec<(&Symbol, &Subst)> = cands.iter().zip(&ok).filter(|(_, k)| **k).map(|(c, _)| *c).collect();
                let mut inner = self.overload_keep(&rest, call).unwrap_or_else(|| vec![true; rest.len()]).into_iter();
                return Some(ok.iter().map(|k| *k && inner.next().unwrap_or(true)).collect());
            }
        }
        let list = call.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_LIST)?;
        let args: Vec<(Option<String>, SyntaxNode)> = list
            .children()
            .filter(|a| a.kind() == SyntaxKind::VALUE_ARGUMENT)
            .filter(|a| token_at(a, SyntaxKind::STAR).is_none())
            .filter_map(|a| {
                let name = a.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_NAME).and_then(|n| token_at(&n, SyntaxKind::IDENT)).map(|t| ast::ident_text(&t));
                Some((name, a.children().filter(|c| c.kind() != SyntaxKind::VALUE_ARGUMENT_NAME).last()?))
            })
            .collect();
        if args.is_empty() {
            return None;
        }
        // Each candidate's parameter (type, vararg) per argument.
        let params: Vec<Vec<Option<(TypeRef, bool)>>> = cands
            .iter()
            .map(|(sym, subst)| {
                let mut subst = (*subst).clone();
                if sym.receiver.is_none() && sym.kind == SymbolKind::Function {
                    for tp in &sym.type_params {
                        subst.remove(&tp.name);
                    }
                }
                let vararg = sym.params.iter().position(|p| p.vararg);
                args.iter()
                    .enumerate()
                    .map(|(i, (name, _))| {
                        let p = match name {
                            Some(n) => sym.params.iter().find(|p| p.name == *n)?,
                            None => match vararg {
                                Some(v) if i >= v => &sym.params[v],
                                _ => sym.params.get(i)?,
                            },
                        };
                        Some((substitute(&self.resolve_declared(sym, &p.ty), &subst), p.vararg))
                    })
                    .collect()
            })
            .collect();
        // Per candidate: no argument rules it out; every argument certainly fits.
        let checked: Vec<Vec<Option<bool>>> = params.iter().map(|ps| args.iter().zip(ps).map(|((_, v), p)| p.as_ref().map_or(Some(true), |(t, _)| self.argument_fit(v, t))).collect()).collect();
        let fits: Vec<bool> = checked.iter().map(|c| c.iter().all(|f| *f != Some(false))).collect();
        let certain: Vec<bool> = checked.iter().map(|c| c.iter().all(|f| *f == Some(true))).collect();
        if !fits.iter().any(|f| *f) {
            return None;
        }
        // `a` is at least as specific as `b` for every argument.
        let as_specific = |a: &[Option<(TypeRef, bool)>], b: &[Option<(TypeRef, bool)>]| {
            a.iter().zip(b).all(|(pa, pb)| match (pa, pb) {
                (Some((ta, va)), Some((tb, vb))) => {
                    if *va && !*vb {
                        return false;
                    }
                    match (strip(ta), strip(tb)) {
                        (_, TypeRef::TypeParam { .. }) => true,
                        (TypeRef::TypeParam { .. }, _) => false,
                        _ => match (fq_of(ta), fq_of(tb)) {
                            (Some(fa), Some(fb)) => fa == fb || self.conforms(&TypeRef::named(fa), fb) == Some(true),
                            _ => ta.display() == tb.display(),
                        },
                    }
                }
                _ => true,
            })
        };
        let keep: Vec<bool> = (0..cands.len())
            .map(|i| fits[i] && !(0..cands.len()).any(|j| j != i && certain[j] && as_specific(&params[j], &params[i]) && !as_specific(&params[i], &params[j])))
            .collect();
        (keep.iter().any(|k| !k)).then_some(keep)
    }

    /// Whether explicit type arguments `targs` suit `sym`'s type parameters: as many, and
    /// none certainly outside its bounds.
    fn type_arguments_fit(&self, sym: &Symbol, targs: &[Option<TypeRef>]) -> bool {
        if targs.len() != sym.type_params.len() {
            return false;
        }
        sym.type_params.iter().zip(targs).all(|(tp, t)| {
            let Some(afq) = t.as_ref().filter(|t| !matches!(strip(t), TypeRef::TypeParam { .. })).and_then(|t| fq_of(t)) else { return true };
            tp.bounds.iter().all(|b| {
                let bound = self.resolve_declared(sym, b);
                matches!(strip(&bound), TypeRef::TypeParam { .. }) || fq_of(&bound).is_none_or(|bfq| self.conforms(&TypeRef::named(afq), bfq) != Some(false))
            })
        })
    }

    /// Whether argument `value` can be passed to a parameter of type `param`: `None` when
    /// unknown (lambdas, references, generic or function-typed parameters, unknown types).
    fn argument_fit(&self, value: &SyntaxNode, param: &TypeRef) -> Option<bool> {
        if matches!(value.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CALLABLE_REFERENCE | SyntaxKind::ANONYMOUS_FUNCTION | SyntaxKind::OBJECT_LITERAL | SyntaxKind::LABELED_EXPR) {
            return None;
        }
        let want = match strip(param) {
            TypeRef::Named { fq: Some(fq), .. } => fq.to_string(),
            _ => return None,
        };
        let literal = match value.kind() {
            SyntaxKind::LITERAL => value.first_token(),
            SyntaxKind::PREFIX_EXPR if value.first_token().is_some_and(|t| t.kind() == SyntaxKind::MINUS) => value.children().find(|c| c.kind() == SyntaxKind::LITERAL).and_then(|l| l.first_token()),
            _ => None,
        };
        match literal.map(|t| (t.kind(), t.text().to_ascii_lowercase())) {
            Some((SyntaxKind::NULL_KW, _)) => return Some(matches!(param, TypeRef::Platform(_) | TypeRef::Named { nullable: true, .. })),
            // Integer literals take the integral type they are passed as.
            Some((SyntaxKind::INT_LITERAL, text)) if !text.ends_with(['l', 'u']) && matches!(want.as_str(), "kotlin.Long" | "kotlin.Short" | "kotlin.Byte") => return Some(true),
            _ => {}
        }
        let have = self.type_of(value)?;
        fq_of(&have)?;
        self.conforms(&non_null(have), &want)
    }

    pub fn resolve_qualifier(&self, e: &SyntaxNode) -> Qualifier {
        match e.kind() {
            SyntaxKind::NAME_REF => {
                let Some(tok) = token_at(e, SyntaxKind::IDENT) else { return Qualifier::Unknown };
                let name = ast::ident_text(&tok);
                let defs = self.resolve_simple(e, &name, None);
                match defs.first() {
                    Some(Def::Symbol { sym, .. }) if sym.kind.is_classifier() && sym.kind != SymbolKind::Object => match self.res.find_classifier(&sym.fq_name) {
                        Some(c) => Qualifier::Static(c),
                        None => Qualifier::Unknown,
                    },
                    Some(Def::Package(p)) => Qualifier::Package(p.clone()),
                    Some(d) => match self.def_type(d, None) {
                        Some(t) => Qualifier::Value(match d {
                            Def::Local(l) => self.smart_cast(e, l, t),
                            _ => t,
                        }),
                        None => Qualifier::Unknown,
                    },
                    None => Qualifier::Unknown,
                }
            }
            SyntaxKind::DOT_QUALIFIED_EXPR => {
                let (Some(recv), Some(sel)) = (first_expr_child(e), e.children().nth(1)) else { return Qualifier::Unknown };
                if sel.kind() == SyntaxKind::NAME_REF {
                    let name = token_at(&sel, SyntaxKind::IDENT).map(|t| ast::ident_text(&t)).unwrap_or_default();
                    match self.resolve_qualifier(&recv) {
                        Qualifier::Package(p) => {
                            let fq = format!("{p}.{name}");
                            if let Some(c) = self.res.find_classifier(&fq) {
                                return if c.symbol().kind == SymbolKind::Object { Qualifier::Value(class_type(c.symbol())) } else { Qualifier::Static(c) };
                            }
                            if self.res.package_exists(&fq) {
                                return Qualifier::Package(fq);
                            }
                            return match self.res.top_level_callables(&p, &name).first().and_then(|s| self.symbol_type(s)) {
                                Some(t) => Qualifier::Value(t),
                                None => Qualifier::Unknown,
                            };
                        }
                        Qualifier::Static(c) => {
                            if let Some(n) = self.res.find_classifier(&format!("{}.{name}", c.fq_name())) {
                                return if n.symbol().kind == SymbolKind::Object { Qualifier::Value(class_type(n.symbol())) } else { Qualifier::Static(n) };
                            }
                        }
                        _ => {}
                    }
                }
                match self.type_of(e) {
                    Some(t) => Qualifier::Value(t),
                    None => Qualifier::Unknown,
                }
            }
            _ => match self.type_of(e) {
                Some(t) => Qualifier::Value(t),
                None => Qualifier::Unknown,
            },
        }
    }

    /// Resolve a NAME_REF node (in any position).
    pub fn resolve_name_ref(&self, nr: &SyntaxNode) -> Vec<Def> {
        let key = nr.text_range();
        if let Some(hit) = self.names.borrow().get(&key) {
            return hit.clone();
        }
        // Results cut short by the recursion guard are not cached.
        let complete = DEPTH.get() < 40;
        let r = self.resolve_name_ref_uncached(nr);
        if complete {
            self.names.borrow_mut().insert(key, r.clone());
        }
        r
    }

    fn resolve_name_ref_uncached(&self, nr: &SyntaxNode) -> Vec<Def> {
        let Some(tok) = token_at(nr, SyntaxKind::IDENT).or_else(|| token_at(nr, SyntaxKind::THIS_KW)) else { return Vec::new() };
        let name = ast::ident_text(&tok);
        let parent = nr.parent();
        let call = parent.as_ref().filter(|p| p.kind() == SyntaxKind::CALL_EXPR && first_expr_child(p).as_ref() == Some(nr)).cloned();
        let expr = call.clone().unwrap_or_else(|| nr.clone());
        let Some(outer) = expr.parent() else { return Vec::new() };
        match outer.kind() {
            SyntaxKind::DOT_QUALIFIED_EXPR | SyntaxKind::SAFE_QUALIFIED_EXPR if first_expr_child(&outer).as_ref() != Some(&expr) => {
                let Some(recv) = first_expr_child(&outer) else { return Vec::new() };
                self.member_reference(&recv, &name, call.as_ref())
            }
            SyntaxKind::CALLABLE_REFERENCE => match first_expr_child(&outer).filter(|r| r != nr) {
                Some(recv) => self.member_reference(&recv, &name, None),
                None => self.resolve_simple(nr, &name, None),
            },
            SyntaxKind::BINARY_EXPR if outer.children().nth(1).is_some_and(|o| o.kind() == SyntaxKind::OPERATION_REFERENCE) => self.resolve_simple(nr, &name, call.as_ref()),
            _ => self.resolve_simple(nr, &name, call.as_ref()),
        }
    }

    /// `name` on a receiver value of type `t`: members, then extensions.
    fn value_member_reference(&self, recv: &SyntaxNode, t: &TypeRef, name: &str, call: Option<&SyntaxNode>) -> Vec<Def> {
        let members = if call.is_some() { self.callable_members(t, name) } else { self.members_named(t, name) };
        let mut defs: Vec<Def> = members.into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
        if defs.is_empty() || call.is_some() && !defs.iter().any(|d| matches!(d, Def::Symbol { sym, .. } if sym.kind == SymbolKind::Function && call.is_some_and(|c| arity_fits(sym, call_arity(c))))) {
            let mut ext = self.member_extensions(recv, t, name);
            if ext.is_empty() {
                ext = self.extensions(t, name);
            }
            defs.extend(ext.into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }));
        }
        self.filter_call(defs, call)
    }

    fn member_reference(&self, recv: &SyntaxNode, name: &str, call: Option<&SyntaxNode>) -> Vec<Def> {
        match self.resolve_qualifier(recv) {
            // A value of type parameter type has the members of its bounds.
            Qualifier::Value(t) if matches!(strip(&t), TypeRef::TypeParam { .. }) => {
                let TypeRef::TypeParam { name: tp, .. } = strip(&t) else { unreachable!() };
                let bounds = self.type_param_bounds(recv, tp);
                for b in &bounds {
                    let defs = self.value_member_reference(recv, b, name, call);
                    if !defs.is_empty() {
                        return defs;
                    }
                }
                self.value_member_reference(recv, &t, name, call)
            }
            Qualifier::Value(t) => self.value_member_reference(recv, &t, name, call),
            Qualifier::Static(c) => {
                // `Type::member` refers to instance members too.
                let mut defs = self.static_members(&c, name);
                if defs.is_empty() {
                    defs = self.members_named(&class_type(c.symbol()), name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
                }
                // `B.ext()` with `fun B.Companion.ext()`: the class name stands for its companion.
                if defs.is_empty()
                    && let Some(comp) = self.companion_type(&c)
                {
                    defs = self.extensions(&comp, name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
                }
                // `Type::ext`: a reference to an extension of the type.
                if defs.is_empty() && recv.parent().is_some_and(|p| p.kind() == SyntaxKind::CALLABLE_REFERENCE) {
                    defs = self.extensions(&class_type(c.symbol()), name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
                }
                self.filter_call(defs, call)
            }
            Qualifier::Package(p) => {
                let fq = format!("{p}.{name}");
                if let Some(c) = self.res.find_classifier(&fq) {
                    return vec![Def::symbol(c.symbol().clone())];
                }
                let callables: Vec<Def> = self.res.top_level_callables(&p, name).into_iter().map(Def::symbol).collect();
                if !callables.is_empty() {
                    return self.filter_call(callables, call);
                }
                if self.res.package_exists(&fq) { vec![Def::Package(fq)] } else { Vec::new() }
            }
            Qualifier::Unknown => Vec::new(),
        }
    }

    /// The value type of a resolved definition (`call`: it is invoked).
    pub fn def_type(&self, d: &Def, call: Option<&SyntaxNode>) -> Option<TypeRef> {
        match d {
            Def::Local(l) => {
                let t = l.ty.clone()?;
                if call.is_some() && l.kind != LocalKind::Function {
                    return function_parts(&t).map(|(_, _, r)| r);
                }
                Some(t)
            }
            Def::Package(_) => None,
            Def::Symbol { sym, subst } => {
                if sym.kind == SymbolKind::Constructor {
                    let cls = sym.fq_name.trim_end_matches(".<init>");
                    return self.res.find_classifier(cls).map(|c| class_type(c.symbol()));
                }
                if sym.kind.is_classifier() && sym.kind != SymbolKind::Object {
                    return call.map(|_| class_type(sym));
                }
                let t = substitute(&self.symbol_type(sym)?, subst);
                if call.is_some() && matches!(sym.kind, SymbolKind::Property | SymbolKind::Field) {
                    return function_parts(&t).map(|(_, _, r)| r);
                }
                Some(t)
            }
        }
    }

    /// Resolve the function invoked by a CALL_EXPR, binding type parameters from arguments.
    /// Bind the type parameters `vars` of `sym` from the types of the (non-lambda) arguments
    /// in `list`.
    pub fn bind_from_arguments(&self, sym: &Symbol, vars: &HashSet<String>, list: &SyntaxNode, s: &mut Subst) {
        self.bind_arguments_through(sym, &Subst::new(), vars, list, s);
    }

    /// [`Engine::bind_from_arguments`] with `sym`'s parameter types first substituted by
    /// `through` (a member's class type arguments).
    fn bind_arguments_through(&self, sym: &Symbol, through: &Subst, vars: &HashSet<String>, list: &SyntaxNode, s: &mut Subst) {
        let args: Vec<SyntaxNode> = list.children().filter(|a| a.kind() == SyntaxKind::VALUE_ARGUMENT).collect();
        for (i, a) in args.iter().enumerate() {
            let named = a.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_NAME).and_then(|n| token_at(&n, SyntaxKind::IDENT)).map(|t| ast::ident_text(&t));
            let Some(p) = (match named {
                Some(n) => sym.params.iter().find(|p| p.name == n),
                None => sym.params.get(i).or_else(|| sym.params.last().filter(|p| p.vararg)),
            }) else {
                continue;
            };
            let Some(expr) = a.children().last() else { continue };
            if expr.kind() == SyntaxKind::LAMBDA_EXPR {
                continue;
            }
            if let Some(at) = self.type_of(&expr) {
                let pt = self.resolve_declared(sym, &p.ty);
                let pt = if through.is_empty() { pt } else { substitute(&pt, through) };
                unify(&pt, &at, vars, s, self);
            }
        }
    }

    /// Builder inference: type variables of a call that only its lambda's receiver
    /// mentions (`buildList { add(x) }`) are bound from the arguments of calls made on
    /// that receiver inside the lambda.
    fn bind_from_builder_calls(&self, lambda: &SyntaxNode, recv: &TypeRef, vars: &HashSet<String>, s: &mut Subst) {
        for call in lambda.descendants().filter(|n| n.kind() == SyntaxKind::CALL_EXPR) {
            if vars.iter().all(|v| s.contains_key(v)) {
                return;
            }
            // Calls on this lambda's receiver: bare (`add(x)`) or through plain `this.`.
            if call.ancestors().find(|a| a.kind() == SyntaxKind::LAMBDA_EXPR).as_ref() != Some(lambda) {
                continue;
            }
            if let Some(q) = call.parent().filter(|p| matches!(p.kind(), SyntaxKind::DOT_QUALIFIED_EXPR | SyntaxKind::SAFE_QUALIFIED_EXPR))
                && !first_expr_child(&q).is_some_and(|r| r.kind() == SyntaxKind::THIS_EXPR && this_label(&r).is_none())
            {
                continue;
            }
            let Some(callee) = first_expr_child(&call).filter(|c| c.kind() == SyntaxKind::NAME_REF) else { continue };
            let Some(tok) = token_at(&callee, SyntaxKind::IDENT) else { continue };
            let Some(list) = call.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_LIST) else { continue };
            let n = call_arity(&call);
            let Some((m, through)) = self.callable_members(recv, &ast::ident_text(&tok)).into_iter().find(|(m, _)| arity_fits(m, n)) else { continue };
            self.bind_arguments_through(&m, &through, vars, &list, s);
        }
    }

    pub fn resolve_call_target(&self, call: &SyntaxNode, infer_lambdas: bool) -> Option<(Symbol, Subst)> {
        let key = (call.text_range(), infer_lambdas);
        if let Some(hit) = self.call_targets.borrow().get(&key) {
            return hit.clone();
        }
        let complete = DEPTH.get() < 40;
        let r = self.resolve_call_target_uncached(call, infer_lambdas);
        if complete {
            self.call_targets.borrow_mut().insert(key, r.clone());
        }
        r
    }

    fn resolve_call_target_uncached(&self, call: &SyntaxNode, infer_lambdas: bool) -> Option<(Symbol, Subst)> {
        let callee = first_expr_child(call)?;
        let defs = match callee.kind() {
            SyntaxKind::NAME_REF => self.resolve_name_ref(&callee),
            _ => return None,
        };
        let (sym, mut s) = defs.into_iter().find_map(|d| match d {
            Def::Symbol { sym, subst } => Some((sym, subst)),
            _ => None,
        })?;
        let sym = if sym.kind.is_classifier() {
            // Constructor call: bind class type parameters through the primary constructor.
            let c = self.res.find_classifier(&sym.fq_name)?;
            let ctors: Vec<Symbol> = self.members_of(&c).into_iter().filter(|m| m.kind == SymbolKind::Constructor).collect();
            let mut ctor = ctors.iter().find(|m| arity_fits(m, call_arity(call))).or(ctors.first()).cloned().unwrap_or_else(|| sym.clone());
            ctor.type_params.extend(c.symbol().type_params.clone());
            ctor
        } else {
            sym
        };
        let vars: HashSet<String> = sym.type_params.iter().map(|t| t.name.clone()).collect();
        // A member function's own type parameters shadow its class's of the same name
        // (an extension's are bound from the receiver).
        if sym.receiver.is_none() && sym.kind == SymbolKind::Function {
            s.retain(|k, _| !vars.contains(k));
        }
        // Explicit type arguments.
        if let Some(targs) = call.children().find(|c| c.kind() == SyntaxKind::TYPE_ARGUMENT_LIST) {
            for (tp, a) in sym.type_params.iter().zip(targs.children().filter(|c| c.kind() == SyntaxKind::TYPE_PROJECTION)) {
                if let Some(t) = ast::child::<ast::TypeRef>(&a) {
                    s.insert(tp.name.clone(), self.resolve_syntax_type(&t));
                }
            }
        }
        // Value arguments (positional / named), then trailing lambdas.
        if let Some(list) = call.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_LIST) {
            self.bind_from_arguments(&sym, &vars, &list, &mut s);
        }
        if infer_lambdas {
            for la in call.children().filter(|c| c.kind() == SyntaxKind::LAMBDA_ARGUMENT) {
                let Some(p) = sym.params.last() else { break };
                let pt = substitute(&self.resolve_declared(&sym, &p.ty), &s);
                let Some((recv, _, ret)) = function_parts(&pt) else { continue };
                let lambda = la.descendants().find(|n| n.kind() == SyntaxKind::LAMBDA_EXPR);
                let result = lambda.as_ref().and_then(|l| l.children().find(|c| c.kind() == SyntaxKind::BLOCK)).and_then(|b| b.children().last()).and_then(|e| self.type_of(&e));
                if let Some(rt) = result {
                    unify(&ret, &rt, &vars, &mut s, self);
                }
                if let (Some(recv), Some(lambda)) = (recv, &lambda) {
                    self.bind_from_builder_calls(lambda, &recv, &vars, &mut s);
                }
            }
        }
        Some((sym, s))
    }

    // ------------------------------------------------------------- typing

    /// Approximate type of an expression node.
    pub fn type_of(&self, e: &SyntaxNode) -> Option<TypeRef> {
        if let Some(hit) = self.types.borrow().get(&e.text_range()) {
            return hit.clone();
        }
        let _g = Guard::enter()?;
        let t = self.type_of_uncached(e);
        if e.ancestors().last().as_ref() == Some(&self.root) {
            self.types.borrow_mut().insert(e.text_range(), t.clone());
        }
        t
    }

    fn type_of_uncached(&self, e: &SyntaxNode) -> Option<TypeRef> {
        use SyntaxKind::*;
        match e.kind() {
            LITERAL => {
                let tok = e.first_token()?;
                Some(TypeRef::named(match tok.kind() {
                    INT_LITERAL if tok.text().ends_with(['L', 'l']) => "kotlin.Long",
                    INT_LITERAL if tok.text().to_lowercase().contains('u') => "kotlin.UInt",
                    INT_LITERAL => "kotlin.Int",
                    FLOAT_LITERAL if tok.text().ends_with(['f', 'F']) => "kotlin.Float",
                    FLOAT_LITERAL => "kotlin.Double",
                    CHAR_LITERAL => "kotlin.Char",
                    TRUE_KW | FALSE_KW => "kotlin.Boolean",
                    NULL_KW => return Some(TypeRef::named("kotlin.Nothing").nullable(true)),
                    _ => return None,
                }))
            }
            STRING_TEMPLATE => Some(TypeRef::named("kotlin.String")),
            PAREN_EXPR | ANNOTATED_EXPR | LABELED_EXPR => e.children().filter(|c| !matches!(c.kind(), LABEL | ANNOTATION)).last().and_then(|c| self.type_of(&c)),
            NAME_REF => {
                let defs = self.resolve_name_ref(e);
                let t = defs.first().and_then(|d| self.def_type(d, None))?;
                match defs.first() {
                    Some(Def::Local(l)) => Some(self.smart_cast(e, l, t)),
                    _ => Some(t),
                }
            }
            THIS_EXPR => self.this_receivers(e).into_iter().next().map(|(t, _)| t),
            SUPER_EXPR => {
                // `super<T>` names the supertype; plain `super` is the superclass
                // (the first supertype that is not an interface).
                if let Some(t) = ast::child::<ast::TypeRef>(e) {
                    return Some(self.resolve_syntax_type(&t));
                }
                let (own, _) = self.this_receivers(e).into_iter().find(|(_, c)| c.is_some()).or_else(|| self.this_receivers(e).into_iter().next())?;
                let supers: Vec<TypeRef> = self.supertype_closure(&own).into_iter().skip(1).collect();
                let class = supers.iter().find(|st| {
                    fq_of(st).and_then(|fq| self.res.find_classifier(fq)).is_some_and(|c| c.symbol().kind != SymbolKind::Interface)
                        && fq_of(st) != Some("kotlin.Any")
                });
                class.or(supers.first()).cloned()
            }
            CALL_EXPR => {
                let callee = first_expr_child(e)?;
                if callee.kind() != NAME_REF {
                    // `(expr)(...)` / `f()()` → invoke
                    let ft = self.type_of(&callee)?;
                    return function_parts(&ft).map(|(_, _, r)| r);
                }
                let Some((sym, s)) = self.resolve_call_target(e, true) else {
                    // Invoking a local of function type: `val f = { a: A -> a }; f(x)`.
                    return match self.resolve_name_ref(&callee).first() {
                        Some(d @ Def::Local(_)) => self.def_type(d, Some(e)),
                        _ => None,
                    };
                };
                if sym.kind == SymbolKind::Constructor {
                    let cls = self.res.find_classifier(sym.fq_name.trim_end_matches(".<init>"))?;
                    return Some(substitute(&class_type(cls.symbol()), &s));
                }
                if sym.kind.is_classifier() {
                    return Some(substitute(&class_type(&sym), &s));
                }
                if let Some(ret) = &sym.ty {
                    let t = substitute(&self.resolve_declared(&sym, ret), &s);
                    return if matches!(sym.kind, SymbolKind::Property | SymbolKind::Field) { function_parts(&t).map(|(_, _, r)| r) } else { Some(t) };
                }
                self.def_type(&Def::Symbol { sym, subst: s }, Some(e))
            }
            DOT_QUALIFIED_EXPR | SAFE_QUALIFIED_EXPR => {
                let sel = e.children().nth(1)?;
                let t = self.type_of(&sel)?;
                if e.kind() == SAFE_QUALIFIED_EXPR { Some(t.nullable(true)) } else { Some(t) }
            }
            LAMBDA_EXPR => self.standalone_lambda_type(e),
            CALLABLE_REFERENCE | CLASS_LITERAL | ANONYMOUS_FUNCTION => None,
            OBJECT_LITERAL => Some(self.anon_type(e)),
            IS_EXPR => Some(TypeRef::named("kotlin.Boolean")),
            BINARY_WITH_TYPE => {
                let t = ast::child::<ast::TypeRef>(e).map(|t| self.resolve_syntax_type(&t))?;
                let safe = e.children().find(|c| c.kind() == OPERATION_REFERENCE).and_then(|o| o.first_token()).is_some_and(|t| t.kind() == AS_SAFE_KW);
                Some(if safe { t.nullable(true) } else { t })
            }
            PREFIX_EXPR => {
                let op = e.children().find(|c| c.kind() == OPERATION_REFERENCE)?.first_token()?;
                let operand = e.children().nth(1)?;
                match op.kind() {
                    EXCL => Some(TypeRef::named("kotlin.Boolean")),
                    _ => self.type_of(&operand),
                }
            }
            POSTFIX_EXPR => {
                let operand = first_expr_child(e)?;
                let op = e.children().find(|c| c.kind() == OPERATION_REFERENCE)?.first_token()?;
                let t = self.type_of(&operand)?;
                Some(if op.kind() == EXCL2 { non_null(t) } else { t })
            }
            BINARY_EXPR => self.binary_type(e),
            INDEX_EXPR => {
                let recv = first_expr_child(e)?;
                let t = self.type_of(&recv)?;
                let (sym, s) = self.members_named(&t, "get").into_iter().next().or_else(|| self.extensions(&t, "get").into_iter().next())?;
                Some(substitute(&self.symbol_type(&sym)?, &s))
            }
            IF_EXPR => {
                let then = e.children().find(|c| c.kind() == THEN_BRANCH)?;
                self.branch_type(&then)
            }
            WHEN_EXPR => {
                let entry = e.children().find(|c| c.kind() == WHEN_ENTRY)?;
                self.branch_type(&entry.children().find(|c| c.kind() == BODY)?)
            }
            TRY_EXPR => {
                let block = e.children().find(|c| c.kind() == BLOCK)?;
                block.children().last().and_then(|c| self.type_of(&c))
            }
            THROW_EXPR | RETURN_EXPR | BREAK_EXPR | CONTINUE_EXPR => Some(TypeRef::named("kotlin.Nothing")),
            _ => None,
        }
    }

    fn branch_type(&self, branch: &SyntaxNode) -> Option<TypeRef> {
        let inner = branch.children().next()?;
        if inner.kind() == SyntaxKind::BLOCK {
            return inner.children().last().and_then(|c| self.type_of(&c));
        }
        self.type_of(&inner)
    }

    fn binary_type(&self, e: &SyntaxNode) -> Option<TypeRef> {
        use SyntaxKind::*;
        let lhs = first_expr_child(e)?;
        let op_node = e.children().find(|c| c.kind() == OPERATION_REFERENCE)?;
        let op = op_node.first_token()?;
        let rhs = e.children().nth(2);
        let boolean = || Some(TypeRef::named("kotlin.Boolean"));
        match op.kind() {
            EQ | PLUS_EQ | MINUS_EQ | STAR_EQ | SLASH_EQ | PERCENT_EQ => Some(TypeRef::named("kotlin.Unit")),
            AMP2 | PIPE2 | EQ2 | NOT_EQ | EQ3 | NOT_EQ2 | LT | GT | LT_EQ | GT_EQ | IN_KW | NOT_IN_KW => boolean(),
            ELVIS => {
                let l = self.type_of(&lhs);
                match l {
                    Some(t) if fq_of(&t) != Some("kotlin.Nothing") => Some(non_null(t)),
                    _ => rhs.and_then(|r| self.type_of(&r)),
                }
            }
            _ => {
                let name = match op.kind() {
                    PLUS => "plus",
                    MINUS => "minus",
                    STAR => "times",
                    SLASH => "div",
                    PERCENT => "rem",
                    RANGE => "rangeTo",
                    RANGE_UNTIL => "rangeUntil",
                    IDENT => op.text(),
                    _ => return None,
                };
                let lt = self.type_of(&lhs)?;
                // Among overloads (`Int.times(Int)`, `Int.times(Long)`), the one taking the
                // right operand's type.
                let rt = rhs.as_ref().and_then(|r| self.type_of(r));
                let mut cands = self.members_named(&lt, name);
                if cands.is_empty() {
                    cands = self.extensions(&lt, name);
                }
                let fitting = rt.as_ref().and_then(|rt| {
                    cands.iter().position(|(m, s)| m.params.len() == 1 && fq_of(&substitute(&self.resolve_declared(m, &m.params[0].ty), s)).is_some_and(|p| Some(p) == fq_of(rt)))
                });
                let (sym, mut s) = match fitting {
                    Some(i) => cands.swap_remove(i),
                    None => cands.into_iter().next()?,
                };
                // Bind type parameters from the right operand (`a to b`).
                if let (Some(r), Some(p)) = (rhs.as_ref(), sym.params.first())
                    && let Some(rt) = self.type_of(r) {
                        let vars: HashSet<String> = sym.type_params.iter().map(|t| t.name.clone()).collect();
                        unify(&self.resolve_declared(&sym, &p.ty), &rt, &vars, &mut s, self);
                    }
                Some(substitute(&self.symbol_type(&sym)?, &s))
            }
        }
    }

    // -------------------------------------------------------- operators

    /// Resolve an operator convention call on a receiver of type `recv`: the first of
    /// `names` that exists (members, then member extensions, then extensions). With an
    /// argument type, overloads taking exactly that type are preferred.
    fn operator_call(&self, at: &SyntaxNode, recv: &TypeRef, names: &[&str], arg: Option<&TypeRef>, arity: Option<usize>) -> Vec<Def> {
        for name in names {
            let fits = |m: &Symbol| m.kind == SymbolKind::Function && arity.is_none_or(|n| arity_fits(m, n));
            let mut cands: Vec<(Symbol, Subst)> = self.members_where(recv, name, &|m| fits(m));
            if cands.is_empty() {
                cands = self.member_extensions(at, recv, name).into_iter().filter(|(m, _)| fits(m)).collect();
            }
            if cands.is_empty() {
                cands = self.extensions(recv, name).into_iter().filter(|(m, _)| fits(m)).collect();
            }
            if cands.is_empty() {
                continue;
            }
            if let (Some(arg), true) = (arg.and_then(fq_of), cands.len() > 1) {
                let exact: Vec<(Symbol, Subst)> = cands
                    .iter()
                    .filter(|(m, s)| m.params.first().is_some_and(|p| fq_of(&substitute(&self.resolve_declared(m, &p.ty), s)) == Some(arg)))
                    .cloned()
                    .collect();
                if !exact.is_empty() {
                    cands = exact;
                }
            }
            return cands.into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
        }
        Vec::new()
    }

    /// The operator function invoked by an operator token (`+`, `[`, `in`, `by`, `(`...).
    pub fn operator_defs(&self, tok: &SyntaxToken) -> Option<Vec<Def>> {
        use SyntaxKind::*;
        let parent = tok.parent()?;
        // Binary / unary operators are wrapped in OPERATION_REFERENCE; assignments are not.
        let (expr, wrapped) = if parent.kind() == OPERATION_REFERENCE { (parent.parent()?, true) } else { (parent.clone(), false) };
        let ty = |n: &SyntaxNode| self.type_of(n);
        match (expr.kind(), tok.kind()) {
            (BINARY_EXPR, k) if wrapped || matches!(k, PLUS_EQ | MINUS_EQ | STAR_EQ | SLASH_EQ | PERCENT_EQ) => {
                let lhs = first_expr_child(&expr)?;
                let rhs = expr.children().filter(|c| c.kind() != OPERATION_REFERENCE).nth(1);
                let rt = rhs.as_ref().and_then(ty);
                let names: &[&str] = match k {
                    PLUS => &["plus"],
                    MINUS => &["minus"],
                    STAR => &["times"],
                    SLASH => &["div"],
                    PERCENT => &["rem"],
                    RANGE => &["rangeTo"],
                    RANGE_UNTIL => &["rangeUntil"],
                    PLUS_EQ => &["plusAssign", "plus"],
                    MINUS_EQ => &["minusAssign", "minus"],
                    STAR_EQ => &["timesAssign", "times"],
                    SLASH_EQ => &["divAssign", "div"],
                    PERCENT_EQ => &["remAssign", "rem"],
                    EQ2 | NOT_EQ => &["equals"],
                    LT | GT | LT_EQ | GT_EQ => &["compareTo"],
                    IN_KW | NOT_IN_KW => {
                        // `x in c` calls `c.contains(x)`.
                        let ct = rt?;
                        return Some(self.operator_call(&expr, &ct, &["contains"], ty(&lhs).as_ref(), Some(1)));
                    }
                    _ => return None,
                };
                let lt = ty(&lhs)?;
                Some(self.operator_call(&expr, &lt, names, rt.as_ref(), Some(1)))
            }
            (PREFIX_EXPR, k) => {
                let operand = expr.children().find(|c| c.kind() != OPERATION_REFERENCE)?;
                let name = match k {
                    MINUS => "unaryMinus",
                    PLUS => "unaryPlus",
                    EXCL => "not",
                    PLUS2 => "inc",
                    MINUS2 => "dec",
                    _ => return None,
                };
                Some(self.operator_call(&expr, &ty(&operand)?, &[name], None, Some(0)))
            }
            (POSTFIX_EXPR, PLUS2 | MINUS2) => {
                let operand = first_expr_child(&expr)?;
                let name = if tok.kind() == PLUS2 { "inc" } else { "dec" };
                Some(self.operator_call(&expr, &ty(&operand)?, &[name], None, Some(0)))
            }
            (WHEN_CONDITION, IN_KW | NOT_IN_KW) => {
                // `when (x) { in c -> }` calls `c.contains(x)`.
                let range = expr.children().find(|c| c.kind() != OPERATION_REFERENCE)?;
                let subject = expr.ancestors().find(|a| a.kind() == WHEN_EXPR)?.children().find(|c| c.kind() == WHEN_SUBJECT)?.children().next()?;
                let st = if subject.kind() == PROPERTY { self.initializer_type(&subject) } else { ty(&subject) };
                Some(self.operator_call(&expr, &ty(&range)?, &["contains"], st.as_ref(), Some(1)))
            }
            (FOR_EXPR, IN_KW) => {
                let range = expr.children().find(|c| c.kind() == LOOP_RANGE)?.children().next()?;
                Some(self.operator_call(&expr, &ty(&range)?, &["iterator"], None, Some(0)))
            }
            (VALUE_ARGUMENT_LIST, L_BRACK) => {
                // `a[i]` → get, `a[i] = v` → set
                let index = expr.parent().filter(|p| p.kind() == INDEX_EXPR)?;
                let recv = first_expr_child(&index)?;
                let n = expr.children().count();
                let assigned = index.parent().is_some_and(|b| {
                    b.kind() == BINARY_EXPR && first_expr_child(&b).as_ref() == Some(&index) && ast::token(&b, EQ).is_some()
                });
                let (name, arity) = if assigned { ("set", n + 1) } else { ("get", n) };
                Some(self.operator_call(&index, &ty(&recv)?, &[name], None, Some(arity)))
            }
            (VALUE_ARGUMENT_LIST, L_PAREN) => {
                // `value(args)` on a non-function value → invoke
                let call = expr.parent().filter(|p| p.kind() == CALL_EXPR)?;
                let callee = first_expr_child(&call)?;
                let callee_ty = if callee.kind() == NAME_REF {
                    let d = self.resolve_name_ref(&callee).into_iter().next()?;
                    match &d {
                        Def::Local(l) if l.kind != LocalKind::Function && l.kind != LocalKind::Class => l.ty.clone()?,
                        Def::Symbol { sym, .. } if matches!(sym.kind, SymbolKind::Property | SymbolKind::Field | SymbolKind::Object | SymbolKind::EnumEntry) => self.def_type(&d, None)?,
                        _ => return Some(Vec::new()),
                    }
                } else {
                    ty(&callee)?
                };
                if function_parts(&callee_ty).is_some() {
                    return Some(Vec::new()); // a lambda / function value: built-in invoke
                }
                Some(self.operator_call(&call, &callee_ty, &["invoke"], None, Some(call_arity(&call))))
            }
            (PROPERTY_DELEGATE, IDENT) if tok.text() == "by" => {
                let delegate = expr.children().next()?;
                let prop = expr.parent()?;
                let name = if ast::token(&prop, VAR_KW).is_some() { "setValue" } else { "getValue" };
                Some(self.operator_call(&expr, &ty(&delegate)?, &["provideDelegate", name, "getValue"], None, None))
            }
            _ => None,
        }
    }

    /// `componentN` called by the n-th entry of a destructuring declaration.
    pub fn component_defs(&self, entry: &SyntaxNode) -> Option<Vec<Def>> {
        let decl = entry.parent().filter(|p| p.kind() == SyntaxKind::DESTRUCTURING_DECLARATION)?;
        let index = decl.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_ENTRY).position(|c| c == *entry)?;
        let owner = decl.parent()?;
        let value_ty = match owner.kind() {
            SyntaxKind::PROPERTY => self.initializer_type(&owner)?,
            // Lambda / for-loop parameters: the parameter's (inferred) type.
            SyntaxKind::VALUE_PARAMETER => {
                let scope = owner.ancestors().find(|a| matches!(a.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::FOR_EXPR))?;
                let probe = match scope.kind() {
                    SyntaxKind::LAMBDA_EXPR => scope.children().find(|c| c.kind() == SyntaxKind::BLOCK)?,
                    _ => scope.children().find(|c| c.kind() == SyntaxKind::BODY)?,
                };
                let elem = if scope.kind() == SyntaxKind::FOR_EXPR {
                    let range = scope.children().find(|c| c.kind() == SyntaxKind::LOOP_RANGE)?.children().next()?;
                    self.element_type(&self.type_of(&range)?)
                } else {
                    let i = scope.children().find(|c| c.kind() == SyntaxKind::LAMBDA_PARAMETER_LIST)?.children().position(|p| p == owner)?;
                    self.lambda_signature(&scope).and_then(|(_, ps)| ps.get(i).cloned())
                };
                let _ = probe;
                elem?
            }
            _ => return None,
        };
        // Source data classes: the synthesized componentN maps to a constructor property.
        if let Some(sym) = self.data_component_property(&value_ty, index) {
            return Some(vec![Def::Symbol { sym, subst: Subst::new() }]);
        }
        let name = format!("component{}", index + 1);
        Some(self.operator_call(&decl, &value_ty, &[name.as_str()], None, Some(0)))
    }

    /// The `i`-th primary-constructor property of a source data class.
    fn data_component_property(&self, t: &TypeRef, i: usize) -> Option<Symbol> {
        let (c, _) = self.classifier_for(fq_of(t)?)?;
        if !c.symbol().modifiers.has(Modifiers::DATA) {
            return None;
        }
        let members = self.members_of(&c);
        let ctor = members.iter().find(|m| m.kind == SymbolKind::Constructor)?;
        let Origin::Source { range: ctor_range, .. } = &ctor.origin else { return None };
        members.iter().filter(|m| m.kind == SymbolKind::Property).filter(|m| matches!(&m.origin, Origin::Source { range, .. } if ctor_range.contains_range(*range))).nth(i).cloned()
    }

    /// The infix operator / function referenced by an OPERATION_REFERENCE identifier.
    pub fn resolve_infix(&self, op: &SyntaxNode) -> Vec<Def> {
        let Some(bin) = op.parent() else { return Vec::new() };
        let Some(tok) = op.first_token().filter(|t| t.kind() == SyntaxKind::IDENT) else { return Vec::new() };
        let Some(lhs) = first_expr_child(&bin) else { return Vec::new() };
        let Some(lt) = self.type_of(&lhs) else { return Vec::new() };
        let name = tok.text();
        let mut defs: Vec<Def> = self.members_named(&lt, name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
        if defs.is_empty() {
            defs = self.extensions(&lt, name).into_iter().map(|(sym, subst)| Def::Symbol { sym, subst }).collect();
        }
        defs
    }

    /// The constructors a `this(...)` / `super(...)` delegation call may invoke: the
    /// enclosing class's own, or its superclass's.
    pub fn delegation_targets(&self, call: &SyntaxNode) -> Vec<Def> {
        let Some((own, Some(_))) = self.implicit_receivers(call).into_iter().next() else { return Vec::new() };
        let class = if ast::token(call, SyntaxKind::SUPER_KW).is_some() {
            let supers: Vec<TypeRef> = self.supertype_closure(&own).into_iter().skip(1).collect();
            let Some(sup) = supers.into_iter().find(|st| fq_of(st).and_then(|fq| self.res.find_classifier(fq)).is_some_and(|c| c.symbol().kind != SymbolKind::Interface)) else {
                return Vec::new();
            };
            sup
        } else {
            own
        };
        let Some(fq) = fq_of(&class) else { return Vec::new() };
        let ctors: Vec<Def> = self.constructors(fq).into_iter().map(Def::symbol).collect();
        self.filter_call(ctors, Some(call))
    }

    /// The constructors a class name at `tok` calls, when it is a call's callee (`A(1)`,
    /// `pkg.A(1)`, `class B : A(1)`) or a callable reference (`::A`). `None` elsewhere.
    pub fn constructor_call_targets(&self, tok: &SyntaxToken, class_fq: &str) -> Option<Vec<Def>> {
        let parent = tok.parent()?;
        let call = match parent.kind() {
            SyntaxKind::NAME_REF => {
                let up = parent.parent()?;
                match up.kind() {
                    SyntaxKind::CALL_EXPR if first_expr_child(&up).as_ref() == Some(&parent) => Some(up),
                    SyntaxKind::CALLABLE_REFERENCE => None,
                    _ => return None,
                }
            }
            SyntaxKind::USER_TYPE_SEGMENT => {
                // The last segment of a supertype call's type.
                let ut = parent.parent()?;
                if ut.children().filter(|c| c.kind() == SyntaxKind::USER_TYPE_SEGMENT).last().as_ref() != Some(&parent) {
                    return None;
                }
                let entry = ut.parent()?.parent().filter(|e| e.kind() == SyntaxKind::SUPER_TYPE_CALL_ENTRY)?;
                Some(entry)
            }
            _ => return None,
        };
        let ctors: Vec<Def> = self.constructors(class_fq).into_iter().map(Def::symbol).collect();
        Some(self.filter_call(ctors, call.as_ref()))
    }

    /// `this` (or `this@label`) at a position: the receiver's classifier symbol.
    pub fn this_target(&self, at: &SyntaxNode) -> Option<Symbol> {
        let (t, c) = self.this_receivers(at).into_iter().next()?;
        match c {
            Some(c) => Some(c.symbol().clone()),
            None => self.res.find_classifier(fq_of(&t)?).map(|c| c.symbol().clone()),
        }
    }
}

/// The receiver `owner` introduces, as a pseudo-local for smart casts: named `this`
/// (no real local can be) and placed at the start of its owner.
fn receiver_local(owner: &SyntaxNode) -> LocalDef {
    LocalDef { name: "this".into(), kind: LocalKind::Val, name_range: TextRange::empty(owner.text_range().start()), ty: None }
}

fn is_receiver_local(l: &LocalDef) -> bool {
    l.name == "this" && l.name_range.is_empty()
}

/// The `@label` of a `this`/`super` expression.
fn this_label(e: &SyntaxNode) -> Option<String> {
    let q = e.children().find(|c| c.kind() == SyntaxKind::LABEL_QUALIFIER)?;
    ast::token(&q, SyntaxKind::IDENT).map(|t| ast::ident_text(&t))
}

/// The label `this@label` uses to name the receiver `anc` introduces: a class's or
/// extension's name, a lambda's explicit label, or else the function it is passed to.
fn receiver_label(anc: &SyntaxNode) -> Option<String> {
    let name = |n: &SyntaxNode| ast::token(n, SyntaxKind::IDENT).map(|t| ast::ident_text(&t));
    match anc.kind() {
        SyntaxKind::CLASS | SyntaxKind::FUN | SyntaxKind::PROPERTY => name(anc),
        // A companion's default name.
        SyntaxKind::OBJECT_DECLARATION => name(anc).or_else(|| Some("Companion".to_string())),
        SyntaxKind::LAMBDA_EXPR => {
            let mut up = anc.parent()?;
            if up.kind() == SyntaxKind::LABELED_EXPR {
                return up.children().find(|c| c.kind() == SyntaxKind::LABEL).and_then(|l| name(&l));
            }
            // `f { }` / `f({ })`: the call's name.
            while matches!(up.kind(), SyntaxKind::LAMBDA_ARGUMENT | SyntaxKind::VALUE_ARGUMENT | SyntaxKind::VALUE_ARGUMENT_LIST) {
                up = up.parent()?;
            }
            if up.kind() != SyntaxKind::CALL_EXPR {
                return None;
            }
            let callee = first_expr_child(&up).filter(|c| c.kind() == SyntaxKind::NAME_REF)?;
            name(&callee)
        }
        _ => None,
    }
}

fn vararg_array(elem: TypeRef) -> TypeRef {
    let primitive = match fq_of(&elem) {
        Some("kotlin.Int") => Some("kotlin.IntArray"),
        Some("kotlin.Long") => Some("kotlin.LongArray"),
        Some("kotlin.Short") => Some("kotlin.ShortArray"),
        Some("kotlin.Byte") => Some("kotlin.ByteArray"),
        Some("kotlin.Char") => Some("kotlin.CharArray"),
        Some("kotlin.Float") => Some("kotlin.FloatArray"),
        Some("kotlin.Double") => Some("kotlin.DoubleArray"),
        Some("kotlin.Boolean") => Some("kotlin.BooleanArray"),
        _ => None,
    };
    match primitive {
        Some(p) if !matches!(elem, TypeRef::Named { nullable: true, .. }) => TypeRef::named(p),
        _ => TypeRef::with_args("kotlin.Array", vec![TypeArg::Type { variance: Variance::Out, ty: elem }]),
    }
}

/// Resolve every unresolved name in `t` using `r`/`scope`.
fn resolve_names(t: &TypeRef, r: &Resolver, scope: &TypeScope) -> TypeRef {
    match t {
        TypeRef::Named { name, fq: None, args, nullable } => {
            let segs: Vec<&str> = name.split('.').collect();
            let args: Vec<TypeArg> = args
                .iter()
                .map(|a| match a {
                    TypeArg::Star => TypeArg::Star,
                    TypeArg::Type { variance, ty } => TypeArg::Type { variance: *variance, ty: resolve_names(ty, r, scope) },
                })
                .collect();
            match r.resolve_type_name(&segs, scope) {
                Ok(Resolved::Classifier(c)) => TypeRef::Named { name: name.clone(), fq: Some(c.fq_name().into()), args, nullable: *nullable },
                Ok(Resolved::TypeParameter(n)) => TypeRef::TypeParam { name: n, nullable: *nullable },
                _ => TypeRef::Named { name: name.clone(), fq: None, args, nullable: *nullable },
            }
        }
        TypeRef::Function { receiver, params, ret, suspend, nullable } => TypeRef::Function {
            receiver: receiver.as_ref().map(|x| Box::new(resolve_names(x, r, scope))),
            params: params.iter().map(|p| resolve_names(p, r, scope)).collect(),
            ret: Box::new(resolve_names(ret, r, scope)),
            suspend: *suspend,
            nullable: *nullable,
        },
        TypeRef::Platform(inner) => TypeRef::Platform(Box::new(resolve_names(inner, r, scope))),
        other => other.clone(),
    }
}

// ------------------------------------------------------------ enumeration (completion)

impl<'s> Engine<'s> {
    /// Every instance member of `t` (nearest declaration of each signature first), with
    /// Java getters also offered as properties (`getName()` → `name`).
    pub fn all_members(&self, t: &TypeRef) -> Vec<(Symbol, Subst)> {
        let mut out: Vec<(Symbol, Subst)> = Vec::new();
        // Signature → the class that declared it first. Supertypes' declarations with the
        // same name and arity are hidden (overridden); overloads of one class are kept.
        let mut seen: HashMap<(String, bool, usize), String> = HashMap::new();
        let mut push = |m: Symbol, s: &Subst, out: &mut Vec<(Symbol, Subst)>, class: &str| {
            let function = m.kind == SymbolKind::Function;
            let key = (m.name.clone(), function, m.params.len());
            match seen.get(&key) {
                Some(c) if !function || c != class => {}
                _ => {
                    seen.insert(key, class.to_string());
                    out.push((m, s.clone()));
                }
            }
        };
        for st in self.supertype_closure(t) {
            let Some(fq) = fq_of(&st) else { continue };
            let mut push = |m: Symbol, s: &Subst, out: &mut Vec<(Symbol, Subst)>| push(m, s, out, fq);
            if let Some(members) = self.anon_members(fq) {
                for m in members {
                    push(m, &Subst::new(), &mut out);
                }
                continue;
            }
            let Some((c, alias_args)) = self.classifier_for(fq) else { continue };
            let args = if alias_args.is_empty() { args_of(&st).to_vec() } else { alias_args };
            let s = self.type_subst(&c, &args);
            let java = matches!(&c, Classifier::Library(lc) if !lc.is_kotlin);
            for m in self.members_of(&c) {
                if m.kind == SymbolKind::Constructor || m.kind.is_classifier() || m.modifiers.has(Modifiers::STATIC) || !self.accessible(&m) {
                    continue;
                }
                if java && m.kind == SymbolKind::Function && m.params.is_empty() && m.type_params.is_empty()
                    && let Some(prop) = java_property_name(&m.name)
                {
                    let mut p = m.clone();
                    p.kind = SymbolKind::Property;
                    p.name = prop;
                    push(p, &s, &mut out);
                }
                push(m, &s, &mut out);
            }
        }
        out
    }

    /// Private members are only visible from the file that declares them.
    fn accessible(&self, m: &Symbol) -> bool {
        m.visibility != crate::symbols::Visibility::Private || matches!(&m.origin, Origin::Source { file, .. } if *file == self.path)
    }

    /// Extension callables applicable to a receiver of type `t` at `at`: member extensions
    /// of implicit receivers, explicitly imported ones, and those of the packages in scope.
    pub fn all_extensions(&self, at: &SyntaxNode, t: &TypeRef) -> Vec<(Symbol, Subst)> {
        let candidates = self.extension_candidates(at);
        self.applicable_to(candidates, t)
    }

    /// Extensions callable at `at` before checking receivers (compute once, then filter
    /// per receiver with [`Engine::applicable_to`]).
    pub fn extension_candidates(&self, at: &SyntaxNode) -> Vec<(Symbol, Subst)> {
        let mut candidates: Vec<(Symbol, Subst)> = Vec::new();
        for (r, _) in self.implicit_receivers(at) {
            candidates.extend(self.all_members(&r).into_iter().filter(|(m, _)| m.receiver.is_some()));
        }
        for sym in self.imported_symbols().1 {
            if sym.receiver.is_some() {
                candidates.push((sym, Subst::new()));
            }
        }
        for pkg in self.callable_packages() {
            let (_, callables) = self.res.package_contents(&pkg);
            candidates.extend(callables.into_iter().filter(|s| s.receiver.is_some()).map(|s| (s, Subst::new())));
        }
        candidates.retain(|(s, _)| self.accessible(s));
        candidates
    }

    /// The candidates whose receiver accepts `t`, most specific first.
    pub fn applicable_to(&self, candidates: Vec<(Symbol, Subst)>, t: &TypeRef) -> Vec<(Symbol, Subst)> {
        self.applicable_extensions(candidates, t)
    }

    /// Constructors of the classifier `fq`.
    pub fn constructors(&self, fq: &str) -> Vec<Symbol> {
        let Some((c, _)) = self.classifier_for(fq) else { return Vec::new() };
        self.members_of(&c).into_iter().filter(|m| m.kind == SymbolKind::Constructor).collect()
    }

    /// Members of `t`'s supertypes that a subclass may override and does not yet:
    /// abstract and open members, interface members, non-final Java methods.
    pub fn overridable_members(&self, t: &TypeRef) -> Vec<(Symbol, Subst)> {
        let closure = self.supertype_closure(t);
        let own: Vec<Symbol> = closure
            .first()
            .and_then(fq_of)
            .and_then(|fq| self.anon_members(fq).or_else(|| self.classifier_for(fq).map(|(c, _)| self.members_of(&c))))
            .unwrap_or_default();
        let declared = |m: &Symbol| own.iter().any(|o| o.name == m.name && o.kind == m.kind && o.params.len() == m.params.len());
        let mut out: Vec<(Symbol, Subst)> = Vec::new();
        let mut seen: HashSet<(String, usize)> = HashSet::new();
        for st in closure.iter().skip(1) {
            let Some(fq) = fq_of(st) else { continue };
            let Some((c, alias_args)) = self.classifier_for(fq) else { continue };
            let args = if alias_args.is_empty() { args_of(st).to_vec() } else { alias_args };
            let s = self.type_subst(&c, &args);
            let interface = c.symbol().kind == SymbolKind::Interface;
            let java = matches!(&c, Classifier::Library(lc) if !lc.is_kotlin);
            for m in self.members_of(&c) {
                if !matches!(m.kind, SymbolKind::Function | SymbolKind::Property) || m.modifiers.has(Modifiers::STATIC) || m.modifiers.has(Modifiers::FINAL) {
                    continue;
                }
                if m.visibility == crate::symbols::Visibility::Private || m.receiver.is_some() && !interface && !m.modifiers.has(Modifiers::OPEN | Modifiers::ABSTRACT) {
                    continue;
                }
                let open = interface || java || m.modifiers.has(Modifiers::OPEN) || m.modifiers.has(Modifiers::ABSTRACT) || m.modifiers.has(Modifiers::OVERRIDE);
                if !open || declared(&m) || !seen.insert((m.name.clone(), m.params.len())) {
                    continue;
                }
                out.push((m, s.clone()));
            }
        }
        out
    }

    /// Is a value of class type `actual` (nullability aside) assignable to class
    /// `expected`? `None` when unsure: unknown supertypes, Java classes (mapped to Kotlin
    /// types), type aliases, non-class types.
    pub fn conforms(&self, actual: &TypeRef, expected: &str) -> Option<bool> {
        let fq = match actual {
            TypeRef::Named { fq: Some(fq), .. } => fq.to_string(),
            _ => return None,
        };
        if fq == "kotlin.Nothing" || expected == "kotlin.Any" {
            return Some(true);
        }
        if matches!(self.res.find_classifier(expected)?, Classifier::Library(lc) if !lc.is_kotlin) {
            return None;
        }
        let classes = std::iter::once(TypeRef::named(&fq)).chain(self.known_supertypes(&TypeRef::named(&fq))?);
        let mut found = false;
        for st in classes {
            let f = fq_of(&st)?;
            match self.res.find_classifier(f)? {
                Classifier::Library(lc) if !lc.is_kotlin && f != "java.lang.Object" => return None,
                Classifier::LibraryAlias(_) => return None,
                Classifier::Source(s) if s.kind == SymbolKind::TypeAlias => return None,
                _ => {}
            }
            found |= f == expected;
        }
        Some(found)
    }

    /// The supertype member that `m` (declared in the class of type `t` without
    /// `override`) has the same signature as, with the FQ name of its class. `None` when
    /// there is none or the supertypes are not fully known. Java classes other than
    /// `Object` are skipped (mapped collection members have Java names).
    pub fn hidden_member(&self, t: &TypeRef, m: &Symbol) -> Option<(Symbol, String)> {
        self.overridden_member(t, m).map(|(s, c, _)| (s, c))
    }

    /// Like [`Engine::hidden_member`], with the substitution of the supertype's type
    /// parameters.
    pub fn overridden_member(&self, t: &TypeRef, m: &Symbol) -> Option<(Symbol, String, Subst)> {
        if !matches!(m.kind, SymbolKind::Function | SymbolKind::Property) {
            return None;
        }
        for st in self.known_supertypes(t)? {
            let fq = fq_of(&st)?;
            let (c, alias_args) = self.classifier_for(fq)?;
            if matches!(&c, Classifier::Library(lc) if !lc.is_kotlin) {
                continue;
            }
            let args = if alias_args.is_empty() { args_of(&st).to_vec() } else { alias_args };
            let s = self.type_subst(&c, &args);
            for sm in self.members_of(&c) {
                if sm.kind != m.kind || sm.name != m.name || sm.params.len() != m.params.len() || sm.receiver.is_some() != m.receiver.is_some() {
                    continue;
                }
                if sm.visibility == crate::symbols::Visibility::Private || sm.modifiers.has(Modifiers::STATIC) {
                    continue;
                }
                let theirs = |t: &TypeRef| substitute(&self.resolve_declared(&sm, t), &s);
                let ours = |t: &TypeRef| self.resolve_declared(m, t);
                let pairs = m.params.iter().map(|p| &p.ty).zip(sm.params.iter().map(|p| &p.ty));
                let mut same = true;
                for (a, b) in pairs.chain(m.receiver.iter().zip(sm.receiver.iter())) {
                    match same_type(&ours(a), &theirs(b)) {
                        Some(true) => {}
                        Some(false) => {
                            same = false;
                            break;
                        }
                        None => return None,
                    }
                }
                if same {
                    return Some((sm, fq.to_string(), s));
                }
            }
        }
        None
    }

    /// Whether `m` (declared in the class of type `t`, with `override`) overrides a supertype
    /// member: a property of that name, or a function with the same parameter types.
    /// `Some(false)` only when every comparison was certain; Java supertypes (whose members
    /// Kotlin sees under mapped names and types) and type aliases make it `None`.
    pub fn overrides_something(&self, t: &TypeRef, m: &Symbol) -> Option<bool> {
        if !matches!(m.kind, SymbolKind::Function | SymbolKind::Property) {
            return None;
        }
        let mut unknown = false;
        for st in self.known_supertypes(t)? {
            let fq = fq_of(&st)?;
            let (c, alias_args) = self.classifier_for(fq)?;
            if matches!(&c, Classifier::Library(lc) if !lc.is_kotlin) {
                unknown |= fq != "java.lang.Object";
                continue;
            }
            let args = if alias_args.is_empty() { args_of(&st).to_vec() } else { alias_args };
            let s = self.type_subst(&c, &args);
            for sm in self.members_of(&c) {
                if sm.name != m.name || sm.visibility == crate::symbols::Visibility::Private || sm.modifiers.has(Modifiers::STATIC) || sm.receiver.is_some() != m.receiver.is_some() {
                    continue;
                }
                if m.kind == SymbolKind::Property {
                    if matches!(sm.kind, SymbolKind::Property | SymbolKind::Field) {
                        return Some(true);
                    }
                    continue;
                }
                if sm.kind != SymbolKind::Function || sm.params.len() != m.params.len() {
                    continue;
                }
                match self.same_signature(m, &Subst::new(), &sm, &s) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => unknown = true,
                }
            }
        }
        if unknown { None } else { Some(false) }
    }

    /// Whether functions `a` and `b` (with their substitutions) take the same parameter and
    /// receiver types (`None`: unknown, e.g. through a type alias).
    fn same_signature(&self, a: &Symbol, sa: &Subst, b: &Symbol, sb: &Subst) -> Option<bool> {
        if a.params.len() != b.params.len() || a.receiver.is_some() != b.receiver.is_some() {
            return Some(false);
        }
        // Types of a project file whose module lacks the standard library resolve to Java
        // classes (`java.lang.String`): not comparable.
        let complete = |s: &Symbol| match &s.origin {
            Origin::Source { file, .. } => self.resolver_for(file).find_classifier("kotlin.Any").is_some(),
            _ => true,
        };
        if !complete(a) || !complete(b) {
            return None;
        }
        // A function's own type parameters are not its class's (`fun <T> f(x: T)` in `C<T>`).
        let own = |s: &Symbol, subst: &Subst| -> Subst { subst.iter().filter(|(k, _)| !s.type_params.iter().any(|tp| &tp.name == *k)).map(|(k, v)| (k.clone(), v.clone())).collect() };
        let (sa, sb) = (own(a, sa), own(b, sb));
        let alias = |t: &TypeRef| fq_of(t).and_then(|fq| self.res.find_classifier(fq)).is_some_and(|c| c.symbol().kind == SymbolKind::TypeAlias);
        let pairs = a.params.iter().map(|p| &p.ty).zip(b.params.iter().map(|p| &p.ty)).chain(a.receiver.iter().zip(b.receiver.iter()));
        let mut result = Some(true);
        for (x, y) in pairs {
            let (x, y) = (substitute(&self.resolve_declared(a, x), &sa), substitute(&self.resolve_declared(b, y), &sb));
            if alias(&x) || alias(&y) {
                result = None;
                continue;
            }
            match same_type(&x, &y) {
                Some(true) => {}
                Some(false) => return Some(false),
                None => result = None,
            }
        }
        result
    }

    /// Explicitly imported names: classifiers `(name, FQ)` and callables (aliases applied).
    pub fn imported_symbols(&self) -> (Vec<(String, String)>, Vec<Symbol>) {
        let (mut classes, mut callables) = (Vec::new(), Vec::new());
        let Some(s) = self.res.summary() else { return (classes, callables) };
        for imp in &s.imports {
            let Some(name) = imp.imported_name() else { continue };
            match self.res.resolve_import(imp) {
                Ok(Resolved::Classifier(c)) => classes.push((name.to_string(), c.fq_name().to_string())),
                Ok(Resolved::Callables(cs)) => callables.extend(cs.into_iter().map(|mut c| {
                    c.name = name.to_string();
                    c
                })),
                _ => {}
            }
        }
        (classes, callables)
    }

    /// Packages whose top-level declarations are in scope without an import, in priority
    /// order: this file's package, star imports, default imports.
    pub fn scope_packages(&self) -> Vec<String> {
        self.callable_packages()
    }

    /// What a classifier name gives access to: nested classifiers (`(name, FQ)`) and
    /// enum entries, object members, Java statics and companion members.
    pub fn all_static_members(&self, c: &Classifier) -> (Vec<(String, String)>, Vec<(Symbol, Subst)>) {
        let sym = c.symbol();
        let mut nested: Vec<(String, String)> = Vec::new();
        let mut members: Vec<(Symbol, Subst)> = Vec::new();
        match c {
            Classifier::Library(lc) => nested.extend(lc.nested.iter().map(|n| (n.clone(), format!("{}.{n}", sym.fq_name)))),
            Classifier::Source(_) => {
                nested.extend(self.members_of(c).into_iter().filter(|m| m.kind.is_classifier()).map(|m| (m.name.clone(), m.fq_name.clone())))
            }
            Classifier::LibraryAlias(_) => {}
        }
        for m in self.members_of(c) {
            if !m.kind.is_classifier() && (m.kind == SymbolKind::EnumEntry || m.modifiers.has(Modifiers::STATIC)) && self.accessible(&m) {
                members.push((m, Subst::new()));
            }
        }
        if sym.kind == SymbolKind::Object {
            members.extend(self.all_members(&class_type(sym)));
        } else {
            let companion = match c {
                Classifier::Library(lc) => lc.companion.clone(),
                _ => None,
            }
            .unwrap_or_else(|| "Companion".into());
            if let Some(comp) = self.res.find_classifier(&format!("{}.{companion}", sym.fq_name)) {
                members.extend(self.all_members(&class_type(comp.symbol())));
                nested.retain(|(n, _)| *n != companion);
            }
        }
        (nested, members)
    }

    /// Names of locals (variables, parameters, local functions and classes) declared
    /// syntactically before `at` in an enclosing scope, innermost first, resolved with
    /// the same rules as name lookup (shadowing respected).
    pub fn locals_at(&self, at: &SyntaxNode) -> Vec<LocalDef> {
        let mut names: Vec<String> = Vec::new();
        let before = at.text_range().start();
        let ident = |n: &SyntaxNode| token_at(n, SyntaxKind::IDENT).map(|t| ast::ident_text(&t));
        let params = |list: &SyntaxNode, names: &mut Vec<String>| {
            for p in list.children().filter(|c| c.kind() == SyntaxKind::VALUE_PARAMETER) {
                names.extend(ident(&p));
                for d in p.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_DECLARATION) {
                    names.extend(d.children().filter(|e| e.kind() == SyntaxKind::DESTRUCTURING_ENTRY).filter_map(|e| ident(&e)));
                }
            }
        };
        for anc in at.ancestors().skip(1) {
            match anc.kind() {
                SyntaxKind::BLOCK => {
                    for st in anc.children().filter(|s| s.text_range().end() <= before) {
                        match st.kind() {
                            SyntaxKind::PROPERTY => {
                                names.extend(ident(&st));
                                for d in st.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_DECLARATION) {
                                    names.extend(d.children().filter(|e| e.kind() == SyntaxKind::DESTRUCTURING_ENTRY).filter_map(|e| ident(&e)));
                                }
                            }
                            SyntaxKind::FUN | SyntaxKind::CLASS | SyntaxKind::OBJECT_DECLARATION => names.extend(ident(&st)),
                            _ => {}
                        }
                    }
                }
                SyntaxKind::LAMBDA_EXPR => match anc.children().find(|c| c.kind() == SyntaxKind::LAMBDA_PARAMETER_LIST) {
                    Some(list) => params(&list, &mut names),
                    None => names.push("it".into()),
                },
                SyntaxKind::FUN | SyntaxKind::SECONDARY_CONSTRUCTOR | SyntaxKind::CATCH_CLAUSE | SyntaxKind::PROPERTY_ACCESSOR | SyntaxKind::ANONYMOUS_FUNCTION => {
                    if let Some(list) = anc.children().find(|c| c.kind() == SyntaxKind::VALUE_PARAMETER_LIST) {
                        params(&list, &mut names);
                    }
                    if anc.kind() == SyntaxKind::PROPERTY_ACCESSOR {
                        names.push("field".into());
                    }
                }
                SyntaxKind::FOR_EXPR => {
                    for p in anc.children().filter(|c| c.kind() == SyntaxKind::VALUE_PARAMETER) {
                        names.extend(ident(&p));
                    }
                    for d in anc.children().filter(|c| c.kind() == SyntaxKind::DESTRUCTURING_DECLARATION) {
                        names.extend(d.children().filter(|e| e.kind() == SyntaxKind::DESTRUCTURING_ENTRY).filter_map(|e| ident(&e)));
                    }
                }
                SyntaxKind::WHEN_EXPR => {
                    if let Some(subject) = anc.children().find(|c| c.kind() == SyntaxKind::WHEN_SUBJECT)
                        && let Some(p) = subject.children().find(|c| c.kind() == SyntaxKind::PROPERTY)
                    {
                        names.extend(ident(&p));
                    }
                }
                // Constructor parameters are visible in initializers and property initializers.
                SyntaxKind::CLASS => {
                    if let Some(list) = anc
                        .children()
                        .find(|c| c.kind() == SyntaxKind::PRIMARY_CONSTRUCTOR)
                        .and_then(|c| c.children().find(|l| l.kind() == SyntaxKind::VALUE_PARAMETER_LIST))
                    {
                        let in_init = at.ancestors().any(|a| a.kind() == SyntaxKind::CLASS_INITIALIZER)
                            || at.ancestors().take_while(|a| a != &anc).any(|a| a.kind() == SyntaxKind::PROPERTY && a.parent().is_some_and(|p| p.kind() == SyntaxKind::CLASS_BODY));
                        if in_init {
                            params(&list, &mut names);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut seen = HashSet::new();
        names
            .into_iter()
            .filter(|n| !n.is_empty() && n != "_" && seen.insert(n.clone()))
            .filter_map(|n| self.find_local(at, &n))
            .collect()
    }
}

/// `getName` → `name`, `isEnabled` → `isEnabled` (Kotlin's synthetic Java properties).
pub fn java_property_name(method: &str) -> Option<String> {
    let rest = method.strip_prefix("get").filter(|r| r.chars().next().is_some_and(char::is_uppercase));
    if let Some(r) = rest {
        return Some(decapitalize_smart(r));
    }
    method.strip_prefix("is").filter(|r| r.chars().next().is_some_and(char::is_uppercase)).map(|_| method.to_string())
}

/// Kotlin's property names for Java getters: `Name` → `name`, `ID` → `id`,
/// `URLConnection` → `urlConnection` (a leading run of capitals is lowered, except the
/// last one when a lowercase letter follows).
fn decapitalize_smart(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let run = chars.iter().take_while(|c| c.is_ascii_uppercase()).count();
    if run <= 1 {
        return chars.iter().enumerate().map(|(i, c)| if i == 0 { c.to_ascii_lowercase() } else { *c }).collect();
    }
    let lower_until = if run < chars.len() && chars[run].is_lowercase() { run - 1 } else { run };
    chars.iter().enumerate().map(|(i, c)| if i < lower_until { c.to_ascii_lowercase() } else { *c }).collect()
}

/// Members the compiler generates for a source class: `copy`/`componentN` of data
/// classes, `values`/`valueOf`/`entries` of enums.
fn synthesized_members(class: &Symbol, members: &[Symbol]) -> Vec<Symbol> {
    let mut out = Vec::new();
    if class.kind == SymbolKind::Enum {
        out.extend(enum_statics(class, members));
    }
    if class.modifiers.has(Modifiers::DATA) {
        let ctor = members.iter().find(|m| m.kind == SymbolKind::Constructor);
        let props: Vec<&Symbol> = match ctor.map(|c| &c.origin) {
            Some(Origin::Source { range: ctor_range, .. }) => members
                .iter()
                .filter(|m| m.kind == SymbolKind::Property && matches!(&m.origin, Origin::Source { range, .. } if ctor_range.contains_range(*range)))
                .collect(),
            _ => Vec::new(),
        };
        let synth = |name: &str, kind: SymbolKind| {
            let mut s = Symbol::new(kind, name, format!("{}.{name}", class.fq_name), class.origin.clone());
            s.modifiers.set(Modifiers::SYNTHETIC);
            s
        };
        if !members.iter().any(|m| m.name == "copy") {
            let mut copy = synth("copy", SymbolKind::Function);
            copy.params = props.iter().map(|p| crate::symbols::Param { name: p.name.clone(), ty: p.ty.clone().unwrap_or(TypeRef::Error), has_default: true, vararg: false }).collect();
            copy.ty = Some(class_type(class));
            out.push(copy);
        }
        for (i, p) in props.iter().enumerate() {
            let name = format!("component{}", i + 1);
            if !members.iter().any(|m| m.name == name) {
                let mut c = synth(&name, SymbolKind::Function);
                c.modifiers.set(Modifiers::OPERATOR);
                c.ty = p.ty.clone();
                out.push(c);
            }
        }
    }
    out
}

fn enum_statics(class: &Symbol, members: &[Symbol]) -> Vec<Symbol> {
    let t = class_type(class);
    let arg = |ty: TypeRef| TypeArg::Type { variance: crate::symbols::Variance::Invariant, ty };
    let mut out = Vec::new();
    let mut add = |name: &str, kind: SymbolKind, ty: TypeRef, params: Vec<crate::symbols::Param>| {
        if !members.iter().any(|m| m.name == name) {
            let mut s = Symbol::new(kind, name, format!("{}.{name}", class.fq_name), class.origin.clone());
            s.modifiers.set(Modifiers::STATIC);
            s.modifiers.set(Modifiers::SYNTHETIC);
            s.ty = Some(ty);
            s.params = params;
            out.push(s);
        }
    };
    add("values", SymbolKind::Function, TypeRef::with_args("kotlin.Array", vec![arg(t.clone())]), Vec::new());
    add(
        "valueOf",
        SymbolKind::Function,
        t.clone(),
        vec![crate::symbols::Param { name: "value".into(), ty: TypeRef::named("kotlin.String"), has_default: false, vararg: false }],
    );
    add("entries", SymbolKind::Property, TypeRef::with_args("kotlin.enums.EnumEntries", vec![arg(t)]), Vec::new());
    out
}

// ------------------------------------------------------------ checks (diagnostics)

/// A member a concrete subclass must implement.
pub struct AbstractMember {
    pub symbol: Symbol,
    pub subst: Subst,
    /// Declared in an interface (rather than an abstract class).
    pub from_interface: bool,
    /// Declared in a Java class.
    pub java: bool,
}

impl<'s> Engine<'s> {
    pub fn classifier(&self, fq: &str) -> Option<Classifier> {
        self.classifier_for(fq).map(|(c, _)| c)
    }

    /// The parameter names an annotation `fq` accepts by name: its constructor's (Kotlin),
    /// or its element methods (Java). `None` when they are not known.
    pub fn annotation_parameters(&self, fq: &str) -> Option<Vec<String>> {
        let (c, _) = self.classifier_for(fq)?;
        let members = self.members_of(&c);
        if matches!(&c, Classifier::Library(lc) if !lc.is_kotlin) {
            return Some(members.iter().filter(|m| m.kind == SymbolKind::Function && m.params.is_empty()).map(|m| m.name.clone()).collect());
        }
        let ctors: Vec<&Symbol> = members.iter().filter(|m| m.kind == SymbolKind::Constructor).collect();
        if ctors.is_empty() {
            return None;
        }
        Some(ctors.iter().flat_map(|c| c.params.iter().map(|p| p.name.clone())).collect())
    }

    /// Supertype closure of `t` without `t` itself, or `None` if some supertype declared in
    /// sources does not resolve (members would be unknown).
    pub fn known_supertypes(&self, t: &TypeRef) -> Option<Vec<TypeRef>> {
        let closure = self.supertype_closure(t);
        for st in &closure {
            let fq = fq_of(st)?;
            if self.anon_members(fq).is_some() {
                continue;
            }
            let (c, _) = self.classifier_for(fq)?;
            if let Classifier::Source(sym) = &c {
                // Every declared supertype must be found.
                for d in &sym.supertypes {
                    let r = self.resolve_declared(sym, d);
                    if fq_of(&r).is_none_or(|f| self.classifier_for(f).is_none()) {
                        return None;
                    }
                }
            }
        }
        Some(closure.into_iter().skip(1).collect())
    }

    /// Abstract members of `t`'s supertypes that neither `t` nor any supertype implements.
    /// Members of `java.lang`/`java.util` types are skipped (Kotlin maps them to its own
    /// collection and string types, with other names). `None`: the hierarchy is not fully known.
    pub fn unimplemented_members(&self, t: &TypeRef) -> Option<Vec<AbstractMember>> {
        let supers = self.known_supertypes(t)?;
        // Delegation (`: I by d`) and Java classes (implementing Kotlin's mapped collection
        // members under Java names) make implementations invisible here.
        // Plain Java interfaces are fine (`Runnable`, a library's listener), unless a Kotlin
        // type mapped to Java (collections, `CharSequence`, `Number`…) is also implemented.
        let plain_java = |fq: &str| !fq.starts_with("java.util.") && (!fq.starts_with("java.lang.") || matches!(fq, "java.lang.Runnable" | "java.lang.AutoCloseable"));
        let kotlin_mapped = supers.iter().filter_map(fq_of).any(|f| f.starts_with("kotlin.collections.") || matches!(f, "kotlin.CharSequence" | "kotlin.Comparable" | "kotlin.Number" | "kotlin.Throwable" | "kotlin.Enum" | "kotlin.Annotation"));
        for st in &supers {
            match fq_of(st).and_then(|fq| self.classifier_for(fq)).map(|(c, _)| c) {
                Some(Classifier::Library(lc)) if !lc.is_kotlin && lc.symbol.fq_name != "java.lang.Object" => {
                    if lc.symbol.kind != SymbolKind::Interface || !plain_java(&lc.symbol.fq_name) || kotlin_mapped {
                        return None;
                    }
                }
                Some(Classifier::Source(sym)) if self.delegates(&sym) => return None,
                _ => {}
            }
        }
        let own_fq = fq_of(t)?.to_string();
        let own: Vec<Symbol> = match self.anon_members(&own_fq) {
            Some(m) => m,
            None => self.members_of(&self.classifier_for(&own_fq)?.0),
        };
        // Concrete members (with their substitution): an abstract member is implemented by
        // one with its name and (for functions) its parameter types.
        let mut implemented: Vec<(Symbol, Subst)> = own.into_iter().map(|m| (m, Subst::new())).collect();
        let mut abstract_members: Vec<AbstractMember> = Vec::new();
        for st in &supers {
            let Some(fq) = fq_of(st) else { continue };
            let Some((c, alias_args)) = self.classifier_for(fq) else { continue };
            let args = if alias_args.is_empty() { args_of(st).to_vec() } else { alias_args };
            let subst = self.type_subst(&c, &args);
            let interface = c.symbol().kind == SymbolKind::Interface;
            let java = matches!(&c, Classifier::Library(lc) if !lc.is_kotlin);
            let mapped = !plain_java(fq) && (fq.starts_with("java.lang.") || fq.starts_with("java.util."));
            for m in self.members_of(&c) {
                if !matches!(m.kind, SymbolKind::Function | SymbolKind::Property) || m.modifiers.has(Modifiers::STATIC) {
                    continue;
                }
                if m.modifiers.has(Modifiers::ABSTRACT) {
                    if !mapped {
                        abstract_members.push(AbstractMember { symbol: m, subst: subst.clone(), from_interface: interface, java });
                    }
                } else {
                    implemented.push((m, subst.clone()));
                }
            }
        }
        let implements = |a: &AbstractMember| {
            matches!(a.symbol.name.as_str(), "equals" | "hashCode" | "toString")
                || implemented.iter().any(|(m, s)| {
                    m.name == a.symbol.name
                        && match a.symbol.kind {
                            SymbolKind::Property => matches!(m.kind, SymbolKind::Property | SymbolKind::Field),
                            // Java members (platform, `Object` and array types) by name and
                            // arity; unknown comparisons count as implemented.
                            _ if a.java => m.kind == SymbolKind::Function && m.params.len() == a.symbol.params.len(),
                            _ => m.kind == SymbolKind::Function && self.same_signature(m, s, &a.symbol, &a.subst) != Some(false),
                        }
                })
        };
        let mut seen = HashSet::new();
        Some(abstract_members.into_iter().filter(|a| !implements(a) && seen.insert(a.symbol.signature())).collect())
    }

    /// A source class with a delegated supertype (`: I by d`).
    fn delegates(&self, sym: &Symbol) -> bool {
        let Origin::Source { file, range, .. } = &sym.origin else { return false };
        let Some(f) = self.snap.file(file) else { return false };
        let root = f.parse().syntax();
        let Some(decl) = crate::syntax::covering(&root, *range) else { return false };
        let node = match decl {
            rowan::NodeOrToken::Node(n) => n,
            rowan::NodeOrToken::Token(t) => match t.parent() {
                Some(p) => p,
                None => return false,
            },
        };
        node.ancestors()
            .find(|a| matches!(a.kind(), SyntaxKind::CLASS | SyntaxKind::OBJECT_DECLARATION))
            .is_some_and(|c| c.children().filter(|l| l.kind() == SyntaxKind::SUPER_TYPE_LIST).any(|l| l.children().any(|e| e.kind() == SyntaxKind::DELEGATED_SUPER_TYPE_ENTRY)))
    }

    /// Names of all members of `t`'s supertypes, or `None` if the hierarchy is not fully known.
    pub fn supertype_member_names(&self, t: &TypeRef) -> Option<HashSet<String>> {
        let supers = self.known_supertypes(t)?;
        let mut out = HashSet::new();
        for st in &supers {
            let Some(fq) = fq_of(st) else { continue };
            if let Some(members) = self.anon_members(fq) {
                out.extend(members.into_iter().map(|m| m.name));
                continue;
            }
            let (c, _) = self.classifier_for(fq)?;
            out.extend(self.members_of(&c).into_iter().map(|m| m.name));
        }
        Some(out)
    }

    /// Every function a call through `callee` (the call's NAME_REF) could resolve to, over
    /// all resolution levels (Kotlin falls through to outer levels when no inner candidate
    /// applies). `None` when the candidates are not fully known: local functions, values
    /// that may be invoked, unknown receivers, SAM constructors.
    pub fn call_candidates(&self, callee: &SyntaxNode) -> Option<Vec<(Symbol, Subst)>> {
        let key = callee.text_range();
        if let Some(hit) = self.candidates.borrow().get(&key) {
            return hit.clone();
        }
        let complete = DEPTH.get() < 40;
        let r = self.call_candidates_uncached(callee);
        if complete {
            self.candidates.borrow_mut().insert(key, r.clone());
        }
        r
    }

    fn call_candidates_uncached(&self, callee: &SyntaxNode) -> Option<Vec<(Symbol, Subst)>> {
        let tok = token_at(callee, SyntaxKind::IDENT)?;
        let name = ast::ident_text(&tok);
        let call = callee.parent().filter(|p| p.kind() == SyntaxKind::CALL_EXPR)?;
        let mut out: Vec<(Symbol, Subst)> = Vec::new();
        let functions = |v: Vec<(Symbol, Subst)>| -> Option<Vec<(Symbol, Subst)>> {
            // A property of that name could be invoked (`invoke` operator).
            if v.iter().any(|(s, _)| !matches!(s.kind, SymbolKind::Function | SymbolKind::Constructor)) {
                return None;
            }
            Some(v)
        };
        match call.parent() {
            Some(outer) if matches!(outer.kind(), SyntaxKind::DOT_QUALIFIED_EXPR | SyntaxKind::SAFE_QUALIFIED_EXPR) && first_expr_child(&outer).as_ref() != Some(&call) => {
                let recv = first_expr_child(&outer)?;
                match self.resolve_qualifier(&recv) {
                    Qualifier::Value(t) => {
                        fq_of(&t)?;
                        out.extend(functions(self.members_named(&t, &name))?);
                        out.extend(functions(self.member_extensions(&recv, &t, &name))?);
                        out.extend(functions(self.extensions(&t, &name))?);
                    }
                    Qualifier::Static(c) => {
                        // Nested class constructors and companion/static functions of that name.
                        let (nested, members) = self.all_static_members(&c);
                        for (_, fq) in nested.iter().filter(|(n, _)| *n == name) {
                            let cls = self.res.find_classifier(fq)?;
                            out.extend(self.constructor_candidates(cls.symbol())?);
                        }
                        for (m, s) in members.into_iter().filter(|(m, _)| m.name == name) {
                            if !matches!(m.kind, SymbolKind::Function | SymbolKind::Constructor) {
                                return None;
                            }
                            out.push((m, s));
                        }
                    }
                    Qualifier::Package(p) => {
                        let fq = format!("{p}.{name}");
                        if let Some(c) = self.res.find_classifier(&fq) {
                            out.extend(self.constructor_candidates(c.symbol())?);
                        } else {
                            out.extend(functions(self.res.top_level_callables(&p, &name).into_iter().map(|s| (s, Subst::new())).collect())?);
                        }
                    }
                    Qualifier::Unknown => return None,
                }
            }
            Some(outer) if outer.kind() == SyntaxKind::CALLABLE_REFERENCE => return None,
            _ => {
                if self.find_local(callee, &name).is_some() {
                    return None;
                }
                for (recv, cls) in self.implicit_receivers(callee) {
                    out.extend(functions(self.members_named(&recv, &name))?);
                    if let Some(c) = &cls {
                        for d in self.static_members(c, &name) {
                            match d {
                                Def::Symbol { sym, subst } if matches!(sym.kind, SymbolKind::Function | SymbolKind::Constructor) => out.push((sym, subst)),
                                _ => return None,
                            }
                        }
                    }
                    out.extend(functions(self.member_extensions(callee, &recv, &name))?);
                    out.extend(functions(self.extensions(&recv, &name))?);
                }
                let mut top = self.imported_callables(&name);
                for pkg in self.callable_packages() {
                    top.extend(self.res.top_level_callables(&pkg, &name));
                }
                out.extend(functions(top.into_iter().filter(|s| s.receiver.is_none()).map(|s| (s, Subst::new())).collect())?);
                let scope = scope_at(callee, &self.package(), &mut self.locals_cache.borrow_mut());
                match self.res.resolve_type_name(&[name.as_str()], &scope) {
                    Ok(Resolved::Classifier(c)) => out.extend(self.constructor_candidates(c.symbol())?),
                    Ok(Resolved::Local(_)) | Ok(Resolved::TypeParameter(_)) => return None,
                    _ => {}
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// Constructors of a class used as a call; `None` for interfaces (SAM constructors),
    /// aliases and classes whose constructors are not known.
    fn constructor_candidates(&self, sym: &Symbol) -> Option<Vec<(Symbol, Subst)>> {
        if !matches!(sym.kind, SymbolKind::Class | SymbolKind::Enum) {
            return None;
        }
        // `Foo { }` may call the companion's `operator fun invoke`.
        let c = self.res.find_classifier(&sym.fq_name)?;
        if self.all_static_members(&c).1.iter().any(|(m, _)| m.name == "invoke") {
            return None;
        }
        let ctors = self.constructors(&sym.fq_name);
        if ctors.is_empty() {
            return None;
        }
        Some(ctors.into_iter().map(|c| (c, Subst::new())).collect())
    }
}

/// Whether `at` (inside `class`) sees the primary constructor's plain parameters.
fn ctor_params_visible(at: &SyntaxNode, class: &SyntaxNode) -> bool {
    let path: Vec<SyntaxNode> = at.ancestors().take_while(|a| a != class).collect();
    // The class member containing `at`, if `at` is in the body.
    let Some(i) = path.iter().position(|a| a.parent().is_some_and(|p| p.kind() == SyntaxKind::CLASS_BODY && p.parent().as_ref() == Some(class))) else { return true };
    let member = &path[i];
    match member.kind() {
        SyntaxKind::CLASS_INITIALIZER => true,
        SyntaxKind::PROPERTY => !path[..i].iter().any(|a| a.kind() == SyntaxKind::PROPERTY_ACCESSOR),
        _ => false,
    }
}

// ------------------------------------------------------------ smart casts

/// What a condition says about a variable.
#[derive(Clone, Debug)]
enum Fact {
    Is(TypeRef),
    NotNull,
}

impl<'s> Engine<'s> {
    /// The type of the local `l` at the use `at`, narrowed by the checks that must have
    /// passed to get there: enclosing `if`/`when` branches, `&&`/`||` operands, and earlier
    /// guards in the same block (`if (x == null) return`, `require(x is T)`). Only for
    /// locals that cannot change between the check and the use: `val`s, parameters, and
    /// `var`s not assigned in between (nor in a lambda).
    pub fn smart_cast(&self, at: &SyntaxNode, l: &LocalDef, declared: TypeRef) -> TypeRef {
        if !matches!(l.kind, LocalKind::Val | LocalKind::Var | LocalKind::Parameter) || !self.narrowable(at, l) {
            return declared;
        }
        let assignments = if l.kind == LocalKind::Var {
            match self.var_assignments(at, l) {
                Some(a) => a,
                None => return declared,
            }
        } else {
            Vec::new()
        };
        let use_at = at.text_range().start();
        // A check holds at the use if the variable is not assigned after it, before the use.
        let holds = |site: &SyntaxNode| !assignments.iter().any(|&a| a > site.text_range().end() && a <= use_at);
        let mut facts: Vec<Fact> = Vec::new();
        let mut child = at.clone();
        while let Some(parent) = child.parent() {
            // Facts established before the declaration are about something else.
            if parent.text_range().contains_range(l.name_range) && parent.kind() != SyntaxKind::BLOCK {
                break;
            }
            match parent.kind() {
                SyntaxKind::IF_EXPR => {
                    if let Some(cond) = parent.children().find(|c| c.kind() == SyntaxKind::CONDITION).and_then(|c| c.first_child()) {
                        match child.kind() {
                            SyntaxKind::THEN_BRANCH if holds(&cond) => self.facts(&cond, l, true, &mut facts),
                            SyntaxKind::ELSE_BRANCH if holds(&cond) => self.facts(&cond, l, false, &mut facts),
                            _ => {}
                        }
                    }
                }
                SyntaxKind::BINARY_EXPR if parent.first_child().as_ref() != Some(&child) => {
                    let op = parent.children().find(|c| c.kind() == SyntaxKind::OPERATION_REFERENCE).map(|o| o.text().to_string());
                    if let Some(left) = parent.first_child().filter(|l| holds(l)) {
                        match op.as_deref() {
                            Some("&&") => self.facts(&left, l, true, &mut facts),
                            Some("||") => self.facts(&left, l, false, &mut facts),
                            _ => {}
                        }
                    }
                }
                SyntaxKind::WHEN_ENTRY if child.kind() == SyntaxKind::BODY => {
                    // No assignment from the `when` to the use.
                    let start = parent.parent().map_or(parent.text_range().start(), |w| w.text_range().start());
                    if !assignments.iter().any(|&a| a >= start && a < use_at) {
                        self.when_facts(&parent, l, &mut facts);
                    }
                }
                SyntaxKind::WHILE_EXPR if child.kind() == SyntaxKind::BODY => {
                    if let Some(cond) = parent.children().find(|c| c.kind() == SyntaxKind::CONDITION).and_then(|c| c.first_child()).filter(|c| holds(c)) {
                        self.facts(&cond, l, true, &mut facts);
                    }
                }
                SyntaxKind::BLOCK => {
                    for stmt in parent.children().take_while(|s| *s != child) {
                        if holds(&stmt) {
                            self.guard_facts(&stmt, l, &mut facts);
                        }
                    }
                    if parent.text_range().contains_range(l.name_range) {
                        break;
                    }
                }
                _ => {}
            }
            child = parent;
        }
        // The innermost `is` wins; `!= null` strips nullability.
        let mut t = declared;
        let mut not_null = false;
        let mut cast = None;
        for f in facts {
            match f {
                Fact::Is(ty) if cast.is_none() => cast = Some(ty),
                Fact::NotNull => not_null = true,
                _ => {}
            }
        }
        if let Some(c) = cast {
            t = c;
        }
        if not_null { non_null(t) } else { t }
    }

    /// Cheap pre-check: the scope of `l` has `is`/`!is`, `null` or a `require`-like call.
    fn narrowable(&self, at: &SyntaxNode, l: &LocalDef) -> bool {
        if let Some(&hit) = self.narrowable.borrow().get(&l.name_range) {
            return hit;
        }
        let scope = at.ancestors().find(|a| a.text_range().contains_range(l.name_range) && matches!(a.kind(), SyntaxKind::BLOCK | SyntaxKind::FUN | SyntaxKind::LAMBDA_EXPR | SyntaxKind::KOTLIN_FILE));
        let hit = scope.is_some_and(|s| {
            s.descendants_with_tokens().filter_map(|t| t.into_token()).any(|t| match t.kind() {
                SyntaxKind::IS_KW | SyntaxKind::NOT_IS_KW | SyntaxKind::NULL_KW => true,
                SyntaxKind::IDENT => matches!(t.text(), "require" | "check" | "assert" | "requireNotNull" | "checkNotNull"),
                _ => false,
            })
        });
        self.narrowable.borrow_mut().insert(l.name_range, hit);
        hit
    }

    /// `r` is a use of the local `l`.
    fn refers(&self, r: &SyntaxNode, l: &LocalDef) -> bool {
        if is_receiver_local(l) {
            return r.kind() == SyntaxKind::THIS_EXPR && self.this_owner(r).is_some_and(|o| o.text_range().start() == l.name_range.start());
        }
        r.kind() == SyntaxKind::NAME_REF && r.text() == l.name.as_str() && self.find_local(r, &l.name).is_some_and(|x| x.name_range == l.name_range)
    }

    /// What `cond` being `truth` says about `l` (facts are collected innermost first).
    fn facts(&self, cond: &SyntaxNode, l: &LocalDef, truth: bool, out: &mut Vec<Fact>) {
        match cond.kind() {
            SyntaxKind::PAREN_EXPR => {
                if let Some(inner) = cond.children().last() {
                    self.facts(&inner, l, truth, out);
                }
            }
            SyntaxKind::PREFIX_EXPR if cond.children().find(|c| c.kind() == SyntaxKind::OPERATION_REFERENCE).is_some_and(|o| o.text() == "!") => {
                if let Some(inner) = cond.children().last() {
                    self.facts(&inner, l, !truth, out);
                }
            }
            SyntaxKind::IS_EXPR => {
                let negated = cond.children().find(|c| c.kind() == SyntaxKind::OPERATION_REFERENCE).is_some_and(|o| o.text() == "!is");
                if negated != truth
                    && cond.first_child().is_some_and(|r| self.refers(&r, l))
                    && let Some(ty) = cond.children().find_map(ast::TypeRef::cast)
                {
                    out.push(Fact::Is(self.resolve_syntax_type(&ty)));
                }
            }
            SyntaxKind::BINARY_EXPR => {
                let op = cond.children().find(|c| c.kind() == SyntaxKind::OPERATION_REFERENCE).map(|o| o.text().to_string()).unwrap_or_default();
                let operands: Vec<SyntaxNode> = cond.children().filter(|c| c.kind() != SyntaxKind::OPERATION_REFERENCE).collect();
                let [left, right] = operands.as_slice() else { return };
                match (op.as_str(), truth) {
                    ("&&", true) | ("||", false) => {
                        self.facts(right, l, truth, out);
                        self.facts(left, l, truth, out);
                    }
                    ("!=" | "!==", _) | ("==" | "===", _) => {
                        let null = |n: &SyntaxNode| n.kind() == SyntaxKind::LITERAL && n.text() == "null";
                        let ours = (self.refers(left, l) && null(right)) || (self.refers(right, l) && null(left));
                        let not_null = op.starts_with('!') == truth;
                        if ours && not_null {
                            out.push(Fact::NotNull);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// The facts holding in the body of `entry`: its condition, and the earlier entries'
    /// conditions not having matched.
    fn when_facts(&self, entry: &SyntaxNode, l: &LocalDef, out: &mut Vec<Fact>) {
        let Some(when) = entry.parent() else { return };
        let subject = when.children().find(|c| c.kind() == SyntaxKind::WHEN_SUBJECT).and_then(|s| s.first_child());
        let conditions = |e: &SyntaxNode| e.children().filter(|c| c.kind() == SyntaxKind::WHEN_CONDITION).collect::<Vec<_>>();
        let about_l = subject.as_ref().is_some_and(|s| self.refers(s, l));
        if subject.is_some() && !about_l {
            return;
        }
        let fact_of = |c: &SyntaxNode, truth: bool, out: &mut Vec<Fact>| {
            if about_l {
                let is = c.children().find(|x| x.kind() == SyntaxKind::OPERATION_REFERENCE).map(|o| o.text().to_string());
                match is.as_deref() {
                    Some("is") if truth => {
                        if let Some(ty) = c.children().find_map(ast::TypeRef::cast) {
                            out.push(Fact::Is(self.resolve_syntax_type(&ty)));
                        }
                    }
                    Some("!is") if !truth => {
                        if let Some(ty) = c.children().find_map(ast::TypeRef::cast) {
                            out.push(Fact::Is(self.resolve_syntax_type(&ty)));
                        }
                    }
                    None if !truth && c.first_child().is_some_and(|x| x.kind() == SyntaxKind::LITERAL && x.text() == "null") => out.push(Fact::NotNull),
                    _ => {}
                }
            } else if let Some(e) = c.first_child() {
                self.facts(&e, l, truth, out);
            }
        };
        // This entry's single condition held.
        if let [c] = conditions(entry).as_slice() {
            fact_of(c, true, out);
        }
        // Every condition of the earlier entries failed.
        for prev in when.children().filter(|c| c.kind() == SyntaxKind::WHEN_ENTRY).take_while(|e| e != entry) {
            for c in conditions(&prev) {
                fact_of(&c, false, out);
            }
        }
    }

    /// Facts after the statement `stmt` completed normally: `if (c) return` (c was false),
    /// `require(c)` / `check(c)` (c was true), `requireNotNull(x)` / `checkNotNull(x)`.
    /// `n` never completes normally: a jump, or a call of a function returning `Nothing`
    /// (`error()`, `x.fail()`, ...).
    fn jumps(&self, n: &SyntaxNode) -> bool {
        match n.kind() {
            SyntaxKind::BLOCK => n.children().last().is_some_and(|c| self.jumps(&c)),
            SyntaxKind::CALL_EXPR | SyntaxKind::DOT_QUALIFIED_EXPR | SyntaxKind::SAFE_QUALIFIED_EXPR if !jumps(n) => {
                let call = if n.kind() == SyntaxKind::CALL_EXPR { Some(n.clone()) } else { n.last_child().filter(|c| c.kind() == SyntaxKind::CALL_EXPR) };
                let Some(callee) = call.and_then(|c| c.first_child()).filter(|c| c.kind() == SyntaxKind::NAME_REF) else { return false };
                let defs = self.resolve_name_ref(&callee);
                !defs.is_empty()
                    && defs.iter().all(|d| match d {
                        Def::Symbol { sym, .. } => sym.kind == SymbolKind::Function && sym.ty.as_ref().is_some_and(|t| matches!(self.resolve_declared(sym, t), TypeRef::Named { ref fq, nullable: false, .. } if fq.as_deref() == Some("kotlin.Nothing"))),
                        _ => false,
                    })
            }
            _ => jumps(n),
        }
    }

    fn guard_facts(&self, stmt: &SyntaxNode, l: &LocalDef, out: &mut Vec<Fact>) {
        match stmt.kind() {
            SyntaxKind::IF_EXPR => {
                let branch = |k: SyntaxKind| stmt.children().find(|c| c.kind() == k).and_then(|b| b.first_child());
                let Some(cond) = stmt.children().find(|c| c.kind() == SyntaxKind::CONDITION).and_then(|c| c.first_child()) else { return };
                let (then, els) = (branch(SyntaxKind::THEN_BRANCH), branch(SyntaxKind::ELSE_BRANCH));
                match (then.as_ref().is_some_and(|t| self.jumps(t)), els.as_ref().is_some_and(|t| self.jumps(t))) {
                    (true, false) => self.facts(&cond, l, false, out),
                    (false, true) => self.facts(&cond, l, true, out),
                    _ => {}
                }
            }
            SyntaxKind::CALL_EXPR => {
                let name = stmt.first_child().filter(|c| c.kind() == SyntaxKind::NAME_REF).map(|c| c.text().to_string()).unwrap_or_default();
                let first = stmt.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT_LIST).and_then(|a| a.children().find(|c| c.kind() == SyntaxKind::VALUE_ARGUMENT)).and_then(|a| a.children().last());
                let Some(arg) = first else { return };
                match name.as_str() {
                    "require" | "check" | "assert" => self.facts(&arg, l, true, out),
                    "requireNotNull" | "checkNotNull" if self.refers(&arg, l) => out.push(Fact::NotNull),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Where the `var` `l` is assigned (or incremented) in its scope; `None` when a lambda
    /// assigns it (it may change at any time).
    fn var_assignments(&self, at: &SyntaxNode, l: &LocalDef) -> Option<Vec<crate::syntax::TextSize>> {
        let scope = at.ancestors().find(|a| a.text_range().contains_range(l.name_range) && matches!(a.kind(), SyntaxKind::BLOCK | SyntaxKind::FUN | SyntaxKind::LAMBDA_EXPR))?;
        let mut out = Vec::new();
        for r in scope.descendants().filter(|d| d.kind() == SyntaxKind::NAME_REF && d.text() == l.name.as_str()) {
            let Some(p) = r.parent() else { continue };
            let assigned = match p.kind() {
                SyntaxKind::BINARY_EXPR => p.first_child().as_ref() == Some(&r) && crate::analysis::lints::assignment_op(&p).is_some(),
                SyntaxKind::PREFIX_EXPR | SyntaxKind::POSTFIX_EXPR => p.descendants_with_tokens().any(|t| matches!(t.kind(), SyntaxKind::PLUS2 | SyntaxKind::MINUS2)),
                _ => false,
            };
            if !assigned || self.find_local(&r, &l.name).is_none_or(|x| x.name_range != l.name_range) {
                continue;
            }
            if r.ancestors().take_while(|a| *a != scope).any(|a| matches!(a.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::ANONYMOUS_FUNCTION | SyntaxKind::FUN | SyntaxKind::OBJECT_LITERAL)) {
                return None;
            }
            // The new value counts once the assignment completes (`x = x.next` reads the old).
            out.push(p.text_range().end());
        }
        Some(out)
    }
}

/// A branch that never completes normally: `return`, `throw`, `break`, `continue`,
/// `error()`/`TODO()`, or a block ending in one.
fn jumps(n: &SyntaxNode) -> bool {
    match n.kind() {
        SyntaxKind::RETURN_EXPR | SyntaxKind::THROW_EXPR | SyntaxKind::BREAK_EXPR | SyntaxKind::CONTINUE_EXPR => true,
        SyntaxKind::CALL_EXPR => n.first_child().is_some_and(|c| matches!(c.text().to_string().as_str(), "error" | "TODO" | "fail")),
        SyntaxKind::BLOCK => n.children().last().is_some_and(|c| jumps(&c)),
        _ => false,
    }
}

