use std::ops::ControlFlow;

use crate::node::{Kind, Node, for_each_bit, live};
use crate::{RTree, Rect};

impl<T, const M: usize> RTree<T, M> {
    /// Calls `f` for every item whose rectangle intersects `query` (boundaries included), in
    /// index order. Return `ControlFlow::Break(())` from `f` to stop early.
    ///
    /// Subtrees whose bounding rectangle lies entirely inside `query` are reported without
    /// testing their entries.
    pub fn search<'a, F>(&'a self, query: &Rect, mut f: F) -> ControlFlow<()>
    where
        F: FnMut(&Rect, &'a T) -> ControlFlow<()>,
    {
        if self.len == 0 {
            return ControlFlow::Continue(());
        }
        search_rec(&self.root, query, &mut f)
    }

    /// Items whose rectangle intersects `query`.
    pub fn search_vec(&self, query: &Rect) -> Vec<&T> {
        let mut out = Vec::new();
        let _ = self.search(query, |_, t| {
            out.push(t);
            ControlFlow::Continue(())
        });
        out
    }

    /// Number of items whose rectangle intersects `query`.
    pub fn count(&self, query: &Rect) -> usize {
        let mut n = 0;
        let _ = self.search(query, |_, _| {
            n += 1;
            ControlFlow::Continue(())
        });
        n
    }

    /// All items in index order.
    pub fn iter(&self) -> Iter<'_, T, M> {
        Iter { stack: vec![&*self.root], leaf: None, pos: 0 }
    }
}

fn search_rec<'a, T, F, const M: usize>(node: &'a Node<T, M>, q: &Rect, f: &mut F) -> ControlFlow<()>
where
    F: FnMut(&Rect, &'a T) -> ControlFlow<()>,
{
    let hits = node.rects.intersecting(q) & live(node.len());
    match &node.kind {
        Kind::Leaf(es) => for_each_bit(hits, |i| f(&node.rects.get(i), &es[i])),
        Kind::Branch(cs) => {
            let inside = node.rects.inside(q) & hits;
            for_each_bit(hits, |i| if (inside >> i) & 1 == 1 { visit_all(&cs[i], f) } else { search_rec(&cs[i], q, f) })
        }
    }
}

fn visit_all<'a, T, F, const M: usize>(node: &'a Node<T, M>, f: &mut F) -> ControlFlow<()>
where
    F: FnMut(&Rect, &'a T) -> ControlFlow<()>,
{
    match &node.kind {
        Kind::Leaf(es) => {
            for (i, e) in es.iter().enumerate() {
                f(&node.rects.get(i), e)?;
            }
        }
        Kind::Branch(cs) => {
            for c in cs {
                visit_all(c, f)?;
            }
        }
    }
    ControlFlow::Continue(())
}

/// Iterator over every `(rect, item)` in a tree.
#[derive(Debug)]
pub struct Iter<'a, T, const M: usize = { crate::DEFAULT_FANOUT }> {
    stack: Vec<&'a Node<T, M>>,
    /// The leaf being emitted and the next entry in it.
    leaf: Option<&'a Node<T, M>>,
    pos: usize,
}

impl<'a, T, const M: usize> Iterator for Iter<'a, T, M> {
    type Item = (Rect, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(n) = self.leaf {
                if let Kind::Leaf(es) = &n.kind
                    && let Some(e) = es.get(self.pos)
                {
                    let r = n.rects.get(self.pos);
                    self.pos += 1;
                    return Some((r, e));
                }
                self.leaf = None;
            }
            let n = self.stack.pop()?;
            match &n.kind {
                Kind::Leaf(_) => {
                    self.leaf = Some(n);
                    self.pos = 0;
                }
                Kind::Branch(cs) => self.stack.extend(cs.iter().map(|c| &**c)),
            }
        }
    }
}
