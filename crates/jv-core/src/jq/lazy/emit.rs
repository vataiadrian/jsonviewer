//! The result of a lazy run → edits of the top-level value ([`Edit`] paths relative to it).
//!
//! - A node that is still the original container: its patch is walked. Object members:
//!   changed → recursively, deleted → `Delete`, added → one `Insert` / `InsertMany` at the end.
//!   Array slots: deleted → `Delete`, one value → recursively, several → `ReplaceMany`; values
//!   around an unchanged original become insertions before / after it, merged with a
//!   neighbouring slot's edit when they would start at the same place (one op per start).
//! - A small original value and a plain result: the element engine's structural diff.
//! - Anything else replaces the original as a whole: plain values written in its layout, an
//!   untouched node elsewhere in the document copied byte for byte (at most `MAX_DRAFT`).

use super::Ctx;
use super::lv::{Lv, Node, Patch, child_info, child_lv, materialize, same};
use crate::edit::ops::{MAX_BATCH, MAX_BATCH_BYTES, MAX_DRAFT};
use crate::jq::elementwise::{self, Edit};
use crate::jq::layout::HEAD;
use crate::jq::{val, write};
use crate::nav::ChildInfo;
use jaq_json::Val;
use std::collections::BTreeMap;

pub(super) fn edits(ctx: &Ctx, top: &ChildInfo, new: &Lv) -> Result<Vec<Edit>, String> {
    if let Lv::N(n) = new
        && !(top.big.is_some() && n.start == top.value)
    {
        return Err(
            "the result is not the document with changes but a part of it — use Transformed \
             export… to write it to a new file"
                .into(),
        );
    }
    let head = ctx.src.read_range(0, ctx.src.len().min(HEAD)).into_owned();
    let mut e = Em {
        ctx,
        head,
        out: Vec::new(),
        text: 0,
    };
    e.value(top, new, &mut Vec::new())?;
    Ok(e.out)
}

enum Slot {
    Delete,
    One(Lv),
    Many(Vec<Lv>),
}

struct Em<'c> {
    ctx: &'c Ctx,
    head: Vec<u8>,
    out: Vec<Edit>,
    text: usize,
}

fn text_len(e: &Edit) -> usize {
    match e {
        Edit::Replace { text, .. } | Edit::Insert { text, .. } => text.len(),
        Edit::ReplaceMany { texts, .. } => texts.iter().map(String::len).sum(),
        Edit::InsertMany { items, .. } => items
            .iter()
            .map(|(k, v)| k.as_ref().map_or(0, String::len) + v.len())
            .sum(),
        Edit::Delete { .. } => 0,
    }
}

impl Em<'_> {
    fn push(&mut self, e: Edit) -> Result<(), String> {
        if self.out.len() >= MAX_BATCH {
            return Err(super::too_many());
        }
        self.text += text_len(&e);
        if self.text > MAX_BATCH_BYTES {
            return Err(format!(
                "the changes add more than {} MiB of text — use Transformed export… to write \
                 the result to a new file",
                MAX_BATCH_BYTES >> 20
            ));
        }
        self.out.push(e);
        Ok(())
    }

    /// The bytes before `at` on its line.
    fn prefix(&self, at: u64) -> Vec<u8> {
        let before = self.ctx.src.read_range(at.saturating_sub(HEAD), at);
        match memchr::memrchr(b'\n', &before) {
            Some(i) => before.get(i + 1..).unwrap_or(&[]).to_vec(),
            None => before.into_owned(),
        }
    }

    /// The first bytes of the value of `info` and the bytes before it on its line.
    fn like(&self, info: &ChildInfo) -> (Vec<u8>, Vec<u8>) {
        let end = self.ctx.doc().value_end(info);
        let b = self
            .ctx
            .src
            .read_range(info.value, end.min(info.value + HEAD))
            .into_owned();
        (b, self.prefix(info.value))
    }

    /// The layout source for a new child of `n` at `at`: that child, else the last one, else
    /// the container.
    fn like_child(&self, n: &Node, at: u64) -> Result<(Vec<u8>, Vec<u8>), String> {
        if n.count == 0 {
            let b = self
                .ctx
                .src
                .read_range(n.start, n.end.min(n.start + HEAD))
                .into_owned();
            return Ok((b, self.prefix(n.start)));
        }
        let info = child_info(self.ctx, n.idx, at.min(n.count - 1))?;
        Ok(self.like(&info))
    }

    /// `new` as text laid out like `like`.
    fn text(&self, new: &Lv, like: &[u8], prefix: &[u8]) -> Result<String, String> {
        match new {
            Lv::N(n) if n.is_plain() => {
                let span = n.end.saturating_sub(n.start);
                if span > MAX_DRAFT as u64 {
                    return Err(format!(
                        "the result moves a part of {} MiB within the document; at most {} MiB \
                         can be copied — use Transformed export… to write a new file",
                        span >> 20,
                        MAX_DRAFT >> 20
                    ));
                }
                Ok(String::from_utf8_lossy(&self.ctx.src.read_range(n.start, n.end)).into_owned())
            }
            _ => {
                let v = materialize(new.clone())?;
                elementwise::text_like(&v, like, prefix, &self.head)
            }
        }
    }

    fn value(&mut self, orig: &ChildInfo, new: &Lv, path: &mut Vec<u64>) -> Result<(), String> {
        let big = orig.big.is_some() && orig.kind.is_container();
        if let Lv::N(n) = new
            && big
            && n.start == orig.value
        {
            return self.patch(n, path);
        }
        let end = self.ctx.doc().value_end(orig);
        // A plain result over a big original within the limit is diffed too (it may well be
        // equal: `to_entries | from_entries`).
        if !big || (matches!(new, Lv::V(_)) && end.saturating_sub(orig.value) <= self.ctx.limit) {
            let b = self.ctx.src.read_range(orig.value, end).into_owned();
            let prefix = self.prefix(orig.value);
            if let Lv::V(v) = new {
                let ov = val::parse(&b, self.ctx.depth)
                    .map_err(|e| format!("not valid JSON at byte {}: {}", orig.value, e.msg))?;
                if val::identical(&ov, v) {
                    return Ok(());
                }
                for e in elementwise::diff_value(&b, &ov, v, &prefix, &self.head)? {
                    self.push(e.under(path))?;
                }
                return Ok(());
            }
            let text = self.text(new, &b, &prefix)?;
            return self.push(Edit::Replace {
                path: path.clone(),
                text,
            });
        }
        let (b, prefix) = self.like(orig);
        let text = self.text(new, &b, &prefix)?;
        self.push(Edit::Replace {
            path: path.clone(),
            text,
        })
    }

    fn insert(
        &mut self,
        parent: &[u64],
        at: u64,
        mut items: Vec<(Option<String>, String)>,
    ) -> Result<(), String> {
        match items.len() {
            0 => Ok(()),
            1 => {
                let (key, text) = items.pop().unwrap_or_default();
                self.push(Edit::Insert {
                    parent: parent.to_vec(),
                    at,
                    key,
                    text,
                })
            }
            _ => self.push(Edit::InsertMany {
                parent: parent.to_vec(),
                at,
                items,
            }),
        }
    }

    fn patch(&mut self, n: &Node, path: &mut Vec<u64>) -> Result<(), String> {
        match &n.patch {
            Patch::None => Ok(()),
            Patch::Obj { set, added } => {
                for (&ord, v) in set {
                    path.push(ord);
                    match v {
                        None => self.push(Edit::Delete { path: path.clone() })?,
                        Some(v) => {
                            let info = child_info(self.ctx, n.idx, ord)?;
                            self.value(&info, v, path)?;
                        }
                    }
                    path.pop();
                }
                if !added.is_empty() {
                    let (like, prefix) = self.like_child(n, n.count)?;
                    let mut items = Vec::with_capacity(added.len());
                    for (k, v) in added {
                        // As the writer does: a non-string key (jaq allows them) → its JSON text.
                        let key = match k {
                            Val::TStr(b) | Val::BStr(b) => String::from_utf8_lossy(b).into_owned(),
                            other => {
                                let mut t = Vec::new();
                                write::write(other, write::Style::COMPACT, usize::MAX, &mut t);
                                String::from_utf8_lossy(&t).into_owned()
                            }
                        };
                        items.push((Some(key), self.text(v, &like, &prefix)?));
                    }
                    self.insert(path, n.count, items)?;
                }
                Ok(())
            }
            Patch::Arr { edits, tail } => self.arr(n, edits, tail, path),
        }
    }

    fn arr(
        &mut self,
        n: &Node,
        edits: &BTreeMap<u64, Vec<Lv>>,
        tail: &[Lv],
        path: &mut Vec<u64>,
    ) -> Result<(), String> {
        let mut slots: BTreeMap<u64, Slot> = BTreeMap::new();
        let mut gaps: BTreeMap<u64, Vec<Lv>> = BTreeMap::new();
        for (&ord, vs) in edits {
            let orig = child_lv(self.ctx, &child_info(self.ctx, n.idx, ord)?)?;
            let keep = vs.iter().position(|v| same(v, &orig));
            match (vs.as_slice(), keep) {
                ([], _) => {
                    slots.insert(ord, Slot::Delete);
                }
                ([_], Some(_)) => {}
                ([one], None) => {
                    slots.insert(ord, Slot::One(one.clone()));
                }
                (_, Some(p)) => {
                    gaps.entry(ord)
                        .or_default()
                        .extend(vs.iter().take(p).cloned());
                    gaps.entry(ord + 1)
                        .or_default()
                        .extend(vs.iter().skip(p + 1).cloned());
                }
                (_, None) => {
                    slots.insert(ord, Slot::Many(vs.clone()));
                }
            }
        }
        if !tail.is_empty() {
            gaps.entry(n.count)
                .or_default()
                .extend(tail.iter().cloned());
        }
        gaps.retain(|_, v| !v.is_empty());
        // One op per start: an insertion before an edited slot joins its replacement.
        let at_slots: Vec<u64> = gaps
            .keys()
            .copied()
            .filter(|g| slots.contains_key(g))
            .collect();
        for g in at_slots {
            let mut all = gaps.remove(&g).unwrap_or_default();
            match slots.remove(&g) {
                Some(Slot::One(v)) => all.push(v),
                Some(Slot::Many(vs)) => all.extend(vs),
                Some(Slot::Delete) | None => {}
            }
            let slot = match all.len() {
                0 => Slot::Delete,
                1 => Slot::One(all.pop().unwrap_or(Lv::V(Val::Null))),
                _ => Slot::Many(all),
            };
            slots.insert(g, slot);
        }
        let mut at: Vec<u64> = slots.keys().chain(gaps.keys()).copied().collect();
        at.sort_unstable();
        at.dedup();
        for p in at {
            if let Some(items) = gaps.get(&p) {
                let (like, prefix) = self.like_child(n, p)?;
                let mut texts = Vec::with_capacity(items.len());
                for v in items {
                    texts.push((None, self.text(v, &like, &prefix)?));
                }
                self.insert(path, p, texts)?;
            }
            if let Some(slot) = slots.get(&p) {
                path.push(p);
                match slot {
                    Slot::Delete => self.push(Edit::Delete { path: path.clone() })?,
                    Slot::One(v) => {
                        let info = child_info(self.ctx, n.idx, p)?;
                        self.value(&info, v, path)?;
                    }
                    Slot::Many(vs) => {
                        let info = child_info(self.ctx, n.idx, p)?;
                        let (like, prefix) = self.like(&info);
                        let texts = vs
                            .iter()
                            .map(|v| self.text(v, &like, &prefix))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.push(Edit::ReplaceMany {
                            path: path.clone(),
                            texts,
                        })?;
                    }
                }
                path.pop();
            }
        }
        Ok(())
    }
}
