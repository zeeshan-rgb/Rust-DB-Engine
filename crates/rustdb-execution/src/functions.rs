//! Conversions between types and the functions of expressions
//! (docs/phase13/ADVANCED_DESIGN.md §2, §3).
//!
//! **NULL:** a function with a NULL argument gives NULL, except COALESCE.
//!
//! **Implicit conversions** ([`convert`]) are few: an INTEGER where a REAL is needed, and
//! a TEXT where JSON or a VECTOR is needed. Everything else takes a CAST.

use std::borrow::Cow;

use rustdb_catalog::words::{terms, words};
use rustdb_catalog::{vector_text, DataType, Value};
use rustdb_common::json::Json;
use rustdb_common::{Error, Result};
use rustdb_sql::ast;

use crate::expr::{BoundExpr, Env};

/// Functions can multiply the size of a text; this is where they stop.
const MAX_TEXT: usize = 1024 * 1024;

/// An expression and its type; `None` for one that is always NULL.
pub(crate) type Typed = (BoundExpr, Option<DataType>);

fn invalid<T>(why: String) -> Result<T> {
    Err(Error::InvalidInput(why))
}

// ----- Conversions -----

/// `expr` made to fit where a `to` is needed; `None` if the types do not go together.
pub(crate) fn convert(expr: BoundExpr, from: Option<DataType>, to: DataType) -> Option<BoundExpr> {
    match (from, to) {
        (None, _) => Some(expr),
        (Some(from), _) if from == to => Some(expr),
        (Some(DataType::Integer), DataType::Real)
        | (Some(DataType::Text), DataType::Json | DataType::Vector(_)) => Some(cast(expr, to)),
        _ => None,
    }
}

/// A CAST node. That of a constant is worked out right away; if it fails, it is left to
/// fail when (and if) it is evaluated.
pub(crate) fn cast(expr: BoundExpr, to: DataType) -> BoundExpr {
    if let BoundExpr::Literal(value) = &expr {
        if let Ok(value) = cast_value(value.clone(), to) {
            return BoundExpr::Literal(value);
        }
    }
    BoundExpr::Cast {
        expr: Box::new(expr),
        to,
    }
}

/// Makes two sides the same type if one is INTEGER and the other REAL.
pub(crate) fn same_number(left: &mut Typed, right: &mut Typed) {
    match (left.1, right.1) {
        (Some(DataType::Integer), Some(DataType::Real)) => widen(left),
        (Some(DataType::Real), Some(DataType::Integer)) => widen(right),
        _ => {}
    }
}

pub(crate) fn widen(side: &mut Typed) {
    if side.1 == Some(DataType::Integer) {
        let expr = std::mem::replace(&mut side.0, BoundExpr::Literal(Value::Null));
        *side = (cast(expr, DataType::Real), Some(DataType::Real));
    }
}

/// Whether CAST can turn some value of one type into the other.
pub(crate) fn can_cast(from: DataType, to: DataType) -> bool {
    use DataType::*;
    match (from, to) {
        (Vector(a), Vector(b)) => a == b,
        (_, Text) | (Text, _) => true,
        (Json, _) | (_, Json) => true,
        (Vector(_), _) | (_, Vector(_)) => false,
        (Real, Boolean) | (Boolean, Real) => false,
        _ => true,
    }
}

/// The value as a text, without quotes.
fn text_of(value: &Value) -> String {
    match value {
        Value::Text(t) | Value::Json(t) => t.clone(),
        Value::Vector(v) => vector_text(v),
        other => other.to_string(),
    }
}

/// What CAST gives.
pub(crate) fn cast_value(value: Value, to: DataType) -> Result<Value> {
    let from = match value.data_type() {
        None => return Ok(Value::Null),
        Some(from) if from == to => return Ok(value),
        Some(from) => from,
    };
    let cannot = |value: &Value| {
        let text = value.to_string();
        let short: String = text.chars().take(60).collect();
        let dots = if short.len() < text.len() { "..." } else { "" };
        Error::InvalidInput(format!("cannot CAST {from} {short}{dots} to {to}"))
    };
    let result = match (&value, to) {
        (_, DataType::Text) => Some(Value::Text(text_of(&value))),
        (Value::Integer(i), DataType::Real) => Some(Value::Real(*i as f64)),
        // Toward zero, as division does. The bounds are exact as f64.
        (Value::Real(r), DataType::Integer) => (*r >= i64::MIN as f64 && *r < -(i64::MIN as f64))
            .then(|| Value::Integer(r.trunc() as i64)),
        (Value::Integer(i), DataType::Boolean) => Some(Value::Boolean(*i != 0)),
        (Value::Boolean(b), DataType::Integer) => Some(Value::Integer(i64::from(*b))),
        (Value::Text(t), DataType::Integer) => t.trim().parse().ok().map(Value::Integer),
        (Value::Text(t), DataType::Real) => {
            let r: Option<f64> = t.trim().parse().ok();
            r.and_then(|r| Value::real(r).ok())
        }
        (Value::Text(t), DataType::Boolean) => match t.trim().to_ascii_lowercase().as_str() {
            "true" => Some(Value::Boolean(true)),
            "false" => Some(Value::Boolean(false)),
            _ => None,
        },
        (Value::Text(_), DataType::Json | DataType::Vector(_)) => return value.stored_as(to),
        (Value::Vector(v), DataType::Json) => return Value::json(&vector_text(v)),
        (Value::Boolean(b), DataType::Json) => Some(Value::Json(b.to_string())),
        (Value::Integer(_) | Value::Real(_), DataType::Json) => {
            return Value::json(&value.to_string())
        }
        (Value::Json(t), DataType::Vector(_)) => {
            return Value::vector_from_text(t)?.stored_as(to);
        }
        (Value::Json(t), _) => match (parsed(t)?, to) {
            (Json::Null, _) => Some(Value::Null),
            (Json::Integer(i), DataType::Integer) => Some(Value::Integer(i)),
            (Json::Integer(i), DataType::Real) => Some(Value::Real(i as f64)),
            (Json::Real(r), DataType::Integer | DataType::Real) => {
                return cast_value(Value::real(r)?, to)
            }
            (Json::Boolean(b), DataType::Boolean) => Some(Value::Boolean(b)),
            _ => None,
        },
        _ => None,
    };
    result.ok_or_else(|| cannot(&value))
}

// ----- Functions -----

macro_rules! builtins {
    ($($variant:ident $name:literal,)*) => {
        /// The functions that come with RustDB, apart from the aggregates.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Builtin { $($variant,)* }

        impl Builtin {
            pub fn as_str(self) -> &'static str {
                match self { $(Builtin::$variant => $name,)* }
            }

            /// By name, in any case.
            pub fn named(name: &str) -> Option<Builtin> {
                $(if name.eq_ignore_ascii_case($name) { return Some(Builtin::$variant); })*
                None
            }
        }
    };
}

builtins! {
    Abs "ABS",
    Round "ROUND",
    Floor "FLOOR",
    Ceil "CEIL",
    Sqrt "SQRT",
    Length "LENGTH",
    Lower "LOWER",
    Upper "UPPER",
    Trim "TRIM",
    Substr "SUBSTR",
    Replace "REPLACE",
    Concat "CONCAT",
    Coalesce "COALESCE",
    JsonGet "JSON_GET",
    JsonText "JSON_TEXT",
    JsonType "JSON_TYPE",
    JsonLength "JSON_LENGTH",
    L2Distance "L2_DISTANCE",
    CosineDistance "COSINE_DISTANCE",
    InnerProduct "INNER_PRODUCT",
    Match "MATCH",
    MatchScore "MATCH_SCORE",
}

/// `1 argument`, `2 or 3 arguments`, ...
fn counts(few: usize, most: usize) -> String {
    match (few, most) {
        (1, 1) => "1 argument".into(),
        (_, usize::MAX) => format!("{few} or more arguments"),
        _ if few == most => format!("{few} arguments"),
        _ => format!("{few} or {most} arguments"),
    }
}

impl Builtin {
    /// Fewest and most arguments.
    fn arguments(self) -> (usize, usize) {
        use Builtin::*;
        match self {
            Abs | Floor | Ceil | Sqrt | Length | Lower | Upper | Trim => (1, 1),
            Round | JsonType | JsonLength => (1, 2),
            Substr => (2, 3),
            Replace => (3, 3),
            Concat | Coalesce => (1, usize::MAX),
            JsonGet | JsonText | L2Distance | CosineDistance | InnerProduct | Match
            | MatchScore => (2, 2),
        }
    }

    /// Whether it can never fail, whatever the arguments: then the planner may work it
    /// out earlier, or for more rows, than written.
    pub(crate) fn is_safe(self) -> bool {
        use Builtin::*;
        matches!(
            self,
            Floor
                | Ceil
                | Length
                | Lower
                | Upper
                | Trim
                | Coalesce
                | L2Distance
                | CosineDistance
                | InnerProduct
                | Match
                | MatchScore
        )
    }

    /// Checks a call's arguments, converting them where needed.
    pub(crate) fn bind(self, args: Vec<Typed>, call: &ast::Expr) -> Result<Typed> {
        let name = self.as_str();
        let (few, most) = self.arguments();
        if args.len() < few || args.len() > most {
            return invalid(format!(
                "{name} takes {}, but {call} gives {}",
                counts(few, most),
                args.len()
            ));
        }
        let mut out = Vec::with_capacity(args.len());
        let types: Vec<Option<DataType>> = args.iter().map(|a| a.1).collect();
        // Each argument as the type the function wants in its place.
        let wrong = |i: usize, want: &str, got: DataType| {
            invalid(format!(
                "type error: argument {} of {name} must be {want}, not {got}, in {call}",
                i + 1
            ))
        };
        let result = match self {
            Builtin::Coalesce => {
                let real = types.contains(&Some(DataType::Real));
                let mut result: Option<DataType> = None;
                for (i, mut arg) in args.into_iter().enumerate() {
                    if real {
                        widen(&mut arg);
                    }
                    match (result, arg.1) {
                        (Some(want), Some(got)) if want != got => {
                            return wrong(i, &want.to_string(), got)
                        }
                        (None, got) => result = got,
                        _ => {}
                    }
                    out.push(arg.0);
                }
                result
            }
            Builtin::Abs | Builtin::Floor | Builtin::Ceil | Builtin::Round
                if types[0] != Some(DataType::Real) && args.len() == 1 =>
            {
                if let Some(got) = types[0].filter(|t| *t != DataType::Integer) {
                    return wrong(0, "a number", got);
                }
                out.extend(args.into_iter().map(|a| a.0));
                Some(DataType::Integer)
            }
            Builtin::L2Distance | Builtin::CosineDistance | Builtin::InnerProduct => {
                let vector = types.iter().flatten().find(|t| t.code() == VECTOR);
                let Some(&vector) = vector else {
                    return match types.iter().flatten().next() {
                        None => Ok((BoundExpr::Literal(Value::Null), Some(DataType::Real))),
                        Some(got) => wrong(0, "a VECTOR (CAST one of the two)", *got),
                    };
                };
                for (i, (arg, ty)) in args.into_iter().enumerate() {
                    match convert(arg, ty, vector) {
                        Some(arg) => out.push(arg),
                        None => return wrong(i, &vector.to_string(), ty.unwrap_or(vector)),
                    }
                }
                Some(DataType::Real)
            }
            _ => {
                for (i, (arg, ty)) in args.into_iter().enumerate() {
                    let want = match (self, i) {
                        // Everything has a text.
                        (Builtin::Concat, _) => {
                            out.push(match ty {
                                None | Some(DataType::Text) => arg,
                                Some(_) => cast(arg, DataType::Text),
                            });
                            continue;
                        }
                        (Builtin::Abs | Builtin::Floor | Builtin::Ceil | Builtin::Sqrt, _)
                        | (Builtin::Round, 0) => DataType::Real,
                        (Builtin::Round, _) | (Builtin::Substr, 1..) => DataType::Integer,
                        (
                            Builtin::JsonGet
                            | Builtin::JsonText
                            | Builtin::JsonType
                            | Builtin::JsonLength,
                            0,
                        ) => DataType::Json,
                        _ => DataType::Text,
                    };
                    match convert(arg, ty, want) {
                        Some(arg) => out.push(arg),
                        None => return wrong(i, &want.to_string(), ty.unwrap_or(want)),
                    }
                }
                Some(match self {
                    Builtin::Length | Builtin::JsonLength => DataType::Integer,
                    Builtin::Abs
                    | Builtin::Round
                    | Builtin::Floor
                    | Builtin::Ceil
                    | Builtin::Sqrt
                    | Builtin::MatchScore => DataType::Real,
                    Builtin::Match => DataType::Boolean,
                    Builtin::JsonGet => DataType::Json,
                    _ => DataType::Text,
                })
            }
        };
        let call = BoundExpr::Call {
            function: self,
            args: out,
        };
        Ok((call, result))
    }
}

const VECTOR: u8 = 6;

/// A column or a constant as it is, without copying it: a VECTOR can be long.
fn value_of<'a>(expr: &'a BoundExpr, row: &'a [Value], env: &mut Env) -> Result<Cow<'a, Value>> {
    match expr {
        BoundExpr::Literal(value) => Ok(Cow::Borrowed(value)),
        BoundExpr::Column(i) if *i < row.len() => Ok(Cow::Borrowed(&row[*i])),
        _ => expr.eval(row, env).map(Cow::Owned),
    }
}

/// Evaluates a call. Apart from [`BoundExpr::eval`], whose stack frame must stay small.
#[inline(never)]
pub(crate) fn call(
    function: Builtin,
    args: &[BoundExpr],
    row: &[Value],
    env: &mut Env,
) -> Result<Value> {
    if function == Builtin::Coalesce {
        for arg in args {
            let value = arg.eval(row, env)?;
            if !value.is_null() {
                return Ok(value);
            }
        }
        return Ok(Value::Null);
    }
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        values.push(value_of(arg, row, env)?);
    }
    if values.iter().any(|v| v.is_null()) {
        return Ok(Value::Null);
    }
    let values: Vec<&Value> = values.iter().map(Cow::as_ref).collect();
    apply(function, &values)
}

fn too_long(function: Builtin) -> Error {
    Error::InvalidInput(format!(
        "the result of {} would be longer than {MAX_TEXT} bytes",
        function.as_str()
    ))
}

/// The function of values that are not NULL and have the types [`Builtin::bind`] gave them.
fn apply(function: Builtin, values: &[&Value]) -> Result<Value> {
    use Value::{Integer, Json as J, Real, Text, Vector};
    Ok(match (function, values) {
        (Builtin::Abs, [Integer(i)]) => Integer(
            i.checked_abs()
                .ok_or_else(|| Error::InvalidInput(format!("integer overflow: ABS({i})")))?,
        ),
        (Builtin::Floor | Builtin::Ceil | Builtin::Round, [Integer(i)]) => Integer(*i),
        (Builtin::Abs, [Real(r)]) => Value::real(r.abs())?,
        (Builtin::Floor, [Real(r)]) => Value::real(r.floor())?,
        (Builtin::Ceil, [Real(r)]) => Value::real(r.ceil())?,
        (Builtin::Round, [Real(r)]) => Value::real(r.round())?,
        (Builtin::Round, [Real(r), Integer(digits)]) => {
            if !(0..=15).contains(digits) {
                return invalid(format!("ROUND keeps 0 to 15 digits, not {digits}"));
            }
            let unit = 10f64.powi(*digits as i32);
            let scaled = r * unit;
            // From 2^53 on there is no fraction to round.
            if scaled.abs() >= 9007199254740992.0 {
                Real(*r)
            } else {
                Value::real(scaled.round() / unit)?
            }
        }
        (Builtin::Sqrt, [Real(r)]) => {
            if *r < 0.0 {
                return invalid(format!("SQRT of a negative number: {r:?}"));
            }
            Value::real(r.sqrt())?
        }
        (Builtin::Length, [Text(t)]) => Integer(t.chars().count() as i64),
        (Builtin::Lower, [Text(t)]) => Text(t.to_lowercase()),
        (Builtin::Upper, [Text(t)]) => Text(t.to_uppercase()),
        (Builtin::Trim, [Text(t)]) => Text(t.trim().into()),
        (Builtin::Substr, [Text(t), Integer(start), rest @ ..]) => {
            // Characters `start` to `start + length`, of which only those from 1 on exist.
            let end = match rest {
                [Integer(n)] if *n < 0 => {
                    return invalid(format!("SUBSTR of a negative length: {n}"))
                }
                [Integer(n)] => start.saturating_add(*n),
                _ => i64::MAX,
            };
            let from = (*start).max(1);
            let take = usize::try_from(end.saturating_sub(from)).unwrap_or(0);
            let skip = usize::try_from(from - 1).unwrap_or(usize::MAX);
            Text(t.chars().skip(skip).take(take).collect())
        }
        (Builtin::Replace, [Text(t), Text(old), Text(new)]) => {
            if old.is_empty() {
                return Ok(Text(t.clone()));
            }
            let found = t.matches(old.as_str()).count();
            let size = t.len() - found * old.len();
            if size.saturating_add(found.saturating_mul(new.len())) > MAX_TEXT {
                return Err(too_long(function));
            }
            Text(t.replace(old.as_str(), new))
        }
        (Builtin::Concat, all) => {
            let mut out = String::new();
            for value in all {
                let Text(t) = value else {
                    return Err(wrong_values(function, values));
                };
                if out.len() + t.len() > MAX_TEXT {
                    return Err(too_long(function));
                }
                out.push_str(t);
            }
            Text(out)
        }
        (Builtin::JsonGet, [J(json), Text(path)]) => match find(&parsed(json)?, path)? {
            Some(found) => J(found.to_string()),
            None => Value::Null,
        },
        (Builtin::JsonText, [J(json), Text(path)]) => match find(&parsed(json)?, path)? {
            None | Some(Json::Null) => Value::Null,
            Some(Json::Text(t)) => Text(t.clone()),
            Some(other) => Text(other.to_string()),
        },
        (Builtin::JsonType | Builtin::JsonLength, [J(json), path @ ..]) => {
            let json = parsed(json)?;
            let found = match path {
                [Text(path)] => find(&json, path)?,
                _ => Some(&json),
            };
            let Some(found) = found else {
                return Ok(Value::Null);
            };
            if function == Builtin::JsonType {
                return Ok(Value::from(match found {
                    Json::Null => "null",
                    Json::Boolean(_) => "boolean",
                    Json::Integer(_) | Json::Real(_) => "number",
                    Json::Text(_) => "string",
                    Json::Array(_) => "array",
                    Json::Object(_) => "object",
                }));
            }
            match found {
                Json::Array(items) => Integer(items.len() as i64),
                Json::Object(members) => Integer(members.len() as i64),
                _ => Value::Null,
            }
        }
        (Builtin::L2Distance, [Vector(a), Vector(b)]) if a.len() == b.len() => {
            Value::real(sum(a, b, |x, y| (x - y) * (x - y)).sqrt())?
        }
        (Builtin::InnerProduct, [Vector(a), Vector(b)]) if a.len() == b.len() => {
            Value::real(sum(a, b, |x, y| x * y))?
        }
        (Builtin::CosineDistance, [Vector(a), Vector(b)]) if a.len() == b.len() => {
            let lengths = sum(a, a, |x, y| x * y).sqrt() * sum(b, b, |x, y| x * y).sqrt();
            if lengths == 0.0 {
                return Ok(Value::Null); // A vector of zeros has no direction.
            }
            let cosine = sum(a, b, |x, y| x * y) / lengths;
            Value::real(1.0 - cosine.clamp(-1.0, 1.0))?
        }
        (Builtin::Match, [Text(text), Text(query)]) => Value::Boolean(score(text, query) > 0.0),
        (Builtin::MatchScore, [Text(text), Text(query)]) => Value::real(score(text, query))?,
        _ => return Err(wrong_values(function, values)),
    })
}

fn wrong_values(function: Builtin, values: &[&Value]) -> Error {
    let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
    Error::InvalidInput(format!(
        "internal error: {}({})",
        function.as_str(),
        values.join(", ")
    ))
}

/// The sum of `f` over the pairs, eight at a time so that the processor can work on them
/// together. No sum of squares of 32-bit numbers is too large for 64 bits.
fn sum(a: &[f32], b: &[f32], f: impl Fn(f64, f64) -> f64) -> f64 {
    let mut lanes = [0.0; 8];
    let ((a8, a), (b8, b)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let rest = a.iter().zip(b);
    let rest: f64 = rest.map(|(x, y)| f((*x).into(), (*y).into())).sum();
    for (a, b) in a8.iter().zip(b8) {
        for i in 0..8 {
            lanes[i] += f(a[i].into(), b[i].into());
        }
    }
    lanes.iter().sum::<f64>() + rest
}

/// How well `text` fits `query`: 0 unless it has every word of it. A word that is there
/// n times gives n / (n + 1), so each further time counts less.
fn score(text: &str, query: &str) -> f64 {
    let terms = terms(query);
    let mut found = vec![0u64; terms.len()];
    for word in words(text) {
        for (term, n) in terms.iter().zip(&mut found) {
            *n += u64::from(term.finds(&word));
        }
    }
    if found.contains(&0) {
        return 0.0;
    }
    found.iter().map(|&n| n as f64 / (n + 1) as f64).sum()
}

// ----- JSON -----

/// The value of a JSON column. It was checked when it was made.
fn parsed(json: &str) -> Result<Json> {
    Json::parse(json).map_err(|why| Error::InvalidInput(format!("not JSON: {why}")))
}

/// What is at `path` (`$.a.b[0]`, `$."a b"`) in `json`.
fn find<'j>(json: &'j Json, path: &str) -> Result<Option<&'j Json>> {
    let wrong = |why: &str| {
        Error::InvalidInput(format!(
            "'{path}' is not a JSON path such as '$.a.b[0]': {why}"
        ))
    };
    let mut rest = path
        .strip_prefix('$')
        .ok_or_else(|| wrong("it must start with $"))?;
    // The whole path is read, also when nothing is left to look in.
    let mut at = Some(json);
    while !rest.is_empty() {
        if let Some(quoted) = rest.strip_prefix(".\"") {
            let end = quoted.find('"').ok_or_else(|| wrong("a \" is missing"))?;
            at = at.and_then(|json| json.get(&quoted[..end]));
            rest = &quoted[end + 1..];
        } else if let Some(name) = rest.strip_prefix('.') {
            let end = name.find(['.', '[']).unwrap_or(name.len());
            if end == 0 {
                return Err(wrong("a name is missing after a ."));
            }
            at = at.and_then(|json| json.get(&name[..end]));
            rest = &name[end..];
        } else if let Some(index) = rest.strip_prefix('[') {
            let end = index.find(']').ok_or_else(|| wrong("a ] is missing"))?;
            let digits = &index[..end];
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(wrong("[ ] needs a number, counted from 0"));
            }
            at = at.and_then(|json| match json {
                Json::Array(items) => items.get(digits.parse::<usize>().ok()?),
                _ => None,
            });
            rest = &index[end + 1..];
        } else {
            return Err(wrong("a . or [ is missing"));
        }
    }
    Ok(at)
}
