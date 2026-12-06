//! The 8 natives of `jaq-json` (`length`, `has`, `contains`, `tojson`, `fromjson`, `indices`,
//! `bsearch`, `tobytes`) for [`Lv`], with the same names, so `jaq_json::defs()` (`in`, `inside`,
//! `index`, `rindex`, `tonumber`, `@json`, …) works unchanged.
//!
//! `length` and `has` stay lazy on a big container; the others materialize it within the
//! limit ([`super::Budget`]) or fail cleanly.

use super::lv::{Error, Lv, ValR, has_node, materialize};
use jaq_core::native::{Filter, Fun, bome, run, unary, v};
use jaq_core::{DataT, Exn, RunPtr, ValT as _};
use jaq_json::{Num, Val};

fn err(msg: impl ToString) -> Error {
    Error::str(msg)
}

fn mat(lv: Lv) -> Result<Val, Error> {
    materialize(lv).map_err(err)
}

/// Start offsets of the characters of `b` (invalid UTF-8: one per maximal invalid sequence,
/// as `bstr` counts them).
fn char_starts(b: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut at = 0;
    for chunk in b.utf8_chunks() {
        out.extend(chunk.valid().char_indices().map(|(i, _)| at + i));
        at += chunk.valid().len();
        if !chunk.invalid().is_empty() {
            out.push(at);
            at += chunk.invalid().len();
        }
    }
    out
}

fn length(v: &Lv) -> ValR {
    let v = match v {
        Lv::N(n) => return Ok(Lv::from(usize::try_from(n.len()).unwrap_or(usize::MAX))),
        Lv::V(v) => v,
    };
    Ok(Lv::V(match v {
        Val::Null => Val::from(0usize),
        Val::Num(n) => {
            let n = match n {
                Num::Dec(s) => Num::from_dec_str(s),
                n => n.clone(),
            };
            let x = Val::Num(n);
            if x < Val::from(0isize) {
                (-x).map_err(|e| err(e.to_string()))?
            } else {
                x
            }
        }
        Val::TStr(s) => Val::from(char_starts(s).len()),
        Val::BStr(b) => Val::from(b.len()),
        Val::Arr(a) => Val::from(a.len()),
        Val::Obj(o) => Val::from(o.len()),
        Val::Bool(_) => return Err(err(format!("{v} has no length"))),
    }))
}

/// `has(k)`: whether `.[k]` is defined (jaq's `index_opt`).
fn has(v: Lv, k: Lv) -> ValR {
    let k = mat(k)?;
    if let Lv::N(n) = &v {
        return has_node(n, &k).map(Lv::from);
    }
    let Lv::V(v) = v else { unreachable!() };
    let abs = |i: &Val, len: usize| match i {
        Val::Num(n @ (Num::Int(_) | Num::BigInt(_))) => n
            .as_isize()
            .and_then(|i| {
                if i >= 0 {
                    Some(i as usize)
                } else {
                    len.checked_sub(i.unsigned_abs())
                }
            })
            .is_some_and(|i| i < len),
        _ => false,
    };
    let int = |i: &Val| matches!(i, Val::Num(Num::Int(_) | Num::BigInt(_)));
    let r = match (&v, &k) {
        (Val::Null, _) => false,
        (Val::BStr(b), i) if int(i) => abs(i, b.len()),
        (Val::Arr(a), i) if int(i) => abs(i, a.len()),
        (Val::Arr(_), Val::Arr(_)) => true,
        (Val::Obj(o), i) => o.contains_key(i),
        (Val::BStr(_) | Val::TStr(_) | Val::Arr(_), Val::Obj(_)) => {
            return v
                .clone()
                .index(&k)
                .map(|_| Lv::from(true))
                .map_err(|e| Error::new(Lv::V(e.into_val())));
        }
        _ => return Err(Error::index(Lv::V(v), Lv::V(k))),
    };
    Ok(Lv::from(r))
}

fn contains(l: &Val, r: &Val) -> bool {
    match (l, r) {
        (Val::BStr(a), Val::BStr(b)) | (Val::TStr(a), Val::TStr(b)) => {
            memchr::memmem::find(a, b).is_some()
        }
        (Val::Arr(a), Val::Arr(b)) => b.iter().all(|r| a.iter().any(|l| contains(l, r))),
        (Val::Obj(a), Val::Obj(b)) => b
            .iter()
            .all(|(k, r)| a.get(k).is_some_and(|l| contains(l, r))),
        _ => l == r,
    }
}

fn windows_eq(x: &[Val], y: &[Val]) -> Vec<usize> {
    x.windows(y.len())
        .enumerate()
        .filter_map(|(i, w)| (w == y).then_some(i))
        .collect()
}

fn indices(x: &Val, y: &Val) -> Result<Vec<usize>, Error> {
    Ok(match (x, y) {
        (Val::BStr(_), Val::BStr(y)) | (Val::TStr(_), Val::TStr(y)) if y.is_empty() => Vec::new(),
        (Val::TStr(x), Val::TStr(y)) => char_starts(x)
            .into_iter()
            .enumerate()
            .filter_map(|(c, i)| (x.get(i..i + y.len()) == Some(&y[..])).then_some(c))
            .collect(),
        (Val::BStr(x), Val::BStr(y)) => x
            .windows(y.len())
            .enumerate()
            .filter_map(|(i, w)| (w == &y[..]).then_some(i))
            .collect(),
        (Val::Arr(_), Val::Arr(y)) if y.is_empty() => Vec::new(),
        (Val::Arr(x), Val::Arr(y)) => windows_eq(x, y),
        (Val::Arr(x), y) => x
            .iter()
            .enumerate()
            .filter_map(|(i, x)| (x == y).then_some(i))
            .collect(),
        (x, y) => return Err(Error::index(Lv::V(x.clone()), Lv::V(y.clone()))),
    })
}

fn to_bytes(v: &Val, out: &mut Vec<u8>) -> bool {
    match v {
        Val::Num(n) => match n.as_isize().and_then(|i| u8::try_from(i).ok()) {
            Some(u) => {
                out.push(u);
                true
            }
            None => false,
        },
        Val::BStr(b) | Val::TStr(b) => {
            out.extend_from_slice(b);
            true
        }
        Val::Arr(a) => a.iter().all(|x| to_bytes(x, out)),
        _ => false,
    }
}

fn tojson(v: &Val) -> ValR {
    let mut out = Vec::new();
    jaq_json::write::write(&mut out, &jaq_json::write::Pp::default(), 0, v)
        .map_err(|e| err(e.to_string()))?;
    Ok(Lv::V(Val::utf8_str(out)))
}

fn fromjson(v: Lv) -> Vec<ValR> {
    let bytes = match &v {
        Lv::V(Val::TStr(b)) => b.to_vec(),
        _ => return vec![Err(Error::typ(v, "string"))],
    };
    let mut out = Vec::new();
    for r in jaq_json::read::parse_many(&bytes) {
        match r {
            Ok(x) => out.push(Ok(Lv::V(x))),
            Err(e) => {
                out.push(Err(err(format!("cannot parse {v} as JSON: {e}"))));
                break;
            }
        }
    }
    out
}

/// The natives, for the program's function list.
pub fn funs<D: for<'a> DataT<V<'a> = Lv>>() -> impl Iterator<Item = Fun<D>> {
    base::<D>().into_vec().into_iter().map(run::<D>)
}

fn base<D: for<'a> DataT<V<'a> = Lv>>() -> Box<[Filter<RunPtr<D>>]> {
    Box::new([
        ("fromjson", v(0), |cv| {
            Box::new(fromjson(cv.1).into_iter().map(|r| r.map_err(Exn::from)))
        }),
        ("tojson", v(0), |cv| {
            bome(mat(cv.1).and_then(|v| tojson(&v)))
        }),
        ("tobytes", v(0), |cv| {
            bome(mat(cv.1).and_then(|v| {
                let mut out = Vec::new();
                if to_bytes(&v, &mut out) {
                    Ok(Lv::V(Val::byte_str(out)))
                } else {
                    Err(err(format!("cannot convert {v} to bytes")))
                }
            }))
        }),
        ("length", v(0), |cv| bome(length(&cv.1))),
        ("contains", v(1), |cv| {
            unary(cv, |x, y| {
                let (x, y) = (mat(x)?, mat(y)?);
                Ok(Lv::from(contains(&x, &y)))
            })
        }),
        ("has", v(1), |cv| unary(cv, has)),
        ("indices", v(1), |cv| {
            unary(cv, |x, y| {
                let (x, y) = (mat(x)?, mat(y)?);
                let ix = indices(&x, &y)?;
                Ok(Lv::V(
                    ix.into_iter().map(|i| Val::from(i as isize)).collect(),
                ))
            })
        }),
        ("bsearch", v(1), |cv| {
            unary(cv, |a, x| {
                let (a, x) = (mat(a)?, mat(x)?);
                match &a {
                    Val::Arr(arr) => {
                        let i = arr
                            .binary_search(&x)
                            .map_or_else(|i| -1 - i as isize, |i| i as isize);
                        Ok(Lv::from(i))
                    }
                    _ => Err(Error::typ(Lv::V(a), "array")),
                }
            })
        }),
    ])
}
