// Derived in part from Flutter's impeller/compiler/impellerc_main.cc and
// spirv_compiler.cc (the failure header, "Could not open input file." and
// "Runtime stage information was nil.", word for word), Copyright 2013 The
// Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.
//
// The messages under the header are glslang's wording, which impellerc
// passes through: from glslang's MachineIndependent/ParseHelper.cpp,
// linkValidate.cpp and preprocessor/Pp.cpp, Copyright (C) 2002-2005 3Dlabs
// Inc. Ltd., (C) 2012-2016 LunarG, Inc., (C) 2015-2020 Google, Inc., and
// (C) 2017, 2019 ARM Limited. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-glslang. Its "syntax error, unexpected ..." form is GNU
// Bison's parser skeleton, which Bison's exception lets any work use.

//! What fl-shader prints when it refuses a shader, in impellerc's words.
//!
//! impellerc reports a GLSL compile that fails as glslang does: a header
//! naming the target and counting the errors, then one line for each,
//! `file:line: error: '<token>' : <message>`. fl-shader's front end is
//! naga's, whose messages are its own. Each kind glslang also reports is put
//! here in glslang's words, at the line naga names; the rest keep naga's
//! message, at that line too.
//!
//! glslang qualifies each type it names (`' const float'`, `' temp highp
//! int'`); naga's module no longer says how a value was qualified, so the
//! types here are named without it.

use std::path::Path;

use naga::front::glsl::{ErrorKind, ExpectedToken, TokenValue};
use naga::valid::{ExpressionError, FunctionError, LocalVariableError, ValidationError};
use naga::{BinaryOperator, Handle, Module, ScalarKind, TypeInner, UnaryOperator, VectorSize};

/// The one target fl-shader compiles for.
const TARGET: &str = "RuntimeStageVulkan";

/// impellerc's report of a GLSL compile that failed: `errors`, each a
/// `file:line: error: ...` line, under the header, and a blank line after.
pub(crate) fn compile_failed(input: &Path, errors: &[&str]) -> String {
    format!(
        "Compilation failed for target: {TARGET}\n\"{}\": GLSL to SPIRV failed; Compilation \
         error. {} error(s) and 0 warning(s).\n{}\n",
        input.display(),
        errors.len(),
        errors.join("\n")
    )
}

/// impellerc's report of a compile refused after the GLSL compiled.
pub(crate) fn failed(input: &Path, why: &str) -> String {
    format!(
        "Compilation failed for target: {TARGET}\n\"{}\": {why}",
        input.display()
    )
}

/// impellerc's when it cannot read the input.
pub(crate) const OPEN_FAILED: &str = "Could not open input file.";

/// glslang's when an `#include` names a file it cannot find.
pub(crate) fn include_not_found(name: &str) -> String {
    format!("'#include' : Included file not found. for header name: {name}")
}

/// glslang's when the source ends inside a declaration or a function.
pub(crate) const UNEXPECTED_END: &str = "'' :  syntax error, unexpected end of file";

/// glslang's when a closing bracket has nothing open to close.
pub(crate) fn unexpected(closing: &str) -> String {
    let name = match closing {
        ")" => "RIGHT_PAREN",
        "]" => "RIGHT_BRACKET",
        _ => "RIGHT_BRACE",
    };
    format!("'' :  syntax error, unexpected {name}")
}

/// glslang's link error for a shader without a `main()`, which names no line.
pub(crate) const MISSING_ENTRY_POINT: &str =
    "Linking fragment stage: Missing entry point: Each stage requires one entry point";

/// A front-end error, in glslang's words where glslang reports the same
/// mistake.
pub(crate) fn front(kind: &ErrorKind) -> String {
    match kind {
        ErrorKind::EndOfFile => UNEXPECTED_END.to_owned(),
        ErrorKind::InvalidToken(found, expected) => {
            let mut s = format!("'' :  syntax error, unexpected {}", token(found));
            let names: Vec<String> = expected.iter().map(expected_token).collect();
            if !names.is_empty() {
                s.push_str(", expecting ");
                s.push_str(&names.join(" or "));
            }
            s
        }
        ErrorKind::UnknownVariable(name) | ErrorKind::UnknownType(name) => {
            format!("'{name}' : undeclared identifier")
        }
        ErrorKind::UnknownField(name) => format!("'{name}' : no such field in structure"),
        ErrorKind::VariableAlreadyDeclared(name) => format!("'{name}' : redefinition"),
        ErrorKind::SemanticError(message) => semantic(message),
        other => other.to_string(),
    }
}

/// naga's semantic errors glslang words differently.
fn semantic(message: &str) -> String {
    if let Some(name) = message
        .strip_prefix("Unknown function '")
        .and_then(|s| s.strip_suffix('\''))
    {
        return format!("'{name}' : no matching overloaded function found");
    }
    if let Some(field) = message
        .strip_prefix("Invalid swizzle for vector \"")
        .and_then(|s| s.strip_suffix('"'))
    {
        return format!("'{field}' : vector swizzle selection out of range");
    }
    match message {
        "Function already defined" => "'' : function already has a body".to_owned(),
        "Variable cannot be used in LHS position" => {
            "'assign' :  l-value required (can't modify a const)".to_owned()
        }
        "Missing entry point" => MISSING_ENTRY_POINT.to_owned(),
        other => other.to_owned(),
    }
}

/// A token as glslang's grammar names it.
fn token(t: &TokenValue) -> String {
    use TokenValue as T;
    let s = match t {
        T::Identifier(_) => "IDENTIFIER",
        T::FloatConstant(_) => "FLOATCONSTANT",
        T::IntConstant(i) if !i.signed => "UINTCONSTANT",
        T::IntConstant(_) => "INTCONSTANT",
        T::BoolConstant(_) => "BOOLCONSTANT",
        T::Layout => "LAYOUT",
        T::In => "IN",
        T::Out => "OUT",
        T::InOut => "INOUT",
        T::Uniform => "UNIFORM",
        T::Buffer => "BUFFER",
        T::Const => "CONST",
        T::Shared => "SHARED",
        T::Restrict => "RESTRICT",
        T::MemoryQualifier(access) if access.contains(naga::StorageAccess::STORE) => "WRITEONLY",
        T::MemoryQualifier(_) => "READONLY",
        T::Invariant => "INVARIANT",
        T::Interpolation(naga::Interpolation::Flat) => "FLAT",
        T::Interpolation(naga::Interpolation::Linear) => "NOPERSPECTIVE",
        T::Interpolation(_) => "SMOOTH",
        T::Sampling(naga::Sampling::Sample) => "SAMPLE",
        T::Sampling(_) => "CENTROID",
        T::Precision => "PRECISION",
        T::PrecisionQualifier(naga::front::glsl::Precision::High) => "HIGH_PRECISION",
        T::PrecisionQualifier(naga::front::glsl::Precision::Medium) => "MEDIUM_PRECISION",
        T::PrecisionQualifier(_) => "LOW_PRECISION",
        T::Continue => "CONTINUE",
        T::Break => "BREAK",
        T::Return => "RETURN",
        T::Discard => "DISCARD",
        T::If => "IF",
        T::Else => "ELSE",
        T::Switch => "SWITCH",
        T::Case => "CASE",
        T::Default => "DEFAULT",
        T::While => "WHILE",
        T::Do => "DO",
        T::For => "FOR",
        T::Void => "VOID",
        T::Struct => "STRUCT",
        T::TypeName(ty) => return type_keyword(&ty.inner),
        T::Assign => "EQUAL",
        T::AddAssign => "ADD_ASSIGN",
        T::SubAssign => "SUB_ASSIGN",
        T::MulAssign => "MUL_ASSIGN",
        T::DivAssign => "DIV_ASSIGN",
        T::ModAssign => "MOD_ASSIGN",
        T::LeftShiftAssign => "LEFT_ASSIGN",
        T::RightShiftAssign => "RIGHT_ASSIGN",
        T::AndAssign => "AND_ASSIGN",
        T::XorAssign => "XOR_ASSIGN",
        T::OrAssign => "OR_ASSIGN",
        T::Increment => "INC_OP",
        T::Decrement => "DEC_OP",
        T::LogicalOr => "OR_OP",
        T::LogicalAnd => "AND_OP",
        T::LogicalXor => "XOR_OP",
        T::LessEqual => "LE_OP",
        T::GreaterEqual => "GE_OP",
        T::Equal => "EQ_OP",
        T::NotEqual => "NE_OP",
        T::LeftShift => "LEFT_OP",
        T::RightShift => "RIGHT_OP",
        T::LeftBrace => "LEFT_BRACE",
        T::RightBrace => "RIGHT_BRACE",
        T::LeftParen => "LEFT_PAREN",
        T::RightParen => "RIGHT_PAREN",
        T::LeftBracket => "LEFT_BRACKET",
        T::RightBracket => "RIGHT_BRACKET",
        T::LeftAngle => "LEFT_ANGLE",
        T::RightAngle => "RIGHT_ANGLE",
        T::Comma => "COMMA",
        T::Semicolon => "SEMICOLON",
        T::Colon => "COLON",
        T::Dot => "DOT",
        T::Bang => "BANG",
        T::Dash => "DASH",
        T::Tilde => "TILDE",
        T::Plus => "PLUS",
        T::Star => "STAR",
        T::Slash => "SLASH",
        T::Percent => "PERCENT",
        T::VerticalBar => "VERTICAL_BAR",
        T::Caret => "CARET",
        T::Ampersand => "AMPERSAND",
        T::Question => "QUESTION",
    };
    s.to_owned()
}

fn expected_token(e: &ExpectedToken) -> String {
    match e {
        ExpectedToken::Token(t) => token(t),
        ExpectedToken::TypeName => "TYPE_NAME".to_owned(),
        ExpectedToken::Identifier => "IDENTIFIER".to_owned(),
        ExpectedToken::IntLiteral => "INTCONSTANT".to_owned(),
        ExpectedToken::FloatLiteral => "FLOATCONSTANT".to_owned(),
        ExpectedToken::BoolLiteral => "BOOLCONSTANT".to_owned(),
        ExpectedToken::Eof => "end of file".to_owned(),
    }
}

/// A type keyword's token, as glslang's grammar names it: `VEC4`, `MAT3X2`.
fn type_keyword(ty: &TypeInner) -> String {
    let prefix = |kind: ScalarKind| match kind {
        ScalarKind::Sint => "I",
        ScalarKind::Uint => "U",
        ScalarKind::Bool => "B",
        _ => "",
    };
    match ty {
        TypeInner::Scalar(s) => match s.kind {
            ScalarKind::Sint => "INT",
            ScalarKind::Uint => "UINT",
            ScalarKind::Bool => "BOOL",
            _ => "FLOAT",
        }
        .to_owned(),
        TypeInner::Vector { size, scalar } => {
            format!("{}VEC{}", prefix(scalar.kind), *size as u8)
        }
        TypeInner::Matrix { columns, rows, .. } if *columns as u8 == *rows as u8 => {
            format!("MAT{}", *columns as u8)
        }
        TypeInner::Matrix { columns, rows, .. } => {
            format!("MAT{}X{}", *columns as u8, *rows as u8)
        }
        _ => "TYPE_NAME".to_owned(),
    }
}

/// A type as glslang names it in a message: `float`, `3-component vector
/// of float`, `3X2 matrix of float`, `3-element array of float`.
fn type_name(module: &Module, ty: &TypeInner) -> String {
    let scalar = |kind: ScalarKind| match kind {
        ScalarKind::Sint => "int",
        ScalarKind::Uint => "uint",
        ScalarKind::Bool => "bool",
        _ => "float",
    };
    let n = |s: VectorSize| s as u8;
    match ty {
        TypeInner::Scalar(s) => scalar(s.kind).to_owned(),
        TypeInner::Vector { size, scalar: s } => {
            format!("{}-component vector of {}", n(*size), scalar(s.kind))
        }
        TypeInner::Matrix {
            columns,
            rows,
            scalar: s,
        } => format!("{}X{} matrix of {}", n(*columns), n(*rows), scalar(s.kind)),
        TypeInner::Array { base, size, .. } => {
            let base = type_name(module, &module.types[*base].inner);
            match size {
                naga::ArraySize::Constant(len) => format!("{len}-element array of {base}"),
                _ => format!("unsized array of {base}"),
            }
        }
        TypeInner::Pointer { base, .. } => type_name(module, &module.types[*base].inner),
        TypeInner::ValuePointer {
            size, scalar: s, ..
        } => match size {
            Some(size) => format!("{}-component vector of {}", n(*size), scalar(s.kind)),
            None => scalar(s.kind).to_owned(),
        },
        TypeInner::Struct { .. } => "structure".to_owned(),
        _ => "type".to_owned(),
    }
}

fn binary(op: BinaryOperator) -> &'static str {
    use BinaryOperator as B;
    match op {
        B::Add => "+",
        B::Subtract => "-",
        B::Multiply => "*",
        B::Divide => "/",
        B::Modulo => "%",
        B::Equal => "==",
        B::NotEqual => "!=",
        B::Less => "<",
        B::LessEqual => "<=",
        B::Greater => ">",
        B::GreaterEqual => ">=",
        B::And => "&",
        B::ExclusiveOr => "^",
        B::InclusiveOr => "|",
        B::LogicalAnd => "&&",
        B::LogicalOr => "||",
        B::ShiftLeft => "<<",
        B::ShiftRight => ">>",
    }
}

fn unary(op: UnaryOperator) -> &'static str {
    match op {
        UnaryOperator::Negate => "-",
        UnaryOperator::LogicalNot => "!",
        UnaryOperator::BitwiseNot => "~",
    }
}

/// The types of a function's expressions, as far as naga can say them.
struct Types<'m> {
    module: &'m Module,
    /// `None` where naga could not resolve them all.
    typifier: Option<naga::front::Typifier>,
}

impl<'m> Types<'m> {
    fn new(module: &'m Module, function: &'m naga::Function) -> Self {
        let mut typifier = naga::front::Typifier::new();
        let ctx = naga::proc::ResolveContext::with_locals(
            module,
            &function.local_variables,
            &function.arguments,
        );
        // `grow` resolves every expression in the arena, or fails at one;
        // then none is named, and the message says less, not something wrong.
        let resolved = match function.expressions.iter().last() {
            Some((last, _)) => typifier.grow(last, &function.expressions, &ctx).is_ok(),
            None => true,
        };
        Types {
            module,
            typifier: resolved.then_some(typifier),
        }
    }

    /// `expr`'s type, glslang's way; `None` where naga could not say it.
    fn of(&self, expr: Handle<naga::Expression>) -> Option<String> {
        let typifier = self.typifier.as_ref()?;
        Some(type_name(
            self.module,
            typifier.get(expr, &self.module.types),
        ))
    }
}

/// A validation error, as `(line in the validated source, message)`: the
/// line of the last-starting span naga gives, which is the statement or
/// expression at fault rather than the function around it or a global it
/// names; the message in glslang's words where glslang reports the same
/// mistake, and naga's innermost otherwise.
pub(crate) fn validation(
    module: &Module,
    error: &naga::WithSpan<ValidationError>,
    source: &str,
) -> (Option<usize>, String) {
    let line = error
        .spans()
        .filter(|(span, _)| span.is_defined())
        .max_by_key(|(span, _)| span.to_range().map_or(0, |r| r.start))
        .map(|(span, _)| span.location(source).line_number as usize);
    let message = match error.as_inner() {
        ValidationError::Function { handle, source, .. } => {
            function(module, &module.functions[*handle], source)
        }
        ValidationError::EntryPoint { name, source, .. } => {
            let entry = module.entry_points.iter().find(|e| e.name == *name);
            match (entry, source) {
                (Some(entry), naga::valid::EntryPointError::Function(err)) => {
                    function(module, &entry.function, err)
                }
                _ => innermost(source),
            }
        }
        other => innermost(other),
    };
    (line, message)
}

fn function(module: &Module, f: &naga::Function, e: &FunctionError) -> String {
    let types = || Types::new(module, f);
    let convert = |op: &str, from: Option<String>, to: Option<String>| match (from, to) {
        (Some(from), Some(to)) => format!("'{op}' :  cannot convert from '{from}' to '{to}'"),
        _ => format!("'{op}' :  cannot convert"),
    };
    match e {
        FunctionError::InvalidStoreTypes { pointer, value } => {
            let t = types();
            convert("assign", t.of(*value), t.of(*pointer))
        }
        FunctionError::LocalVariable {
            handle,
            source: LocalVariableError::InitializerType,
            ..
        } => {
            let local = &f.local_variables[*handle];
            let t = types();
            let from = local.init.and_then(|init| t.of(init));
            let to = Some(type_name(module, &module.types[local.ty].inner));
            convert("=", from, to)
        }
        FunctionError::InvalidReturnType(_) => {
            "'return' : cannot convert return value to function return type".to_owned()
        }
        FunctionError::InvalidIfType(_) => "'' : boolean expression expected".to_owned(),
        FunctionError::Expression { source, .. } => match source {
            ExpressionError::InvalidBinaryOperandTypes {
                op,
                lhs_expr: left,
                rhs_expr: right,
                ..
            } => {
                let t = types();
                let op = binary(*op);
                match (t.of(*left), t.of(*right)) {
                    (Some(l), Some(r)) => format!(
                        "'{op}' :  wrong operand types: no operation '{op}' exists that takes a \
                         left-hand operand of type '{l}' and a right operand of type '{r}' (or \
                         there is no acceptable conversion)"
                    ),
                    _ => format!("'{op}' :  wrong operand types"),
                }
            }
            ExpressionError::InvalidUnaryOperandType(op, operand) => {
                let t = types();
                let op = unary(*op);
                match t.of(*operand) {
                    Some(ty) => format!(
                        "'{op}' :  wrong operand type no operation '{op}' exists that takes an \
                         operand of type {ty} (or there is no acceptable conversion)"
                    ),
                    None => format!("'{op}' :  wrong operand type"),
                }
            }
            other => format!("'' : {}", innermost(other)),
        },
        other => format!("'' : {}", innermost(other)),
    }
}

/// The innermost of an error's sources: naga's outer ones name its own
/// arenas, which a shader's author never sees.
fn innermost(e: &dyn std::error::Error) -> String {
    let mut e = e;
    while let Some(next) = e.source() {
        e = next;
    }
    e.to_string()
}
