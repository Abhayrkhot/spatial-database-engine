use std::ops::ControlFlow;

use crate::node::{Entry, Node};
use crate::{RTree, Rect};

impl<T, const M: usize> RTree<T, M> {
    /// Calls `f` for every item whose rectangle intersects `query` (boundaries included), in
    /// index order. Return `ControlFlow::Break(())` from `f` to stop early.
    ///
    /// Subtrees whose bounding rectangle lies entirely inside `query` are reported without
    /// testing their entries.
    pub fn search<'a, F>(&'a self, query: &Rect, mut f: F) -> ControlFlow<()>
    where
        F: FnMut(&'a Rect, &'a T) -> ControlFlow<()>,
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
        Iter { stack: vec![&*self.root], leaf: [].iter() }
    }
}

fn search_rec<'a, T, F, const M: usize>(node: &'a Node<T, M>, q: &Rect, f: &mut F) -> ControlFlow<()>
where
    F: FnMut(&'a Rect, &'a T) -> ControlFlow<()>,
{
    match node {
        Node::Leaf(es) => {
            for e in es {
                if e.rect.intersects(q) {
                    f(&e.rect, &e.item)?;
                }
            }
        }
        Node::Branch(cs) => {
            for c in cs {
                if c.rect.intersects(q) {
                    if q.contains(&c.rect) {
                        visit_all(&c.node, f)?;
                    } else {
                        search_rec(&c.node, q, f)?;
                    }
                }
            }
        }
    }
    ControlFlow::Continue(())
}

fn visit_all<'a, T, F, const M: usize>(node: &'a Node<T, M>, f: &mut F) -> ControlFlow<()>
where
    F: FnMut(&'a Rect, &'a T) -> ControlFlow<()>,
{
    match node {
        Node::Leaf(es) => {
            for e in es {
                f(&e.rect, &e.item)?;
            }
        }
        Node::Branch(cs) => {
            for c in cs {
                visit_all(&c.node, f)?;
            }
        }
    }
    ControlFlow::Continue(())
}

/// Iterator over every `(rect, item)` in a tree.
#[derive(Debug)]
pub struct Iter<'a, T, const M: usize = { crate::DEFAULT_FANOUT }> {
    stack: Vec<&'a Node<T, M>>,
    leaf: std::slice::Iter<'a, Entry<T>>,
}

impl<'a, T, const M: usize> Iterator for Iter<'a, T, M> {
    type Item = (&'a Rect, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(e) = self.leaf.next() {
                return Some((&e.rect, &e.item));
            }
            match self.stack.pop()? {
                Node::Leaf(es) => self.leaf = es.iter(),
                Node::Branch(cs) => self.stack.extend(cs.iter().map(|c| &*c.node)),
            }
        }
    }
}
