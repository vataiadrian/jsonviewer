//! Recognizes a whole-file mutation that can run element by element (ARCHITECTURE.md §16.7).
//!
//! Accepted shapes, `P` a path of object keys from the root (`.users`, `.a."b c"`, or `.`
//! itself), optionally behind `def`s:
//!
//! - `P[] |= f`, `(P[] | g …).R |= f`, `P[].R |= f` (and `=`, `+=`, `-=`, `*=`, `/=`, `%=`,
//!   `//=` with a constant right side: it runs on the whole document);
//! - `del(P[] | g …)`, `del(P[].R)`;
//! - `P |= map(f)`, `P |= map_values(f)`.
//!
//! In all of them every path the filter touches lies inside one element of `P`, and `g` / `f`
//! see only that element. So the filter can run on `{P: [e]}` for every element `e` on its own
//! and the results put together equal the filter run on the whole document — whatever jaq does
//! with 0 or 2+ outputs of `f` (it deletes the element, or inserts all of them) carries over by
//! construction. Anything else is refused with the shapes listed.

use jaq_core::load::lex::StrPart;
use jaq_core::load::parse::{BinaryOp, Term};
use jaq_core::ops::Cmp;
use jaq_core::path::Part;

/// A literal every element that changes must contain (a necessary condition for the
/// prefilter).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Literal {
    /// A string value, decoded.
    Str(Vec<u8>),
    /// An integer with `|n| < 2^53` (exact as an f64).
    Int(i64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mutation {
    /// Object keys from the root to the array (`.users` → `["users"]`, `.[]` → `[]`).
    pub keys: Vec<String>,
    /// From a `select(PATH == literal)` on the way to the changed values, if any.
    pub literal: Option<Literal>,
}

/// The shapes, for error messages.
pub const SHAPES: &str = "`.path[] |= f`, `(.path[] | select(…)).field |= f`, \
     `.path[].field = constant`, `del(.path[] | select(…))` or `.path |= map(f)`";

type T<'s> = Term<&'s str>;

/// Recognizes `filter`, or says why it cannot run element by element.
pub fn recognize(filter: &str) -> Result<Mutation, String> {
    let term = jaq_core::load::parse(filter, |p| p.term())
        .ok_or_else(|| "the filter does not parse".to_owned())?;
    let mut t = &term;
    while let Term::Def(_, body) = t {
        t = body;
    }
    let not_this = || format!("not an element-wise mutation — expected {SHAPES}");
    match t {
        Term::BinOp(lhs, op, rhs) => {
            match op {
                BinaryOp::Update => {}
                BinaryOp::Assign | BinaryOp::UpdateMath(_) | BinaryOp::UpdateAlt => {
                    if !is_const(rhs) {
                        return Err("the right side of `=`, `+=` … runs on the whole document: \
                                    here it must be a constant (or use `|=`)"
                            .into());
                    }
                }
                _ => return Err(not_this()),
            }
            if let (BinaryOp::Update, Term::Call(name, args)) = (op, &**rhs)
                && matches!(*name, "map" | "map_values")
                && args.len() == 1
                && let Some(keys) = static_keys(lhs)
            {
                // `P |= map(f)` is `P[] |= f`; its `f` may drop elements, so no literal.
                return Ok(Mutation {
                    keys,
                    literal: None,
                });
            }
            let (keys, stages) = iter_root(lhs).ok_or_else(not_this)?;
            Ok(Mutation {
                keys,
                literal: literal_of(&stages),
            })
        }
        Term::Call("del", args) if args.len() == 1 => {
            let (keys, stages) = args.first().and_then(iter_root).ok_or_else(not_this)?;
            Ok(Mutation {
                keys,
                literal: literal_of(&stages),
            })
        }
        _ => Err(not_this()),
    }
}

/// `"key"` without interpolation, escapes decoded.
fn const_str(t: &T<'_>) -> Option<String> {
    let Term::Str(None, parts) = t else {
        return None;
    };
    let mut s = String::new();
    for p in parts {
        match p {
            StrPart::Str(x) => s.push_str(x),
            StrPart::Char(c) => s.push(*c),
            StrPart::Term(_) => return None,
        }
    }
    Some(s)
}

/// `P`: `.` or `.k1.k2…` (object keys only).
fn static_keys(t: &T<'_>) -> Option<Vec<String>> {
    match t {
        Term::Id => Some(Vec::new()),
        Term::Path(base, path) if matches!(**base, Term::Id) => path
            .0
            .iter()
            .map(|(part, _)| match part {
                Part::Index(k) => const_str(k),
                Part::Range(..) => None,
            })
            .collect(),
        _ => None,
    }
}

/// The left side of a mutation: `P[]`, then anything on the element. Returns `P` and the
/// stages piped after `P[]` (outermost last).
fn iter_root<'a, 's>(t: &'a T<'s>) -> Option<(Vec<String>, Vec<&'a T<'s>>)> {
    match t {
        Term::Path(base, path) if matches!(**base, Term::Id) => {
            let mut keys = Vec::new();
            for (part, _) in &path.0 {
                match part {
                    Part::Index(k) => keys.push(const_str(k)?),
                    // `P[]`: whatever follows works inside the element.
                    Part::Range(None, None) => return Some((keys, Vec::new())),
                    Part::Range(..) => return None,
                }
            }
            None
        }
        // `(P[] | g).R`: `.R` works on what `g` gives, inside the element.
        Term::Path(base, _) => iter_root(base),
        Term::BinOp(l, BinaryOp::Pipe(None), r) => {
            let (keys, mut stages) = iter_root(l)?;
            flatten(r, &mut stages);
            Some((keys, stages))
        }
        _ => None,
    }
}

/// `a | b | c` (either way nested) as its stages in order.
fn flatten<'a, 's>(t: &'a T<'s>, out: &mut Vec<&'a T<'s>>) {
    match t {
        Term::BinOp(l, BinaryOp::Pipe(None), r) => {
            flatten(l, out);
            flatten(r, out);
        }
        t => out.push(t),
    }
}

/// A value that does not depend on the input.
fn is_const(t: &T<'_>) -> bool {
    match t {
        Term::Num(_) => true,
        Term::Str(None, parts) => parts.iter().all(|p| !matches!(p, StrPart::Term(_))),
        Term::Neg(x) => is_const(x),
        Term::Arr(None) => true,
        Term::Arr(Some(x)) => is_const(x),
        Term::Obj(entries) => entries.iter().all(|(k, v)| {
            (const_str(k).is_some() || is_const(k)) && v.as_ref().is_some_and(is_const)
        }),
        Term::Call(name, args) => args.is_empty() && matches!(*name, "null" | "true" | "false"),
        Term::BinOp(a, BinaryOp::Math(_) | BinaryOp::Comma | BinaryOp::Alt, b) => {
            is_const(a) && is_const(b)
        }
        _ => false,
    }
}

/// The best literal of the `select(…)` stages: every changed element passes all of them.
fn literal_of(stages: &[&T<'_>]) -> Option<Literal> {
    stages
        .iter()
        .filter_map(|s| match s {
            Term::Call("select", args) if args.len() == 1 => args.first().and_then(cond_literal),
            _ => None,
        })
        .reduce(better)
}

/// A string beats a number (rarer bytes, no fallback); a longer string beats a shorter one.
fn better(a: Literal, b: Literal) -> Literal {
    match (&a, &b) {
        (Literal::Str(x), Literal::Str(y)) if y.len() > x.len() => b,
        (Literal::Int(_), Literal::Str(_)) => b,
        _ => a,
    }
}

/// `PATH == literal` (either side), or a conjunction of them.
fn cond_literal(t: &T<'_>) -> Option<Literal> {
    match t {
        Term::BinOp(a, BinaryOp::And, b) => match (cond_literal(a), cond_literal(b)) {
            (Some(x), Some(y)) => Some(better(x, y)),
            (x, y) => x.or(y),
        },
        Term::BinOp(a, BinaryOp::Cmp(Cmp::Eq), b) => {
            let (path, lit) = if plain_path(a) { (a, b) } else { (b, a) };
            if !plain_path(path) {
                return None;
            }
            literal(lit)
        }
        _ => None,
    }
}

/// `.`, `.a`, `.a.b`, `.["k"]`, `.[0]`: reads part of the input, computes nothing.
fn plain_path(t: &T<'_>) -> bool {
    match t {
        Term::Id => true,
        Term::Path(base, path) => {
            matches!(**base, Term::Id)
                && path.0.iter().all(|(part, _)| match part {
                    Part::Index(k) => const_str(k).is_some() || matches!(k, Term::Num(_)),
                    Part::Range(..) => false,
                })
        }
        _ => false,
    }
}

fn literal(t: &T<'_>) -> Option<Literal> {
    match t {
        Term::Str(..) => const_str(t)
            .filter(|s| !s.is_empty())
            .map(|s| Literal::Str(s.into_bytes())),
        Term::Num(n) => int_literal(n, false),
        Term::Neg(x) => match &**x {
            Term::Num(n) => int_literal(n, true),
            _ => None,
        },
        _ => None,
    }
}

/// A number literal that is an integer exact as an f64: jq compares numbers as values, so
/// `2530000`, `2.53e6` and `2530000.0` all mean the same.
fn int_literal(n: &str, neg: bool) -> Option<Literal> {
    let v: f64 = n.parse().ok()?;
    let v = if neg { -v } else { v };
    const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    (v.is_finite() && v.fract() == 0.0 && v.abs() < EXACT).then_some(Literal::Int(v as i64))
}

/// The prefilter literal of a per-line mutation (NDJSON): from the `select(…)` stages on its
/// left side (`(select(.id == 5)).x |= f`, `del(select(…))`), so every line it changes holds
/// it. Any other shape gets none — a filter like `select(…) | .x = 1` deletes the lines it
/// does not select, and a prefilter would keep them.
pub fn line_literal(filter: &str) -> Option<Literal> {
    let term = jaq_core::load::parse(filter, |p| p.term())?;
    let mut t = &term;
    while let Term::Def(_, body) = t {
        t = body;
    }
    let lhs = match t {
        Term::BinOp(
            l,
            BinaryOp::Update | BinaryOp::Assign | BinaryOp::UpdateMath(_) | BinaryOp::UpdateAlt,
            _,
        ) => l,
        Term::Call("del", args) if args.len() == 1 => args.first()?,
        _ => return None,
    };
    let mut stages = Vec::new();
    path_stages(lhs, &mut stages);
    literal_of(&stages)
}

/// The stages of a path expression every produced path passes: through `(g).R` and `a | b`,
/// not into `,` / `//` (either side may produce paths alone).
fn path_stages<'a, 's>(t: &'a T<'s>, out: &mut Vec<&'a T<'s>>) {
    match t {
        Term::Path(base, _) => path_stages(base, out),
        Term::BinOp(l, BinaryOp::Pipe(None), r) => {
            path_stages(l, out);
            path_stages(r, out);
        }
        Term::Call("select", _) => out.push(t),
        _ => {}
    }
}

/// The literal of a stream query `select(PATH == literal [and …]) [| rest]`, numbers included
/// (the string-only [`super::prefilter::derive`] stays the first choice).
pub fn stream_literal(filter: &str) -> Option<Literal> {
    if let Some(s) = super::prefilter::derive(filter) {
        return Some(Literal::Str(s));
    }
    let term = jaq_core::load::parse(filter, |p| p.term())?;
    let mut head = &term;
    while let Term::BinOp(l, BinaryOp::Pipe(None), _) = head {
        head = l;
    }
    match head {
        Term::Call("select", args) if args.len() == 1 => args.first().and_then(cond_literal),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn element_wise_shapes_are_recognized() {
        let s = |x: &str| Some(Literal::Str(x.as_bytes().to_vec()));
        let yes: &[(&str, &[&str], Option<Literal>)] = &[
            (".users[] |= f", &["users"], None),
            (".[] |= . + 1", &[], None),
            (".a.b[] |= del(.x)", &["a", "b"], None),
            (r#".["a b"][] |= 1"#, &["a b"], None),
            (r#"."a b"[].x |= 1"#, &["a b"], None),
            (
                "(.users[] | select(.id == 2530000)).score |= 999",
                &["users"],
                Some(Literal::Int(2_530_000)),
            ),
            (
                "(.users[] | select(.id == 2.53e6)).score = 999",
                &["users"],
                Some(Literal::Int(2_530_000)),
            ),
            (
                r#"(.users[] | select(.name == "Ann" and .id == 5)) |= empty"#,
                &["users"],
                s("Ann"),
            ),
            (r#"(.u[] | select("x" == .k) | .v) += 1"#, &["u"], s("x")),
            (".u[].tags[0] = \"t\"", &["u"], None),
            (
                "del(.u[] | select(.id == -7))",
                &["u"],
                Some(Literal::Int(-7)),
            ),
            ("del(.u[].a)", &["u"], None),
            ("def f: . * 2; .u[] |= f", &["u"], None),
            (".u |= map(select(.ok))", &["u"], None),
            (".u |= map_values(. + 1)", &["u"], None),
            (".u[].x //= {\"a\": [1, null, true]}", &["u"], None),
            (".u[] |= select(.id == 5)", &["u"], None),
            ("(.u[] | select(.x == 1.5)) |= 0", &["u"], None),
        ];
        for (f, k, lit) in yes {
            let m = recognize(f).unwrap_or_else(|e| panic!("{f}: {e}"));
            assert_eq!(m.keys, keys(k), "{f}");
            assert_eq!(&m.literal, lit, "{f}");
        }
        let no = [
            ".users |= 1",
            ".users[0] |= 1",
            ".users[1:] |= 1",
            ".a | .u[] |= 1",
            ".u[] |= 1 | .x",
            "(.u[], .v[]) |= 1",
            ".u[].x = .meta.default",
            ".u[].x += $x",
            "\"x\" as $v | .u[] |= $v",
            ".u[] | .x |= 1",
            "del(.u[0])",
            "del(.u)",
            ".u",
            "map(.)",
            "first(.u[]) |= 1",
            ".u[].x = {a}",
        ];
        for f in no {
            assert!(recognize(f).is_err(), "{f}");
        }
    }

    #[test]
    fn line_literals_come_from_the_left_side_only() {
        let s = |x: &str| Some(Literal::Str(x.as_bytes().to_vec()));
        for (f, want) in [
            (
                r#"(select(.i == 2500)).msg |= "found""#,
                Some(Literal::Int(2500)),
            ),
            (r#"(select(.level == "error") | .n) += 1"#, s("error")),
            (r#"del(select(.user == "u7"))"#, s("u7")),
            (r#"(.items[] | select(.k == "abc")).v = 1"#, s("abc")),
            (r#"def f: 1; (select(.a == "xy")).b = f"#, s("xy")),
            // Not changed lines only: none.
            (r#"select(.level == "error") | .n = 1"#, None),
            (r#"select(.level == "error")"#, None),
            (r#"(select(.a == "x"), .b) |= 1"#, None),
            (r#"(select(.a == "x") // .b) |= 1"#, None),
            (r#"if .a == "x" then .b = 1 else . end"#, None),
            (r#".b = 1"#, None),
        ] {
            assert_eq!(line_literal(f), want, "{f}");
        }
    }

    #[test]
    fn stream_literals_include_integers() {
        assert_eq!(
            stream_literal(r#"select(.k == "x") | .a"#),
            Some(Literal::Str(b"x".to_vec()))
        );
        assert_eq!(
            stream_literal("select(.id == 2530000) | .ts"),
            Some(Literal::Int(2_530_000))
        );
        assert_eq!(
            stream_literal("select(.id == 25e5 and .ok) | .a | .b"),
            Some(Literal::Int(2_500_000))
        );
        for f in [
            "select(.id == 1.5)",
            "select(.id == 9007199254740992)",
            "select(.id == 1) , 2",
            "select(.id == 1) // 2",
            "select(.id != 1)",
            "select(.id == 1 or .x == 2)",
            "select((.id + 1) == 2)",
            "select(.id == 1) as $x | $x",
            "select(.id == 1)?",
        ] {
            assert_eq!(stream_literal(f), None, "{f}");
        }
    }
}
