use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::Rect;

/// A leaf entry: the stored rectangle and its payload.
#[derive(Clone, Debug)]
pub(crate) struct Entry<T> {
    pub(crate) rect: Rect,
    pub(crate) item: T,
}

/// A branch entry: the exact bounding rectangle of a subtree and a shared pointer to it.
///
/// Subtrees are shared between tree versions. A writer copies a node only when it is shared
/// (`Arc::make_mut`), so a mutation copies the root-to-leaf path it touches and nothing else.
#[derive(Debug)]
pub(crate) struct Child<T, const M: usize> {
    pub(crate) rect: Rect,
    pub(crate) node: Arc<Node<T, M>>,
}

impl<T, const M: usize> Clone for Child<T, M> {
    fn clone(&self) -> Self {
        Child { rect: self.rect, node: Arc::clone(&self.node) }
    }
}

/// A node stores its entries inline, inside the `Arc` allocation: visiting a node costs one
/// pointer dereference, not two as with a `Vec` behind the `Arc`.
#[derive(Clone, Debug)]
pub(crate) enum Node<T, const M: usize> {
    Leaf(ArrayVec<Entry<T>, M>),
    Branch(ArrayVec<Child<T, M>, M>),
}

impl<T, const M: usize> Node<T, M> {
    pub(crate) fn empty_leaf() -> Self {
        Node::Leaf(ArrayVec::new())
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Node::Leaf(es) => es.len(),
            Node::Branch(cs) => cs.len(),
        }
    }

    /// Exact bounding rectangle of the node's entries.
    pub(crate) fn rect(&self) -> Rect {
        match self {
            Node::Leaf(es) => es.iter().fold(Rect::EMPTY, |acc, e| acc.union(&e.rect)),
            Node::Branch(cs) => cs.iter().fold(Rect::EMPTY, |acc, c| acc.union(&c.rect)),
        }
    }
}

/// Something that can be placed into a node at a given level: an item at level 0, or a whole
/// subtree one level above the subtree's root (used when condensing after a removal).
pub(crate) enum Payload<T, const M: usize> {
    Item(Entry<T>),
    Subtree(Child<T, M>),
}

impl<T, const M: usize> Payload<T, M> {
    #[inline]
    pub(crate) fn rect(&self) -> Rect {
        match self {
            Payload::Item(e) => e.rect,
            Payload::Subtree(c) => c.rect,
        }
    }
}
