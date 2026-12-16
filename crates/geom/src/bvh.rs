//! A flat bounding volume hierarchy over object boxes, for culling and hit candidates.
//!
//! [`FlatBvh`] holds one box per item, indexed by the item's position in the list it was built
//! from (paint order, for the members of a layer). Its nodes sit in one array in depth-first order,
//! each with the index just past its subtree, so a query walks it without a stack or recursion.
//! A query returns every item whose box meets the query box, edges included, in ascending order.
//! Callers keep their exact tests: the index only rules items out.
//!
//! An item without a box, or with a coordinate that is not finite, can't be ruled out by where it
//! is. Every query returns it, as a linear scan that keeps unmeasured items would.
//!
//! [`KeyedBvh`] keeps one index for a key, such as a document revision, and builds it again when
//! the key changes.

use crate::Rect;

/// The most items a leaf holds. Larger leaves make the hierarchy shallower and its queries test
/// more boxes one by one.
const LEAF_SIZE: usize = 8;

/// One node of a [`FlatBvh`]: the box round its items, where its items start in the leaf order,
/// how many it holds when it is a leaf (zero for an inner node, whose first child follows it),
/// and the index just past its subtree.
#[derive(Clone, Copy, Debug)]
struct BvhNode {
    bounds: Rect,
    start: usize,
    count: usize,
    escape: usize,
}

/// A flat bounding volume hierarchy over item boxes (see the module documentation).
#[derive(Clone, Debug, Default)]
pub struct FlatBvh {
    nodes: Vec<BvhNode>,
    /// The items with a finite box, as their index in the built list and their box, in leaf order.
    items: Vec<(usize, Rect)>,
    /// The items without a finite box: every query returns them.
    unbounded: Vec<usize>,
    /// How many items the index was built from.
    len: usize,
}

/// Does `a` meet `b`, edges included? Both boxes are normalized.
fn meets(a: Rect, b: Rect) -> bool {
    a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1
}

/// `r` with its corners ordered, or `None` when a coordinate is not finite.
fn normalized(r: Rect) -> Option<Rect> {
    [r.x0, r.y0, r.x1, r.y1].iter().all(|c| c.is_finite()).then(|| r.abs())
}

impl FlatBvh {
    /// The index over `boxes`, item `i` being the `i`th box. A `None` box, or one with a
    /// coordinate that is not finite, is returned by every query.
    pub fn build<I: IntoIterator<Item = Option<Rect>>>(boxes: I) -> Self {
        let mut items = Vec::new();
        let mut unbounded = Vec::new();
        let mut len = 0;
        for (i, b) in boxes.into_iter().enumerate() {
            len += 1;
            match b.and_then(normalized) {
                Some(r) => items.push((i, r)),
                None => unbounded.push(i),
            }
        }
        let mut nodes = Vec::with_capacity(2 * items.len() / LEAF_SIZE + 1);
        if !items.is_empty() {
            build_node(&mut nodes, &mut items, 0);
        }
        Self { nodes, items, unbounded, len }
    }

    /// How many items the index was built from.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Was the index built from no items?
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The box round every item with a finite box; `None` when there is none.
    pub fn bounds(&self) -> Option<Rect> {
        self.nodes.first().map(|n| n.bounds)
    }

    /// The items whose box meets `r`, edges included, and those without a finite box, in
    /// ascending order. Nothing but the unbounded items when a coordinate of `r` is not finite.
    pub fn query_rect(&self, r: Rect) -> Vec<usize> {
        let mut out = Vec::new();
        self.query_into(r, &mut out);
        out
    }

    /// The items whose box holds `p`, edges included, and those without a finite box, in
    /// ascending order.
    pub fn query_point(&self, p: crate::Point) -> Vec<usize> {
        self.query_rect(Rect::from_points(p, p))
    }

    /// [`Self::query_rect`] into `out`, which is cleared first, so a caller can reuse its buffer.
    pub fn query_into(&self, r: Rect, out: &mut Vec<usize>) {
        out.clear();
        out.extend_from_slice(&self.unbounded);
        if let Some(q) = normalized(r) {
            let mut i = 0;
            while let Some(n) = self.nodes.get(i) {
                if !meets(n.bounds, q) {
                    i = n.escape;
                    continue;
                }
                if n.count == 0 {
                    // An inner node: its first child follows it.
                    i += 1;
                    continue;
                }
                let leaf = self.items.get(n.start..n.start + n.count).unwrap_or(&[]);
                out.extend(leaf.iter().filter(|(_, b)| meets(*b, q)).map(|(item, _)| *item));
                i = n.escape;
            }
        }
        out.sort_unstable();
    }

    /// Does any item's box meet `r` (an item without a finite box always does)?
    pub fn any_meets(&self, r: Rect) -> bool {
        if !self.unbounded.is_empty() {
            return true;
        }
        let Some(q) = normalized(r) else { return false };
        let mut i = 0;
        while let Some(n) = self.nodes.get(i) {
            if !meets(n.bounds, q) {
                i = n.escape;
            } else if n.count == 0 {
                i += 1;
            } else {
                let leaf = self.items.get(n.start..n.start + n.count).unwrap_or(&[]);
                if leaf.iter().any(|(_, b)| meets(*b, q)) {
                    return true;
                }
                i = n.escape;
            }
        }
        false
    }
}

/// The box round `items`, which is not empty.
fn union_of(items: &[(usize, Rect)]) -> Rect {
    let mut it = items.iter().map(|(_, b)| *b);
    let first = it.next().unwrap_or(Rect::ZERO);
    it.fold(first, |a, b| a.union(b))
}

/// Push the subtree over `items`, which start at `start` in the leaf order, in depth-first order.
/// Inner nodes split their items at the median of their centers along the longer side of the box
/// round those centers, so the depth stays near log2 of the item count.
fn build_node(nodes: &mut Vec<BvhNode>, items: &mut [(usize, Rect)], start: usize) {
    let at = nodes.len();
    nodes.push(BvhNode { bounds: union_of(items), start, count: 0, escape: 0 });
    if items.len() <= LEAF_SIZE {
        if let Some(n) = nodes.get_mut(at) {
            n.count = items.len();
            n.escape = at + 1;
        }
        return;
    }
    let centers = items.iter().map(|(_, b)| b.center());
    let (mut lo, mut hi) = (crate::Point::new(f64::INFINITY, f64::INFINITY), crate::Point::new(f64::NEG_INFINITY, f64::NEG_INFINITY));
    for c in centers {
        lo = crate::Point::new(lo.x.min(c.x), lo.y.min(c.y));
        hi = crate::Point::new(hi.x.max(c.x), hi.y.max(c.y));
    }
    let along_x = hi.x - lo.x >= hi.y - lo.y;
    let key = |b: &Rect| if along_x { b.x0 + b.x1 } else { b.y0 + b.y1 };
    let mid = items.len() / 2;
    items.select_nth_unstable_by(mid, |a, b| key(&a.1).total_cmp(&key(&b.1)));
    let (left, right) = items.split_at_mut(mid);
    build_node(nodes, left, start);
    build_node(nodes, right, start + mid);
    let end = nodes.len();
    if let Some(n) = nodes.get_mut(at) {
        n.escape = end;
    }
}

/// A [`FlatBvh`] kept for a key (a document revision, or the identity of the list it indexes),
/// built again only when asked for with another key.
#[derive(Clone, Debug, Default)]
pub struct KeyedBvh<K> {
    kept: Option<(K, FlatBvh)>,
}

impl<K: PartialEq> KeyedBvh<K> {
    /// An empty keeper.
    pub fn new() -> Self {
        Self { kept: None }
    }

    /// The index kept for `key`, built from `boxes` when the keeper holds none for it.
    pub fn get_or_build<I: IntoIterator<Item = Option<Rect>>>(&mut self, key: K, boxes: impl FnOnce() -> I) -> &FlatBvh {
        if !self.kept.as_ref().is_some_and(|(k, _)| *k == key) {
            self.kept = Some((key, FlatBvh::build(boxes())));
        }
        match &self.kept {
            Some((_, bvh)) => bvh,
            None => &EMPTY,
        }
    }

    /// Is an index kept for `key`?
    pub fn holds(&self, key: &K) -> bool {
        self.kept.as_ref().is_some_and(|(k, _)| k == key)
    }

    /// Drop the kept index.
    pub fn clear(&mut self) {
        self.kept = None;
    }
}

/// The index over no items, for [`KeyedBvh::get_or_build`]'s unreachable fallback.
static EMPTY: FlatBvh = FlatBvh { nodes: Vec::new(), items: Vec::new(), unbounded: Vec::new(), len: 0 };

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Point;

    /// Deterministic xorshift in 0..1.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % 1_000_000) as f64 / 1_000_000.0
        }
    }

    fn random_boxes(n: usize, seed: u64) -> Vec<Option<Rect>> {
        let mut r = Rng(seed);
        (0..n)
            .map(|i| {
                if i % 97 == 13 {
                    return None;
                }
                let (x, y) = (r.next() * 2000.0 - 200.0, r.next() * 1500.0 - 150.0);
                let (w, h) = (r.next() * 60.0, r.next() * 40.0);
                // Some boxes come with their corners swapped, some with no area.
                match i % 11 {
                    0 => Some(Rect::new(x + w, y + h, x, y)),
                    1 => Some(Rect::new(x, y, x, y + h)),
                    _ => Some(Rect::new(x, y, x + w, y + h)),
                }
            })
            .collect()
    }

    fn linear(boxes: &[Option<Rect>], q: Rect) -> Vec<usize> {
        let q = normalized(q);
        boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| match (b.and_then(normalized), q) {
                (None, _) => true,
                (Some(b), Some(q)) => meets(b, q),
                (Some(_), None) => false,
            })
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn rect_queries_match_a_linear_scan() {
        for (n, seed) in [(0, 1), (1, 2), (7, 3), (8, 4), (9, 5), (100, 6), (5000, 7)] {
            let boxes = random_boxes(n, seed);
            let bvh = FlatBvh::build(boxes.iter().copied());
            assert_eq!(bvh.len(), n);
            let mut r = Rng(seed ^ 0x9e37_79b9);
            for _ in 0..200 {
                let (x, y) = (r.next() * 2400.0 - 400.0, r.next() * 1800.0 - 300.0);
                let (w, h) = (r.next() * 500.0, r.next() * 400.0);
                let q = Rect::new(x, y, x + w, y + h);
                assert_eq!(bvh.query_rect(q), linear(&boxes, q), "n {n}, query {q:?}");
                assert_eq!(bvh.any_meets(q), !linear(&boxes, q).is_empty(), "n {n}, query {q:?}");
            }
        }
    }

    #[test]
    fn point_queries_match_a_linear_scan_edges_included() {
        let boxes = random_boxes(3000, 11);
        let bvh = FlatBvh::build(boxes.iter().copied());
        let mut r = Rng(12);
        for _ in 0..300 {
            let p = Point::new(r.next() * 2000.0 - 200.0, r.next() * 1500.0 - 150.0);
            assert_eq!(bvh.query_point(p), linear(&boxes, Rect::from_points(p, p)));
        }
        // Each corner of each box finds that box.
        for (i, b) in boxes.iter().enumerate() {
            if let Some(b) = b {
                for p in [Point::new(b.x0, b.y0), Point::new(b.x1, b.y1), Point::new(b.x0, b.y1)] {
                    assert!(bvh.query_point(p).contains(&i), "box {i} at {p:?}");
                }
            }
        }
    }

    #[test]
    fn results_come_in_ascending_order_without_duplicates() {
        let boxes = random_boxes(2000, 21);
        let bvh = FlatBvh::build(boxes.iter().copied());
        let all = bvh.query_rect(Rect::new(-1e6, -1e6, 1e6, 1e6));
        assert_eq!(all, (0..boxes.len()).collect::<Vec<_>>());
    }

    #[test]
    fn items_without_a_finite_box_are_always_returned() {
        let boxes = vec![
            Some(Rect::new(0.0, 0.0, 10.0, 10.0)),
            None,
            Some(Rect::new(f64::NAN, 0.0, 1.0, 1.0)),
            Some(Rect::new(0.0, 0.0, f64::INFINITY, 1.0)),
            Some(Rect::new(100.0, 100.0, 110.0, 110.0)),
        ];
        let bvh = FlatBvh::build(boxes);
        assert_eq!(bvh.query_rect(Rect::new(50.0, 50.0, 60.0, 60.0)), vec![1, 2, 3]);
        assert_eq!(bvh.query_point(Point::new(5.0, 5.0)), vec![0, 1, 2, 3]);
        // A query that is not finite finds only the unbounded items.
        assert_eq!(bvh.query_rect(Rect::new(f64::NAN, 0.0, 1.0, 1.0)), vec![1, 2, 3]);
        assert!(bvh.any_meets(Rect::new(500.0, 500.0, 501.0, 501.0)));
        assert_eq!(bvh.bounds(), Some(Rect::new(0.0, 0.0, 110.0, 110.0)));
    }

    #[test]
    fn an_empty_index_finds_nothing() {
        let bvh = FlatBvh::build(std::iter::empty());
        assert!(bvh.is_empty());
        assert_eq!(bvh.bounds(), None);
        assert!(bvh.query_rect(Rect::new(-1e9, -1e9, 1e9, 1e9)).is_empty());
        assert!(!bvh.any_meets(Rect::new(-1e9, -1e9, 1e9, 1e9)));
    }

    #[test]
    fn identical_boxes_still_split_and_are_all_found() {
        let boxes = vec![Some(Rect::new(1.0, 1.0, 2.0, 2.0)); 1000];
        let bvh = FlatBvh::build(boxes);
        assert_eq!(bvh.query_point(Point::new(1.5, 1.5)).len(), 1000);
        assert!(bvh.query_point(Point::new(3.0, 3.0)).is_empty());
    }

    #[test]
    fn the_hierarchy_stays_shallow() {
        let boxes = random_boxes(50_000, 31);
        let bvh = FlatBvh::build(boxes.iter().copied());
        // Nodes in a median-split tree with leaves of at most LEAF_SIZE items: under 4n/LEAF_SIZE.
        assert!(bvh.nodes.len() < 4 * boxes.len() / LEAF_SIZE + 2, "{} nodes", bvh.nodes.len());
        // Every escape index points forward and within the array (or just past it).
        for (i, n) in bvh.nodes.iter().enumerate() {
            assert!(n.escape > i && n.escape <= bvh.nodes.len());
            assert!(n.count <= LEAF_SIZE);
        }
        // A small query still finds exactly what a linear scan finds.
        let q = Rect::new(500.0, 500.0, 520.0, 520.0);
        assert_eq!(bvh.query_rect(q), linear(&boxes, q));
    }

    #[test]
    fn a_keyed_index_is_built_again_only_for_another_key() {
        let mut keeper = KeyedBvh::new();
        let mut builds = 0;
        let mut get = |keeper: &mut KeyedBvh<u64>, key: u64, x: f64| {
            keeper
                .get_or_build(key, || {
                    builds += 1;
                    vec![Some(Rect::new(x, 0.0, x + 1.0, 1.0))]
                })
                .query_point(Point::new(x + 0.5, 0.5))
        };
        assert_eq!(get(&mut keeper, 1, 0.0), vec![0]);
        // The same key keeps the first index, even when the boxes offered would differ.
        assert_eq!(get(&mut keeper, 1, 10.0), Vec::<usize>::new());
        assert_eq!(get(&mut keeper, 2, 10.0), vec![0]);
        assert_eq!(builds, 2);
        assert!(keeper.holds(&2) && !keeper.holds(&1));
        keeper.clear();
        assert!(!keeper.holds(&2));
    }
}
