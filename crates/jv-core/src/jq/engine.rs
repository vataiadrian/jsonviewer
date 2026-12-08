//! Compiling and running a jq filter with jaq.
//!
//! - Full `jaq-std` (regex, time, math, formats) **without `env`**; no `$ENV` binding; the
//!   default `Loader` refuses `import` / `include` (no file access); no `input` / `inputs`.
//! - Never `unwrap_valr` (it calls `process::exit` on `halt`): exceptions go through
//!   `Exn::get_err` / `get_halt`.
//! - The caller's thread needs a big stack, and should be in the `--jq-worker` process:
//!   `def f: [f]; f` overflows any stack (`docs/JQ-RESEARCH.md` §5).

use jaq_core::compile::Filter;
use jaq_core::load::{Arena, File, Loader};
use jaq_core::native::Fun;
use jaq_core::{Compiler, Ctx, Native, Vars, data};
use jaq_json::Val;

type D<V> = data::JustLut<V>;

/// Native filters left out: `env` would expose the environment to query output and exports.
const DENIED: &[&str] = &["env"];

/// A value type jaq runs on: `Val`, or the lazy document value ([`super::lazy::Lv`]).
pub trait Value: jaq_std::ValT + 'static {
    /// The natives of `jaq-json` for this type (`length`, `has`, `tojson`, …).
    fn natives() -> Vec<Fun<D<Self>>>;

    /// The text of an uncaught error.
    fn error_text(e: jaq_core::Error<Self>) -> String {
        e.to_string()
    }
}

impl Value for Val {
    fn natives() -> Vec<Fun<D<Self>>> {
        jaq_json::funs().collect()
    }
}

pub struct Engine<V: Value> {
    filter: Filter<Native<D<V>>>,
}

/// The engine on plain values.
pub type Program = Engine<Val>;

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEnd {
    /// All outputs produced.
    Finished,
    /// `halt` / `halt(n)`: outputs so far are valid, the program stops.
    Halted(i32),
    /// Uncaught error: outputs so far are valid, the program stops (as jq does per input).
    Error(String),
    /// The output callback asked to stop.
    Stopped,
}

/// Byte offset of `part` inside `code`, if it is a slice of it.
fn pos(code: &str, part: &str) -> Option<usize> {
    let (c, p) = (code.as_ptr() as usize, part.as_ptr() as usize);
    (p >= c && p <= c + code.len()).then(|| p - c)
}

fn at(code: &str, part: &str) -> String {
    match pos(code, part) {
        Some(i) => {
            let near: String = part.chars().take(24).collect();
            if near.is_empty() {
                format!("at the end (byte {i})")
            } else {
                format!("at byte {i}, near `{near}`")
            }
        }
        None => String::new(),
    }
}

fn load_error(code: &str, e: jaq_core::load::Error<&str>) -> Vec<String> {
    use jaq_core::load::Error;
    match e {
        Error::Io(v) => v
            .into_iter()
            .map(|(path, msg)| format!("cannot load module `{path}`: {msg}"))
            .collect(),
        Error::Lex(v) => v
            .into_iter()
            .map(|(expect, found)| format!("expected {} {}", expect.as_str(), at(code, found)))
            .collect(),
        Error::Parse(v) => v
            .into_iter()
            .map(|(expect, found)| match expect.as_str() {
                // The parser finished a complete filter and found more.
                "nothing" => format!("unexpected input {}", at(code, found)),
                e => format!("expected {e} {}", at(code, found)),
            })
            .collect(),
    }
}

fn undefined(name: &str, u: &jaq_core::compile::Undefined) -> String {
    use jaq_core::compile::Undefined;
    let what = match u {
        Undefined::Filter(arity) => format!("filter `{name}/{arity}`"),
        Undefined::Var => format!("variable `{name}`"),
        other => format!("{} `{name}`", other.as_str()),
    };
    format!("undefined {what}")
}

/// One line per undefined name: its first use, and how many more there are (a name used three
/// times is one mistake, not three).
fn undefined_errors<'a>(
    code: &str,
    all: impl Iterator<Item = (&'a str, jaq_core::compile::Undefined)>,
) -> String {
    let mut seen: Vec<(String, &str, usize)> = Vec::new();
    for (name, u) in all {
        let what = undefined(name, &u);
        match seen.iter_mut().find(|(w, ..)| *w == what) {
            Some((.., more)) => *more += 1,
            None => seen.push((what, name, 0)),
        }
    }
    seen.into_iter()
        .map(|(what, name, more)| match more {
            0 => format!("{what} {}", at(code, name)),
            n => format!(
                "{what} {} (and {n} more use{})",
                at(code, name),
                if n == 1 { "" } else { "s" }
            ),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl<V: Value> Engine<V> {
    /// Compiles `code`; the error lists every problem, one per line.
    pub fn compile(code: &str) -> Result<Self, String> {
        let defs = jaq_core::defs()
            .chain(jaq_std::defs())
            .chain(jaq_json::defs());
        let funs = jaq_core::funs::<D<V>>()
            .chain(jaq_std::funs::<D<V>>().filter(|f| !DENIED.contains(&f.0)))
            .chain(V::natives());
        let arena = Arena::default();
        let modules = Loader::new(defs)
            .load(&arena, File { code, path: () })
            .map_err(|errs| {
                errs.into_iter()
                    .flat_map(|(_, e)| load_error(code, e))
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
        // `import "f" as $x` (data import) is not read by the loader: the compiler expects the
        // caller to supply `$x`. Refuse it like module imports (no file access).
        jaq_core::load::import(&modules, |_| Err("data imports are not supported".into()))
            .map_err(|errs| {
                errs.into_iter()
                    .flat_map(|(_, e)| load_error(code, e))
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
        let filter = Compiler::default()
            .with_funs(funs)
            .compile(modules)
            .map_err(|errs| undefined_errors(code, errs.into_iter().flat_map(|(_, v)| v)))?;
        Ok(Self { filter })
    }

    /// Runs the filter on `input`; `each` gets every output and returns `false` to stop.
    pub fn run(&self, input: V, mut each: impl FnMut(V) -> bool) -> RunEnd {
        let ctx = Ctx::<D<V>>::new(&self.filter.lut, Vars::new([]));
        for r in self.filter.id.run((ctx, input)) {
            match r {
                Ok(v) => {
                    if !each(v) {
                        return RunEnd::Stopped;
                    }
                }
                Err(exn) => {
                    return match exn.get_err() {
                        Ok(e) => RunEnd::Error(V::error_text(e)),
                        Err(exn) => match exn.get_halt() {
                            Ok(code) => RunEnd::Halted(code),
                            Err(_) => RunEnd::Error("unexpected control flow (break?)".into()),
                        },
                    };
                }
            }
        }
        RunEnd::Finished
    }
}
