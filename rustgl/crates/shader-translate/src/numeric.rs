//! Widening of integer literals for the desktop -> GLSL ES retarget.
//!
//! Desktop GLSL converts an `int` to `float` wherever a float is what the expression needs:
//! on the far side of an arithmetic operator, as a function argument, or on the right of an
//! assignment. GLSL ES has no such conversion at all -- glslang rejects `2 * pi`, `max(v, 0)`
//! and `f = 0` at every ES version, while its own desktop frontend accepts all three -- so a
//! desktop shader that leans on the conversion compiles on the desktop driver and fails the
//! moment it is retargeted at ES. Shader packs lean on it constantly: before this pass, 33 of
//! the 187 real Iris shaders in the 1.21.4 capture failed to compile for exactly this reason.
//!
//! Widening the literal to a float literal restores the conversion without needing a full type
//! checker. The conversion is value-preserving, so `2 * pi` and `2.0 * pi` are the same
//! expression, and the rewrite only fires where the surrounding expression is known to be
//! floating point. Integer contexts -- shifts, bitwise operators, subscripts, `u`-suffixed and
//! hexadecimal literals, arguments of a call that may take integer parameters, and operands
//! whose sibling is an integer variable -- are left alone.

use std::collections::{HashMap, HashSet};

/// Declared types that hold floating-point values, including the float vectors and matrices.
const FLOAT_TYPES: &[&str] = &[
    "float", "vec2", "vec3", "vec4", "mat2", "mat3", "mat4", "mat2x2", "mat2x3", "mat2x4",
    "mat3x2", "mat3x3", "mat3x4", "mat4x2", "mat4x3", "mat4x4",
];

/// Scalar integer types. `bool` is deliberately absent: a `bool` operand is not an integer
/// operand, and treating it as one would suppress rewrites inside ternaries like
/// `(isRightHanded ? 1 : -1)`, which is exactly the case this pass exists to fix.
const INT_SCALAR_TYPES: &[&str] = &["int", "uint"];

/// Integer vector types and their component counts.
const INT_VECTOR_TYPES: &[(&str, usize)] = &[
    ("ivec2", 2),
    ("ivec3", 3),
    ("ivec4", 4),
    ("uvec2", 2),
    ("uvec3", 3),
    ("uvec4", 4),
];

/// Built-in variables whose value is floating point, so `gl_Position.x * 2` widens the `2`.
const FLOAT_BUILTINS: &[&str] = &[
    "gl_Position",
    "gl_PointSize",
    "gl_FragCoord",
    "gl_FragDepth",
    "gl_Color",
    "gl_FragColor",
];

const INT_SCALAR_BUILTINS: &[&str] = &[
    "gl_VertexID",
    "gl_InstanceID",
    "gl_PrimitiveID",
    "gl_InvocationID",
    "gl_Layer",
    "gl_ViewportIndex",
    "gl_SampleID",
    "gl_PatchVerticesIn",
];

/// Multi-character operators. Longest first, because the scanner takes the longest match;
/// `<<` and `>>` matter because they are shifts rather than arithmetic and must not trigger a
/// rewrite of their operands.
const OPERATORS: &[&str] = &[
    "<<=", ">>=", "...", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "+=", "-=",
    "*=", "/=", "%=", "&=", "|=", "^=",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// An identifier or keyword.
    Ident,
    /// An integer literal that is safe to widen: no `u` suffix, not hexadecimal.
    IntLit,
    /// Any other literal: floats, `u`-suffixed and hexadecimal integers.
    OpaqueLit,
    Punct,
}

#[derive(Clone, Copy)]
struct Tok<'a> {
    kind: Kind,
    start: usize,
    end: usize,
    text: &'a str,
}

impl<'a> Tok<'a> {
    fn is_punct(&self, c: char) -> bool {
        self.kind == Kind::Punct && self.text.len() == c.len_utf8() && self.text.starts_with(c)
    }
}

/// The numeric type of a value, reduced to the distinctions this pass needs. Float vectors
/// and matrices share one category; integer vectors retain their width for component-wise casts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ty {
    Float,
    IntScalar,
    UIntScalar,
    IntVector(usize),
    UIntVector(usize),
    Bool,
}

/// A declared variable or expression type, including any remaining array dimensions.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ExprType {
    ty: Ty,
    array_depth: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SamplerInfo {
    texel_type: Ty,
    size_components: usize,
}

impl ExprType {
    fn scalar(ty: Ty) -> Self {
        Self { ty, array_depth: 0 }
    }

    fn is_float(self) -> bool {
        self.array_depth == 0 && self.ty == Ty::Float
    }

    fn integer_cast(self) -> Option<Edit> {
        if self.array_depth != 0 {
            return None;
        }
        match self.ty {
            Ty::IntScalar | Ty::UIntScalar => Some(Edit::FloatCast),
            Ty::IntVector(n) | Ty::UIntVector(n) => Some(Edit::VectorCast(n)),
            Ty::Float | Ty::Bool => None,
        }
    }
}

/// What the declared types in a shader tell us about its identifiers.
#[derive(Default)]
struct Declared {
    /// Names whose declarations agree everywhere in the shader. This collection is deliberately
    /// scope-conservative: if a name is declared with conflicting types in different functions,
    /// it is omitted rather than guessed from a flat scan.
    variables: HashMap<String, ExprType>,
    /// Sampler declarations determine whether texture lookups return float, signed-int, or
    /// unsigned-int vectors, and how many components `textureSize` returns.
    samplers: HashMap<String, SamplerInfo>,
    /// A user function is usable for inference only when every declaration/overload with that
    /// name has the same numeric return type. Different overload return types are ambiguous
    /// without full overload resolution and therefore stay unknown.
    function_returns: HashMap<String, Option<Ty>>,
}

/// Numeric type constructors share their spelling with the corresponding declaration types.
fn numeric_type(name: &str) -> Option<Ty> {
    if FLOAT_TYPES.contains(&name) {
        Some(Ty::Float)
    } else if INT_SCALAR_TYPES.contains(&name) {
        Some(if name == "uint" { Ty::UIntScalar } else { Ty::IntScalar })
    } else {
        INT_VECTOR_TYPES
            .iter()
            .find(|(ty, _)| *ty == name)
            .map(|(_, components)| {
                if name.starts_with('u') {
                    Ty::UIntVector(*components)
                } else {
                    Ty::IntVector(*components)
                }
            })
    }
}

fn sampler_info(name: &str) -> Option<SamplerInfo> {
    let (suffix, texel_type) = if let Some(suffix) = name.strip_prefix("isampler") {
        (suffix, Ty::IntVector(4))
    } else if let Some(suffix) = name.strip_prefix("usampler") {
        (suffix, Ty::UIntVector(4))
    } else if let Some(suffix) = name.strip_prefix("sampler") {
        (suffix, Ty::Float)
    } else {
        return None;
    };
    let size_components = if suffix.contains("Buffer") {
        0
    } else if suffix.contains("CubeArray") || suffix.contains("2DArray") || suffix.contains("2DMSArray") {
        3
    } else if suffix.contains("1DArray") {
        2
    } else if suffix.starts_with("1D") {
        1
    } else if suffix.starts_with("3D") {
        3
    } else if suffix.starts_with("2D") || suffix.starts_with("Cube") || suffix.starts_with("Rect") {
        2
    } else {
        return None;
    };
    Some(SamplerInfo { texel_type, size_components })
}

impl Declared {
    fn infer_text(&self, text: &str) -> Option<ExprType> {
        let code = mask_source_for_analysis(text);
        infer_tokens(self, &tokenize(&code))
    }

    /// Whether the expression itself is known to have a floating-point type. This intentionally
    /// does not mean "contains a float somewhere": `quantize(alpha) + 1` is still an integer
    /// expression even though the integer-returning function takes a float argument.
    fn holds_float(&self, text: &str) -> bool {
        self.infer_text(text).is_some_and(ExprType::is_float)
    }

    /// Whether an assignment target is known to be float-typed, including vector components and
    /// array elements such as `color.r` and `weights[i]`.
    fn is_float_name(&self, text: &str) -> bool {
        self.holds_float(text)
    }

    /// Convert an integer expression to its corresponding float scalar/vector type.
    fn retype_of(&self, text: &str) -> Option<Edit> {
        self.infer_text(text)?.integer_cast()
    }
}

/// Built-in calls that return a float, so `dot(a, b) * 2` widens the `2`.
fn is_builtin_float_call(name: &str) -> bool {
    matches!(
        name,
        "length"
            | "distance"
            | "dot"
            | "determinant"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "pow"
            | "exp"
            | "log"
            | "exp2"
            | "log2"
            | "sqrt"
            | "inversesqrt"
            | "fract"
            | "abs"
            | "sign"
            | "mod"
            | "min"
            | "max"
            | "clamp"
            | "mix"
            | "step"
            | "smoothstep"
            | "floor"
            | "trunc"
            | "round"
            | "ceil"
            | "normalize"
            | "reflect"
            | "refract"
            | "faceforward"
            | "cross"
            | "matrixCompMult"
            | "transpose"
            | "inverse"
            | "outerProduct"
            | "dFdx"
            | "dFdy"
            | "fwidth"
            | "fma"
    )
}

/// Built-in calls whose every parameter must be float/vector in ES 3.00, because they have
/// no integer overloads at all. Integer arguments here always need an explicit cast.
fn is_float_only_builtin_call(name: &str) -> bool {
    matches!(
        name,
        "length"
            | "distance"
            | "dot"
            | "determinant"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "pow"
            | "exp"
            | "log"
            | "exp2"
            | "log2"
            | "sqrt"
            | "inversesqrt"
            | "fract"
            | "mix"
            | "step"
            | "smoothstep"
            | "floor"
            | "trunc"
            | "round"
            | "ceil"
            | "normalize"
            | "reflect"
            | "refract"
            | "faceforward"
            | "cross"
            | "matrixCompMult"
            | "transpose"
            | "inverse"
            | "outerProduct"
            | "dFdx"
            | "dFdy"
            | "fwidth"
            | "fma"
    )
}

/// Mask comments and preprocessor directives without changing byte offsets. The numeric pass
/// does not rewrite macro bodies, and neither punctuation nor declarations inside comments may
/// influence its type inference.
fn mask_source_for_analysis(src: &str) -> String {
    let original = src.as_bytes();
    let mut bytes = original.to_vec();
    let mut i = 0usize;
    let mut in_block_comment = false;
    while i < bytes.len() {
        if in_block_comment {
            if bytes[i..].starts_with(b"*/") {
                bytes[i] = b' ';
                bytes[i + 1] = b' ';
                i += 2;
                in_block_comment = false;
            } else if matches!(bytes[i], b'\n' | b'\r') {
                i += 1;
            } else {
                bytes[i] = b' ';
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                bytes[i] = b' ';
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            bytes[i] = b' ';
            bytes[i + 1] = b' ';
            i += 2;
            in_block_comment = true;
            continue;
        }
        i += 1;
    }

    let mut line_start = 0usize;
    let mut continued_directive = false;
    while line_start < bytes.len() {
        let mut line_end = line_start;
        while line_end < bytes.len() && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        let content_end = if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        let mut first = line_start;
        while first < content_end && matches!(bytes[first], b' ' | b'\t' | b'\r') {
            first += 1;
        }
        let is_directive = continued_directive || (first < content_end && bytes[first] == b'#');
        let mut last = content_end;
        while last > line_start && matches!(original[last - 1], b' ' | b'\t') {
            last -= 1;
        }
        let continues = is_directive && last > line_start && original[last - 1] == b'\\';
        if is_directive {
            for byte in &mut bytes[line_start..content_end] {
                *byte = b' ';
            }
        }
        continued_directive = continues;
        line_start = if line_end < bytes.len() { line_end + 1 } else { bytes.len() };
    }
    String::from_utf8(bytes).expect("masking comments preserves UTF-8")
}

fn literal_type(tok: &Tok<'_>) -> Option<Ty> {
    if tok.kind == Kind::IntLit {
        return Some(Ty::IntScalar);
    }
    if tok.kind != Kind::OpaqueLit {
        return None;
    }
    let lower = tok.text.to_ascii_lowercase();
    if lower.starts_with("0x") {
        return Some(if lower.ends_with('u') { Ty::UIntScalar } else { Ty::IntScalar });
    }
    if lower.ends_with('u') {
        return Some(Ty::UIntScalar);
    }
    if lower.ends_with('l') {
        return Some(Ty::IntScalar);
    }
    if lower.contains('.') || lower.contains('e') || lower.ends_with('f') {
        Some(Ty::Float)
    } else {
        None
    }
}

fn is_integer_type(ty: Ty) -> bool {
    matches!(ty, Ty::IntScalar | Ty::UIntScalar | Ty::IntVector(_) | Ty::UIntVector(_))
}

fn compatible_integer_types(left: Ty, right: Ty) -> Option<Ty> {
    match (left, right) {
        (Ty::IntScalar, Ty::IntScalar) => Some(Ty::IntScalar),
        (Ty::UIntScalar, Ty::UIntScalar) => Some(Ty::UIntScalar),
        (Ty::IntVector(a), Ty::IntVector(b)) if a == b => Some(Ty::IntVector(a)),
        (Ty::UIntVector(a), Ty::UIntVector(b)) if a == b => Some(Ty::UIntVector(a)),
        (Ty::IntVector(n), Ty::IntScalar) | (Ty::IntScalar, Ty::IntVector(n)) => {
            Some(Ty::IntVector(n))
        }
        (Ty::UIntVector(n), Ty::UIntScalar) | (Ty::UIntScalar, Ty::UIntVector(n)) => {
            Some(Ty::UIntVector(n))
        }
        _ => None,
    }
}

fn common_numeric_type(left: ExprType, right: ExprType) -> Option<ExprType> {
    if left.array_depth != 0 || right.array_depth != 0 {
        return None;
    }
    let ty = match (left.ty, right.ty) {
        (Ty::Float, other) if is_integer_type(other) || other == Ty::Float => Ty::Float,
        (other, Ty::Float) if is_integer_type(other) => Ty::Float,
        (a, b) => compatible_integer_types(a, b)?,
    };
    Some(ExprType::scalar(ty))
}

fn is_unary_operator_at(toks: &[Tok<'_>], index: usize) -> bool {
    let Some(tok) = toks.get(index) else { return false };
    if !matches!(tok.text, "+" | "-" | "!" | "~" | "++" | "--") {
        return false;
    }
    if index == 0 {
        return true;
    }
    let previous = toks[index - 1];
    previous.kind == Kind::Punct
        && matches!(
            previous.text,
            "(" | "[" | "{" | "," | "?" | ":" | "=" | "+=" | "-=" | "*=" | "/="
                | "%=" | "&=" | "|=" | "^=" | "<<=" | ">>=" | "+" | "-" | "*" | "/"
                | "%" | "&" | "|" | "^" | "~" | "!" | "&&" | "||" | "==" | "!="
                | "<" | ">" | "<=" | ">=" | "<<" | ">>"
        )
}

fn top_level_operator(toks: &[Tok<'_>], operators: &[&str]) -> Option<usize> {
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut found = None;
    for (index, tok) in toks.iter().enumerate() {
        if parens == 0 && brackets == 0 && braces == 0
            && operators.contains(&tok.text)
            && !is_unary_operator_at(toks, index)
        {
            found = Some(index);
        }
        if tok.is_punct('(') { parens += 1; }
        if tok.is_punct(')') { parens = parens.saturating_sub(1); }
        if tok.is_punct('[') { brackets += 1; }
        if tok.is_punct(']') { brackets = brackets.saturating_sub(1); }
        if tok.is_punct('{') { braces += 1; }
        if tok.is_punct('}') { braces = braces.saturating_sub(1); }
    }
    found
}

fn top_level_question(toks: &[Tok<'_>]) -> Option<usize> {
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    for (index, tok) in toks.iter().enumerate() {
        if parens == 0 && brackets == 0 && braces == 0 && tok.is_punct('?') {
            return Some(index);
        }
        if tok.is_punct('(') { parens += 1; }
        if tok.is_punct(')') { parens = parens.saturating_sub(1); }
        if tok.is_punct('[') { brackets += 1; }
        if tok.is_punct(']') { brackets = brackets.saturating_sub(1); }
        if tok.is_punct('{') { braces += 1; }
        if tok.is_punct('}') { braces = braces.saturating_sub(1); }
    }
    None
}

fn matching_ternary_colon(toks: &[Tok<'_>], question: usize) -> Option<usize> {
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut nested = 0usize;
    for index in question + 1..toks.len() {
        let tok = toks[index];
        if (tok.is_punct(')') && parens == 0)
            || (tok.is_punct(']') && brackets == 0)
            || (tok.is_punct('}') && braces == 0)
        {
            return None;
        }
        if parens == 0 && brackets == 0 && braces == 0 {
            if tok.is_punct('?') {
                nested += 1;
            } else if tok.is_punct(':') {
                if nested == 0 {
                    return Some(index);
                }
                nested -= 1;
            }
        }
        if tok.is_punct('(') { parens += 1; }
        if tok.is_punct(')') { parens = parens.saturating_sub(1); }
        if tok.is_punct('[') { brackets += 1; }
        if tok.is_punct(']') { brackets = brackets.saturating_sub(1); }
        if tok.is_punct('{') { braces += 1; }
        if tok.is_punct('}') { braces = braces.saturating_sub(1); }
    }
    None
}

/// End of a ternary's false branch, stopping at a containing argument/statement delimiter but
/// respecting nested parentheses, brackets and conditional operators.
fn ternary_false_branch_end(toks: &[Tok<'_>], colon: usize) -> usize {
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut nested = 0usize;
    for index in colon + 1..toks.len() {
        let tok = toks[index];
        if parens == 0 && brackets == 0 && braces == 0 {
            if tok.is_punct('?') {
                nested += 1;
            } else if tok.is_punct(':') && nested > 0 {
                nested -= 1;
            } else if nested == 0 && (tok.is_punct(',') || tok.is_punct(';') || tok.is_punct(')') || tok.is_punct(']') || tok.is_punct('}')) {
                return index;
            }
        }
        if tok.is_punct('(') { parens += 1; }
        if tok.is_punct(')') {
            if parens == 0 { return index; }
            parens -= 1;
        }
        if tok.is_punct('[') { brackets += 1; }
        if tok.is_punct(']') {
            if brackets == 0 { return index; }
            brackets -= 1;
        }
        if tok.is_punct('{') { braces += 1; }
        if tok.is_punct('}') {
            if braces == 0 { return index; }
            braces -= 1;
        }
    }
    toks.len()
}

fn valid_swizzle(name: &str) -> bool {
    if name.is_empty() || name.len() > 4 {
        return false;
    }
    let bytes = name.as_bytes();
    let set = |b| matches!(b, b'x' | b'y' | b'z' | b'w');
    let color = |b| matches!(b, b'r' | b'g' | b'b' | b'a');
    let stpq = |b| matches!(b, b's' | b't' | b'p' | b'q');
    (bytes.iter().all(|b| set(*b)) || bytes.iter().all(|b| color(*b)) || bytes.iter().all(|b| stpq(*b)))
}

fn apply_access(mut info: ExprType, rest: &[Tok<'_>]) -> Option<ExprType> {
    let mut index = 0usize;
    while index < rest.len() {
        if rest[index].is_punct('.') {
            let field = *rest.get(index + 1)?;
            if field.kind != Kind::Ident || info.array_depth != 0 {
                return None;
            }
            info.ty = match info.ty {
                Ty::IntVector(_) if valid_swizzle(field.text) => {
                    if field.text.len() == 1 { Ty::IntScalar } else { Ty::IntVector(field.text.len()) }
                }
                Ty::UIntVector(_) if valid_swizzle(field.text) => {
                    if field.text.len() == 1 { Ty::UIntScalar } else { Ty::UIntVector(field.text.len()) }
                }
                Ty::Float if valid_swizzle(field.text) => Ty::Float,
                _ => return None,
            };
            index += 2;
        } else if rest[index].is_punct('[') {
            let close = matching_forward(rest, index, '[', ']')?;
            if info.array_depth > 0 {
                info.array_depth -= 1;
            } else {
                info.ty = match info.ty {
                    Ty::IntVector(_) => Ty::IntScalar,
                    Ty::UIntVector(_) => Ty::UIntScalar,
                    Ty::Float => Ty::Float,
                    _ => return None,
                };
            }
            index = close + 1;
        } else {
            return None;
        }
    }
    Some(info)
}

fn infer_builtin_call(
    declared: &Declared,
    name: &str,
    args: &[(usize, usize)],
    toks: &[Tok<'_>],
) -> Option<ExprType> {
    let types: Vec<_> = args
        .iter()
        .map(|&(start, end)| infer_tokens(declared, &toks[start..end]))
        .collect();
    let first = types.first().copied().flatten();
    let any_float = types.iter().flatten().any(|ty| ty.is_float());
    let sampler = args.first().and_then(|&(start, _)| {
        let tok = toks.get(start)?;
        (tok.kind == Kind::Ident)
            .then(|| declared.samplers.get(tok.text).copied())
            .flatten()
    });
    let scalar_float = || Some(ExprType::scalar(Ty::Float));
    match name {
        "min" | "max" | "clamp" | "abs" | "sign" | "mod" => {
            if any_float { scalar_float() } else { first }
        }
        "mix" | "step" | "smoothstep" | "fract" | "floor" | "trunc" | "round"
        | "ceil" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "sinh"
        | "cosh" | "tanh" | "pow" | "exp" | "log" | "exp2" | "log2" | "sqrt"
        | "inversesqrt" | "normalize" | "reflect" | "refract" | "faceforward" | "cross"
        | "matrixCompMult" | "transpose" | "inverse" | "outerProduct" | "dFdx" | "dFdy"
        | "fwidth" | "fma" => scalar_float(),
        "length" | "distance" | "dot" | "determinant" => scalar_float(),
        "textureQueryLevels" | "textureQuerySamples" => Some(ExprType::scalar(Ty::IntScalar)),
        "textureSize" => sampler.map(|info| {
            ExprType::scalar(if info.size_components == 0 {
                Ty::IntScalar
            } else {
                Ty::IntVector(info.size_components)
            })
        }),
        "texture" | "texture1D" | "texture2D" | "texture3D" | "textureCube"
        | "texture1DProj" | "texture2DProj" | "texture3DProj" | "texture1DLod"
        | "texture2DLod" | "texture3DLod" | "textureCubeLod" | "texture1DProjLod"
        | "texture2DProjLod" | "texture3DProjLod" | "textureGrad" | "textureProj"
        | "textureProjLod" | "textureGradOffset" | "textureOffset" | "textureLod"
        | "textureLodOffset" | "textureProjGrad" | "textureProjOffset"
        | "textureProjLodOffset" | "textureProjGradOffset" | "shadow1D" | "shadow2D"
        | "shadow1DProj" | "shadow2DProj" => sampler.map(|info| ExprType::scalar(info.texel_type)),
        "any" | "all" => Some(ExprType::scalar(Ty::Bool)),
        _ => None,
    }
}

fn infer_tokens(declared: &Declared, toks: &[Tok<'_>]) -> Option<ExprType> {
    if toks.is_empty() {
        return None;
    }
    let mut slice = toks;
    loop {
        if slice.len() < 2 || !slice[0].is_punct('(') {
            break;
        }
        if matching_forward(slice, 0, '(', ')') != Some(slice.len() - 1) {
            break;
        }
        slice = &slice[1..slice.len() - 1];
        if slice.is_empty() {
            return None;
        }
    }

    // Ternary branches determine the result type; the condition is bool and must not make an
    // integer result appear to be floating point.
    if let Some(question) = top_level_question(slice) {
        if let Some(colon) = matching_ternary_colon(slice, question) {
            let yes = infer_tokens(declared, &slice[question + 1..colon])?;
            let no = infer_tokens(declared, &slice[colon + 1..])?;
            return common_numeric_type(yes, no);
        }
    }

    if let Some(comma) = top_level_operator(slice, &[","]) {
        return infer_tokens(declared, &slice[comma + 1..]);
    }
    if let Some(assign) = top_level_operator(slice, &["=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>="]) {
        return infer_tokens(declared, &slice[..assign]);
    }
    if top_level_operator(slice, &["||", "&&"]).is_some()
        || top_level_operator(slice, &["==", "!=", "<", ">", "<=", ">="]).is_some()
    {
        return Some(ExprType::scalar(Ty::Bool));
    }
    if let Some(index) = top_level_operator(slice, &["|", "^", "&", "<<", ">>"]) {
        let left = infer_tokens(declared, &slice[..index])?;
        let right = infer_tokens(declared, &slice[index + 1..])?;
        if left.array_depth != 0 || right.array_depth != 0 || !is_integer_type(left.ty) || !is_integer_type(right.ty) {
            return None;
        }
        return compatible_integer_types(left.ty, right.ty).map(ExprType::scalar);
    }
    if let Some(index) = top_level_operator(slice, &["+", "-"]) {
        let left = infer_tokens(declared, &slice[..index])?;
        let right = infer_tokens(declared, &slice[index + 1..])?;
        return common_numeric_type(left, right);
    }
    if let Some(index) = top_level_operator(slice, &["*", "/", "%"]) {
        let left = infer_tokens(declared, &slice[..index])?;
        let right = infer_tokens(declared, &slice[index + 1..])?;
        if slice[index].text == "%" {
            if left.array_depth != 0 || right.array_depth != 0 || !is_integer_type(left.ty) || !is_integer_type(right.ty) {
                return None;
            }
            return compatible_integer_types(left.ty, right.ty).map(ExprType::scalar);
        }
        return common_numeric_type(left, right);
    }

    if slice.len() == 1 {
        let tok = slice[0];
        if let Some(ty) = literal_type(&tok) {
            return Some(ExprType::scalar(ty));
        }
        if tok.kind == Kind::Ident {
            if matches!(tok.text, "true" | "false") {
                return Some(ExprType::scalar(Ty::Bool));
            }
            if let Some(info) = declared.variables.get(tok.text) {
                return Some(*info);
            }
            if FLOAT_BUILTINS.contains(&tok.text) {
                return Some(ExprType::scalar(Ty::Float));
            }
            if INT_SCALAR_BUILTINS.contains(&tok.text) {
                return Some(ExprType::scalar(Ty::IntScalar));
            }
            if matches!(tok.text, "gl_GlobalInvocationID" | "gl_LocalInvocationID" | "gl_WorkGroupID" | "gl_NumWorkGroups") {
                return Some(ExprType::scalar(Ty::UIntVector(3)));
            }
        }
        return None;
    }

    if slice[0].kind == Kind::Punct && matches!(slice[0].text, "+" | "-" | "~" | "!" | "++" | "--") {
        if slice[0].text == "!" {
            return Some(ExprType::scalar(Ty::Bool));
        }
        let inner = infer_tokens(declared, &slice[1..])?;
        if slice[0].text == "~" && !is_integer_type(inner.ty) {
            return None;
        }
        return Some(inner);
    }
    if slice.last().is_some_and(|t| t.kind == Kind::Punct && matches!(t.text, "++" | "--")) {
        return infer_tokens(declared, &slice[..slice.len() - 1]);
    }

    // Numeric constructors and user/builtin calls, optionally followed by a vector swizzle or
    // array subscript. The argument list is not inspected for a constructor's result type.
    if slice[0].kind == Kind::Ident && slice.get(1).is_some_and(|t| t.is_punct('(')) {
        let close = matching_forward(slice, 1, '(', ')')?;
        let name = slice[0].text;
        let base = if let Some(ty) = numeric_type(name) {
            Some(ExprType::scalar(ty))
        } else if let Some(return_ty) = declared.function_returns.get(name) {
            (*return_ty).map(ExprType::scalar)
        } else {
            let args = split_args(slice, 1, close);
            infer_builtin_call(declared, name, &args, slice)
        }?;
        return apply_access(base, &slice[close + 1..]);
    }

    // Parenthesized base expressions may be followed by an access chain, e.g. `(ivec2(x)).x`.
    if slice[0].is_punct('(') {
        let close = matching_forward(slice, 0, '(', ')')?;
        let base = infer_tokens(declared, &slice[1..close])?;
        return apply_access(base, &slice[close + 1..]);
    }

    if slice[0].kind == Kind::Ident {
        let base = if let Some(info) = declared.variables.get(slice[0].text) {
            *info
        } else if FLOAT_BUILTINS.contains(&slice[0].text) {
            ExprType::scalar(Ty::Float)
        } else if INT_SCALAR_BUILTINS.contains(&slice[0].text) {
            ExprType::scalar(Ty::IntScalar)
        } else if matches!(slice[0].text, "gl_GlobalInvocationID" | "gl_LocalInvocationID" | "gl_WorkGroupID" | "gl_NumWorkGroups") {
            ExprType::scalar(Ty::UIntVector(3))
        } else {
            return None;
        };
        return apply_access(base, &slice[1..]);
    }
    None
}

fn tokenize(line: &str) -> Vec<Tok<'_>> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Comments are opaque: an operator or identifier inside one must not look like code.
        if line[i..].starts_with("//") {
            let end = line[i..].find('\n').map_or(line.len(), |n| i + n);
            out.push(Tok { kind: Kind::OpaqueLit, start: i, end, text: &line[i..end] });
            i = end;
            continue;
        }
        if line[i..].starts_with("/*") {
            let end = line[i + 2..].find("*/").map_or(line.len(), |j| i + 2 + j + 2);
            out.push(Tok { kind: Kind::OpaqueLit, start: i, end, text: &line[i..end] });
            i = end;
            continue;
        }
        let start = i;
        if c.is_ascii_alphabetic() || c == '_' {
            while i < line.len() && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok { kind: Kind::Ident, start, end: i, text: &line[start..i] });
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && matches!(bytes.get(i + 1), Some(d) if d.is_ascii_digit())) {
            i = scan_literal(line, i);
            out.push(Tok { kind: literal_kind(&line[start..i]), start, end: i, text: &line[start..i] });
            continue;
        }
        let mut matched = None;
        for op in OPERATORS {
            if line[i..].starts_with(op) {
                matched = Some(op.len());
                break;
            }
        }
        let len = matched.unwrap_or(c.len_utf8());
        out.push(Tok { kind: Kind::Punct, start, end: i + len, text: &line[start..i + len] });
        i += len;
    }
    out
}

/// Scans a numeric literal, including the sign of an exponent so that `1.0E-5` is one token.
///
/// Consuming the exponent sign matters: treating it as a binary minus would make the `-5` look
/// like an integer operand, and this pass would widen it into `1.0E-5.0`.
fn scan_literal(line: &str, mut i: usize) -> usize {
    let bytes = line.as_bytes();
    // Hexadecimal: 0x1F, 0X1fu.
    if bytes[i] == b'0' && matches!(bytes.get(i + 1), Some(b'x' | b'X')) {
        i += 2;
        while i < line.len() && (bytes[i] as char).is_ascii_hexdigit() {
            i += 1;
        }
        return i + literal_suffix_len(line, i);
    }
    while i < line.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    // Exponent, with its optional sign.
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut after = i + 1;
        if matches!(bytes.get(after), Some(b'+' | b'-')) {
            after += 1;
        }
        if matches!(bytes.get(after), Some(d) if d.is_ascii_digit()) {
            while matches!(bytes.get(after), Some(d) if d.is_ascii_digit()) {
                after += 1;
            }
            i = after;
        }
    }
    i + literal_suffix_len(line, i)
}

/// Length of the `u`/`f`/`l` type suffix on a literal, if any.
fn literal_suffix_len(line: &str, i: usize) -> usize {
    match line.as_bytes().get(i) {
        Some(b'u' | b'U' | b'f' | b'F' | b'l' | b'L') => 1,
        _ => 0,
    }
}

/// Classifies a numeric literal, separating the integer literals this pass may widen from the
/// ones it must not touch: hexadecimal and `u`-suffixed literals are unambiguously unsigned
/// integers, and dotted, exponential and `f`-suffixed literals are already floats.
fn literal_kind(text: &str) -> Kind {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("0x") {
        return Kind::OpaqueLit;
    }
    let mantissa = lower.split(['e', 'f', 'u', 'l']).next().unwrap_or(&lower);
    if mantissa.contains('e') || mantissa.contains('.') {
        return Kind::OpaqueLit;
    }
    if lower.ends_with('u') || lower.ends_with('l') {
        return Kind::OpaqueLit;
    }
    if lower.contains('e') || lower.ends_with('f') {
        return Kind::OpaqueLit;
    }
    Kind::IntLit
}

/// How many components a member or subscript chain selects from a vector, or `None` when the
/// chain does not select any. `uv.y` and `uv[0]` select one, `uv.xy` two, `uv` none.
/// Counts the dimensions following a declared name, e.g. `ivec2 table[4][2]`.
fn array_depth_after(toks: &[Tok<'_>], name_index: usize) -> usize {
    let mut index = name_index + 1;
    let mut depth = 0usize;
    while toks.get(index).is_some_and(|t| t.is_punct('[')) {
        let Some(close) = matching_forward(toks, index, '[', ']') else {
            break;
        };
        depth += 1;
        index = close + 1;
    }
    depth
}

fn observe_variable<'a>(
    name: &'a str,
    info: ExprType,
    vars: &mut HashMap<&'a str, ExprType>,
    conflicted: &mut HashSet<&'a str>,
) {
    match vars.get(name) {
        Some(previous) if *previous != info => {
            conflicted.insert(name);
        }
        Some(_) => {}
        None => {
            vars.insert(name, info);
        }
    }
}

fn observe_sampler<'a>(
    name: &'a str,
    info: SamplerInfo,
    samplers: &mut HashMap<&'a str, SamplerInfo>,
    conflicted: &mut HashSet<&'a str>,
) {
    match samplers.get(name) {
        Some(previous) if *previous != info => {
            conflicted.insert(name);
        }
        Some(_) => {}
        None => {
            samplers.insert(name, info);
        }
    }
}

/// Collects numeric variables, sampler types and unambiguous numeric function returns from
/// declarations, parameters and locals. Initializers and nested call commas are skipped when
/// following comma-separated declarators.
fn collect_declared(src: &str) -> Declared {
    let code = mask_source_for_analysis(src);
    let toks = tokenize(&code);
    let mut vars: HashMap<&str, ExprType> = HashMap::new();
    let mut conflicted: HashSet<&str> = HashSet::new();
    let mut functions: HashMap<&str, Option<Ty>> = HashMap::new();

    for (index, tok) in toks.iter().enumerate() {
        if tok.kind != Kind::Ident {
            continue;
        }
        let Some(ty) = numeric_type(tok.text) else { continue };
        // A numeric constructor is not a declaration. The macro/comment masker has already
        // removed text that could otherwise look like a constructor call.
        if toks.get(index + 1).is_some_and(|t| t.is_punct('(')) {
            continue;
        }
        let mut name_index = index + 1;
        while toks.get(name_index).is_some_and(|t| t.is_punct('*')) {
            name_index += 1;
        }
        let Some(name) = toks.get(name_index).filter(|t| t.kind == Kind::Ident) else {
            continue;
        };

        if toks.get(name_index + 1).is_some_and(|t| t.is_punct('(')) {
            functions
                .entry(name.text)
                .and_modify(|previous| {
                    if *previous != Some(ty) {
                        *previous = None;
                    }
                })
                .or_insert(Some(ty));
            continue;
        }

        let info = ExprType {
            ty,
            array_depth: array_depth_after(&toks, name_index),
        };
        observe_variable(name.text, info, &mut vars, &mut conflicted);

        // Follow comma-separated declarators while skipping any initializer. A type keyword
        // after a comma starts a separately typed function parameter; otherwise the prior
        // declaration's type carries forward.
        let mut cursor = name_index + 1;
        let mut nested = 0usize;
        while cursor < toks.len() {
            let current = toks[cursor];
            if nested == 0 && (current.is_punct(';') || current.is_punct(')') || current.is_punct('{') || current.is_punct('}')) {
                break;
            }
            if nested == 0 && current.is_punct(',') {
                let mut candidate = cursor + 1;
                let mut candidate_ty = ty;
                if let Some(next_type) = toks.get(candidate).and_then(|t| numeric_type(t.text)) {
                    if toks.get(candidate + 1).is_some_and(|t| t.kind == Kind::Ident)
                        && !toks.get(candidate + 2).is_some_and(|t| t.is_punct('('))
                    {
                        candidate_ty = next_type;
                        candidate += 1;
                    }
                }
                if let Some(candidate_name) = toks.get(candidate).filter(|t| t.kind == Kind::Ident) {
                    if !toks.get(candidate + 1).is_some_and(|t| t.is_punct('(')) {
                        let candidate_info = ExprType {
                            ty: candidate_ty,
                            array_depth: array_depth_after(&toks, candidate),
                        };
                        observe_variable(candidate_name.text, candidate_info, &mut vars, &mut conflicted);
                        cursor = candidate + 1;
                        continue;
                    }
                }
            }
            if current.is_punct('(') || current.is_punct('[') || current.is_punct('{') {
                nested += 1;
            } else if current.is_punct(')') || current.is_punct(']') || current.is_punct('}') {
                nested = nested.saturating_sub(1);
            }
            cursor += 1;
        }
    }

    // Non-numeric return types still make a same-named numeric overload ambiguous. Record
    // them as unknown rather than inferring a float/int result from only part of the overload set.
    for (index, tok) in toks.iter().enumerate() {
        if tok.kind != Kind::Ident || !matches!(tok.text, "bool" | "void") {
            continue;
        }
        let Some(name) = toks.get(index + 1).filter(|t| t.kind == Kind::Ident) else {
            continue;
        };
        if !toks.get(index + 2).is_some_and(|t| t.is_punct('(')) {
            continue;
        }
        functions
            .entry(name.text)
            .and_modify(|previous| *previous = None)
            .or_insert(None);
    }

    let mut samplers: HashMap<&str, SamplerInfo> = HashMap::new();
    let mut conflicted_samplers: HashSet<&str> = HashSet::new();
    for (index, tok) in toks.iter().enumerate() {
        if tok.kind != Kind::Ident {
            continue;
        }
        let Some(info) = sampler_info(tok.text) else { continue };
        let mut name_index = index + 1;
        while toks.get(name_index).is_some_and(|t| t.is_punct('*')) {
            name_index += 1;
        }
        let Some(name) = toks.get(name_index).filter(|t| t.kind == Kind::Ident) else {
            continue;
        };
        if toks.get(name_index + 1).is_some_and(|t| t.is_punct('(')) {
            continue;
        }
        observe_sampler(name.text, info, &mut samplers, &mut conflicted_samplers);

        let mut cursor = name_index + 1;
        let mut nested = 0usize;
        while cursor < toks.len() {
            let current = toks[cursor];
            if nested == 0
                && (current.is_punct(';')
                    || current.is_punct(')')
                    || current.is_punct('{')
                    || current.is_punct('}'))
            {
                break;
            }
            if nested == 0 && current.is_punct(',') {
                let mut candidate = cursor + 1;
                let mut candidate_info = info;
                if let Some(next_info) = toks.get(candidate).and_then(|t| sampler_info(t.text)) {
                    if toks.get(candidate + 1).is_some_and(|t| t.kind == Kind::Ident)
                        && !toks.get(candidate + 2).is_some_and(|t| t.is_punct('('))
                    {
                        candidate_info = next_info;
                        candidate += 1;
                    }
                }
                if let Some(candidate_name) = toks.get(candidate).filter(|t| t.kind == Kind::Ident) {
                    if !toks.get(candidate + 1).is_some_and(|t| t.is_punct('(')) {
                        observe_sampler(
                            candidate_name.text,
                            candidate_info,
                            &mut samplers,
                            &mut conflicted_samplers,
                        );
                        cursor = candidate + 1;
                        continue;
                    }
                }
            }
            if current.is_punct('(') || current.is_punct('[') || current.is_punct('{') {
                nested += 1;
            } else if current.is_punct(')') || current.is_punct(']') || current.is_punct('}') {
                nested = nested.saturating_sub(1);
            }
            cursor += 1;
        }
    }

    let mut declared = Declared::default();
    for (name, info) in vars {
        if !conflicted.contains(name) {
            declared.variables.insert(name.to_string(), info);
        }
    }
    declared.function_returns = functions
        .into_iter()
        .map(|(name, ty)| (name.to_string(), ty))
        .collect();
    for (name, info) in samplers {
        if !conflicted_samplers.contains(name) && !declared.variables.contains_key(name) {
            declared.samplers.insert(name.to_string(), info);
        }
    }
    declared
}

/// The token range of the operand ending at `index - 1`, if there is a simple one there.
fn operand_before(toks: &[Tok<'_>], index: usize) -> Option<(usize, usize)> {
    let end = index.checked_sub(1)?;
    let tok = *toks.get(end)?;
    let start = match tok.kind {
        Kind::IntLit | Kind::OpaqueLit => end,
        Kind::Ident => back_over_operand_start(toks, end),
        Kind::Punct if tok.is_punct(')') || tok.is_punct(']') => back_over_operand_start(toks, end),
        _ => return None,
    };
    Some((include_prefix_operators(toks, start), index))
}

/// The token range of the operand starting at `index + 1`, including a unary sign or prefix
/// increment/decrement where present.
fn operand_after(toks: &[Tok<'_>], index: usize) -> Option<(usize, usize)> {
    let first = index + 1;
    let tok = *toks.get(first)?;
    if is_unary_operator_at(toks, first) {
        let (_, end) = operand_after(toks, first)?;
        return Some((first, end));
    }
    match tok.kind {
        Kind::IntLit | Kind::OpaqueLit => Some((first, first + 1)),
        Kind::Ident => Some((first, forward_over_chain(toks, first))),
        Kind::Punct if tok.is_punct('(') => {
            let close = matching_forward(toks, first, '(', ')')?;
            Some((first, forward_over_chain(toks, close)))
        }
        _ => None,
    }
}

fn include_prefix_operators(toks: &[Tok<'_>], mut start: usize) -> usize {
    while start > 0 && is_unary_operator_at(toks, start - 1) {
        start -= 1;
    }
    start
}

/// Extends an operand whose last token is at `last` over `.field` accesses and `[...]`
/// subscripts, returning the exclusive end of the operand.
fn forward_over_chain(toks: &[Tok<'_>], last: usize) -> usize {
    // `end` is the index just past the operand, so the next token to look at is `end` itself.
    let mut end = last + 1;
    loop {
        match toks.get(end) {
            Some(dot) if dot.is_punct('.') => match toks.get(end + 1) {
                Some(field) if field.kind == Kind::Ident => end += 2,
                _ => return end,
            },
            Some(open) if open.is_punct('[') => match matching_forward(toks, end, '[', ']') {
                Some(close) => end = close + 1,
                None => return end,
            },
            // `vec3(1.0)` is one operand, not the bare constructor name: without this the
            // float-ness of the expression stays invisible and nothing gets retyped.
            Some(open) if open.is_punct('(') && toks.get(end - 1).is_some_and(|t| t.kind == Kind::Ident) => {
                match matching_forward(toks, end, '(', ')') {
                    Some(close) => end = close + 1,
                    None => return end,
                }
            }
            _ => return end,
        }
    }
}

/// Finds the first token of an operand ending at `end`, backing over calls, members and
/// nested array/vector subscripts (`fetch()[i].xy`, `values[i][j]`).
fn back_over_operand_start(toks: &[Tok<'_>], end: usize) -> usize {
    let mut start = end;
    loop {
        let Some(tok) = toks.get(start) else { return start };
        if tok.is_punct(']') {
            let Some(open) = matching_back(toks, start, '[', ']') else { return start };
            if open > 0
                && (toks[open - 1].is_punct(']')
                    || toks[open - 1].is_punct(')')
                    || toks[open - 1].kind == Kind::Ident)
            {
                start = open - 1;
            } else {
                start = open;
            }
            continue;
        }
        if tok.is_punct(')') {
            let Some(open) = matching_back(toks, start, '(', ')') else { return start };
            start = if open > 0 && toks[open - 1].kind == Kind::Ident {
                open - 1
            } else {
                open
            };
            continue;
        }
        if tok.kind == Kind::Ident && start >= 1 && toks[start - 1].is_punct('.') {
            if start >= 2 {
                start -= 2;
                continue;
            }
            return start;
        }
        return start;
    }
}

fn matching_forward(toks: &[Tok<'_>], open: usize, want: char, close: char) -> Option<usize> {
    let mut depth = 0;
    for (index, tok) in toks.iter().enumerate().skip(open) {
        if tok.is_punct(want) {
            depth += 1;
        } else if tok.is_punct(close) {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn matching_back(toks: &[Tok<'_>], close: usize, want: char, close_ch: char) -> Option<usize> {
    let mut depth = 0;
    for index in (0..=close).rev() {
        if toks[index].is_punct(close_ch) {
            depth += 1;
        } else if toks[index].is_punct(want) {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq)]
enum Edit {
    /// Replace an integer literal with its floating-point equivalent.
    Widen,
    /// Wrap a scalar integer expression in `float(...)`.
    FloatCast,
    /// Wrap an integer vector in the matching `vecN(...)`, which converts componentwise.
    VectorCast(usize),
}

/// A pending rewrite, as the inclusive token range it covers plus what to do with it.
/// Ranges rather than single tokens because `FloatCast` wraps the whole operand --
/// `float(eyeBrightnessSmooth.y)`, not `float(eyeBrightnessSmooth).y`.
type EditAt = (usize, usize, Edit);

fn apply_edits(src: &str, toks: &[Tok<'_>], mut edits: Vec<EditAt>) -> String {
    if edits.is_empty() {
        return src.to_string();
    }
    // Prefer the widest edit for a shared start: a float(...) cast around an expression
    // supersedes any literal-only edit nested inside it.
    edits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = String::with_capacity(src.len() + edits.len() * 8);
    let mut cursor = 0usize;
    let mut skip_until = 0usize;
    for (first, last, edit) in edits {
        if first >= last || last > toks.len() {
            continue;
        }
        let start = toks[first].start;
        let end = toks[last - 1].end;
        if start < skip_until || end > src.len() {
            continue;
        }
        out.push_str(&src[cursor..start]);
        let operand = &src[start..end];
        match edit {
            Edit::Widen => {
                out.push_str(operand);
                out.push_str(".0");
            }
            Edit::FloatCast => {
                out.push_str("float(");
                out.push_str(operand);
                out.push(')');
            }
            Edit::VectorCast(n) => {
                out.push_str(&format!("vec{n}("));
                out.push_str(operand);
                out.push(')');
            }
        }
        cursor = end;
        skip_until = end;
    }
    out.push_str(&src[cursor..]);
    out
}

/// Keep only innermost overlapping edits for this pass. The containing expression is retried
/// after those edits have been applied and the source has been re-inferred; otherwise a broad
/// cast could swallow a required conversion inside a nested float-only builtin.
fn innermost_edits(edits: Vec<EditAt>) -> Vec<EditAt> {
    let all = edits.clone();
    edits
        .into_iter()
        .filter(|outer| {
            !all.iter().any(|inner| {
                outer != inner
                    && outer.0 <= inner.0
                    && inner.1 <= outer.1
                    && (outer.0 < inner.0 || inner.1 < outer.1)
            })
        })
        .collect()
}

/// Remove parentheses that surround the entire token range while retaining source indices.
fn strip_outer_parentheses(toks: &[Tok<'_>], mut start: usize, mut end: usize) -> (usize, usize) {
    loop {
        if end <= start + 1 || !toks[start].is_punct('(') {
            break;
        }
        if matching_forward(toks, start, '(', ')') != Some(end - 1) {
            break;
        }
        start += 1;
        end -= 1;
    }
    (start, end)
}

/// Add the smallest safe conversion for an integer expression. Conditional branches are
/// converted independently so `cond ? 1 : -1` remains a float conditional with floating-point
/// arms; function-call arguments inside those arms are left intact.
fn retarget_range(
    declared: &Declared,
    toks: &[Tok<'_>],
    range: (usize, usize),
    edits: &mut Vec<EditAt>,
) {
    let (start, end) = range;
    if start >= end || end > toks.len() {
        return;
    }
    let (start, end) = strip_outer_parentheses(toks, start, end);
    if start >= end {
        return;
    }
    let expression = &toks[start..end];
    if let Some(question) = top_level_question(expression) {
        if let Some(colon) = matching_ternary_colon(expression, question) {
            let false_end = ternary_false_branch_end(expression, colon);
            if false_end == expression.len() {
                let yes = (start + question + 1, start + colon);
                let no = (start + colon + 1, start + false_end);
                if let (Some(yes_ty), Some(no_ty)) = (
                    infer_tokens(declared, &toks[yes.0..yes.1]),
                    infer_tokens(declared, &toks[no.0..no.1]),
                ) {
                    if common_numeric_type(yes_ty, no_ty).is_some() {
                        if yes_ty.ty == Ty::Float {
                            if no_ty.integer_cast().is_some() {
                                retarget_range(declared, toks, no, edits);
                            }
                            return;
                        }
                        if no_ty.ty == Ty::Float {
                            if yes_ty.integer_cast().is_some() {
                                retarget_range(declared, toks, yes, edits);
                            }
                            return;
                        }
                        if yes_ty.integer_cast().is_some() && no_ty.integer_cast().is_some() {
                            retarget_range(declared, toks, yes, edits);
                            retarget_range(declared, toks, no, edits);
                            return;
                        }
                    }
                }
            }
        }
    }

    // A sign belongs to the integer literal semantically, but only the literal token is changed
    // so `-1` becomes `-1.0` rather than the less readable `float(-1)`.
    if end == start + 2
        && toks[start].kind == Kind::Punct
        && matches!(toks[start].text, "+" | "-")
        && is_unary_operator_at(toks, start)
        && toks[start + 1].kind == Kind::IntLit
    {
        edits.push((start + 1, end, Edit::Widen));
        return;
    }

    let Some(edit) = infer_tokens(declared, &toks[start..end]).and_then(ExprType::integer_cast)
    else {
        return;
    };
    let edit = if end == start + 1 && toks[start].kind == Kind::IntLit && edit == Edit::FloatCast {
        Edit::Widen
    } else {
        edit
    };
    edits.push((start, end, edit));
}

/// Returns a complete right-hand assignment expression, stopping before the containing
/// argument, declarator, or statement delimiter.
fn assignment_rhs_range(toks: &[Tok<'_>], operator: usize) -> Option<(usize, usize)> {
    let start = operator + 1;
    if start >= toks.len() {
        return None;
    }
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    for index in start..toks.len() {
        let tok = toks[index];
        if parens == 0 && brackets == 0 && braces == 0
            && (tok.is_punct(',') || tok.is_punct(';') || tok.is_punct(')')
                || tok.is_punct(']') || tok.is_punct('}'))
        {
            return (start < index).then_some((start, index));
        }
        if tok.is_punct('(') { parens += 1; }
        if tok.is_punct(')') {
            if parens == 0 { return (start < index).then_some((start, index)); }
            parens -= 1;
        }
        if tok.is_punct('[') { brackets += 1; }
        if tok.is_punct(']') {
            if brackets == 0 { return (start < index).then_some((start, index)); }
            brackets -= 1;
        }
        if tok.is_punct('{') { braces += 1; }
        if tok.is_punct('}') {
            if braces == 0 { return (start < index).then_some((start, index)); }
            braces -= 1;
        }
    }
    (start < toks.len()).then_some((start, toks.len()))
}

/// Makes any integer expression required to match a floating-point context explicit for ESSL.
/// The whole shader is tokenized at once so multiline calls/expressions work and comments stay
/// byte-for-byte unchanged. All edits are applied to the original source offsets.
fn widen_source_once(src: &str, declared: &Declared) -> String {
    let code = mask_source_for_analysis(src);
    let toks = tokenize(&code);
    if toks.is_empty() {
        return src.to_string();
    }
    let mut edits: Vec<EditAt> = Vec::new();
    let mut assignment_edits: Vec<EditAt> = Vec::new();
    let text_of = |range: (usize, usize)| &code[toks[range.0].start..toks[range.1 - 1].end];
    let retarget = |range: (usize, usize), edits: &mut Vec<EditAt>| {
        retarget_range(declared, &toks, range, edits);
    };

    for index in 0..toks.len() {
        let tok = toks[index];

        // Float-only builtins take float arguments; min/max/clamp/mod are overloaded and are
        // widened only when a sibling argument is already known to be float.
        if tok.kind == Kind::Ident
            && is_builtin_float_call(tok.text)
            && toks.get(index + 1).is_some_and(|t| t.is_punct('('))
        {
            if let Some(close) = matching_forward(&toks, index + 1, '(', ')') {
                let args = split_args(&toks, index + 1, close);
                let unconditional = is_float_only_builtin_call(tok.text);
                if unconditional || args.iter().any(|arg| declared.holds_float(text_of(*arg))) {
                    for arg in args {
                        retarget(arg, &mut edits);
                    }
                }
            }
        }

        if tok.kind != Kind::Punct {
            continue;
        }
        match tok.text {
            // A mixed arithmetic/comparison operator converts its integer operand on desktop.
            "*" | "/" | "+" | "-" | "==" | "!=" | "<" | ">" | "<=" | ">=" => {
                let (Some(left), Some(right)) =
                    (operand_before(&toks, index), operand_after(&toks, index))
                else {
                    continue;
                };
                match (
                    declared.holds_float(text_of(left)),
                    declared.holds_float(text_of(right)),
                ) {
                    (true, true) => {}
                    (true, false) => retarget(right, &mut edits),
                    (false, true) => retarget(left, &mut edits),
                    (false, false) => {}
                }
            }
            // A conditional expression promotes its two result branches to a common type.
            "?" => {
                let Some(colon) = matching_ternary_colon(&toks, index) else { continue };
                let yes = (index + 1, colon);
                let no = (colon + 1, ternary_false_branch_end(&toks, colon));
                let (Some(yes_ty), Some(no_ty)) = (
                    infer_tokens(declared, &toks[yes.0..yes.1]),
                    infer_tokens(declared, &toks[no.0..no.1]),
                ) else {
                    continue;
                };
                if yes_ty.ty == Ty::Float && no_ty.integer_cast().is_some() {
                    retarget(no, &mut edits);
                } else if no_ty.ty == Ty::Float && yes_ty.integer_cast().is_some() {
                    retarget(yes, &mut edits);
                }
            }
            // Assignment to a float target and compound arithmetic assignment both need an
            // explicit cast/widening of the right-hand side. Integer/bitwise compounds stay put.
            "=" | "+=" | "-=" | "*=" | "/=" => {
                let (Some(left), Some(right)) =
                    (operand_before(&toks, index), assignment_rhs_range(&toks, index))
                else {
                    continue;
                };
                if declared.is_float_name(text_of(left)) {
                    retarget(right, &mut assignment_edits);
                }
            }
            _ => {}
        }
    }

    edits.extend(assignment_edits);
    apply_edits(src, &toks, innermost_edits(edits))
}

/// Splits a call's argument list at top-level commas.
fn split_args(toks: &[Tok<'_>], open: usize, close: usize) -> Vec<(usize, usize)> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = open + 1;
    for (index, tok) in toks.iter().enumerate().take(close).skip(open + 1) {
        if tok.is_punct('(') || tok.is_punct('[') {
            depth += 1;
        } else if tok.is_punct(')') || tok.is_punct(']') {
            depth = depth.saturating_sub(1);
        } else if tok.is_punct(',') && depth == 0 {
            if start < index {
                args.push((start, index));
            }
            start = index + 1;
        }
    }
    if start < close {
        args.push((start, close));
    }
    args
}

/// Widens every integer literal in `src` that desktop GLSL would have converted to float.
///
/// Operates on the whole source because the decision depends on declared types, and leaves the
/// line count and every non-rewritten byte alone so driver diagnostics still line up.
/// Rewrites integer `mod` calls to a collision-free helper name. GLSL ES 3.00 has integer
/// remainder operators but no integer `mod` overload; signed `mod` differs from `%` for mixed
/// signs, while unsigned values can use `%` directly. Unknown, mixed, or floating argument types
/// are left to the real compiler rather than guessed.
pub(crate) fn rewrite_int_mod(src: &str, use_300: bool) -> (String, Option<String>) {
    let declared = collect_declared(src);
    let code = mask_source_for_analysis(src);
    let toks = tokenize(&code);
    let source_tokens = tokenize(src);
    let mut mod_calls = Vec::new();
    let mut user_mod_function = false;

    for index in 0..toks.len() {
        if toks[index].kind != Kind::Ident
            || toks[index].text != "mod"
            || !toks.get(index + 1).is_some_and(|t| t.is_punct('('))
        {
            continue;
        }
        if index > 0 && toks[index - 1].is_punct('.') {
            continue;
        }
        let Some(close) = matching_forward(&toks, index + 1, '(', ')') else {
            continue;
        };
        let after = toks.get(close + 1);
        if after.is_some_and(|t| t.is_punct('{') || t.is_punct(';'))
            && index > 0
            && (numeric_type(toks[index - 1].text).is_some() || toks[index - 1].text == "void")
        {
            user_mod_function = true;
            continue;
        }
        let args = split_args(&toks, index + 1, close);
        if args.len() != 2 {
            continue;
        }
        let Some(left) = infer_tokens(&declared, &toks[args[0].0..args[0].1]) else { continue };
        let Some(right) = infer_tokens(&declared, &toks[args[1].0..args[1].1]) else { continue };
        if left.array_depth != 0 || right.array_depth != 0 || left.ty != right.ty {
            continue;
        }
        let signed = matches!(left.ty, Ty::IntScalar | Ty::IntVector(_));
        let unsigned = matches!(left.ty, Ty::UIntScalar | Ty::UIntVector(_));
        if signed || (use_300 && unsigned) {
            mod_calls.push(index);
        }
    }

    if user_mod_function || mod_calls.is_empty() {
        return (src.to_string(), None);
    }

    let mut suffix = 0usize;
    let helper_name = loop {
        let candidate = if suffix == 0 {
            "rustgl_mod_int".to_string()
        } else {
            format!("rustgl_mod_int_{suffix}")
        };
        if !source_tokens
            .iter()
            .any(|tok| tok.kind == Kind::Ident && tok.text == candidate)
        {
            break candidate;
        }
        suffix += 1;
    };

    let mut out = String::with_capacity(src.len() + mod_calls.len() * helper_name.len());
    let mut cursor = 0usize;
    for index in mod_calls {
        let start = toks[index].start;
        let end = toks[index].end;
        out.push_str(&src[cursor..start]);
        out.push_str(&helper_name);
        cursor = end;
    }
    out.push_str(&src[cursor..]);
    (out, Some(helper_name))
}

/// Overloads implementing desktop integer `mod` in GLES. Signed values use the floored
/// remainder identity as GLSL `mod`; unsigned values are non-negative and `%` is equivalent.
pub(crate) fn int_mod_helper(name: &str, use_300: bool) -> String {
    // Keep the scalar implementation compatible with ESSL 1.00, where integer `%` is not
    // available. Integer division truncates toward zero; the sign correction makes this match
    // desktop GLSL's floored integer `mod` behavior.
    let mut body = format!(
        "int {name}(int x, int y) {{\nint r = x - y * (x / y);\nreturn (r != 0 && ((r < 0) != (y < 0))) ? r + y : r;\n}}\n"
    );
    let component_names = ["x", "y", "z", "w"];
    for n in 2..=4 {
        let signed = component_names[..n]
            .iter()
            .map(|component| format!("{name}(x.{component}, y.{component})"))
            .collect::<Vec<_>>()
            .join(", ");
        body.push_str(&format!(
            "ivec{n} {name}(ivec{n} x, ivec{n} y) {{ return ivec{n}({signed}); }}\n"
        ));
    }
    if use_300 {
        body.push_str(&format!(
            "uint {name}(uint x, uint y) {{ return x - y * (x / y); }}\n"
        ));
        for n in 2..=4 {
            let unsigned = component_names[..n]
                .iter()
                .map(|component| format!("{name}(x.{component}, y.{component})"))
                .collect::<Vec<_>>()
                .join(", ");
            body.push_str(&format!(
                "uvec{n} {name}(uvec{n} x, uvec{n} y) {{ return uvec{n}({unsigned}); }}\n"
            ));
        }
    }
    body
}

/// Widen only scalar-float input parameters of unambiguous user functions. Overloads with
/// different parameter shapes, out/inout arguments and arrays are left unchanged.
fn widen_user_arguments(src: &str, declared: &Declared) -> String {
    let code = mask_source_for_analysis(src);
    let toks = tokenize(&code);
    let mut signatures: HashMap<&str, Option<Vec<(bool, String)>>> = HashMap::new();
    for i in 1..toks.len().saturating_sub(1) {
        if toks[i].kind != Kind::Ident || !toks[i + 1].is_punct('(') {
            continue;
        }
        let return_type = toks[i - 1].text;
        if !(numeric_type(return_type).is_some() || matches!(return_type, "void" | "bool")) {
            continue;
        }
        let Some(close) = matching_forward(&toks, i + 1, '(', ')') else { continue };
        if !toks.get(close + 1).is_some_and(|t| t.is_punct('{') || t.is_punct(';')) {
            continue;
        }
        let params: Vec<(bool, String)> = split_args(&toks, i + 1, close)
            .iter()
            .map(|&(a, b)| {
                let p = &toks[a..b];
                let param_type = p
                    .iter()
                    .find(|t| numeric_type(t.text).is_some() || t.text == "bool")
                    .map_or("unknown", |t| t.text);
                let out_like = p.iter().any(|t| matches!(t.text, "out" | "inout"));
                let array = p.iter().any(|t| t.is_punct('['));
                let float_input = param_type == "float" && !out_like && !array;
                let shape = format!("{param_type}:{out_like}:{array}");
                (float_input, shape)
            })
            .collect();
        signatures
            .entry(toks[i].text)
            .and_modify(|prior| {
                if prior.as_ref() != Some(&params) {
                    *prior = None;
                }
            })
            .or_insert(Some(params));
    }

    let mut insertions = Vec::new();
    for i in 0..toks.len().saturating_sub(1) {
        if toks[i].kind != Kind::Ident || !toks[i + 1].is_punct('(') {
            continue;
        }
        let Some(Some(params)) = signatures.get(toks[i].text) else { continue };
        let Some(close) = matching_forward(&toks, i + 1, '(', ')') else { continue };
        let args = split_args(&toks, i + 1, close);
        if args.len() != params.len() {
            continue;
        }
        for ((a, b), (float_input, _shape)) in args.into_iter().zip(params.iter()) {
            if !*float_input || a == b {
                continue;
            }
            let text = &code[toks[a].start..toks[b - 1].end];
            // A scalar integer expression can widen to float; integer vectors and unknown names
            // cannot be silently reduced to their first component.
            if matches!(declared.retype_of(text), Some(Edit::FloatCast)) {
                insertions.push((toks[a].start, "float("));
                insertions.push((toks[b - 1].end, ")"));
            }
        }
    }
    insertions.sort_by_key(|(at, _)| *at);
    insertions.dedup();
    let mut out = src.to_string();
    for (at, text) in insertions.into_iter().rev() {
        out.insert_str(at, text);
    }
    out
}

pub(crate) fn widen_int_literals(src: &str) -> String {
    let declared = collect_declared(src);
    let mut current = widen_user_arguments(src, &declared);
    // Type inference sees complete expressions, so conversions do not depend on a fixed number
    // of textual propagation rounds. Keep a bounded fixed-point loop as a safeguard for edits
    // whose new constructor exposes another directly inferable context.
    let max_passes = tokenize(&mask_source_for_analysis(&current)).len().saturating_add(1);
    for _ in 0..max_passes {
        let next = widen_source_once(&current, &declared);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widen(src: &str) -> String {
        widen_int_literals(src)
    }

    /// A call inside the parenthesised operand may take integer parameters, so its arguments must
    /// not be widened. `GetHandItem(50)` returns an int; retargeting it to `GetHandItem(50.0)`
    /// fails with `no matching function for call to GetHandItem(float)`.
    #[test]
    fn call_arguments_are_not_widened_through_a_group() {
        let out = widen(
            "int GetHandItem(int item);\nfloat emissive = (GetHandItem(50) + GetHandItem(89));\n\
             in bool isRightHanded;\n",
        );
        assert!(out.contains("GetHandItem(50) + GetHandItem(89)"), "{out}");
        assert!(!out.contains("50.0"), "{out}");
    }

    /// An integer `mod` is legal on desktop and absent from ES, but that is a missing builtin
    /// rather than a conversion: nothing in this expression is a float to convert.
    #[test]
    fn integer_mod_arguments_are_left_alone() {
        let src = "uniform int blockEntityId;\nint blockID = mod(max(blockEntityId - 10000, 0), 10000);\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn integer_mod_call_is_retargeted_to_the_helper() {
        let (out, helper) =
            rewrite_int_mod("uniform int blockEntityId;\nint blockID = int(mod(max(blockEntityId - 10000, 0), 10000));\n", true);
        assert_eq!(helper.as_deref(), Some("rustgl_mod_int"));
        assert!(out.contains("rustgl_mod_int(max(blockEntityId - 10000, 0), 10000)"), "{out}");
    }

    /// ES does provide `float mod(float, float)`, so a call that already takes floats must be
    /// left to the driver.
    #[test]
    fn integer_mod_helper_is_valid_for_essl_100_and_300() {
        let es100 = int_mod_helper("rustgl_mod_int", false);
        assert!(es100.contains("int r = x - y * (x / y);"), "{es100}");
        assert!(es100.contains("ivec4 rustgl_mod_int"), "{es100}");
        assert!(!es100.contains("uint"), "{es100}");
        assert!(!es100.contains('%'), "{es100}");

        let es300 = int_mod_helper("rustgl_mod_int", true);
        assert!(es300.contains("uint rustgl_mod_int"), "{es300}");
        assert!(es300.contains("uvec4 rustgl_mod_int"), "{es300}");
        assert!(!es300.contains('%'), "{es300}");
    }

    #[test]
    fn integer_mod_helper_name_avoids_shader_identifiers() {
        let (out, helper) = rewrite_int_mod(
            "uniform int rustgl_mod_int;\nint f(){ return mod(rustgl_mod_int, 3); }\n",
            true,
        );
        assert_eq!(helper.as_deref(), Some("rustgl_mod_int_1"));
        assert!(out.contains("rustgl_mod_int_1(rustgl_mod_int, 3)"), "{out}");
    }

    #[test]
    fn integer_mod_helper_name_avoids_macro_identifiers() {
        let (out, helper) = rewrite_int_mod(
            "#define rustgl_mod_int(a, b) (a)\nuniform int mask;\nint f(){ return mod(mask, 3); }\n",
            true,
        );
        assert_eq!(helper.as_deref(), Some("rustgl_mod_int_1"));
        assert!(out.contains("rustgl_mod_int_1(mask, 3)"), "{out}");
    }

    #[test]
    fn unsigned_integer_mod_requires_essl_300() {
        let src = "uniform uint mask;\nuint f(){ return mod(mask, 3u); }\n";
        let (es100, helper) = rewrite_int_mod(src, false);
        assert!(helper.is_none(), "{es100}");
        assert_eq!(es100, src);

        let (es300, helper) = rewrite_int_mod(src, true);
        assert!(helper.is_some(), "{es300}");
        assert!(es300.contains("rustgl_mod_int(mask, 3u)"), "{es300}");
    }

    #[test]
    fn texture_return_types_follow_sampler_kind_and_dimension() {
        let float_texture = widen(
            "uniform sampler2D colorTex;\nfloat f(){ return texture2D(colorTex, vec2(0.0)).x * 2; }\n",
        );
        assert!(float_texture.contains("* 2.0"), "{float_texture}");

        let int_texture = widen(
            "uniform isampler3D volume;\nvoid main(){ vec4 value = texture(volume, vec3(0.0)); }\n",
        );
        assert!(int_texture.contains("vec4(texture(volume, vec3(0.0)))"), "{int_texture}");

        let texture_size = widen(
            "uniform sampler3D volume;\nvoid main(){ vec3 size = textureSize(volume, 0); }\n",
        );
        assert!(texture_size.contains("vec3(textureSize(volume, 0))"), "{texture_size}");
    }

    #[test]
    fn float_mod_call_is_left_to_es() {
        let (out, helper) = rewrite_int_mod("float f = mod(1.5, 2.0);\n", true);
        assert!(helper.is_none(), "{out}");
        assert!(out.contains("mod(1.5, 2.0)"), "{out}");
    }

    /// `a.mod(x)` is a member access, not the builtin.
    #[test]
    fn mod_member_access_is_left_alone() {
        let (out, helper) = rewrite_int_mod("int f(){ return tex.mod(4); }\n", true);
        assert!(helper.is_none(), "{out}");
    }
    #[test]
    fn int_literal_beside_float_constant_is_widened() {
        let out = widen("const float pi = 3.1415927;\nfloat f(){ return sin(2 * pi * 0.5); }\n");
        assert!(out.contains("2.0 * pi"), "{out}");
    }

    #[test]
    fn int_literal_beside_float_member_is_widened() {
        let out = widen("in vec4 mc_Entity;\nfloat f(){ return mc_Entity.x - 10000; }\n");
        assert!(out.contains("10000.0"), "{out}");
    }

    #[test]
    fn int_literal_beside_builtin_float_is_widened() {
        let out = widen("float f(){ return gl_Position.x * (2); }\n");
        assert!(out.contains("2.0"), "{out}");
    }

    /// The pattern that failed 28 of the Iris shaders: a parenthesised integer expression
    /// multiplying a float. Widening the literals inside it is what makes the product float.
    #[test]
    fn parenthesised_int_expression_next_to_float_is_widened() {
        let out = widen("in bool isRightHanded;\nfloat f(){ return gl_Position.x * (isRightHanded ? 1 : -1); }\n");
        assert!(out.contains("1.0"), "{out}");
        assert!(out.contains("? 1.0 : -1.0"), "{out}");
    }

    #[test]
    fn integer_ternary_is_retargeted_by_float_assignment() {
        let out = widen(
            "in bool condition;\nvoid main(){ float value = condition ? 1 : -1; }\n",
        );
        assert!(out.contains("condition ? 1.0 : -1.0"), "{out}");
    }

    #[test]
    fn nested_integer_ternaries_retarget_every_branch() {
        let out = widen(
            "in bool first; in bool second; void main(){ float value = first ? 1 : second ? 2 : -1; }\n",
        );
        assert!(
            out.contains("first ? 1.0 : second ? 2.0 : -1.0"),
            "{out}"
        );
    }

    #[test]
    fn integer_ternary_mixed_with_float_is_retargeted_branchwise() {
        let out = widen("in bool condition;\nfloat f(){ return gl_Position.x * (condition ? 1 : -1); }\n");
        assert!(out.contains("condition ? 1.0 : -1.0"), "{out}");
        assert!(!out.contains("float((condition"), "{out}");
    }

    #[test]
    fn int_literal_as_float_argument_is_widened() {
        let out = widen("in vec4 mc_Entity;\nfloat f(){ return mod(max(mc_Entity.x - 10000.0, 0), 10000); }\n");
        assert!(out.contains("max(mc_Entity.x - 10000.0, 0.0)"), "{out}");
    }

    #[test]
    fn integer_clamp_with_a_float_to_int_cast_stays_integer() {
        let out = widen(
            "uniform float alpha;\nfloat scaled = alpha * 255;\n\
             int alphaByte = clamp(int(alpha * 255.0), 0, 255);\n",
        );
        assert!(out.contains("scaled = alpha * 255.0;"), "{out}");
        assert!(
            out.contains("clamp(int(alpha * 255.0), 0, 255)"),
            "integer clamp bounds were widened to float: {out}"
        );
    }

    #[test]
    fn assignment_conversion_preserves_nested_float_builtin_argument_edits() {
        let out = widen(
            "int quantize(float value);\nfloat result = quantize(sin(1));\n",
        );
        assert!(out.contains("float(quantize(sin(1.0)))"), "{out}");
    }

    #[test]
    fn outer_builtin_cast_preserves_nested_builtin_rewrites() {
        let out = widen(
            "int quantize(float value);\nfloat result = sin(quantize(sin(1)));\n",
        );
        assert!(
            out.contains("sin(float(quantize(sin(1.0))))"),
            "{out}"
        );
    }

    #[test]
    fn integer_returning_call_does_not_make_clamp_float() {
        let out = widen(
            "uniform float alpha;\nint quantize(float value) { return int(value); }\n\
             int alphaByte = clamp(quantize(alpha), 0, 255);\n",
        );
        assert!(
            out.contains("clamp(quantize(alpha), 0, 255)"),
            "{out}"
        );
    }

    #[test]
    fn explicit_float_constructor_selects_float_clamp_overload() {
        let out = widen(
            "uniform int texel;\nfloat normalized = clamp(float(texel), 0, 1);\n",
        );
        assert!(
            out.contains("clamp(float(texel), 0.0, 1.0)"),
            "{out}"
        );
    }

    #[test]
    fn int_literal_assigned_to_float_is_widened() {
        let out = widen("out float mat;\nvoid main(){ mat = 0; }\n");
        assert!(out.contains("mat = 0.0;"), "{out}");
    }

    /// `const float S = 32.0 / POSITION_MAX_COORD;` from Sodium's chunk shader: the right side
    /// is an integer variable, so it needs a cast rather than a literal widening.
    #[test]
    fn int_constant_divided_by_float_gets_a_cast() {
        let out = widen("const uint POSITION_MAX_COORD = 1u << 20u;\nconst float S = 32.0 / POSITION_MAX_COORD;\n");
        assert!(out.contains("32.0 / float(POSITION_MAX_COORD)"), "{out}");
    }

    #[test]
    fn integer_contexts_are_untouched() {
        let src = "const uint MASK = 0xFFu;\nint f(){ return (MASK >> 2) & 0x0F | 3; }\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn integer_shift_expression_mixed_with_float_is_cast_as_a_whole() {
        let out = widen("void main(){ float frameProgress = (gl_VertexID >> 3) / 1000.0; }\n");
        assert!(
            out.contains("float frameProgress = float((gl_VertexID >> 3)) / 1000.0"),
            "{out}"
        );
    }

    #[test]
    fn integer_arithmetic_with_an_integer_sibling_is_untouched() {
        let src = "const int N = 4;\nint f(int i){ return (i + 2) * N; }\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn subscript_and_int_argument_are_untouched() {
        let src = "uniform int idx;\nin vec4 a[4];\nvoid main(){ a[idx] = vec4(1); }\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn shift_and_modulo_operands_are_untouched() {
        let src = "const int SHIFT = 1;\nint f(int i){ return (i << SHIFT) % 8; }\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn comments_are_not_rewritten() {
        let src = "// 2 * pi is written out below\nconst float pi = 3.14;\nfloat f(){ return pi; }\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn preprocessor_lines_are_not_treated_as_declarations() {
        // `#define SCALE float` must not make SCALE a float variable, and the `1 << 3` in a
        // macro body must survive.
        let src = "#define SHIFTS 1 << 3\nfloat f(){ return 2.0; }\n";
        assert_eq!(widen(src), src);
    }

    #[test]
    fn continued_preprocessor_directives_do_not_enter_type_inference() {
        let src = r#"#define DECLARE_AMOUNT \
float amount
uniform int amount;
float f(){ return amount * 2.0; }
"#;
        let out = widen(src);
        assert!(out.starts_with(src.split("uniform int amount;").next().unwrap()), "{out}");
        assert!(out.contains("float(amount) * 2.0"), "{out}");
    }

    #[test]
    fn line_count_is_preserved() {
        let src = "const float pi = 3.1415927;\nfloat f(){\n  return sin(2 * pi);\n}\n";
        let out = widen(src);
        assert_eq!(out.lines().count(), src.lines().count());
    }

    #[test]
    fn function_parameter_types_are_collected() {
        let out = widen("float g(float x, int n){ return x * 2; }\n");
        assert!(out.contains("x * 2.0"), "{out}");
    }

    #[test]
    fn user_defined_float_function_args_follow_parameter_types() {
        let src = "float linear_fog_value(float a, float b){ return a + b; }\nfloat f(){ return linear_fog_value(0.0, 1); }\n";
        let out = widen(src);
        assert!(out.contains("linear_fog_value(0.0, float(1))"), "{out}");
    }

    #[test]
    fn comma_declared_names_are_collected() {
        let out = widen("uniform float density, start;\nfloat f(){ return density * 2; }\n");
        assert!(out.contains("density * 2.0"), "{out}");
    }
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    #[test]
    fn mixed_parameters_multiline_and_indices() {
        let src = "float fog(\nfloat distance, int index,\nfloat end) { return distance + end; }\nvoid main() { float f = fog(\n0, 2,\n3); int i = int(texelFetch(tex, 7).r); }\n";
        let text = widen_int_literals(src);
        assert!(text.contains("fog(\nfloat(0), 2,\nfloat(3))"), "{text}");
        assert!(text.contains("texelFetch(tex, 7)"), "{text}");
        assert!(text.contains("float distance, int index,"), "{text}");
    }

    #[test]
    fn overloads_and_out_parameters_are_not_retyped() {
        let src = "float f(float x) { return x; }\nint f(int x) { return x; }\nvoid g(out float x, inout float y) {}\nvoid main() { int z = f(1); g(a, b); }\n";
        let text = widen_int_literals(src);
        assert!(text.contains("f(1)"), "{text}");
        assert!(text.contains("g(a, b)"), "{text}");
    }

    #[test]
    fn unknown_names_and_integer_vectors_are_not_scalar_casts() {
        let src = "float f(float x) { return x; }\nuniform ivec2 pair;\nvoid main() { f(unknown); f(pair); }\n";
        let text = widen_int_literals(src);
        assert!(text.contains("f(unknown)"), "{text}");
        assert!(text.contains("f(pair)"), "{text}");
    }
}
